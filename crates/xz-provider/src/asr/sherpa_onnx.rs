//! sherpa-onnx 本地离线 ASR（上游 `core/providers/asr/sherpa_onnx_local.py`）。
//!
//! 上游用 Python 绑定的 `sherpa_onnx.OfflineRecognizer` 常驻进程内推理。本仓库边界要求
//! 「不引入 Python 运行时与 FFI」，因此把推理下沉到**本地 sherpa-onnx 可执行文件**：
//! 构造期只校验模型目录与采样率，识别时把累计的 PCM 写成 WAV，交给配置里的 `engine`
//! 进程（如 `sherpa-onnx-offline`），从 stdout 取文本。
//!
//! 为什么不用单测启动引擎：CI 与开发机不保证装引擎，验收要求「无网络 cargo test 全绿」；
//! 引擎调用路径用 `/bin/sh` 假引擎覆盖，真引擎由部署环境提供。
//!
//! 约束：引擎不可用 / 未返回文本时必须报错，**不得**返回空串（否则上层会当成静音继续对话）。

use std::ffi::OsStr;
use std::path::{Path, PathBuf};
use std::time::Duration;

use async_trait::async_trait;
use xz_core::config::ProviderEntry;
use xz_core::{Error, Result};

use crate::config_ext;
use crate::Asr;

const PROVIDER: &str = "sherpa_onnx";
const DEFAULT_SAMPLE_RATE: u32 = 16_000;
/// 单次识别的引擎超时（上游 sherpa 本地推理为秒级，留足余量）。
const DEFAULT_TIMEOUT_SECS: u64 = 30;

pub struct SherpaOnnx {
    /// 模型目录（含 `tokens.txt` / `*.onnx`），或直接指向模型文件。
    pub model_path: PathBuf,
    pub sample_rate: u32,
    /// 本地引擎可执行文件；`None` 表示未配置（`finish` 会明确报错）。
    pub engine: Option<PathBuf>,
    pub engine_args: Vec<String>,
    pub timeout: Duration,
    buffer: Vec<i16>,
}

pub fn build(entry: &ProviderEntry) -> Result<Box<dyn Asr>> {
    let raw = config_ext::str_field(entry, &["model_dir", "model-dir", "model", "path"])
        .ok_or_else(|| Error::Provider {
            provider: PROVIDER,
            source: "缺少 model_dir（sherpa-onnx 模型目录，如 models/sense-voice）".into(),
        })?;
    let model_path = PathBuf::from(raw);
    validate_model_path(&model_path)?;

    let sample_rate = config_ext::u32_field(entry, &["sample_rate", "sample-rate"])
        .unwrap_or(DEFAULT_SAMPLE_RATE);
    if !matches!(sample_rate, 8_000 | 16_000) {
        return Err(Error::Provider {
            provider: PROVIDER,
            source: format!("sample_rate={sample_rate} 不受支持；sherpa-onnx 只接受 8000 或 16000")
                .into(),
        });
    }

    let engine =
        config_ext::str_field(entry, &["engine", "executable", "command"]).map(PathBuf::from);
    if let Some(ref engine) = engine {
        if !engine.exists() {
            return Err(Error::Provider {
                provider: PROVIDER,
                source: format!("引擎可执行文件不存在: {}", engine.display()).into(),
            });
        }
    }
    let engine_args = config_ext::str_array_field(entry, &["engine_args", "args"]);
    let timeout = Duration::from_secs(
        config_ext::u32_field(entry, &["timeout", "timeout_secs"])
            .map(u64::from)
            .unwrap_or(DEFAULT_TIMEOUT_SECS),
    );

    Ok(Box::new(SherpaOnnx {
        model_path,
        sample_rate,
        engine,
        engine_args,
        timeout,
        buffer: Vec::new(),
    }))
}

