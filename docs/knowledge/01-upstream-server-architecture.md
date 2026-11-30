# 上游服务端架构知识（xiaozhi-esp32-server）

> 基于浅克隆 `242a701984e9bfcaeabdd5682a008c28b22808de`（2026-11-25），版本号 `0.9.8`（`main/manager-api/src/main/java/xiaozhi/common/constant/Constant.java:327`），MIT 许可。

## 0. 总览

上游是"Python 实时语音引擎 + Java 管理后台 + Vue/uni-app 前端 + 数字人测试页"的四件套：`xiaozhi-server` 用 WebSocket 承接 ESP32 设备，完成 VAD/ASR/LLM/TTS/工具调用全链路，并通过 HTTP 从 `manager-api` 拉取配置、上报聊天记录；`manager-api` 以 MySQL/Redis 存储智能体、设备、模型与系统参数，同时承担全模块部署时的 OTA 与设备绑定；前端只做管理界面，`digital-human` 仅是本地联调页。重构时真正要对齐的是"设备侧协议 + manager-api 侧接口"，而不是内部 Python 类结构。

## 1. 顶层布局与体量

统计口径：`find` 排除 node_modules/.git/dist/build/target，`wc -l` 求和。

| 目录 | 技术栈 | 文件数 | LOC | 职责 |
|---|---|---|---|---|
| `main/xiaozhi-server` | Python 3.10 + asyncio/websockets/aiohttp | 209 个 .py（含测试）；全仓 248 文件 | 31,784（core 22,154 / plugins_func 2,488 / tests 3,245 / performance_tester 2,379） | 核心实时引擎：WS 8000、HTTP 8003 |
| `main/manager-api` | Java 21 + Spring Boot 3 + Shiro + MyBatis-Plus + Redis/MySQL/Liquibase | 343 个 .java（main 316，31,803 LOC；test 27，5,266 LOC） | 37,069 | 管理后台 REST API，兼全模块 OTA/绑定 |
| `main/manager-web` | Vue 2.6 + Element UI + Vuex + vue-i18n，vue-cli 8001 代理 8002 | 101 个 .vue/.js/.ts（src 93） | 44,161 | 智控台 Web，23 个路由（`main/manager-web/src/router/index.js:8-169`） |
| `main/manager-mobile` | uni-app 3 + Vue 3（DCloud） | 80 个 .vue/.js/.ts | 21,841 | 移动版智控台，23 个页面 |
| `main/digital-human` | 原生 JS + Live2D/Pixi + Python 唤醒词运行时 | 38 个 py/js/ts/vue | 49,897（其中 vendored `pixi.js` 1.79MB、`libopus.js` 844KB 等占大头；一方代码 7,314，Python 1,291） | 本地数字人测试页，HTTP/WS 8006（`main/digital-human/wakeword_runtime/runtime/http_server.py:17,28,32`） |

部署：单模块 `docker-compose.yml` 只起 server（8000/8003）；全模块 `docker-compose_all.yml` 加 mysql、redis、web（8002）。`Dockerfile-server` 直接 `python app.py`。

### 1.1 manager-api 模块划分（按 Java 文件数）

`agent` 83（智能体、模板、音色、声纹、MCP 接入点、聊天历史/标题/总结、快照）、`sys` 46（系统参数、字典、服务端管理、管理员）、`device` 28（设备 CRUD、绑定/激活、通讯录、OTA/OTA 固件管理）、`security` 25（Shiro、OAuth2、登录、服务密钥过滤器）、`knowledge` 25（知识库与文件）、`model` 16（模型提供者与模型配置）、`correctword` 10（替换词文件）、`voiceclone` 8、`timbre` 8、`config` 6（server 配置下发）。公共层 `common/utils`、`common/redis`、`common/exception`、`common/validator` 等。数据库迁移用 Liquibase（`src/main/resources/db/changelog`），持久化 MyBatis-Plus，缓存 Redis。

### 1.2 前端职责边界

`manager-web` 23 个视图覆盖角色配置、声纹、设备管理、模型配置、参数管理、知识库、服务端管理（含 update_config/restart 按钮）、OTA 管理、音色/音色克隆、字典、提供者、智能体模板、特性管理、替换词、通讯录（`src/router/index.js:8-169`）。`manager-mobile` 为 uni-app 同功能移动端（23 页，`src/pages` + `src/pages-sub`）。两者都只消费 manager-api，不直连 xiaozhi-server。

## 2. xiaozhi-server 启动流程（app.py）

