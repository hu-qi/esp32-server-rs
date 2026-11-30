//! 服务入口。与上游 app.py 对齐：先加载配置、再起 HTTP(OTA) 与 WS 两类监听。

use std::sync::Arc;

use tracing::{error, info};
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

    // 启动期构建四类 provider：`selected_module` 指向不存在的配置名、type 未注册、
    // 模型/端点配置非法时立即失败。上游 modules_initialize 在连接期才反射加载、
    // 失败只打日志继续跑；这里选择 fail-fast，避免带着空 provider 对外服务。
    let providers = match xz_provider::build_all(&config) {
        Ok(providers) => providers,
        Err(e) => {
            error!(error = %e, config = %cfg_path, "provider 初始化失败，拒绝启动");
            eprintln!("provider 初始化失败: {e}");
            std::process::exit(2);
        }
    };
    info!(
        vad = %config.selected_module.vad,
        asr = %config.selected_module.asr,
        llm = %config.selected_module.llm,
        tts = %config.selected_module.tts,
        "providers ready"
    );

    let port = config.server.port;
    let http_port = config.server.http_port;
    info!(port, http_port, config = %cfg_path, "xiaozhi-rs starting");

    let state = AppState::new(Arc::new(config)).with_providers(Arc::new(providers));

    // 路由在 lib 中集中定义（测试复用同一套路由），这里只负责监听。
    // WS 与 http 分端口，与上游一致（ws_server 用 server.port，SimpleHttpServer 用 http_port）
    let ws_app = ws_app(state.clone());
    let http_app = http_app(state);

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
