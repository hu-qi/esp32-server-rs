//! OTA 接口响应模型。
//!
//! 上游 `core/api/ota_handler.py` 根据 server 配置二选一下发 `websocket` 或 `mqtt`，
//! 并可选带 `firmware` 升级信息。设备端（小鸿 ota_http.c / ota.c）读的就是这些字段。

use serde::{Deserialize, Serialize};
use thiserror::Error;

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

impl OtaResponse {
    /// 响应级校验：`firmware` 键存在时其内容必须能过 [`Firmware::validate`]。
    ///
    /// 设备的 `ota_parse_check_response` 遇到非法 `firmware.size`/`sha256` 会**整包解析失败**
    /// （小鸿 `ota.c:568-602`），连 `websocket` 都拿不到 ⇒ 设备永久无法连上语音通道。
    /// 因此下发前必须先过这道闸，宁可不下发固件也不能下发非法固件。
    pub fn validate(&self) -> Result<(), FirmwareError> {
        match &self.firmware {
            Some(fw) => fw.validate(),
            None => Ok(()),
        }
    }

    /// 把非法 `firmware` 摘掉后返回自身（用于「配置有固件但字段不合法」时的安全回落）。
    ///
    /// 返回被摘掉的固件，便于调用方记录告警。
    pub fn take_invalid_firmware(&mut self) -> Option<Firmware> {
        match self.firmware.take() {
            Some(fw) if fw.validate().is_err() => Some(fw),
            Some(fw) => {
                self.firmware = Some(fw);
                None
            }
            None => None,
        }
    }
}

