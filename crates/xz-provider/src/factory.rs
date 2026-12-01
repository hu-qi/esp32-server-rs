//! 把配置里的 `selected_module` + 同名节实例化为一组会话级 provider。
//!
//! 与上游 `modules_initialize.py` 的两级寻址等价：先按 `selected_module.<X>` 取配置名，
//! 再按该条目的 `type` 找注册表工厂。任何一级缺失都返回带上下文的 `Error::Config`，
//! 不允许静默跳过。

use tracing::warn;
use xz_core::config::{Config, ProviderEntry, ProviderTable};
use xz_core::{Error, Result};

use crate::codec::{AudioCodec, PcmLeCodec};
use crate::fixtures::{EnergyVad, FixtureAsr, FixtureLlm, FixtureTts};
use crate::llm::openai_compat::OpenAiCompat;
use crate::registry::Registry;
use crate::tts::edge::EdgeTts;
use crate::{Asr, Llm, Tts, Vad};

pub struct ProviderBundle {
    pub codec: Box<dyn AudioCodec>,
    pub vad: Box<dyn Vad>,
    pub asr: Box<dyn Asr>,
    pub llm: Box<dyn Llm>,
    pub tts: Box<dyn Tts>,
}

fn build<T>(
    registry: &Registry<T>,
    table: &ProviderTable,
    selected: &str,
    layer: &str,
) -> Result<T> {
    if selected.is_empty() {
        return Err(Error::Config(format!(
            "selected_module.{layer} 未配置；请在配置中指定 {layer} 的 provider 配置名"
        )));
    }
    if table.select(selected).is_none() {
        return Err(Error::Config(format!(
            "{layer} 配置名 '{selected}' 在 {layer} 节中不存在；请检查 selected_module.{layer} 与同名配置节"
        )));
    }
    registry
        .build(table, selected)?
        .ok_or_else(|| Error::Config(format!("{layer} provider '{selected}' 构建失败")))
}

fn vad_registry() -> Registry<Box<dyn Vad>> {
    let mut reg = Registry::new();
    reg.register("fixture", |e: &ProviderEntry| {
        Ok(Box::new(EnergyVad::from_entry(e)) as Box<dyn Vad>)
    });
    reg
}

fn asr_registry() -> Registry<Box<dyn Asr>> {
    let mut reg = Registry::new();
    reg.register("fixture", |e: &ProviderEntry| {
        Ok(Box::new(FixtureAsr::from_entry(e)) as Box<dyn Asr>)
    });
    reg
}

fn llm_registry() -> Registry<Box<dyn Llm>> {
    let mut reg = Registry::new();
    reg.register("fixture", |e: &ProviderEntry| {
        Ok(Box::new(FixtureLlm::from_entry(e)) as Box<dyn Llm>)
    });
    reg.register("openai_compat", |e: &ProviderEntry| {
        let base_url = e
            .extra
            .get("base_url")
            .and_then(|v| v.as_str())
            .ok_or_else(|| Error::Config("openai_compat 缺少 base_url".into()))?
            .to_string();
        let api_key = e
            .extra
            .get("api_key")
            .and_then(|v| v.as_str())
            .unwrap_or_default()
            .to_string();
        let model = e
            .extra
            .get("model")
            .and_then(|v| v.as_str())
            .unwrap_or("gpt-4o-mini")
            .to_string();
        let client = reqwest::Client::new();
        Ok(Box::new(OpenAiCompat {
            base_url,
            api_key,
            model,
            client,
        }) as Box<dyn Llm>)
    });
    reg
}

fn tts_registry() -> Registry<Box<dyn Tts>> {
    let mut reg = Registry::new();
    reg.register("fixture", |e: &ProviderEntry| {
        Ok(Box::new(FixtureTts::from_entry(e)) as Box<dyn Tts>)
    });
    reg.register("edge", |e: &ProviderEntry| {
        let voice = e
            .extra
            .get("voice")
            .and_then(|v| v.as_str())
            .unwrap_or("zh-CN-XiaoxiaoNeural")
            .to_string();
        Ok(Box::new(EdgeTts { voice }) as Box<dyn Tts>)
    });
    reg
}

