//! 配置模型：与上游 `config.yaml` 对齐的子集。
//!
//! 设计取舍：
//! - 上游用 `selected_module` + 同名节（ASR/TTS/LLM/...）按 `type` 动态分发。
//!   Rust 侧用 `ProviderConfig { name, kind, extra }` 保留同样的"名称→类型→参数"三段式，
//!   以便直接读旧配置，而不是发明新格式。
//! - 只有服务运行必需字段是强类型的，provider 私有参数留在 `serde_json::Value`，
//!   由各 provider 自行反序列化（与上游 `config[name]` 取值等价）。

use serde::{Deserialize, Serialize};

use crate::audio::AudioParams;

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct Config {
    pub server: ServerConfig,
    #[serde(default, rename = "selected_module")]
    pub selected_module: SelectedModule,
    #[serde(default, rename = "ASR")]
    pub asr: ProviderTable,
    #[serde(default, rename = "TTS")]
    pub tts: ProviderTable,
    #[serde(default, rename = "LLM")]
    pub llm: ProviderTable,
    #[serde(default, rename = "VAD")]
    pub vad: ProviderTable,
    #[serde(default, rename = "Memory")]
    pub memory: ProviderTable,
    #[serde(default, rename = "Intent")]
    pub intent: ProviderTable,
    #[serde(default)]
    pub xiaozhi: XiaozhiConfig,
    /// 无语音输入多久后断开（秒），上游默认 120。
    #[serde(default = "default_idle")]
    pub close_connection_no_voice_time: u64,
}

fn default_idle() -> u64 {
    120
}

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct ServerConfig {
    #[serde(default = "default_ip")]
    pub ip: String,
    #[serde(default = "default_port")]
    pub port: u16,
    #[serde(default = "default_http_port")]
    pub http_port: u16,
    #[serde(default)]
    pub websocket: Option<String>,
    #[serde(default = "default_timezone")]
    pub timezone_offset: String,
    #[serde(default)]
    pub auth_key: Option<String>,
    #[serde(default)]
    pub auth: AuthConfig,
    #[serde(default)]
    pub mqtt_gateway: Option<String>,
    #[serde(default)]
    pub mqtt_signature_key: Option<String>,
}

fn default_ip() -> String {
    "0.0.0.0".into()
}
fn default_port() -> u16 {
    8000
}
fn default_http_port() -> u16 {
    8003
}
fn default_timezone() -> String {
    "+8".into()
}

#[derive(Debug, Clone, Default, Deserialize, Serialize)]
pub struct AuthConfig {
    #[serde(default)]
    pub enabled: bool,
    #[serde(default)]
    pub allowed_devices: Vec<String>,
    #[serde(default)]
    pub expire_seconds: Option<i64>,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct XiaozhiConfig {
    #[serde(default = "default_type")]
    pub r#type: String,
    #[serde(default = "default_version")]
    pub version: u8,
    #[serde(default = "default_transport")]
    pub transport: String,
    #[serde(default = "AudioParams::default_esp32")]
    pub audio_params: AudioParams,
    /// 下行二进制帧协议版本（1=裸 opus / 2=16B 头 / 3=4B 头），通过 OTA 下发。
    ///
    /// 小鸿固件读取 `websocket.version` 后按该值收发；缺省时下发 1（设备默认值），
    /// 与上游 Python 不带该字段时的设备行为一致。
    #[serde(default = "default_websocket_protocol_version")]
    pub websocket_protocol_version: u8,
}

fn default_type() -> String {
    "hello".into()
}
fn default_version() -> u8 {
    1
}
fn default_transport() -> String {
    "websocket".into()
}
fn default_websocket_protocol_version() -> u8 {
    1
}

impl AudioParams {
    pub fn default_esp32() -> Self {
        Self {
            sample_rate: 24000,
            channels: 1,
            frame_duration: 60,
            format: "opus".into(),
        }
    }
}

impl Default for XiaozhiConfig {
    fn default() -> Self {
        Self {
            r#type: default_type(),
            version: default_version(),
            transport: default_transport(),
            audio_params: AudioParams::default_esp32(),
            websocket_protocol_version: default_websocket_protocol_version(),
        }
    }
}

#[derive(Debug, Clone, Default, Deserialize, Serialize)]
pub struct SelectedModule {
    #[serde(default, rename = "VAD")]
    pub vad: String,
    #[serde(default, rename = "ASR")]
    pub asr: String,
    #[serde(default, rename = "LLM")]
    pub llm: String,
    #[serde(default, rename = "VLLM")]
    pub vllm: String,
    #[serde(default, rename = "TTS")]
    pub tts: String,
    #[serde(default, rename = "Memory")]
    pub memory: String,
    #[serde(default, rename = "Intent")]
    pub intent: String,
}

/// 上游 `ASR:` 等小节：以「配置名」为 key，值为含 `type` 的映射。
///
/// 用 newtype 包一层而非裸 type alias：Rust 的孤儿规则不允许给外部类型加 inherent impl。
#[derive(Debug, Clone, Default, Deserialize, Serialize)]
#[serde(transparent)]
pub struct ProviderTable(pub std::collections::BTreeMap<String, ProviderEntry>);

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct ProviderEntry {
    pub r#type: String,
    #[serde(flatten)]
    pub extra: serde_json::Map<String, serde_json::Value>,
}

impl ProviderTable {
    pub fn new() -> Self {
        Self(Default::default())
    }