/// `firmware` 字段校验失败的原因。
///
/// 逐条对应小鸿 `ota.c:568-602` 的解析约束：`version`/`url` 必填、
/// `size` 必须是正整数、`sha256` 必须恰为 64 位十六进制。
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum FirmwareError {
    #[error("firmware.version 不能为空")]
    EmptyVersion,
    #[error("firmware.url 不能为空")]
    EmptyUrl,
    #[error("firmware.size 缺失（设备要求正整数，缺省会导致整包解析失败）")]
    MissingSize,
    #[error("firmware.size 必须为正整数，实际为 0")]
    ZeroSize,
    #[error("firmware.sha256 缺失（设备要求 64 位十六进制）")]
    MissingSha256,
    #[error("firmware.sha256 长度必须为 64，实际为 {0}")]
    Sha256Length(usize),
    #[error("firmware.sha256 必须是十六进制字符")]
    Sha256NotHex,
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

/// `firmware.sha256` 的合法长度：SHA-256 十六进制摘要的字符数。
pub const SHA256_HEX_LEN: usize = 64;

impl Firmware {
    /// 校验固件条目是否满足设备端解析约束（小鸿 `ota.c:568-602`）。
    ///
    /// 逐条规则：`version`/`url` 非空；`size` 存在且 `> 0`；
    /// `sha256` 存在、长度恰为 [`SHA256_HEX_LEN`]、且全是十六进制字符。
    /// 任一条不满足，设备会**整包解析失败**——所以非法固件宁可不下发。
    pub fn validate(&self) -> Result<(), FirmwareError> {
        if self.version.trim().is_empty() {
            return Err(FirmwareError::EmptyVersion);
        }
        if self.url.trim().is_empty() {
            return Err(FirmwareError::EmptyUrl);
        }
        match self.size {
            None => return Err(FirmwareError::MissingSize),
            Some(0) => return Err(FirmwareError::ZeroSize),
            Some(_) => {}
        }
        let sha = match self.sha256.as_deref() {
            None => return Err(FirmwareError::MissingSha256),
            Some(s) => s,
        };
        if sha.len() != SHA256_HEX_LEN {
            return Err(FirmwareError::Sha256Length(sha.len()));
        }
        if !sha.bytes().all(|b| b.is_ascii_hexdigit()) {
            return Err(FirmwareError::Sha256NotHex);
        }
        Ok(())
    }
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

    /// 合法 SHA-256（64 位十六进制），供校验用例复用。
    const SHA: &str = "9f86d081884c7d659a2feaa0c55ad015a3bf4f1b2b0b822cd15d6c15b0f00a08";

    fn valid_firmware() -> Firmware {
        Firmware {
            version: "3.0.2".into(),
            url: "https://x/firmware/3.0.2_ota.bin".into(),
            size: Some(1_048_576),
            sha256: Some(SHA.into()),
        }
    }

    /// 契约 A6（校验面）：合法固件必须通过 `validate()`。
    #[test]
    fn firmware_validate_accepts_positive_size_and_64_hex_sha256() {
        assert_eq!(valid_firmware().validate(), Ok(()));
        // 大写十六进制同样合法（设备按 isxdigit 判定）
        let mut upper = valid_firmware();
        upper.sha256 = Some(SHA.to_uppercase());
        assert_eq!(upper.validate(), Ok(()));
    }

    /// 契约 A6（校验面）：`size` 必须是正整数，0 / 缺省都必须被拒绝。
    #[test]
    fn firmware_validate_rejects_non_positive_or_missing_size() {
        let mut zero = valid_firmware();
        zero.size = Some(0);
        assert_eq!(zero.validate(), Err(FirmwareError::ZeroSize));

        let mut missing = valid_firmware();
        missing.size = None;
        assert_eq!(missing.validate(), Err(FirmwareError::MissingSize));
    }

    /// 契约 A6（校验面）：`sha256` 必须恰 64 位且全为十六进制字符。
    #[test]
    fn firmware_validate_rejects_bad_sha256() {
        let mut short = valid_firmware();
        short.sha256 = Some(SHA[..62].to_string());
        assert_eq!(short.validate(), Err(FirmwareError::Sha256Length(62)));

        let mut long = valid_firmware();
        long.sha256 = Some(format!("{SHA}00"));
        assert_eq!(long.validate(), Err(FirmwareError::Sha256Length(66)));

        // 长度对但含非 hex 字符（设备端会判定非法）
        let mut non_hex = valid_firmware();
        let mut bad = SHA.to_string();
        bad.replace_range(0..1, "z");
        non_hex.sha256 = Some(bad);
        assert_eq!(non_hex.validate(), Err(FirmwareError::Sha256NotHex));

        let mut missing = valid_firmware();
        missing.sha256 = None;
        assert_eq!(missing.validate(), Err(FirmwareError::MissingSha256));
    }

    #[test]
    fn firmware_validate_rejects_empty_version_or_url() {
        let mut no_version = valid_firmware();
        no_version.version = "   ".into();
        assert_eq!(no_version.validate(), Err(FirmwareError::EmptyVersion));

        let mut no_url = valid_firmware();
        no_url.url = String::new();
        assert_eq!(no_url.validate(), Err(FirmwareError::EmptyUrl));
    }

    /// 契约 A6（响应面）：未配置固件时响应合法；配置了非法固件时必须能被摘除，
    /// 避免下发导致设备整包解析失败、连 websocket 都拿不到。
    #[test]
    fn response_validation_and_invalid_firmware_removal() {
        // 无固件 → 合法
        assert_eq!(OtaResponse::default().validate(), Ok(()));

        // 合法固件 → 合法且摘不掉
        let mut ok = OtaResponse {
            firmware: Some(valid_firmware()),
            ..Default::default()
        };
        assert_eq!(ok.validate(), Ok(()));
        assert!(ok.take_invalid_firmware().is_none());
        assert!(ok.firmware.is_some(), "合法固件不得被摘除");

        // 非法固件 → 校验失败，且可被摘除（摘除后响应重新合法且无 firmware 键）
        let mut bad = OtaResponse {
            firmware: Some(Firmware {
                size: Some(0),
                ..valid_firmware()
            }),
            ..Default::default()
        };
        assert_eq!(bad.validate(), Err(FirmwareError::ZeroSize));
        assert!(bad.take_invalid_firmware().is_some());
        assert_eq!(bad.validate(), Ok(()), "摘除后必须重新合法");
        let v = serde_json::to_value(&bad).unwrap();
        assert!(v.get("firmware").is_none(), "非法固件不得出现在响应里: {v}");
    }
}
