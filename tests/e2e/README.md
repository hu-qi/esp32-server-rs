# 端到端协议回归（e2e）

> 本目录是 Issue #7「QA：协议一致性回归与设备兼容矩阵」的黑盒层。
> 断言编号映射 [`docs/contracts/PROTOCOL_CONTRACT.md`](../../docs/contracts/PROTOCOL_CONTRACT.md) 的 A/B/C/D/E；
> 设备兼容性结论见 [`docs/qa/device-matrix.md`](../../docs/qa/device-matrix.md)。

## 一键运行

```bash
bash tests/e2e/protocol_smoke.sh               # 正常套件：全绿才 exit 0
bash tests/e2e/protocol_smoke.sh --negative    # 失败演示：故意断言错误，必须 exit != 0
bash tests/e2e/protocol_smoke.sh --with-negative  # 正常套件 + 失败演示，两者都符合预期才 exit 0
```

`--normal` 是 `--with-negative` 内部调用的正常套件标志：它强制把 `MODE/NEGATIVE/EXPECT_VERSION`
重置为正常语义，父进程还会用 `env -u` 清掉从外部环境继承的负向变量，保证负向开关不会泄漏进正常套件。

依赖：`bash`、`curl`、`python3`、`cargo`（CI 由 `dtolnay/rust-toolchain` 安装）。

脚本自行完成：拷贝 `config/config.yaml` 到临时目录 → 覆盖 `server.port=18000`、`server.http_port=18003`、
`close_connection_no_voice_time=2`（**不改仓库配置文件**）→ `cargo build -p xz-server` → 起进程并轮询就绪 →
跑 OTA/WS 用例 → `trap` 清理进程。端口被占用时直接报错退出，不复用未知进程。

> 配置覆盖用 `sed` 写临时文件再 `mv`，**不使用 `sed -i`**：BSD sed（macOS）的 `-i` 必须紧贴备份后缀
> （`sed -i '' -E ...`），GNU sed 却接受 `sed -E -i ...`，两者不兼容。写临时文件 + `mv` 在 GNU/BSD 下行为一致。
> 期望的 `websocket.version` 由临时配置的 `xiaozhi.websocket_protocol_version` 派生（`awk`），不在脚本里硬编码。

## 用例清单

| 用例 | 断言编号 | 载体 | 说明 |
|---|---|---|---|
| T1 | A4/A5/A6/A7/A8 | `curl` + `python3` | 小鸿全头（`Device-Id`、UUIDv4 `Client-Id`、`Activation-Version: 1`、`User-Agent: xiaohong-ota/1.0`、`Accept-Language`、`Serial-Number`、`Firmware-Version`、`X-Tenant-Id`）→ 断言 `server_time` 毫秒/480 分钟、`websocket.url`、`websocket.version=1`、无 `mqtt`、无 `firmware` |
| T1b | A1/A8 | `curl -X POST` | 同一路径 POST 可用且同样下发 `websocket.version` |
| T2 | 记录型 | `curl` | 缺 `Device-Id` 的实测响应，只记录（见下方附录） |
| T3 | 记录型（A2 头解析由单测覆盖） | `curl` | 缺 `Activation-Version` 的实测响应，只记录 |
| T4 | B2 | `tests/e2e_ws.rs` | 无 `device-id` 握手 → 固定文案后关闭，非 500 |
| T5 | C1/C2/C4 | `tests/e2e_ws.rs` | 小鸿 hello → `type=hello`、`transport=websocket`、UUIDv4 `session_id`、回显 16000/1/40 |
| T6 | C2 | `tests/e2e_ws.rs` | ESP32 hello 24000/60 → 回显 24k/60，不被服务端默认覆盖 |
| T7 | C3 | `tests/e2e_ws.rs` | hello 无 `audio_params` → 回落配置（e2e 临时配置为 24000/60） |
| T8 | D2/D3 | `tests/e2e_ws.rs` | `listen/start` + `abort{reason:wake_word_detected}` → 1.5s 内无下行且连接保持 |
| T9 | 记录型 | `tests/e2e_ws.rs` | `auth.enabled=false` 下随机 `device-id` 的实测握手，只记录 |
| T10 | 空闲超时 | `tests/e2e_ws.rs` | `close_connection_no_voice_time=2` → 静默约 2s 收到 `Close` |

> T2/T3/T9 是**记录型**用例：与契约不符时只开 Issue，不在本套件里改业务代码。它们的 PASS 仅表示「观测完成」，
> 不代表契约通过。

## 失败演示（证明脚本真能红）

`--negative` 只在**它自己的进程**里把 T1/T1b 的期望帧版本改成不存在的 `99`，并让 Rust 侧 T5 期望
`transport=mqtt`；正常套件断言的是配置值（`config/config.yaml` 的 `websocket_protocol_version`，当前为 `1`）：

```text
期望 websocket.version = 99（模式: negative）
FAIL  T1 websocket.version（A8）: 期望 [99] 实际 [1]
FAIL  T1b POST websocket.version（A8）: 期望 [99] 实际 [1]
FAIL  T5 未通过（详见 /tmp/e2e-ws.log）
== 汇总: 通过 15 / 失败 3 ==
```

退出码为 `1`。`--with-negative` 只有在两件事同时成立时才返回 `0`：

1. 正常子进程（`--normal`）全绿，且 T1/T1b 断言的是配置值；
2. `--negative` 子进程退出码非 0，**并且**其输出里确实出现对错误值 `99` 的断言失败（`T1`/`T1b`
   两处都要命中），同时不含 `unbound variable`。

这样「脚本能变红」不再靠别的失败（环境错误、变量未初始化）凑数，断言被改成恒真空壳时会判红。
CI 用这个模式防止断言退化为永远为真。

## 复现失败

