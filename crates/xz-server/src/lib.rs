//! xz-server: HTTP/WS 接入层。
//!
//! 路由与上游对齐：
//! - `GET|POST /xiaozhi/ota/`        OTA 接口（`core/api/ota_handler.py`）
//! - `GET /xiaozhi/v1/`             WebSocket 对话通道（`core/websocket_server.py`）
//! - `GET /healthz`                 部署探活（运维端点，非设备协议）
//! - `POST /mcp/vision/explain`     视觉解释（后续实现）
//!
//! 路由常量与构建函数在此集中定义，`main.rs` 只做监听与组合，测试可直接复用同一套路由。

use std::sync::Arc;
use std::time::Instant;

use axum::routing::{any, get};
use axum::Router;
use tower_http::trace::TraceLayer;

pub mod health;
pub mod ota;
pub mod session;
pub mod text;
pub mod tools;
pub mod ws;

/// 可选的原生 TLS（WSS）监听。只有编译 `tls-openssl` 特性时才存在。
///
/// 小鸿按 URL 判据分流：命中判据走 TLS1.2 静态 RSA（rustls 不实现静态 RSA 套件），
/// 未命中走 TLS1.3 + CHACHA20。TLS 终结因此走 OpenSSL 以同时覆盖两条通路；
/// 未编译该特性而启用 TLS 会明确报错，不会静默降级成明文。
#[cfg(feature = "tls-openssl")]
pub mod tls;

/// 启动 WS 监听：`server.tls.enabled` 为真时走 WSS，否则保持明文（与改动前一致）。
///
/// 监听方式的判定集中在这里，`main.rs` 只负责组合，避免逻辑散落在二进制里。
pub async fn serve_ws(
    app: Router,
    tls_cfg: &xz_core::config::TlsConfig,
    addr: std::net::SocketAddr,
) -> std::io::Result<()> {
    #[cfg(feature = "tls-openssl")]
    {
        tls::serve_ws(app, tls_cfg, addr).await
    }
    #[cfg(not(feature = "tls-openssl"))]
    {
        if tls_cfg.enabled {
            return Err(std::io::Error::other(
                "server.tls.enabled=true 但本二进制未编译 tls-openssl 特性；\
                 请重新编译或改用反向代理终结 TLS",
            ));
        }
        let listener = tokio::net::TcpListener::bind(addr).await?;
        axum::serve(listener, app).await
    }
}

/// OTA 接口路径，GET/POST 均可（设备固件两个方法都用）。
pub const OTA_PATH: &str = "/xiaozhi/ota/";
/// WebSocket 接入路径。
pub const WS_PATH: &str = "/xiaozhi/v1/";

/// 共享状态：目前只有配置与启动时刻，后续加入 provider 实例与连接注册表。
#[derive(Clone)]
pub struct AppState {
    pub config: Arc<xz_core::config::Config>,
    /// 进程启动时刻，供 `/healthz` 计算 `uptime_secs`。`Instant` 单调，不受系统时间调整影响。
    pub started_at: Instant,
}

impl AppState {
    /// 以"此刻"为启动时刻构造状态。`main.rs` 与单测都用它，避免各构造点漏填字段。
    pub fn new(config: xz_core::config::Config) -> Self {
        Self {
            config: Arc::new(config),
            started_at: Instant::now(),
        }
    }
}

/// OTA/HTTP 路由（`server.http_port`，默认 8003）。`/healthz` 与 OTA 同端口。
pub fn http_app(state: AppState) -> Router {
    Router::new()
        .route(OTA_PATH, get(ota::handle_ota).post(ota::handle_ota))
        .route(health::HEALTHZ_PATH, get(health::handle_healthz))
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
        AppState::new(config)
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

    /// SRE：`GET /healthz` 必须挂在 8003 的既有 router 上，返回 200 与
    /// `{status, version, uptime_secs}`，且不影响 OTA 路由（同一 router 上仍可访问）。
    #[tokio::test]
    async fn healthz_serves_status_version_and_uptime_on_http_router() {
        assert_eq!(health::HEALTHZ_PATH, "/healthz");
        let app = http_app(state());

        let res = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri(health::HEALTHZ_PATH)
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::OK);
        let body = axum::body::to_bytes(res.into_body(), 64 * 1024)
            .await
            .unwrap();
        let v: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(v["status"], "ok", "healthz 响应: {v}");
        assert_eq!(v["version"], env!("CARGO_PKG_VERSION"));
        assert!(v["uptime_secs"].is_u64(), "uptime_secs 必须存在: {v}");

        // 同一 router 上 OTA 仍然工作（新增路由不得破坏既有路由）。
        let ota = app
            .oneshot(
                Request::builder()
                    .uri(OTA_PATH)
                    .header("device-id", "aa:bb:cc:dd:ee:ff")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(ota.status(), StatusCode::OK);
    }
}
