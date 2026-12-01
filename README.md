# esp32-server-rs

`xiaozhi-esp32-server` 的 Rust 重构实现，并为 **小鸿 AI（OpenHarmony / WS63 / 星闪 NearLink）** 设备增加一等支持。

上游项目：[xinnan-tech/xiaozhi-esp32-server](https://github.com/xinnan-tech/xiaozhi-esp32-server)（Python 服务端 + Java 智控台 + Vue 前端）

## 目标

1. **协议不变**：设备端（ESP32 小智、小鸿 WS63）不需要改固件即可接入。
2. **Rust 重构**：把 Python 的 asyncio 单体服务改成 tokio 异步 + 可测试的 crate 分层。
3. **小鸿一等支持**：TLS1.2 WSS、16k/单声道/40ms opus、UUID client-id、OTA 头字段等设备硬性约束内置。

## 工作区结构

| crate | 职责 | 对应上游 |
|---|---|---|
| `xz-core` | 配置模型、音频参数、错误类型 | `config/`、`core/utils/` 通用部分 |
| `xz-protocol` | OTA 响应、JSON 文本消息、二进制音频帧 | `core/api/ota_handler.py`、`core/handle/*`、`core/connection.py` |
| `xz-provider` | ASR/LLM/TTS/VAD/Memory 抽象与注册表 | `core/providers/*`、`core/utils/modules_initialize.py` |
| `xz-server` | HTTP(OTA) + WS 接入层 | `core/websocket_server.py`、`core/http_server.py` |

## 快速开始

默认 `config/config.yaml` 使用 fixture provider（VAD/ASR/LLM/TTS 均为测试替身），零外部依赖即可跑通整条语音链路：

```bash
cargo test                      # 全部单元测试（不触网）
cargo run -- config/config.yaml # 启动（WS:8000 / HTTP:8003）
```

切换真实 provider 时，启动期会构建四类实例并 fail-fast（缺依赖时退出码 2 并打印具体缺失项），需要：

```bash
# 1. silero-vad 模型（必须固定 16k、无 If 控制流；通用 silero_vad.onnx 会被拒绝）
mkdir -p models
curl -L -o models/silero_vad_16k_op15.onnx \
  https://raw.githubusercontent.com/snakers4/silero-vad/master/src/silero_vad/data/silero_vad_16k_op15.onnx

# 2. ASR 模型目录（启动期校验目录内至少一个 .onnx；本地引擎可后续再配）
#    准备方式见 docs/knowledge/04-provider-system.md（默认 models/sense-voice/）

# 3. Edge TTS 的 TrustedClientToken（源码不内置，必须由部署方注入）
export XZ_EDGE_TTS_TRUSTED_CLIENT_TOKEN='<部署注入值>'

# 4. 把 config/config.yaml 的 selected_module 改为 SileroVAD / SherpaOnnx / EdgeTTS
```

TTS 真正合成时还需要本机 `ffmpeg`（可用配置项 `ffmpeg` 指定路径）。

容器一键部署（镜像 + compose + `/healthz` + TLS 反代）：

```bash
docker compose up -d --build    # 容器 healthy 即就绪
curl -fsS http://127.0.0.1:8003/healthz   # {"status":"ok","version":"0.1.0","uptime_secs":N}
```

完整步骤（域名/证书、nginx|caddy 反代、`wss://` 下发、排错）见 [部署指南](docs/deploy/README.md)。

冒烟验证：

```bash
curl -H 'device-id: aa:bb:cc:dd:ee:ff' -H 'user-agent: xiaohong-ota/1.0' http://127.0.0.1:8003/xiaozhi/ota/
tests/e2e/run.sh                # healthz + OTA GET/POST + WS 握手（对运行中实例）
```

## 当前进度

- ✅ 工作区骨架、配置模型（可解析上游 config.yaml 子集）
- ✅ 协议数据结构：hello/abort/listen/iot/mcp/ping、stt/tts/llm、OTA 响应、v1/v2/v3 音频帧
- ✅ OTA 接口（header 解析 + WS 地址推导）
- ✅ WS 会话（device-id 校验、hello 回显、空闲超时）
- ✅ Provider 体系（注册表 + `selected_module` 选择，首批 VAD silero / ASR sherpa-onnx / LLM openai+ollama / TTS edge），启动期强校验 fail-fast
- ✅ 音频链路：VAD/ASR/LLM/TTS 会话状态机、listen stop 收尾窗口、abort 语义（`xz-server::session`）
- ✅ 设备工具链：iot 能力 → ToolSpec → 下行 `commands`；设备 MCP `initialize/tools/list/tools/call`（id 1/2/≥3、30s 超时、工具白名单）；工具结果回填 OpenAI `tool_call_id/tool_calls`
- ✅ MQTT 网关服务端协议侧：`?from=mqtt_gateway` 标记与 16B 网关头、OTA `mqtt` 凭据段（网关本体与 broker 不在本仓库范围）
- ⏳ 小鸿真机联调

## 安全边界与部署前提

- **无鉴权（沿用上游语义）**：WS 接入仅校验请求头 `device-id` 是否存在，OTA 接口不校验来源，
  设备声明什么能力就登记什么工具。**只应部署在可信内网**，不得直接暴露到公网；
  公网部署必须在反向代理层加设备级鉴权（不在本仓库范围）。
- **工具执行范围**：LLM 只能调用**该设备自己声明过**的 iot method / mcp tool（白名单），
  未知工具返回错误且不下发任何帧；但工具一旦在设备侧存在，服务端不做事前用户确认。
- **不在本仓库范围**：web 侧 MCP endpoint、数字人、跨设备工具共享、鉴权体系（见 Issue #5 边界）。

## 文档

- [上游服务端架构](docs/knowledge/01-upstream-server-architecture.md)
- [小智协议规格](docs/knowledge/02-xiaozhi-protocol-spec.md)
- [小鸿设备接入](docs/knowledge/03-xiaohong-device-integration.md)
- [Provider 体系与注册表](docs/knowledge/04-provider-system.md)
- [部署指南（Docker Compose + TLS 反代）](docs/deploy/README.md)

## License

MIT（与上游一致）
