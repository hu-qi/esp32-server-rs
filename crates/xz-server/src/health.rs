//! 运维探活端点 `GET /healthz`。
//!
//! 定位说明：这是**部署层**的健康检查，不属于设备协议（设备永远不请求它），
//! 因此响应结构留在 `xz-server`，不下沉到 `xz-protocol`——避免把运维字段
//! 写进对第三方固件生效的协议契约。
//!
//! 返回值只依赖进程内状态（启动时刻 + 编译期版本号），不访问网络与配置，
//! 因此探活本身不会因 provider/网关故障而误报。

use std::time::Instant;

use axum::extract::State;
use axum::Json;
use serde::Serialize;

use crate::AppState;

/// 探活路径。与 OTA 同端口（`server.http_port`，默认 8003）。
pub const HEALTHZ_PATH: &str = "/healthz";

/// `GET /healthz` 响应体。
#[derive(Debug, Clone, Serialize)]
pub struct HealthResponse {
    /// 固定 `ok`：能走到 handler 就代表进程与监听正常。
    pub status: &'static str,
    /// 编译期写入的 crate 版本（不是运行时配置版本）。
    pub version: &'static str,
    /// 进程启动至今的秒数（非负，monotonic）。
    pub uptime_secs: u64,
}

/// 由启动时刻生成响应快照。抽成纯函数以便单测不依赖 HTTP。
pub fn snapshot(started_at: Instant) -> HealthResponse {
    HealthResponse {
        status: "ok",
        version: env!("CARGO_PKG_VERSION"),
        uptime_secs: started_at.elapsed().as_secs(),
    }
}

pub async fn handle_healthz(State(state): State<AppState>) -> Json<HealthResponse> {
    Json(snapshot(state.started_at))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    #[test]
    fn snapshot_reports_ok_version_and_uptime() {
        let started = Instant::now() - Duration::from_secs(42);
        let h = snapshot(started);
        assert_eq!(h.status, "ok");
        assert_eq!(h.version, env!("CARGO_PKG_VERSION"));
        assert!(
            h.uptime_secs >= 42,
            "uptime 应不小于已过去的秒数: {}",
            h.uptime_secs
        );
    }

    #[test]
    fn snapshot_serializes_to_expected_field_names() {
        let v = serde_json::to_value(snapshot(Instant::now())).unwrap();
        assert_eq!(v["status"], "ok");
        assert!(v["version"].is_string());
        assert!(v["uptime_secs"].is_u64());
    }
}
