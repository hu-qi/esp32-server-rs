# 小智通信协议规格（服务端实现视角）

> 代码基线：`xinnan-tech/xiaozhi-esp32-server`，commit `242a7019`（2026-11-25，浅克隆单提交）。
> 路径约定：`core/…`、`config.yaml` 等相对 `main/xiaozhi-server/`；`manager-api/…` 相对 `main/manager-api/`；`docs/…` 相对仓库根。
> 本文只描述本仓库 Python 服务端实际接受/发送的行为，不推测固件侧未落地到本仓的协议。

---

## 1. 连接、鉴权与 OTA

### 1.1 WebSocket 端点

服务端使用 `websockets.serve` 监听 `server.ip:server.port`（默认 `0.0.0.0:8000`），`ping_interval=None`（关闭库层心跳），`process_request=_http_response`（`core/websocket_server.py:71-83`）。`_http_response` 对非 Upgrade 的普通 HTTP 请求返回纯文本 `"Server is running\n"`（`core/websocket_server.py:150-157`）。

**服务端不按 URL 路径做路由**：代码中没有对 `/xiaozhi/v1/` 的匹配，任何路径都会进入同一个连接处理器。对外约定源自 OTA 下发的 `ws://host:8000/xiaozhi/v1/`（`core/api/ota_handler.py:125-141`）与文档（`docs/mqtt-gateway-integration.md:14`）。唯一被路径影响的逻辑是 MQTT 网关标记：`request_path.endswith("?from=mqtt_gateway")`（`core/connection.py:228`）。

### 1.2 请求头与查询参数

`_handle_connection` 优先读请求头 `device-id`；缺失时退回解析 URL 查询参数，接受 `device-id`、`client-id`、`authorization` 三个参数并写回 headers（`core/websocket_server.py:86-110`）。若都没有 `device-id`，服务端发送文本 `"端口正常，如需测试连接，请启动digital-human测试"` 后关闭连接（`core/websocket_server.py:99-102`）。连接建立后 `ConnectionHandler` 读取 `device-id` 并记录 `client-ip`（优先 `x-real-ip`/`x-forwarded-for`，否则 socket 地址）（`core/connection.py:208-222`）。

因此鉴权三元组为：`device-id`（设备 MAC）、`client-id`（客户端 UUID，可为空）、`authorization`（`Bearer ` 前缀 + token）。

### 1.3 AuthManager 的真实算法与白名单

**重要结论：WebSocket 侧 `AuthManager` 不是 JWT，而是 HMAC-SHA-256 + 自定义 `signature.timestamp` 格式。** 本仓库 JWT 仅用于视觉接口（见 1.6）。

- 签名：`_sign(content)` = `HMAC-SHA-256(secret_key, content)` 后 **Base64 URL-safe、去掉 `=` 填充**（`core/auth.py:29-34`）。
- 生成：`content = f"{client_id}|{username}|{ts}"`，`token = f"{signature}.{ts}"`，`ts` 为秒级时间戳（`core/auth.py:36-50`）。
- 校验：按 `.` 拆成两段；`now - ts > expire_seconds` 判过期；再用 `hmac.compare_digest` 比较重算签名（`core/auth.py:52-72`）。`expire_seconds` 缺省/负数时回落 30 天（`core/auth.py:22-27`）。
- 白名单：`server.auth.allowed_devices` 命中则**绕过 token 校验直接放行**；否则必须携带 `Authorization: Bearer <token>`，去掉 7 字符前缀后调用 `verify_token(token, client_id=client-id, username=device-id)`；失败抛 `AuthenticationError`（`core/websocket_server.py:210-231`）。失败时先发送文本 `"认证失败"` 再关闭（`core/websocket_server.py:114-119`）。
- 是否启用由 `server.auth.enabled` 控制，默认 false（`config.yaml:31-37`、`core/websocket_server.py:63-69`）。

### 1.4 OTA 路由与 GET/POST 行为

HTTP 服务监听 `server.http_port`（默认 8003），路由注册在 `core/http_server.py:35-76`：

| 方法 | 路径 | 处理 |
|---|---|---|
| GET | `/xiaozhi/ota/` | `ota_handler.handle_get` |
| POST | `/xiaozhi/ota/` | `ota_handler.handle_post` |
| OPTIONS | `/xiaozhi/ota/` | CORS 预检 |
| GET/OPTIONS | `/xiaozhi/ota/download/{filename}` | 仅 `data/bin/*.bin` 下载 |
| GET/POST/OPTIONS | `/mcp/vision/explain` | 视觉接口 |

注意：OTA 路由**仅在 `read_config_from_api=false`（单模块部署）时注册**；接智控台时 OTA 由 manager-api 提供（`core/http_server.py:45-64`）。

