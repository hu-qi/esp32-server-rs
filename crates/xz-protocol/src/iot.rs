//! 设备 IoT 通道：上行描述/状态与下行命令。
//!
//! 上游语义基线见 `docs/knowledge/02-xiaozhi-protocol-spec.md:162-183`：
//! - 上行 `iot`：`descriptors[]`（能力描述）或 `states[]`（当前状态），至少一个；
//! - 下行 `iot`：`{"type":"iot","commands":[{"name","method","parameters"?}]}`。
//!
//! 注意 `success` / `payload` **不属于**下行 iot 帧：前者是工具执行结果回填给 LLM 的内部字段，
//! 后者是 mcp 帧的外层键。协议层只表达设备真正看到的字段，避免把内部状态泄漏进设备协议。

use std::collections::BTreeMap;

use serde::{Deserialize, Deserializer, Serialize};
use serde_json::{Map, Value};

/// 上行 iot 帧。`descriptors` / `states` 至少一个（上游 `iot_handler.py:15-87`）。
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
pub struct IotUplink {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub descriptors: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub states: Option<Value>,
}

impl IotUplink {
    /// 解析设备能力描述。
    ///
    /// 真实设备（上游 `iot_handler.py`）发数组；早期样例/契约 C1 里也出现过对象形状
    /// `{"speaker": {...}}`。两种都接受，对象形状缺 `name` 时用键名兜底，避免同一份
    /// 协议在不同固件版本上解析失败。
    pub fn parse_descriptors(&self) -> Vec<IotDescriptor> {
        let Some(v) = &self.descriptors else {
            return Vec::new();
        };
        match v {
            Value::Array(items) => items
                .iter()
                .filter_map(|item| IotDescriptor::from_value(item.clone(), None))
                .collect(),
            Value::Object(map) => map
                .iter()
                .filter_map(|(name, item)| IotDescriptor::from_value(item.clone(), Some(name)))
                .collect(),
            _ => Vec::new(),
        }
    }

    /// 解析设备上报的状态。形状 `[{"name":设备名,"state":{属性:值}}]`，同样容忍对象形状。
    pub fn parse_states(&self) -> Vec<IotState> {
        let Some(v) = &self.states else {
            return Vec::new();
        };
        match v {
            Value::Array(items) => items
                .iter()
                .filter_map(|item| IotState::from_value(item.clone(), None))
                .collect(),
            Value::Object(map) => map
                .iter()
                .filter_map(|(name, item)| IotState::from_value(item.clone(), Some(name)))
                .collect(),
            _ => Vec::new(),
        }
    }
}

/// 设备能力描述。字段全部可缺省：上游对不完整描述是「尽量解析、缺的跳过」，不是整体报错。
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
pub struct IotDescriptor {
    #[serde(default, deserialize_with = "null_as_default")]
    pub name: String,
    #[serde(default, deserialize_with = "null_as_default")]
    pub description: String,
    #[serde(default, deserialize_with = "null_as_default")]
    pub properties: BTreeMap<String, IotField>,
    #[serde(default, deserialize_with = "null_as_default")]
    pub methods: BTreeMap<String, IotMethod>,
}

impl IotDescriptor {
    fn from_value(v: Value, default_name: Option<&String>) -> Option<Self> {
        let mut d: IotDescriptor = serde_json::from_value(v).ok()?;
        if d.name.is_empty() {
            d.name = default_name.cloned().unwrap_or_default();
        }
        if d.name.is_empty() && d.methods.is_empty() && d.properties.is_empty() {
            return None;
        }
        Some(d)
    }

    /// `properties` 缺省时由 methods 参数反推（上游 `iot_handler.py:35-48`）。
    /// 返回的属性值为初值：number→0、boolean→false、其余空串（`iot_descriptor.py:24-29`）。
    pub fn derived_properties(&self) -> BTreeMap<String, IotField> {
        if !self.properties.is_empty() {
            return self.properties.clone();
        }
        let mut out = BTreeMap::new();
        for method in self.methods.values() {
            for (param, field) in &method.parameters {
                out.entry(param.clone()).or_insert_with(|| field.clone());
            }
        }
        out
    }
}

