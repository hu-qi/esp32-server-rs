# Spec: Issue #21 — MQTT 网关模式与 16B 音频头

> 依据：Issue #21 正文 + 评论 7298305444（Issue Agent Spec）、`docs/knowledge/02-xiaozhi-protocol-spec.md` §5.4/§7、上游 `core/connection.py`、`core/api/ota_handler.py`、`core/handle/sendAudioHandle.py`。

## 目标

服务端补齐 MQTT 网关接入：OTA 下发 `mqtt` 凭据段、WS 识别 `?from=mqtt_gateway`、网关链路使用独立 16B 音频头。未配置网关时行为与现状完全一致。

## 范围

1. **OTA**：`server.mqtt_gateway` 非空时只下发 `mqtt` 段（与 `websocket` 二选一）；字段逐字节对齐上游：
   - `device_model`: 头 `device-model`→`device_model`→`model`→body `board.type`→body `model`→`default`
   - `client_id=GID_{model}@@@{mac}@@@{mac}`（model 的 `:`/空格、device 的 `:` → `_`）
   - `username=Base64("{\"ip\": \"unknown\"}")`（带空格，golden `eyJpcCI6ICJ1bmtub3duIn0=`）
   - `password=Base64(HMAC-SHA-256(key, client_id+"|"+username))`，无 key 为 `""`
   - `publish_topic=device-server`，`subscribe_topic=devices/p2p/{mac}`
2. **WS 标记**：查询串精确命中 `from=mqtt_gateway` 才进入网关帧模式；握手/hello/文本帧语义不变。
3. **16B 网关帧**（独立于 v1/v2/v3）：
   - 下行 `[0]=1 | [1]=0 | [2:4]=len | [4:8]=seq(+1) | [8:12]=ms%2^32 | [12:16]=len | [16..]=opus`
   - 上行 `len>=16` 只读 `[8:12]`、payload 取 `[16..]` 到结尾；`len<16` 回退裸 opus。
4. **文档**：契约新增 I1–I6（H 已被工具链占用）、AGENTS §1、config 注释、README。

## 非目标

UDP 网关本体、MQTT broker、mqtt_manager_api、设备固件、auth token、firmware、AEC。

## 验收

见 Issue #21 验收标准与 `docs/contracts/PROTOCOL_CONTRACT.md` I1–I6；golden 断言与 `fmt/clippy/test` 全绿。