1. `check_ffmpeg_installed()`（`app.py:48`，实现于 `core/utils/util.py:213`）；`load_config()`（`app.py:49`）。
2. auth_key 三级回退：`server.auth_key` → `manager-api.secret` → `uuid4().hex`（`app.py:54-63`）。该 key 同时用于 WS token 校验与视觉接口 JWT。
3. 起 `monitor_stdin` 消费回车（`app.py:66`）；`preheat_wakeup_audio_cache()` 预热唤醒词语音 Opus 缓存（`app.py:69`，实现 `core/handle/helloHandle.py:190-209`）。
4. 全局 GC 管理器 300s 一次，`gc.collect()` 放到线程池（`app.py:72-73`，`core/utils/gc_manager.py:15-30,83-96`）。
5. `WebSocketServer(config)`（8000，`app.py:76-77`）+ `SimpleHttpServer(config)`（http_port 默认 8003，`app.py:79-80`）；打印 OTA/视觉/WS 地址。MCP 接入点 URL 校验后把 `/mcp/` 替换为 `/call/`（`app.py:95-105`）。
6. `wait_for_exit()` 阻塞（Unix 用 signal handler，`app.py:28-31`）；退出时停 GC、cancel 三个任务并 3s 超时等待（`app.py:133-148`）。

`SimpleHttpServer`（`core/http_server.py:10-92`）：仅在 `read_config_from_api=false`（单模块）时注册 `/xiaozhi/ota/` GET/POST/OPTIONS 与 `/xiaozhi/ota/download/{filename}`（`:45-64`）；`/mcp/vision/explain` GET/POST/OPTIONS 始终注册（`:66-76`）。`WebSocketServer.start` 用 `websockets.serve(..., ping_interval=None)`（`core/websocket_server.py:76-83`）；非 Upgrade 的普通 HTTP 请求回 `"Server is running\n"`（`:150-157`）；先认证后建连（`:210-231`）。

### 2.1 单轮语音的端到端时序

1. 设备带 `device-id/client-id/authorization` 连 `ws://host:8000/xiaozhi/v1/`；`WebSocketServer._handle_connection` 先补 query 参数再 `_handle_auth`（`websocket_server.py:85-119`），失败直接发 `"认证失败"` 并关闭（`:116-119`）。
2. `ConnectionHandler.handle_connection` 起超时/AEC 任务，`_background_initialize` 先拉 `agent-models` 私有配置，再线程池初始化组件（`connection.py:250,790-798`）；设备未绑定则 `need_bind=True`，后续消息被丢弃并周期性播绑定提示（`:337-364`）。
3. 设备发 `hello`，server 回 welcome，并在 `features.mcp` 时主动发 `initialize` 与 `tools/list`（`helloHandle.py:48-73`）。设备回 `mcp` 消息后工具注册进 `ToolManager` 并刷新缓存（`device_mcp/mcp_handler.py:117-128`）。
4. 设备发 `listen start` 清音频态，随后持续上行 Opus（60ms/包）；server 入口解码为 PCM 入队（`connection.py:368-383`），由 `asr_text_priority_thread` 串行取出并 `run_coroutine_threadsafe(handleAudioMessage)`（`asr/base.py:44-59`）。
5. `handleAudioMessage` 跑 VAD，若服务端 AEC 且检测到人声而设备正在播放则打断（`receiveAudioHandle.py:17-34`）；自动模式下 VAD 判停后 `receive_audio` 触发 `handle_voice_stop`（`asr/base.py:62-82`）。
6. `handle_voice_stop` 并发 ASR 与声纹，拼出 `{"speaker","content"}` 或纯文本，`enqueue_asr_report` 后 `startToChat`（`asr/base.py:85-177`）。
7. `startToChat` 做绑定/字数/打断检查，`handle_user_intent` 处理退出词、唤醒词与意图；未命中则发 `stt`，线程池跑 `chat`（`receiveAudioHandle.py:43-105`）。
8. `chat` 查记忆、拼 prompt（含时间/位置/天气/动态上下文/说话人）、调 LLM 流式；文本增量入 TTS 队列，工具调用走 `handle_llm_function_call` 并按 `Action` 分派（`connection.py:1057-1520`）。
9. TTS 线程切句、合成、编码 Opus，`sendAudioMessage` 按 FIRST/MIDDLE/LAST 发 `sentence_start`/音频/`stop`；音频经 `AudioRateController` 以 60ms 节奏下发（`sendAudioHandle.py:19-53,117-279`）。
10. 连接结束或空闲超时（默认 120s + 60s 二道，`receiveAudioHandle.py:108-133`、`connection.py:184-187`）→ `_save_and_close` 生成标题、保存记忆、释放资源（`:278-336,1558-1676`）；聊天记录由独立上报线程逐条 POST 到 manager-api（`:1520-1553`，`reportHandle.py:25-56`）。

**SimpleHttpServer**（`core/http_server.py:10-92`）：仅在 `read_config_from_api=false`（单模块）时注册 `/xiaozhi/ota/` GET/POST/OPTIONS 与 `/xiaozhi/ota/download/{filename}`（`:45-64`）；`/mcp/vision/explain` GET/POST/OPTIONS 始终注册（`:66-76`）。`WebSocketServer.start` 用 `websockets.serve(..., ping_interval=None)`（`core/websocket_server.py:76-83`）；非 Upgrade 的普通 HTTP 请求回 `"Server is running\n"`（`:150-157`）；先认证后建连（`:210-231`）。

## 3. 核心模块

