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

```bash
cargo test                      # 全部单元测试
cargo run -- config/config.yaml # 启动（WS:8000 / HTTP:8003）
```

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
- ⏳ 音频链路（VAD/ASR/TTS 串联）——见 `docs/knowledge/` 与 Issue 列表
- ⏳ MQTT+UDP 网关、MCP 工具链、小鸿真机联调

## 文档

- [上游服务端架构](docs/knowledge/01-upstream-server-architecture.md)
- [小智协议规格](docs/knowledge/02-xiaozhi-protocol-spec.md)
- [小鸿设备接入](docs/knowledge/03-xiaohong-device-integration.md)
- [部署指南（Docker Compose + TLS 反代）](docs/deploy/README.md)

## License

MIT（与上游一致）
