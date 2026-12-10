//! WebSocket 文本消息（JSON）。
//!
//! 上行（设备→服务端）：hello / abort / listen / iot / mcp / server / ping
//! 下行（服务端→设备）：hello / stt / tts / llm / iot / mcp
//!
//! 用 `#[serde(tag = "type")]` 直接映射 `type` 字段，避免上游那种靠字典派发的隐式分发。
//! 未知 type 归入 `Unknown`，便于前向兼容与日志观察。

use serde::{Deserialize, Serialize};
use xz_core::audio::AudioParams;

use crate::iot::{IotDownlink, IotUplink};
use crate::mcp::JsonRpc;

/// 上行消息。
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(tag = "type", rename_all = "lowercase")]
pub enum ClientMessage {
    Hello(Hello),
    Abort(Abort),
    Listen(Listen),
    Iot(IotUplink),
    Mcp(Mcp),
    Ping(Ping),
    /// `type=server`：管理端控制消息（见 [`ServerControl`]）。显式建模而非归入 `Unknown`，
    /// 避免把「已知协议类型」和「未知前向兼容类型」混在一起（Issue #10 第 3 项）。
    Server(ServerControl),
    #[serde(other)]
    Unknown,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Default)]
pub struct Hello {
    #[serde(default)]
    pub version: u8,
    #[serde(default)]
    pub transport: String,
    #[serde(default)]
    pub audio_params: Option<AudioParams>,
    #[serde(default)]
    pub features: Features,
}

/// 设备 hello 上报的能力集。
///
/// **只按设备声明的字段判定能力**，不得按设备型号推断：
/// 小鸿（WS63/CI1302）只声明 `text_delta`/`text_sentence`
/// （`mongoose_protocol.c:221-238`、`ws_tls_protocol.c:107-124`），**不声明 `mcp`、不声明 `aec`**；
/// 服务端若假设 `mcp` 能力就会给设备下发它不处理的工具列表（`protocol.c:154-162` 无调用点）。
/// ESP32 小智设备则常声明 `mcp:true`/`aec:true`。
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Default)]
pub struct Features {
    /// 服务端逐句下发 `stt`/`tts` 增量文本。小鸿固定声明 true。
    #[serde(default)]
    pub text_delta: bool,
    /// 服务端按句切分 TTS（`tts/sentence_start|sentence_end`）。小鸿固定声明 true。
    #[serde(default)]
    pub text_sentence: bool,
    #[serde(default)]
    pub mcp: bool,
    #[serde(default)]
    pub aec: bool,
    #[serde(default, flatten)]
    pub extra: serde_json::Map<String, serde_json::Value>,
}

impl Features {
    /// 设备是否声明 `stt`/`tts` 增量文本能力（`text_delta`）。
    pub fn supports_text_delta(&self) -> bool {
        self.text_delta
    }

    /// 设备是否声明按句切分的 TTS 能力（`text_sentence`）。
    pub fn supports_text_sentence(&self) -> bool {
        self.text_sentence
    }

    /// 设备是否声明 MCP 工具调用能力。**未声明时不得下发 `mcp` 消息**。
    pub fn supports_mcp(&self) -> bool {
        self.mcp
    }

    /// 设备是否声明服务端 AEC 能力。
    pub fn supports_aec(&self) -> bool {
        self.aec
    }

    /// 是否是「仅文本增量 + 按句 TTS」的最小能力画像（小鸿的实施形状）。
    ///
    /// 用于日志与断言：设备只声明 `text_delta`/`text_sentence` 且未声明 `mcp`/`aec`。
    /// 这只是**观察结果**，不能反过来当作能力来源——能力永远只看对应字段本身。
    pub fn is_text_only_profile(&self) -> bool {
        self.text_delta && self.text_sentence && !self.mcp && !self.aec
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Default)]
pub struct Abort {
    #[serde(default)]
    pub reason: Option<String>,
}

/// 设备侧的监听状态机指令，是协议里最容易实现错的一块。
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct Listen {
    pub state: ListenState,
    #[serde(default)]
    pub mode: ListenMode,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum ListenState {
    Start,
    Stop,
    Detect,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, Default)]
#[serde(rename_all = "lowercase")]
pub enum ListenMode {
    #[default]
    Auto,
    Manual,
    Realtime,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Default)]
pub struct Ping {}

/// mcp 帧体：外层固定 `{"type":"mcp","payload":<JSON-RPC>}`。payload 用松散 `Value`
/// 承载，因为设备回执的 JSON-RPC 变体多（result / error / 仅 method）。
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct Mcp {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub payload: Option<serde_json::Value>,
}

