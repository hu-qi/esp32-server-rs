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
| A4 | **`websocket.url` 生成规则** | 配置了 `server.websocket`（且不是占位符 `你的…`、非空）时原样下发；否则按请求 `Host` + `server.port` 拼地址，scheme 跟随 `server.tls.enabled`：启用时 `wss://{host}:{port}/xiaozhi/v1/`，缺省 `ws://…`（小鸿 `ws_tls` 拒绝明文） | `xz_server::ota::tests::configured_websocket_wins_unless_placeholder`、`xz_server::ota::tests::default_url_uses_wss_when_tls_is_enabled` |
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
| C9 | **`type=server` 是显式建模的已知类型，不得归入 `Unknown`** | 上游 `serverMessageHandler.py:18-91`：`{"type":"server","action":"update_config"\|"restart","content":{"secret":…}}`，应答 `{"type":"server","status":"success"\|"error","message":…,"content":{"action":…}}`。它是**管理端**（manager-api → server）控制消息，设备 WS 上出现只记日志、不改会话状态；`Unknown` 仅保留给真正未知的前向兼容类型 | `xz_protocol::json::tests::server_control_type_is_modeled_explicitly`、`xz_protocol::json::tests::server_control_ack_round_trips`、`xz_protocol::json::tests::genuinely_unknown_type_still_parses_as_unknown` |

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
| D5 | **`stt`** | 必须带 `text`；可选 `session_id` 透传。`text` 为 ASR 原文的展示清洗结果：speaker JSON 只取字符串 `content`，再剥除首尾空白/白名单标点/emoji（`docs/knowledge/02 §9.9`）；清洗后为空则不下发该帧 | `xz_protocol::json::tests::parses_stt_downlink_with_text_and_session`、`xz_server::text::tests::*`、`xz_server::session::tests::stt_text_strips_leading_emoji_and_trailing_punctuation`、`xz_server::session::tests::speaker_json_content_is_the_only_displayed_text`、`xz_server::session::tests::punctuation_only_asr_skips_turn_without_stt_or_tts` |
| D6 | **`tts.state` 取值** | 仅 `start` / `sentence_start` / `sentence_end` / `stop`；`text` 在 `sentence_start|sentence_end` 携带；非法 state 必须报错，不得静默落默认值 | `xz_protocol::json::tests::parses_all_tts_states_downlink`、`xz_protocol::json::tests::serializes_tts_and_llm_frames_for_device` |
| D7 | **`llm`** | `body.text`（实现为 `text` 字段）为 emoji；序列化必须含 `"type":"llm"` | `xz_protocol::json::tests::serializes_tts_and_llm_frames_for_device` |

### D.3 音频通道收尾尾窗

| ID | 契约 | 冻结内容 | 测试函数 |
|---|---|---|---|
| D8 | **`listen/stop` 后保留 ≥200ms 尾窗** | 设备 VAD 段结束才发 `listen/stop`，末个二进制帧可能迟到（`agent_task.c:878-901`）。尾窗**从 `listen/stop` 当刻起算**：`deadline = stop + 200ms`，不因 stop 晚于末帧而缩短为 0；尾窗期间再有二进制帧到达则**从该帧重新计时**。不再以内嵌「末帧 + 200ms」为唯一基准（否则 stop 晚到即 grace=0、stop 当刻收尾）。运行时实现见 `ws.rs` 的 `TAIL_WINDOW`/`tail_deadline`，绿灯日志为 `尾窗到期，音频通道收尾完成` | `xz_server::ws::tests::tail_window_grace_after_last_binary_frame`、`xz_server::ws::tests::listen_stop_inside_tail_window_keeps_audio_open` |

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
| F3 | **`server.tls` 可选 WSS 监听，缺省关闭；按设备 URL 判据覆盖 TLS1.2 静态 RSA 与 TLS1.3(CHACHA20) 两条通路** | `{enabled,cert,key,min_version,cipher_list}`；缺省 `enabled=false` 保持明文监听。启用时 `cert`/`key` 必填、`min_version ∈ {1.2,1.3}`（缺省 1.2）。TLS 用 OpenSSL 终结（rustls 不实现静态 RSA 套件）：内置 cipher list 只作用于 ≤TLS1.2 的静态 RSA/ECDHE 套件；TLS1.3 套件（含 CHACHA20）由 OpenSSL 默认 `ciphersuites` 决定，`cipher_list` 既裁不掉也补不了。未编译 `tls-openssl` 特性时启用 TLS 返回**明确错误**而非静默降级。部署说明见 `docs/deploy/xiaohong-tls.md` | `xz_core::config::tests::tls_is_disabled_by_default`、`xz_core::config::tests::tls_enabled_requires_cert_and_key`、`xz_server::tls::tests::default_cipher_list_covers_static_rsa_and_ecdhe`、`xz_server::tls::tests::build_acceptor_fails_loudly_on_missing_files`、`xz_server::tls::tests::acceptor_negotiates_tls12_with_static_rsa_only_client`、`xz_server::tls::tests::acceptor_negotiates_tls13_with_chacha20_only_client`、`xz_server::tls::tests::tls13_only_acceptor_rejects_tls12_client` |

