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
    /// 可选下发的固件升级信息；缺省时 OTA 响应不带 `firmware` 键。
    #[serde(default)]
    pub firmware: Option<FirmwareConfig>,
    /// 可选的原生 TLS 监听（WSS）。缺省关闭，保持明文监听行为不变。
    #[serde(default)]
    pub tls: TlsConfig,
}

/// OTA 下发的固件条目（`server.firmware`）。
///
/// 字段与设备端解析约束一一对应（小鸿 `ota.c:568-602`）：`size` 必须为正整数、
/// `sha256` 必须恰 64 位十六进制，否则设备**整包解析失败**。校验逻辑在
/// `xz_protocol::ota::Firmware::validate`（protocol 层持有协议规则，`xz-core` 不得反向依赖），
/// 此处只承载配置模型。
#[derive(Debug, Clone, Default, Deserialize, Serialize)]
pub struct FirmwareConfig {
    #[serde(default)]
    pub version: String,
    #[serde(default)]
    pub url: String,
    #[serde(default)]
    pub size: Option<u64>,
    #[serde(default)]
    pub sha256: Option<String>,
}

/// 原生 TLS（WSS）监听配置。
///
/// 小鸿按 URL 判据走两条通路（`docs/knowledge/03` §5.1）：
/// - 命中判据（第一代 `/xiaozhi/` 等、SE `atomvoice`）→ **TLS 1.2 + 纯 RSA**：
///   其链接的 SDK mbedtls 3.1.0 把 ECDHE-RSA 套件 `#undef` 掉了
///   （`BUILD.gn:229-231`、`tls_mbed.h:24-60`），只剩 `TLS_RSA_WITH_*`；
/// - 未命中（自有域名等）→ **TLS 1.3**，仅 `TLS_CHACHA20_POLY1305_SHA256`。
///
/// rustls 不实现静态 RSA 套件，因此只能走 OpenSSL。
#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct TlsConfig {
    /// 是否启用 TLS 监听。缺省 `false`：保持与上游一致的明文监听。
    #[serde(default)]
    pub enabled: bool,
    /// PEM 证书链路径（**必须包含中间证书**，设备只内嵌 3 根根 CA 且严格校验主机名）。
    #[serde(default)]
    pub cert: Option<String>,
    /// PEM 私钥路径。
    #[serde(default)]
    pub key: Option<String>,
    /// 最低 TLS 协议版本，缺省 `1.2`（不要只开 1.3）。
    #[serde(default = "default_tls_min_version")]
    pub min_version: String,
    /// 覆盖 OpenSSL cipher list；缺省使用内置的「静态 RSA + 常规套件」清单。
    #[serde(default)]
    pub cipher_list: Option<String>,
}

fn default_tls_min_version() -> String {
    "1.2".into()
}

impl Default for TlsConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            cert: None,
            key: None,
            min_version: default_tls_min_version(),
            cipher_list: None,
        }
    }
}

/// TLS 配置的静态校验错误。
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum TlsConfigError {
    #[error("server.tls.enabled=true 时必须配置 server.tls.cert")]
    MissingCert,
    #[error("server.tls.enabled=true 时必须配置 server.tls.key")]
    MissingKey,
    #[error("server.tls.min_version 只支持 \"1.2\" 或 \"1.3\"，实际为 {0}")]
    UnsupportedMinVersion(String),
}

impl TlsConfig {
    /// 启用状态下必须给出证书与私钥路径，且协议下限只接受 1.2 / 1.3。
    ///
    /// 缺省（未启用）时一律视为合法——不因未启用的配置阻断服务启动。
    pub fn validate(&self) -> Result<(), TlsConfigError> {
        if !self.enabled {
            return Ok(());
        }
        if self.cert.as_deref().unwrap_or_default().trim().is_empty() {
            return Err(TlsConfigError::MissingCert);
        }
        if self.key.as_deref().unwrap_or_default().trim().is_empty() {
            return Err(TlsConfigError::MissingKey);
        }
        if self.min_version != "1.2" && self.min_version != "1.3" {
            return Err(TlsConfigError::UnsupportedMinVersion(
                self.min_version.clone(),
            ));
        }
        Ok(())
    }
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

