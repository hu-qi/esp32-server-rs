//! 服务入口。与上游 app.py 对齐：先加载配置、再起 HTTP(OTA) 与 WS 两类监听。
//!
//! WS 端口是否走 TLS（WSS）由 `server.tls.enabled` 决定，缺省关闭。
//! 小鸿按 URL 判据分流：命中判据走 TLS1.2 静态 RSA、未命中走 TLS1.3+CHACHA20，
//! 原生 WSS 用 OpenSSL 同时覆盖两条通路（见 `xz_server::tls`）；
//! 不启用时监听行为与改动前完全一致。

use std::net::SocketAddr;

use tracing::{error, info, warn};
use xz_core::config::Config;

use xz_server::{http_app, ws_app, AppState};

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

    // 启动期构建一次 provider 校验配置：`selected_module` 指向不存在的名字、type 未注册、
    // 模型/端点配置非法时立即失败（退出码 2），避免带着半可用 provider 对外服务。
    if let Err(e) = xz_provider::build_session_providers(&config) {
        error!(error = %e, config = %cfg_path, "provider 初始化失败，拒绝启动");
        eprintln!("provider 初始化失败: {e}");
        std::process::exit(2);
    }

    let port = config.server.port;
    let http_port = config.server.http_port;
    info!(port, http_port, config = %cfg_path, "xiaozhi-rs starting");

    // TLS 配置在启动期就校验：宁可不启动，也不要起一个设备永远连不上的端口。
    if let Err(e) = config.server.tls.validate() {
        return Err(format!("{}（配置文件 {cfg_path}）", e).into());
    }
    let tls_cfg = config.server.tls.clone();
    if tls_cfg.enabled {
        info!(
            min_version = %tls_cfg.min_version,
            "WS 端口启用 WSS；小鸿两条 TLS 通路（TLS1.2 静态 RSA / TLS1.3 CHACHA20）都要覆盖，切勿只开 TLS1.3"
        );
    } else {
        warn!("WS 端口未启用 TLS（明文）；小鸿 ws_tls 通路拒绝明文，生产环境需启用或走反向代理");
    }

    let state = AppState::new(config);

    // 路由在 lib 中集中定义（测试复用同一套路由），这里只负责监听。
    // WS 与 http 分端口，与上游一致（ws_server 用 server.port，SimpleHttpServer 用 http_port）
    let ws_app = ws_app(state.clone());
    let http_app = http_app(state);

    // 两个服务并行运行；任一退出即整体退出（与上游 asyncio.gather 语义一致）
    tokio::try_join!(
        async move {
            xz_server::serve_ws(ws_app, &tls_cfg, SocketAddr::from(([0, 0, 0, 0], port)))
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
