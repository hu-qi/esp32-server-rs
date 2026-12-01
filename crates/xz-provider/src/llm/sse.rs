//! 流式 SSE（OpenAI `chat/completions` 风格）解析器。
//!
//! 拆成纯状态机的目的：SSE 的「事件跨网络分片」「tool_call 参数跨 chunk 拼接」
//! 是 provider 适配里最容易出错的逻辑，放进 HTTP 响应流里就没法单测。
//! [`SseDecoder::push`] 只吃文本、只吐 [`LlmChunk`]，与 transport 无关。

use std::collections::BTreeMap;

use serde_json::Value;

use crate::{LlmChunk, ToolCall};

/// 单个 tool_call 的增量累积槽。OpenAI 按 `index` 分槽，`arguments` 是逐段字符串。
#[derive(Debug, Clone, Default)]
struct PartialToolCall {
    id: String,
    name: String,
    arguments: String,
}

#[derive(Debug, Default)]
pub struct SseDecoder {
    buf: String,
    partials: BTreeMap<u64, PartialToolCall>,
    /// 见到 `finish_reason` 或 `[DONE]` 后不再处理后续事件（同一响应里不会再有有效增量）。
    finished: bool,
}

impl SseDecoder {
    pub fn new() -> Self {
        Self::default()
    }

    /// 喂入一段原始文本，返回本次可确定的 token / 工具调用。
    pub fn push(&mut self, chunk: &str) -> Vec<LlmChunk> {
        if self.finished {
            return Vec::new();
        }
        self.buf.push_str(chunk);
        let mut out = Vec::new();
        while let Some(event) = self.next_event() {
            self.handle_event(&event, &mut out);
            if self.finished {
                break;
            }
        }
        out
    }

    /// 连接结束（EOF）时冲刷：未关闭的工具调用 + Done。
    pub fn finish(&mut self) -> Vec<LlmChunk> {
        if self.finished {
            return Vec::new();
        }
        self.finished = true;
        let mut out = self.flush_tool_calls();
        out.push(LlmChunk::Done);
        out
    }

    /// 取出一个完整 SSE 事件（以空行为界）。兼容 `\n\n` 与 `\r\n\r\n`。
    fn next_event(&mut self) -> Option<String> {
        let (pos, sep_len) = match (self.buf.find("\r\n\r\n"), self.buf.find("\n\n")) {
            (Some(crlf), Some(lf)) => {
                if crlf < lf {
                    (crlf, 4)
                } else {
                    (lf, 2)
                }
            }
            (Some(crlf), None) => (crlf, 4),
            (None, Some(lf)) => (lf, 2),
            (None, None) => return None,
        };
        let event = self.buf[..pos].to_string();
        self.buf.drain(..pos + sep_len);
        Some(event)
    }

    fn handle_event(&mut self, event: &str, out: &mut Vec<LlmChunk>) {
        for line in event.lines() {
            let Some(data) = line.strip_prefix("data:") else {
                // 注释行 / `event:` 行与本实现无关
                continue;
            };
            let data = data.trim();
            if data.is_empty() {
                continue;
            }
            if data == "[DONE]" {
                out.extend(self.flush_tool_calls());
                out.push(LlmChunk::Done);
                self.finished = true;
                return;
            }
            let Ok(v) = serde_json::from_str::<Value>(data) else {
                continue;
            };
            let Some(choice) = v["choices"].get(0) else {
                continue;
            };
            if let Some(text) = choice["delta"]["content"].as_str() {
                if !text.is_empty() {
                    out.push(LlmChunk::Text(text.to_string()));
                }
            }
            if let Some(calls) = choice["delta"]["tool_calls"].as_array() {
                for call in calls {
                    self.absorb_tool_call(call);
                }
            }
            // 上游 finish_reason=tool_calls 时，参数已累积完，可以产出完整调用
            if choice["finish_reason"].as_str().is_some() {
                out.extend(self.flush_tool_calls());
                out.push(LlmChunk::Done);
                self.finished = true;
                return;
            }
        }
    }

