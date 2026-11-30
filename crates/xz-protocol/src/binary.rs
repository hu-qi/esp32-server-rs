//! 二进制音频帧。
//!
//! 上游 `core/connection.py::_route_message` 对 `bytes` 消息直接按 opus 解码，
//! 未显式读取帧头版本；MQTT 网关路径则按 16 字节头解析（`_process_mqtt_audio_message`）。
//! 设备端（小鸿 `protocol.h`）定义了三种帧头：
//! - v1 (protocol_binary1)：`u16 version | u16 type | u32 reserved | payload`（8 字节头）
//! - v2 (protocol_binary2)：`u16 version | u16 type | u32 reserved | u32 timestamp | u32 payload_size | payload`（16 字节头）
//! - v3 (protocol_binary3)：`u8 type | u8 reserved | u16 payload_size | payload`（4 字节头）
//!
//! 本模块只负责解析与构造，**不判断语义**（判断由 server 层按连接协商的版本做）。

use thiserror::Error;

pub const TYPE_AUDIO: u16 = 0;
pub const TYPE_JSON: u16 = 1;
pub const TYPE_SPEEX: u16 = 2;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProtocolVersion {
    V1,
    V2,
    V3,
}

impl ProtocolVersion {
    pub fn header_len(self) -> usize {
        match self {
            ProtocolVersion::V1 => 8,
            ProtocolVersion::V2 => 16,
            ProtocolVersion::V3 => 4,
        }
    }
}

#[derive(Debug, Error, PartialEq, Eq)]
pub enum FrameError {
    #[error("帧长度 {len} 小于 {needed} 字节帧头")]
    TooShort { len: usize, needed: usize },
    #[error("payload_size 声明 {declared} 与实际 {actual} 不符")]
    PayloadMismatch { declared: u32, actual: usize },
    #[error("不支持的帧版本 {0}")]
    UnsupportedVersion(u8),
}

/// 解析后的音频帧（payload 为借用切片，零拷贝）。
#[derive(Debug, PartialEq, Eq)]
pub struct AudioFrame<'a> {
    pub version: ProtocolVersion,
    pub kind: u16,
    pub timestamp_ms: Option<u32>,
    pub payload: &'a [u8],
}

impl<'a> AudioFrame<'a> {
    /// 解析 v1 帧：8 字节头。
    pub fn parse_v1(buf: &'a [u8]) -> Result<Self, FrameError> {
        if buf.len() < 8 {
            return Err(FrameError::TooShort {
                len: buf.len(),
                needed: 8,
            });
        }
        let kind = u16::from_be_bytes([buf[2], buf[3]]);
        Ok(Self {
            version: ProtocolVersion::V1,
            kind,
            timestamp_ms: None,
            payload: &buf[8..],
        })
    }

    /// 解析 v2 帧：16 字节头，含时间戳与 payload_size 自校验。
    pub fn parse_v2(buf: &'a [u8]) -> Result<Self, FrameError> {
        if buf.len() < 16 {
            return Err(FrameError::TooShort {
                len: buf.len(),
                needed: 16,
            });
        }
        let kind = u16::from_be_bytes([buf[2], buf[3]]);
        let ts = u32::from_be_bytes([buf[8], buf[9], buf[10], buf[11]]);
        let declared = u32::from_be_bytes([buf[12], buf[13], buf[14], buf[15]]);
        let actual = buf.len() - 16;
        if declared as usize != actual {
            return Err(FrameError::PayloadMismatch { declared, actual });
        }
        Ok(Self {
            version: ProtocolVersion::V2,
            kind,
            timestamp_ms: Some(ts),
            payload: &buf[16..],
        })
    }

    /// 解析 v3 帧：4 字节头。
    pub fn parse_v3(buf: &'a [u8]) -> Result<Self, FrameError> {
        if buf.len() < 4 {
            return Err(FrameError::TooShort {
                len: buf.len(),
                needed: 4,
            });
        }
        let kind = buf[0] as u16;
        let declared = u16::from_be_bytes([buf[2], buf[3]]);
        let actual = buf.len() - 4;
        if declared as usize != actual {
            return Err(FrameError::PayloadMismatch {
                declared: declared as u32,
                actual,
            });
        }
        Ok(Self {
            version: ProtocolVersion::V3,
            kind,
            timestamp_ms: None,
            payload: &buf[4..],
        })
    }

    /// 按连接协商的版本解析。
    pub fn parse(version: ProtocolVersion, buf: &'a [u8]) -> Result<Self, FrameError> {
        match version {
            ProtocolVersion::V1 => Self::parse_v1(buf),
            ProtocolVersion::V2 => Self::parse_v2(buf),
            ProtocolVersion::V3 => Self::parse_v3(buf),
        }
    }

    /// 构造 v2 帧（服务端下行音频最常用）。
    pub fn encode_v2(kind: u16, timestamp_ms: u32, payload: &[u8]) -> Vec<u8> {
        let mut out = Vec::with_capacity(16 + payload.len());
        out.extend_from_slice(&2u16.to_be_bytes());
        out.extend_from_slice(&kind.to_be_bytes());
        out.extend_from_slice(&0u32.to_be_bytes());
        out.extend_from_slice(&timestamp_ms.to_be_bytes());
        out.extend_from_slice(&(payload.len() as u32).to_be_bytes());
        out.extend_from_slice(payload);
        out
    }
}