1. 看脚本输出中第一条 `FAIL`，它给出用例、期望与实际值。
2. OTA 原始响应：`/tmp/e2e-ota-full.json`、`/tmp/e2e-ota-no-device-id.json`、`/tmp/e2e-ota-no-activation.json`。
3. 服务端日志：`/tmp/e2e-server.log`；WS 详细断言：`/tmp/e2e-ws.log`。
4. 单独跑 WS：先 `bash tests/e2e/protocol_smoke.sh` 之外手动起服务，或直接
   `E2E_WS_URL=ws://127.0.0.1:18000/xiaozhi/v1/ cargo test -p xz-server --test e2e_ws -- --nocapture --test-threads=1`。
   未设置 `E2E_WS_URL` 时该测试文件整体 SKIP（保证既有 `test` job 不受影响）。

## 附录 A：本地实测输出（2026-11-30，Linux aarch64 / Rust 1.100.1）

命令：`bash tests/e2e/protocol_smoke.sh` → `RC=0`

```text
PASS  T1 HTTP 状态 = 200
PASS  T1 响应不含 mqtt 键（A7）
PASS  T1 server_time.timestamp 为毫秒级（A5）
PASS  T1 timezone_offset(分钟) = 480
PASS  T1 websocket.url（A4） = ws://127.0.0.1:18000/xiaozhi/v1/
PASS  T1 websocket.version（A8） = 1
PASS  T1 未配置固件时无 firmware 键（A6）
PASS  T1b POST 同路径状态 = 200
PASS  T1b POST websocket.version（A8） = 1
PASS  T2 记录缺 Device-Id 实测行为（HTTP 200，记录型）
PASS  T3 记录缺 Activation-Version 实测行为（HTTP 200，记录型）
PASS  T4（见 e2e-ws.log）
PASS  T5（见 e2e-ws.log）
PASS  T6（见 e2e-ws.log）
PASS  T7（见 e2e-ws.log）
PASS  T8（见 e2e-ws.log）
PASS  T9（见 e2e-ws.log）
PASS  T10（见 e2e-ws.log）
== 汇总: 通过 18 / 失败 0 ==
```

T1 原始响应：

```json
{"server_time":{"timestamp":1796031978556,"timezone_offset":480},"websocket":{"url":"ws://127.0.0.1:18000/xiaozhi/v1/","version":1}}
```

WS 侧（`/tmp/e2e-ws.log` 摘要）：

```text
test t4_missing_device_id_returns_fixed_prompt_then_close ... E2E T4 PASS: 固定文案后连接关闭 (B2)
test t5_xiaohong_hello_gets_echoing_server_hello ... E2E T5 PASS: server hello 回显 16000/1/40, session_id=995f2963-ee57-4519-b926-bbcba3a175ad (C1/C2/C4)
test t6_esp32_hello_echoes_24k_not_server_default ... E2E T6 PASS: 回显 24000/60 而非服务端默认 (C2)
test t7_hello_without_audio_params_falls_back_to_config ... E2E T7 PASS: 缺省 audio_params 回落配置 (C3)
test t8_listen_and_abort_are_silent_and_keep_connection ... E2E T8 PASS: listen/start 与 abort 无下行且连接保持 (D2/D3)
test t9_random_device_id_handshake_is_recorded ... E2E T9 PASS (record-only): auth.enabled -> false, device-id=E2:00:00:00:00:0A → 握手 101, hello.type="hello" transport="websocket"
test t10_idle_timeout_closes_connection ... E2E T10 PASS: 空闲 2s 后服务端发送 Close
test result: ok. 7 passed; 0 failed
```

## 附录 B：记录型用例的实测行为

| 用例 | 观测 | 结论 |
|---|---|---|
| T2 缺 `Device-Id` | `HTTP 200`，返回与全头相同的 `server_time` + `websocket`（无 `mqtt`） | 与上游「缺 Device-Id 时 OTA 仍返回地址」一致；记录，不改码 |
| T3 缺 `Activation-Version` | `HTTP 200`，响应字段不变 | 服务端不依赖该头做分支；记录，不改码 |
| T9 随机 `device-id` | 握手 `101`，`hello.type="hello"`、`transport="websocket"` | `auth.enabled=false` 下未注册设备可直接接入；记录，不改码 |

> 以上均为服务端黑盒观测，**不是**真实设备验证。设备列结论见 `docs/qa/device-matrix.md`。

## 附录 C：与 `cargo test --all` 的关系

`tests/e2e_ws.rs` 在 `E2E_WS_URL` 未设置时逐用例打印 `SKIP` 并返回，因此既有 `test` job 的
`cargo test --all` 不会因为缺少外部服务而变红；只有 CI 的 `e2e` job（显式注入 URL）会真正执行断言。

## 附录 D：修复负向泄漏与 BSD sed 后的实跑（Linux aarch64 / GNU sed 4.8 / bash 5.1.8）

```text
bash tests/e2e/protocol_smoke.sh                 → RC=0，期望 websocket.version = 1（模式: normal），通过 18 / 失败 0
bash tests/e2e/protocol_smoke.sh --negative      → RC=1，期望 websocket.version = 99（模式: negative），通过 15 / 失败 3
  FAIL  T1 websocket.version（A8）: 期望 [99] 实际 [1]
  FAIL  T1b POST websocket.version（A8）: 期望 [99] 实际 [1]
bash tests/e2e/protocol_smoke.sh --with-negative → RC=0，正常套件全绿 + 失败演示按预期变红
env NEGATIVE=1 EXPECT_VERSION=99 bash tests/e2e/protocol_smoke.sh --with-negative → RC=0（泄漏注入下正常套件仍断言 1）
```

工作树 `config/config.yaml` 全程未被修改（覆盖只发生在 `mktemp` 临时目录）。