- **GET**：返回纯文本 `"OTA接口运行正常，向设备发送的websocket地址是：<url>"`，异常时 `"OTA接口异常"`（`core/api/ota_handler.py:355-370`）。manager-api 的 GET 为诊断用途，依次检查 `server.mqtt_gateway`、`server.websocket`、`server.ota` 配置，返回 `"OTA接口运行正常，websocket集群数量：N"`（`manager-api/src/main/java/xiaozhi/modules/device/controller/OTAController.java:77-93`）。
- **POST**：读取请求体并强制要求 `Device-Id`、`Client-Id` 请求头，缺失即抛异常，最终返回 `{"success":false,"message":"request error."}`（`core/api/ota_handler.py:158-168, 344-350`）；响应为紧凑 JSON、`application/json`（`:340-343`）。POST 本身**不校验 authorization**。
- **鉴权差异**：manager-api 的 `/ota/` 与 `/otaMag/download/**` 均在 Shiro 匿名放行（`manager-api/…/ShiroConfig.java:79-80`）。

### 1.5 OTA 请求体（固件上报）

manager-api 的 `DeviceReportReqDTO` 定义字段：`version`、`flash_size`、`minimum_free_heap_size`、`mac_address`、`uuid`、`chip_model_name`、`chip_info{model,cores,revision,features}`、`application{name,version,compile_time,idf_version,elf_sha256}`、`partition_table[]`、`ota{label}`、`board{type,ssid,rssi,channel,ip,mac}`（`manager-api/…/DeviceReportReqDTO.java:14-147`）。单模块 OTA 只解析 `application.version` 与 `board.type`（或 `model`），其余忽略（`core/api/ota_handler.py:184-221`）。

### 1.6 视觉接口的 JWT（`AuthToken`）

视觉接口使用另一套 `AuthToken`：payload `{"device_id","exp"}` 经 AES-GCM（PBKDF2-HMAC-SHA-256，固定盐，10 万次迭代）加密后放入 `{"data": …}`，再以 HS256 编成 JWT，有效期 1 小时（`core/utils/auth.py:19-33, 35-77, 79-99`）。校验时先 `jwt.decode` 再解密内层并二次检查 `exp`（`core/utils/auth.py:101-124`）。`Client-Id: web_test_client` 可跳过校验（`core/api/vision_handler.py:30-45`）。

---

## 2. OTA 响应 JSON 全字段

### 2.1 单模块实现（`core/api/ota_handler.py`）

根对象固定三块：`server_time`、`firmware`，以及 `mqtt` 或 `websocket` 二选一（`:223-298`）。

| 字段 | 生成逻辑（file:line） |
|---|---|
| `server_time.timestamp` | `round(time.time()*1000)`，毫秒整数（`:224-227`） |
| `server_time.timezone_offset` | `server.timezone_offset`（默认 8）乘以 60，即分钟（`:226`） |
| `firmware.version` | 默认回显设备当前版本；有更新时改为候选版本（`:228-231, 326-328`） |
| `firmware.url` | 默认空串；命中新固件时 `vision_explain` 把 `/mcp/vision/explain` 替换为 `/xiaozhi/ota/download/{fname}`（`:310-328`） |

设备型号取值顺序：请求头 `device-model`/`device_model`/`model` → body `board.type` → body `model` → `"default"`（`:184-201`）。设备版本：请求头 `device-version`/`device_version`/`firmware-version`/`app-version`/`application-version` → body `application.version` → `"0.0.0"`（`:203-221`）。

固件扫描：`data/bin/{model}_{version}.bin`，按数字段比较版本，只下发严格更高的版本，且缓存 TTL 默认 30 秒（`:58-103, 300-338`）。

**mqtt 分支**（`server.mqtt_gateway` 非空，`:235-280`）：

| 字段 | 规则 |
|---|---|
| `mqtt.endpoint` | 直接取 `server.mqtt_gateway` 原字符串（`:273`） |
| `mqtt.client_id` | `group_id@@@mac@@@mac`（`:246`） |
| `group_id` | `"GID_{device_model}"`，再把 `:` 和空格替换为 `_`；失败回落 `GID_default`（`:238-243`） |
| `mac` | `device_id` 中的 `:` 替换为 `_`（`:245`） |
| `mqtt.username` | `base64(JSON({"ip":"unknown"}))`，标准 Base64 带填充（`:249-257`） |
| `mqtt.password` | 有 `server.mqtt_signature_key` 时 = `Base64(HMAC-SHA-256(key, client_id + "|" + username))`（标准 Base64 带填充）；无 key 则空串（`:105-123, 260-269`） |
| `mqtt.publish_topic` | 固定 `"device-server"`（`:277`） |
| `mqtt.subscribe_topic` | `"devices/p2p/{mac_safe}"`（`:278`） |

**websocket 分支**（未配置 mqtt_gateway，`:282-298`）：`websocket.url` 取 `server.websocket`，若含占位符（代码判 `"你的"`）则用 `ws://{get_local_ip()}:{server.port}/xiaozhi/v1/`（`:125-141`）；`websocket.token` 在认证关闭时为空；认证开启时：白名单为空 → 为所有设备生成 token，白名单非空 → 仅对**不在**白名单的设备生成 token（`:284-295`）。

