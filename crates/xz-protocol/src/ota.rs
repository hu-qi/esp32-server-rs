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
            }),
            ..Default::default()
        };
        let v: serde_json::Value = serde_json::to_value(&r).unwrap();
        assert_eq!(v["firmware"]["version"], "1.6.1");
        assert_eq!(v["firmware"]["url"], "http://x/firmware/1.6.1.bin");
    }
}
