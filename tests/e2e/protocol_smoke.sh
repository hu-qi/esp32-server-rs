#!/usr/bin/env bash
# 端到端协议回归编排器（Issue #7）。
#
# 职责：起真实服务进程（临时配置）→ curl 断言 OTA 头矩阵 → 调 Rust 集成测试
# 断言 WS 握手/hello/异常路径 → 清理。退出码即结论。
#
# 用法：
#   bash tests/e2e/protocol_smoke.sh               # 正常套件，全绿才 exit 0
#   bash tests/e2e/protocol_smoke.sh --negative     # 故意让断言失败，必须 exit != 0
#   bash tests/e2e/protocol_smoke.sh --with-negative # 先跑正常套件，再验证「能变红」
#   bash tests/e2e/protocol_smoke.sh --normal       # 仅供 --with-negative 调用：强制清除负向开关
#
# 约束（见 Issue #7 Spec）：
# - 只读取 config/config.yaml 并拷贝到临时目录覆盖端口与空闲超时，**不改仓库配置文件**。
# - 端口固定 18000（WS）/ 18003（OTA），被占用时明确报错退出。
# - 断言编号映射 docs/contracts/PROTOCOL_CONTRACT.md 的 A/B/C/D/E。
# - T2/T3/T9 只记录实测行为，与契约不符只开 Issue，不在本脚本里改业务代码。
#
# 依赖：bash、curl、python3、cargo（CI 由 dtolnay/rust-toolchain 提供）。

set -uo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)"
SELF="${BASH_SOURCE[0]}"
WS_PORT="${WS_PORT:-18000}"
HTTP_PORT="${HTTP_PORT:-18003}"
IDLE_SECS="${IDLE_SECS:-2}"
MODE="normal"
NEGATIVE=0
# 负向演示专用的错误期望版本（不存在于任何合法配置），只在 --negative 进程内生效。
WRONG_VERSION=99
# 正常套件的期望版本：由临时配置派生（下方覆盖配置后赋值），不在此硬编码。
EXPECT_VERSION=""

WORKDIR="$(mktemp -d "${TMPDIR:-/tmp}/e2e-config.XXXXXX")"
CONFIG="$WORKDIR/config.yaml"
SERVER_LOG="/tmp/e2e-server.log"
WS_LOG="/tmp/e2e-ws.log"
OTA_LOG="/tmp/e2e-ota.log"
# --with-negative 的失败演示日志；非 with-negative 时保持空串。
NEG_LOG=""
SERVER_PID=""
FAIL_CNT=0
PASS_CNT=0
WS_RC=0

for arg in "$@"; do
  case "$arg" in
    --normal) MODE="normal" ;;
    --negative) MODE="negative" ;;
    --with-negative) MODE="with-negative" ;;
    -h|--help)
      sed -n '2,21p' "$SELF"
      exit 0
      ;;
    *)
      echo "未知参数: $arg（支持 --negative / --with-negative / --normal / --help）" >&2
      exit 2
      ;;
  esac
done
# 只有 --negative 进程把 NEGATIVE 置 1；--normal/--with-negative 的正常子进程一律为 0。
NEGATIVE=0
[ "$MODE" = "negative" ] && NEGATIVE=1

# --- 基础工具 ---------------------------------------------------------------

ok()   { PASS_CNT=$((PASS_CNT + 1)); printf 'PASS  %s\n' "$1"; }
fail() { FAIL_CNT=$((FAIL_CNT + 1)); printf 'FAIL  %s\n' "$1"; }

expect_eq() { # <描述> <实际> <期望>
  if [ "$2" = "$3" ]; then
    ok "$1 = $2"
  else
    fail "$1: 期望 [$3] 实际 [$2]"
  fi
}

json_get() { # <文件> <点分路径>
  python3 - "$1" "$2" <<'PY'
import json, sys
with open(sys.argv[1], encoding="utf-8") as f:
    d = json.load(f)
for k in sys.argv[2].split("."):
    d = d[int(k)] if isinstance(d, list) else d[k]
if isinstance(d, bool):
    print("true" if d else "false")
elif isinstance(d, (dict, list)):
    print(json.dumps(d, ensure_ascii=False, sort_keys=True))
else:
    print(d)
PY
}

json_has() { # <文件> <点分路径> -> 0 表示存在
  python3 - "$1" "$2" <<'PY'
import json, sys
with open(sys.argv[1], encoding="utf-8") as f:
    d = json.load(f)
for k in sys.argv[2].split("."):
    if isinstance(d, dict) and k in d:
        d = d[k]
    elif isinstance(d, list) and k.isdigit() and int(k) < len(d):
        d = d[int(k)]
    else:
        sys.exit(1)
sys.exit(0)
PY
}