/// 管理端控制消息（manager-api → server），`type=server`。
///
/// 上游 `core/handle/textHandler/serverMessageHandler.py:18-91`：
/// 请求形如 `{"type":"server","action":"update_config"|"restart","content":{"secret":"..."}}`，
/// 应答形如 `{"type":"server","status":"success"|"error","message":"...","content":{"action":"..."}}`。
/// 注意：这是**管理端**消息，不是设备消息；设备侧不应发送，服务端收到也应只记日志。
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Default)]
pub struct ServerControl {
    /// `update_config` / `restart`。
    #[serde(default)]
    pub action: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub content: Option<ServerControlContent>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Default)]
pub struct ServerControlContent {
    /// 必须等于 `manager-api.secret`（上游 `serverMessageHandler.py:26-40`）。
    #[serde(default)]
    pub secret: String,
}

/// `type=server` 的应答体。
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Default)]
pub struct ServerControlAck {
    /// `success` / `error`。
    #[serde(default)]
    pub status: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub message: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub content: Option<ServerControlAction>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Default)]
pub struct ServerControlAction {
    #[serde(default)]
    pub action: String,
}

/// 下行消息。
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(tag = "type", rename_all = "lowercase")]
pub enum ServerMessage {
    Hello(ServerHello),
    Stt(TextPayload),
    Tts(Tts),
    Llm(Llm),
    Iot(IotDownlink),
    Mcp(Mcp),
    /// `type=server` 的应答（见 [`ServerControlAck`]）；同样显式建模。
    Server(ServerControlAck),
    #[serde(other)]
    Unknown,
}

impl ServerMessage {
    /// 用 JSON-RPC 报文构造 mcp 下行帧，避免调用方手拼 `{"type":"mcp","payload":...}`。
    pub fn mcp(payload: serde_json::Value) -> Self {
        ServerMessage::Mcp(Mcp {
            payload: Some(payload),
        })
    }

    /// 用 [`JsonRpc`] 构造 mcp 下行帧。
    pub fn jsonrpc(rpc: JsonRpc) -> Self {
        Self::mcp(rpc.into_value())
    }
}

