//! Provider 工厂注册表：把上游「配置名 → type → 构造器」的两级分发收敛成一处。
//!
//! 两级寻址与上游一致：
//! 1. `selected_module.<KIND>` 给出**配置名**；
//! 2. 该配置名的条目里 `type` 决定用哪个**工厂**。
//!
//! 上游 `modules_initialize.py` 用 `importlib` 反射按 type 找同名模块，找不到就抛异常；
//! Rust 没有反射，改为显式注册 `type -> fn(&ProviderEntry)`，未注册的 type 直接报错。

use std::collections::BTreeMap;

use xz_core::config::{ProviderEntry, ProviderTable};
use xz_core::{Error, Result};

/// 构造器签名：拿配置条目，返回能力对象或错误。
pub type Factory<T> = fn(&ProviderEntry) -> Result<T>;

#[derive(Default)]
pub struct Registry<T> {
    factories: BTreeMap<&'static str, Factory<T>>,
}

impl<T> Registry<T> {
    pub fn new() -> Self {
        Self {
            factories: BTreeMap::new(),
        }
    }

    pub fn register(&mut self, kind: &'static str, factory: Factory<T>) -> &mut Self {
        self.factories.insert(kind, factory);
        self
    }

    /// 宽松构建：配置名不存在时返回 `Ok(None)`。
    ///
    /// 保留该语义供「可选 provider」（如尚未实现的 Memory/Intent）复用；
    /// **启动路径必须用 [`Self::build_required`]**，否则未知配置名会被静默吞掉。
    pub fn build(&self, table: &ProviderTable, selected: &str) -> Result<Option<T>> {
        let Some(entry) = table.select(selected) else {
            return Ok(None);
        };
        self.instantiate(entry, selected, "").map(Some)
    }

    /// 强制构建：`selected_module` 指向不存在的配置名、或条目 `type` 未注册时都返回
    /// `Error::Provider`，并在错误文本里列出可用配置名 / 已注册类型。
    ///
    /// `kind` 是配置节名（`"ASR"` / `"LLM"` / `"TTS"` / `"VAD"`），同时作为
    /// `Error::Provider` 的 provider 标识，便于日志区分是哪一类 provider 出问题。
    pub fn build_required(
        &self,
        table: &ProviderTable,
        selected: &str,
        kind: &'static str,
    ) -> Result<T> {
        if selected.trim().is_empty() {
            return Err(Error::Provider {
                provider: kind,
                source: format!(
                    "selected_module.{kind} 未配置；{kind} 节可用配置名: {:?}",
                    table.names()
                )
                .into(),
            });
        }
        let Some(entry) = table.select(selected) else {
            return Err(Error::Provider {
                provider: kind,
                source: format!(
                    "selected_module.{kind} = '{selected}' 在 {kind} 节中不存在；可用配置名: {:?}",
                    table.names()
                )
                .into(),
            });
        };
        self.instantiate(entry, selected, kind)
    }

    pub fn kinds(&self) -> Vec<&'static str> {
        self.factories.keys().copied().collect()
    }

    fn instantiate(&self, entry: &ProviderEntry, selected: &str, kind: &'static str) -> Result<T> {
        let factory = self.factories.get(entry.r#type.as_str()).ok_or_else(|| {
            // `Error::Provider.provider` 是 &'static str；宽松构建没有类别时用 "registry" 兜底。
            let producer: &'static str = if kind.is_empty() { "registry" } else { kind };
            Error::Provider {
                provider: producer,
                source: format!(
                    "配置 '{selected}' 的 type '{}' 未注册；已注册类型: {:?}",
                    entry.r#type,
                    self.kinds()
                )
                .into(),
            }
        })?;
        factory(entry)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn entry(kind: &str, extra: serde_json::Value) -> ProviderEntry {
        ProviderEntry {
            r#type: kind.into(),
            extra: extra.as_object().cloned().unwrap_or_default(),
        }
    }

    #[test]
    fn builds_selected_entry_by_type() {
        fn make(_e: &ProviderEntry) -> Result<String> {
            Ok("built".into())
        }
        let mut reg = Registry::<String>::new();
        reg.register("edge", make);
        let mut table = ProviderTable::new();
        table.insert(
            "EdgeTTS".into(),
            entry("edge", json!({"voice": "zh-CN-XiaoxiaoNeural"})),
        );
        assert_eq!(reg.build(&table, "EdgeTTS").unwrap(), Some("built".into()));
        assert_eq!(reg.build(&table, "Missing").unwrap(), None);
    }

    #[test]
    fn unknown_type_fails_loudly_with_registered_list() {
        let mut reg = Registry::<String>::new();
        reg.register("edge", |_| Ok("x".into()));
        let mut table = ProviderTable::new();
        table.insert("Foo".into(), entry("unknown", json!({})));
        let err = reg.build(&table, "Foo").unwrap_err();
        assert!(matches!(err, Error::Provider { .. }), "{err:?}");
        let msg = err.to_string();
        assert!(msg.contains("unknown"), "{msg}");
        assert!(msg.contains("edge"), "错误信息应列出已注册类型: {msg}");
    }

    /// 验收：selected_module 指向不存在的配置名必须报错，并列出可用配置名。
    #[test]
    fn build_required_rejects_unknown_selected_name() {
        let mut reg = Registry::<String>::new();
        reg.register("edge", |_| Ok("x".into()));
        let mut table = ProviderTable::new();
        table.insert("EdgeTTS".into(), entry("edge", json!({})));
        let err = reg.build_required(&table, "Ghost", "TTS").unwrap_err();
        assert!(matches!(err, Error::Provider { .. }), "{err:?}");
        let msg = err.to_string();
        assert!(msg.contains("Ghost"), "{msg}");
        assert!(msg.contains("EdgeTTS"), "错误信息应列出可用配置名: {msg}");
        assert_eq!(reg.build_required(&table, "EdgeTTS", "TTS").unwrap(), "x");
    }

    #[test]
    fn build_required_rejects_empty_selection() {
        let mut reg = Registry::<String>::new();
        reg.register("edge", |_| Ok("x".into()));
        let table = ProviderTable::new();
        let err = reg.build_required(&table, "", "TTS").unwrap_err();
        assert!(err.to_string().contains("未配置"), "{err}");
    }

    #[test]
    fn build_required_unknown_type_lists_kinds() {
        let mut reg = Registry::<String>::new();
        reg.register("silero", |_| Ok("x".into()));
        let mut table = ProviderTable::new();
        table.insert("Vad".into(), entry("webrtc", json!({})));
        let err = reg.build_required(&table, "Vad", "VAD").unwrap_err();
        assert!(matches!(err, Error::Provider { .. }), "{err:?}");
        let msg = err.to_string();
        assert!(msg.contains("webrtc") && msg.contains("silero"), "{msg}");
    }
}