### 2.2 全模块（manager-api）OTA 响应

DTO 根字段：`server_time{timestamp,timeZone,timezone_offset}`、`activation{code,message,challenge}`、`error`、`firmware{version,url}`、`websocket{url,token}`、`mqtt{endpoint,client_id,username,password,publish_topic,subscribe_topic}`（`manager-api/…/DeviceReportRespDTO.java:10-94`）。

- `server_time.timestamp` = `Instant.now().toEpochMilli()`；`timeZone` = JVM 默认时区 ID；`timezone_offset` = 时区毫秒偏移除以 60000（`DeviceServiceImpl.java:432-439`）。
- 设备未绑定：`firmware.url` 固定为常量 `INVALID_FIRMWARE_URL`，并返回 `activation`（6 位随机码，`code`/`message`=控制台地址换行+验证码/`challenge`=设备 ID）（`DeviceServiceImpl.java:482-511`；`Constant.java:332`）。
- 已绑定且 `autoUpdate=1` 才返回升级信息（`:204-212`）。
- `websocket.url` 从 `server.websocket` 按 `;` 分割后**随机选一个**；token 由 `HMAC-SHA-256(server.secret, clientId|mac|ts)` 的 Base64 URL-safe 去填充 + `.ts` 构成，认证开启才生成（`DeviceServiceImpl.java:214-249, 638-662`）。
- `mqtt.client_id` 的 groupId 取数据库 `device.board`（不做 `GID_` 前缀），缺省 `GID_default`，再把 `:` 替换为 `_`（`DeviceServiceImpl.java:256-258, 681-684`）；`username` 为 Base64(JSON)，`ip` 取请求来源、失败为 `unknown`（`:686-703`）；`password` 同 HMAC 规则；topic 同单模块（`:704-714`）。`mqtt_signature_key` 为空时直接**不生成 mqtt 块**（`:672-679`）。

---

## 3. Hello 握手

### 3.1 客户端 hello

服务端不校验 `type`/`transport`/`version`，只读取 `audio_params` 与 `features`（`core/handle/helloHandle.py:48-66`）。digital-human 客户端的实际发送结构（`main/digital-human/js/core/network/websocket.js:30-43`）：

```json
{"type":"hello","device_id":"…","device_name":"…","device_mac":"…","token":"…",
 "features":{"mcp":true,"emoji":true}}
```

服务端实际只消费三个 feature 键：`mcp`（初始化 `MCPClient`）、`aec`（开启服务端 AEC）、`emoji`（默认 true，控制是否下发情绪，见 `core/connection.py:667,1218`）。

### 3.2 服务端 hello

`conn.welcome_msg = config["xiaozhi"]` 并注入 `session_id = uuid4()`（`core/connection.py:92,242-243`），收到 hello 后原样 `json.dumps` 发送（`core/handle/helloHandle.py:67`）。默认配置见 `config.yaml:88-97`，管理端默认值见 SQL（`manager-api/src/main/resources/db/changelog/202601261730.sql:1-14`）：

```json
{"type":"hello","version":1,"transport":"websocket",
 "audio_params":{"format":"opus","sample_rate":24000,"channels":1,"frame_duration":60},
 "session_id":"<uuid4>"}
```

若客户端 hello 带 `audio_params`，服务端会把该对象**整体回显**进 server hello（`core/handle/helloHandle.py:50-55`）。注意：回显只影响报文，`conn.sample_rate` 在握手前已取配置值（`core/connection.py:245-247`），TTS Opus 编码器按 `conn.sample_rate` 创建（`core/providers/tts/base.py:308-312`）。

若 `features.mcp` 为真，服务端随后并发发送 MCP `initialize`（id=1）与 `tools/list`（id=2）（`core/handle/helloHandle.py:69-73`）。digital-human 以“收到 `type=hello` 且含 `session_id`”作为握手成功判据（`websocket.js:55-58`），Rust 实现也必须返回带 `session_id` 的 hello。

---

## 4. 客户端文本消息 JSON Schema

统一入口：文本帧 `json.loads` → 按 `type` 查注册表；未知类型仅记日志；**非 JSON 文本会被原样回传给客户端**；JSON 纯整数也会原样回传（`core/handle/textMessageProcessor.py:17-44`）。注册类型见 `core/handle/textMessageType.py:4-12` 与 `textMessageHandlerRegistry.py:22-35`。

| type | 必填 | 可选值/字段 |
|---|---|---|
| `hello` | 无硬性字段 | `audio_params{format,sample_rate,channels,frame_duration}`、`features{mcp,aec,emoji}`、`device_id/device_mac/token`（后三者服务端不读） |
| `abort` | 无 | `reason`（服务端完全不解析，见下） |
| `listen` | `state` | `state=start/stop/detect`；`mode=auto/manual/realtime`（服务端只特殊处理 `manual`，其余按自动逻辑）；`text`（仅 detect） |
| `iot` | 至少一个 | `descriptors[]` 或 `states[]` |
| `mcp` | `payload` | JSON-RPC 2.0 对象 |
| `server` | `action` | `content.secret`；`action=update_config/restart` |
| `ping` | 无 | 仅当 `enable_websocket_ping=true` 才回 pong |

