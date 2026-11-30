//! xz-protocol: 小智通信协议的纯数据结构与编解码（无网络 I/O）。
//!
//! 拆成四块，对应四种数据结构：
//! - [`ota`]      OTA 接口响应（设备上电第一步）
//! - [`json`]     WebSocket 文本消息（hello/abort/listen/iot/mcp/server/ping 及下行 stt/tts/llm）
//! - [`binary`]   二进制音频帧（v1/v2/v3 三种帧头）
//! - [`iot`]      设备 IoT 上下行（能力描述、状态、下行命令）
//! - [`mcp`]      设备端 MCP 的 JSON-RPC 报文构造
//!
//! 设计取舍：本 crate 不做任何网络与状态管理，可以被 server、测试、设备模拟器同时复用。

pub mod binary;
pub mod iot;
pub mod json;
pub mod mcp;
pub mod ota;

pub use binary::{AudioFrame, FrameError, ProtocolVersion};
pub use iot::{IotCommand, IotDescriptor, IotDownlink, IotField, IotMethod, IotState, IotUplink};
pub use mcp::JsonRpc;
