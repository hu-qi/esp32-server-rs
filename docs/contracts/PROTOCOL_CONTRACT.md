# 协议契约冻结（PROTOCOL_CONTRACT）

> 本文件冻结 `esp32-server-rs` 对外可观测协议行为。**任何字段、路径、帧头发生变更，必须先改本文件并同步测试**。
> 上游依据：[`docs/knowledge/01-upstream-server-architecture.md`](../knowledge/01-upstream-server-architecture.md)、
> [`docs/knowledge/03-xiaohong-device-integration.md`](../knowledge/03-xiaohong-device-integration.md)（小鸿固件 `file:line`）。
> 仓库级约束见 [`AGENTS.md`](../../AGENTS.md) 第 1 节「不可破坏的契约」——两处必须保持同一口径，修改需双向同步。
>
> 约定：每条契约有唯一编号（A/B/C/D/E）与**至少一个测试函数**。测试名省略模块前缀时默认同节所在 crate；
> 全限定名见「附录 A 测试索引」。契约条目若无法被测试覆盖，必须写明原因，不得留空。

---

## A. OTA 接口

设备上电后的第一个请求，决定它连接哪个网关、是否升级固件。设备端实现：ESP32 `ota` 逻辑、小鸿 `ota/ota_http.c`、`ota/ota.c`。

