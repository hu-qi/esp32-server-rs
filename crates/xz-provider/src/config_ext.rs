//! `ProviderEntry.extra` 的类型化读取工具。
//!
//! 上游各 provider 直接从 `config[name]` 字典里取值，缺失时往往在几百行后才因 `KeyError` 崩；
//! 这里把读取收敛成几个小函数，让工厂能在构造期给出「哪个字段缺了」的可读错误。

use xz_core::config::ProviderEntry;

/// 依次尝试多个键名（兼容上游 `api_key` / `api-key` / `apikey` 之类写法），返回第一个非空字符串。
pub fn str_field(entry: &ProviderEntry, keys: &[&str]) -> Option<String> {
    keys.iter()
        .find_map(|k| entry.extra.get(*k).and_then(serde_json::Value::as_str))
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
}

/// 字符串数组字段（如 sherpa-onnx 的额外参数）。
pub fn str_array_field(entry: &ProviderEntry, keys: &[&str]) -> Vec<String> {
    keys.iter()
        .find_map(|k| entry.extra.get(*k).and_then(serde_json::Value::as_array))
        .map(|arr| {
            arr.iter()
                .filter_map(serde_json::Value::as_str)
                .map(str::to_string)
                .collect()
        })
        .unwrap_or_default()
}

/// 数值字段，支持 YAML 里的整数与浮点。
pub fn f32_field(entry: &ProviderEntry, keys: &[&str]) -> Option<f32> {
    keys.iter()
        .find_map(|k| entry.extra.get(*k).and_then(serde_json::Value::as_f64))
        .map(|v| v as f32)
}

pub fn u32_field(entry: &ProviderEntry, keys: &[&str]) -> Option<u32> {
    keys.iter().find_map(|k| {
        entry
            .extra
            .get(*k)
            .and_then(serde_json::Value::as_u64)
            .map(|v| v as u32)
    })
}

pub fn bool_field(entry: &ProviderEntry, keys: &[&str], default: bool) -> bool {
    keys.iter()
        .find_map(|k| entry.extra.get(*k).and_then(serde_json::Value::as_bool))
        .unwrap_or(default)
}