### 4.1 abort

`handleAbortMessage` 不接收 `msg_json`，因此 `reason` 字段（如 digital-human 的 `wake_word_detected`，`websocket.js:529-535`）**在服务端被丢弃**。行为：`client_abort=True`、清空 TTS/音频/上报队列、给客户端发 `{"type":"tts","state":"stop","session_id":...}`、清除讲话状态（`core/handle/abortHandle.py:9-19`）。

### 4.2 listen

处理逻辑在 `core/handle/textHandler/listenMessageHandler.py:29-115`：

- `mode`：若出现即存入 `conn.client_listen_mode`（默认 `auto`，`core/connection.py:118`）。`manual` 是唯一被代码分支识别的值：VAD 直接返回 True、不触发打断、音频全量缓存（`core/providers/vad/silero.py:56-58`、`core/providers/asr/base.py:62-66`、`core/handle/receiveAudioHandle.py:29,89`）。`realtime` 未见服务端专门分支，等同自动模式的 VAD 流程。
- `state=start`：重置 VAD/ASR 状态（`listenMessageHandler.py:35-37`、`core/connection.py:1707-1722`）。
- `state=stop`：置 `client_voice_stop`；流式 ASR 发结束请求，非流式则对缓存 PCM 调 `handle_voice_stop`（`:38-54`）。
- `state=detect`：重置音频状态；若有 `text`：`[device_call]` 前缀进入来电直读 TTS 分支（`:65-94`）；否则做唤醒词判定（`wakeup_words` 配置 + `enable_greeting`），最终 `startToChat`（`:96-115`）。
- `state` 为必填：代码直接下标访问 `msg_json["state"]`，缺失会抛异常并被连接层捕获断开（`core/handle/textMessageProcessor.py:41-44` 只捕获 JSON 解析错误）。

### 4.3 iot

- `descriptors[]` 每项：`name`、`description`、`properties{prop:{description,type}}`、`methods{method:{description,parameters{param:{description,type}}}}`；`properties` 可省略，由 methods 的参数反推；两者都无则跳过（`core/providers/tools/device_iot/iot_handler.py:15-65`、`iot_descriptor.py:12-46`）。`type=number` 初值 0，`boolean` 初值 false，其余空串（`iot_descriptor.py:24-29`）。
- `states[]` 每项：`{"name": 设备名, "state": {属性: 值}}`，值类型必须与 descriptor 声明一致，否则报错跳过（`iot_handler.py:68-87`）。
- 服务端下行命令：`{"type":"iot","commands":[{"name","method","parameters"?}]}`（`core/providers/tools/device_iot/iot_executor.py:111-136`）。

### 4.4 mcp（设备端 MCP）

外层固定 `{"type":"mcp","payload":<JSON-RPC>}`；客户端未在 hello 声明 `features.mcp` 时服务端拒发（`core/providers/tools/device_mcp/mcp_handler.py:18-34`）。

服务端下行：

```json
{"jsonrpc":"2.0","id":1,"method":"initialize","params":{
  "protocolVersion":"2024-11-05",
  "capabilities":{"roots":{"listChanged":true},"sampling":{},"vision":{"url":"…","token":"…"}},
  "clientInfo":{"name":"XiaozhiClient","version":"1.0.0"}}}
{"jsonrpc":"2.0","id":2,"method":"tools/list"}
{"jsonrpc":"2.0","id":3,"method":"tools/call","params":{"name":"原始工具名","arguments":{…}}}
```

（`mcp_handler.py:148-191`；tools/call 的 id 从 3 开始自增，`mcp_client.py:20-24,70-74`；`tools/list` 分页固定复用 id=2 并带 `params.cursor`，`mcp_handler.py:194-203`；工具调用超时默认 30s，`:206-212, 287-313`。manager-api 侧的同一协议常量见 `manager-api/…/agent/Enums/XiaoZhiMcpJsonRpcJson.java:23`。）

客户端上行返回：`payload` 含 `result` 且 `id` 命中在途调用 → 完成 Future；`id=1` → 读 `serverInfo{name,version}`；`id=2` → 读 `result.tools[]`（`name`,`description`,`inputSchema`）及 `nextCursor` 继续分页；含 `error` → 以 `MCP错误` 拒绝 Future；含 `method` 仅记日志（`mcp_handler.py:33-146`）。客户端初始化响应示例见 digital-human（`websocket.js:349-377`，`serverInfo.version=2.1.0`）。

### 4.5 server 与 ping