timestamp_is_millis() {
  python3 - "$1" <<'PY'
import json, sys
with open(sys.argv[1], encoding="utf-8") as f:
    d = json.load(f)
t = d.get("server_time", {}).get("timestamp")
sys.exit(0 if isinstance(t, int) and 1_000_000_000_000 <= t < 10_000_000_000_000 else 1)
PY
}

port_busy() {
  python3 - "$1" <<'PY'
import socket, sys
s = socket.socket()
s.settimeout(0.4)
sys.exit(0 if s.connect_ex(("127.0.0.1", int(sys.argv[1]))) == 0 else 1)
PY
}

cleanup() {
  if [ -n "$SERVER_PID" ] && kill -0 "$SERVER_PID" 2>/dev/null; then
    kill "$SERVER_PID" 2>/dev/null || true
    wait "$SERVER_PID" 2>/dev/null || true
  fi
  if [ -n "${NEG_LOG:-}" ]; then
    rm -f "$NEG_LOG"
  fi
  rm -rf "$WORKDIR"
}
trap cleanup EXIT

die() { echo "ERROR $*" >&2; exit 2; }

# --- 失败演示编排 -----------------------------------------------------------

if [ "$MODE" = "with-negative" ]; then
  # 父进程只做编排：自己的 WORKDIR 用不到，先删掉，避免留下空目录。
  rm -rf "$WORKDIR"

  echo "=== 1/2 正常套件（必须全绿，T1/T1b 断言配置值）==="
  # 子进程显式 --normal：MODE/NEGATIVE/EXPECT_VERSION 全部重置，并清掉父进程
  # 环境里可能残留的负向变量，保证负向开关不可能泄漏进正常套件。
  if ! env -u NEGATIVE -u EXPECT_VERSION -u MODE bash "$SELF" --normal; then
    echo "FAIL  正常套件未通过，失败演示无意义" >&2
    exit 1
  fi

  echo
  echo "=== 2/2 失败演示：--negative 必须 exit != 0，且失败点是对错误值 ${WRONG_VERSION} 的断言 ==="
  # 模板必须以 X 结尾（BSD mktemp 不接受后缀），故不加 .log 后缀。
  NEG_LOG="$(mktemp "${TMPDIR:-/tmp}/e2e-negative.XXXXXX")" || die "无法创建 --negative 临时日志"
  NEG_RC=0
  bash "$SELF" --negative >"$NEG_LOG" 2>&1 || NEG_RC=$?
  cat "$NEG_LOG"

  if [ "$NEG_RC" -eq 0 ]; then
    echo "FAIL  失败演示竟然通过——脚本无法变红" >&2
    exit 1
  fi
  # 变红必须由「对错误期望值的断言」触发，而不是期望值泄漏/环境错误/unbound variable。
  NEG_REASON_OK=1
  for t in "T1 websocket.version" "T1b POST websocket.version"; do
    if grep -qF "FAIL  ${t}（A8）: 期望 [${WRONG_VERSION}]" "$NEG_LOG"; then
      :
    else
      echo "FAIL  失败演示未在「${t}」处按错误值 ${WRONG_VERSION} 变红" >&2
      NEG_REASON_OK=0
    fi
  done
  if grep -qE 'unbound variable|line [0-9]+: [A-Z_]+: unbound' "$NEG_LOG"; then
    echo "FAIL  失败演示出现 unbound variable（set -u 下变量未初始化）" >&2
    NEG_REASON_OK=0
  fi
  if [ "$NEG_REASON_OK" -ne 1 ]; then
    exit 1
  fi
  echo
  echo "PASS  失败演示按预期变红（RC=${NEG_RC}，失败点=对错误期望值 ${WRONG_VERSION} 的断言）"
  exit 0
fi

# --- 环境准备 ---------------------------------------------------------------

command -v cargo >/dev/null 2>&1 || die "未找到 cargo（请安装 Rust toolchain 或将其加入 PATH）"
command -v curl >/dev/null 2>&1 || die "未找到 curl"
command -v python3 >/dev/null 2>&1 || die "未找到 python3"

if port_busy "$WS_PORT" || port_busy "$HTTP_PORT"; then
  die "端口 $WS_PORT/$HTTP_PORT 已被占用，请先释放（e2e 要求固定端口）"
fi

echo "== build xz-server =="
cargo build -p xz-server --manifest-path "$ROOT/Cargo.toml" || die "cargo build 失败"
TARGET_DIR="$(cargo metadata --manifest-path "$ROOT/Cargo.toml" --format-version 1 -q |
  python3 -c 'import json,sys; print(json.load(sys.stdin)["target_directory"])')" ||
  die "cargo metadata 失败（无法解析 target_directory）"
[ -n "$TARGET_DIR" ] || die "cargo metadata 未返回 target_directory"
BIN="$TARGET_DIR/debug/xiaozhi-rs"
[ -x "$BIN" ] || die "未找到可执行文件 $BIN"

