#!/usr/bin/env bash
# 黑盒部署验收：验证"镜像/容器起来之后"对外可观测的行为。
#
# 覆盖：
#   1. GET /healthz                  → 200 且含 status/version/uptime_secs
#   2. GET  /xiaozhi/ota/            → 200，含 websocket.url，未配置 MQTT 时无 mqtt 键
#   3. POST /xiaozhi/ota/            → 同上（设备两种方法都用）
#   4. WS   /xiaozhi/v1/             → HTTP 101 协议升级成功
#
# 用法：
#   tests/e2e/run.sh                       # 默认本机 8003/8000
#   BASE_HTTP=http://host:8003 WS_URL=ws://host:8000/xiaozhi/v1/ tests/e2e/run.sh
# 依赖：curl、openssl。
set -euo pipefail

BASE_HTTP="${BASE_HTTP:-http://127.0.0.1:8003}"
WS_URL="${WS_URL:-ws://127.0.0.1:8000/xiaozhi/v1/}"
DEVICE_ID="${DEVICE_ID:-aa:bb:cc:dd:ee:ff}"
# WS 与 OTA 分端口：握手在 WS 端口上以 HTTP 形式发起。
WS_HTTP="${WS_URL/#ws:/http:}"
WS_HTTP="${WS_HTTP/#wss:/https:}"

pass=0
fail() {
  echo "FAIL: $*" >&2
  exit 1
}
ok() {
  pass=$((pass + 1))
  echo "ok   - $*"
}

# ---- 1. healthz -----------------------------------------------------------
health_body="$(curl -fsS --max-time 5 "${BASE_HTTP}/healthz")" ||
  fail "GET /healthz 未返回 2xx: ${BASE_HTTP}/healthz"
for field in status version uptime_secs; do
  grep -q "\"${field}\"" <<<"$health_body" || fail "healthz 响应缺字段 ${field}: ${health_body}"
done
grep -Eq '"status"[[:space:]]*:[[:space:]]*"ok"' <<<"$health_body" ||
  fail "healthz status 不是 ok: ${health_body}"
ok "GET /healthz → 200，含 status/version/uptime_secs"

# ---- 2/3. OTA GET + POST --------------------------------------------------
check_ota() {
  local method="$1"
  local body code
  body="$(curl -sS --max-time 5 -X "$method" \
    -H "device-id: ${DEVICE_ID}" \
    -H "user-agent: xiaohong-ota/1.0" \
    -H "activation-version: 1" \
    -w '\n%{http_code}' \
    "${BASE_HTTP}/xiaozhi/ota/")" || fail "OTA ${method} 请求失败"
  code="${body##*$'\n'}"
  body="${body%$'\n'*}"
  [ "$code" = "200" ] || fail "OTA ${method} 期望 200，实际 ${code}"
  grep -q '"websocket"' <<<"$body" || fail "OTA ${method} 响应缺 websocket: ${body}"
  grep -q '"url"' <<<"$body" || fail "OTA ${method} 响应缺 websocket.url: ${body}"
  # 未配置 MQTT 网关时不得输出 mqtt 键（否则设备会连错网关）。
  if grep -q '"mqtt"' <<<"$body"; then
    fail "OTA ${method} 响应出现 mqtt 键（当前配置未启用 MQTT 网关）: ${body}"
  fi
  ok "OTA ${method} → 200，含 websocket.url，无 mqtt 键"
}
check_ota GET
check_ota POST

# ---- 4. WebSocket 握手 ----------------------------------------------------
# 握手成功后服务端会保持连接（不主动发数据），curl 会等到超时。
# 因此判据是"响应头第一行是 101"，而不是 curl 的退出码。
key="$(openssl rand -base64 16)"
hdrs="$(mktemp)"
trap 'rm -f "$hdrs"' EXIT
curl -sS --max-time 3 --http1.1 -D "$hdrs" -o /dev/null \
  -H 'Connection: Upgrade' \
  -H 'Upgrade: websocket' \
  -H 'Sec-WebSocket-Version: 13' \
  -H "Sec-WebSocket-Key: ${key}" \
  -H "device-id: ${DEVICE_ID}" \
  "${WS_HTTP}" >/dev/null 2>&1 || true
ws_code="$(awk 'NR==1 {print $2}' "$hdrs")"
[ "$ws_code" = "101" ] ||
  fail "WS 握手期望 101 Switching Protocols，实际 '${ws_code:-无响应}'（${WS_HTTP}）"
ok "WS 握手 → 101 Switching Protocols"

echo "PASS: ${pass} 项检查全部通过 (${BASE_HTTP}, ${WS_URL})"