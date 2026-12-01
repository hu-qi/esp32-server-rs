# 设备兼容矩阵（3 设备 × 6 协议项）

> Issue #7 / 里程碑 M1「协议一致性与设备兼容门禁」。
> 规则（不可违反）：
> 1. 单元格只有两种合法取值：`已验证 — <证据>` 或 `未观测 — <原因>`；不得留空，也不得用推断填充。
> 2. `已验证` 必须同时给出**用例编号 + 命令 + 关键输出**，且证据必须来自**真实设备**（抓包/串口日志/设备侧回包）。
> 3. 本仓库当前**没有接入任何实机**，因此本表所有单元格一律 `未观测`。进程内单测与 e2e 黑盒只证明**服务端侧**行为，
>    不能替代设备验证——把它们写成「已验证」属于虚报。
> 4. 行列依据：小鸿取自 [`docs/knowledge/03-xiaohong-device-integration.md`](../knowledge/03-xiaohong-device-integration.md) 的固件 `file:line`；
>    ESP32 取自上游 `xiaozhi-esp32` 公开协议（本仓库未 vendor 固件，仅作对照）。

## 1. 矩阵

| 协议项 ↓ / 设备 → | ESP32 经典（xiaozhi-esp32） | ESP32-S3（xiaozhi-esp32 / 开发板） | 小鸿 WS63（xiaohong v2.1.x） |
|---|---|---|---|
| **hello 能力**（features 声明） | 未观测 — 无实机，未抓设备 hello 原文；服务端侧仅由 C1 单测覆盖报文形状 | 未观测 — 无实机；同上 | 未观测 — 无实机；源码显示仅 `text_delta`/`text_sentence`（`mongoose_protocol.c:221-238`），未在真机复核 |
| **音频参数**（采样率/声道/帧长） | 未观测 — 无实机；服务端回显逻辑由 T5/T6/T7 断言，非设备实测 | 未观测 — 无实机；常见 24k/60ms 仅为经验值 | 未观测 — 无实机；源码声明 16000/1/opus/40ms（`ws_tls_protocol.c:107-124`），未在真机复核 |
| **帧版本**（v1/v2/v3） | 未观测 — 无实机；当前服务端全局下发 v1（T1 断言），未验证设备对 v2/v3 的收发 | 未观测 — 无实机；同上 | 未观测 — 无实机；设备按 OTA `websocket.version` 分支（`ota.c:679-681`），v2/v3 未在真机验证 |
| **OTA 头** | 未观测 — 无实机；T1 按固件源码字段构造请求，非抓真实设备包 | 未观测 — 无实机；同上 | 未观测 — 无实机；源码字段见 `ota_http.c:409-556`，未抓真机请求头 |
| **session_id**（UUIDv4 透传） | 未观测 — 无实机；T5 仅断言服务端生成的形状，未验证设备持久化与后续帧携带 | 未观测 — 无实机；同上 | 未观测 — 无实机；源码 `session_id[128]`（`protocol.h:130`），未验证真机透传 |
| **消息尺寸**（单帧/聚合上限） | 未观测 — 无实机；无固件源码可引用，不填推断值 | 未观测 — 无实机；同上 | 未观测 — 无实机；知识库记 WS_TLS 聚合 2048B / 单帧 4096B（`ws_tls_client.c:45-55`），未抓真机 |

> 「未观测」不是失败，而是**事实标注**：在没有设备的情况下，任何「已验证」都无法复现。

## 2. 服务端侧证据索引（不等于设备兼容性）

下表只说明**服务端契约**有测试兜底，供后续真机验证时对照。状态列写的是「进程内单测」或「e2e（模拟报文）」，
**不得**据此把上面矩阵的格子改成「已验证」。

| 契约 | 覆盖方式 | 证据 |
|---|---|---|
| A1 路径 GET/POST | 单测 + e2e | `xz_server::tests::ota_route_serves_get_and_post_without_mqtt_key`；T1b |
| A2 请求头落位 | 单测 | `xz_server::ota::tests::parses_full_xiaohong_ota_header_set`、`derives_device_headers_like_upstream` |
| A3 UUID Client-Id 原样接受 | 单测 + e2e | `uuid_client_id_is_accepted_verbatim`；T1 使用 UUIDv4 `Client-Id` |
| A4 websocket.url 生成 | 单测 + e2e | `configured_websocket_wins_unless_placeholder`；T1 |
| A5 server_time 毫秒/分钟 | 单测 + e2e | `server_time_uses_milliseconds_and_minute_offset`；T1 |
| A6 firmware 强校验 | 单测 | `firmware_check_response_carries_positive_size_and_64_hex_sha256` |
| A7 无 MQTT 不下发 mqtt | 单测 + e2e | 4 个单测；T1 |
| A8 websocket.version 下发 | 单测 + e2e | `handle_ota_emits_configured_websocket_version`；T1/T1b |
| B1 WS 路径 | 单测 | `ws_route_exists_and_rejects_plain_http_gracefully` |
| B2 缺 device-id 文案+关闭 | 单测 + e2e | `missing_device_id_yields_none_and_fixed_prompt`；T4 |
| B3 device-id 优先/回退 | 单测 | `device_id_prefers_device_id_header_and_falls_back` |
| C1 上行 hello 结构 | 单测 + e2e | `parses_device_hello_as_sent_by_xiaohong`；T5 |
| C2 回显 audio_params | 单测 + e2e | `hello_echoes_device_audio_params`、`hello_echoes_esp32_24k_params_not_server_default`；T5/T6 |
| C3 缺省回落配置 | 单测 + e2e | `hello_without_audio_params_falls_back_to_config`；T7 |
| C4 session_id UUIDv4 | 单测 + e2e | `server_hello_contains_session_id_and_transport`；T5 |
| C5 应答即时生成 | 单测 | `server_hello_contains_session_id_and_transport`（仅证明无阻塞，不等于设备 10s 实测） |
| C6 采样点换算 | 单测 | `samples_per_frame_matches_frame_duration` |
| D1–D7 文本帧 | 单测 + e2e | `xz_protocol::json::tests::*`；T8（D2/D3） |
| E1–E6 二进制帧 | 单测 | `xz_protocol::binary::tests::*`（服务端未接入音频链路，e2e 不覆盖） |

## 3. 如何把「未观测」转成「已验证」

1. 接入一台真实设备（ESP32 经典 / ESP32-S3 / 小鸿 WS63 各一台）。
2. 打开 `RUST_LOG=info` 跑本机服务，同时抓设备串口日志（小鸿 115200 8N1）或 WS 抓包。
3. 对每个协议项记录：设备发出的原始报文 + 服务端回包 + 命令。
4. 把格子改成 `已验证 — T{n}：<命令> → <关键输出>`，并把原始报文贴到本文件附录。
5. 若实测与契约冲突：不改业务代码凑绿，按 AGENTS.md 只开 Issue。

## 4. 附：抓包/日志留档要求

每个「已验证」格必须能复现下面三项，否则回到「未观测」：

- 设备型号 + 固件版本（如小鸿 `FW_VERSION=0x030001`）；
- 触发命令（例如 `curl -v -H "Device-Id: ..." -H "Activation-Version: 1" http://<host>:8003/xiaozhi/ota/`）；
- 关键字输出（OTA JSON / server hello JSON / 帧十六进制前缀）。

---

最后更新：2026-11-30（无实机，全部未观测）。