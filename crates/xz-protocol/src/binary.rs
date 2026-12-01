//! 二进制音频帧。
//!
//! 版本语义以设备端固件为权威（小鸿 `protocols/protocol.h` 与
//! `mongoose_protocol.c:585-632`、`ws_tls_protocol.c:183-236`）：
//! - v1：**裸 opus**，无帧头；设备缺省版本即 v1
//! - v2：`u16 version | u16 type | u32 reserved | u32 timestamp | u32 payload_size | payload`（16 字节头，大端）
//! - v3：`u8 type | u8 reserved | u16 payload_size | payload`（4 字节头，大端）
//!
//! **版本不由数据包探测**：服务端在 OTA 响应的 `websocket.version` 里下发版本，
//! 设备写入 settings 后按该值收发（`ota.c:679-681`、`agent_task.c:578-581`）。
//! 因此本模块的 `parse` 必须显式传入协商版本，不提供 `detect_version`。
//!
//! v2/v3 设备端在头部与 payload 对不上时会回退按裸 opus 处理
//! （`ws_tls_protocol.c:200-228`）；本模块对同样的情况返回 `PayloadMismatch`，
//! 由调用方决定是否回退。

use thiserror::Error;

pub const TYPE_AUDIO: u16 = 0;
pub const TYPE_JSON: u16 = 1;
pub const TYPE_SPEEX: u16 = 2;

/// MQTT 网关 16 字节音频头长度（知识文档 §5.4）。
///
/// 这是**独立于 v2** 的第三套 16B 布局：字节 0 是 `type=1` 而非 `u16 version=2`，
/// 因此不得复用 [`AudioFrame::parse_v2`] / [`AudioFrame::encode_v2`]。
pub const GATEWAY_HEADER_LEN: usize = 16;

/// 网关下行的 `type` 固定值（上游 `sendAudioHandle.py:98` `header[0]=1`）。
pub const GATEWAY_TYPE: u8 = 1;

/// 解析后的网关音频帧（payload 借用切片，零拷贝）。
#[derive(Debug, PartialEq, Eq)]
pub struct GatewayFrame<'a> {
    /// `[8:12]` 时间戳（大端）；裸 opus 回退时为 0。
    pub timestamp_ms: u32,
    /// 是否带 16B 网关头（`false` 表示 `len < 16` 的裸 opus 回退）。
    pub framed: bool,
    pub payload: &'a [u8],
}

/// 解析网关上行音频帧。
///
/// 逐条对齐上游 `core/connection.py:375-399`：`len >= 16` 时只读 `[8:12]`
/// timestamp、音频取 `[16..]` **到结尾**（不读 `[0:8]`/`[12:16]`、不按长度截断）；
/// `len < 16` 时回退裸 opus（timestamp=0，payload=整段）。
pub fn parse_gateway(buf: &[u8]) -> GatewayFrame<'_> {
    if buf.len() < GATEWAY_HEADER_LEN {
        return GatewayFrame {
            timestamp_ms: 0,
            framed: false,
            payload: buf,
        };
    }
    let timestamp_ms = u32::from_be_bytes([buf[8], buf[9], buf[10], buf[11]]);
    GatewayFrame {
        timestamp_ms,
        framed: true,
        payload: &buf[GATEWAY_HEADER_LEN..],
    }
}