| ID | 契约 | 冻结内容 / 依据 | 测试函数 |
|---|---|---|---|
| A1 | **路径** `/xiaozhi/ota/`，**GET 与 POST 均可** | 上游 `ota_handler.py` 两种方法都注册；固件在不同路径上分别用 GET/POST。路由常量 `xz_server::OTA_PATH` | `xz_server::tests::ota_route_serves_get_and_post_without_mqtt_key` |
| A2 | **请求头逐字段落位** | `Device-Id`（必带）→ `device_id`；`Client-Id` → `client_id`，缺省回退 `Device-Id`；`Activation-Version`（小鸿固定 `1`）；`User-Agent`（小鸿 `xiaohong-ota/1.0`）；`Accept-Language: zh-CN`（**设备会发、服务端不读取**，不参与分支也不影响响应）；可选 `Serial-Number`、`X-Tenant-Id`、`Firmware-Version`。见 `xz-server/src/ota.rs::request_headers` | `xz_server::ota::tests::parses_full_xiaohong_ota_header_set`、`xz_server::ota::tests::derives_device_headers_like_upstream` |
| A3 | **`Client-Id` 不按 MAC 形状校验** | 小鸿在小智系后台派生 UUID v4 形状的 `Client-Id`（`ota.c:168-220`）；服务端必须原样接受，不得拒绝、不得被 `Device-Id` 覆盖 | `xz_server::ota::tests::uuid_client_id_is_accepted_verbatim` |
| A4 | **`websocket.url` 生成规则** | 配置了 `server.websocket`（且不是占位符 `你的…`、非空）时原样下发；否则按请求 `Host` + `server.port` 拼 `ws://{host}:{port}/xiaozhi/v1/` | `xz_server::ota::tests::configured_websocket_wins_unless_placeholder` |
| A5 | **`server_time` 必须存在，且单位固定** | `{ timestamp: <Unix **毫秒**>, timezone_offset: <**分钟**，东八区 = 480> }`（上游 `ota_handler.py:224-227`：`time()*1000`、`时区小时*60`）。配置里 `server.timezone_offset: "+8"` 按小时解析并换算成分钟 | `xz_server::ota::tests::server_time_uses_milliseconds_and_minute_offset`、`xz_server::ota::tests::timezone_offset_is_converted_from_hours_to_minutes` |
| A6 | **`firmware` 可选的强校验字段** | 存在 `firmware` 时：`version`/`url` 必填；`size` 为**正整数**、`sha256` 为 **64 位十六进制**。依据**仅第一代固件**（`xiaohong/src/ota/ota.c:568-602`，非法即整包失败）；SE 固件不解析该字段（`xiaohong-se/.../ota.c:603-613`），服务端按最严格一代校验。未配置固件时不得输出 `firmware` 键 | `xz_protocol::ota::tests::firmware_check_response_carries_positive_size_and_64_hex_sha256`、`xz_protocol::ota::tests::firmware_upgrade_section_shape` |
| A7 | **未配置 MQTT 网关时不得出现 `mqtt` 键** | 出现 `mqtt` 会让设备按 MQTT 网关连接而失败。`mqtt` 仅在有网关配置时序列化（`skip_serializing_if = Option::is_none`） | `xz_protocol::ota::tests::empty_response_omits_absent_sections`、`xz_protocol::ota::tests::response_never_serializes_mqtt_without_gateway_config`、`xz_server::ota::tests::handle_ota_omits_mqtt_key_without_gateway`、`xz_server::tests::ota_route_serves_get_and_post_without_mqtt_key` |
| A8 | **`websocket.version` 下发** | 小鸿固件读取该值并持久化，决定 WS 帧版本（1/2/3，见 §E）。配置项 `xiaozhi.websocket_protocol_version` 默认 1；**handler 总是显式下发**（`Some(默认值)`），因此设备拿到的版本与配置确定一致。模型层仍保留「未设置时省略」的行为，供未来按设备类型选择性下发的实现使用 | `xz_protocol::ota::tests::websocket_version_is_emitted_for_xiaohong`（模型层输出）、`xz_server::ota::tests::handle_ota_emits_configured_websocket_version`（handler 组装路径） |
| A9 | **非法 `firmware` 必须整段省略，不得下发** | 设备 `ota_parse_check_response` 遇到非法 `size`/`sha256` 会**整包解析失败**（小鸿 `ota.c:568-602`），连 `websocket` 都拿不到 ⇒ 设备永久连不上。服务端两道闸：`Firmware::validate()`（`size>0`、`sha256` 恰 64 hex、`version`/`url` 非空）与 `OtaResponse::take_invalid_firmware()`；handler 侧 `firmware_section()` 校验失败即告警并省略 `firmware` 键，其余段照常下发 | `xz_protocol::ota::tests::firmware_validate_accepts_positive_size_and_64_hex_sha256`、`xz_protocol::ota::tests::firmware_validate_rejects_non_positive_or_missing_size`、`xz_protocol::ota::tests::firmware_validate_rejects_bad_sha256`、`xz_protocol::ota::tests::firmware_validate_rejects_empty_version_or_url`、`xz_protocol::ota::tests::response_validation_and_invalid_firmware_removal`、`xz_server::ota::tests::handle_ota_emits_valid_firmware_section`、`xz_server::ota::tests::handle_ota_omits_invalid_firmware_section`、`xz_server::ota::tests::firmware_section_is_none_without_config` |

> 说明：`firmware` 整个键缺省即不下发固件；一旦下发，`size`/`sha256` 就是**必填且强校验**字段（A9），
> 不存在「只给 version/url 不给摘要」的合法形态——设备会整包解析失败。

---

## B. WebSocket 握手与接入

设备端：ESP32 `websocket_client`、小鸿 `protocols/ws_tls_protocol.c`（只接受 WSS）、`mongoose_protocol.c`。

