//! VAD provider 实现：silero-vad（ONNX）。
//!
//! 上游 `core/providers/vad/silero.py` 用 `onnxruntime` 常驻推理，按 512 采样窗口
//! （16kHz 下 32ms）维护每连接状态。本仓库不引入 C 绑定的 `ort`（其预编译运行时需要
//! 构建期下载，违反「离线可构建/可测」的验收），改用纯 Rust 的 `tract-onnx` 直接跑同一个
//! `.onnx` 模型，接口语义（`(speech, end_of_speech)`）与上游一致。
//!
//! 状态形状不写死：silero-vad v4 用 `h`/`c`，v5 用 `state`；加载时按模型入参签名
//! （int64 采样率 / f32 主输入 / 其余 f32 为隐状态）自动适配。

use std::path::{Path, PathBuf};
use std::sync::Arc;

use tract_onnx::prelude::tract_ndarray;
use tract_onnx::prelude::*;
use tract_onnx::tract_hir::infer::Factoid;
use tract_onnx::tract_hir::internal::DimLike;
use xz_core::config::ProviderEntry;
use xz_core::{Error, Result};

use crate::config_ext;
use crate::Vad;

const PROVIDER: &str = "silero";
const DEFAULT_THRESHOLD: f32 = 0.5;
const DEFAULT_SAMPLE_RATE: u32 = 16_000;
/// 连续静音多久判定「语音结束」：上游按 200ms 收尾，这里换算成窗口数。
const DEFAULT_MIN_SILENCE_MS: u32 = 200;

type Plan = TypedRunnableModel;

/// 单个窗口的推理打分器。抽成 trait 是为了让 VAD 状态机（窗口累积 / 静音计数）能离线单测，
/// 不必依赖真实模型文件。
pub trait Scorer: Send + Sync {
    fn score(&mut self, frame: &[f32]) -> Result<f32>;
}

pub struct SileroVad {
    pub threshold: f32,
    pub sample_rate: u32,
    pub window: usize,
    pub min_silence_frames: u32,
    scorer: Box<dyn Scorer>,
    pending: Vec<i16>,
    speaking: bool,
    silence_frames: u32,
}

/// `type: silero` 工厂。
pub fn build(entry: &ProviderEntry) -> Result<Box<dyn Vad>> {
    let model = config_ext::str_field(entry, &["model", "model_path", "model-path", "path"])
        .ok_or_else(|| Error::Provider {
            provider: PROVIDER,
            source: "缺少 model（silero-vad 的 .onnx 模型路径）".into(),
        })?;
    let model_path = PathBuf::from(model);
    validate_model_file(&model_path)?;

    let sample_rate = config_ext::u32_field(entry, &["sample_rate", "sample-rate"])
        .unwrap_or(DEFAULT_SAMPLE_RATE);
    let window = window_for_sample_rate(sample_rate)?;
    let threshold = config_ext::f32_field(entry, &["threshold"]).unwrap_or(DEFAULT_THRESHOLD);
    if !(0.0..=1.0).contains(&threshold) {
        return Err(Error::Provider {
            provider: PROVIDER,
            source: format!("threshold={threshold} 必须在 0..=1 之间").into(),
        });
    }
    let min_silence_ms = config_ext::u32_field(entry, &["min_silence_ms", "min-silence-ms"])
        .unwrap_or(DEFAULT_MIN_SILENCE_MS);
    let window_ms = window as u32 * 1000 / sample_rate;
    let min_silence_frames = (min_silence_ms / window_ms.max(1)).max(1);

    Ok(Box::new(SileroVad::with_scorer(
        threshold,
        sample_rate,
        window,
        min_silence_frames,
        Box::new(LazyOnnxScorer::new(model_path, sample_rate, window)),
    )))
}

fn window_for_sample_rate(sample_rate: u32) -> Result<usize> {
    match sample_rate {
        16_000 => Ok(512),
        8_000 => Ok(256),
        other => Err(Error::Provider {
            provider: PROVIDER,
            source: format!("sample_rate={other} 不受支持；silero-vad 只接受 8000 或 16000").into(),
        }),
    }
}

