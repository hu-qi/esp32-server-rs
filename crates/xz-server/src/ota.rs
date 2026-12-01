//! OTA 接口：设备上电后第一个请求，决定它连哪个 WS/MQTT 网关、是否升级固件。

use axum::extract::State;
use axum::http::HeaderMap;
use axum::Json;
use tracing::warn;
use xz_core::config::FirmwareConfig;
use xz_protocol::ota::{Firmware, OtaRequestHeaders, OtaResponse, ServerTime, Websocket};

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
///
/// 契约 A4：启用 `server.tls` 时 WS 端口已是 WSS，默认地址必须下发 `wss://`——
/// 小鸿 `ws_tls` 拒绝明文，下发 `ws://` 会让设备连不上。显式配置 `server.websocket`
/// 时仍原样下发（由运维保证 scheme 与监听一致）。
pub fn websocket_url(
    headers: &HeaderMap,
    configured: Option<&str>,
    port: u16,
    tls_enabled: bool,
) -> String {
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
    let scheme = if tls_enabled { "wss" } else { "ws" };
    format!("{scheme}://{host}:{port}/xiaozhi/v1/")
}

/// 解析配置里的时区偏移。
///
/// 上游 `ota_handler.py:224-227` 用 `timestamp`（**毫秒**）与
/// `timezone_offset`（**分钟**，`配置小时 * 60`）。配置沿用上游 `config.yaml`
/// 的写法（`"+8"` 表示东八区），因此这里把小时换算成分钟。
pub fn timezone_offset_minutes(raw: &str) -> i32 {
    let hours: f64 = raw.trim().parse().unwrap_or(8.0);
    (hours * 60.0).round() as i32
}

/// 把配置里的固件条目转成 OTA 响应里的 `firmware` 段，**过校验闸**。
///
/// 设备的 `ota_parse_check_response` 遇到非法 `size`/`sha256` 会整包解析失败
/// （小鸿 `ota.c:568-602`）——连 `websocket` 都拿不到，设备就永久连不上语音通道。
/// 因此宁可不下发固件（返回 `None` 并告警），也不能把非法固件发出去。
pub fn firmware_section(cfg: Option<&FirmwareConfig>) -> Option<Firmware> {
    let cfg = cfg?;
    let fw = Firmware {
        version: cfg.version.clone(),
        url: cfg.url.clone(),
        size: cfg.size,
        sha256: cfg.sha256.clone(),
    };
    match fw.validate() {
        Ok(()) => Some(fw),
        Err(e) => {
            warn!(
                version = %fw.version,
                url = %fw.url,
                reason = %e,
                "server.firmware 配置非法，已省略 firmware 段（设备会整包解析失败）"
            );
            None
        }
    }
}

