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

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Default)]
pub struct Features {
    #[serde(default)]
    pub mcp: bool,
    #[serde(default)]
    pub aec: bool,
    #[serde(default, flatten)]
    pub extra: serde_json::Map<String, serde_json::Value>,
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

    #[test]
    fn parses_device_hello_as_sent_by_xiaohong() {
        // 取自小鸿 mongoose_protocol.c mg_build_hello 的真实报文形状
        let raw = r#"{"type":"hello","version":1,"features":{"mcp":true,"aec":false},
                      "audio_params":{"format":"opus","sample_rate":16000,"channels":1,"frame_duration":40}}"#;
        let msg: ClientMessage = serde_json::from_str(raw).unwrap();
        match msg {
            ClientMessage::Hello(h) => {
                assert_eq!(h.version, 1);
                assert!(h.features.mcp);
                let p = h.audio_params.unwrap();
                assert_eq!(
                    (p.sample_rate, p.channels, p.frame_duration),
                    (16000, 1, 40)
                );
            }
            other => panic!("应为 Hello: {other:?}"),
        }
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

    /// 契约 C4：未建模的 `server` 文本类型走 `Unknown` 分支（前向兼容，不 panic）。
    #[test]
    fn unmodeled_server_type_parses_as_unknown() {
        let m: ClientMessage = serde_json::from_str(r#"{"type":"server"}"#).unwrap();
        assert_eq!(m, ClientMessage::Unknown);
        let m: ServerMessage = serde_json::from_str(r#"{"type":"server"}"#).unwrap();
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