- `server`：仅 `read_config_from_api=true` 时处理；`content.secret` 必须等于 `manager-api.secret`，否则回 `{"type":"server","status":"error","message":"服务器密钥验证失败"}`；`action=update_config` 调 `WebSocketServer.update_config()` 并回 status success/error；`action=restart` 直接重启进程（`core/handle/textHandler/serverMessageHandler.py:18-91`、`core/connection.py:558-604`）。
- `ping`：`enable_websocket_ping` 默认 false，关闭时忽略；开启时刷新活动时间并回 `{"type":"pong","timestamp":"YYYY-mm-dd HH:MM:SS"}`（`core/handle/textHandler/pingMessageHandler.py:18-45`、`config.yaml:74-75`）。协议说明见 `docs/websocket-ping-guide.md:1-52`。

---

## 5. 二进制音频帧

### 5.1 结论（重要）

**本仓库服务端没有实现 v1/v2/v3 帧头解析，也没有任何协议版本分支。** 全仓检索 `protocol version`、`0b0001`、`0x` 等仅命中豆包 ASR/火山 TTS 的供应商私有二进制协议（`core/providers/asr/doubao.py:110-112`、`core/providers/tts/huoshan_double_stream.py:20-40`），与设备音频帧无关。README 把设备侧协议指向外部飞书文档（`main/README.md:429-430`），仓库内无对应的字节布局定义。因此 v1/v2/v3 的 `version/type/reserved/timestamp/payload_size` 布局**无法从本仓代码得到验证**；本仓实际只存在以下两种形态：

1. **普通 WebSocket（非网关）**：上下行均为**裸 Opus 包**，没有帧头。
2. **MQTT 网关路径（`?from=mqtt_gateway`）**：使用自定义 16 字节头。

### 5.2 普通 WS 上行解析

`_route_message` 收到 `bytes` 后：若 VAD/ASR 未就绪直接丢弃；否则把**整个字节串**交给 `_decode_opus_packet`，按 `opuslib_next.Decoder(16000, 1)`、每包 960 样本解码，PCM 入 `asr_audio_queue`（`core/connection.py:348-383, 532-556`）。代码不读任何头部字段，不校验长度/版本/时间戳。digital-human 客户端也是直接 `websocket.send(opusData.buffer)`，无头（`main/digital-human/js/core/audio/recorder.js:162-176`）。

由此推论：若固件按 v1/v2/v3 在 Opus 前加了 4 字节头，本服务会把这 4 字节当作 Opus 负载解码，通常解码失败并被静默丢弃（`core/connection.py:549-551`）。这也是 Rust 实现必须对齐的关键差异。

### 5.3 普通 WS 下行

逐包 `await conn.websocket.send(opus_packet)`，无任何头（`core/handle/sendAudioHandle.py:273-275`）。TTS 侧 Opus 为 60ms/帧、采样率取 `conn.sample_rate`（`core/providers/tts/base.py:308-312`、`core/handle/sendAudioHandle.py:15`）。

### 5.4 MQTT 网关 16 字节头

上行（服务端解析，`core/connection.py:375, 385-415`）：

- 判定条件 `len(message) >= 16`，否则退回裸 Opus 解析（`:375-383`）。
- 只读 `timestamp = int.from_bytes(message[8:12], "big")`，音频从 `message[16:]` 开始且**到结尾**（`:397-399`）。
- `[0:8]` 与 `[12:16]` **完全不读**：不校验 version/type/reserved，不使用 `[2:4]` payload_size，也不按 `[12:16]` 截断 Opus。
- `timestamp > 0 && client_aec` 时先做服务端 AEC（`:405-407`），AEC 参考帧缓存以 timestamp 为键。

下行（服务端构造，`core/handle/sendAudioHandle.py:82-114`）：

| 偏移 | 长度 | 含义 | 代码 |
|---|---|---|---|
| 0 | 1 | `type=1` | `header[0]=1` |
| 1 | 1 | 保留，恒 0 | 未赋值 |
| 2:4 | 2 | payload 长度（Opus 字节数，大端） | `header[2:4]` |
| 4:8 | 4 | sequence（每包 +1，大端） | `header[4:8]` |
| 8:12 | 4 | timestamp（`int(time.time()*1000) % 2**32`，大端） | `header[8:12]` |
| 12:16 | 4 | Opus 长度（与 2:4 同值，大端） | `header[12:16]` |
| 16: | n | Opus 负载 | 拼接发送 |

`_do_send_audio` 仅在 `conn_from_mqtt_gateway` 时走此路径，否则裸发（`sendAudioHandle.py:261-279`）。

---

## 6. 服务端下行文本消息

所有下行文本均为 JSON 文本帧；音频为二进制帧，两者分通道。