fn validate_model_file(path: &Path) -> Result<()> {
    let meta = std::fs::metadata(path).map_err(|e| Error::Provider {
        provider: PROVIDER,
        source: format!("silero-vad 模型不可读: {} ({e})", path.display()).into(),
    })?;
    if !meta.is_file() {
        return Err(Error::Provider {
            provider: PROVIDER,
            source: format!("silero-vad 模型应为文件: {}", path.display()).into(),
        });
    }
    if path.extension().and_then(|e| e.to_str()) != Some("onnx") {
        return Err(Error::Provider {
            provider: PROVIDER,
            source: format!("silero-vad 模型应为 .onnx: {}", path.display()).into(),
        });
    }
    Ok(())
}

impl SileroVad {
    /// 注入自定义打分器（单测用；生产走 [`LazyOnnxScorer`]）。
    pub fn with_scorer(
        threshold: f32,
        sample_rate: u32,
        window: usize,
        min_silence_frames: u32,
        scorer: Box<dyn Scorer>,
    ) -> Self {
        Self {
            threshold,
            sample_rate,
            window,
            min_silence_frames,
            scorer,
            pending: Vec::with_capacity(window),
            speaking: false,
            silence_frames: 0,
        }
    }
}

impl Vad for SileroVad {
    fn push(&mut self, pcm: &[i16]) -> Result<(bool, bool)> {
        self.pending.extend_from_slice(pcm);
        let mut speech = false;
        let mut end = false;

        while self.pending.len() >= self.window {
            let window: Vec<i16> = self.pending.drain(..self.window).collect();
            let frame: Vec<f32> = window.iter().map(|s| *s as f32 / 32768.0).collect();
            let prob = self.scorer.score(&frame)?;
            speech = prob >= self.threshold;

            if speech {
                self.speaking = true;
                self.silence_frames = 0;
            } else if self.speaking {
                self.silence_frames += 1;
                if self.silence_frames >= self.min_silence_frames {
                    end = true;
                    self.speaking = false;
                    self.silence_frames = 0;
                }
            }
        }

        Ok((speech, end))
    }

    fn reset(&mut self) {
        self.pending.clear();
        self.speaking = false;
        self.silence_frames = 0;
    }

    fn sample_rate(&self) -> u32 {
        self.sample_rate
    }
}

/// 首次推理时才解析 ONNX 图。
///
/// 取舍：启动期只做文件存在性校验（配置错误能立刻发现），图解析推迟到第一次 `push`。
/// 这样「模型文件损坏」的错误在首帧语音时以 `Error::Provider` 明确上报，同时
/// 启动流程不被模型加载阻塞（上游同样在连接建立后按需创建 VAD 会话）。
struct LazyOnnxScorer {
    path: PathBuf,
    sample_rate: u32,
    window: usize,
    inner: Option<OnnxScorer>,
}

impl LazyOnnxScorer {
    fn new(path: PathBuf, sample_rate: u32, window: usize) -> Self {
        Self {
            path,
            sample_rate,
            window,
            inner: None,
        }
    }
}

impl Scorer for LazyOnnxScorer {
    fn score(&mut self, frame: &[f32]) -> Result<f32> {
        if self.inner.is_none() {
            self.inner = Some(OnnxScorer::load(&self.path, self.sample_rate, self.window)?);
        }
        self.inner.as_mut().expect("刚初始化").score(frame)
    }
}

enum Slot {
    /// 主输入：512 采样窗口（f32）。
    Frame,
    /// 采样率（i64），形状按模型签名（silero 导出多为标量）。
    SampleRate { shape: Vec<usize> },
    /// 隐状态（v4 的 h/c，v5 的 state），按出现顺序存。
    State { index: usize },
}

struct OnnxScorer {
    plan: Arc<Plan>,
    slots: Vec<Slot>,
    states: Vec<Tensor>,
    window: usize,
    sample_rate: u32,
}

