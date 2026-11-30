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
| A2 | **请求头逐字段落位** | `Device-Id`（必带）→ `device_id`；`Client-Id` → `client_id`，缺省回退 `Device-Id`；`Activation-Version`（小鸿固定 `1`）；`User-Agent`（小鸿 `xiaohong-ota/1.0`）；`Accept-Language: zh-CN`；可选 `Serial-Number`、`X-Tenant-Id`、`Firmware-Version`。见 `xz-server/src/ota.rs::request_headers` | `xz_server::ota::tests::parses_full_xiaohong_ota_header_set`、`xz_server::ota::tests::derives_device_headers_like_upstream` |
| A3 | **`Client-Id` 不按 MAC 形状校验** | 小鸿在小智系后台派生 UUID v4 形状的 `Client-Id`（`ota.c:168-220`）；服务端必须原样接受，不得拒绝、不得被 `Device-Id` 覆盖 | `xz_server::ota::tests::uuid_client_id_is_accepted_verbatim` |
| A4 | **`websocket.url` 生成规则** | 配置了 `server.websocket`（且不是占位符 `你的…`、非空）时原样下发；否则按请求 `Host` + `server.port` 拼 `ws://{host}:{port}/xiaozhi/v1/` | `xz_server::ota::tests::configured_websocket_wins_unless_placeholder` |
| A5 | **`server_time` 必须存在，且单位固定** | `{ timestamp: <Unix **毫秒**>, timezone_offset: <**分钟**，东八区 = 480> }`（上游 `ota_handler.py:224-227`：`time()*1000`、`时区小时*60`）。配置里 `server.timezone_offset: "+8"` 按小时解析并换算成分钟 | `xz_server::ota::tests::server_time_uses_milliseconds_and_minute_offset`、`xz_server::ota::tests::timezone_offset_is_converted_from_hours_to_minutes` |
| A6 | **`firmware` 可选的强校验字段** | 存在 `firmware` 时：`version`/`url` 必填；`size` 为**正整数**、`sha256` 为 **64 位十六进制**，否则小鸿整包解析失败（`ota.c:568-602`）。未配置固件时不得输出 `firmware` 键 | `xz_protocol::ota::tests::firmware_check_response_carries_positive_size_and_64_hex_sha256`、`xz_protocol::ota::tests::firmware_upgrade_section_shape` |
| A7 | **未配置 MQTT 网关时不得出现 `mqtt` 键** | 出现 `mqtt` 会让设备按 MQTT 网关连接而失败。`mqtt` 仅在有网关配置时序列化（`skip_serializing_if = Option::is_none`） | `xz_protocol::ota::tests::empty_response_omits_absent_sections`、`xz_protocol::ota::tests::response_never_serializes_mqtt_without_gateway_config`、`xz_server::ota::tests::handle_ota_omits_mqtt_key_without_gateway`、`xz_server::tests::ota_route_serves_get_and_post_without_mqtt_key` |
| A8 | **`websocket.version` 下发** | 小鸿固件读取该值并持久化，决定 WS 帧版本（1/2/3，见 §E）。配置项 `xiaozhi.websocket_protocol_version` 默认 1；**handler 总是显式下发**（`Some(默认值)`），因此设备拿到的版本与配置确定一致。模型层仍保留「未设置时省略」的行为，供未来按设备类型选择性下发的实现使用 | `xz_protocol::ota::tests::websocket_version_is_emitted_for_xiaohong`（模型层输出）、`xz_server::ota::tests::handle_ota_emits_configured_websocket_version`（handler 组装路径） |

> 说明：`firmware.size/sha256` 为可选项，仅在构造了 `Firmware` 且赋值时序列化；当前 handler 不下发固件，因此运行时输出不变。

---

## B. WebSocket 握手与接入

设备端：ESP32 `websocket_client`、小鸿 `protocols/ws_tls_protocol.c`（只接受 WSS）、`mongoose_protocol.c`。

| ID | 契约 | 冻结内容 / 依据 | 测试函数 |
|---|---|---|---|
| B1 | **路径** `/xiaozhi/v1/` | 路由常量 `xz_server::WS_PATH`；非 WS 的普通 HTTP 请求不得 404/500 | `xz_server::tests::ws_route_exists_and_rejects_plain_http_gracefully` |
| B2 | **缺 `device-id` 的行为：回固定文案后关闭，不得 500** | 文案 `端口正常，如需测试连接，请启动digital-human测试`（逐字对齐上游 `core/websocket_server.py:99-102`，常量 `ws::MISSING_DEVICE_ID_PROMPT`），随后 `Close`。缺头时 `device_id_from_headers` 返回 `None` | `xz_server::ws::tests::missing_device_id_yields_none_and_fixed_prompt` |
| B3 | **`device-id` 优先，`x-device-id` 兼容回退** | 两个头都存在时以 `device-id` 为准 | `xz_server::ws::tests::device_id_prefers_device_id_header_and_falls_back` |

