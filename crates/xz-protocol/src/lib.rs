//! xz-protocol: 小智通信协议的纯数据结构与编解码（无网络 I/O）。
//!
//! 拆成三块，对应三种帧：
//! - [`ota`]      OTA 接口响应（设备上电第一步）
//! - [`json`]     WebSocket 文本消息（hello/abort/listen/iot/mcp/server/ping 及下行 stt/tts/llm）
//! - [`binary`]   二进制音频帧（v1/v2/v3 三种帧头）
//!
//! 设计取舍：本 crate 不做任何网络与状态管理，可以被 server、测试、设备模拟器同时复用。

pub mod binary;
pub mod json;
pub mod ota;

pub use binary::{AudioFrame, FrameError, ProtocolVersion};
