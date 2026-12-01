# AGENTS.md — esp32-server-rs 仓库协作约定

本仓库是 `xiaozhi-esp32-server` 的 Rust 重构 + 小鸿（OpenHarmony/WS63）适配。所有 AI Agent 在本仓库工作前必须读完本文件。

## 1. 不可破坏的契约

> **完整契约清单与对应测试见 [`docs/contracts/PROTOCOL_CONTRACT.md`](docs/contracts/PROTOCOL_CONTRACT.md)。**
> 本节是摘要；两处冲突时以契约文档 + 测试为准，并在同一 PR 内修正另一处，避免口径漂移。

设备端固件（ESP32 小智、小鸿 WS63）是**已发布的第三方客户端**，我们无权要求它们改代码。因此：

- **OTA 接口**：路径 `/xiaozhi/ota/`，GET/POST 均可；响应字段见 `xz-protocol/src/ota.rs`。未配置 MQTT 网关时**不得**输出 `mqtt` 键（否则设备按错误网关连接）。
- **WS 接入**：路径 `/xiaozhi/v1/`；缺 `device-id` 请求头时回文案后断开，不得 500。
- **server hello 必须回显设备上报的 `audio_params`**，不得强制替换成服务端默认（小鸿是 16k/40ms，ESP32 是 24k/60ms）。
- **文本消息类型**：`hello|abort|listen|iot|mcp|server|ping`；`listen.state ∈ start|stop|detect`，`mode ∈ auto|manual|realtime`（缺省 auto）。
- **下行文本消息**：`stt`（含 text）、`tts`（state ∈ start|sentence_start|sentence_end|stop；**服务端只下发 start/sentence_start/stop，不下发 sentence_end**，见 `docs/knowledge/02` §9.10）、`llm`（body.text 为 emoji）。
- **二进制音频帧**：版本由 OTA 响应的 `websocket.version` 下发（1=裸 opus 无头；2=16B 头，`u16 version|u16 type|u32 reserved|u32 timestamp|u32 payload_size`；3=4B 头，`u8 type|u8 reserved|u16 payload_size`），设备按该值收发。**不得**按数据包首字节猜版本——v1 无头，猜不出。详见 `xz-protocol/src/binary.rs` 与设备端 `protocols/protocol.h`。
- **MQTT 网关帧**：连接带查询参数 `?from=mqtt_gateway` 时（**模式只由该参数决定，不得嗅探报文**）改用独立 16B 头：`[0]=1 type | [1]=0 保留 | [2:4] payload_len | [4:8] sequence | [8:12] timestamp_ms%2^32 | [12:16] opus_len(=payload_len)`（大端，payload 自 16 起）；上行只读 `[8:12]`、音频取 `[16..]` 到结尾，`len<16` 回退裸 opus。该布局与 §E 的 v2 头是两套格式，不得互相替代。详见契约 I1–I6。
- **设备工具链**：下行 `iot` 只允许 `{"type":"iot","commands":[{"name","method","parameters"?}]}`——`success` 是工具结果回填给 LLM 的内部字段、`payload` 是 mcp 的外层键，**都不得出现在 iot 下行帧**。设备 MCP 的 JSON-RPC id 固定为 `initialize=1` / `tools/list=2`（翻页复用 2 带 cursor）/ `tools/call>=3`；hello 未声明 `features.mcp` 时不得下发任何 mcp 报文。详见契约 H1–H9。
- **OTA `firmware` 强校验**：下发 `firmware` 时 `size` 必须为正整数、`sha256` 必须恰 64 位十六进制，否则设备**整包解析失败**（连 `websocket` 都拿不到）；非法时整段省略，绝不下发。
- **WS 消息尺寸上限（按设备能力分层）**：入站文本（分片聚合后）未声明 `mcp` 的设备（含小鸿）≤2048B，声明 `mcp` 的 ESP32 ≤8192B（覆盖固件 `tools/list` 的 8000B 上限）；入站二进制单帧 ≤4096B、出站 ≤8192B；超限回**带原因的 Close(1009)**并记 `kind/len/limit` 日志，不得静默断连、不得下发超限 payload。
- **能力只看设备 `features`**：设备未声明 `mcp`/`aec` 就不得下发对应能力（小鸿只声明 `text_delta`/`text_sentence`）。
- **`listen/stop` 后保留 ≥200ms 尾窗**：设备 VAD 排空后才发 stop，末帧可能迟到；不得收到 stop 就立即结束音频通道。