    fn absorb_tool_call(&mut self, call: &Value) {
        let index = call["index"].as_u64().unwrap_or(0);
        let slot = self.partials.entry(index).or_default();
        if let Some(id) = call["id"].as_str() {
            if !id.is_empty() {
                slot.id = id.to_string();
            }
        }
        if let Some(name) = call["function"]["name"].as_str() {
            if !name.is_empty() {
                slot.name = name.to_string();
            }
        }
        if let Some(args) = call["function"]["arguments"].as_str() {
            slot.arguments.push_str(args);
        }
    }

    fn flush_tool_calls(&mut self) -> Vec<LlmChunk> {
        let partials = std::mem::take(&mut self.partials);
        partials
            .into_values()
            .filter(|p| !p.name.is_empty())
            .map(|p| {
                // 参数不是合法 JSON 时回空对象：宁可让执行层报参数错误，也不静默拼接成坏 JSON。
                let arguments = if p.arguments.trim().is_empty() {
                    Value::Object(Default::default())
                } else {
                    serde_json::from_str(&p.arguments)
                        .unwrap_or_else(|_| serde_json::json!({"_raw_arguments": p.arguments}))
                };
                LlmChunk::ToolCall(ToolCall {
                    id: p.id,
                    name: p.name,
                    arguments,
                })
            })
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn yields_text_across_split_network_chunks() {
        let mut d = SseDecoder::new();
        assert!(d.push("data: {\"choices\":[{\"delta\":{\"cont").is_empty());
        let chunks = d.push("ent\":\"你好\"}}]}\n\ndata: [DONE]\n\n");
        assert_eq!(chunks, vec![LlmChunk::Text("你好".into()), LlmChunk::Done]);
        assert!(d.push("data: ignored\n\n").is_empty(), "Done 后不再解析");
    }

    #[test]
    fn accumulates_tool_call_arguments_across_events() {
        let mut d = SseDecoder::new();
        assert!(d
            .push(concat!(
                "data: {\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":0,\"id\":\"call_1\",",
                "\"function\":{\"name\":\"set_volume\",\"arguments\":\"{\\\"vol\"}}]}}]}\n\n"
            ))
            .is_empty());
        assert!(d
            .push(concat!(
                "data: {\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":0,",
                "\"function\":{\"arguments\":\"ume\\\":60}\"}}]}}]}\n\n"
            ))
            .is_empty());
        let chunks =
            d.push("data: {\"choices\":[{\"delta\":{},\"finish_reason\":\"tool_calls\"}]}\n\n");
        assert_eq!(
            chunks,
            vec![
                LlmChunk::ToolCall(ToolCall {
                    id: "call_1".into(),
                    name: "set_volume".into(),
                    arguments: serde_json::json!({"volume": 60}),
                }),
                LlmChunk::Done
            ]
        );
    }

    #[test]
    fn finish_flushes_pending_tool_call_without_finish_reason() {
        let mut d = SseDecoder::new();
        d.push(concat!(
            "data: {\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":0,\"id\":\"c2\",",
            "\"function\":{\"name\":\"turn_on\",\"arguments\":\"{}\"}}]}}]}\n\n"
        ));
        let chunks = d.finish();
        assert_eq!(
            chunks,
            vec![
                LlmChunk::ToolCall(ToolCall {
                    id: "c2".into(),
                    name: "turn_on".into(),
                    arguments: serde_json::json!({}),
                }),
                LlmChunk::Done
            ]
        );
        assert!(d.finish().is_empty(), "重复 finish 不得重复产出");
    }

    #[test]
    fn malformed_arguments_do_not_panic() {
        let mut d = SseDecoder::new();
        d.push(concat!(
            "data: {\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":0,",
            "\"function\":{\"name\":\"x\",\"arguments\":\"{oops\"}}]}}]}\n\n"
        ));
        let chunks = d.finish();
        let LlmChunk::ToolCall(call) = &chunks[0] else {
            panic!("应为 tool call: {chunks:?}");
        };
        assert_eq!(call.arguments["_raw_arguments"], "{oops");
    }

    #[test]
    fn handles_crlf_event_boundaries() {
        let mut d = SseDecoder::new();
        let chunks = d.push(
            "data: {\"choices\":[{\"delta\":{\"content\":\"hi\"}}]}\r\n\r\ndata: [DONE]\r\n\r\n",
        );
        assert_eq!(chunks, vec![LlmChunk::Text("hi".into()), LlmChunk::Done]);
    }
}
