//! Ogg/Opus 容器解析：把 `ffmpeg -f ogg` 的输出拆成独立的 Opus 包。
//!
//! 设备端要的是「一帧一个 opus 包」的小二进制帧（见 `xz-protocol/src/binary.rs`），
//! 而上游靠 pydub/ffmpeg 再切 60ms；这里直接从 Ogg 页的 lacing 表还原包边界，
//! 免掉引入 `audiopus`（C 绑定）这类构建期依赖。

use xz_core::{Error, Result};

pub const PROVIDER: &str = "edge";

/// 从完整 Ogg 流里取出 Opus 音频包（跳过 `OpusHead` / `OpusTags` 头包）。
pub fn opus_packets(ogg: &[u8]) -> Result<Vec<Vec<u8>>> {
    let mut packets = Vec::new();
    let mut current: Vec<u8> = Vec::new();
    let mut offset = 0usize;

    while offset < ogg.len() {
        if offset + 27 > ogg.len() {
            return Err(err(format!("Ogg 数据在页头处截断（offset={offset}）")));
        }
        if &ogg[offset..offset + 4] != b"OggS" {
            return Err(err(format!("缺少 OggS 魔数（offset={offset}）")));
        }
        let segments = ogg[offset + 26] as usize;
        let table_start = offset + 27;
        let body_start = table_start + segments;
        if body_start > ogg.len() {
            return Err(err(format!("Ogg 段表截断（offset={offset}）")));
        }
        let mut cursor = body_start;
        for &lace in &ogg[table_start..body_start] {
            let end = cursor + lace as usize;
            if end > ogg.len() {
                return Err(err(format!("Ogg 页体截断（offset={offset}）")));
            }
            current.extend_from_slice(&ogg[cursor..end]);
            cursor = end;
            // lacing < 255 表示当前包在此结束；= 255 表示包延续到下一段。
            if lace < 255 {
                packets.push(std::mem::take(&mut current));
            }
        }
        offset = cursor;
    }

    if !current.is_empty() {
        packets.push(current);
    }

    let audio: Vec<Vec<u8>> = packets
        .into_iter()
        .filter(|p| !p.starts_with(b"OpusHead") && !p.starts_with(b"OpusTags"))
        .collect();
    if audio.is_empty() {
        return Err(err("Ogg 流里没有 Opus 音频包（可能编码参数不对）"));
    }
    Ok(audio)
}

fn err(msg: impl Into<String>) -> Error {
    Error::Provider {
        provider: PROVIDER,
        source: msg.into().into(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 组一个单页 Ogg：`header_type` + 若干包（按 lacing 编码）。
    fn page(header_type: u8, packets: &[&[u8]], serial: u32, seq: u32) -> Vec<u8> {
        let mut lacing = Vec::new();
        let mut body = Vec::new();
        for packet in packets {
            let mut left = packet.len();
            loop {
                let lace = left.min(255) as u8;
                lacing.push(lace);
                body.extend_from_slice(
                    &packet[packet.len() - left..packet.len() - left + lace as usize],
                );
                left -= lace as usize;
                if lace < 255 {
                    break;
                }
            }
        }
        let mut out = Vec::new();
        out.extend_from_slice(b"OggS");
        out.push(0); // version
        out.push(header_type);
        out.extend_from_slice(&0u64.to_le_bytes()); // granule
        out.extend_from_slice(&serial.to_le_bytes());
        out.extend_from_slice(&seq.to_le_bytes());
        out.extend_from_slice(&0u32.to_le_bytes()); // crc（解析不校验）
        out.push(lacing.len() as u8);
        out.extend_from_slice(&lacing);
        out.extend_from_slice(&body);
        out
    }

    #[test]
    fn splits_packets_skipping_opus_headers() {
        let head = page(0x02, &[b"OpusHead\x01\x02"], 7, 0);
        let tags = page(0x00, &[b"OpusTags"], 7, 1);
        let audio = page(0x00, &[&[1, 2, 3], &[4, 5]], 7, 2);
        let mut ogg = Vec::new();
        ogg.extend_from_slice(&head);
        ogg.extend_from_slice(&tags);
        ogg.extend_from_slice(&audio);

        let packets = opus_packets(&ogg).unwrap();
        assert_eq!(packets, vec![vec![1, 2, 3], vec![4, 5]]);
    }

    #[test]
    fn reassembles_packet_spanning_multiple_lacing_segments() {
        let mut big = vec![9u8; 300];
        big[0] = 42;
        let ogg = page(0x00, &[&big], 1, 0);
        let packets = opus_packets(&ogg).unwrap();
        assert_eq!(packets.len(), 1);
        assert_eq!(packets[0].len(), 300);
        assert_eq!(packets[0][0], 42);
    }

    #[test]
    fn rejects_non_ogg_bytes() {
        let err = opus_packets(b"RIFF0000WAVEfmt ....................").unwrap_err();
        assert!(err.to_string().contains("OggS"), "{err}");
    }

    #[test]
    fn rejects_stream_without_audio_packets() {
        let ogg = page(0x02, &[b"OpusHead"], 1, 0);
        let err = opus_packets(&ogg).unwrap_err();
        assert!(err.to_string().contains("没有 Opus 音频包"), "{err}");
    }
}