| ID | 契约 | 冻结内容 / 依据 | 测试函数 |
|---|---|---|---|
| B1 | **路径** `/xiaozhi/v1/` | 路由常量 `xz_server::WS_PATH`；非 WS 的普通 HTTP 请求不得 404/500 | `xz_server::tests::ws_route_exists_and_rejects_plain_http_gracefully` |
| B2 | **缺 `device-id` 的行为：回固定文案后关闭，不得 500** | 文案 `端口正常，如需测试连接，请启动digital-human测试`（逐字对齐上游 `core/websocket_server.py:99-102`，常量 `ws::MISSING_DEVICE_ID_PROMPT`），随后 `Close`。缺头时 `device_id_from_headers` 返回 `None` | `xz_server::ws::tests::missing_device_id_yields_none_and_fixed_prompt` |
| B3 | **`device-id` 优先，`x-device-id` 兼容回退** | 两个头都存在时以 `device-id` 为准 | `xz_server::ws::tests::device_id_prefers_device_id_header_and_falls_back` |
| B4 | **消息尺寸上限按设备能力分层，超限回可诊断 Close（1009）而非静默断连** | 入站文本消息（分片聚合后）：未声明 `mcp` 的设备（含小鸿）≤ `MAX_AGGREGATE_BYTES=2048`；**声明 `mcp` 的 ESP32 设备放宽到 `MAX_AGGREGATE_BYTES_MCP=8192`**（覆盖已发布固件 `tools/list` 的 `kMaxPayloadSize=8000`，`main/mcp_server.cc:348` 与 `main/protocols/protocol.cc:113-117`）。入站二进制帧 ≤ `MAX_FRAME_BYTES=4096`；出站消息 ≤ `MAX_SEND_BYTES=8192`。超限时 `warn!` 记 `kind/len/limit` 三个字段，并回 `Close(1009)`，reason 形如 `text_aggregate too large: 2049B > 2048B`（<123 字节）。出站超限则**拒绝发送**（不发送、不断连）。依据：小鸿 `ws_tls_client.c:45-55`、`:388-400`、`MG_IO_SIZE=4096`（知识文档 §8.1 第 14 条）；ESP32 MCP 上限见上方固件行号 | `xz_server::ws::tests::inbound_text_over_aggregate_limit_is_diagnosable`、`xz_server::ws::tests::mcp_device_three_kb_tools_list_passes_text_limit`、`xz_server::ws::tests::xiaohong_text_over_aggregate_limit_still_closes_1009`、`xz_server::ws::tests::inbound_binary_over_frame_limit_is_diagnosable`、`xz_server::ws::tests::outbound_over_send_limit_is_diagnosable` |

---

## C. hello 握手

上行 hello 由设备构造；server hello 必须让设备在 **10s** 内解析成功并拿到 `session_id` 与回显的 `audio_params`。

| ID | 契约 | 冻结内容 / 依据 | 测试函数 |
|---|---|---|---|
| C1 | **上行 hello 结构** | `{"type":"hello","version":N,"features":{...},"transport":"websocket","audio_params":{format,sample_rate,channels,frame_duration}}`；小鸿 `features` 只声明 `text_delta`/`text_sentence`，不含 `mcp`/`aec`。测试样本逐字取自知识文档 §3.2 的真实报文 | `xz_protocol::json::tests::parses_device_hello_as_sent_by_xiaohong`、`xz_protocol::json::tests::esp32_hello_declaring_mcp_and_aec_is_recognised`、`xz_protocol::json::tests::hello_without_features_grants_no_capability` |
| C2 | **server hello 必须回显设备上报的 `audio_params`** | 不得强制替换成服务端默认：小鸿 16000Hz/1ch/opus/40ms，ESP32 常见 24000Hz/60ms；测试用与服务端配置（16000/40）不同的 24000/60 验证「回显而非默认」 | `xz_server::ws::tests::hello_echoes_device_audio_params`、`xz_server::ws::tests::hello_echoes_esp32_24k_params_not_server_default` |
| C3 | **设备未上报 `audio_params` 时才回落到服务端配置** | 仅 `None` 时使用 `config.xiaozhi.audio_params`；这是唯一的兜底路径 | `xz_server::ws::tests::hello_without_audio_params_falls_back_to_config` |
| C4 | **server hello 必须携带 `session_id`，形状为 RFC 4122 UUID v4** | 上游用 `uuid4()`（`core/connection.py:242-243`）；小鸿对 UUID 形状有硬要求。设备后续 `listen/start|stop`、`abort` 都带它（`protocol.h:130`）；`type=hello`、`transport=websocket` | `xz_server::ws::tests::server_hello_contains_session_id_and_transport` |
| C5 | **server hello 在设备 10s 超时内返回** | 服务端为纯内存构造、无阻塞 I/O，收到 hello 即同步生成应答（`handle_client_message` 不等待网络）。10s 上限由设备端 `500×20ms` 强制，服务端侧不引入额外等待 | `xz_server::ws::tests::server_hello_contains_session_id_and_transport`、`xz_server::ws::tests::real_xiaohong_hello_is_answered_immediately`（覆盖应答即时生成与真实小鸿样本） |
| C6 | **音频参数换算** | 每帧采样点数 = `sample_rate × frame_duration / 1000`（16k/40ms → 640，24k/60ms → 1440） | `xz_core::audio::tests::samples_per_frame_matches_frame_duration` |
| C7 | **server hello 必须小于设备聚合上限** | server hello 序列化后必须 < 2048B，否则设备连握手报文都解析不了（尺寸上限见 B4） | `xz_server::ws::tests::server_hello_fits_device_aggregate_limit` |
| C8 | **下行能力闸：设备未声明 `mcp` 时不得下发 `mcp` 消息** | 能力只看设备 `features` 对应字段（`Features::supports_mcp()/supports_aec()`），**不得按设备型号假设**。小鸿不声明 `mcp`（`protocol.c:154-162` 全工程无调用点），下发了只会白占 2048B 聚合缓冲 | `xz_server::ws::tests::mcp_downlink_is_gated_by_declared_capability`、`xz_protocol::json::tests::parses_device_hello_as_sent_by_xiaohong` |