---

## C. hello 握手

上行 hello 由设备构造；server hello 必须让设备在 **10s** 内解析成功并拿到 `session_id` 与回显的 `audio_params`。

| ID | 契约 | 冻结内容 / 依据 | 测试函数 |
|---|---|---|---|
| C1 | **上行 hello 结构** | `{"type":"hello","version":N,"features":{...},"transport":"websocket","audio_params":{format,sample_rate,channels,frame_duration}}`；小鸿 `features` 只声明 `text_delta`/`text_sentence`，不含 `mcp`/`aec` | `xz_protocol::json::tests::parses_device_hello_as_sent_by_xiaohong` |
| C2 | **server hello 必须回显设备上报的 `audio_params`** | 不得强制替换成服务端默认：小鸿 16000Hz/1ch/opus/40ms，ESP32 常见 24000Hz/60ms；测试用与服务端配置（16000/40）不同的 24000/60 验证「回显而非默认」 | `xz_server::ws::tests::hello_echoes_device_audio_params`、`xz_server::ws::tests::hello_echoes_esp32_24k_params_not_server_default` |
| C3 | **设备未上报 `audio_params` 时才回落到服务端配置** | 仅 `None` 时使用 `config.xiaozhi.audio_params`；这是唯一的兜底路径 | `xz_server::ws::tests::hello_without_audio_params_falls_back_to_config` |
| C4 | **server hello 必须携带 `session_id`，形状为 RFC 4122 UUID v4** | 上游用 `uuid4()`（`core/connection.py:242-243`）；小鸿对 UUID 形状有硬要求。设备后续 `listen/start|stop`、`abort` 都带它（`protocol.h:130`）；`type=hello`、`transport=websocket` | `xz_server::ws::tests::server_hello_contains_session_id_and_transport` |
| C5 | **server hello 在设备 10s 超时内返回** | 服务端为纯内存构造、无阻塞 I/O，收到 hello 即同步生成应答（`handle_client_message` 不等待网络）。10s 上限由设备端 `500×20ms` 强制，服务端侧不引入额外等待 | `xz_server::ws::tests::server_hello_contains_session_id_and_transport`（覆盖应答即时生成） |
| C6 | **音频参数换算** | 每帧采样点数 = `sample_rate × frame_duration / 1000`（16k/40ms → 640，24k/60ms → 1440） | `xz_core::audio::tests::samples_per_frame_matches_frame_duration` |

> C5 的时序本身依赖设备端实现，无法在进程内单测中验证绝对 10s 边界；测试覆盖的是「应答生成路径无阻塞」。此处如实标注，不虚报覆盖。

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
| F1 | **`config.yaml` 兼容上游结构** | `server.{ip,port,http_port,websocket,timezone_offset}`、`xiaozhi.{type,version,transport,audio_params,websocket_protocol_version}`、`selected_module` + 同名 provider 节按名寻址。`websocket_protocol_version` 为小鸿兼容增项，缺省 1 | `xz_core::config::tests::parses_upstream_like_config` |

---

## G. 设备工具链（iot / mcp）

设备自己声明能力，服务端据此生成 LLM 工具并回填结果。**下行 iot 以 `commands` 为准**：`success` 只作为工具结果回填给 LLM 的内部字段，`payload` 是 mcp 的外层键，二者都不得出现在 iot 下行帧里（上游 `core/providers/tools/device_iot/iot_executor.py:111-136`、`mcp_handler.py:148-203`）。

