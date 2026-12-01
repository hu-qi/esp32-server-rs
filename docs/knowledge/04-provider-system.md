# Provider 体系（注册表 + 配置选择 + 首批实现）

对应上游 `core/utils/modules_initialize.py` + `core/providers/*`。上游用 `importlib`
按 `type` 反射加载同名模块；本仓库改为**显式注册表**（`crates/xz-provider/src/registry.rs`），
类型与工厂的对应关系写在 `crates/xz-provider/src/lib.rs` 的出厂注册表函数里。

## 两级寻址

```
selected_module.ASR = "SherpaOnnx"        # ① 配置名
ASR:
  SherpaOnnx:                             # ② 该配置名的条目
    type: sherpa_onnx_local               # ③ 由 type 选工厂
    model_dir: models/sense-voice
```

入口：

| 函数 | 配置节 | `selected_module` 字段 |
|---|---|---|
| `build_vad(&Config)` | `VAD` | `selected_module.vad` |
| `build_asr(&Config)` | `ASR` | `selected_module.asr` |
| `build_llm(&Config)` | `LLM` | `selected_module.llm` |
| `build_tts(&Config)` | `TTS` | `selected_module.tts` |

`build_all(&Config)` 一次构建四类（`xz-provider` 内的出厂注册表），供测试与需要
`Providers` 整体句柄的调用方使用。**启动路径**走 `build_session_providers(&Config)`
（`xz-server/src/main.rs` → `factory.rs`，每个连接构建独立会话 provider）：任一类失败
都打印错误并以退出码 2 退出，错误文本同样带可用配置名 / 已注册类型。**没有** `Ok(None)`
静默回退路径（`Registry::build` 的宽松语义仅保留给尚未实现的 Memory/Intent 等可选能力）。

## 错误语义

| 情况 | 错误 | 错误文本包含 |
|---|---|---|
| `selected_module.<KIND>` 为空 | `Error::Provider`（provider = 节名） | `未配置` + 可用配置名 |
| 配置名在节中不存在 | `Error::Provider` | 该配置名 + 可用配置名列表 |
| 条目 `type` 未注册 | `Error::Provider` | 未知 type + 已注册类型列表 |
| 模型/引擎/端点不可用 | `Error::Provider`（provider = 实现名） | 具体路径/退出码/HTTP 状态 |

运行时同样不允许「静默降级」：ASR 引擎未返回文本、TTS 未收到音频帧、VAD 模型解析失败
都必须返回错误，不得产出空文本/空音频。

## 首批实现

| 类别 | `type` | 上游对应 | 运行依赖 |
|---|---|---|---|
| VAD | `silero` | `vad/silero.py` | `silero_vad_16k_op15.onnx`（`tract-onnx` 纯 Rust 推理；通用 `silero_vad.onnx` 含 `If`，不支持） |
| ASR | `sherpa_onnx_local` / `sherpa_onnx` / `sherpa-onnx` | `asr/sherpa_onnx_local.py` | 模型目录 + 本地 `sherpa-onnx` 可执行文件（`engine`） |
| LLM | `openai_compat` / `openai` | `llm/openai/` | 任意 OpenAI Chat Completions 端点 |
| LLM | `ollama` | `llm/ollama.py` | 同一 OpenAI 兼容实现，默认 `http://127.0.0.1:11434/v1` |
| TTS | `edge` | `tts/edge.py` | Edge Read Aloud WSS（`Sec-MS-GEC` 签名）+ 本地 `ffmpeg` 转 Opus |

### VAD silero

- 16k → 512 采样窗口（32ms）；8k → 256。窗口必须与 ONNX 模型入参一致，否则构造期报错。
- 模型入参按签名适配：`int64` 视为采样率（标量/张量形状按模型签名），首个 `f32` 主输入为音频窗口，
  其余 `f32` 为隐状态（v4 的 `h`/`c`、v5 的 `state` 都适用）。
- 上游导出把 `batch`/`sequence` 维度留成符号维度（如 `input: [batch, sequence]`、
  `state: [2, batch, 128]`）。服务端按单连接固定窗口推理，加载时把主输入钉成 `[1, window]`、
  其余符号维度回退为 1，再建计划。
- **模型必须无 `If` 控制流**。上游通用 `silero_vad.onnx`（8k/16k 合一）用 `If` 分支，
  tract-onnx 不支持控制流；请使用固定 16k 的 `src/silero_vad/data/silero_vad_16k_op15.onnx`。
  加载到含 `If` 的模型时构造期返回 `Error::Provider` 并指向上面的替代文件。
- 构造期校验模型文件存在且为 `.onnx`；ONNX 图在**首次 `push`** 时解析（错误以
  `Error::Provider` 上报），避免启动阶段加载模型阻塞。
- `min_silence_ms`（默认 200ms）换算成窗口数作为「语音结束」判定。

#### 延迟实测（release）

- 模型：上游 `silero_vad_16k_op15.onnx`（1,250,932 字节，md5
  `dd61fbf4a34528c49b893f116ca4f5dc`），16k / 512 采样（32ms）窗口。
- 环境：Huawei Cloud EulerOS 2.0 aarch64、rustc 1.100.1；`cargo test --release`，200 个稳态窗口。
- 结果（多次运行区间，含共享 CI 机器负载波动）：
  - 首帧（加载 + 优化 + 首次推理）：**13.7 – 15.5 ms**（load+optimize 占 13.4 – 15.1 ms，
    首次推理约 0.35 ms）
  - 稳态 per-window：**p50 = 0.10 – 0.11 ms，p99 = 0.13 – 0.20 ms，max ≤ 0.29 ms**