---

## G. 语音会话链路（VAD → ASR → LLM → TTS）

状态机与会话编排实现于 `xz-server/src/session.rs`（对应上游 `core/connection.py`）。
provider 能力边界在 `xz-provider`，协议编解码复用 `xz-protocol`。

| ID | 契约 | 冻结内容 | 测试函数 |
|---|---|---|---|
| G1 | **状态机** | `Idle → Listening → Thinking → Speaking → Idle`；`listen start` 进 Listening，VAD 句尾进 Thinking，首个下行音频进 Speaking，`tts stop` 后回 Idle | `xz_server::session::tests::state_machine_follows_idle_listening_thinking_speaking` |
| G2 | **abort 语义** | `abort` 从任意状态立即回 Idle；先清空旧代次已排队的下行，再自增代次使在途输出失效，随后用新代次补发一条 `tts stop`（`docs/knowledge/02 §9.8`；上游 `abortHandle.py:9-19`）。旧代次的所有下行（文本与二进制）都被丢弃 | `xz_server::session::tests::abort_forces_idle_from_any_state`、`xz_server::session::tests::abort_prevents_further_binary_downlink`、`xz_server::session::tests::abort_mid_turn_stops_before_audio`、`xz_server::session::tests::abort_emits_tts_stop_with_current_generation` |
| G3 | **上行帧解析** | 用 OTA 协商的 `websocket.version` 调 `AudioFrame::parse`，不得按首字节嗅探；仅 `type=audio(0)` 进入 VAD/ASR；非 Listening 且不在 stop 收尾窗口内的帧丢弃时必须打 `debug!` 说明原因 | `xz_server::session::tests::wav_sample_drives_full_chain_with_v2_downlink_frames`（v2 用例）、`xz_server::session::tests::inflight_frames_within_stop_window_are_fed_to_asr` |
| G4 | **下行音频帧** | 按协商版本编码：v1 裸 opus / v2 `encode_v2`（16B 头、单调 timestamp）/ v3 `encode_v3`；集成用例逐帧断言 v2 头合法，时间戳按 hello 的 `frame_duration` 递增 | `xz_server::session::tests::wav_sample_drives_full_chain_with_v2_downlink_frames`、`xz_server::session::tests::downlink_timestamps_follow_device_frame_duration`、`xz_server::session::tests::downlink_encodes_negotiated_version` |
| G5 | **下行文本顺序** | 先 `stt{text}`（已被清洗；为空则不发），再 `tts start`，每句 `tts sentence_start`（`text` 去全部 emoji 与换行）→ 音频帧；**服务端不下发 `tts sentence_end`**（`docs/knowledge/02 §6、§9.9、§9.10`）；整轮结束后立即发 `tts stop`，不做下行延迟 | `xz_server::session::tests::wav_sample_drives_full_chain_with_v2_downlink_frames`、`xz_server::session::tests::sentence_start_text_strips_all_emoji` |
| G6 | **provider 选择** | `selected_module.{VAD,ASR,LLM,TTS}` 缺失或配置名不存在时返回 `Error::Config` 并指明层与名称，不静默降级；选中 `type: fixture` 时启动告警，提示其不可用于真机 | `xz_provider::factory::tests::missing_selected_module_reports_layer_and_name`、`xz_provider::factory::tests::unknown_provider_name_reports_missing_config_section`、`xz_provider::factory::tests::builds_all_fixture_providers` |
| G7 | **WAV/Opus 最小链路** | 1 个 16kHz/16bit/单声道 WAV 样本可驱动「帧进 → VAD 切句 → ASR 文本 → LLM 分片 → TTS 音频帧」；当前 VAD/ASR/TTS 为 fixture，真实实现另立 Provider Issue | `xz_server::session::tests::wav_sample_drives_full_chain_with_v2_downlink_frames` |
| G8 | **listen stop 收尾** | `Listening` 态收到 `listen stop` 必须立即 `asr.finish()` 并驱动一轮 LLM/TTS（不依赖服务端 VAD 句尾）；随后保留 ≥200ms 上行收尾窗口，窗口内继续喂 VAD/ASR 接纳在途帧，到期回 Idle（`docs/knowledge/02 §9.7`、`03 §8.1/§9.3`；设备依据 `agent_task.c:878-901`） | `xz_server::session::tests::listen_stop_finalizes_asr_and_drives_turn_without_vad_end`、`xz_server::session::tests::inflight_frames_within_stop_window_are_fed_to_asr`、`xz_server::session::tests::default_stop_window_is_at_least_200ms` |