### 3.1 core/connection.py（1,867 行，单连接全部状态）

- 构造（`:80-201`）：每连接 deepcopy 配置、独立 `session_id`、线程池（5 线程）、上报队列、VAD/ASR/TTS/memory/intent 引用、AEC/声纹/通话状态；`timeout_seconds = close_connection_no_voice_time + 60`（`:184-187`）。
- 生命周期：`handle_connection`（`:203-276`）取 header/IP、识别 `?from=mqtt_gateway`（`:227-230`）、起超时与 AEC 缓存清理任务、发欢迎语、后台初始化，随后 `async for` 逐条 `_route_message`；`finally` 走 `_save_and_close`（`:278-336`）——`chat_history_conf != 0` 时开守护线程调 `/agent/chat-title/...`，有 memory 时开线程 `save_memory`，然后 `close`。
- 消息路由 `_route_message`（`:348-383`）：先等 `bind_completed_event`（1s 超时即丢弃并播绑定提示）；`need_bind` 直接丢弃；`str` → `handleTextMessage`；`bytes` → 无 vad/asr 直接 return，MQTT 网关包（≥16 字节）走 `_process_mqtt_audio_message`（`:385-415`，解析 timestamp，可选 AEC），否则入口处 `_decode_opus_packet` 一次，PCM 入 `asr_audio_queue`。
- Opus 解码（`:532-551`）：`opuslib_next.Decoder(16000, 1)`，每包解 960 样本（60ms）。
- AEC（`:417-530`）：仅 MQTT 网关路径且 `timestamp>0 && client_aec`；对数功率谱匹配参考帧 + 频谱减法 + 高置信度衰减，失败回退原帧。AEC 参考缓存来自发送侧 `sendAudioHandle.py:82-114`。
- 组件初始化：`_background_initialize`（`:790-959`）先异步取私有配置（`_initialize_private_config_async`），把 VAD/ASR/TTS/LLM/VLLM/Memory/Intent/plugins/prompt/voiceprint/summaryMemory/device_max_output_size/chat_history_conf/mcp_endpoint/mcp_forward_speaker/context_providers/correct_words 逐项覆盖，再在线程池跑 `initialize_modules`；`_initialize_components`（`:606-657`）补 TTS（未配置时 `DefaultTTS`，`:746-755`）、提示词增强、记忆、意图、上报线程、工具 few-shot。
- 对话主循环 `chat`（`:1057-1520`）：depth=0 新建 sentence_id 并向 TTS 队列投 FIRST；最多 5 层工具递归（`:1082-1096`）；function_call 模式注入 `DIRECT_ANSWER_TOOL`（`:60-76,1109-1110`，防小模型误调工具）；流式 content 直送 TTS，首个 emoji 发 `llm` 消息（`:1215-1222`，`core/utils/textUtils.py:84-108`）；工具结果由 `_handle_function_result`（`:1412-1520`）按 `Action.RESPONSE/REQLLM/RECORD` 分派。
- 资源释放 `close`（`:1558-1676`）：VAD 连接资源、opus 解码器、超时/AEC 任务、工具清理、stop_event、队列、WS、TTS/ASR close、线程池。

### 3.2 core/handle 文本消息处理

`textHandle.py:11-19` 持全局 `TextMessageHandlerRegistry` 与 `TextMessageProcessor`；processor 解析 JSON，按 `type` 取 handler，未知类型报错；整数原样回声；非 JSON 原样回发（`textMessageProcessor.py:17-44`）。注册 7 类（`textMessageHandlerRegistry.py:22-35`，枚举 `textMessageType.py:4-11`）：

| type | 实现 | 行为 |
|---|---|---|
| `hello` | `textHandler/helloMessageHandler.py:17-18` → `helloHandle.py:48-73` | 记录 audio_params/features；回 welcome；`features.mcp` 建 MCPClient 并发 initialize + tools/list；`features.aec` 开服务端 AEC |
| `abort` | `abortHandle.py:9-20` | 置 `client_abort`、清队列、发 `tts stop`、清 speaking 状态 |
| `listen` | `listenMessageHandler.py:29-116` | `mode` 更新；`start` 重置音频态；`stop` 流式 ASR 发停止请求/非流式触发识别；`detect` 处理 `[device_call]`、唤醒词（`enable_greeting`）、纯文本直入 `startToChat` |
| `iot` | `iotMessageHandler.py:18-22` | `descriptors` / `states` 异步注册工具与回填状态 |
| `mcp` | `mcpMessageHandler.py:18-21` | `payload` 交 device_mcp `handle_mcp_message` |
| `server` | `serverMessageHandler.py:18-91` | 校验 `content.secret == manager-api.secret`，`update_config` 调 `WebSocketServer.update_config`，`restart` 调 `handle_restart`（`connection.py:558-604`，subprocess 重启自身） |
| `ping` | `pingMessageHandler.py:18-45` | 仅 `enable_websocket_ping` 开启时回 `pong` |

### 3.3 音频与对话辅助 handler

