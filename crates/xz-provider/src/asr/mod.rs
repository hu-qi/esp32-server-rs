//! ASR provider 实现。
//!
//! 首批只有 `sherpa_onnx`（上游 `SherpaOnnxLocal -> sherpa_onnx_local`）：本地离线识别，
//! 不依赖任何云 API，符合「无网络 cargo test 全绿」的验收约束。

pub mod sherpa_onnx;