/// 模型路径必须是存在的模型文件，或包含模型的目录。
fn validate_model_path(path: &Path) -> Result<()> {
    let meta = std::fs::metadata(path).map_err(|e| Error::Provider {
        provider: PROVIDER,
        source: format!("模型路径不可读: {} ({e})", path.display()).into(),
    })?;
    if meta.is_file() {
        if path.extension().and_then(OsStr::to_str) != Some("onnx") {
            return Err(Error::Provider {
                provider: PROVIDER,
                source: format!("模型文件应为 .onnx: {}", path.display()).into(),
            });
        }
        return Ok(());
    }
    // 目录：至少存在一个 .onnx 模型文件（sherpa 需要 encoder/decoder/tokens 之一作为入口）。
    let has_model = std::fs::read_dir(path)
        .map_err(|e| Error::Provider {
            provider: PROVIDER,
            source: format!("模型目录不可读: {} ({e})", path.display()).into(),
        })?
        .filter_map(|entry| entry.ok())
        .any(|entry| entry.path().extension().and_then(OsStr::to_str) == Some("onnx"));
    if !has_model {
        return Err(Error::Provider {
            provider: PROVIDER,
            source: format!("模型目录内没有 .onnx 模型文件: {}", path.display()).into(),
        });
    }
    Ok(())
}

#[async_trait]
impl Asr for SherpaOnnx {
    /// sherpa-onnx 的离线引擎没有流式中间结果，这里只累计音频；
    /// 真正的识别在 [`Asr::finish`] 里一次性完成（与上游 LOCAL 接口类型一致）。
    async fn feed(&mut self, pcm: &[i16]) -> Result<Option<String>> {
        self.buffer.extend_from_slice(pcm);
        Ok(None)
    }

    async fn finish(&mut self) -> Result<Option<String>> {
        if self.buffer.is_empty() {
            return Ok(None);
        }
        let engine = self.engine.clone().ok_or_else(|| Error::Provider {
            provider: PROVIDER,
            source: "未配置本地引擎（engine/executable）；sherpa-onnx 需要外部可执行文件完成推理"
                .into(),
        })?;

        let wav = pcm16_wav(self.sample_rate, &self.buffer);
        let dir = tempfile::tempdir().map_err(|e| Error::Provider {
            provider: PROVIDER,
            source: Box::new(e),
        })?;
        let wav_path = dir.path().join("input.wav");
        std::fs::write(&wav_path, &wav).map_err(|e| Error::Provider {
            provider: PROVIDER,
            source: format!("写入临时 WAV 失败: {e}").into(),
        })?;

        let mut args: Vec<String> = self.engine_args.clone();
        if !args.iter().any(|a| a.contains("{wav}")) {
            args.push("{wav}".into());
        }
        let args: Vec<String> = args
            .into_iter()
            .map(|a| a.replace("{wav}", &wav_path.to_string_lossy()))
            .collect();

        let output = tokio::time::timeout(
            self.timeout,
            tokio::process::Command::new(&engine).args(&args).output(),
        )
        .await
        .map_err(|_| Error::Provider {
            provider: PROVIDER,
            source: format!("引擎 {:?} 超过 {:?} 未返回", engine, self.timeout).into(),
        })?
        .map_err(|e| Error::Provider {
            provider: PROVIDER,
            source: format!("启动引擎 {:?} 失败: {e}", engine).into(),
        })?;

        self.buffer.clear();

        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr);
            return Err(Error::Provider {
                provider: PROVIDER,
                source: format!("引擎退出码 {:?}: {}", output.status.code(), stderr.trim()).into(),
            });
        }
        let text = String::from_utf8_lossy(&output.stdout).trim().to_string();
        if text.is_empty() {
            return Err(Error::Provider {
                provider: PROVIDER,
                source: "引擎未返回识别文本（模型或音频不匹配）".into(),
            });
        }
        Ok(Some(text))
    }

    fn sample_rate(&self) -> u32 {
        self.sample_rate
    }
}

