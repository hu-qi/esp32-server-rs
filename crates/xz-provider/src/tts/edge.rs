//! Edge TTS 占位实现。
//!
//! 上游 `core/providers/tts/edge.py` 走微软 Edge 的 WSS 合成接口，需要 `Sec-MS-GEC` 签名。
//! 此处只保留接口形状与错误语义，握手与 Opus 编码由实现该 issue 的 Agent 完成。

use async_trait::async_trait;
use xz_core::{Error, Result};

use crate::Tts;

pub struct EdgeTts {
    pub voice: String,
}

#[async_trait]
impl Tts for EdgeTts {
    async fn synthesize(&mut self, _text: &str, _voice: Option<&str>) -> Result<Vec<Vec<u8>>> {
        Err(Error::Provider {
            provider: "edge-tts",
            source: "not implemented yet: 见 TTS provider 首批实现 issue".into(),
        })
    }
}