| type | 结构 | 发送时机（file:line） |
|---|---|---|
| `hello` | `{type,version,transport,audio_params{...},session_id}` | 收到客户端 hello 立即发送（`core/handle/helloHandle.py:48-67`） |
| `stt` | `{type:"stt",text,session_id}` | ASR 出文本后、LLM 前；`text` 仅去除首尾标点/emoji；若输入是含 `speaker/content` 的 JSON 则取 `content` 显示（`core/handle/sendAudioHandle.py:318-347`）。工具调用时也复用 `stt` 发送 `"% {函数名}"`（`:349-356`、`core/providers/tools/unified_tool_handler.py:173`） |
| `tts start` | `{type:"tts",state:"start",session_id}` | 紧随 `stt` 之后（`sendAudioHandle.py:344`），唤醒词缓存播放时也单独发（`helloHandle.py:98`） |
| `tts sentence_start` | `{type:"tts",state:"sentence_start",session_id,text}` | 每个 TTS 句子首包前；`text` 非空才发，并经 `check_emoji` 去 emoji；流控队列中延迟发送（`sendAudioHandle.py:28-43,282-285`） |
| `tts stop` | `{type:"tts",state:"stop",session_id}` | 非通话状态下最后一句（`SentenceType.LAST`）发完音频后；`stop` 会等待音频队列播完、可选发结束提示音（`sendAudioHandle.py:50-53,291-315`）；abort 时也直接发（`abortHandle.py:16-18`） |
| `llm` | `{type:"llm",text:"🙂",emotion:"happy",session_id}` | 一轮 LLM 回复中首个非空 content 时发一次；`text` 从回复首个 emoji 命中 `EMOJI_MAP` 取得，默认 `🙂/happy`；受 `features.emoji`（默认 true）控制（`core/connection.py:1216-1223`、`core/utils/textUtils.py:8-30,84-106`） |
| `iot` | `{type:"iot",commands:[{name,method,parameters?}]}` | LLM 决定控制 IoT 设备时（`core/providers/tools/device_iot/iot_executor.py:111-136`） |
| `mcp` | `{type:"mcp",payload:<JSON-RPC>}` | initialize/tools/list/tools/call（`mcp_handler.py:18-34,148-203`） |
| `pong` | `{type:"pong",timestamp}` | 仅心跳开启时回应 ping（`pingMessageHandler.py:32-42`） |
| `server` | `{type:"server",status,message,content{action}}` | update_config/restart 的结果（`serverMessageHandler.py:26-89`、`core/connection.py:565-604`） |

**`sentence_end` 服务端从不发送**：全仓服务端代码无该分支，只有客户端解析（`main/digital-human/js/core/network/websocket.js:197-200`）。Rust 服务端不应假设会收到它；客户端侧则应容忍缺失。

---

## 7. MQTT + UDP 网关协议要点

部署文档见 `docs/mqtt-gateway-integration.md`。要点：

1. 网关作为 WS 客户端连 `ws://<server>:8000/xiaozhi/v1/?from=mqtt_gateway`（`:14,19`），服务端据此打 `conn_from_mqtt_gateway` 标记（`core/connection.py:226-230`）。
2. OTA 打开 MQTT 后，`mqtt.endpoint` 为网关 MQTT 端口（1883）、`publish_topic=device-server`、`subscribe_topic=devices/p2p/{mac}`（`:272-279`）；UDP 端口 8884、管理 API 8007 在网关侧（`:24-28,76-78`）。服务端 `config.yaml:38-43` 中 `udp_gateway` 仅占位，Python 代码不消费。
3. 网关配置 `chat_servers` 指向上述 WS URL，`max_mqtt_payload_size` 默认 8192（`:52-71`）。
4. 网关链路下，WS 上的音频改用 5.4 节 16 字节头；文本消息（hello/listen/abort/mcp 等）格式不变。
5. 服务端下发 MQTT 凭据的签名规则见 2.1：`Base64(HMAC-SHA-256(mqtt_signature_key, client_id|username))`；网关以同 key 验密（文档 `:78-93`）。
6. 附带能力：manager-api 通过 `server.mqtt_manager_api` 调网关 HTTP API 查询在线状态/工具（`DeviceServiceImpl.java:159-189, 729-826`），与设备协议无直接关系。注意 manager-api 查询工具时构造的 JSON-RPC 为 `{"jsonrpc":"2.0","id":2,"method":"tools/list","params":{…}}`，外层同样包 `{"type":"mcp","payload":…}`（`DeviceServiceImpl.java:769-783`）。

---

## 8. 可选能力的协议字段

### 8.1 视觉（vision）

