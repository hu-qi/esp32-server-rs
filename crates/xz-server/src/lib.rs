//! xz-server: HTTP/WS 接入层。
//!
//! 路由与上游对齐：
//! - `GET|POST /xiaozhi/ota/`        OTA 接口（`core/api/ota_handler.py`）
//! - `GET /xiaozhi/v1/`             WebSocket 对话通道（`core/websocket_server.py`）
//! - `POST /mcp/vision/explain`     视觉解释（后续实现）
//!
//! 路由常量与构建函数在此集中定义，`main.rs` 只做监听与组合，测试可直接复用同一套路由。

use std::sync::Arc;

use axum::routing::{any, get};
use axum::Router;
use tower_http::trace::TraceLayer;

pub mod ota;
pub mod ws;

/// OTA 接口路径，GET/POST 均可（设备固件两个方法都用）。
pub const OTA_PATH: &str = "/xiaozhi/ota/";
/// WebSocket 接入路径。
pub const WS_PATH: &str = "/xiaozhi/v1/";

/// 共享状态：配置 + 启动期构建好的 provider 实例。
///
/// `providers` 为 `None` 只出现在单测（路由层测试不关心 provider）；`main` 一律注入，
/// 因为 provider 构建失败会在启动期直接退出，不会以「空 provider」状态对外服务。
#[derive(Clone)]
pub struct AppState {
    pub config: Arc<xz_core::config::Config>,
    pub providers: Option<Arc<xz_provider::Providers>>,
}

impl AppState {
    pub fn new(config: Arc<xz_core::config::Config>) -> Self {
        Self {
            config,
            providers: None,
        }
    }

    pub fn with_providers(mut self, providers: Arc<xz_provider::Providers>) -> Self {
        self.providers = Some(providers);
        self
    }
}

/// OTA 路由（HTTP 端口）。
pub fn http_app(state: AppState) -> Router {
    Router::new()
        .route(OTA_PATH, get(ota::handle_ota).post(ota::handle_ota))
        .layer(TraceLayer::new_for_http())
        .with_state(state)
}

/// 对话路由（WS 端口）。
pub fn ws_app(state: AppState) -> Router {
    Router::new()
        .route(WS_PATH, any(ws::handle_ws))
        .layer(TraceLayer::new_for_http())
        .with_state(state)
}

#[cfg(test)]
mod tests {
    use axum::body::Body;
    use axum::http::{Method, Request, StatusCode};
    use tower::ServiceExt;

    use super::*;

    fn state() -> AppState {
        let config: xz_core::config::Config = serde_yaml::from_str(
            r#"
server:
  ip: 127.0.0.1
  port: 8000
  http_port: 8003
  websocket: wss://api.example.com/xiaozhi/v1/
xiaozhi:
  type: hello
  version: 1
  transport: websocket
"#,
        )
        .unwrap();
        AppState::new(Arc::new(config))
    }

    /// 契约 A1：路径 /xiaozhi/ota/ 必须同时接受 GET 与 POST，且未配置 MQTT 时响应无 mqtt 键。
    #[tokio::test]
    async fn ota_route_serves_get_and_post_without_mqtt_key() {
        assert_eq!(OTA_PATH, "/xiaozhi/ota/");
        for method in [Method::GET, Method::POST] {
            let res = http_app(state())
                .oneshot(
                    Request::builder()
                        .method(method.clone())
                        .uri(OTA_PATH)
                        .header("device-id", "aa:bb:cc:dd:ee:ff")
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(res.status(), StatusCode::OK, "method={method}");
            let body = axum::body::to_bytes(res.into_body(), 64 * 1024)
                .await
                .unwrap();
            let v: serde_json::Value = serde_json::from_slice(&body).unwrap();
            assert!(v.get("mqtt").is_none(), "未配置 MQTT 不得输出 mqtt 键: {v}");
            assert!(v.get("websocket").is_some());
        }
    }

    /// 契约 B1：/xiaozhi/v1/ 是 WS 路由；普通 HTTP 请求不得落到 404/500，而是由升级层拒绝。
    #[tokio::test]
    async fn ws_route_exists_and_rejects_plain_http_gracefully() {
        assert_eq!(WS_PATH, "/xiaozhi/v1/");
        let res = ws_app(state())
            .oneshot(Request::builder().uri(WS_PATH).body(Body::empty()).unwrap())
            .await
            .unwrap();
        assert_ne!(res.status(), StatusCode::NOT_FOUND, "WS 路径必须已注册");
        assert_ne!(res.status(), StatusCode::INTERNAL_SERVER_ERROR);
    }
}