> C5 的时序本身依赖设备端实现，无法在进程内单测中验证绝对 10s 边界；测试覆盖的是「应答生成路径无阻塞」。
> 运行时证据来自握手日志 `hello_handshake_ms`（`ws.rs` 在收到 hello 时打印，超过 10s 另打一条 `warn`），
> 以及 `real_xiaohong_hello_is_answered_immediately` 对「真实小鸿样本应答即时生成」的断言。此处如实标注，不虚报覆盖。

---

## D. 文本帧

统一 `type` 判别字段（`#[serde(tag = "type")]`），未知类型归入 `Unknown`，不得解析失败。

### D.1 上行（设备 → 服务端）

| ID | 契约 | 冻结内容 | 测试函数 |
|---|---|---|---|
| D1 | **类型枚举** | `hello` / `abort` / `listen` / `iot` / `mcp` / `ping`，其余（如 `server`）→ `Unknown` | `xz_protocol::json::tests::unknown_type_does_not_fail_parsing`、`xz_protocol::json::tests::unmodeled_server_type_parses_as_unknown`、`xz_protocol::json::tests::parses_iot_mcp_and_ping_uplink_frames` |
| D2 | **`listen.state` 取值** | `start` / `stop` / `detect`；`mode ∈ auto|manual|realtime`，**缺省 `auto`**；`listen/start` 本身不触发任何下行文本应答（音频链路由 ASR 流程负责） | `xz_protocol::json::tests::parses_all_listen_states_with_default_mode`、`xz_server::ws::tests::listen_start_is_silent` |
| D3 | **`abort.reason`** | 常见值 `wake_word_detected`；可选，缺省 `None` | `xz_protocol::json::tests::abort_reason_roundtrip` |

### D.2 下行（服务端 → 设备）

| ID | 契约 | 冻结内容 | 测试函数 |
|---|---|---|---|
| D4 | **类型枚举** | `hello`（server hello）/ `stt` / `tts` / `llm` / `iot` / `mcp`；未建模类型 → `Unknown` | `xz_protocol::json::tests::unmodeled_server_type_parses_as_unknown`、`xz_protocol::json::tests::parses_stt_downlink_with_text_and_session` |
| D5 | **`stt`** | 必须带 `text`；可选 `session_id` 透传 | `xz_protocol::json::tests::parses_stt_downlink_with_text_and_session` |
| D6 | **`tts.state` 取值** | 仅 `start` / `sentence_start` / `sentence_end` / `stop`；`text` 在 `sentence_start|sentence_end` 携带；非法 state 必须报错，不得静默落默认值 | `xz_protocol::json::tests::parses_all_tts_states_downlink`、`xz_protocol::json::tests::serializes_tts_and_llm_frames_for_device` |
| D7 | **`llm`** | `body.text`（实现为 `text` 字段）为 emoji；序列化必须含 `"type":"llm"` | `xz_protocol::json::tests::serializes_tts_and_llm_frames_for_device` |