- `receiveAudioHandle.py:17-34`：VAD 判定 → 刚唤醒 2s 忽略 → 服务端 AEC 实时打断 → 空闲检测 → `asr.receive_audio`。
- `startToChat`（`:43-105`）：解析 `{"speaker","content"}`（仅首轮保留 JSON 让模型称呼一次）、绑定/字数超限检查、manual 模式不打断、意图分析，未命中则发 `stt` 并 `executor.submit(chat)`。
- 空闲结束（`:108-133`）：`close_connection_no_voice_time` 默认 120s，播 `end_prompt` 后关闭。
- `sendAudioHandle.py`：`sendAudioMessage`（`:19-53`）按 FIRST/MIDDLE/LAST 发 `tts sentence_start/stop`；`sendAudio`（`:117-145`）+ `AudioRateController` 做 60ms/帧流控（`:148-279`）；`send_tts_message`/`send_stt_message`/`send_display_message`（`:282-356`）；MQTT 网关下加 16 字节头（`:82-114`）。
- `intentHandler.py:20-50`：退出词 → 唤醒词缓存回复 → function_call 模式跳过意图 → `intent_llm` 分析 → `process_intent_result`；工具超时 `tool_call_timeout` 默认 30s（`:170`）。
- `reportHandle.py`：`report`（`:25-56`）把 chat_type=1(PCM→wav)/2(Opus→wav)/3(工具) 上报 manager-api；`enqueue_tts_report`/`enqueue_tool_report`/`enqueue_asr_report`（`:160,188,227`）入每连接队列，由 `connection._report_worker`（`:1520-1553`）消费。

## 4. providers 体系

工厂统一按"配置名或 type 找同名模块文件"反射实例化：ASR `core/utils/asr.py:16-24`（`core/providers/asr/{type}.py`），TTS `core/utils/tts.py:33-41`，LLM `core/utils/llm.py:15-23`，VAD/intent/memory/vllm 同构（`modules_initialize.py:37-97`）。

**ASR**（`core/providers/asr/base.py:32`，14 个实现）
- 基类：`open_audio_channels` 起 `asr_text_priority_thread` 串行消费队列（`:37-59`）；`receive_audio` 手动模式缓存、自动模式 VAD 停止后拼 PCM（`:62-82`）；`handle_voice_stop` 并发跑 ASR 与声纹，结果可为 dict（FunASR content/language/emotion）或纯文本（`:85-182`）；`speech_to_text_wrapper` 负责落盘/临时文件/磁盘检查（`:275-327`）；抽象 `speech_to_text(opus_data, session_id, artifacts) -> (text, file_path)`（`:329-343`）。`InterfaceType`：STREAM/NON_STREAM/LOCAL（`asr/dto/dto.py:5-9`）。
- 代表差异：`fun_local.py:40-65` LOCAL，构造时 `funasr.AutoModel` 常驻并检查 ≥2G 内存；`doubao_stream.py:18-45` STREAM，常驻 `wss://openspeech.bytedance.com/api/v3/sauc/bigmodel_async`，流式上送；`aliyun.py:90-236` NON_STREAM，HTTP 一次性识别且 token 过期自动刷新（`:215-220`）。

**TTS**（`core/providers/tts/base.py:33`，18 个实现）
- 基类：构造处理 `output_dir`/`tts_timeout`/文本队列/音频队列/替换词正则（`:34-110`）；`to_tts_stream`（`:124`）/`to_tts`（`:194`）把文本切句并编码 Opus；抽象 `text_to_speak(text, output_file)`（`:261-263`）；`tts_one_sentence`（`:277-303`）按标点投递；`open_audio_channels` 起 TTS 与播放两个守护线程（`:305-324`）。`interface_type` 默认 NON_STREAM（`:35`），流式实现标 DUAL_STREAM（`aliyun_stream.py:100`、`huoshan_double_stream.py:145`、`xunfei_stream.py:73`、`alibl_stream.py:31`）或 SINGLE_STREAM（`index_stream.py:21`），LLM 文本可边生成边合成。
- 代表差异：`edge.py:8-70` 调 edge-tts 写 mp3；`aliyun_stream.py:89-...` WebSocket 双流 CosyVoice；`huoshan_double_stream.py:141-...` 火山双向流，带 `audio_params/additions/mix_speaker` 及音高换算。

**LLM**（`core/providers/llm/base.py:7`，9 个实现：openai/dify/coze/fastgpt/gemini/ollama/xinference/AliBL/homeassistant）
- 基类：抽象 `response(session_id, dialogue)` 生成器；`response_with_functions` 默认退化为 `(token, None)`（`:24-33`）。
- 代表差异：`openai/openai.py:132-178` 标准流式并过滤 `<think>`；`:179-213` 以 `(content, tool_calls)` 产出增量；`dify/dify.py:22-88` 只取最后一条 user，按 `chat-messages|workflows/run|completion-messages` 组装，维护 session→conversation_id 映射；`coze/coze.py:30-57` 走 Coze 流事件。

