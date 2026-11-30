//! WebSocket 文本消息（JSON）。
//!
//! 上行（设备→服务端）：hello / abort / listen / iot / mcp / server / ping
//! 下行（服务端→设备）：hello / stt / tts / llm / iot / mcp
//!
//! 用 `#[serde(tag = "type")]` 直接映射 `type` 字段，避免上游那种靠字典派发的隐式分发。
//! 未知 type 归入 `Unknown`，便于前向兼容与日志观察。

use serde::{Deserialize, Serialize};
use xz_core::audio::AudioParams;

/// 上行消息。
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(tag = "type", rename_all = "lowercase")]
pub enum ClientMessage {
    Hello(Hello),
    Abort(Abort),
    Listen(Listen),
    Iot(Iot),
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

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct Iot {
    #[serde(default)]
    pub descriptors: Option<serde_json::Value>,
    #[serde(default)]
    pub states: Option<serde_json::Value>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct Mcp {
    #[serde(default)]
    pub payload: Option<serde_json::Value>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Default)]
pub struct Ping {}

/// 下行消息。
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(tag = "type", rename_all = "lowercase")]
pub enum ServerMessage {
    Hello(ServerHello),
    Stt(TextPayload),
    Tts(Tts),
    Llm(Llm),
    Iot(Iot),
    Mcp(Mcp),
    #[serde(other)]
    Unknown,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct ServerHello {
    pub r#type: HelloType,
    #[serde(default)]
    pub version: u8,
    #[serde(default)]
    pub transport: String,
    #[serde(default)]
    pub session_id: String,
    #[serde(default)]
    pub audio_params: Option<AudioParams>,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum HelloType {
    Hello,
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
}