/// 检查选中条目里是否混用 fixture：fixture 只服务测试，真机接入必须显式告警，
/// 避免把 80B Opus 帧当小端 PCM (`PcmLeCodec`) 静默误解析。
fn warn_fixture_providers(config: &Config) {
    let selected = &config.selected_module;
    for (layer, name, table) in [
        ("VAD", selected.vad.as_str(), &config.vad),
        ("ASR", selected.asr.as_str(), &config.asr),
        ("LLM", selected.llm.as_str(), &config.llm),
        ("TTS", selected.tts.as_str(), &config.tts),
    ] {
        if let Some(entry) = table.select(name) {
            if entry.r#type == "fixture" {
                warn!(
                    layer = %layer,
                    provider = %name,
                    "选中 fixture provider（仅用于测试）：真实设备音频会被 PCM 直通解码器误解析，codec 尚未纳入 selected_module"
                );
            }
        }
    }
}

/// 按配置构建一次会话所需全部 provider。每个连接都应调用一次以获得独立状态。
pub fn build_session_providers(config: &Config) -> Result<ProviderBundle> {
    warn_fixture_providers(config);
    let selected = &config.selected_module;
    Ok(ProviderBundle {
        codec: Box::new(PcmLeCodec),
        vad: build(&vad_registry(), &config.vad, &selected.vad, "VAD")?,
        asr: build(&asr_registry(), &config.asr, &selected.asr, "ASR")?,
        llm: build(&llm_registry(), &config.llm, &selected.llm, "LLM")?,
        tts: build(&tts_registry(), &config.tts, &selected.tts, "TTS")?,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn config(selected_module: &str, body: &str) -> Config {
        serde_yaml::from_str(&format!(
            r#"
server:
  ip: 127.0.0.1
  port: 8000
  http_port: 8003
{selected_module}
{body}
"#
        ))
        .unwrap()
    }

    const FIXTURES: &str = r#"
selected_module:
  VAD: FixtureVAD
  ASR: FixtureASR
  LLM: FixtureLLM
  TTS: FixtureTTS
VAD:
  FixtureVAD:
    type: fixture
ASR:
  FixtureASR:
    type: fixture
LLM:
  FixtureLLM:
    type: fixture
TTS:
  FixtureTTS:
    type: fixture
"#;

    #[test]
    fn builds_all_fixture_providers() {
        let cfg = config("", FIXTURES);
        let bundle = build_session_providers(&cfg).expect("fixture 配置应全部构建成功");
        let _ = (bundle.codec, bundle.vad, bundle.asr, bundle.llm, bundle.tts);
    }

    #[test]
    fn missing_selected_module_reports_layer_and_name() {
        let cfg = config(
            "selected_module:\n  VAD: FixtureVAD\n  ASR: ''\n  LLM: FixtureLLM\n  TTS: FixtureTTS",
            r#"
VAD:
  FixtureVAD:
    type: fixture
ASR:
  FixtureASR:
    type: fixture
LLM:
  FixtureLLM:
    type: fixture
TTS:
  FixtureTTS:
    type: fixture
"#,
        );
        let err = build_session_providers(&cfg)
            .err()
            .expect("必须报错")
            .to_string();
        assert!(err.contains("selected_module.ASR"), "{err}");
    }

    #[test]
    fn unknown_provider_name_reports_missing_config_section() {
        let cfg = config(
            "selected_module:\n  VAD: FixtureVAD\n  ASR: MissingASR\n  LLM: FixtureLLM\n  TTS: FixtureTTS",
            r#"
VAD:
  FixtureVAD:
    type: fixture
LLM:
  FixtureLLM:
    type: fixture
TTS:
  FixtureTTS:
    type: fixture
"#,
        );
        let err = build_session_providers(&cfg)
            .err()
            .expect("必须报错")
            .to_string();
        assert!(err.contains("MissingASR"), "{err}");
        assert!(err.contains("ASR"), "{err}");
    }
}
