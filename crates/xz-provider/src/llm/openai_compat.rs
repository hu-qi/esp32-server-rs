//! OpenAI Chat Completions 兼容实现。
//!
//! 上游对应 `core/providers/llm/openai/`，覆盖 openai / ollama / xinference / dify 等配置类型
//! （它们差异主要在 base_url 与个别字段）。

use async_trait::async_trait;
use xz_core::{Error, Result};

use crate::{Llm, LlmChunk, LlmStream, Message, Role, ToolSpec};

pub struct OpenAiCompat {
    pub base_url: String,
    pub api_key: String,
    pub model: String,
    pub client: reqwest::Client,
}

#[async_trait]
impl Llm for OpenAiCompat {
    async fn stream(
        &mut self,
        system_prompt: &str,
        history: &[Message],
        tools: &[ToolSpec],
    ) -> Result<Box<dyn LlmStream>> {
        let mut msgs: Vec<serde_json::Value> = Vec::with_capacity(history.len() + 1);
        if !system_prompt.is_empty() {
            msgs.push(serde_json::json!({"role": "system", "content": system_prompt}));
        }
        for m in history {
            msgs.push(serde_json::json!({"role": role_str(m.role), "content": m.content}));
        }
        let mut body = serde_json::json!({
            "model": self.model,
            "messages": msgs,
            "stream": true,
        });
        if !tools.is_empty() {
            body["tools"] = serde_json::Value::Array(
                tools.iter().map(|t| serde_json::json!({
                    "type": "function",
                    "function": {"name": t.name, "description": t.description, "parameters": t.parameters}
                })).collect(),
            );
        }

        let resp = self
            .client
            .post(format!(
                "{}/chat/completions",
                self.base_url.trim_end_matches('/')
            ))
            .bearer_auth(&self.api_key)
            .json(&body)
            .send()
            .await
            .map_err(|e| Error::Provider {
                provider: "openai_compat",
                source: Box::new(e),
            })?;

        if !resp.status().is_success() {
            let status = resp.status();
            let text = resp.text().await.unwrap_or_default();
            return Err(Error::Provider {
                provider: "openai_compat",
                source: format!("HTTP {status}: {text}").into(),
            });
        }
        Ok(Box::new(SseStream { resp }))
    }
}

fn role_str(r: Role) -> &'static str {
    match r {
        Role::System => "system",
        Role::User => "user",
        Role::Assistant => "assistant",
        Role::Tool => "tool",
    }
}

/// 极简 SSE 读取器。注意：真实实现需维护跨 chunk 的缓冲与事件边界，
/// 当前按 chunk 内按行切分属于可用但不够健壮的基线（已由 Issue 追踪）。
struct SseStream {
    resp: reqwest::Response,
}

#[async_trait]
impl LlmStream for SseStream {
    async fn next_chunk(&mut self) -> Result<Option<LlmChunk>> {
        let Some(chunk) = self.resp.chunk().await.map_err(|e| Error::Provider {
            provider: "openai_compat",
            source: Box::new(e),
        })?
        else {
            return Ok(Some(LlmChunk::Done));
        };
        let text = String::from_utf8_lossy(&chunk);
        for line in text.lines() {
            let Some(data) = line.strip_prefix("data: ") else {
                continue;
            };
            if data.trim() == "[DONE]" {
                return Ok(Some(LlmChunk::Done));
            }
            let Ok(v) = serde_json::from_str::<serde_json::Value>(data) else {
                continue;
            };
            if let Some(s) = v["choices"][0]["delta"]["content"].as_str() {
                if !s.is_empty() {
                    return Ok(Some(LlmChunk::Text(s.to_string())));
                }
            }
        }
        Ok(None)
    }
}
