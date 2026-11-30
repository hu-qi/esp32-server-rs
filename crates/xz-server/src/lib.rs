//! xz-server: HTTP/WS 接入层。
//!
//! 路由与上游对齐：
//! - `GET|POST /xiaozhi/ota/`        OTA 接口（`core/api/ota_handler.py`）
//! - `GET /xiaozhi/v1/`             WebSocket 对话通道（`core/websocket_server.py`）
//! - `POST /mcp/vision/explain`     视觉解释（后续实现）

use std::sync::Arc;

pub mod ota;
pub mod ws;

/// 共享状态：目前只有配置，后续加入 provider 实例与连接注册表。
#[derive(Clone)]
pub struct AppState {
    pub config: Arc<xz_core::config::Config>,
}