/// 属性/参数描述：`{"description":..., "type":...}`。
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
pub struct IotField {
    #[serde(default, deserialize_with = "null_as_default")]
    pub description: String,
    #[serde(default, rename = "type", deserialize_with = "null_as_default")]
    pub value_type: String,
}

impl IotField {
    /// 映射为 JSON Schema 的 type；未声明按 string，与设备默认初值策略一致。
    pub fn json_type(&self) -> &'static str {
        match self.value_type.as_str() {
            "number" => "number",
            "integer" => "integer",
            "boolean" => "boolean",
            _ => "string",
        }
    }

    /// 状态值是否与声明的类型一致。
    ///
    /// 空 `type` 表示设备没声明类型，此时不做校验（上游只在声明了类型时才比较，
    /// `iot_handler.py:68-87`）。
    pub fn accepts(&self, value: &Value) -> bool {
        match self.value_type.as_str() {
            "number" | "integer" => value.is_number(),
            "boolean" => value.is_boolean(),
            "string" => value.is_string(),
            _ => true,
        }
    }
}

/// 方法描述：`{"description":..., "parameters":{参数:{description,type}}}`。
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
pub struct IotMethod {
    #[serde(default, deserialize_with = "null_as_default")]
    pub description: String,
    #[serde(default, deserialize_with = "null_as_default")]
    pub parameters: BTreeMap<String, IotField>,
}

impl IotMethod {
    /// 转 OpenAI function parameters（JSON Schema object）。参数全部列为 required，
    /// 与上游把方法参数当作必填的语义一致。
    pub fn parameters_schema(&self) -> Value {
        let mut props = Map::new();
        let mut required = Vec::with_capacity(self.parameters.len());
        for (name, field) in &self.parameters {
            props.insert(
                name.clone(),
                serde_json::json!({"type": field.json_type(), "description": field.description}),
            );
            required.push(Value::String(name.clone()));
        }
        serde_json::json!({"type": "object", "properties": props, "required": required})
    }
}

/// 设备上报的状态。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct IotState {
    pub name: String,
    #[serde(default, deserialize_with = "null_as_default")]
    pub state: BTreeMap<String, Value>,
}

impl IotState {
    fn from_value(v: Value, default_name: Option<&String>) -> Option<Self> {
        let raw = v.get("state").cloned().unwrap_or(v.clone());
        let mut state: IotState = serde_json::from_value(serde_json::json!({
            "name": v.get("name").and_then(Value::as_str).or(default_name.map(String::as_str)).unwrap_or(""),
            "state": raw,
        }))
        .ok()?;
        if state.name.is_empty() {
            state.name = default_name.cloned().unwrap_or_default();
        }
        if state.name.is_empty() {
            return None;
        }
        Some(state)
    }
}

/// 下行 iot 命令：设备执行的最小单元。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct IotCommand {
    pub name: String,
    pub method: String,
    /// 无参数时省略该键（上游 `parameters` 为可选字段）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parameters: Option<Value>,
}

/// 下行 iot 帧体。`type` 由 [`crate::json::ServerMessage`] 的 enum tag 输出。
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
pub struct IotDownlink {
    pub commands: Vec<IotCommand>,
}