    /// 契约 F2：`server.firmware` 为可选增项，缺省不出现；配置后逐字段可读。
    #[test]
    fn firmware_config_is_optional_and_parsed_when_present() {
        let cfg: Config = serde_yaml_test::from_str(SAMPLE);
        assert!(cfg.server.firmware.is_none(), "未配置时不得产生空固件条目");

        const WITH_FW: &str = r#"
server:
  firmware:
    version: "3.0.2"
    url: https://api.example.com/firmware/3.0.2_ota.bin
    size: 1048576
    sha256: 9f86d081884c7d659a2feaa0c55ad015a3bf4f1b2b0b822cd15d6c15b0f00a08
"#;
        let cfg: Config = serde_yaml_test::from_str(WITH_FW);
        let fw = cfg.server.firmware.expect("应解析出 firmware 配置");
        assert_eq!(fw.version, "3.0.2");
        assert_eq!(fw.url, "https://api.example.com/firmware/3.0.2_ota.bin");
        assert_eq!(fw.size, Some(1_048_576));
        assert_eq!(fw.sha256.as_deref().map(str::len), Some(64));
    }

    /// 契约 F3：TLS 监听缺省关闭，不改变既有明文监听行为。
    #[test]
    fn tls_is_disabled_by_default() {
        let cfg: Config = serde_yaml_test::from_str(SAMPLE);
        assert!(!cfg.server.tls.enabled);
        assert_eq!(cfg.server.tls.min_version, "1.2");
        assert!(cfg.server.tls.cert.is_none());
        assert_eq!(cfg.server.tls.validate(), Ok(()), "未启用时不阻断启动");
    }

    /// 契约 F3：启用 TLS 必须同时给出 cert/key，且协议下限只能是 1.2/1.3。
    #[test]
    fn tls_enabled_requires_cert_and_key() {
        let mut tls = TlsConfig {
            enabled: true,
            ..Default::default()
        };
        assert_eq!(tls.validate(), Err(TlsConfigError::MissingCert));
        tls.cert = Some("/etc/xz/fullchain.pem".into());
        assert_eq!(tls.validate(), Err(TlsConfigError::MissingKey));
        tls.key = Some("/etc/xz/privkey.pem".into());
        assert_eq!(tls.validate(), Ok(()));

        tls.min_version = "1.0".into();
        assert_eq!(
            tls.validate(),
            Err(TlsConfigError::UnsupportedMinVersion("1.0".into())),
            "只允许 1.2 / 1.3"
        );
    }

    /// 契约 F1：仓库自带的 `config/config.yaml` 必须能被当前模型解析，
    /// 防止示例配置与配置模型漂移（新增字段后忘记同步示例即在此失败）。
    #[test]
    fn repository_sample_config_parses() {
        let path = concat!(env!("CARGO_MANIFEST_DIR"), "/../../config/config.yaml");
        let raw = std::fs::read_to_string(path).expect("config/config.yaml 必须存在");
        let cfg: Config = serde_yaml::from_str(&raw).expect("config/config.yaml 必须可解析");
        assert!(!cfg.server.tls.enabled, "示例配置缺省不启用 TLS");
        assert_eq!(cfg.server.tls.min_version, "1.2", "示例必须是 TLS1.2 下限");
        assert!(cfg.server.firmware.is_none(), "示例配置缺省不下发固件");
        assert_eq!(cfg.server.port, 8000);
    }
}

#[cfg(test)]
mod serde_yaml_test {
    pub fn from_str<T: serde::de::DeserializeOwned>(s: &str) -> T {
        serde_yaml::from_str(s).expect("配置解析失败")
    }
}