/// 下行 server hello。
///
/// `type` 由 [`ServerMessage`] 的 `#[serde(tag = "type")]` 输出，结构体**不得**再带
/// `type` 字段——否则序列化会产出重复键（`{"type":"hello","type":"hello",...}`），
/// 设备端 cJSON 取最后值虽能容忍，但属于无效 JSON 语义。
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct ServerHello {
    #[serde(default)]
    pub version: u8,
    #[serde(default)]
    pub transport: String,
    #[serde(default)]
    pub session_id: String,
    #[serde(default)]
    pub audio_params: Option<AudioParams>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct TextPayload {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub text: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_id: Option<String>,
}

/// TTS 控制/文本帧：state ∈ start | sentence_start | sentence_end | stop。
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct Tts {
    pub state: TtsState,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub text: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_id: Option<String>,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum TtsState {
    Start,
    SentenceStart,
    SentenceEnd,
    Stop,
}

/// LLM 表情帧：text 为 emoji。
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct Llm {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub text: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub emotion: Option<String>,
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 契约 C1：小鸿 hello 的真实线上形状（知识文档 §3.2，逐字节取自
    /// `mongoose_protocol.c:221-238` / `ws_tls_protocol.c:107-124` 两版完全一致的报文）。
    ///
    /// 关键事实：`features` **只有** `text_delta`/`text_sentence`，不含 `mcp`、不含 `aec`；
    /// `audio_params` 固定 16000Hz/1ch/opus/40ms。
    #[test]
    fn parses_device_hello_as_sent_by_xiaohong() {
        const XIAOHONG_HELLO: &str = r#"{"type":"hello","version":1,"features":{"text_delta":true,"text_sentence":true},"transport":"websocket","audio_params":{"format":"opus","sample_rate":16000,"channels":1,"frame_duration":40}}"#;
        let msg: ClientMessage = serde_json::from_str(XIAOHONG_HELLO).unwrap();
        match msg {
            ClientMessage::Hello(h) => {
                assert_eq!(h.version, 1);
                assert_eq!(h.transport, "websocket");
                // 能力判定只看设备声明，不得假设 mcp/aec
                assert!(h.features.supports_text_delta(), "小鸿声明 text_delta");
                assert!(
                    h.features.supports_text_sentence(),
                    "小鸿声明 text_sentence"
                );
                assert!(!h.features.supports_mcp(), "小鸿不声明 mcp，服务端不得假设");
                assert!(!h.features.supports_aec(), "小鸿不声明 aec，服务端不得假设");
                assert!(
                    h.features.is_text_only_profile(),
                    "小鸿的能力画像就是仅文本增量"
                );
                let p = h.audio_params.unwrap();
                assert_eq!(
                    (p.sample_rate, p.channels, p.frame_duration),
                    (16000, 1, 40)
                );
                assert_eq!(p.format, "opus");
            }
            other => panic!("应为 Hello: {other:?}"),
        }
    }

    /// 契约 C1 补：ESP32 设备会声明 `mcp`/`aec`，此时能力判定必须为真——
    /// 证明判定依据是字段本身，而不是「所有设备都是小鸿」的硬编码。
    #[test]
    fn esp32_hello_declaring_mcp_and_aec_is_recognised() {
        let raw = r#"{"type":"hello","version":1,"features":{"text_delta":true,"text_sentence":true,"mcp":true,"aec":true},
                      "transport":"websocket",
                      "audio_params":{"format":"opus","sample_rate":24000,"channels":1,"frame_duration":60}}"#;
        let ClientMessage::Hello(h) = serde_json::from_str(raw).unwrap() else {
            panic!("应为 Hello");
        };
        assert!(h.features.supports_mcp());
        assert!(h.features.supports_aec());
        assert!(!h.features.is_text_only_profile());
        assert_eq!(h.audio_params.unwrap().frame_duration, 60);
    }

    /// 缺 `features` 的设备（老固件）解析为「全部不支持」，不得 panic 也不得默认放开能力。
    #[test]
    fn hello_without_features_grants_no_capability() {
        let ClientMessage::Hello(h) = serde_json::from_str::<ClientMessage>(
            r#"{"type":"hello","version":1,"transport":"websocket"}"#,
        )
        .unwrap() else {
            panic!("应为 Hello");
        };
        assert_eq!(h.features, Features::default());
        assert!(!h.features.supports_mcp());
        assert!(!h.features.supports_aec());
        assert!(!h.features.supports_text_delta());
        assert!(!h.features.supports_text_sentence());
    }

    #[test]
    fn parses_all_listen_states_with_default_mode() {
        for (raw, expect) in [
            (r#"{"type":"listen","state":"start"}"#, ListenState::Start),
            (r#"{"type":"listen","state":"stop"}"#, ListenState::Stop),
            (r#"{"type":"listen","state":"detect"}"#, ListenState::Detect),
        ] {
            let ClientMessage::Listen(l) = serde_json::from_str(raw).unwrap() else {
                panic!()
            };
            assert_eq!(l.state, expect);
            assert_eq!(l.mode, ListenMode::Auto, "缺省 mode 应为 auto");
        }
    }

    #[test]
    fn serializes_tts_and_llm_frames_for_device() {
        let tts = ServerMessage::Tts(Tts {
            state: TtsState::SentenceStart,
            text: Some("你好".into()),
            session_id: None,
        });
        let json = serde_json::to_string(&tts).unwrap();
        assert!(json.contains("\"type\":\"tts\""), "{json}");
        assert!(json.contains("\"state\":\"sentence_start\""), "{json}");

        let llm = ServerMessage::Llm(Llm {
            text: Some("😊".into()),
            emotion: Some("happy".into()),
        });
        let json = serde_json::to_string(&llm).unwrap();
        assert!(json.contains("\"type\":\"llm\""), "{json}");
    }

    #[test]
    fn unknown_type_does_not_fail_parsing() {
        let msg: ClientMessage = serde_json::from_str(r#"{"type":"future_feature"}"#).unwrap();
        assert_eq!(msg, ClientMessage::Unknown);
    }

    #[test]
    fn abort_reason_roundtrip() {
        let m: ClientMessage =
            serde_json::from_str(r#"{"type":"abort","reason":"wake_word_detected"}"#).unwrap();
        assert_eq!(
            m,
            ClientMessage::Abort(Abort {
                reason: Some("wake_word_detected".into())
            })
        );
    }

    /// 契约 C1：上行 `iot` / `mcp` / `ping` 三种类型必须可解析，未知字段不报错。
    #[test]
    fn parses_iot_mcp_and_ping_uplink_frames() {
        let iot: ClientMessage = serde_json::from_str(
            r#"{"type":"iot","descriptors":{"speaker":{"name":"扬声器"}},"states":{"speaker":{"volume":50}}}"#,
        )
        .unwrap();
        let ClientMessage::Iot(iot) = iot else {
            panic!("应为 Iot: {iot:?}");
        };
        assert_eq!(iot.parse_descriptors()[0].name, "扬声器");
        assert_eq!(iot.parse_states()[0].state["volume"], serde_json::json!(50));

        let mcp: ClientMessage =
            serde_json::from_str(r#"{"type":"mcp","payload":{"jsonrpc":"2.0","id":1}}"#).unwrap();
        let ClientMessage::Mcp(mcp) = mcp else {
            panic!("应为 Mcp: {mcp:?}");
        };
        assert!(mcp.payload.is_some());

        let ping: ClientMessage = serde_json::from_str(r#"{"type":"ping"}"#).unwrap();
        assert_eq!(ping, ClientMessage::Ping(Ping {}));
    }

    /// 契约 C2：下行 `stt` 必须携带 text，并透传 session_id。
    #[test]
    fn parses_stt_downlink_with_text_and_session() {
        let m: ServerMessage =
            serde_json::from_str(r#"{"type":"stt","text":"今天天气不错","session_id":"sess-1"}"#)
                .unwrap();
        let ServerMessage::Stt(p) = m else {
            panic!("应为 Stt: {m:?}");
        };
        assert_eq!(p.text.as_deref(), Some("今天天气不错"));
        assert_eq!(p.session_id.as_deref(), Some("sess-1"));
    }

    /// 契约 C3：下行 `tts.state` 只允许 start / sentence_start / sentence_end / stop。
    #[test]
    fn parses_all_tts_states_downlink() {
        for (raw, expect) in [
            (r#"{"type":"tts","state":"start"}"#, TtsState::Start),
            (
                r#"{"type":"tts","state":"sentence_start","text":"你好"}"#,
                TtsState::SentenceStart,
            ),
            (
                r#"{"type":"tts","state":"sentence_end","text":"你好"}"#,
                TtsState::SentenceEnd,
            ),
            (r#"{"type":"tts","state":"stop"}"#, TtsState::Stop),
        ] {
            let m: ServerMessage = serde_json::from_str(raw).unwrap();
            let ServerMessage::Tts(t) = m else {
                panic!("应为 Tts: {m:?}");
            };
            assert_eq!(t.state, expect, "raw={raw}");
        }
        // 非法 state 必须被拒绝，而不是静默落到某个默认值
        assert!(
            serde_json::from_str::<ServerMessage>(r#"{"type":"tts","state":"bogus"}"#).is_err()
        );
    }

    /// Issue #10 第 3 项：`type=server` 是**已知**的管理端类型，必须显式建模而不是落进 `Unknown`。
    #[test]
    fn server_control_type_is_modeled_explicitly() {
        let m: ClientMessage = serde_json::from_str(
            r#"{"type":"server","action":"update_config","content":{"secret":"s3cret"}}"#,
        )
        .unwrap();
        match m {
            ClientMessage::Server(control) => {
                assert_eq!(control.action, "update_config");
                assert_eq!(
                    control
                        .content
                        .as_ref()
                        .map(|content| content.secret.as_str()),
                    Some("s3cret")
                );
            }
            other => panic!("expected ClientMessage::Server, got {other:?}"),
        }
        // 只有缺省字段时也必须能解析（上游 restart 分支不带 content）
        let m: ClientMessage =
            serde_json::from_str(r#"{"type":"server","action":"restart"}"#).unwrap();
        assert_eq!(
            m,
            ClientMessage::Server(ServerControl {
                action: "restart".to_owned(),
                content: None
            })
        );
    }

    /// 应答方向同样显式建模，并保证 type 只出现一次。
    #[test]
    fn server_control_ack_round_trips() {
        let ack = ServerMessage::Server(ServerControlAck {
            status: "success".to_owned(),
            message: None,
            content: Some(ServerControlAction {
                action: "update_config".to_owned(),
            }),
        });
        let text = serde_json::to_string(&ack).unwrap();
        assert_eq!(
            text,
            r#"{"type":"server","status":"success","content":{"action":"update_config"}}"#
        );
        assert_eq!(serde_json::from_str::<ServerMessage>(&text).unwrap(), ack);
    }

    /// 真正未知的类型仍走 `Unknown`（前向兼容，不 panic）。
    #[test]
    fn genuinely_unknown_type_still_parses_as_unknown() {
        let m: ClientMessage = serde_json::from_str(r#"{"type":"brand_new_type"}"#).unwrap();
        assert_eq!(m, ClientMessage::Unknown);
        let m: ServerMessage = serde_json::from_str(r#"{"type":"brand_new_type"}"#).unwrap();
        assert_eq!(m, ServerMessage::Unknown);
    }
    #[test]
    fn server_hello_serializes_type_exactly_once() {
        // 回归：结构体自带 type 字段时，enum tag 与字段重复输出
        // → {"type":"hello","type":"hello",...}，设备端 cJSON 取最后值虽能容忍，但语义无效。
        let hello = ServerMessage::Hello(ServerHello {
            version: 1,
            transport: "websocket".into(),
            session_id: "sess-1".into(),
            audio_params: Some(AudioParams {
                sample_rate: 16000,
                channels: 1,
                frame_duration: 40,
                format: "opus".into(),
            }),
        });
        let json = serde_json::to_string(&hello).unwrap();
        assert_eq!(
            json.matches("\"type\"").count(),
            1,
            "server hello 只允许一个 type 键: {json}"
        );
        // 也必须能按同一结构反序列化（设备侧回放用例）
        let back: ServerMessage = serde_json::from_str(&json).unwrap();
        assert_eq!(back, hello);
    }
}
