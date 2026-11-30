//! xz-provider: 能力抽象（ASR / LLM / TTS / VAD / Memory）+ 出厂注册表。
//!
//! 设计取舍：上游用 `selected_module.<X>: <配置名>` + `<X>:<配置名>: {type: ...}` 两级寻址，
//! 再反射式实例化。Rust 没有反射，因此改为「注册表 + 构造器函数」：
//! 每个 provider 模块用 `#[async_trait]` 实现 trait，并在 `registry` 里按 `type` 登记工厂。

pub mod llm;
pub mod registry;
pub mod tts;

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
pub trait Vad: Send + Sync {
    /// 返回 (是否有语音, 是否为语音结束点)。
    fn push(&mut self, pcm: &[i16]) -> (bool, bool);
    fn reset(&mut self);
}

#[cfg(test)]
mod tests {
    use super::*;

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
