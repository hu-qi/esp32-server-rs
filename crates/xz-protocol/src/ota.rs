//! OTA 接口响应模型。
//!
//! 上游 `core/api/ota_handler.py` 根据 server 配置二选一下发 `websocket` 或 `mqtt`，
//! 并可选带 `firmware` 升级信息。设备端（小鸿 ota_http.c / ota.c）读的就是这些字段。

use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Default)]
pub struct OtaResponse {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub server_time: Option<ServerTime>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub firmware: Option<Firmware>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub websocket: Option<Websocket>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mqtt: Option<Mqtt>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Default)]
pub struct ServerTime {
    pub timestamp: i64,
    pub timezone_offset: i32,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Default)]
pub struct Websocket {
    pub url: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub token: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub version: Option<u8>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Default)]
pub struct Firmware {
    pub version: String,
    pub url: String,
    /// 固件字节数；设备要求为正整数，否则整包解析失败（小鸿 `ota.c:568-602`）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub size: Option<u64>,
    /// 固件 SHA-256，设备要求 64 位小写/大写十六进制（小鸿 `ota.c:568-602`）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sha256: Option<String>,
}

/// MQTT 网关下发配置。client_id 规则为 `group_id@@@mac@@@mac`（见上游 ota_handler）。
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Default)]
pub struct Mqtt {
    pub endpoint: String,
    pub client_id: String,
    pub username: String,
    pub password: String,
    pub publish_topic: String,
    pub subscribe_topic: String,
}

/// 设备上电请求 OTA 时携带的请求头（服务端据此识别型号/版本，决定是否下发新固件）。
#[derive(Debug, Clone, Default, PartialEq)]
pub struct OtaRequestHeaders {
    pub device_id: String,
    pub client_id: String,
    pub firmware_version: Option<String>,
    pub activation_version: Option<String>,
    pub serial_number: Option<String>,
    pub user_agent: Option<String>,
    pub tenant_id: Option<String>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn empty_response_omits_absent_sections() {
        // 关键契约：未配置 mqtt_gateway 时不得出现 "mqtt" 键，否则设备会连错网关
        let r = OtaResponse {
            websocket: Some(Websocket {
                url: "wss://x/xiaozhi/v1/".into(),
                ..Default::default()
            }),
            ..Default::default()
        };
        let json = serde_json::to_string(&r).unwrap();
        assert!(json.contains("\"websocket\""));
        assert!(!json.contains("\"mqtt\""));
        assert!(!json.contains("\"firmware\""));
    }

    #[test]
    fn firmware_upgrade_section_shape() {
        let r = OtaResponse {
            firmware: Some(Firmware {
                version: "1.6.1".into(),
                url: "http://x/firmware/1.6.1.bin".into(),
                ..Default::default()
            }),
            ..Default::default()
        };
        let v: serde_json::Value = serde_json::to_value(&r).unwrap();
        assert_eq!(v["firmware"]["version"], "1.6.1");
        assert_eq!(v["firmware"]["url"], "http://x/firmware/1.6.1.bin");
    }

    /// 契约 A6：下发 firmware 时 size 必须是正整数、sha256 必须是 64 位十六进制。
    #[test]
    fn firmware_check_response_carries_positive_size_and_64_hex_sha256() {
        let sha256 = "9f86d081884c7d659a2feaa0c55ad015a3bf4f1b2b0b822cd15d6c15b0f00a08";
        assert_eq!(sha256.len(), 64);
        let r = OtaResponse {
            firmware: Some(Firmware {
                version: "1.6.1".into(),
                url: "https://x/firmware/1.6.1_ota.bin".into(),
                size: Some(1_048_576),
                sha256: Some(sha256.into()),
            }),
            ..Default::default()
        };
        let v: serde_json::Value = serde_json::to_value(&r).unwrap();
        assert_eq!(v["firmware"]["size"], 1_048_576);
        assert_eq!(v["firmware"]["sha256"].as_str().unwrap().len(), 64);
        assert!(v["firmware"]["sha256"]
            .as_str()
            .unwrap()
            .chars()
            .all(|c| c.is_ascii_hexdigit()));
        // 未配置固件时不输出 firmware 键（设备不会收到空升级信息）
        let empty = serde_json::to_value(OtaResponse::default()).unwrap();
        assert!(empty.get("firmware").is_none());
    }

    /// 契约 A7：未配置 MQTT 网关时响应中不得出现 `mqtt` 键（否则设备按错误网关连接）。
    #[test]
    fn response_never_serializes_mqtt_without_gateway_config() {
        let r = OtaResponse {
            server_time: Some(ServerTime {
                timestamp: 0,
                timezone_offset: 8,
            }),
            websocket: Some(Websocket {
                url: "ws://host:8000/xiaozhi/v1/".into(),
                token: None,
                version: Some(1),
            }),
            ..Default::default()
        };
        let v = serde_json::to_value(&r).unwrap();
        assert!(
            v.get("mqtt").is_none(),
            "未配置 MQTT 时不得出现 mqtt 键: {v}"
        );
        assert_eq!(v["websocket"]["version"], 1);
        assert_eq!(v["server_time"]["timezone_offset"], 8);
        // 配了网关时才允许出现，且字段齐全
        let with = OtaResponse {
            mqtt: Some(Mqtt {
                endpoint: "mqtt://broker:1883".into(),
                client_id: "gid@@@mac@@@mac".into(),
                username: "u".into(),
                password: "p".into(),
                publish_topic: "p".into(),
                subscribe_topic: "s".into(),
            }),
            ..Default::default()
        };
        let v = serde_json::to_value(&with).unwrap();
        assert_eq!(v["mqtt"]["client_id"], "gid@@@mac@@@mac");
    }
    #[test]
    fn websocket_version_is_emitted_for_xiaohong() {
        // 小鸿固件按 websocket.version 选帧格式；下发后必须原样出现在 JSON 中。
        let r = OtaResponse {
            websocket: Some(Websocket {
                url: "wss://x/xiaozhi/v1/".into(),
                version: Some(2),
                ..Default::default()
            }),
            ..Default::default()
        };
        let v: serde_json::Value = serde_json::to_value(&r).unwrap();
        assert_eq!(v["websocket"]["version"], 2);
    }

    #[test]
    fn websocket_version_is_omitted_when_unset() {
        // 不配置时省略该键，保持与上游 ota_handler.py 字节级一致。
        let r = OtaResponse {
            websocket: Some(Websocket {
                url: "wss://x/xiaozhi/v1/".into(),
                ..Default::default()
            }),
            ..Default::default()
        };
        let v: serde_json::Value = serde_json::to_value(&r).unwrap();
        assert!(
            v["websocket"].get("version").is_none(),
            "未配置时不得输出 version 键"
        );
    }
}
