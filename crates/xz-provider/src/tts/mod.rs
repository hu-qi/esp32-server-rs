//! TTS provider 实现。
//!
//! 首批实现：`edge`（免密钥、覆盖上游默认配置）。云端 TTS 的鉴权差异较大，留给后续 issue。
pub mod edge;
pub mod ogg;