# 拷贝仓库配置 → 临时覆盖端口与空闲超时（不改仓库文件）
cp "$ROOT/config/config.yaml" "$CONFIG" || die "无法拷贝 config/config.yaml"
# 可移植覆盖：BSD sed(macOS) 的 `sed -i` 必须紧跟备份后缀参数（`-i ''`），
# 与 GNU sed 语义不一致（`sed -E -i -e ...` 在 BSD 下把 `-e` 当备份后缀而失败）。
# 因此一律写临时文件再 mv，不就地编辑。
CONFIG_TMP="$WORKDIR/config.yaml.new"
sed -E \
  -e "s/^(  port: )[0-9]+/\1${WS_PORT}/" \
  -e "s/^(  http_port: )[0-9]+/\1${HTTP_PORT}/" \
  -e "s/^(close_connection_no_voice_time: )[0-9]+/\1${IDLE_SECS}/" \
  "$CONFIG" >"$CONFIG_TMP" || die "临时配置覆盖失败（sed）"
mv "$CONFIG_TMP" "$CONFIG" || die "临时配置覆盖失败（mv）"
grep -qE "^(  port: )${WS_PORT}([[:space:]]|$)" "$CONFIG" || die "临时配置覆盖 server.port 失败"
grep -qE "^(  http_port: )${HTTP_PORT}([[:space:]]|$)" "$CONFIG" || die "临时配置覆盖 server.http_port 失败"
grep -qE "^(close_connection_no_voice_time: )${IDLE_SECS}([[:space:]]|$)" "$CONFIG" || die "临时配置覆盖空闲超时失败"

# 正常套件的期望帧版本 = 配置值（xiaozhi.websocket_protocol_version），
# 不从脚本硬编码值断言，避免与 config/config.yaml 漂移。
EXPECT_VERSION="$(awk '
  /^[[:space:]]*websocket_protocol_version:[[:space:]]*[0-9]+/ {
    sub(/^[^0-9]*/, ""); sub(/[^0-9].*/, ""); print; exit
  }' "$CONFIG")"
[ -n "$EXPECT_VERSION" ] || EXPECT_VERSION=1
# 唯一允许出现「错误期望值」的位置：--negative 进程。正常套件永不走这条分支。
if [ "$MODE" = "negative" ]; then
  EXPECT_VERSION="$WRONG_VERSION"
fi

echo "== start server (ws=$WS_PORT http=$HTTP_PORT idle=${IDLE_SECS}s) =="
"$BIN" "$CONFIG" >"$SERVER_LOG" 2>&1 &
SERVER_PID=$!

OTA_URL="http://127.0.0.1:${HTTP_PORT}/xiaozhi/ota/"
ready=0
for _ in $(seq 1 80); do
  if ! kill -0 "$SERVER_PID" 2>/dev/null; then
    echo "---- server log ----" >&2
    cat "$SERVER_LOG" >&2
    die "服务进程启动后退出"
  fi
  if curl -sf -m 1 -o /dev/null -H "device-id: readiness-probe" "$OTA_URL"; then
    ready=1
    break
  fi
  sleep 0.25
done
[ "$ready" = 1 ] || { echo "---- server log ----" >&2; cat "$SERVER_LOG" >&2; die "20s 内 OTA 未就绪"; }
echo "server ready (pid=$SERVER_PID)"
echo

: >"$OTA_LOG"

# --- OTA 用例（A 类）--------------------------------------------------------

echo "== OTA 用例 =="
XIAOHONG_UUID="0f1e2d3c-4b5a-6978-8796-a5b4c3d2e1f0"
# EXPECT_VERSION 已在上方由配置派生；仅 --negative 进程会替换成错误值 WRONG_VERSION。
echo "期望 websocket.version = ${EXPECT_VERSION}（模式: ${MODE}）"

curl -sS -m 5 -o /tmp/e2e-ota-full.json -w '%{http_code}' \
  -H "Device-Id: F0:1A:2B:3C:4D:5E" \
  -H "Client-Id: ${XIAOHONG_UUID}" \
  -H "Activation-Version: 1" \
  -H "User-Agent: xiaohong-ota/1.0" \
  -H "Accept-Language: zh-CN" \
  -H "Serial-Number: F01A2B3C4D5E" \
  -H "X-Tenant-Id: 2112375293665107969" \
  -H "Firmware-Version: 3.0.1" \
  "$OTA_URL" >/tmp/e2e-ota-full.code 2>>"$OTA_LOG"
echo "T1 full-header response: $(cat /tmp/e2e-ota-full.json)" | tee -a "$OTA_LOG"

expect_eq "T1 HTTP 状态" "$(cat /tmp/e2e-ota-full.code)" "200"
if json_has /tmp/e2e-ota-full.json "mqtt"; then
  fail "T1 响应不得含 mqtt 键（A7）"