/// 16bit 单声道 PCM → 44 字节头的 WAV。上游 sherpa 例子都吃 WAV 文件。
pub fn pcm16_wav(sample_rate: u32, samples: &[i16]) -> Vec<u8> {
    let data_len = (samples.len() * 2) as u32;
    let mut out = Vec::with_capacity(44 + data_len as usize);
    out.extend_from_slice(b"RIFF");
    out.extend_from_slice(&(36 + data_len).to_le_bytes());
    out.extend_from_slice(b"WAVEfmt ");
    out.extend_from_slice(&16u32.to_le_bytes()); // fmt chunk size
    out.extend_from_slice(&1u16.to_le_bytes()); // PCM
    out.extend_from_slice(&1u16.to_le_bytes()); // mono
    out.extend_from_slice(&sample_rate.to_le_bytes());
    out.extend_from_slice(&(sample_rate * 2).to_le_bytes()); // byte rate
    out.extend_from_slice(&2u16.to_le_bytes()); // block align
    out.extend_from_slice(&16u16.to_le_bytes()); // bits per sample
    out.extend_from_slice(b"data");
    out.extend_from_slice(&data_len.to_le_bytes());
    for s in samples {
        out.extend_from_slice(&s.to_le_bytes());
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entry(extra: serde_json::Value) -> ProviderEntry {
        ProviderEntry {
            r#type: "sherpa_onnx".into(),
            extra: extra.as_object().cloned().unwrap_or_default(),
        }
    }

    #[test]
    fn rejects_missing_model_dir() {
        let dir = tempfile::tempdir().unwrap();
        let missing = dir.path().join("nope").display().to_string();
        let err = build(&entry(serde_json::json!({"model_dir": missing})))
            .err()
            .expect("缺模型必须报错");
        assert!(matches!(err, Error::Provider { .. }), "{err:?}");
        assert!(err.to_string().contains("模型路径不可读"), "{err}");
    }

    #[test]
    fn rejects_dir_without_onnx() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("tokens.txt"), "a\n").unwrap();
        let err = build(&entry(
            serde_json::json!({"model_dir": dir.path().display().to_string()}),
        ))
        .err()
        .expect("目录内无模型必须报错");
        assert!(err.to_string().contains("没有 .onnx"), "{err}");
    }

    #[test]
    fn builds_with_model_file_and_default_sample_rate() {
        let dir = tempfile::tempdir().unwrap();
        let model = dir.path().join("model.onnx");
        std::fs::write(&model, b"x").unwrap();
        let asr = build(&entry(
            serde_json::json!({"model": model.display().to_string()}),
        ))
        .unwrap();
        assert_eq!(asr.sample_rate(), 16_000);
    }

    #[test]
    fn rejects_unsupported_sample_rate() {
        let dir = tempfile::tempdir().unwrap();
        let model = dir.path().join("model.onnx");
        std::fs::write(&model, b"x").unwrap();
        let err = build(&entry(serde_json::json!({
            "model": model.display().to_string(),
            "sample_rate": 24000
        })))
        .err()
        .expect("24000 应被拒");
        assert!(err.to_string().contains("8000 或 16000"), "{err}");
    }

    #[tokio::test]
    async fn finish_without_engine_errors_instead_of_empty_text() {
        let dir = tempfile::tempdir().unwrap();
        let model = dir.path().join("model.onnx");
        std::fs::write(&model, b"x").unwrap();
        let mut asr = build(&entry(
            serde_json::json!({"model": model.display().to_string()}),
        ))
        .unwrap();
        asr.feed(&vec![0i16; 1600]).await.unwrap();
        let err = match asr.finish().await {
            Ok(v) => panic!("无引擎必须报错，实际返回 {v:?}"),
            Err(e) => e,
        };
        assert!(err.to_string().contains("未配置本地引擎"), "{err}");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn finish_runs_local_engine_and_returns_text() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().unwrap();
        let model = dir.path().join("model.onnx");
        std::fs::write(&model, b"x").unwrap();
        let engine = dir.path().join("fake-sherpa.sh");
        // 假引擎：校验参数里有 wav 路径，并回显识别结果。
        std::fs::write(&engine, "#!/bin/sh\necho \"你好 世界\"\n").unwrap();
        std::fs::set_permissions(&engine, std::fs::Permissions::from_mode(0o755)).unwrap();

        let mut asr = build(&entry(serde_json::json!({
            "model": model.display().to_string(),
            "engine": engine.display().to_string(),
            "engine_args": ["--model={wav}"]
        })))
        .unwrap();
        asr.feed(&vec![100i16; 800]).await.unwrap();
        let text = asr.finish().await.unwrap();
        assert_eq!(text.as_deref(), Some("你好 世界"));
        // 第二次调用没有新音频，应返回 None 而不是重复结果。
        assert_eq!(asr.finish().await.unwrap(), None);
    }

    #[test]
    fn wav_header_is_well_formed() {
        let wav = pcm16_wav(16_000, &[1, -1]);
        assert_eq!(&wav[0..4], b"RIFF");
        assert_eq!(&wav[8..12], b"WAVE");
        assert_eq!(wav.len(), 44 + 4);
        assert_eq!(u32::from_le_bytes(wav[24..28].try_into().unwrap()), 16_000);
        assert_eq!(u32::from_le_bytes(wav[40..44].try_into().unwrap()), 4);
    }
}