/// 探测帧版本：取首字节高 8 位作为版本号，与设备端 `version` 字段一致。
pub fn detect_version(buf: &[u8]) -> Result<ProtocolVersion, FrameError> {
    let first = *buf
        .first()
        .ok_or(FrameError::TooShort { len: 0, needed: 1 })?;
    match first {
        0 => Ok(ProtocolVersion::V2), // v2 首字节高 8 位为 0（version=2 时为 0x00 0x02，首字节 0）
        1 => Ok(ProtocolVersion::V3),
        2 => Ok(ProtocolVersion::V2),
        other => Err(FrameError::UnsupportedVersion(other)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn v2_roundtrip_preserves_payload_and_timestamp() {
        let payload = b"opus-frame-data";
        let frame = AudioFrame::encode_v2(TYPE_AUDIO, 12345, payload);
        let parsed = AudioFrame::parse_v2(&frame).expect("v2 帧应可解析");
        assert_eq!(parsed.timestamp_ms, Some(12345));
        assert_eq!(parsed.kind, TYPE_AUDIO);
        assert_eq!(parsed.payload, payload);
    }

    #[test]
    fn v2_rejects_declared_size_mismatch() {
        let mut frame = AudioFrame::encode_v2(TYPE_AUDIO, 1, b"abc");
        frame[15] = 7; // 篡改 payload_size
        assert_eq!(
            AudioFrame::parse_v2(&frame).unwrap_err(),
            FrameError::PayloadMismatch {
                declared: 7,
                actual: 3
            }
        );
    }

    #[test]
    fn v1_accepts_header_only_frame() {
        let buf = [0u8, 1, 0, 0, 0, 0, 0, 0];
        let f = AudioFrame::parse_v1(&buf).unwrap();
        assert_eq!(f.kind, TYPE_AUDIO);
        assert!(f.payload.is_empty());
    }

    #[test]
    fn too_short_frames_are_rejected() {
        assert_eq!(
            AudioFrame::parse_v2(&[0; 10]).unwrap_err(),
            FrameError::TooShort {
                len: 10,
                needed: 16
            }
        );
        assert_eq!(
            AudioFrame::parse_v3(&[0; 3]).unwrap_err(),
            FrameError::TooShort { len: 3, needed: 4 }
        );
    }

    /// 契约 E1：v1 = 8 字节头 `u16 version | u16 type | u32 reserved`，无 timestamp。
    #[test]
    fn v1_header_is_8_bytes_with_type_at_bytes_2_to_4() {
        let mut buf = [0u8; 16];
        buf[0..2].copy_from_slice(&1u16.to_be_bytes()); // version = 1
        buf[2..4].copy_from_slice(&TYPE_JSON.to_be_bytes()); // type
        buf[4..8].copy_from_slice(&0xdead_beefu32.to_be_bytes()); // reserved，解析必须忽略
        buf[8..].copy_from_slice(b"payload!");
        let f = AudioFrame::parse_v1(&buf).unwrap();
        assert_eq!(f.kind, TYPE_JSON);
        assert_eq!(f.timestamp_ms, None, "v1 头没有 timestamp 字段");
        assert_eq!(f.payload, b"payload!");
        assert_eq!(ProtocolVersion::V1.header_len(), 8);
    }

    /// 契约 E2：v2 = 16 字节头，timestamp 位于字节 8..12，payload_size 位于 12..16。
    #[test]
    fn v2_header_places_timestamp_at_bytes_8_to_12() {
        let payload = b"\x01\x02\x03";
        let frame = AudioFrame::encode_v2(TYPE_AUDIO, 0x0102_0304, payload);
        assert_eq!(frame.len(), 16 + 3);
        assert_eq!(&frame[0..2], &2u16.to_be_bytes(), "首字段 version=2");
        assert_eq!(&frame[2..4], &TYPE_AUDIO.to_be_bytes(), "type 在字节 2..4");
        assert_eq!(
            &frame[8..12],
            &0x0102_0304u32.to_be_bytes(),
            "timestamp 在字节 8..12（大端）"
        );
        assert_eq!(
            &frame[12..16],
            &(payload.len() as u32).to_be_bytes(),
            "payload_size 在字节 12..16（大端）"
        );
        let parsed = AudioFrame::parse_v2(&frame).unwrap();
        assert_eq!(parsed.timestamp_ms, Some(0x0102_0304));
        assert_eq!(ProtocolVersion::V2.header_len(), 16);
    }

    /// 契约 E3：v3 = 4 字节头 `u8 type | u8 reserved | u16 payload_size`，无 timestamp。
    #[test]
    fn v3_header_is_4_bytes_without_timestamp() {
        let buf = [TYPE_SPEEX as u8, 0x00, 0x00, 0x03, 0xaa, 0xbb, 0xcc];
        let f = AudioFrame::parse_v3(&buf).unwrap();
        assert_eq!(f.kind, TYPE_SPEEX);
        assert_eq!(f.timestamp_ms, None);
        assert_eq!(f.payload, &[0xaa, 0xbb, 0xcc]);
        assert_eq!(ProtocolVersion::V3.header_len(), 4);
        // payload_size 与实际不符时必须报错
        assert_eq!(
            AudioFrame::parse_v3(&[0, 0, 0, 9, 1]).unwrap_err(),
            FrameError::PayloadMismatch {
                declared: 9,
                actual: 1
            }
        );
    }
}