- 端点 `/mcp/vision/explain`（GET 诊断文本 / POST 分析），地址由 `server.vision_explain` 决定，占位符时回退 `http://{local_ip}:{http_port}/mcp/vision/explain`（`core/utils/util.py:602-617`、`core/http_server.py:66-76`）。
- 认证：`Authorization: Bearer <JWT>`（1.6 节），`Device-Id` 必须与 token 内设备一致（`core/api/vision_handler.py:47-67`）。
- 请求：`multipart/form-data`，字段顺序固定为 `question`（文本）然后 `file`（图片）；大小上限 5MB；校验图片魔数（`core/api/vision_handler.py:16-17, 68-108`）。
- 响应形态：成功固定三键 `success`（布尔）、`action`（取 `Action.RESPONSE.name`，即 `"RESPONSE"`）、`response`（模型文本）（`core/api/vision_handler.py:132-144`）；失败两键 `success=false`、`message`（`:26-28`）；鉴权失败返回 HTTP 401（`:51-61`）。
- VLLM 模块未配置或实例化失败时抛 `ValueError`，仍以 200 + 失败体返回（`core/api/vision_handler.py:114-116, 142-149`）。调用方必须检查 `success`，不能只看 HTTP 状态码。
- MCP `initialize` 的 `capabilities.vision{url,token}` 即由此下发（`mcp_handler.py:148-178`）；视觉模型调用失败不改变 WS 协议。

### 8.2 唤醒词

- 协议载体：`listen` 的 `state=detect` + `text`（设备本地唤醒后上报识别文本），或 ASR 文本命中 `wakeup_words` 配置（`config.yaml:107-112`、`core/handle/helloHandle.py:76-134`）。
- `enable_wakeup_words_response_cache=true` 时命中唤醒词直接播放缓存回复（先 `tts start`，再音频，最后 `tts stop`），不进入 LLM（`helloHandle.py:90-134,137-144`）。
- `enable_greeting=false` 时唤醒词只回 `stt` + `tts stop`，不答复（`listenMessageHandler.py:99-105`）。
- 无独立唤醒词二进制/文本消息；唤醒词本身不出现在协议 JSON 中。

### 8.3 声纹

- 配置：`voiceprint{url,speakers,similarity_threshold}`，由 manager-api `buildVoiceprintConfig` 下发（`manager-api/…/ConfigServiceImpl.java:339-387`），单模块可在配置中直接写。
- 服务端对 WAV 走 HTTP multipart：`speaker_ids` + `file`，读回 `speaker_id`/`score`（`core/utils/voiceprint_provider.py:171-231`）。
- 对设备协议的影响仅是**文本内容**：识别到的说话人会被包装进 `{"speaker":"名字","content":"识别文本"}` 再进入对话；`stt` 下行仅显示 `content` 并记录 speaker（`core/providers/asr/base.py:124-190`、`core/handle/sendAudioHandle.py:325-339`）。协议 JSON 无新增字段。

---

## 9. Rust 实现的协议一致性检查清单

- [ ] 1. WS 握手：存在 `device-id` 头或查询参数才建立连接，否则返回 `"端口正常，如需测试连接，请启动digital-human测试"` 并关闭。
- [ ] 2. 认证开启时：白名单内设备直接放行；白名单外必须接受 `Authorization: Bearer <sig>.<ts>`，按 `HMAC-SHA-256(auth_key, client_id|device_id|ts)` 做 Base64URL 去填充比较，并校验 30 天过期；失败先发 `"认证失败"` 再关闭。
- [ ] 3. 不对 WS 路径做路由限制；仅当路径以 `?from=mqtt_gateway` 结尾时切换网关音频模式。
- [ ] 4. 收到 `hello` 必须回 server hello，且必须带 `session_id`（uuid4）；`type=hello`、`version=1`、`transport=websocket`。
- [ ] 5. 客户端 hello 带 `audio_params` 时必须整体回显到 server hello；`format` 存入连接级音频格式，`features.mcp/aec/emoji` 生效（emoji 缺省 true）。
- [ ] 6. `features.mcp=true` 时，hello 之后必须发 `mcp initialize(id=1)` 和 `mcp tools/list(id=2)`；未声明 mcp 不得发送任何 mcp 报文。
- [ ] 7. `listen.state` 必须支持 `start`（重置音频状态）、`stop`（触发 ASR 收尾）、`detect`（有 text 则走文本对话）；`mode` 至少正确识别 `manual` 并据此禁用打断/全量缓存。
- [ ] 8. `abort` 不需要读取 `reason`；行为是清队列 + 下发 `tts stop`。
- [x] 9. 下行 `stt` 必须在 `tts start` 之前；`stt.text` 去除首尾标点与 emoji，含 speaker JSON 时只取 `content`。
  - 口径（上游 `core/utils/textUtils.py:31-83`、`core/handle/sendAudioHandle.py:318-347`）：先按 `trim` 后 `{…}` 形状解析 speaker JSON，仅当 `content` 为字符串时取用（否则回退原文）；再剥除**首尾**空白、白名单标点、emoji，正文内部不动。
  - 标点白名单（不得擅自扩大）：`，,。.！!“”"：:-－、[]【】`；`？`/`；`/`…`/`「」` 不在其中，故 `。！？` 清洗结果为 `？`。
  - emoji 码点区间：`1F600-1F64F / 1F300-1F5FF / 1F680-1F6FF / 1F900-1F9FF / 1FA70-1FAFF / 2600-26FF / 2700-27BF`。
  - 清洗后为空（纯标点/空白/emoji）→ **不下发 `stt`，整轮跳过**并 `debug!`（相对上游“发空串”的显式偏差，避免设备上屏空白与空轮次）。
  - 测试：`xz_server::text::tests::*`、`xz_server::session::tests::stt_text_strips_leading_emoji_and_trailing_punctuation`、`xz_server::session::tests::speaker_json_content_is_the_only_displayed_text`、`xz_server::session::tests::punctuation_only_asr_skips_turn_without_stt_or_tts`。