impl OnnxScorer {
    fn load(path: &Path, sample_rate: u32, window: usize) -> Result<Self> {
        let mut model = tract_onnx::onnx()
            .model_for_path(path)
            .map_err(|e| model_err(path, e))?;

        // 上游通用导出（8k/16k 合一）用 `If` 在两种采样率间分支；tract-onnx 不支持控制流，
        // 会在建计划阶段以晦涩的 "Translating node ... If" 失败。提前识别并给出可执行的替代。
        if let Some(node) = model.nodes.iter().find(|n| n.op.name() == "If") {
            return Err(Error::Provider {
                provider: PROVIDER,
                source: format!(
                    "模型含控制流节点 '{}'，tract-onnx 不支持；请改用固定 16k 的 \
                     silero_vad_16k_op15.onnx（上游 src/silero_vad/data/ 提供）",
                    node.name
                )
                .into(),
            });
        }

        // 上游 ONNX 导出把 batch/sequence 维度留成符号维度（如 `input: [batch, sequence]`、
        // `state: [2, batch, 128]`）。我们按单连接、固定窗口推理，因此在优化前把所有输入钉成
        // 具体形状：主输入 `[1, window]`，其余符号维度回退为 1（silero v4/v5 的 batch 维）。
        let mut frame_index = None;
        for ix in 0..model.inputs.len() {
            let id = model.inputs[ix];
            let node = model.node(id.node);
            let fact = &node.outputs[id.slot].fact;
            if fact.datum_type.concretize() == Some(DatumType::F32)
                && (node.name == "input" || node.name.starts_with("input"))
            {
                frame_index = Some(ix);
                break;
            }
        }
        let frame_index = frame_index.ok_or_else(|| Error::Provider {
            provider: PROVIDER,
            source: "模型缺少 f32 音频输入（期望名为 input / input_1）".into(),
        })?;

        for ix in 0..model.inputs.len() {
            let fact = model
                .input_fact(ix)
                .map_err(|e| model_err(path, e))?
                .clone();
            let datum = fact
                .datum_type
                .concretize()
                .ok_or_else(|| Error::Provider {
                    provider: PROVIDER,
                    source: format!("输入 #{ix} 的数据类型是符号化的，无法建计划").into(),
                })?;
            let dims: TVec<TDim> = if ix == frame_index {
                tvec![1usize.to_dim(), window.to_dim()]
            } else {
                fact.shape
                    .dims()
                    .map(|dim| {
                        dim.concretize()
                            .and_then(|d| d.to_usize().ok())
                            .map(|d| d.to_dim())
                            .unwrap_or_else(|| 1usize.to_dim())
                    })
                    .collect()
            };
            let shape = ShapeFact::from_iter(dims);
            model = model
                .with_input_fact(ix, datum.fact(shape).into())
                .map_err(|e| model_err(path, e))?;
        }
        let model = model.into_optimized().map_err(|e| model_err(path, e))?;

        let mut slots = Vec::with_capacity(model.inputs.len());
        let mut states = Vec::new();
        let mut frame_seen = false;
        for id in &model.inputs {
            let node = model.node(id.node);
            let fact = &node.outputs[id.slot].fact;
            let shape = fact
                .shape
                .as_concrete()
                .ok_or_else(|| Error::Provider {
                    provider: PROVIDER,
                    source: format!(
                        "输入 '{}' 的维度是符号化的，silero-vad 模型必须固定 batch/窗口",
                        node.name
                    )
                    .into(),
                })?
                .to_vec();
            match fact.datum_type {
                DatumType::I64 => slots.push(Slot::SampleRate {
                    shape: shape.clone(),
                }),
                DatumType::F32
                    if !frame_seen && (node.name == "input" || node.name.starts_with("input")) =>
                {
                    let volume: usize = shape.iter().product();
                    if volume != window {
                        return Err(Error::Provider {
                            provider: PROVIDER,
                            source: format!(
                                "模型窗口 {volume} 与配置的窗口 {window}（sample_rate={sample_rate}）不一致"
                            )
                            .into(),
                        });
                    }
                    frame_seen = true;
                    slots.push(Slot::Frame);
                }
                DatumType::F32 => {
                    let index = states.len();
                    states.push(
                        tract_ndarray::ArrayD::<f32>::zeros(tract_ndarray::IxDyn(&shape))
                            .into_tensor(),
                    );
                    slots.push(Slot::State { index });
                }
                other => {
                    return Err(Error::Provider {
                        provider: PROVIDER,
                        source: format!("输入 '{}' 的类型 {other:?} 不受支持", node.name).into(),
                    })
                }
            }
        }
        if !frame_seen {
            return Err(Error::Provider {
                provider: PROVIDER,
                source: "模型缺少 f32 音频输入（期望名为 input / input_1）".into(),
            });
        }

        let plan = model.into_runnable().map_err(|e| model_err(path, e))?;
        Ok(Self {
            plan,
            slots,
            states,
            window,
            sample_rate,
        })
    }
}