## H. 设备工具链（iot / mcp）

设备自己声明能力，服务端据此生成 LLM 工具并回填结果。**下行 iot 以 `commands` 为准**：`success` 只作为工具结果回填给 LLM 的内部字段，`payload` 是 mcp 的外层键，二者都不得出现在 iot 下行帧里（上游 `core/providers/tools/device_iot/iot_executor.py:111-136`、`mcp_handler.py:148-203`）。

| ID | 契约 | 冻结内容 | 测试函数 |
|---|---|---|---|
| H1 | **下行 iot 帧形状** | `{"type":"iot","commands":[{"name","method","parameters"?}]}`；`parameters` 为空对象/非对象时省略该键；序列化只允许一个 `type` 键 | `xz_protocol::iot::tests::iot_downlink_roundtrip_preserves_commands_and_omits_absent_parameters`、`xz_server::tools::tests::iot_tool_call_dispatches_command_and_resolves_on_states` |
| H2 | **上行 iot 解析** | `descriptors` 接受数组与对象两种形状（对象键名作 name 兜底）；`properties` 缺省时由方法参数反推；`states` 值类型与声明类型不符时 warn + 跳过，不得写入状态 | `xz_protocol::iot::tests::parses_device_descriptors_as_array`、`xz_protocol::iot::tests::derives_properties_from_method_parameters`、`xz_server::tools::tests::mismatched_state_type_is_skipped` |
| H3 | **上行 iot 可 round-trip** | `{"type":"iot",…}` 解析为 `IotUplink` 再序列化，字段与设备原始报文一致（契约 C1/D1 不回归） | `xz_protocol::iot::tests::uplink_iot_roundtrip_keeps_descriptors_and_states` |
| H4 | **mcp JSON-RPC 常量** | `initialize` 的 `id=1`、`protocolVersion=2024-11-05`、`clientInfo=XiaozhiClient/1.0.0`；`tools/list` 固定 `id=2`，翻页复用 id 并带 `params.cursor`；`tools/call` 的 id 从 **3** 起自增；外层 `{"type":"mcp","payload":<JSON-RPC>}` | `xz_protocol::mcp::tests::initialize_matches_upstream_sample`、`xz_protocol::mcp::tests::tools_list_omits_empty_params_and_pagination_adds_cursor`、`xz_protocol::mcp::tests::tools_call_starts_at_id_three_and_keeps_original_name`、`xz_server::tools::tests::mcp_tool_call_uses_id_three_and_resolves_result` |
| H5 | **未声明 `features.mcp` 不发 mcp 报文** | hello 上报 `features.mcp=false`（小鸿固件即如此）时只回 server hello；`true` 时按序一次下发 server hello → `initialize`(id=1) → `tools/list`(id=2) | `xz_server::tools::tests::mcp_bootstrap_frames_is_empty_without_mcp_feature`、`xz_server::tools::tests::mcp_bootstrap_frames_sends_initialize_then_tools_list` |
| H6 | **能力 → ToolSpec** | 每个 descriptor 的每个 method 生成 1 个 `ToolSpec`，工具名为「device_method」清洗后的合法 function name，参数转 JSON Schema object；同名冲突追加 `_2` 后缀且路由不互相覆盖；**每轮 `Llm::stream` 都必须注入本连接工具表的 `tool_specs()`**（不是只在会话启动时快照） | `xz_server::tools::tests::two_declared_capabilities_generate_two_tool_specs`、`xz_server::tools::tests::duplicate_tool_names_get_suffix_and_stay_routed`、`xz_server::session::tests::turn_injects_device_tools_executes_call_and_backfills_result` |
| H7 | **白名单与失败语义** | 只执行设备声明过的工具；未知工具立即返回 `{"success":false,"error":"unknown tool: …"}` 且 **outbound 为空**（不得下发成功帧）；等待设备回执超时按失败处理，不得静默成功；**iot 回执必须与本次命令相关**（`states` 帧需覆盖命令参数键且值一致；无参数命令退化为 descriptor 声明的属性键），无关状态帧不得唤醒在途调用；等待期间收到 `abort` 立即结束本轮（不等满超时）；同一连接内重复上报 descriptor / `tools/list` 幂等，不产生重复工具 | `xz_server::tools::tests::unknown_tool_call_returns_error_without_outbound_frames`、`xz_server::tools::tests::iot_tool_call_times_out_as_failure`、`xz_server::tools::tests::unrelated_state_does_not_resolve_iot_call`、`xz_server::tools::tests::state_missing_argument_key_does_not_resolve_iot_call`、`xz_server::tools::tests::no_argument_iot_command_resolves_on_declared_properties`、`xz_server::tools::tests::re_registering_same_iot_descriptor_is_idempotent`、`xz_server::tools::tests::re_registering_same_mcp_tools_is_idempotent`、`xz_server::tools::tests::mcp_error_response_resolves_as_failure`、`xz_server::session::tests::unknown_tool_call_sends_no_downlink_and_backfills_error`、`xz_server::session::tests::tool_call_timeout_backfills_failure_and_turn_continues`、`xz_server::session::tests::abort_while_waiting_for_tool_result_ends_the_turn` |
| H8 | **工具结果回填格式** | `Message` 携带 `tool_call_id`（role=tool）与 `tool_calls`（role=assistant）；OpenAI 兼容序列化中 `role=tool` 输出 `tool_call_id`，assistant 的 `function.arguments` 必须是 **JSON 字符串**；SSE `delta.tool_calls` 跨 chunk 拼接后产出 `LlmChunk::ToolCall`；回填顺序必须为 `assistant(tool_calls)` → 每个 id 对应一条 `tool` 结果；**`abort` 打断工具等待时整轮回滚到 push `assistant(tool_calls)` 之前**——历史中不得遗留任何无人回填的 `tool_call_id`（否则同一连接后续 LLM 请求会被 OpenAI 兼容端点按 tools 协议 400），也不伪造 `success:false` 的伪回填 | `xz_provider::tests::tool_message_serializes_tool_call_id`、`xz_provider::tests::assistant_message_serializes_tool_calls_with_string_arguments`、`xz_provider::llm::sse::tests::accumulates_tool_call_arguments_across_events`、`xz_server::session::tests::turn_injects_device_tools_executes_call_and_backfills_result`、`xz_server::session::tests::abort_while_waiting_for_tool_result_ends_the_turn`、`xz_server::session::tests::abort_mid_multi_tool_round_leaves_no_dangling_tool_calls` |
| H9 | **会话闭环（能力 → 工具注入 → 执行 → 回填 → 下一轮）** | 工具表以 `SharedToolTable` 随连接创建、由接入层与 `VoiceSession` 共享：每轮 LLM 请求注入 `tool_specs()`；每个 `LlmChunk::ToolCall` 在会话内执行，iot/mcp 下行帧经会话输出通道（`OutputPayload::Text`）发往设备；设备 `states`/mcp `result` 回来后以 `Message::tool_result` 追加历史并继续下一轮生成；一轮内工具往返不超过 `MAX_TOOL_ROUNDS`，连接关闭时在途调用按失败结束 | `xz_server::session::tests::turn_injects_device_tools_executes_call_and_backfills_result`、`xz_server::session::tests::mcp_tool_call_roundtrip_closes_the_loop`、`xz_server::session::tests::tool_call_timeout_backfills_failure_and_turn_continues`、`xz_server::session::tests::unknown_tool_call_sends_no_downlink_and_backfills_error`、`xz_server::tools::tests::shared_tool_table_close_fails_pending_calls`、`xz_server::tools::tests::shared_tool_table_exposes_same_table_to_both_tasks` |

