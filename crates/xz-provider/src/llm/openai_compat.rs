//! OpenAI Chat Completions 兼容实现。
//!
//! 上游对应 `core/providers/llm/openai/`，覆盖 openai / ollama / xinference / dify 等配置类型
//! （它们差异主要在 base_url 与个别字段）。

use async_trait::async_trait;
use xz_core::config::ProviderEntry;
use xz_core::{Error, Result};

use crate::config_ext;
use crate::{Llm, LlmChunk, LlmStream, Message, Role, ToolSpec};

/// OpenAI 官方端点缺省值（上游 `openai` 的 `base_url` 默认值）。
pub const OPENAI_BASE_URL: &str = "https://api.openai.com/v1";
/// ollama 的 OpenAI 兼容端点缺省值（上游 `ollama.py` 用 `http://127.0.0.1:11434/v1`）。
pub const OLLAMA_BASE_URL: &str = "http://127.0.0.1:11434/v1";

pub struct OpenAiCompat {
    pub base_url: String,
    pub api_key: String,
    pub model: String,
    pub client: reqwest::Client,
}

/// `type: openai` / `type: openai_compat` 工厂。
pub fn build(entry: &ProviderEntry) -> Result<Box<dyn Llm>> {
    build_with(entry, "openai_compat", OPENAI_BASE_URL)
}

/// `type: ollama` 工厂：同一个 OpenAI 兼容实现，只换默认 base_url，且 api_key 允许为空。
pub fn build_ollama(entry: &ProviderEntry) -> Result<Box<dyn Llm>> {
    build_with(entry, "ollama", OLLAMA_BASE_URL)
}

fn build_with(
    entry: &ProviderEntry,
    provider: &'static str,
    default_base: &str,
) -> Result<Box<dyn Llm>> {
    let base_url = config_ext::str_field(entry, &["base_url", "base-url", "api_base", "url"])
        .unwrap_or_else(|| default_base.to_string());
    let model =
        config_ext::str_field(entry, &["model", "model_name", "model-name"]).ok_or_else(|| {
            Error::Provider {
                provider,
                source: format!("缺少 model（配置名对应的条目需提供 model 字段）: {entry:?}")
                    .into(),
            }
        })?;
    let api_key =
        config_ext::str_field(entry, &["api_key", "api-key", "apikey", "key"]).unwrap_or_default();

    let client = reqwest::Client::builder()
        .build()
        .map_err(|e| Error::Provider {
            provider,
            source: Box::new(e),
        })?;

    Ok(Box::new(OpenAiCompat {
        base_url,
        api_key,
        model,
        client,
    }))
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