impl Scorer for OnnxScorer {
    fn score(&mut self, frame: &[f32]) -> Result<f32> {
        let mut values: TVec<TValue> = tvec!();
        for slot in &self.slots {
            let value: TValue = match slot {
                Slot::Frame => tract_ndarray::ArrayD::<f32>::from_shape_vec(
                    tract_ndarray::IxDyn(&[1, self.window]),
                    frame.to_vec(),
                )
                .map_err(|e| self.err(format!("构造输入张量失败: {e}")))?
                .into_tensor()
                .into(),
                Slot::SampleRate { shape } => {
                    let volume: usize = shape.iter().product();
                    tract_ndarray::ArrayD::<i64>::from_shape_vec(
                        tract_ndarray::IxDyn(shape),
                        vec![i64::from(self.sample_rate); volume.max(1)],
                    )
                    .map_err(|e| self.err(format!("构造采样率张量失败: {e}")))?
                    .into_tensor()
                    .into()
                }
                Slot::State { index } => self.states[*index].clone().into(),
            };
            values.push(value);
        }

        let outputs = self.plan.run(values).map_err(|e| Error::Provider {
            provider: PROVIDER,
            source: format!("silero-vad 推理失败: {e}").into(),
        })?;
        if outputs.len() != self.states.len() + 1 {
            return Err(Error::Provider {
                provider: PROVIDER,
                source: format!(
                    "silero-vad 输出数量 {} 与隐状态数量 {} 不匹配",
                    outputs.len(),
                    self.states.len()
                )
                .into(),
            });
        }

        for (index, output) in outputs.iter().skip(1).enumerate() {
            self.states[index] = output.clone().into_tensor();
        }

        let view = outputs[0]
            .to_plain_array_view::<f32>()
            .map_err(|e| Error::Provider {
                provider: PROVIDER,
                source: format!("读取切点概率失败: {e}").into(),
            })?;
        view.iter().next().copied().ok_or_else(|| Error::Provider {
            provider: PROVIDER,
            source: "模型输出了空张量".into(),
        })
    }
}

impl OnnxScorer {
    fn err(&self, msg: String) -> Error {
        Error::Provider {
            provider: PROVIDER,
            source: msg.into(),
        }
    }
}

