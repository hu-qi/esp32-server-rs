//! xz-provider: 能力抽象（ASR / LLM / TTS / VAD / Memory）+ 出厂注册表。
//!
//! 设计取舍：上游用 `selected_module.<X>: <配置名>` + `<X>:<配置名>: {type: ...}` 两级寻址，
//! 再反射式实例化。Rust 没有反射，因此改为「注册表 + 构造器函数」：
//! 每个 provider 模块用 `#[async_trait]` 实现 trait，并在 `registry` 里按 `type` 登记工厂。

pub mod codec;
pub mod factory;
pub mod fixtures;
pub mod llm;
pub mod registry;
pub mod tts;

pub use factory::{build_session_providers, ProviderBundle};

use async_trait::async_trait;
use xz_core::Result;

/// 一句话识别接口。
#[async_trait]
pub trait Asr: Send + Sync {
    /// 送入一帧 PCM（16bit 单声道），返回已确定的文本片段（可能为空）。
    async fn feed(&mut self, pcm: &[i16]) -> Result<Option<String>>;
    /// 语音结束后冲刷剩余识别结果。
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
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Role {
    System,
    User,
    Assistant,
    Tool,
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
pub trait Vad: Send + Sync {
    /// 返回 (是否有语音, 是否为语音结束点)。
    fn push(&mut self, pcm: &[i16]) -> (bool, bool);
    fn reset(&mut self);
}