- [x] 10. `tts` 四种 state：`start`、`sentence_start`（带 text，且必须先去 emoji）、`stop`；`sentence_end` 不得由服务端发送（与参考实现保持一致或明确标注偏差）。
  - 口径结论：`sentence_start.text` 删除**全部** emoji 与 `\n`（等价上游 `textUtils.check_emoji`，见 `sendAudioHandle.py::send_tts_message`），不额外剥除标点；TTS 合成仍使用原句，仅下行展示字段被清洗。
  - `sentence_end` 继续不下发（与上游一致）。测试：`xz_server::session::tests::sentence_start_text_strips_all_emoji`、`xz_server::text::tests::strip_emoji_removes_all_emoji_and_newlines`。
- [ ] 11. `llm` 情绪报文每轮最多一次，字段为 `type/text/emotion/session_id`，`text` 为 emoji（默认 `🙂`），`emotion` 为英文名（默认 `happy`）。
- [ ] 12. IoT：接受 `descriptors`（name/description/properties/methods）与 `states`（name/state），状态值类型必须校验；下行命令为 `{"type":"iot","commands":[{"name","method","parameters"?}]}`。
- [ ] 13. MCP：`payload` 为 JSON-RPC 2.0；`initialize` 声明 `protocolVersion=2024-11-05`；tools/call 的 id 从 3 起自增；`tools/list` 分页复用 id=2 并带 `cursor`；`error` 必须能拒绝在途调用。
- [ ] 14. `ping` 仅在 `enable_websocket_ping=true` 时回 `pong`（`timestamp` 为本地时间字符串）；默认关闭时静默忽略。
- [ ] 15. 普通 WS 上下行音频必须按**裸 Opus** 处理，不得假设 4 字节 v1/v2/v3 头存在；上行解码固定 16kHz/单声道/每包 960 样本，下行编码 60ms/帧、采样率取连接级配置（默认 24kHz）。
- [ ] 16. MQTT 网关模式：上行按 16 字节头偏移 8:12 读大端 timestamp、偏移 16 起为 Opus 且不按长度字段截断；下行按 `[0]=1, [2:4]=长度, [4:8]=sequence, [8:12]=timestamp(ms%2^32), [12:16]=Opus长度` 构造。
- [ ] 17. OTA（单模块）：POST 必须要求 `Device-Id` 与 `Client-Id`，响应含 `server_time{timestamp,timezone_offset}` 与 `firmware{version,url}`，并按 `server.mqtt_gateway` 二选一下发 `mqtt{endpoint,client_id,username,password,publish_topic,subscribe_topic}` 或 `websocket{url,token}`。
- [ ] 18. OTA（MQTT）：`client_id = GID_{model}@@@mac@@@mac`（`:`→`_`，model 缺省 default），`username=Base64(JSON({"ip":"unknown"}))`，`password=Base64(HMAC-SHA-256(mqtt_signature_key, client_id|username))`，`publish_topic=device-server`，`subscribe_topic=devices/p2p/{mac}`。
- [ ] 19. OTA token：认证关闭时 `websocket.token` 为空；认证开启且配置白名单时，仅白名单外设备生成 token；token 形如 `HMAC-SHA-256(auth_key, client_id|device_id|ts)` 的 Base64URL 去填充 + `.ts`。
- [ ] 20. 未知文本消息不得导致连接异常关闭；非 JSON 文本按参考实现原样回传（或显式记录为可接受偏差）。

---

## 10. 已知差异与实现风险（供 Rust 侧对齐时决策）

1. **v1/v2/v3 帧头在本仓不存在**：服务端无法解析固件 4 字节头，Rust 若要对接 ESP32 固件，应新增解析而非“照抄服务端”。
2. **`sentence_end` 只有客户端消费**：Rust 作为服务端可不发；若作为中间层需兼容客户端，也不应依赖其出现。
3. **`abort.reason` 被丢弃**：设备侧携带的 `wake_word_detected` 等语义在本仓无落点。
4. **采样率回显与编码器解耦**：server hello 回显客户端 `audio_params`，但 `conn.sample_rate` 用配置值 24000；若客户端上报 16000，服务端下发仍按 24000 编码（`core/connection.py:245-247`、`core/providers/tts/base.py:308-312`）。
5. **OTA 单模块 vs 全模块字段不完全一致**：单模块无 `activation`/`timeZone`/`error` 字段，且 mqtt 与 websocket 互斥；全模块两者可并存。
