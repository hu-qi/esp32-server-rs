//! OTA 接口：设备上电后第一个请求，决定它连哪个 WS/MQTT 网关、是否升级固件。

use axum::extract::State;
use axum::http::HeaderMap;
use axum::Json;
use xz_protocol::ota::{OtaRequestHeaders, OtaResponse, ServerTime, Websocket};

use crate::AppState;

/// 从上游 ota_handler 的判断逻辑里提取设备身份头。
pub fn request_headers(headers: &HeaderMap) -> OtaRequestHeaders {
    let get = |k: &str| {
        headers
            .get(k)
            .and_then(|v| v.to_str().ok())
            .map(str::to_string)
    };
    OtaRequestHeaders {
        device_id: get("device-id").unwrap_or_default(),
        client_id: get("client-id").unwrap_or_else(|| get("device-id").unwrap_or_default()),
        firmware_version: get("firmware-version"),
        activation_version: get("activation-version"),
        serial_number: get("serial-number"),
        user_agent: get("user-agent"),
        tenant_id: get("x-tenant-id"),
    }
}

/// 对应上游 `_get_websocket_url`：配置里写了具体地址就用它，否则按请求 host 拼默认地址。
pub fn websocket_url(headers: &HeaderMap, configured: Option<&str>, port: u16) -> String {
    if let Some(cfg) = configured {
        if !cfg.contains("你的") && !cfg.trim().is_empty() {
            return cfg.to_string();
        }
    }
    let host = headers
        .get("host")
        .and_then(|v| v.to_str().ok())
        .and_then(|h| h.split(':').next())
        .unwrap_or("127.0.0.1");
    format!("ws://{host}:{port}/xiaozhi/v1/")
}

pub async fn handle_ota(State(state): State<AppState>, headers: HeaderMap) -> Json<OtaResponse> {
    let _req = request_headers(&headers);
    let cfg = &state.config;
    let resp = OtaResponse {
        server_time: Some(ServerTime {
            timestamp: chrono::Utc::now().timestamp(),
            timezone_offset: cfg.server.timezone_offset.parse().unwrap_or(8),
        }),
        websocket: Some(Websocket {
            url: websocket_url(&headers, cfg.server.websocket.as_deref(), cfg.server.port),
            ..Default::default()
        }),
        ..Default::default()
    };
    Json(resp)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn hm(pairs: &[(&str, &str)]) -> HeaderMap {
        let mut h = HeaderMap::new();
        for (k, v) in pairs {
            h.insert(
                k.parse::<axum::http::HeaderName>().unwrap(),
                v.parse().unwrap(),
            );
        }
        h
    }

    #[test]
    fn configured_websocket_wins_unless_placeholder() {
        let h = hm(&[("host", "10.0.0.5:8000")]);
        assert_eq!(
            websocket_url(&h, Some("wss://api.example.com/xiaozhi/v1/"), 8000),
            "wss://api.example.com/xiaozhi/v1/"
        );
        assert_eq!(
            websocket_url(&h, Some("ws://你的ip/xiaozhi/v1/"), 8000),
            "ws://10.0.0.5:8000/xiaozhi/v1/"
        );
    }

    #[test]
    fn derives_device_headers_like_upstream() {
        let h = hm(&[
            ("device-id", "aa:bb:cc:dd:ee:ff"),
            ("user-agent", "xiaohong-ota/1.0"),
        ]);
        let r = request_headers(&h);
        assert_eq!(r.device_id, "aa:bb:cc:dd:ee:ff");
        assert_eq!(
            r.client_id, "aa:bb:cc:dd:ee:ff",
            "缺 client-id 时回退 device-id"
        );
        assert_eq!(r.user_agent.as_deref(), Some("xiaohong-ota/1.0"));
    }
}