fn null_as_default<'de, D, T>(deserializer: D) -> Result<T, D::Error>
where
    D: Deserializer<'de>,
    T: Deserialize<'de> + Default,
{
    Ok(Option::<T>::deserialize(deserializer)?.unwrap_or_default())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn uplink(raw: &str) -> IotUplink {
        serde_json::from_str(raw).unwrap()
    }

    /// 验收 M2-1：上行数组形状解析出完整的设备名/方法/参数描述。
    #[test]
    fn parses_device_descriptors_as_array() {
        let up = uplink(
            r#"{"descriptors":[{"name":"speaker","description":"扬声器",
                 "properties":{"volume":{"description":"音量","type":"number"}},
                 "methods":{"set_volume":{"description":"设置音量",
                   "parameters":{"volume":{"description":"音量0-100","type":"number"}}}}}]}"#,
        );
        let d = up.parse_descriptors();
        assert_eq!(d.len(), 1);
        assert_eq!(d[0].name, "speaker");
        let m = &d[0].methods["set_volume"];
        assert_eq!(m.parameters["volume"].json_type(), "number");
        assert_eq!(
            m.parameters_schema(),
            serde_json::json!({"type":"object","properties":{"volume":{"type":"number","description":"音量0-100"}},"required":["volume"]})
        );
    }

    /// 兼容旧样例：对象形状 `{"speaker":{...}}`，缺 name 时以键名兜底。
    #[test]
    fn parses_object_shaped_descriptors_with_key_as_name() {
        let up = uplink(r#"{"descriptors":{"speaker":{"name":"扬声器"}}}"#);
        let d = up.parse_descriptors();
        assert_eq!(d.len(), 1);
        assert_eq!(d[0].name, "扬声器");
    }

    /// properties 缺省时由 methods 参数反推；两者皆空则视为无能力。
    #[test]
    fn derives_properties_from_method_parameters() {
        let up = uplink(
            r#"{"descriptors":[{"name":"lamp","methods":{"set_power":{"parameters":{"on":{"type":"boolean"}}}}},
                                {"name":"empty"}]}"#,
        );
        let d = up.parse_descriptors();
        assert_eq!(d.len(), 2);
        assert_eq!(d[0].derived_properties().len(), 1);
        assert!(d[1].derived_properties().is_empty());
    }

    #[test]
    fn state_value_type_must_match_declared_type() {
        let number = IotField {
            description: "音量".into(),
            value_type: "number".into(),
        };
        assert!(number.accepts(&serde_json::json!(50)));
        assert!(!number.accepts(&serde_json::json!("50")));
        let untyped = IotField::default();
        assert!(untyped.accepts(&serde_json::json!("anything")));
    }

    /// 验收 M2-1：上行/下行 iot 字段 round-trip 一致（含 parameters 省略）。
    #[test]
    fn iot_downlink_roundtrip_preserves_commands_and_omits_absent_parameters() {
        let frame = crate::json::ServerMessage::Iot(IotDownlink {
            commands: vec![
                IotCommand {
                    name: "speaker".into(),
                    method: "set_volume".into(),
                    parameters: Some(serde_json::json!({"volume": 60})),
                },
                IotCommand {
                    name: "lamp".into(),
                    method: "turn_on".into(),
                    parameters: None,
                },
            ],
        });
        let json = serde_json::to_string(&frame).unwrap();
        assert_eq!(
            json,
            r#"{"type":"iot","commands":[{"name":"speaker","method":"set_volume","parameters":{"volume":60}},{"name":"lamp","method":"turn_on"}]}"#
        );
        let back: crate::json::ServerMessage = serde_json::from_str(&json).unwrap();
        assert_eq!(back, frame);
    }

    /// 契约 C1 不得回归：上行 iot 解析成 IotUplink，字段不丢。
    #[test]
    fn uplink_iot_roundtrip_keeps_descriptors_and_states() {
        let raw = r#"{"type":"iot","descriptors":[{"name":"speaker"}],"states":[{"name":"speaker","state":{"volume":50}}]}"#;
        let msg: crate::json::ClientMessage = serde_json::from_str(raw).unwrap();
        let crate::json::ClientMessage::Iot(up) = &msg else {
            panic!("应为 iot 上行: {msg:?}");
        };
        assert_eq!(up.parse_descriptors()[0].name, "speaker");
        let states = up.parse_states();
        assert_eq!(states[0].name, "speaker");
        assert_eq!(states[0].state["volume"], serde_json::json!(50));
        assert_eq!(serde_json::to_string(&msg).unwrap(), raw);
    }
}
