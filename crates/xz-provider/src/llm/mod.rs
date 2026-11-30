//! LLM provider 实现。首批只做 OpenAI 兼容协议（覆盖 ollama / vLLM / 各类中转）。
pub mod openai_compat;
pub mod sse;