- 复现实测（同机 3 次）：首帧 14.2 / 14.8 / 15.5 ms；p50 0.106 – 0.110 ms；
  p99 0.133 / 0.138 / 0.198 ms——与上表一致。
- 结论：稳态单窗口耗时约为 32ms 窗口时长的 0.3%，叠加小鸿 40ms 帧节奏仍有两个数量级余量；
  首帧成本集中在一次性图优化，落在首个语音窗口，可接受。
- 复现方式：
  ```sh
  SILERO_VAD_ONNX=/abs/path/silero_vad_16k_op15.onnx \
    cargo test -p xz-provider --release silero_latency_benchmark -- --ignored --nocapture
  ```
  基准为 `#[ignore]`，CI 未配置模型文件时不运行。

### ASR sherpa-onnx

- 构造期校验 `model_dir`/`model`：目录需含至少一个 `.onnx`；`sample_rate` 仅接受 8000/16000。
- 上游常驻 Python 推理；这里因「不引入 Python/FFI」改为调用本地引擎可执行文件：
  累计 PCM → 写 16bit 单声道 WAV → 执行 `engine` + `engine_args`（`{wav}` 占位符替换为临时文件路径，
  未包含占位符时自动追加）→ 取 stdout 作为识别文本。
- 未配置 `engine`、引擎非零退出、stdout 为空都返回 `Error::Provider`。
- 因离线引擎无流式中间结果，`feed` 只累计音频，识别在 `finish` 完成（与上游 LOCAL 接口一致）。

### TTS edge

- WSS 端点 `wss://speech.platform.bing.com/consumer/speech/synthesize/readaloud/edge/v1`，
  query 携带 `Sec-MS-GEC`：Windows FILETIME（100ns）+ 5 分钟取整后与注入的 TrustedClientToken
  做 SHA-256，取大写十六进制。
- TrustedClientToken 由部署方注入：配置键 `trusted_client_token`（兼容
  `trusted-client-token` / `token`）优先，其次环境变量
  `XZ_EDGE_TTS_TRUSTED_CLIENT_TOKEN`；两者都缺失时构造期返回 `Error::Provider`，
  错误只含键名/env 名，不回显取值。源码不内置该常量。
- WSS query 的 `TrustedClientToken` 与 `Sec-MS-GEC` 签名由 `build_url` 用同一个
  token 生成，保证同源（单测 `signature_uses_same_token_as_request`）。
- 先发 `speech.config`（mp3/24kHz），再发 SSML（文本做 XML 转义），收 `Path:audio` 二进制帧，
  直到 `Path:turn.end`。
- 用本地 `ffmpeg` 把 mp3 转 Ogg/Opus，再按 Ogg lacing 表拆成一包一帧
  （`tts/ogg.rs`，跳过 `OpusHead`/`OpusTags`）。`ffmpeg` 可用配置项 `ffmpeg` 指定。
- `voice` 缺省 `zh-CN-XiaoxiaoNeural`，可用第二条 `synthesize(text, Some(voice))` 覆盖。

## 配置示例

```yaml
selected_module:
  VAD: SileroVAD
  ASR: SherpaOnnx
  LLM: OpenAICompat
  TTS: EdgeTTS

VAD:
  SileroVAD: {type: silero, model: models/silero_vad_16k_op15.onnx, threshold: 0.5, sample_rate: 16000}

ASR:
  SherpaOnnx:
    type: sherpa_onnx_local
    model_dir: models/sense-voice
    # engine: /usr/local/bin/sherpa-onnx-offline
    # engine_args: ["--tokens=<模型目录>/tokens.txt", "--sense-voice-model=<模型目录>/model.onnx", "{wav}"]

LLM:
  OpenAICompat: {type: openai_compat, base_url: https://api.openai.com/v1, api_key: "", model: gpt-4o-mini}
  LocalOllama: {type: ollama, model: qwen2.5:0.5b}

TTS:
  EdgeTTS: {type: edge, voice: zh-CN-XiaoxiaoNeural, sample_rate: 24000, trusted_client_token: "<部署注入，勿提交真实值>"}
```

## 测试策略（离线）

`cargo test` 不触网、不启动真实引擎：

- 4 类 × 2 用例：成功构建 + 未知 type 报错（错误文本含已注册类型列表）；
- `selected_module` 指向不存在配置名 → `Error::Provider` 且含可用配置名；
- ASR 用 `#!/bin/sh` 假引擎验证「写 WAV → 取 stdout」链路；TTS 用假 `ffmpeg` 输出预置 Ogg 验证拆包；
- VAD 用可控打分器验证窗口累积/静音计数/结束时点，损坏模型验证首帧报 `Error::Provider`；
- 真实模型延迟用 `#[ignore]` 基准（`SILERO_VAD_ONNX` 指定模型）测首帧与稳态 p50/p99，结果见上文；
- Edge 签名验证同 5 分钟窗口内稳定、跨窗口变化。

真实模型/引擎/云端的联调属于部署验证，不在单测范围。

## 后续

- 上游其余 provider（azure/aliyun/dify/funASR 等）按后续 Issue 增补；
- VAD/ASR 会话级实例池（当前一件 provider 由 `AppState` 持有，会话串联在「音频链路」Issue）。