| ID | 契约 | 冻结内容 | 测试函数 |
|---|---|---|---|
| G1 | **下行 iot 帧形状** | `{"type":"iot","commands":[{"name","method","parameters"?}]}`；`parameters` 为空对象/非对象时省略该键；序列化只允许一个 `type` 键 | `xz_protocol::iot::tests::iot_downlink_roundtrip_preserves_commands_and_omits_absent_parameters`、`xz_server::session::tests::iot_tool_call_dispatches_command_and_resolves_on_states` |
| G2 | **上行 iot 解析** | `descriptors` 接受数组与对象两种形状（对象键名作 name 兜底）；`properties` 缺省时由方法参数反推；`states` 值类型与声明类型不符时 warn + 跳过，不得写入状态 | `xz_protocol::iot::tests::parses_device_descriptors_as_array`、`xz_protocol::iot::tests::derives_properties_from_method_parameters`、`xz_server::session::tests::mismatched_state_type_is_skipped` |
| G3 | **上行 iot 可 round-trip** | `{"type":"iot",…}` 解析为 `IotUplink` 再序列化，字段与设备原始报文一致（契约 C1/D1 不回归） | `xz_protocol::iot::tests::uplink_iot_roundtrip_keeps_descriptors_and_states` |
| G4 | **mcp JSON-RPC 常量** | `initialize` 的 `id=1`、`protocolVersion=2024-11-05`、`clientInfo=XiaozhiClient/1.0.0`；`tools/list` 固定 `id=2`，翻页复用 id 并带 `params.cursor`；`tools/call` 的 id 从 **3** 起自增；外层 `{"type":"mcp","payload":<JSON-RPC>}` | `xz_protocol::mcp::tests::initialize_matches_upstream_sample`、`xz_protocol::mcp::tests::tools_list_omits_empty_params_and_pagination_adds_cursor`、`xz_protocol::mcp::tests::tools_call_starts_at_id_three_and_keeps_original_name`、`xz_server::session::tests::mcp_tool_call_uses_id_three_and_resolves_result` |
| G5 | **未声明 `features.mcp` 不发 mcp 报文** | hello 上报 `features.mcp=false`（小鸿固件即如此）时只回 server hello；`true` 时按序一次下发 server hello → `initialize`(id=1) → `tools/list`(id=2) | `xz_server::ws::tests::hello_with_mcp_feature_sends_initialize_and_tools_list`、`xz_server::ws::tests::hello_without_mcp_feature_sends_only_server_hello` |
| G6 | **能力 → ToolSpec** | 每个 descriptor 的每个 method 生成 1 个 `ToolSpec`，工具名为「device_method」清洗后的合法 function name，参数转 JSON Schema object；同名冲突追加 `_2` 后缀且路由不互相覆盖 | `xz_server::session::tests::two_declared_capabilities_generate_two_tool_specs`、`xz_server::session::tests::duplicate_tool_names_get_suffix_and_stay_routed` |
| G7 | **白名单与失败语义** | 只执行设备声明过的工具；未知工具立即返回 `{"success":false,"error":"unknown tool: …"}` 且 **outbound 为空**（不得下发成功帧）；等待设备回执超时按失败处理，不得静默成功 | `xz_server::session::tests::unknown_tool_call_returns_error_without_outbound_frames`、`xz_server::session::tests::iot_tool_call_times_out_as_failure`、`xz_server::session::tests::mcp_error_response_resolves_as_failure` |
| G8 | **工具结果回填格式** | `Message` 携带 `tool_call_id`（role=tool）与 `tool_calls`（role=assistant）；OpenAI 兼容序列化中 `role=tool` 输出 `tool_call_id`，assistant 的 `function.arguments` 必须是 **JSON 字符串**；SSE `delta.tool_calls` 跨 chunk 拼接后产出 `LlmChunk::ToolCall` | `xz_provider::tests::tool_message_serializes_tool_call_id`、`xz_provider::tests::assistant_message_serializes_tool_calls_with_string_arguments`、`xz_provider::llm::sse::tests::accumulates_tool_call_arguments_across_events` |

> 与 Issue #5 原描述的偏差（已记录在 PR）：原文写「下行 iot 按上游字段回执（`type`、`payload`、`success`）」；按协议基线，`success`/`payload` 不属于 iot 下行帧，实现以下行 `commands` 为准。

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
| `xz-core` | 2 | 音频换算、配置解析 |
| `xz-protocol` | 35 | OTA 响应模型、文本帧枚举、二进制帧头、iot 上下行与 mcp JSON-RPC 构造 |
| `xz-provider` | 10 | provider 注册表、Message/OpenAI 工具回填序列化、SSE 解码 |
| `xz-server` | 30 | 路由、OTA 请求头与响应、WS 握手/hello、会话工具表与工具执行 |

维护者改动任一契约条目时的步骤：

1. 改本文件（条目 + 依据）；
2. 改对应测试（先红后绿）；
3. 若属于 `AGENTS.md` 第 1 节所列不可破坏项，同步更新 `AGENTS.md`；
4. PR 描述写明受影响的 crate 与验收清单勾选结果。