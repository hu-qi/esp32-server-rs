//! OpenAI Chat Completions 兼容实现。
//!
//! 上游对应 `core/providers/llm/openai/`，覆盖 openai / ollama / xinference / dify 等配置类型
//! （它们差异主要在 base_url 与个别字段）。

use std::collections::VecDeque;

use async_trait::async_trait;
use xz_core::config::ProviderEntry;
use xz_core::{Error, Result};

use crate::config_ext;
use crate::llm::sse::SseDecoder;
use crate::{Llm, LlmChunk, LlmStream, Message, ToolSpec};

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
            msgs.push(Message::system(system_prompt).to_openai());
        }
        for m in history {
            // tool 轮次的 tool_call_id、assistant 轮次的 tool_calls 都在这里补齐，
            // 否则工具调用闭环会被服务端 400 拒绝。
            msgs.push(m.to_openai());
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
        Ok(Box::new(SseStream {
            resp,
            decoder: SseDecoder::new(),
            queue: VecDeque::new(),
            eof: false,
        }))
    }
}

/// SSE 读取器：网络分片交给 [`SseDecoder`] 做事件重组，本层只负责把解码出的
/// chunk 逐个交给调用方（含跨 chunk 拼接的 tool_call）。
struct SseStream {
    resp: reqwest::Response,
    decoder: SseDecoder,
    queue: VecDeque<LlmChunk>,
    eof: bool,
}

#[async_trait]
impl LlmStream for SseStream {
    async fn next_chunk(&mut self) -> Result<Option<LlmChunk>> {
        loop {
            if let Some(chunk) = self.queue.pop_front() {
                return Ok(Some(chunk));
            }
            if self.eof {
                return Ok(None);
            }
            let next = self.resp.chunk().await.map_err(|e| Error::Provider {
                provider: "openai_compat",
                source: Box::new(e),
            })?;
            match next {
                Some(bytes) => {
                    let text = String::from_utf8_lossy(&bytes);
                    for chunk in self.decoder.push(&text) {
                        self.queue.push_back(chunk);
                    }
                }
                None => {
                    self.eof = true;
                    for chunk in self.decoder.finish() {
                        self.queue.push_back(chunk);
                    }
                }
            }
        }
    }
}