**VAD**（`vad/base.py:5-9`，仅 `is_vad(conn, data)`；`silero.py:12-...` 用 onnxruntime 维护每连接 state，manual 模式恒 True）。

**Memory**（`memory/base.py:8-27`：`save_memory(msgs, session_id)`、`query_memory(query)`、`init_memory(role_id, llm)`；5 实现：nomem、mem_report_only、mem_local_short、mem0ai、powermem。`mem_local_short` 写 `data/.memory.yaml` 并用专用/主 LLM 总结）。

**Intent**（`intent/base.py:9-33`：`set_llm`、`detect_intent(conn, dialogue_history, text)`；3 实现：nointent、intent_llm（`intent_llm.py:143-...`，md5(device+text) 缓存 10 分钟）、function_call（恒返回 `continue_chat`，`function_call.py:10-20`））。

**VLLM**（`vllm/base.py:8-11`，`response(question, base64_image)`；唯一实现在 `vllm/openai.py:42-68`，OpenAI 兼容 image_url）。

**Tools**（`core/providers/tools/`，5 类执行器 + 统一管理层）
- `base/tool_types.py:10-17`：`ToolType.SERVER_PLUGIN/SERVER_MCP/DEVICE_IOT/DEVICE_MCP/MCP_ENDPOINT`；`ToolDefinition`（name + OpenAI 描述 + type）；`base/tool_executor.py:9-26` 抽象 `execute/get_tools/has_tool`。
- `unified_tool_handler.py:19-52` 为每连接建 `ToolManager` 并注册 5 个执行器；`:57-79` 自动导入插件、初始化服务端 MCP/接入点/HomeAssistant；`get_functions`（`:120`）取缓存描述；`handle_llm_function_call`（`:139-185`）支持多调用合并，执行前发 `stt "% name"`。
- `unified_tool_manager.py:30-63` 汇总并缓存全部工具（重名告警），`execute_tool`（`:76-105`）按类型路由。
- device_iot：`iot_handler.py:15-65` 收 descriptors（缺 properties 时从 methods 反推）、`:68-87` 收 states；`iot_executor.py:17-133` 工具名 `get_<device>_<prop>` 取值、`set_*` 发 `{"type":"iot","commands":[...]}`（`:128-130`）。
- device_mcp：`mcp_client.py` 对端 MCP，工具名清洗 + 反查表（`:63-65`）；`mcp_handler.py:18-31` 发 `{"type":"mcp","payload":jsonrpc}`，`:33-...` 处理 result（id=1 初始化、id=2 tools/list 含 cursor 翻页、其余 call 结果 resolve Future），`call_mcp_tool` 默认 30s（`:206-212`）。
- mcp_endpoint：`connect_mcp_endpoint`（`mcp_endpoint_handler.py:15-43`）作为 WS 客户端连外部接入点，initialize/initialized/tools/list；`tools/call` 可附 `_meta.speakerId/speakerName`（`mcp_speaker.py:12-50`，受 `mcp_forward_speaker` 控制）。
- server_mcp：进程内拉起/连接外部 MCP，配置在 `data/.mcp_server_settings.json`（`mcp_manager.py:24-42`），支持 stdio/SSE/streamable-http（`server_mcp/mcp_client.py:177-238`）。
- server_plugins：`plugins_func/register.py:85-96` 装饰器注册（name+OpenAI 描述+`ToolType`）；`plugin_executor.py:25-59` 需要 conn 的同步插件放独立 8 线程池（`:15`），async 直接 await。内置 13 个插件文件、约 14 个函数：`change_role`、`call_device`、`play_music`、`get_lunar`、`get_weather`、`web_search`、`hass_get_state/hass_set_state`、`handle_exit_intent`、新闻 RAG 等；`Action` 语义见 `register.py:25-35`。

## 5. 配置体系

