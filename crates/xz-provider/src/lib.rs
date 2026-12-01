//! xz-provider: 能力抽象（ASR / LLM / TTS / VAD）+ 可插拔 provider 注册表。
//!
//! 上游用 `selected_module.<X>: <配置名>` + `<X>:<配置名>: {type: ...}` 两级寻址，
//! 再反射式实例化。Rust 没有反射，因此改为「注册表 + 构造器函数」：
//! 每个 provider 模块用 `#[async_trait]` 实现 trait，并在本文件里按 `type` 登记工厂。
//!
//! 入口是四个 `build_*`（以及一次构建全部四类的 [`build_all`]）：
//! - 配置名不存在 / `type` 未注册 → `Error::Provider`（含可用配置名、已注册类型）；
//! - 绝不返回 `Ok(None)` 静默跳过（验收项：未知配置名启动即失败）。

pub mod asr;
pub mod codec;
pub mod config_ext;
pub mod factory;
pub mod fixtures;
pub mod llm;
pub mod registry;
pub mod tts;
pub mod vad;

pub use factory::{build_session_providers, ProviderBundle};

use async_trait::async_trait;
use xz_core::config::Config;
use xz_core::Result;

/// 一句话识别接口。
#[async_trait]
pub trait Asr: Send + Sync {
    /// 送入一帧 PCM（16bit 单声道），返回已确定的文本片段（可能为空）。
    async fn feed(&mut self, pcm: &[i16]) -> Result<Option<String>>;
    /// 语音结束后冲刷剩余识别结果。引擎不可用/未返回文本时必须报错，不得返回空串。
    async fn finish(&mut self) -> Result<Option<String>>;
    fn sample_rate(&self) -> u32;
}

/// 对话生成接口。
#[async_trait]
pub trait Llm: Send + Sync {
    /// 流式生成：逐段吐 token（已按 TTS 可读的粒度聚合）。
    async fn stream(
        &mut self,
        system_prompt: &str,
        history: &[Message],
        tools: &[ToolSpec],
    ) -> Result<Box<dyn LlmStream>>;
}

#[async_trait]
pub trait LlmStream: Send {
    async fn next_chunk(&mut self) -> Result<Option<LlmChunk>>;
}

#[derive(Debug, Clone, PartialEq)]
pub enum LlmChunk {
    Text(String),
    ToolCall(ToolCall),
    Done,
}

#[derive(Debug, Clone, PartialEq)]
pub struct ToolCall {
    pub id: String,
    pub name: String,
    pub arguments: serde_json::Value,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Message {
    pub role: Role,
    pub content: String,
    /// `role=tool` 时对应 assistant 轮次里 tool_call 的 id；其他角色为 `None`。
    /// 缺失会导致 OpenAI 兼容接口 400，因此必须显式携带。
    pub tool_call_id: Option<String>,
    /// assistant 轮次发起的工具调用（`role=assistant` 时序列化为 `tool_calls`）。
    pub tool_calls: Vec<ToolCall>,
}

impl Message {
    pub fn new(role: Role, content: impl Into<String>) -> Self {
        Self {
            role,
            content: content.into(),
            tool_call_id: None,
            tool_calls: Vec::new(),
        }
    }

    pub fn system(content: impl Into<String>) -> Self {
        Self::new(Role::System, content)
    }

    pub fn user(content: impl Into<String>) -> Self {
        Self::new(Role::User, content)
    }

    pub fn assistant(content: impl Into<String>) -> Self {
        Self::new(Role::Assistant, content)
    }

    /// 带工具调用的 assistant 轮次。
    pub fn assistant_tool_calls(content: impl Into<String>, tool_calls: Vec<ToolCall>) -> Self {
        Self {
            role: Role::Assistant,
            content: content.into(),
            tool_call_id: None,
            tool_calls,
        }
    }

    /// 工具执行结果回填。
    pub fn tool_result(call_id: impl Into<String>, content: impl Into<String>) -> Self {
        Self {
            role: Role::Tool,
            content: content.into(),
            tool_call_id: Some(call_id.into()),
            tool_calls: Vec::new(),
        }
    }

