//! 最小可运行 provider 测试替身。
//!
//! 这些 fixture 只用于把音频链路跑通与验收测试（`selected_module` 指向 `type: fixture`），
//! 不是生产实现。真实 VAD/ASR/TTS（sherpa-onnx、FunASR、edge-tts）另立 Provider Issue。

use std::collections::VecDeque;

use async_trait::async_trait;
use xz_core::config::ProviderEntry;
use xz_core::Result;

use crate::{Asr, Llm, LlmChunk, LlmStream, Message, ToolSpec, Tts, Vad};

fn extra_u64(entry: &ProviderEntry, key: &str) -> Option<u64> {
    entry.extra.get(key).and_then(|v| v.as_u64())
}

fn extra_f64(entry: &ProviderEntry, key: &str) -> Option<f64> {
    entry.extra.get(key).and_then(|v| v.as_f64())
}

fn extra_str(entry: &ProviderEntry, key: &str) -> Option<String> {
    entry
        .extra
        .get(key)
        .and_then(|v| v.as_str())
        .map(str::to_string)
}

/// 基于帧能量与连续静音帧数的 VAD fixture。
#[derive(Debug)]
pub struct EnergyVad {
    threshold_rms: f64,
    silence_frames: u32,
    speech_seen: bool,
    silence_run: u32,
}

impl EnergyVad {
    pub fn from_entry(entry: &ProviderEntry) -> Self {
        Self {
            // i16 PCM 的 RMS 量纲是幅度值，不是归一化到 [0,1]；0.01 会让任何非零样本
            // 都判为语音。默认取约 300（≈ -40dBFS 附近）以区分语音帧与底噪。
            threshold_rms: extra_f64(entry, "threshold").unwrap_or(300.0),
            silence_frames: extra_u64(entry, "silence_frames").unwrap_or(3).max(1) as u32,
            speech_seen: false,
            silence_run: 0,
        }
    }
}

impl Vad for EnergyVad {
    fn push(&mut self, pcm: &[i16]) -> Result<(bool, bool)> {
        let rms = if pcm.is_empty() {
            0.0
        } else {
            let sum: f64 = pcm.iter().map(|s| (*s as f64) * (*s as f64)).sum();
            (sum / pcm.len() as f64).sqrt()
        };
        let speech = rms > self.threshold_rms;
        if speech {
            self.speech_seen = true;
            self.silence_run = 0;
        } else if self.speech_seen {
            self.silence_run += 1;
        }
        let end = self.speech_seen && !speech && self.silence_run >= self.silence_frames;
        if end {
            self.reset();
        }
        Ok((speech, end))
    }

    fn sample_rate(&self) -> u32 {
        16000
    }

    fn reset(&mut self) {
        self.speech_seen = false;
        self.silence_run = 0;
    }
}

/// 固定转写结果的 ASR fixture：收满音频后在 `finish` 返回配置文本。
#[derive(Debug)]
pub struct FixtureAsr {
    text: String,
    sample_rate: u32,
    sample_count: usize,
}

impl FixtureAsr {
    pub fn from_entry(entry: &ProviderEntry) -> Self {
        Self {
            text: extra_str(entry, "text").unwrap_or_else(|| "你好，我是小鸿。".into()),
            sample_rate: extra_u64(entry, "sample_rate").unwrap_or(16000) as u32,
            sample_count: 0,
        }
    }
}

#[async_trait]
impl Asr for FixtureAsr {
    async fn feed(&mut self, pcm: &[i16]) -> Result<Option<String>> {
        self.sample_count += pcm.len();
        Ok(None)
    }

    async fn finish(&mut self) -> Result<Option<String>> {
        let text = if self.sample_count > 0 {
            Some(self.text.clone())
        } else {
            None
        };
        self.sample_count = 0;
        Ok(text)
    }

    fn sample_rate(&self) -> u32 {
        self.sample_rate
    }
}

