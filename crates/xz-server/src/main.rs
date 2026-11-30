//! 服务入口。与上游 app.py 对齐：先加载配置、再起 HTTP(OTA) 与 WS 两类监听。

use std::sync::Arc;

use axum::routing::{any, get};
use axum::Router;
use tower_http::trace::TraceLayer;
use tracing::info;
use xz_core::config::Config;

use xz_server::{ota, ws, AppState};

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    tracing_subscriber::fmt()
        .with_env_filter(tracing_subscriber::EnvFilter::from_default_env())
        .init();

    let cfg_path = std::env::args()
        .nth(1)
        .unwrap_or_else(|| "config.yaml".into());
    let raw = std::fs::read_to_string(&cfg_path)?;
    let config: Config = serde_yaml::from_str(&raw)?;

    let port = config.server.port;
    let http_port = config.server.http_port;
    info!(port, http_port, config = %cfg_path, "xiaozhi-rs starting");

    let state = AppState {
        config: Arc::new(config),
    };

    // WS 与 http 分端口，与上游一致（ws_server 用 server.port，SimpleHttpServer 用 http_port）
    let ws_state = state.clone();
    let ws_app = Router::new()
        .route("/xiaozhi/v1/", any(ws::handle_ws))
        .layer(TraceLayer::new_for_http())
        .with_state(ws_state);

    let http_app = Router::new()
        .route("/xiaozhi/ota/", get(ota::handle_ota).post(ota::handle_ota))
        .layer(TraceLayer::new_for_http())
        .with_state(state.clone());

    // 两个服务并行运行；任一退出即整体退出（与上游 asyncio.gather 语义一致）
    tokio::try_join!(
        async move {
            let listener = tokio::net::TcpListener::bind(("0.0.0.0", port)).await?;
            axum::serve(listener, ws_app)
                .await
                .map_err(|e| Box::new(e) as Box<dyn std::error::Error>)
        },
        async move {
            let listener = tokio::net::TcpListener::bind(("0.0.0.0", http_port)).await?;
            axum::serve(listener, http_app)
                .await
                .map_err(|e| Box::new(e) as Box<dyn std::error::Error>)
        }
    )?;
    Ok(())
}
