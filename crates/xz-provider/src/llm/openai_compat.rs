//! OpenAI Chat Completions 兼容实现。
//!
//! 上游对应 `core/providers/llm/openai/`，覆盖 openai / ollama / xinference / dify 等配置类型
//! （它们差异主要在 base_url 与个别字段）。

use std::collections::VecDeque;

use async_trait::async_trait;
use xz_core::{Error, Result};

use crate::llm::sse::SseDecoder;
use crate::{Llm, LlmChunk, LlmStream, Message, ToolSpec};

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