- 文件：`config.yaml`（1,190 行默认配置）+ `data/.config.yaml`（用户覆盖，必须存在，`config/settings.py:10-33` 由 `config/logger.py:52` 调用校验）；全模块部署时 `data/.config.yaml` 只放 `manager-api.url/secret`（样例 `config_from_api.yaml:20-25`）。
- 加载 `config/config_loader.py:26-52`：有缓存直接返回；若 `manager-api.url` 存在走 API（`:42-43` → `get_config_from_api_async` `:55-84`，本地 `server` 段与 auth_key 以本地为准）；否则 `merge_configs` 深合并（`:150-178`），再 `ensure_directories`（`:109-148`）。
- 选型：`selected_module.{VAD,ASR,LLM,VLLM,TTS,Memory,Intent}`（`config.yaml:239-257`，默认 SileroVAD/FunASR/ChatGLMLLM/ChatGLMVLLM/EdgeTTS/nomem/function_call）；每模块按名取子配置，`type` 缺省即用配置名（`modules_initialize.py:37-97`）。`initialize_modules` 按需建 6 类实例（`:9-98`），`initialize_tts` 注入 `tts_timeout`/`delete_audio`（`:101-115`），`initialize_asr`（`:118-131`）。
- 模块名 ↔ 实现：ASR 配置 `FunASR→fun_local`、`FunASRServer→fun_server`、`DoubaoASR→doubao`、`DoubaoStreamASR→doubao_stream`、`AliyunASR→aliyun`、`AliyunStreamASR→aliyun_stream`、`BaiduASR→baidu`、`OpenaiASR→openai`、`TencentASR→tencent`、`VoskASR→vosk`、`Qwen3ASRFlash→qwen3_asr_flash`、`XunfeiStreamASR→xunfei_stream`、`AliyunBLStreamASR→aliyunbl_stream`、`SherpaOnnxLocal→sherpa_onnx_local`；TTS 配置 `EdgeTTS→edge`、`DoubaoTTS→doubao`、`HuoshanDoubleStreamTTS→huoshan_double_stream`、`AliyunTTS→aliyun`、`AliyunStreamTTS→aliyun_stream`、`AliBLStreamTTS→alibl_stream`、`TencentTTS→tencent`、`OpenaiTTS→openai`、`SiliconflowTTS→siliconflow`、`CozeCnTTS→cozecn`、`FishSpeech→fishspeech`、`GPT_SOVITS_V2/V3`、`MinimaxHttpStreamTTS→minimax_httpstream`、`IndexStreamTTS→index_stream`、`PaddleSpeechTTS→paddle_speech`、`XunfeiStreamTTS→xunfei_stream`、`CustomTTS→custom`；LLM 配置 `AliLLM/AliAppLLM→AliBL`、`DoubaoLLM/DeepSeekLLM/ChatGLMLLM/VolcesAiGatewayLLM/LMStudioLLM/XunfeiSparkLLM→openai`、`OllamaLLM→ollama`、`DifyLLM→dify`、`GeminiLLM→gemini`、`CozeLLM→coze`、`FastgptLLM→fastgpt`、`XinferenceLLM→xinference`、`HomeAssistant→homeassistant`（`config.yaml:619-756`）。
- 覆盖优先级：manager-api 的 `agent-models` 只覆盖它显式返回的键（`connection.py:832-929`）；`VAD/ASR` 是否重建由 `check_vad_update`/`check_asr_update` 按 `type` 是否变化判定（`core/utils/util.py:505-556`）；其余 TTS/LLM/Memory/Intent 只要返回就重建（`:852-879`）。`delete_audio`、`tts_timeout` 始终以本地为准（`:813-814`）。
- 缓存：`load_config` 的结果存进程内 `CacheType.CONFIG`（FIXED_SIZE 20 条、手动失效，`core/utils/cache/config.py:53-55`）；提示词按 `CacheType.DEVICE_PROMPT` 缓存（`CacheType.DEVICE_PROMPT` 手动失效），位置/天气/IP/意图分别有 24h/8h/10min 级 TTL（`cache/config.py:38-62`）。
- 全模块模式下，`server-base` 返回系统参数构造的全局配置，`agent-models` 按设备返回私有配置（模型/音色/提示词/插件/记忆/MCP 等，见 §6）。

## 6. manager-api 与 server 的交互

**鉴权**：server 以 `Authorization: Bearer <manager-api.secret>` 访问；Java 侧 `ServerSecretFilter.java:44-71` 与系统参数 `server.secret` 全等比较，`ShiroConfig.java:94-99` 将 `/config/**`、`/agent/chat-history/report`、`/agent/chat-summary/**`、`/agent/chat-title/**`、`/device/address-book/call` 挂到该 filter；其余 `/**` 为 oauth2（`:102`），`/ota/**` 匿名（`:79`）。

**server → manager-api**（`config/manage_api_client.py`，httpx 单例、6 次重试、30s 超时）：

| 调用 | 端点 | 用途 |
|---|---|---|
| `get_server_config`（`:246`） | POST `/config/server-base` | 全局配置（Redis 缓存，`ConfigServiceImpl.java:68-115`） |
| `get_agent_models`（`:252`） | POST `/config/agent-models` `{macAddress, clientId, selectedModule}` | 设备私有配置；`10041`→DeviceNotFoundException、`10042`→DeviceBindException（`:108-114`） |
| `get_correct_words`（`:268`） | POST `/config/correct-words` | TTS 替换词 |
| `report`（`:295`） | POST `/agent/chat-history/report` | 聊天记录/音频 base64 |
| `generate_and_save_chat_title`（`:286`） | POST `/agent/chat-title/{sid}/generate` | 会话标题 |
| 插件 `call_device` | GET `/device/address-book/call?callerMac&nickname&answer` | 设备间呼叫（`plugins_func/functions/call_device.py:68-96`） |

私有配置字段（`ConfigServiceImpl.java:118-217,382,542-552`）：`device_max_output_size`、`chat_history_conf`（0 不记录/1 文本/2 文本+音频，`Constant.java:310-322`）、`plugins`、`mcp_endpoint`、`context_providers`、`voiceprint`、各模块配置与 `selected_module`、`prompt`、`summaryMemory`；`chat_history_conf` 非 0 时才自动生成标题（`connection.py:285`）。