/// 按配置固定分片吐词的 LLM fixture。
pub struct FixtureLlm {
    chunks: Vec<String>,
}

impl FixtureLlm {
    pub fn from_entry(entry: &ProviderEntry) -> Self {
        let chunks = entry
            .extra
            .get("chunks")
            .and_then(|v| v.as_array())
            .map(|arr| {
                arr.iter()
                    .filter_map(|v| v.as_str().map(str::to_string))
                    .collect()
            })
            .filter(|v: &Vec<String>| !v.is_empty())
            .unwrap_or_else(|| vec!["你好，".into(), "我是小智。".into()]);
        Self { chunks }
    }
}

#[async_trait]
impl Llm for FixtureLlm {
    async fn stream(
        &mut self,
        _system_prompt: &str,
        _history: &[Message],
        _tools: &[ToolSpec],
    ) -> Result<Box<dyn LlmStream>> {
        Ok(Box::new(FixtureLlmStream {
            chunks: self.chunks.clone().into(),
        }))
    }
}

struct FixtureLlmStream {
    chunks: VecDeque<String>,
}

#[async_trait]
impl LlmStream for FixtureLlmStream {
    async fn next_chunk(&mut self) -> Result<Option<LlmChunk>> {
        match self.chunks.pop_front() {
            Some(text) => Ok(Some(LlmChunk::Text(text))),
            None => Ok(Some(LlmChunk::Done)),
        }
    }
}

/// 确定性 TTS fixture：每句话生成固定数量、固定内容的“音频帧”载荷。
pub struct FixtureTts {
    frames_per_sentence: usize,
    frame_size: usize,
}

impl FixtureTts {
    pub fn from_entry(entry: &ProviderEntry) -> Self {
        Self {
            frames_per_sentence: extra_u64(entry, "frames_per_sentence").unwrap_or(2) as usize,
            frame_size: extra_u64(entry, "frame_size").unwrap_or(8) as usize,
        }
    }
}

#[async_trait]
impl Tts for FixtureTts {
    async fn synthesize(&mut self, text: &str, _voice: Option<&str>) -> Result<Vec<Vec<u8>>> {
        let seed = text.bytes().fold(0u8, |acc, b| acc.wrapping_add(b));
        Ok((0..self.frames_per_sentence)
            .map(|i| {
                let mut frame = vec![seed.wrapping_add(i as u8); self.frame_size.max(1)];
                // 0xFC 是幻数：标记这是 fixture 生成的假帧，真实 Opus 帧不做此约定。
                frame[0] = 0xFC;
                frame
            })
            .collect())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn entry(value: serde_json::Value) -> ProviderEntry {
        ProviderEntry {
            r#type: "fixture".into(),
            extra: value.as_object().cloned().unwrap_or_default(),
        }
    }

    #[test]
    fn energy_vad_marks_end_after_silence_run() {
        let mut vad = EnergyVad::from_entry(&entry(json!({"silence_frames": 2})));
        assert_eq!(vad.push(&[0i16; 8]).unwrap(), (false, false));
        assert_eq!(vad.push(&[1000i16; 8]).unwrap(), (true, false));
        assert_eq!(vad.push(&[0i16; 8]).unwrap(), (false, false));
        assert_eq!(vad.push(&[0i16; 8]).unwrap(), (false, true));
        // 结束后已 reset，再静音不再触发
        assert_eq!(vad.push(&[0i16; 8]).unwrap(), (false, false));
    }

    #[tokio::test]
    async fn fixture_asr_returns_text_only_after_audio() {
        let mut asr = FixtureAsr::from_entry(&entry(json!({"text": "测试"})));
        assert_eq!(asr.finish().await.unwrap(), None);
        assert_eq!(asr.feed(&[1i16; 4]).await.unwrap(), None);
        assert_eq!(asr.finish().await.unwrap().as_deref(), Some("测试"));
    }
}