> 与 Issue #5 原描述的偏差（已记录在 PR）：原文写「下行 iot 按上游字段回执（`type`、`payload`、`success`）」；按协议基线，`success`/`payload` 不属于 iot 下行帧，实现以下行 `commands` 为准。

---

## I. MQTT 网关接入与 16B 音频头

网关作为 WS 客户端连接 `/xiaozhi/v1/?from=mqtt_gateway`；服务端据此标记连接，并在音频路径上改用 16B 头，OTA 在配置 `server.mqtt_gateway` 时下发 `mqtt` 段。依据：知识文档 §5.4/§7、上游 `core/connection.py:226-230,375-415`、`core/api/ota_handler.py:235-280`、`core/handle/sendAudioHandle.py:82-114`。

> **与 §E 的关系**：网关 16B 头与 E2 的 v2 头是两套布局（网关头字节 0 为 `type=1`，v2 头字节 0..2 为 `u16 version=2`），**不得互相替代**；E1–E6 的 v1/v2/v3 语义不受本节影响。

| ID | 契约 | 冻结内容 / 依据 | 测试函数 |
|---|---|---|---|
| I1 | **网关分支 OTA 下发 `mqtt` 段且与 `websocket` 二选一** | `server.mqtt_gateway` 非空时只下发 `mqtt{endpoint,client_id,username,password,publish_topic,subscribe_topic}`，**不下发 `websocket`**；未配置时维持既有 `websocket` 分支（A4/A8 仅适用于该分支，A7 不回归）。endpoint 原样 | `xz_server::ota::tests::handle_ota_emits_gateway_section_with_golden_fields` |
| I2 | **网关模式只由查询参数 `from=mqtt_gateway` 决定** | 查询串须精确命中 `from=mqtt_gateway`（`&` 分隔的完整键值对），其它取值按普通连接处理；**禁止按报文首字节嗅探**，握手/hello/文本帧语义不变 | `xz_server::ws::tests::mqtt_gateway_query_requires_exact_match` |
| I3 | **`mqtt` 凭据派生规则** | `client_id=GID_{model}@@@{mac}@@@{mac}`，model 的 `:`/空格与 device_id 的 `:` 替换为 `_`；device_model 解析顺序：头 `device-model`→`device_model`→`model`→body `board.type`→body `model`→`default`；`username=Base64("{\"ip\": \"unknown\"}")`（上游 `json.dumps` 带空格，golden `eyJpcCI6ICJ1bmtub3duIn0=`）；`password=Base64(HMAC-SHA-256(key, client_id+"|"+username))`，无 key 为 `""`；`publish_topic="device-server"`、`subscribe_topic="devices/p2p/{mac}"` | `xz_server::ota::tests::handle_ota_emits_gateway_section_with_golden_fields`、`xz_server::ota::tests::handle_ota_gateway_password_empty_without_key`、`xz_server::ota::tests::gateway_client_id_defaults_and_normalizes_model`、`xz_server::ota::tests::device_model_prefers_headers_then_body_then_default` |
| I4 | **网关下行 16B 头布局** | `[0]=1(type)`、`[1]=0(保留)`、`[2:4]`=payload 长度、`[4:8]`=sequence(每包 +1)、`[8:12]`=系统毫秒 `% 2^32`、`[12:16]`=opus 长度(与 `[2:4]` 同值)、`[16..]`=opus 负载；全部大端 | `xz_protocol::binary::tests::gateway_downlink_header_is_16_bytes_with_shared_length_fields`、`xz_server::session::tests::gateway_downlink_frames_use_16b_header_and_increment_sequence` |
| I5 | **网关上行 16B 解析** | `len >= 16` 时只读 `[8:12]` timestamp，音频取 `[16..]` **到结尾**（不读 `[0:8]`/`[12:16]`、不按长度截断），payload 进入解码/VAD/ASR | `xz_protocol::binary::tests::gateway_uplink_reads_timestamp_and_payload_to_end`、`xz_server::session::tests::gateway_uplink_frame_payload_reaches_asr_and_short_frame_falls_back` |
| I6 | **上行短帧回退裸 opus** | `len < 16` 时 timestamp=0、payload=整段（不报错、不断连） | `xz_protocol::binary::tests::gateway_uplink_short_frame_falls_back_to_bare_opus`、`xz_server::session::tests::gateway_uplink_frame_payload_reaches_asr_and_short_frame_falls_back` |