    /// 按 `selected_module` 里给出的配置名取条目（与上游 initialize_modules 的取法一致）。
    pub fn select(&self, name: &str) -> Option<&ProviderEntry> {
        if name.is_empty() {
            None
        } else {
            self.0.get(name)
        }
    }

    pub fn insert(&mut self, name: String, entry: ProviderEntry) {
        self.0.insert(name, entry);
    }

    /// 表中已有的配置名（按字典序）。用于「未知配置名」报错时列出可用值，
    /// 与上游 `initialize_modules` 只按名取子配置、失败时无提示的行为相反。
    pub fn names(&self) -> Vec<&str> {
        self.0.keys().map(String::as_str).collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const SAMPLE: &str = r#"
server:
  ip: 0.0.0.0
  port: 8000
  http_port: 8003
  auth:
    enabled: true
    allowed_devices: ["11:22:33:44:55:66"]
xiaozhi:
  type: hello
  version: 1
  transport: websocket
  audio_params:
    format: opus
    sample_rate: 16000
    channels: 1
    frame_duration: 40
selected_module:
  VAD: SileroVAD
  ASR: FunASR
  LLM: ChatGLMLLM
  TTS: EdgeTTS
  Memory: nomem
  Intent: function_call
VAD:
  SileroVAD:
    type: silero
    threshold: 0.5
ASR:
  FunASR:
    type: fun_local
    model_dir: models/SenseVoiceSmall
TTS:
  EdgeTTS:
    type: edge
    voice: zh-CN-XiaoxiaoNeural
"#;

    #[test]
    fn parses_upstream_like_config() {
        let cfg: Config = serde_yaml_test::from_str(SAMPLE);
        assert_eq!(cfg.server.port, 8000);
        assert!(cfg.server.auth.enabled);
        assert_eq!(cfg.selected_module.tts, "EdgeTTS");
        let tts = cfg.tts.select("EdgeTTS").expect("EdgeTTS 应存在");
        assert_eq!(tts.r#type, "edge");
        assert_eq!(tts.extra.get("voice").unwrap(), "zh-CN-XiaoxiaoNeural");
        assert_eq!(cfg.xiaozhi.audio_params.sample_rate, 16000);
        assert_eq!(cfg.xiaozhi.audio_params.frame_duration, 40);
    }
}

#[cfg(test)]
mod serde_yaml_test {
    pub fn from_str<T: serde::de::DeserializeOwned>(s: &str) -> T {
        serde_yaml::from_str(s).expect("配置解析失败")
    }
}