### D.3 音频通道收尾尾窗

| ID | 契约 | 冻结内容 | 测试函数 |
|---|---|---|---|
| D8 | **`listen/stop` 后保留 ≥200ms 尾窗** | 设备 VAD 段结束才发 `listen/stop`，末个二进制帧可能迟到（`agent_task.c:878-901`）。`TailWindow` 记录末帧时刻：`listen/stop` 落在 `末帧 + 200ms` 内时给出剩余宽限，音频通道延后关闭；落在窗外则可立即结束。尾窗期间再有二进制帧到达则**重新计时**。运行时实现见 `ws.rs` 的 `TAIL_WINDOW`/`tail_deadline`，绿灯日志为 `尾窗到期，音频通道收尾完成` | `xz_server::ws::tests::tail_window_grace_after_last_binary_frame`、`xz_server::ws::tests::listen_stop_inside_tail_window_keeps_audio_open` |

---

## E. 二进制音频帧

三种帧格式并存，**版本由 OTA 响应的 `websocket.version` 下发、设备按该值收发；服务端必须用同一版本解析/构造，不得跨版本猜测**。设备端 `protocols/protocol.h:87-102`、`mongoose_protocol.c:585-632`、`ws_tls_protocol.c:183-236`。

| ID | 契约 | 冻结内容（大端） | 测试函数 |
|---|---|---|---|
| E1 | **v1 = 裸 opus，无帧头** | version 1 时整个 WS 二进制消息就是 opus 负载；**不得剥离任何字节**。设备缺省版本即 1 | `xz_protocol::binary::tests::v1_is_bare_opus_without_header`、`xz_protocol::binary::tests::v1_rejects_empty_buffer` |
| E2 | **v2 帧头 = 16 字节** | `u16 version(=2) | u16 type | u32 reserved | u32 timestamp(字节 8..12) | u32 payload_size(字节 12..16)`，payload 从 16 开始；`payload_size` 与实际长度不符必须报 `PayloadMismatch` | `xz_protocol::binary::tests::v2_header_places_timestamp_at_bytes_8_to_12`、`xz_protocol::binary::tests::v2_rejects_declared_size_mismatch` |
| E3 | **v3 帧头 = 4 字节** | `u8 type | u8 reserved | u16 payload_size(字节 2..4)`，payload 从 4 开始；**无 timestamp、无 version**；长度不符报错 | `xz_protocol::binary::tests::v3_header_is_4_bytes_without_timestamp`、`xz_protocol::binary::tests::v3_rejects_declared_size_mismatch` |
| E4 | **短帧拒绝** | v2/v3 短于帧头长度、v1 为空缓冲区时必须返回 `FrameError::TooShort{len,needed}`，不得越界读 | `xz_protocol::binary::tests::too_short_frames_are_rejected` |
| E5 | **type 常量** | `0=audio`、`1=json`、`2=speex`；v2 的 type 位于字节 2..4，v3 位于字节 0；v1 无 type（恒为 audio） | `xz_protocol::binary::tests::v2_header_places_timestamp_at_bytes_8_to_12`、`xz_protocol::binary::tests::v3_header_is_4_bytes_without_timestamp` |
| E6 | **版本来源与解析** | 版本只能来自 OTA `websocket.version`（`ProtocolVersion::from_wire(1|2|3)`，其他值报 `UnsupportedVersion`），并用 `AudioFrame::parse(version, buf)` 显式解析；**禁止按首字节嗅探**（v1 无头，首字节是 opus 数据） | `xz_protocol::binary::tests::from_wire_rejects_unknown_versions`、`xz_protocol::binary::tests::parse_dispatches_by_negotiated_version` |

