//! Provider 工厂注册表：把上游「配置名 → type → 构造器」的两级分发收敛成一处。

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

    pub fn build(&self, table: &ProviderTable, selected: &str) -> Result<Option<T>> {
        let Some(entry) = table.select(selected) else {
            return Ok(None);
        };
        let factory = self.factories.get(entry.r#type.as_str()).ok_or_else(|| {
            Error::Config(format!(
                "未知 provider type '{}'（配置名 '{}'）；已注册: {:?}",
                entry.r#type,
                selected,
                self.kinds()
            ))
        })?;
        factory(entry).map(Some)
    }

    pub fn kinds(&self) -> Vec<&'static str> {
        self.factories.keys().copied().collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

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
            ProviderEntry {
                r#type: "edge".into(),
                extra: json!({"voice": "zh-CN-XiaoxiaoNeural"})
                    .as_object()
                    .unwrap()
                    .clone(),
            },
        );
        assert_eq!(reg.build(&table, "EdgeTTS").unwrap(), Some("built".into()));
        assert_eq!(reg.build(&table, "Missing").unwrap(), None);
    }

    #[test]
    fn unknown_type_fails_loudly_with_registered_list() {
        let mut reg = Registry::<String>::new();
        reg.register("edge", |_| Ok("x".into()));
        let mut table = ProviderTable::new();
        table.insert(
            "Foo".into(),
            ProviderEntry {
                r#type: "unknown".into(),
                extra: Default::default(),
            },
        );
        let err = reg.build(&table, "Foo").unwrap_err();
        let msg = err.to_string();
        assert!(msg.contains("unknown"), "{msg}");
        assert!(msg.contains("edge"), "错误信息应列出已注册类型: {msg}");
    }
}