改任何一个字段前，先确认 `docs/knowledge/02-xiaozhi-protocol-spec.md` 的依据；无法确认时提 Issue，不要猜。

## 2. 分层规则

| 层 | 允许依赖 | 禁止 |
|---|---|---|
| `xz-core` | serde/thiserror/tracing | 网络、tokio、具体 provider |
| `xz-protocol` | `xz-core` | I/O、连接状态 |
| `xz-provider` | `xz-core`、reqwest 等 SDK | 依赖 `xz-server` |
| `xz-server` | 以上全部 + axum/tokio | 把业务规则写进 handler（应下沉到 protocol/provider） |

依赖方向只能自上而下，反向依赖一律在 review 阶段打回。

## 3. 编码约定

- 每个新能力先写测试：协议编解码用 `tests` 覆盖真实报文样例（从上游或设备端代码抄来的 JSON/字节序列）。
- 错误必须带上下文：用 `xz_core::Error` 的变体，禁止 `unwrap()` 在请求路径上。
- 不要静默降级：设备兼容性相关的兜底（如缺 header 回退）必须写注释说明依据。
- `unsafe` 需要注释#{issue} 与不变式。

## 4. 提交与 PR

- 提交信息：`feat(protocol): ...` / `fix(ws): ...` / `docs(knowledge): ...`，正文说明"为什么"。
- 每个 PR 必须通过 `cargo test` 与 `cargo clippy -- -D warnings`。
- 涉及协议行为的 PR，PR 描述里附协议验收清单的勾选结果（见 `docs/knowledge/02-...` 末节）。

## 5. 小鸿设备特别约定

- 小鸿 TLS **按 URL 命中的判据子串分两条通路**，不是「只能 TLS1.2」：
  - 命中判据 → mbedTLS **TLS1.2 + 纯 RSA**（该 mbedtls 无 ECDHE-RSA）。第一代判据 `tenclass`/`atomvoice`/`/xiaozhi/`（`xiaohong/src/ota/ota.c:95-98`）；SE 仅 `atomvoice`（`xiaohong-se/.../ota.c:52-56`）。
  - **未命中 → mongoose 内建 TLS1.3**（ClientHello 只发 `0x0304` + `TLS_CHACHA20_POLY1305_SHA256`）。自建域名（如 `/xiaohong/ota/`）走这条。
  - 因此部署 WSS 要**同时**满足：允许 TLS1.3 且不裁掉 CHACHA20；若要覆盖命中判据的 URL，还要能协商静态 RSA 套件。详见 `docs/knowledge/03-...` §5.1。
  - 部署与验证方法见 [`docs/deploy/xiaohong-tls.md`](docs/deploy/xiaohong-tls.md)。
- 小鸿音频：**16000Hz / 单声道 / 40ms / opus**，服务端 ASR 入口按设备 hello 上报值初始化，不要假定 24k。
- 小鸿 `Client-Id` 要求 **UUID 形式**，由 OTA 派生；服务端校验时不要拒绝非 MAC 形式的 client-id。
- 小鸿 OTA 请求头：`Device-Id` / `Client-Id` / `Activation-Version` / `User-Agent: xiaohong-ota/1.0` / 可选 `Serial-Number`、`X-Tenant-Id`。

## 6. 禁止事项

- 不得在仓库中提交任何密钥、token、真实 API Key（示例配置留空字符串）。
- 不得引入与上游行为不一致的"优化"而不更新协议文档与验收清单。
- 不得删除或跳过既有测试来通过 CI。