fn model_err(path: &Path, e: impl std::fmt::Display) -> Error {
    Error::Provider {
        provider: PROVIDER,
        source: format!("加载/优化 ONNX 模型 {} 失败: {e}", path.display()).into(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::VecDeque;
    use std::time::{Duration, Instant};

    /// 真实模型延迟基准（默认不跑，避免 CI 依赖模型文件）。
    ///
    /// 运行方式：
    /// ```sh
    /// SILERO_VAD_ONNX=/abs/path/silero_vad.onnx \
    ///   cargo test -p xz-provider silero_latency_benchmark -- --ignored --nocapture
    /// ```
    /// 输出写入 `docs/knowledge/04-provider-system.md` 的「延迟实测」小节。
    #[test]
    #[ignore = "需要真实 silero_vad.onnx 与稳定的测量环境"]
    fn silero_latency_benchmark() {
        let Ok(path) = std::env::var("SILERO_VAD_ONNX") else {
            eprintln!("跳过：未设置 SILERO_VAD_ONNX");
            return;
        };
        let model_path = PathBuf::from(&path);
        let model_bytes = std::fs::metadata(&model_path).map(|m| m.len()).unwrap_or(0);

        let mut vad = build(&entry(serde_json::json!({
            "model": model_path.display().to_string(),
            "sample_rate": 16_000,
        })))
        .expect("构造 VAD 失败");

        let frame = [0i16; 512];
        let first = Instant::now();
        vad.push(&frame).expect("首帧推理失败");
        let first_frame = first.elapsed();

        const STEADY_WINDOWS: usize = 200;
        let mut samples: Vec<Duration> = Vec::with_capacity(STEADY_WINDOWS);
        for _ in 0..STEADY_WINDOWS {
            let started = Instant::now();
            vad.push(&frame).expect("稳态推理失败");
            samples.push(started.elapsed());
        }
        samples.sort_unstable();
        let p = |q: f64| samples[((samples.len() as f64 - 1.0) * q) as usize];
        let ms = |d: Duration| d.as_secs_f64() * 1000.0;

        eprintln!(
            "silero_vad.onnx model_bytes={model_bytes}\n\
             首帧(load+optimize+首次推理): {:.3} ms\n\
             稳态 per-window: p50={:.3} ms p99={:.3} ms max={:.3} ms (n={STEADY_WINDOWS}, window=32ms)",
            ms(first_frame),
            ms(p(0.50)),
            ms(p(0.99)),
            ms(*samples.last().unwrap()),
        );
    }

    fn entry(extra: serde_json::Value) -> ProviderEntry {
        ProviderEntry {
            r#type: "silero".into(),
            extra: extra.as_object().cloned().unwrap_or_default(),
        }
    }

    struct Scripted {
        script: VecDeque<f32>,
        last: f32,
    }

    impl Scorer for Scripted {
        fn score(&mut self, _frame: &[f32]) -> Result<f32> {
            self.last = self.script.pop_front().unwrap_or(self.last);
            Ok(self.last)
        }
    }

    fn vad_with(script: Vec<f32>) -> SileroVad {
        SileroVad::with_scorer(
            0.5,
            16_000,
            512,
            2,
            Box::new(Scripted {
                script: script.into(),
                last: 0.0,
            }),
        )
    }

    #[test]
    fn rejects_missing_or_non_onnx_model() {
        let dir = tempfile::tempdir().unwrap();
        let missing = dir.path().join("silero_vad.onnx");
        let err = build(&entry(
            serde_json::json!({"model": missing.display().to_string()}),
        ))
        .err()
        .expect("缺模型必须报错");
        assert!(err.to_string().contains("不可读"), "{err}");

        let wrong = dir.path().join("silero.bin");
        std::fs::write(&wrong, b"x").unwrap();
        let err = build(&entry(
            serde_json::json!({"model": wrong.display().to_string()}),
        ))
        .err()
        .expect("非 onnx 必须报错");
        assert!(err.to_string().contains(".onnx"), "{err}");
    }

    #[test]
    fn builds_and_reports_sample_rate() {
        let dir = tempfile::tempdir().unwrap();
        let model = dir.path().join("silero_vad.onnx");
        std::fs::write(&model, b"not really a model").unwrap();
        let vad = build(&entry(serde_json::json!({
            "model": model.display().to_string(),
            "threshold": 0.6
        })))
        .unwrap();
        assert_eq!(vad.sample_rate(), 16_000);
    }

    #[test]
    fn broken_model_reports_provider_error_on_first_frame() {
        let dir = tempfile::tempdir().unwrap();
        let model = dir.path().join("silero_vad.onnx");
        std::fs::write(&model, b"not really a model").unwrap();
        let mut vad = build(&entry(
            serde_json::json!({"model": model.display().to_string()}),
        ))
        .unwrap();
        let err = vad
            .push(&vec![0i16; 512])
            .expect_err("损坏模型必须在推理时明确报错，而不是静默判定无语音");
        assert!(matches!(err, Error::Provider { .. }), "{err:?}");
        assert!(err.to_string().contains("ONNX"), "{err}");
    }

    #[test]
    fn accumulates_windows_and_detects_end_of_speech() {
        // 3 个语音窗口 → 2 个静音窗口触发结束（min_silence_frames = 2）。
        let mut vad = vad_with(vec![0.9, 0.9, 0.9, 0.1, 0.1]);
        let frame = vec![0i16; 512];
        assert_eq!(vad.push(&frame).unwrap(), (true, false));
        assert_eq!(vad.push(&frame).unwrap(), (true, false));
        assert_eq!(vad.push(&frame).unwrap(), (true, false));
        assert_eq!(vad.push(&frame).unwrap(), (false, false));
        assert_eq!(vad.push(&frame).unwrap(), (false, true));
    }

    #[test]
    fn partial_window_is_kept_until_complete() {
        let mut vad = vad_with(vec![0.9]);
        assert_eq!(vad.push(&vec![0i16; 511]).unwrap(), (false, false));
        assert_eq!(vad.push(&[0i16; 1]).unwrap(), (true, false));
    }

    #[test]
    fn reset_clears_pending_and_state() {
        let mut vad = vad_with(vec![0.9, 0.1, 0.1, 0.9]);
        vad.push(&vec![0i16; 512]).unwrap();
        vad.reset();
        // reset 后重新从「未说话」开始：第一个窗口不应被当成结束点。
        assert_eq!(vad.push(&vec![0i16; 512]).unwrap(), (false, false));
        assert_eq!(vad.push(&vec![0i16; 512]).unwrap(), (false, false));
    }

    #[test]
    fn rejects_unsupported_sample_rate() {
        let dir = tempfile::tempdir().unwrap();
        let model = dir.path().join("silero_vad.onnx");
        std::fs::write(&model, b"x").unwrap();
        let err = build(&entry(serde_json::json!({
            "model": model.display().to_string(),
            "sample_rate": 44100
        })))
        .err()
        .expect("44100 应被拒");
        assert!(err.to_string().contains("8000 或 16000"), "{err}");
    }
}