    /// 转成 OpenAI Chat Completions 的 message 对象。
    ///
    /// - `role=assistant` 且带 `tool_calls` 时输出 `tool_calls`（`arguments` 必须是字符串）；
    /// - `role=tool` 时输出 `tool_call_id`；
    /// - 其余角色只发 role/content。
    pub fn to_openai(&self) -> serde_json::Value {
        let role = self.role.as_str();
        match self.role {
            Role::Tool => serde_json::json!({
                "role": role,
                "content": self.content,
                "tool_call_id": self.tool_call_id.clone().unwrap_or_default(),
            }),
            Role::Assistant if !self.tool_calls.is_empty() => serde_json::json!({
                "role": role,
                "content": self.content,
                "tool_calls": self
                    .tool_calls
                    .iter()
                    .map(|c| serde_json::json!({
                        "id": c.id,
                        "type": "function",
                        "function": {
                            "name": c.name,
                            // OpenAI 要求 arguments 是 JSON 字符串，不是对象
                            "arguments": c.arguments.to_string(),
                        },
                    }))
                    .collect::<Vec<_>>(),
            }),
            _ => serde_json::json!({"role": role, "content": self.content}),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Role {
    System,
    User,
    Assistant,
    Tool,
}

impl Role {
    pub fn as_str(self) -> &'static str {
        match self {
            Role::System => "system",
            Role::User => "user",
            Role::Assistant => "assistant",
            Role::Tool => "tool",
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct ToolSpec {
    pub name: String,
    pub description: String,
    pub parameters: serde_json::Value,
}

/// 语音合成接口：输出 opus 帧（由调用方负责按 frame_duration 切分）。
#[async_trait]
pub trait Tts: Send + Sync {
    async fn synthesize(&mut self, text: &str, voice: Option<&str>) -> Result<Vec<Vec<u8>>>;
}

/// 语音活动检测。
///
/// `push` 返回 `Result`：模型加载/推理失败必须显式上报（验收项「模型不可用不产出空音频」），
/// 与上游 `silero.py` 里静默返回 False 的行为相反。
pub trait Vad: Send + Sync {
    /// 返回 (是否有语音, 是否为语音结束点)。
    fn push(&mut self, pcm: &[i16]) -> Result<(bool, bool)>;
    fn reset(&mut self);
    fn sample_rate(&self) -> u32;
}

/// 启动期构建好的四类 provider 实例，由 `xz-server` 的 `AppState` 持有。
pub struct Providers {
    pub vad: Box<dyn Vad>,
    pub asr: Box<dyn Asr>,
    pub llm: Box<dyn Llm>,
    pub tts: Box<dyn Tts>,
}

/// 出厂注册表：`type` 字符串与工厂的对应关系。
///
/// 别名（`openai` / `openai_compat`、`sherpa_onnx` / `sherpa_onnx_local`）保留上游配置名，
/// 使既有 `config.yaml` 不改写即可启动。
fn vad_registry() -> registry::Registry<Box<dyn Vad>> {
    let mut reg = registry::Registry::new();
    reg.register("silero", vad::silero::build);
    reg
}

fn asr_registry() -> registry::Registry<Box<dyn Asr>> {
    let mut reg = registry::Registry::new();
    // 上游 `SherpaOnnxLocal -> sherpa_onnx_local`；本仓库同时接受 `sherpa_onnx` / `sherpa-onnx`。
    reg.register("sherpa_onnx_local", asr::sherpa_onnx::build)
        .register("sherpa_onnx", asr::sherpa_onnx::build)
        .register("sherpa-onnx", asr::sherpa_onnx::build);
    reg
}

fn llm_registry() -> registry::Registry<Box<dyn Llm>> {
    let mut reg = registry::Registry::new();
    reg.register("openai_compat", llm::openai_compat::build)
        .register("openai", llm::openai_compat::build)
        // ollama 走 OpenAI 兼容端点（`/v1/chat/completions`），与上游 `ollama.py` 同构。
        .register("ollama", llm::openai_compat::build_ollama);
    reg
}

fn tts_registry() -> registry::Registry<Box<dyn Tts>> {
    let mut reg = registry::Registry::new();
    reg.register("edge", tts::edge::build);
    reg
}

pub fn build_vad(config: &Config) -> Result<Box<dyn Vad>> {
    vad_registry().build_required(&config.vad, &config.selected_module.vad, "VAD")
}

pub fn build_asr(config: &Config) -> Result<Box<dyn Asr>> {
    asr_registry().build_required(&config.asr, &config.selected_module.asr, "ASR")
}

pub fn build_llm(config: &Config) -> Result<Box<dyn Llm>> {
    llm_registry().build_required(&config.llm, &config.selected_module.llm, "LLM")
}

pub fn build_tts(config: &Config) -> Result<Box<dyn Tts>> {
    tts_registry().build_required(&config.tts, &config.selected_module.tts, "TTS")
}

/// 启动期一次性构建四类实例；任一失败即返回错误，由 `main` 打印后退出。
pub fn build_all(config: &Config) -> Result<Providers> {
    let providers = Providers {
        vad: build_vad(config)?,
        asr: build_asr(config)?,
        llm: build_llm(config)?,
        tts: build_tts(config)?,
    };
    tracing::debug!(
        vad = %config.selected_module.vad,
        asr = %config.selected_module.asr,
        llm = %config.selected_module.llm,
        tts = %config.selected_module.tts,
        "四类 provider 构建完成"
    );
    Ok(providers)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 从 YAML 片段构造 `Config`，避免每个测试重复拼 `serde_yaml::from_str`。
    fn cfg(yaml: &str) -> Config {
        serde_yaml::from_str(yaml).expect("测试配置应可解析")
    }

    fn llm_yaml(entry_type: &str, extra: &str) -> String {
        format!(
            r#"
server: {{}}
selected_module:
  LLM: Main
LLM:
  Main:
    type: {entry_type}
{extra}
"#
        )
    }

    #[test]
    fn builds_all_four_categories_from_config() {
        let dir = tempfile::tempdir().unwrap();
        let model_dir = dir.path().join("sherpa");
        std::fs::create_dir_all(&model_dir).unwrap();
        std::fs::write(model_dir.join("tokens.txt"), "a b c\n").unwrap();
        std::fs::write(model_dir.join("model.onnx"), b"fake").unwrap();
        let silero = dir.path().join("silero_vad.onnx");
        std::fs::write(&silero, b"fake onnx model").unwrap();

        let config = cfg(&format!(
            r#"
server: {{}}
selected_module:
  VAD: SileroVAD
  ASR: Sherpa
  LLM: Chat
  TTS: EdgeTTS
VAD:
  SileroVAD:
    type: silero
    model: {silero}
ASR:
  Sherpa:
    type: sherpa_onnx_local
    model_dir: {model_dir}
LLM:
  Chat:
    type: ollama
    model: qwen2.5:0.5b
TTS:
  EdgeTTS:
    type: edge
    voice: zh-CN-XiaoxiaoNeural
    trusted_client_token: test-token
"#,
            silero = silero.display(),
            model_dir = model_dir.display(),
        ));

        let providers = build_all(&config).expect("四类 provider 均应可构建");
        assert_eq!(providers.vad.sample_rate(), 16000);
        assert_eq!(providers.asr.sample_rate(), 16000);
    }

    #[test]
    fn llm_accepts_openai_and_ollama_types() {
        assert!(build_llm(&cfg(&llm_yaml(
            "openai_compat",
            "    base_url: https://api.openai.com/v1\n    model: gpt-4o-mini\n"
        )))
        .is_ok());
        assert!(build_llm(&cfg(&llm_yaml("openai", "    model: gpt-4o-mini\n"))).is_ok());
        assert!(build_llm(&cfg(&llm_yaml("ollama", "    model: qwen2.5\n"))).is_ok());
        // 缺 model 时必须在构造期报错，而不是等到请求阶段。
        assert!(build_llm(&cfg(&llm_yaml("ollama", ""))).is_err());
    }

    /// 验收 4×2：每类一个「未知 type → Error::Provider 且含已注册列表」用例。
    #[test]
    fn unknown_type_per_category_reports_registered_kinds() {
        let cases = [
            ("VAD", "silero"),
            ("ASR", "sherpa_onnx"),
            ("LLM", "openai"),
            ("TTS", "edge"),
        ];
        for (section, expected_kind) in cases {
            let yaml = format!(
                r#"
server: {{}}
selected_module:
  {section}: Slot
{section}:
  Slot:
    type: definitely_not_registered
"#
            );
            let config = cfg(&yaml);
            let err = match section {
                "VAD" => build_vad(&config).err(),
                "ASR" => build_asr(&config).err(),
                "LLM" => build_llm(&config).err(),
                "TTS" => build_tts(&config).err(),
                other => unreachable!("{other}"),
            }
            .unwrap_or_else(|| panic!("{section} 未知 type 必须报错"));
            assert!(matches!(err, xz_core::Error::Provider { .. }), "{err:?}");
            let msg = err.to_string();
            assert!(
                msg.contains("definitely_not_registered"),
                "{section} 错误应含未知 type: {msg}"
            );
            assert!(
                msg.contains(expected_kind),
                "{section} 错误应含已注册类型 {expected_kind}: {msg}"
            );
        }
    }

    /// 验收：selected_module 指向不存在的配置名 → 失败且报错含可用配置名。
    #[test]
    fn unknown_selected_name_fails_with_available_names() {
        let config = cfg(r#"
server: {}
selected_module:
  TTS: Ghost
TTS:
  EdgeTTS:
    type: edge
"#);
        let err = build_tts(&config).err().expect("未知配置名必须启动失败");
        assert!(matches!(err, xz_core::Error::Provider { .. }), "{err:?}");
        let msg = err.to_string();
        assert!(msg.contains("Ghost") && msg.contains("EdgeTTS"), "{msg}");
    }

    /// provider 条目缺 `type` 时必须解析失败，不得静默默认成某个实现。
    #[test]
    fn provider_entry_requires_type() {
        let bad = serde_yaml::from_str::<Config>(
            r#"
server: {}
selected_module:
  TTS: EdgeTTS
TTS:
  EdgeTTS:
    voice: zh-CN-XiaoxiaoNeural
"#,
        );
        assert!(bad.is_err(), "缺 type 的 provider 条目不得解析成功");
    }

    /// R1：tool 轮次必须带 `tool_call_id`，否则 OpenAI 兼容接口 400。
    #[test]
    fn tool_message_serializes_tool_call_id() {
        let m = Message::tool_result("call_7", r#"{"success":true}"#);
        let v = m.to_openai();
        assert_eq!(v["role"], "tool");
        assert_eq!(v["tool_call_id"], "call_7");
        assert_eq!(v["content"], r#"{"success":true}"#);
    }

    /// assistant 轮次携带 tool_calls，arguments 必须是 JSON 字符串。
    #[test]
    fn assistant_message_serializes_tool_calls_with_string_arguments() {
        let call = ToolCall {
            id: "call_7".into(),
            name: "speaker_set_volume".into(),
            arguments: serde_json::json!({"volume": 60}),
        };
        let m = Message::assistant_tool_calls("", vec![call]);
        let v = m.to_openai();
        assert_eq!(v["role"], "assistant");
        assert_eq!(v["tool_calls"][0]["id"], "call_7");
        assert_eq!(v["tool_calls"][0]["type"], "function");
        assert_eq!(v["tool_calls"][0]["function"]["name"], "speaker_set_volume");
        let args = v["tool_calls"][0]["function"]["arguments"]
            .as_str()
            .expect("arguments 必须是字符串");
        assert_eq!(
            serde_json::from_str::<serde_json::Value>(args).unwrap(),
            serde_json::json!({"volume": 60})
        );
    }

    /// 普通消息不得凭空多出 tool_calls / tool_call_id 键。
    #[test]
    fn plain_messages_keep_minimal_shape() {
        let v = Message::user("你好").to_openai();
        assert_eq!(v, serde_json::json!({"role": "user", "content": "你好"}));
    }
}