else
  ok "T1 响应不含 mqtt 键（A7）"
fi
if timestamp_is_millis /tmp/e2e-ota-full.json; then
  ok "T1 server_time.timestamp 为毫秒级（A5）"
else
  fail "T1 server_time.timestamp 不是毫秒级（A5）"
fi
expect_eq "T1 timezone_offset(分钟)" "$(json_get /tmp/e2e-ota-full.json server_time.timezone_offset)" "480"
expect_eq "T1 websocket.url（A4）" "$(json_get /tmp/e2e-ota-full.json websocket.url)" "ws://127.0.0.1:${WS_PORT}/xiaozhi/v1/"
expect_eq "T1 websocket.version（A8）" "$(json_get /tmp/e2e-ota-full.json websocket.version)" "$EXPECT_VERSION"
if json_has /tmp/e2e-ota-full.json "firmware"; then
  fail "T1 未配置固件时不得输出 firmware 键（A6）"
else
  ok "T1 未配置固件时无 firmware 键（A6）"
fi

# T1b：同一路径 POST 也必须可用（A1）。
curl -sS -m 5 -o /tmp/e2e-ota-post.json -w '%{http_code}' -X POST \
  -H "Device-Id: F0:1A:2B:3C:4D:5E" \
  -H "Activation-Version: 1" \
  "$OTA_URL" >/tmp/e2e-ota-post.code 2>>"$OTA_LOG"
expect_eq "T1b POST 同路径状态" "$(cat /tmp/e2e-ota-post.code)" "200"
expect_eq "T1b POST websocket.version（A8）" \
  "$(json_get /tmp/e2e-ota-post.json websocket.version)" "$EXPECT_VERSION"

# T2（记录型）：缺 Device-Id 的实测响应。与契约不符只开 Issue，不在此判红。
code="$(curl -sS -m 5 -o /tmp/e2e-ota-no-device-id.json -w '%{http_code}' \
  -H "Client-Id: ${XIAOHONG_UUID}" -H "Activation-Version: 1" "$OTA_URL" 2>>"$OTA_LOG")"
printf 'T2 no-Device-Id observed: HTTP %s body=%s\n' "$code" \
  "$(cat /tmp/e2e-ota-no-device-id.json)" | tee -a "$OTA_LOG"
ok "T2 记录缺 Device-Id 实测行为（HTTP ${code}，记录型）"
[ "${code:0:1}" = "5" ] && echo "WARN  T2 缺 Device-Id 返回 5xx，需按 B2 语义评估并开 Issue" >&2

# T3（记录型）：缺 Activation-Version 的实测响应（A2 头解析由单测覆盖）。
code="$(curl -sS -m 5 -o /tmp/e2e-ota-no-activation.json -w '%{http_code}' \
  -H "Device-Id: F0:1A:2B:3C:4D:5E" -H "Client-Id: ${XIAOHONG_UUID}" "$OTA_URL" 2>>"$OTA_LOG")"
printf 'T3 no-Activation-Version observed: HTTP %s body=%s\n' "$code" \
  "$(cat /tmp/e2e-ota-no-activation.json)" | tee -a "$OTA_LOG"
ok "T3 记录缺 Activation-Version 实测行为（HTTP ${code}，记录型）"
echo

# --- WS 用例（B/C/D 类）-----------------------------------------------------

echo "== WS 用例（T4–T10，Rust 集成测试）=="
E2E_WS_URL="ws://127.0.0.1:${WS_PORT}/xiaozhi/v1/" \
E2E_NEGATIVE="$NEGATIVE" \
E2E_CONFIG_SAMPLE_RATE="24000" \
E2E_CONFIG_FRAME_DURATION="60" \
  cargo test -p xz-server --manifest-path "$ROOT/Cargo.toml" \
  --test e2e_ws -- --nocapture --test-threads=1 2>&1 | tee "$WS_LOG"
WS_RC="${PIPESTATUS[0]:-1}"

for t in T4 T5 T6 T7 T8 T9 T10; do
  if grep -q "E2E ${t} PASS" "$WS_LOG"; then
    ok "${t}（见 $(basename "$WS_LOG")）"
  else
    fail "${t} 未通过（详见 ${WS_LOG}）"
  fi
done
[ "$WS_RC" -ne 0 ] && echo "WARN  cargo test 退出码 ${WS_RC}" >&2

# --- 汇总 -------------------------------------------------------------------

echo
echo "== 汇总: 通过 ${PASS_CNT} / 失败 ${FAIL_CNT} =="
if [ "$FAIL_CNT" -ne 0 ]; then
  echo "---- server log tail ----" >&2
  tail -n 20 "$SERVER_LOG" >&2 || true
  exit 1
fi
echo "全部用例通过"
exit 0