> 设备端对 v2/v3 头与 payload 对不上的包会**回退按裸 opus 处理**（`ws_tls_protocol.c:200-228`）；本仓库出于 fail-fast 原则返回 `PayloadMismatch`，由调用方决定是否回退。这一差异须在接入层显式处理，不得静默。

---

## F. 配置模型（协议相关子集）

| ID | 契约 | 冻结内容 | 测试函数 |
|---|---|---|---|
| F1 | **`config.yaml` 兼容上游结构** | `server.{ip,port,http_port,websocket,timezone_offset}`、`xiaozhi.{type,version,transport,audio_params,websocket_protocol_version}`、`selected_module` + 同名 provider 节按名寻址。`websocket_protocol_version` 为小鸿兼容增项，缺省 1。仓库自带的 `config/config.yaml` 必须能被模型解析（防示例与模型漂移） | `xz_core::config::tests::parses_upstream_like_config`、`xz_core::config::tests::repository_sample_config_parses` |
| F2 | **`server.firmware` 为可选固件配置** | `{version,url,size,sha256}`，缺省 `null`（不下发固件）。字段合法性由 A9 的 `Firmware::validate()` 把关，配置层不重复实现协议规则 | `xz_core::config::tests::firmware_config_is_optional_and_parsed_when_present` |
| F3 | **`server.tls` 可选 WSS 监听，缺省关闭；按设备 URL 判据覆盖 TLS1.2 静态 RSA 与 TLS1.3(CHACHA20) 两条通路** | `{enabled,cert,key,min_version,cipher_list}`；缺省 `enabled=false` 保持明文监听。启用时 `cert`/`key` 必填、`min_version ∈ {1.2,1.3}`（缺省 1.2）。TLS 用 OpenSSL 终结（rustls 不实现静态 RSA 套件），内置 cipher list 同时含静态 RSA 与 ECDHE；未编译 `tls-openssl` 特性时启用 TLS 返回**明确错误**而非静默降级。部署说明见 `docs/deploy/xiaohong-tls.md` | `xz_core::config::tests::tls_is_disabled_by_default`、`xz_core::config::tests::tls_enabled_requires_cert_and_key`、`xz_server::tls::tests::default_cipher_list_covers_static_rsa_and_ecdhe`、`xz_server::tls::tests::build_acceptor_fails_loudly_on_missing_files`、`xz_server::tls::tests::acceptor_negotiates_tls12_with_static_rsa_only_client`、`xz_server::tls::tests::tls13_only_acceptor_rejects_tls12_client` |

---

## 验证方式（CI 门禁）

```bash
cargo test --all
cargo clippy --all-targets -- -D warnings
cargo fmt --all -- --check
```

本文件所有条目均须能追溯到上表测试函数；新增契约时同步新增测试并在 PR 描述附 `cargo test` 摘要。

---

## 附录 A 测试索引

| crate | 测试数 | 说明 |
|---|---|---|
| `xz-core` | 6 | 音频换算、配置解析（含固件与 TLS 配置模型） |
| `xz-protocol` | 32 | OTA 响应模型与固件校验、文本帧枚举与能力判定、二进制帧头 |
| `xz-provider` | 2 | provider 注册表（与协议契约无关，保留） |
| `xz-server` | 33 | 路由、OTA 请求头/响应/固件闸、WS 握手/hello/尺寸上限/尾窗、device-id 行为、TLS1.2 静态 RSA / TLS1.3 CHACHA20 握手 |

维护者改动任一契约条目时的步骤：

1. 改本文件（条目 + 依据）；
2. 改对应测试（先红后绿）；
3. 若属于 `AGENTS.md` 第 1 节所列不可破坏项，同步更新 `AGENTS.md`；
4. PR 描述写明受影响的 crate 与验收清单勾选结果。