---

## 验证方式（CI 门禁）

```bash
cargo test --all
cargo clippy --all-targets -- -D warnings
cargo fmt --all -- --check
```

本文件所有条目均须能追溯到上表测试函数；新增契约时同步新增测试并在 PR 描述附 `cargo test` 摘要。

### e2e 黑盒回归（Issue #7）

端到端用例不替代上表单测，只增加「真实进程 + 真实端口」的护栏；容器为 `tests/e2e/protocol_smoke.sh`
（bash/curl 编排 + `crates/xz-server/tests/e2e_ws.rs` 的 WS 断言），CI 由独立 `e2e` job 执行
`bash tests/e2e/protocol_smoke.sh --with-negative`（正常套件全绿 + 失败演示必须非 0 退出，且失败点须落在
对错误期望值 `99` 的 T1/T1b 断言上）。正常套件的期望版本来自配置 `xiaozhi.websocket_protocol_version`，
诊断值只存在于 `--negative` 子进程；配置覆盖用「临时文件 + `mv`」而非 `sed -i`，GNU/BSD sed 均可运行。

| 用例 | 覆盖契约 | 说明 |
|---|---|---|
| T1 / T1b | A1、A4、A5、A6、A7、A8 | 小鸿全头 OTA（GET/POST）响应断言 |
| T2 | 记录型 | 缺 `Device-Id` 实测，只记录 |
| T3 | 记录型 | 缺 `Activation-Version` 实测，只记录（A2 头解析仍由单测覆盖） |
| T4 | B2 | 缺 `device-id` 回固定文案后关闭 |
| T5 | C1、C2、C4 | 小鸿 hello → server hello / 回显 / UUIDv4 |
| T6 | C2 | ESP32 24k/60 回显 |
| T7 | C3 | 缺省回落配置 |
| T8 | D2、G2 | `listen/start` 无下行；`abort` 清队列后只补发一条 `tts stop`，连接保持 |
| T9 | 记录型 | 未注册随机 `device-id` 实测握手 |
| T10 | 空闲超时 | `close_connection_no_voice_time=2` 下收到 `Close` |

