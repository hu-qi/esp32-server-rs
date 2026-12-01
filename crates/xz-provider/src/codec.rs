//! 设备上行音频帧解码抽象。
//!
//! 设备经 WS 上传的是 Opus 帧（小鸿 CI1302 为 80B/40ms）。真实 Opus 解码需要
//! 引入编解码依赖，属于后续 Provider Issue；本阶段提供 `PcmLeCodec`，把载荷按
//! 小端 i16 PCM 解释，供 VAD/ASR fixture 与集成测试使用。接入真实设备时必须替换
//! 为 Opus 解码实现，不能把该 fixture 当作生产解码器。

use xz_core::{Error, Result};

pub trait AudioCodec: Send + Sync {
    /// 解码一个上行音频帧载荷为 16bit 单声道 PCM。
    fn decode(&mut self, payload: &[u8]) -> Result<Vec<i16>>;
}

/// 测试/集成用 PCM 直通解码器：载荷即小端 i16 PCM，不剥离任何字节。
#[derive(Debug, Default)]
pub struct PcmLeCodec;

impl AudioCodec for PcmLeCodec {
    fn decode(&mut self, payload: &[u8]) -> Result<Vec<i16>> {
        if payload.len() & 1 != 0 {
            return Err(Error::Protocol(format!(
                "PCM 载荷长度 {} 不是 2 的倍数",
                payload.len()
            )));
        }
        Ok(payload
            .chunks(2)
            .map(|b| i16::from_le_bytes([b[0], b[1]]))
            .collect())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pcm_le_codec_roundtrips_samples() {
        let samples = [0i16, 100, -100, 32767, -32768];
        let mut bytes = Vec::new();
        for s in samples {
            bytes.extend_from_slice(&s.to_le_bytes());
        }
        assert_eq!(PcmLeCodec.decode(&bytes).unwrap(), samples);
    }

    #[test]
    fn odd_length_payload_is_rejected() {
        assert!(PcmLeCodec.decode(&[1, 2, 3]).is_err());
    }
}