/// 构造网关下行音频帧（仅网关连接使用）。
///
/// 布局（知识文档 §5.4，上游 `sendAudioHandle.py:82-114`）：
/// `[0]=1`、`[1]=0`、`[2:4]` payload 长度、`[4:8]` sequence、`[8:12]` timestamp、
/// `[12:16]` opus 长度（与 `[2:4]` 同值）、`[16..]` opus 负载；全部大端。
pub fn encode_gateway(sequence: u32, timestamp_ms: u32, payload: &[u8]) -> Vec<u8> {
    assert!(
        payload.len() <= u16::MAX as usize,
        "网关帧 payload 超过 u16 上限"
    );
    let mut out = Vec::with_capacity(GATEWAY_HEADER_LEN + payload.len());
    out.push(GATEWAY_TYPE);
    out.push(0);
    out.extend_from_slice(&(payload.len() as u16).to_be_bytes());
    out.extend_from_slice(&sequence.to_be_bytes());
    out.extend_from_slice(&timestamp_ms.to_be_bytes());
    out.extend_from_slice(&(payload.len() as u32).to_be_bytes());
    out.extend_from_slice(payload);
    out
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProtocolVersion {
    V1,
    V2,
    V3,
}

impl ProtocolVersion {
    /// 头部字节数；v1 无头。
    pub fn header_len(self) -> usize {
        match self {
            ProtocolVersion::V1 => 0,
            ProtocolVersion::V2 => 16,
            ProtocolVersion::V3 => 4,
        }
    }

    /// 从 OTA 下发的 `websocket.version` 整数映射；设备缺省值为 1。
    pub fn from_wire(v: u8) -> Result<Self, FrameError> {
        match v {
            1 => Ok(ProtocolVersion::V1),
            2 => Ok(ProtocolVersion::V2),
            3 => Ok(ProtocolVersion::V3),
            other => Err(FrameError::UnsupportedVersion(other)),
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
    /// 解析 v1 帧：无帧头，整个缓冲区都是 opus 负载。
    pub fn parse_v1(buf: &'a [u8]) -> Result<Self, FrameError> {
        if buf.is_empty() {
            return Err(FrameError::TooShort { len: 0, needed: 1 });
        }
        Ok(Self {
            version: ProtocolVersion::V1,
            kind: TYPE_AUDIO,
            timestamp_ms: None,
            payload: buf,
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

    /// 解析 v3 帧：4 字节头 `u8 type | u8 reserved | u16 payload_size`。
    pub fn parse_v3(buf: &'a [u8]) -> Result<Self, FrameError> {
        if buf.len() < 4 {
            return Err(FrameError::TooShort {
                len: buf.len(),
                needed: 4,
            });
        }
        let kind = buf[0] as u16;
        let declared = u16::from_be_bytes([buf[2], buf[3]]) as u32;
        let actual = buf.len() - 4;
        if declared as usize != actual {
            return Err(FrameError::PayloadMismatch { declared, actual });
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

    /// 构造 v2 帧（服务端下行音频，含时间戳）。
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

    /// 构造 v3 帧（4 字节头）。payload 上限 65535 字节。
    pub fn encode_v3(kind: u16, payload: &[u8]) -> Vec<u8> {
        assert!(
            payload.len() <= u16::MAX as usize,
            "v3 payload 超过 u16 上限"
        );
        let mut out = Vec::with_capacity(4 + payload.len());
        out.push(kind as u8);
        out.push(0);
        out.extend_from_slice(&(payload.len() as u16).to_be_bytes());
        out.extend_from_slice(payload);
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn v1_is_bare_opus_without_header() {
        // 设备端 `mongoose_protocol.c:625-628`：version 1 直接发 packet->payload。
        let opus = [0xFCu8, 0xFF, 0xFE, 0x12, 0x34];
        let f = AudioFrame::parse_v1(&opus).expect("v1 应接受任意非空缓冲区");
        assert_eq!(f.version, ProtocolVersion::V1);
        assert_eq!(f.kind, TYPE_AUDIO);
        assert_eq!(f.payload, opus, "v1 不得剥离帧头");
        assert_eq!(ProtocolVersion::V1.header_len(), 0);
    }

    #[test]
    fn v1_rejects_empty_buffer() {
        assert_eq!(
            AudioFrame::parse_v1(&[]).unwrap_err(),
            FrameError::TooShort { len: 0, needed: 1 }
        );
    }

    /// 契约 E2：v2 = 16 字节头（设备端 `protocol_binary2_t`），timestamp 位于字节 8..12，payload_size 位于 12..16。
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
        assert_eq!(parsed.payload, payload);
        assert_eq!(ProtocolVersion::V2.header_len(), 16);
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

    /// 契约 E3：v3 = 4 字节头（设备端 `protocol_binary3_t`）`u8 type | u8 reserved | u16 payload_size`，无 timestamp。
    #[test]
    fn v3_header_is_4_bytes_without_timestamp() {
        let payload = b"abc";
        let frame = AudioFrame::encode_v3(TYPE_AUDIO, payload);
        assert_eq!(frame[0], TYPE_AUDIO as u8);
        assert_eq!(frame[1], 0);
        assert_eq!(&frame[2..4], &3u16.to_be_bytes());
        let parsed = AudioFrame::parse_v3(&frame).expect("v3 帧应可解析");
        assert_eq!(parsed.kind, TYPE_AUDIO);
        assert_eq!(parsed.payload, payload);
        assert_eq!(ProtocolVersion::V3.header_len(), 4);
    }

    #[test]
    fn v3_rejects_declared_size_mismatch() {
        let mut frame = AudioFrame::encode_v3(TYPE_AUDIO, b"abcd");
        frame[3] = 2;
        assert_eq!(
            AudioFrame::parse_v3(&frame).unwrap_err(),
            FrameError::PayloadMismatch {
                declared: 2,
                actual: 4
            }
        );
    }

    #[test]
    fn parse_dispatches_by_negotiated_version() {
        let opus = [0x01u8, 0x02, 0x03];
        let v1 = AudioFrame::parse(ProtocolVersion::V1, &opus).unwrap();
        assert_eq!(v1.payload, opus);

        let v2_buf = AudioFrame::encode_v2(TYPE_AUDIO, 7, &opus);
        let v2 = AudioFrame::parse(ProtocolVersion::V2, &v2_buf).unwrap();
        assert_eq!(v2.timestamp_ms, Some(7));

        let v3_buf = AudioFrame::encode_v3(TYPE_AUDIO, &opus);
        let v3 = AudioFrame::parse(ProtocolVersion::V3, &v3_buf).unwrap();
        assert_eq!(v3.payload, opus);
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

    /// 契约 I4（协议层）：网关下行 16B 头逐字段落位——`type=1`、保留恒 0、
    /// `[2:4]` 与 `[12:16]` 同为 opus 长度、`[4:8]` sequence、`[8:12]` timestamp（大端）。
    #[test]
    fn gateway_downlink_header_is_16_bytes_with_shared_length_fields() {
        let payload = b"\x01\x02\x03\x04";
        let frame = encode_gateway(0x0102_0304, 0x0A0B_0C0D, payload);
        assert_eq!(frame.len(), GATEWAY_HEADER_LEN + payload.len());
        assert_eq!(frame[0], GATEWAY_TYPE, "字节 0 必须是 type=1");
        assert_eq!(frame[1], 0, "字节 1 保留恒 0");
        assert_eq!(&frame[2..4], &(payload.len() as u16).to_be_bytes());
        assert_eq!(&frame[4..8], &0x0102_0304u32.to_be_bytes());
        assert_eq!(&frame[8..12], &0x0A0B_0C0Du32.to_be_bytes());
        assert_eq!(
            &frame[12..16],
            &(payload.len() as u32).to_be_bytes(),
            "[12:16] 与 [2:4] 同为 opus 长度"
        );
        assert_eq!(&frame[GATEWAY_HEADER_LEN..], payload);
    }

    /// 契约 I5（协议层）：上行 16B 帧只读 `[8:12]` timestamp，payload 取 `[16..]` 到结尾。
    #[test]
    fn gateway_uplink_reads_timestamp_and_payload_to_end() {
        let payload = b"opus-data";
        let frame = encode_gateway(7, 0x0102_0304, payload);
        let parsed = parse_gateway(&frame);
        assert!(parsed.framed);
        assert_eq!(parsed.timestamp_ms, 0x0102_0304);
        assert_eq!(parsed.payload, payload);

        // 上行不按 [12:16] 长度截断：即使把长度字段改小，payload 仍到结尾。
        let mut tampered = frame.clone();
        tampered[12..16].copy_from_slice(&1u32.to_be_bytes());
        assert_eq!(parse_gateway(&tampered).payload, payload);
    }

    /// 契约 I6（协议层）：`len < 16` 回退裸 opus（timestamp=0，payload=整段）。
    #[test]
    fn gateway_uplink_short_frame_falls_back_to_bare_opus() {
        let opus = b"\xFC\xFF\xFE";
        let parsed = parse_gateway(opus);
        assert!(!parsed.framed);
        assert_eq!(parsed.timestamp_ms, 0);
        assert_eq!(parsed.payload, opus);
    }

    #[test]
    fn from_wire_rejects_unknown_versions() {
        assert_eq!(ProtocolVersion::from_wire(1), Ok(ProtocolVersion::V1));
        assert_eq!(ProtocolVersion::from_wire(2), Ok(ProtocolVersion::V2));
        assert_eq!(ProtocolVersion::from_wire(3), Ok(ProtocolVersion::V3));
        assert_eq!(
            ProtocolVersion::from_wire(0),
            Err(FrameError::UnsupportedVersion(0))
        );
        assert_eq!(
            ProtocolVersion::from_wire(4),
            Err(FrameError::UnsupportedVersion(4))
        );
    }
}