> e2e 是**模拟报文**，不是设备验证；设备兼容结论见 `docs/qa/device-matrix.md`。

---

## 附录 A 测试索引

| crate | 测试数 | 说明 |
|---|---|---|
| `xz-core` | 6 | 音频换算、配置解析（含固件与 TLS 配置模型） |
| `xz-protocol` | 45 | OTA 响应模型与固件校验、文本帧枚举与能力判定、v1/v2/v3 与网关 16B 二进制帧头、iot 上下行与 mcp JSON-RPC 构造 |
| `xz-provider` | 59（1 ignored） | provider 注册表、codec、fixture、selected_module 选择、silero VAD（tract-onnx）/ sherpa-onnx ASR / openai-compat LLM / edge TTS、Message 工具回填序列化、SSE tool_call 解码 |
| `xz-server` | 96（另 e2e 7） | 路由、OTA 请求头/响应/固件闸/网关 mqtt 段、WS 握手/hello/尺寸上限/尾窗/网关查询标记、device-id 行为、语音会话状态机/音频链路/listen stop 收尾/abort/网关帧分流、设备工具表与工具执行、会话工具注入/执行/回填闭环（H9）、TLS1.2 静态 RSA / TLS1.3 CHACHA20 正反向握手 |

维护者改动任一契约条目时的步骤：

1. 改本文件（条目 + 依据）；
2. 改对应测试（先红后绿）；
3. 若属于 `AGENTS.md` 第 1 节所列不可破坏项，同步更新 `AGENTS.md`；
4. PR 描述写明受影响的 crate 与验收清单勾选结果。