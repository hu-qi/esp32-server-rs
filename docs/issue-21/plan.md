# Plan: Issue #21 — MQTT 网关模式与 16B 音频头

## 设计决策

| 决策 | 选择 | 理由 |
|---|---|---|
| 网关帧模式传递 | 独立 `FrameMode::{Negotiated,MqttGateway}` | 不污染 `ProtocolVersion` 与 E6「版本只来自 OTA」语义 |
| 16B 编解码落点 | `xz-protocol::binary::{parse_gateway,encode_gateway}` | 协议编解码归 protocol 层；独立于 v2 布局 |
| 凭据派生落点 | `xz-server::ota` | `mqtt` 段由 handler 组装，依赖 `sha2`/`base64` 直接依赖 |
| `mqtt` vs `websocket` | 二选一 | 上游 `if mqtt_gateway_endpoint … else websocket` |
| username JSON | 上游 `json.dumps` 默认带空格 | golden 字节一致性 |

## 实施顺序

1. `xz-protocol/src/binary.rs`：`parse_gateway`/`encode_gateway` + 字节级单测（I4–I6）。
2. `xz-server/src/ota.rs`：`device_model`/`gateway_client_id`/`hmac_sha256`/`mqtt_section` + `handle_ota` 分支（I1/I3）。
3. `xz-server/src/ws.rs` + `session.rs`：查询参数识别、`FrameMode` 透传、上下行分流（I2/I4/I5/I6）。
4. 依赖：`xz-server/Cargo.toml` 追加 `sha2`/`base64`（锁文件已有版本）。
5. 文档：契约 I 章 + 附录 A、AGENTS §1、config 注释、README。

## 验证

```bash
cargo fmt --all -- --check
cargo clippy --all-targets -- -D warnings
cargo test --all
```