**OTA**：
- 单模块：`/xiaozhi/ota/`（`core/api/ota_handler.py:143-353`）。请求头 `device-id`/`client-id`（`:158-168`，缺失报错），机型取 `device-model/model` 或 body `board.type`（`:185-201`），版本取 `device-version/...` 或 body `application.version`（`:204-221`）。响应 `server_time{timestamp,timezone_offset*60}`、`firmware{version,url}`（`:223-232`），配 `mqtt_gateway` 时下发 `mqtt{endpoint,client_id(GID_model@@@mac@@@mac),username(base64 JSON),password(签名),publish_topic:"device-server",subscribe_topic:"devices/p2p/<mac>"}`（`:235-280`），否则 `websocket{url,token}`（auth 开启且不在白名单时用 `AuthManager.generate_token`，`:282-298`）。固件扫描 `data/bin/{model}_{version}.bin`、TTL 缓存、版本号数字比较、下载 URL 由 `vision_explain` 替换路径得到 `/xiaozhi/ota/download/{file}`（`:58-103,300-338,372-415`）。
- 全模块：`POST /ota/`（`manager-api/.../OTAController.java:37-60`），`DeviceServiceImpl.checkDeviceActive`（`:192-282`）返回 `DeviceReportRespDTO`（`server_time/activation{code,message,challenge}/error/firmware/websocket/mqtt`，DTO `:10-94`）。未绑定设备生成 6 位激活码写 Redis（`buildActivation` `:472-512`），已绑定且 `auto_update=1` 才给固件（`:204-212`），下载地址走 `/otaMag/download/{uuid}`（`buildFirmwareInfo` `:514-560`）。WS token 为把 `clientId|username|ts` 用 HMAC/SHA-256 签名后做 base64url 去 padding，格式 `sig.ts`（`generateWebSocketToken` `:638-668`），与 Python `AuthManager`（`core/auth.py:29-73`）兼容，默认有效期 30 天。
- 设备绑定：`POST /device/register` 生成 6 位码（`DeviceController.java:65-83`），`POST /device/bind/{agentId}/{deviceCode}`（`:57-61`），`POST /device/unbind`（`:106-113`）。绑定期 server 播放绑定码（`receiveAudioHandle.py:146-181`）。

**配置下发（push）**：manager-api 反向连 server 的 WS（用生成的 token，`ServerSideManageController.java:87-140`），发送 `{"type":"server","action":"update_config"|"restart","content":{"secret":"<server.secret>"}}`（`ServerActionPayloadDTO.java:12-33`），server `serverMessageHandler.py:18-91` 校验 secret 后调 `update_config`（`websocket_server.py:159-208`，比较 VAD/ASR type 决定是否重建）或重启。`GET /admin/server/server-list` 列出集群 WS 地址（`:56-64`）。

## 7. 重构视角：契约取舍

### 7.1 必须保留的对外契约（标题：**必须保留契约清单**）

1. **WS 设备通道** `ws://host:8000/xiaozhi/v1/`：接受 `device-id`、`client-id`、`Authorization: Bearer <token>` 头及同名 query 兜底（`websocket_server.py:87-110`）；路径本身不校验，仅 `?from=mqtt_gateway` 有语义（`connection.py:227-230`）。认证：把 `clientId|username|ts` 用 HMAC/SHA-256 签名并 base64url 去 padding，token 格式 `sig.ts`，过期时间可配（`core/auth.py:22-73`）；白名单 `server.auth.allowed_devices` 直通。
2. **WS 欢迎包**：`{type:"hello", version:1, transport:"websocket", session_id, audio_params:{format:"opus", sample_rate:24000, channels:1, frame_duration:60}}`（`config.yaml:88-97`）。
3. **入站文本 7 类** `hello/abort/listen/iot/mcp/server/ping` 的请求/响应语义（§3.2），尤其 `listen` 的 `start/stop/detect` 与 `[device_call]` 前缀、`server` 的 secret 校验与 `update_config/restart`。
4. **出站消息**：`tts{state:start|sentence_start|stop,text}`、`stt{text}`、`llm{text,emotion}`、`mcp{payload}`、`iot{commands}`、`pong`；以及裸 Opus 二进制帧（60ms/帧）。
5. **音频参数**：上行 Opus 16kHz 单声道、每包 960 样本（`connection.py:547`）；下行按 hello 协商采样率（默认 24k）编码、60ms 帧、`AudioRateController` 流控与 2 帧预缓冲（`sendAudioHandle.py:15-16,148-279`）。
6. **HTTP OTA**：`GET/POST/OPTIONS /xiaozhi/ota/` 与 `GET /xiaozhi/ota/download/{filename}`；响应字段与 header 名（`Device-Id/Client-Id/Device-Model/Device-Version`）保持；`server_time.timezone_offset` 为分钟；`firmware.url` 空串表示不升级；MQTT/WS 二选一下发（`core/api/ota_handler.py:143-415`）。
7. **视觉接口** `GET/POST/OPTIONS /mcp/vision/explain`：Bearer JWT（HS256 外层 + AES-GCM 内层 payload）与 `Client-Id=web_test_client` 测试旁路；multipart 顺序 `question`、图片，≤5MB（`core/api/vision_handler.py:47-160`；`core/utils/auth.py:35-110`）。
8. **manager-api 契约**：§6 六个端点、`Bearer server.secret`、结果包 `{code,msg,data}`、错误码 `10041`（设备不存在/需绑定）与 `10042`（回带绑定码）语义；`server` push 消息格式与 secret 字段。
9. **配置字段**：`selected_module` 六/七类键名、各 provider `type` 反射约定、`prompt_template` 占位符（`{{base_prompt}}{{language}}{{current_time}}{{emojiList}}{{local_address}}{{weather_info}}{{dynamic_context}}`，`main/xiaozhi-server/agent-base-prompt.txt:4,16,74-79`）、`plugins`、`mcp_endpoint`、`mcp_forward_speaker`、`voiceprint`、`wakeup_words`、`exit_commands`、`close_connection_no_voice_time`、`end_prompt`、`system_error_response`、`enable_websocket_ping`、`enable_stop_tts_notify`、`tts_audio_send_delay`、`server.auth`。
10. **插件/MCP 能力**：`@register_function` 的 OpenAI function 描述 + `ToolType` + `Action` 语义（`RESPONSE/REQLLM/RECORD/NOTFOUND/ERROR`）；MCP 设备端 `id=1 initialize / id=2 tools/list / ≥3 tools/call` 与工具名清洗映射；MCP 接入点 JSON-RPC 与 `_meta.speakerId/speakerName`；服务端 MCP 的 stdio/SSE/streamable-http 与 `.mcp_server_settings.json` 的 `mcpServers` 结构。