pub async fn handle_ota(State(state): State<AppState>, headers: HeaderMap) -> Json<OtaResponse> {
    let _req = request_headers(&headers);
    let cfg = &state.config;
    let mut resp = OtaResponse {
        server_time: Some(ServerTime {
            // 上游 `int(round(time.time() * 1000))`：毫秒级 Unix 时间戳
            timestamp: chrono::Utc::now().timestamp_millis(),
            // 契约 A5：`timezone_offset` 为**分钟**，东八区 = 480。
            // 小时/分钟口径由 #11 统一，本 Issue 不改语义。
            timezone_offset: timezone_offset_minutes(&cfg.server.timezone_offset),
        }),
        websocket: Some(Websocket {
            url: websocket_url(
                &headers,
                cfg.server.websocket.as_deref(),
                cfg.server.port,
                cfg.server.tls.enabled,
            ),
            version: Some(cfg.xiaozhi.websocket_protocol_version),
            ..Default::default()
        }),
        firmware: firmware_section(cfg.server.firmware.as_ref()),
        ..Default::default()
    };
    // 防御性收口：无论上游怎么拼装，非法 firmware 都不得离开进程。
    if let Some(bad) = resp.take_invalid_firmware() {
        warn!(
            version = %bad.version,
            "OTA 响应含非法 firmware，已摘除"
        );
    }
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
            websocket_url(&h, Some("wss://api.example.com/xiaozhi/v1/"), 8000, false),
            "wss://api.example.com/xiaozhi/v1/"
        );
        assert_eq!(
            websocket_url(&h, Some("ws://你的ip/xiaozhi/v1/"), 8000, false),
            "ws://10.0.0.5:8000/xiaozhi/v1/"
        );
        // 显式配置优先于 TLS 自动 scheme：运维写什么就下发什么。
        assert_eq!(
            websocket_url(&h, Some("wss://api.example.com/xiaozhi/v1/"), 8000, true),
            "wss://api.example.com/xiaozhi/v1/"
        );
    }

    /// 契约 A4：启用 `server.tls` 且未显式配置 `server.websocket` 时，
    /// 默认地址必须下发 `wss://`，否则小鸿 `ws_tls` 拒绝明文、设备连不上。
    #[test]
    fn default_url_uses_wss_when_tls_is_enabled() {
        let h = hm(&[("host", "10.0.0.5:8000")]);
        assert_eq!(
            websocket_url(&h, None, 8000, false),
            "ws://10.0.0.5:8000/xiaozhi/v1/"
        );
        assert_eq!(
            websocket_url(&h, None, 8000, true),
            "wss://10.0.0.5:8000/xiaozhi/v1/"
        );
        // 占位符按“未配置”处理，同样跟随 TLS 选择 scheme。
        assert_eq!(
            websocket_url(&h, Some("ws://你的ip/xiaozhi/v1/"), 8000, true),
            "wss://10.0.0.5:8000/xiaozhi/v1/"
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

    /// 契约 A2：完整 OTA 请求头（小鸿固件实际发送组合）逐字段落位。
    #[test]
    fn parses_full_xiaohong_ota_header_set() {
        let h = hm(&[
            ("device-id", "F0:1A:2B:3C:4D:5E"),
            ("client-id", "0f1e2d3c-4b5a-6978-8796-a5b4c3d2e1f0"),
            ("activation-version", "1"),
            ("user-agent", "xiaohong-ota/1.0"),
            ("accept-language", "zh-CN"),
            ("serial-number", "F01A2B3C4D5E"),
            ("x-tenant-id", "2112375293665107969"),
            ("firmware-version", "3.0.1"),
        ]);
        let r = request_headers(&h);
        assert_eq!(r.device_id, "F0:1A:2B:3C:4D:5E");
        assert_eq!(r.activation_version.as_deref(), Some("1"));
        assert_eq!(r.serial_number.as_deref(), Some("F01A2B3C4D5E"));
        assert_eq!(r.tenant_id.as_deref(), Some("2112375293665107969"));
        assert_eq!(r.firmware_version.as_deref(), Some("3.0.1"));
    }

    /// 契约 A3：小鸿 Client-Id 是 UUID 形式，服务端必须原样接受，不得按 MAC 校验拒绝。
    #[test]
    fn uuid_client_id_is_accepted_verbatim() {
        let uuid = "0f1e2d3c-4b5a-6978-8796-a5b4c3d2e1f0";
        let h = hm(&[("device-id", "aa:bb:cc:dd:ee:ff"), ("client-id", uuid)]);
        let r = request_headers(&h);
        assert_eq!(r.client_id, uuid);
        assert_ne!(
            r.client_id, r.device_id,
            "显式 client-id 不得被 device-id 覆盖"
        );
    }

    fn cfg_without_mqtt() -> AppState {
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

    /// 契约 A7：OTA handler 在未配置 MQTT 网关时，响应 JSON 不含 `mqtt` 键。
    #[tokio::test]
    async fn handle_ota_omits_mqtt_key_without_gateway() {
        let state = cfg_without_mqtt();
        assert!(state.config.server.mqtt_gateway.is_none());
        let h = hm(&[
            ("host", "10.0.0.5:8000"),
            ("device-id", "aa:bb:cc:dd:ee:ff"),
        ]);
        let Json(resp) = handle_ota(State(state), h).await;
        let v = serde_json::to_value(&resp).unwrap();
        assert!(v.get("mqtt").is_none(), "不得出现 mqtt 键: {v}");
        assert!(v.get("websocket").is_some());
        assert_eq!(
            v["websocket"]["url"], "wss://api.example.com/xiaozhi/v1/",
            "配置了 websocket.address 时直接下发"
        );
        assert!(v.get("server_time").is_some());
    }

    /// 契约 A5：`server_time.timestamp` 是**毫秒**、`timezone_offset` 是**分钟**
    /// （上游 `ota_handler.py:224-227`：`time()*1000` 与 `时区小时 * 60`）。
    #[tokio::test]
    async fn server_time_uses_milliseconds_and_minute_offset() {
        let state = cfg_without_mqtt();
        let Json(resp) = handle_ota(State(state), hm(&[("device-id", "aa:bb:cc:dd:ee:ff")])).await;
        let st = resp.server_time.expect("必须下发 server_time");
        // 毫秒时间戳在当前年代应落在 1e12..1e13 区间（秒级约 1e9）。
        assert!(
            (1_000_000_000_000..10_000_000_000_000).contains(&st.timestamp),
            "timestamp 必须是毫秒级: {}",
            st.timestamp
        );
        assert_eq!(st.timezone_offset, 480, "东八区必须下发 480 分钟");
    }

    #[test]
    fn timezone_offset_is_converted_from_hours_to_minutes() {
        assert_eq!(timezone_offset_minutes("+8"), 480);
        assert_eq!(timezone_offset_minutes("8"), 480);
        assert_eq!(timezone_offset_minutes("-5"), -300);
        assert_eq!(timezone_offset_minutes("5.5"), 330);
        assert_eq!(timezone_offset_minutes("garbage"), 480, "非法值回落东八区");
    }

    /// 契约 A8（handler 层）：OTA 响应必须下发配置的 `websocket.version`，
    /// 小鸿固件据此选择二进制帧版本；缺省配置时为 1（裸 opus）。
    #[tokio::test]
    async fn handle_ota_emits_configured_websocket_version() {
        let state = cfg_without_mqtt();
        let v = serde_json::to_value(
            &handle_ota(
                State(state.clone()),
                hm(&[("device-id", "aa:bb:cc:dd:ee:ff")]),
            )
            .await
            .0,
        )
        .unwrap();
        assert_eq!(
            v["websocket"]["version"], state.config.xiaozhi.websocket_protocol_version,
            "handler 必须下发配置帧版本: {v}"
        );
        assert_eq!(
            v["websocket"]["version"], 1,
            "缺省配置必须是 v1 裸 opus: {v}"
        );
    }

    const SHA: &str = "9f86d081884c7d659a2feaa0c55ad015a3bf4f1b2b0b822cd15d6c15b0f00a08";

    fn cfg_with_firmware(fw: FirmwareConfig) -> AppState {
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
        let mut config = config;
        config.server.firmware = Some(fw);
        AppState::new(config)
    }

    fn valid_fw_cfg() -> FirmwareConfig {
        FirmwareConfig {
            version: "3.0.2".into(),
            url: "https://api.example.com/firmware/3.0.2_ota.bin".into(),
            size: Some(2_097_152),
            sha256: Some(SHA.into()),
        }
    }

    /// 契约 A9（handler 层）：配置了合法固件时，OTA 响应必须逐字段下发
    /// `version/url/size/sha256`，供设备做长度与摘要校验。
    #[tokio::test]
    async fn handle_ota_emits_valid_firmware_section() {
        let v = serde_json::to_value(
            &handle_ota(
                State(cfg_with_firmware(valid_fw_cfg())),
                hm(&[("device-id", "aa:bb:cc:dd:ee:ff")]),
            )
            .await
            .0,
        )
        .unwrap();
        assert_eq!(v["firmware"]["version"], "3.0.2");
        assert_eq!(
            v["firmware"]["url"],
            "https://api.example.com/firmware/3.0.2_ota.bin"
        );
        assert_eq!(v["firmware"]["size"], 2_097_152u64);
        assert_eq!(v["firmware"]["sha256"], SHA);
        // 合法固件不得影响其它段
        assert_eq!(v["websocket"]["version"], 1);
        assert!(v.get("mqtt").is_none());
    }

    /// 契约 A9（handler 层）：非法固件（size=0 / sha256 长度不足 / 缺失）
    /// **必须整段省略**，不得让设备拿到会导致整包解析失败的 JSON。
    #[tokio::test]
    async fn handle_ota_omits_invalid_firmware_section() {
        let mut zero_size = valid_fw_cfg();
        zero_size.size = Some(0);
        let mut short_sha = valid_fw_cfg();
        short_sha.sha256 = Some(SHA[..40].to_string());
        let mut no_sha = valid_fw_cfg();
        no_sha.sha256 = None;
        let mut no_size = valid_fw_cfg();
        no_size.size = None;
        let mut empty_url = valid_fw_cfg();
        empty_url.url = String::new();

        for (label, fw) in [
            ("size=0", zero_size),
            ("sha256 长度不足", short_sha),
            ("缺 sha256", no_sha),
            ("缺 size", no_size),
            ("url 为空", empty_url),
        ] {
            let v = serde_json::to_value(
                &handle_ota(
                    State(cfg_with_firmware(fw)),
                    hm(&[("device-id", "aa:bb:cc:dd:ee:ff")]),
                )
                .await
                .0,
            )
            .unwrap();
            assert!(
                v.get("firmware").is_none(),
                "{label}: 非法固件不得出现在 OTA 响应里: {v}"
            );
            // 其它段必须照常下发，设备仍能连上语音通道
            assert!(v.get("websocket").is_some(), "{label}: 不得丢 websocket 段");
            assert!(
                v.get("server_time").is_some(),
                "{label}: 不得丢 server_time"
            );
        }
    }

    /// 契约 A9：未配置 `server.firmware` 时不输出 `firmware` 键（与模型层一致）。
    #[test]
    fn firmware_section_is_none_without_config() {
        assert!(firmware_section(None).is_none());
        let mut fw = valid_fw_cfg();
        fw.size = Some(0);
        assert!(
            firmware_section(Some(&fw)).is_none(),
            "非法配置必须被过滤为 None"
        );
        assert!(firmware_section(Some(&valid_fw_cfg())).is_some());
    }
}
