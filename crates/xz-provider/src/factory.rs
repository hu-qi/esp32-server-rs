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
use crate::registry::Registry;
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
        // 验收要求「报错含可用列表」：启动路径走本函数（main.rs → build_session_providers），
        // 而不是 lib.rs 的 build_required，所以这里必须自己带上可用配置名。
        return Err(Error::Config(format!(
            "selected_module.{layer} 未配置；{layer} 节可用配置名: {:?}",
            table.names()
        )));
    }
    if table.select(selected).is_none() {
        return Err(Error::Config(format!(
            "{layer} 配置名 '{selected}' 在 {layer} 节中不存在；可用配置名: {:?}；请检查 selected_module.{layer}",
            table.names()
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
    })
    .register("silero", crate::vad::silero::build);
    reg
}

fn asr_registry() -> Registry<Box<dyn Asr>> {
    let mut reg = Registry::new();
    reg.register("fixture", |e: &ProviderEntry| {
        Ok(Box::new(FixtureAsr::from_entry(e)) as Box<dyn Asr>)
    })
    .register("sherpa_onnx_local", crate::asr::sherpa_onnx::build)
    .register("sherpa_onnx", crate::asr::sherpa_onnx::build)
    .register("sherpa-onnx", crate::asr::sherpa_onnx::build);
    reg
}

fn llm_registry() -> Registry<Box<dyn Llm>> {
    let mut reg = Registry::new();
    reg.register("fixture", |e: &ProviderEntry| {
        Ok(Box::new(FixtureLlm::from_entry(e)) as Box<dyn Llm>)
    })
    .register("openai_compat", crate::llm::openai_compat::build)
    .register("openai", crate::llm::openai_compat::build)
    // ollama 走 OpenAI 兼容端点（`/v1/chat/completions`），与上游 `ollama.py` 同构。
    .register("ollama", crate::llm::openai_compat::build_ollama);
    reg
}

fn tts_registry() -> Registry<Box<dyn Tts>> {
    let mut reg = Registry::new();
    reg.register("fixture", |e: &ProviderEntry| {
        Ok(Box::new(FixtureTts::from_entry(e)) as Box<dyn Tts>)
    })
    .register("edge", crate::tts::edge::build);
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
        assert!(err.contains("FixtureASR"), "报错必须列出可用配置名: {err}");
    }

    #[test]
    fn unknown_provider_name_reports_missing_config_section() {
        let cfg = config(
            "selected_module:\n  VAD: FixtureVAD\n  ASR: MissingASR\n  LLM: FixtureLLM\n  TTS: FixtureTTS",
            r#"
VAD:
  FixtureVAD:
    type: fixture
ASR:
  AvailableASR:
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
        assert!(
            err.contains("AvailableASR"),
            "报错必须列出可用配置名: {err}"
        );
    }
}