### 7.2 可延后或砍掉

- **digital-human（整个模块）**：只是本地联调页与唤醒词运行时（`main/digital-human/README.md`），49.9k LOC 中绝大部分是 vendored Live2D/Pixi/libopus；无设备/管理端依赖。Rust 重构可用一个最小 WS 测试客户端替代。理由：非产品契约、体量大、维护成本高。
- **manager-web / manager-mobile**：纯管理 UI，与运行时无关；若 Rust 后端保留 manager-api 或重写管理端，可最后做。理由：契约在 HTTP API，不在页面。
- **manager-api 本体**（Java）可整体替换，但须先实现 §7.1 第 8 条的 6 个 server 端点和 OTA/绑定；否则设备无法上线。注意 `agent-models` 的私有配置聚合逻辑较深（`ConfigServiceImpl.java:118-251,418-552`），建议按接口对齐而非逐字段复刻。
- **本地重型 ASR**（FunASR/torch/SenseVoice，`fun_local.py`）与 **服务端 MCP 的 stdio 子进程**：可先只保留 HTTP/WS 远程 ASR 与 MCP endpoint；理由：Rust 侧进程内嵌 Python 模型不现实，接口化后由外部服务承担。
- **服务端 AEC（`connection.py:417-530`）**：仅 MQTT 网关 + 设备声明 `features.aec` 才生效，算法是 numpy 启发式；可延后，设备端 AEC 已覆盖多数场景。
- **MQTT 网关链路（16 字节头 + OTA mqtt 段）**：非默认部署（`config.yaml:39` 默认 null），可第二阶段再做；但一旦保留必须与 header 布局一致（`sendAudioHandle.py:104-114`）。
- **AEC/声纹/记忆（mem0ai/powermem/voiceprint）/HomeAssistant/新闻 RAG 插件**：均为可选增强，按客户需求逐个迁移；核心路径只需 nomem + 内置工具骨架。
- **单模块本地固件 OTA（`data/bin` 扫描）**：若全模块由 manager-api 统一管固件，可删；`performance_tester/`（2,379 LOC）与 3,245 LOC 测试同样非运行时契约。

## 8. 重构风险提示

- 并发模型差异大：Python 用"每连接线程池 + 队列 + asyncio 混跑"（`connection.py:124,160,127`，`asr/base.py:44-59`，TTS 双线程 `tts/base.py:305-324`），Rust 需改为每连接 actor/task + 有界 channel，注意保序（ASR 串行、TTS 句子序、音频 60ms 节奏）。
- 时序契约藏在实现里：`bind_completed_event` 1s 丢包（`connection.py:351-358`）、唤醒后 2s 忽略 VAD（`receiveAudioHandle.py:21-26`）、`sentence_id` 变更重置流控（`sendAudioHandle.py:174-180`）、`client_abort` 打断语义（`abortHandle.py:9-20`），迁移时需以测试固化。
- 兼容性锚点：`manager-api` 的 `server.secret` 与 WS token 算法必须逐字节一致（Java `DeviceServiceImpl.java:638-668` vs Python `core/auth.py:29-73`），否则存量设备与管理端全部失效。
