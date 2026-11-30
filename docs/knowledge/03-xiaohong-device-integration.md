# 小鸿 AI 鸿蒙设备接入知识

> 本文面向「把 xiaozhi（小智）协议服务端对接小鸿 AI 硬件」的读者。所有结论尽量给到 `file:line`。
> 源码根：`.grape-build/xh-vendor/xiaohong/`（第一代产品，单颗 WS63）；文档根：`.grape-build/xh-docs/`；示例根：`.grape-build/xh-xiaohong_samples/`。
> 约定：标 **【代码】** 的是从固件源码直接得到的事实；标 **【文档】** 的是文档说法。两者冲突时以代码为准，并给出冲突说明。

---

## 1. 硬件与系统

### 1.1 芯片与系统规格

【文档】`xh-docs/产品介绍/产品概述.md:9` 给出：主芯片海思 WS63 多模物联网 SoC，最高 240MHz（32 位 RISC-V），SRAM 606KB / ROM 300KB，**片上 4MB Flash + 板载外挂 16MB**；语音处理芯片 **启英泰伦 CI1302**；操作系统 **OpenHarmony 6.1（轻量系统）**；显示 **1.54 寸 TFT 240×240**。

【文档】`xh-vendor/README_CN.md:3` 与 `xh-vendor/xiaohong/README_CN.md:19` 则写 **OpenHarmony 6.1 Release / 7.0（轻量系统）**；而发布说明 `xh-vendor/release-notes/v2.0.0_20260823.md:7` 明确「OH 底座升级到 **7.0-Release**」，`v2.1.0` 固件包目录为 `20261001_oh7.0_v2.1.0`。**冲突说明**：产品概述页写 6.1，是旧文案；当前主线代码与固件实际为 **OH 7.0**（仓库拉取命令同时给出 `OpenHarmony-6.1.0.31-Release` 与 `OpenHarmony-7.0.0.38-Release` 两个分支，见 `xh-vendor/README_CN.md:76`、`:82`）。以代码/发布记录为准：**7.0**。

【文档】无线能力（`产品概述.md:11`）：Wi-Fi 6（802.11ax）2.4G、蓝牙 5.2（兼容传统蓝牙、支持 BLE Mesh）、星闪 SLE 1.0；麦克风单麦；扬声器 1×8Ω 1.2W；电池 3.7V/750mAh；尺寸 47×47×20mm；扩展口 UART×1、I2C×1、GPIO×1。

【代码】物理连接实际映射见 `xiaohong/src/boards/xiaohong_ws63_v1/board_config.h:73-85`：
- SPI1：CLK=GPIO6、MOSI=GPIO1、MISO=GPIO3，40MHz（`:73-75`、`:71`），LCD ST7789 与板载 NorFlash 共用该 SPI（`board_config.c:27` 有总线互斥注释）；
- LCD：RST=GPIO9、DC=GPIO4、CS=GPIO5、背光=GPIO2（`:63-66`）；
- **UART2（与 CI1302 通信）**：TX=GPIO8、RX=GPIO7，**波特率 921600**，8N1（`:79-88`）；
- 按键：音量+ GPIO13、音量- GPIO12、功能键 GPIO11（`:56-58`）；电池 ADC GPIO10（`:53`）。

【代码】CI1302 的 UART 帧格式：同步头 `A5 A5 5A 5A`，16 字节帧头（命令字在 hdr[6..7]、载荷长度在 hdr[8..9]，小端），载荷上限 **80 字节**（`xiaohong/src/audio/ci1302/ci1302_data_process.c:60`、`:77`、`:305-310`）。上行 `0x0105` = Opus 音频帧（每帧 80B，`agent_task.c:61-64`）、`0x0102` 唤醒词检测、`0x0106` VAD 段结束、`0x0104` 无效音频段；下行 `0x0201` 启动播放、`0x020A` 芯片主动拉流、`0x020B` 下发 PCM（单片 ≤4096B）、`0x020C`/`0x0204` 结束/音量恢复（`ci1302_data_process.c:155-210`、`ci1302_audio_play_task.c:98-108`、`ci1302_tts_downlink.h:35-40`）。**注意：下行不把云端 Opus 裸流传给 CI1302，而是 WS63 先解码为 16kHz 单声道 PCM 再以 `0x020B` 下发**（`ci1302_tts_downlink.h:39`、`agent_task.c:502-532`）。

### 1.2 显示与音频路径

【代码】显示屏 ST7789，240×240（`display/lcd_st7789/lcd_st7789_driver.h:38-39`），LVGL 界面分区：状态栏 20px、emoji 72px、提示栏 40px、对话文本余下高度（`display/lvgl_ui_layout.h:58-85`）。字库支持**外挂 LittleFS 流式 bin 字库**（`L/system/font.bin`，`display/lvgl/xh_font_paths.h:38`），无字库时回落到内置 SourceHanSerif 22 默认字体（`display/lvgl_task.c:333-343`）。
【代码】音频上行：CI1302 输出 **Opus 80B/帧**，hello 声明的 `frame_duration=40ms`（`protocols/ws_tls_protocol.c:106` 注释「CI1302 一帧 80B opus」；`mongoose_protocol.c:221-238`）。**代码事实**：80B Opus 在 16kHz 单声道下按 40ms 帧估算（见第 8 节「硬性要求」第 5 条），设备侧不做重采样、不做重打包。

---

## 2. 固件工程结构

### 2.1 OpenHarmony lite_component 构建

【代码】`xiaohong/BUILD.gn:23-25` 是顶层 group，依赖 `xiaohong:xiaohong`；`xiaohong/ohos.build:2-9` 把 `//vendor/atomgit/xiaohong:xiaohong` 注册进 `product_xiaohong` 子系统；`xiaohong/config.json` 声明产品：`type=mini`、`kernel_type=liteos_m`、`product_adapter_dir=//vendor/atomgit/xiaohong/hals`（`:2-13`），并勾选 iothardware/hiviewdfx/samgr_lite/huks/bootstrap/init/sys_installer/utils_lite 等 mini 组件（`:14-88`）。这就是 OH「轻量系统 + lite_component」的典型接线：**vendor 下 `ohos.build` 注册部件 + `config.json` 选产品 + GN 静态库**。

【代码】`xiaohong/ws63_sdk.gni:23` 定义 SDK 根路径 `${ohos_root_path}/device/soc/hisilicon/ws63v100/${sdk}`，所有源码都从这里引头文件。`xiaohong/xiaohong/config.gni:23-35` 是产品特性开关：`config_board_name=xiaohong_ws63_v1`、`config_lcd_panel=lcd_ST7789S_240x240`、`lvgl/lfs/ota/log/ohos` 全部 true，A/B OTA 默认 false（`:32`）。

【代码】`xiaohong/xiaohong/BUILD.gn` 的 `static_library("xiaohong")` 按目录组织：
- `src/main.c`、`task_entry.c`、`settings.c`（`:28-32`）；
- `hals/`：`hal_sys_param.c` 用芯片 DieID 生成 `F0x…` 序列号（`hals/utils/sys_param/hal_sys_param.c:44-55`）；`hal_token.c` 的 OEM token 读写全是空实现（`hals/utils/token/hal_token.c:29-67`），**没有硬件可信根/密钥**；
- `src/{agent,audio,protocols,network,display,ota,ble_provision,littlefs,boards,log}`：对应到 GN 的 sources 分组（agent `:154-158`、audio `:160-182`、protocols `:184-222`、network `:134-151`、display `:97-132`、ota `:267-278`）。
- 编译宏关键值：`FW_VERSION=0x030001`（v3.0.1，`:34`）、`SUPPORT_VOICE_INTERRUPT=0`（`:36`）；**`MG_TLS=3`（mongoose 内建 TLS1.3）**、`MG_IO_SIZE=4096`、`MG_ENABLE_CUSTOM_RANDOM=1`（`:202-208`）；CI1302 解码宏 `CI1302_TTS_DECODE_OPUS_TO_PCM=1`、`CI1302_WAKE_UP_PERIOD=300`（`:161-165`）。

【文档】产物路径：`out/xiaohong/xiaohong/ws63-liteos-app/ws63-liteos-app_all.fwpkg`（`xh-vendor/README_CN.md:152`、`xh-vendor/xiaohong/README_CN.md:41`、`xh-docs/烧录指南/小鸿/烧录小鸿镜像-macos.md:5`）。【代码】发布说明确认另有 `*_ota.bin`（OTA 升级包）与 `liteos-m_..._v9.9.9.fwpkg`（不带 OH 框架的纯 fbb_ws63 SDK 固件）变体（`release-notes/v2.1.0_20261001.md`、`release-notes/README.md`）。

### 2.2 启动链路

【代码】`SYS_RUN(MainTaskEntry)`（`main.c:511`）→ `MainTask` 依次：`board_hw_init()`（`:144`）→ 读 `GetOSFullName()`（`:148-161`）→ `fs_adapt_mount()` 挂 LittleFS（`:166`）→ `read_config_from_lfs()` 读 `system/config.json`（`:174`）→ 建 4 个消息队列（main/audio/display/agent，`:183-188`）→ `LvglTaskEntry()`（`:190`）→ 有 WiFi 配置则 `WiFiTaskEntry()`，否则 `BleProvTaskEntry()`（`:198-206`）。WiFi 连接成功后：`wifi_sta_wait_ready_for_tcp(15000)`（`:427`）→ `ota_check_after_wifi_config_success()`（`:434`）→ OTA 结束投递 `eSettings_Run_Ready` → `AgentTaskEntry()`（`:483-488`）。

---

## 3. 设备侧协议实现

### 3.1 vtable 抽象

【代码】`protocols/protocol.h:111-119` 定义 `protocol_ops_t`（start/send_text/send_audio/open_audio_channel/close_audio_channel/is_audio_channel_opened），`protocol_t:122-142` 是基类（ops + impl + type + session_id[128] + server_sample_rate/frame_duration + 6 个回调）。`protocol_create()` 按 type 分派 `PROTOCOL_TYPE_MONGOOSE`/`PROTOCOL_TYPE_WS_TLS`（`protocol.c:42-56`）。**两套实现结构体完全不同（`mg_ctx_t` vs `ws_tls_ctx_t`），上层必须按 `proto->type` 选 set_config，否则越界写内存**（`agent_task.c:591-601`）。类型一致性由 `ensure_protocol_type()` 保证：OTA 可能在首建 protocol 后才下发 WS 地址，此时按 URL 重建实现并重注册回调（`agent_task.c:604-642`）。

文本消息 JSON 由 `protocol.c` 统一生成：`listen/detect`（`:110-117`）、`listen/start{ mode: auto|manual|realtime }`（`:120-138`）、`listen/stop`（`:140-150`）、`abort`（带 `reason:"wake_word_detected"`，`:97-108`）、`mcp`（`:154-162`）。`protocol_send_mcp_message` 虽有实现，但**全工程没有调用点**（grep 仅定义处），设备不接受服务端 MCP 工具调用——见第 8 节。

### 3.2 hello 构造与 server hello 解析

【代码】`mongoose_protocol.c:221-238` 与 `ws_tls_protocol.c:107-124` 两版**逐字节一致**：
```json
{"type":"hello","version":N,"features":{"text_delta":true,"text_sentence":true},
 "transport":"websocket","audio_params":{"format":"opus","sample_rate":16000,"channels":1,"frame_duration":40}}
```
- `version` 来自 `get_websocket_protocol_version()`，OTA 下发 `websocket.version` 时写入 settings，否则默认 **1**（`agent_task.c:578-581`、`settings.c:789`、`ota.c:679-681`）；
- `features` **只声明 text_delta / text_sentence，不声明 mcp、不声明 aec**；
- server hello 解析（`mongoose_protocol.c:241-268`）：只认 `transport=="websocket"`，取 `session_id`、`audio_params.sample_rate`、`audio_params.frame_duration`；**不解析 `aec`、`mcp`、`audio_params.format` 等能力字段**。
- 建连时 `mg_ws_connect` 注入 4 个头：`Authorization: Bearer <token>`（token 已含空格则原样）、`Protocol-Version`、`Device-Id`、`Client-Id`（`mongoose_protocol.c:458-473`）；WS 握手 10s 超时（500×20ms，`:487`），server hello 再 10s 超时（`:516`），失败置 `protocol_set_error`。

### 3.3 二进制帧线格式（v1/v2/v3）

【代码】发送：v1 = 裸 Opus；v2 = 16B 头（version/type/reserved/timestamp/payload_size，大端）+ payload（`protocol.h:87-95` 的 `protocol_binary2_t`、`mongoose_protocol.c:590-607`）；v3 = 4B 头（type/reserved/payload_size）+ payload（`protocol.h:97-102`、`mongoose_protocol.c:608-623`）。接收按同格式回解（`mongoose_protocol.c:293-356`、`ws_tls_protocol.c:183-236`）；头长与 payload_size 对不上时**回退按裸 Opus 处理**（`:319-328`）。**服务端可以一直下发 v1 裸 Opus，但必须与 hello 中 version 一致**——设备按 version 分支解析。

### 3.4 agent 状态机

【代码】状态：Idle → WifiConfiguring / Connecting / Wakeup / Listening / Speaking / FatalError（`agent_state.h:41-51`）。合法性表在 `agent_task.c:272-334`：Idle→(Connecting|Listening|WifiConfiguring|FatalError)；Connecting→(Idle|Listening|Wakeup)；Wakeup→(Idle|Listening)；Listening→(Speaking|Idle)；Speaking→(Listening|Idle)；**不允许 Listening→Wakeup**（`:804` 注释）。进入 Wakeup 时发 `listen/detect`（`on_state_changed`，`:370-374`），进入 Listening 发 `listen/start`（`:352-360`）。

【代码】wake 流程（`handle_evt_wake_word`，`:765-812`）：Idle 下收到唤醒（CI1302 `0x0102`）→ Connecting → `open_audio_channel_wakeup_then_listen()`（`WAKEUP`→`LISTENING` 连发两状态，`:686-694`）；Speaking 下唤醒 → 发 `abort(reason=wake_word_detected)` + 本地 `eAud_AbortPlay` + 丢下行（`s_tts_drop_incoming=true`）→ Listening（`:788-801`）。

【代码】listen 模式（`agent_state.h:78-92`）：auto（默认）、manual、realtime。映射来自 settings 的 `voice_interrupt`：0→AUTO_STOP，1→REALTIME（`agent_task.c:247-250`）；**manual 只在 TTS 结束时用**（`handle_evt_tts_stop` 中 MANUAL→Idle，`:870-873`）。AUTO/REALTIME 都会在 VAD 段结束时发 `listen/stop`；REALTIME 额外允许 SPEAKING 期间继续上行麦克风（`agent_should_uplink_ci1302_opus`，`:257-266`；`agent_can_uplink_voice`，`:158-169`）。注意 `SUPPORT_VOICE_INTERRUPT=0`（`BUILD.gn:36`）意味着**出厂固件默认 auto，realtime 需配网页改 settings 或长按唤醒键切换**。

【代码】VAD 分段（`handle_evt_ci1302_vad_segment_end`，`:985-1020`）：CI1302 上报 `0x0106` → 置 `s_pending_listen_stop_after_uplink`；等上行 staging 排空才发 `listen/stop`（`try_flush_pending_listen_stop`，`:878-901`），避免 JSON stop 先于末帧二进制到达。去重规则：空段（total=0）忽略、250ms 内重复忽略（`:999-1010`）。**服务端必须容忍 stop 在最后一批二进制之后到达**。

【代码】abort 处理：Speaking 下短按/再次唤醒会发 `abort`（`:721-734`、`:788-801`），同时 `s_tts_drop_incoming=true` 丢弃还在路上的下行音频，`eAud_AbortPlay` 清本地缓冲；只有收到新的 `tts/start` 才重新放行（`:472`）。

---

## 4. OTA 客户端行为

### 4.1 HTTP 请求头

【代码】`ota/ota_http.c:409-556` `ota_http_build_request_buf` 逐行拼：
`Host`、`Connection: close`、`Content-Type: application/json`、**`X-Tenant-Id`（仅当显式赋值，配网自动绑定路径写死 `2112375293665107969`，`net_ble_prov.c:331`）**、**`Activation-Version`（默认 "1"，`ota_http.c:415`、`:482`）**、**`Device-Id`**、**`Client-Id`**、**`User-Agent: xiaohong-ota/1.0`**（`:415`、`:509`）、`Accept-Language: zh-CN`、**`Serial-Number`（仅当赋值；主线 OTA 路径未赋值，激活 JSON 里单独带 `serial_number`）**、`Content-Length` + POST body。

【代码】POST body（`ota.c:1054-1061`）：`{"version":2,"language":"zh-CN","mac_address":"<dev_id>","uuid":"<dev_id>","application":{"version":"<fw_ver>"},"ota_mode":"compress_v1|ab_v1|migration_bridge_v1","board":{"type":"xiaohong_v1|banxiaotian_v1"}}`（`OTA_CLIENT_MODE` 见 `ota.c:1-7`，板型宏见 `boards/product_identity.h:4-8`）。

### 4.2 激活 / 版本检查流程

【代码】`ota_check_task`（`ota.c:1036-1230`）：
1. `ota_run_check_version_http`（3 次重试、间隔 1s，`:948-971`）POST `get_ota_url()`；
2. 解析响应：`firmware.version/url/size/sha256`、`websocket.url/token/version`、`activation.message/code/challenge/timeout_ms`、`server_time`（`ota_parse_check_response`）。**固件元数据校验按固件代际不同**：第一代 `xiaohong` 有 `ota_parse_firmware_metadata`（`xiaohong/src/ota/ota.c:568-602`），`size` 必须正整数、`sha256` 必须 64 hex，非法即**整包解析失败**；**SE（`xiaohong-se`）的 `ota.c` 不解析这两个字段**（仅读 `version`/`url`，见 `xiaohong-se/.../ota.c:603-613`），下发非法值不会导致 SE 失败，但第一代会被打挂。服务端按「最严格的一代」校验即可（`Firmware::validate`）；
3. `check_fw_version()` 比较 `firmware.version` 与 `FW_VERSION`（按 `0xMMmmpp`），新版本则写 `set_ota_firmware_address` → 通知 Main 走 `ota_fw_upgrade`；
4. 有 `activation.challenge` → `POST /activate`，body `{"algorithm":"hmac-sha256","serial_number":dev_id,"challenge":...,"hmac":""}`（`ota_build_activation_json`，`ota.c:732-760`；**hmac 恒为空**，WS63 无硬件密钥）；最多 20 轮，200 即成功，202 等 8s 再试（`:1124-1175`）；
5. 激活后二次 `CheckVersion` 刷新 token（`:1180-1200`），空 body 时回退首次结果；
6. 保存 `websocket.url`/`token` 到 settings（`ota_apply_parsed_result_notify_main`，`:900-925`）。

【代码】`/activate` URL 由 `get_ota_url()` 末尾拼 `/activate`（`ota_make_activate_url`，`ota.c:766-782`）。旧路径 `/xiaohong/ota/` 与 `/xiaozhi/ota/` 的激活语义不同，见 5 节。

### 4.3 服务器地址来源

【代码】优先级：`settings` 的 `g_ota_address`（`system/config.json` 的 `ota_url` 字段，`settings.c:83`、`:161-175`、`:449`）→ 缺省 `XIAOHONG_OTA_CHECK_URL = "https://atomvoice.atomgit.com/xiaohong/ota/"`（`ota/ota.h:35`）；**无 LittleFS 的构建（SE/KB）走 NVS `uapi_nv_read/write(0x1001)`**（`settings.c:290-330`、`:358-364`）。已废弃地址（`xiaohong-ota.yunxin360.com`、`xh-ota.atomgit.com` 等 http 前缀）会被 `get_ota_url()` 强制改回新地址（`settings.c:812-828`）。配网 `cfg` 时手机可选择自定义 ota，空则写回默认（`net_ble_prov.c:378`）。

---

## 5. 连接策略：TLS1.2（mbedTLS 纯 RSA）与 TLS1.3（mongoose 内建）双栈

【代码】根因（`ota.c:75-99` 与 `tls_mbed.h:24-60`、`BUILD.gn:193-201`）：
- mongoose 内建 TLS（`MG_TLS_BUILTIN`）**只实现 TLS1.3**；
- 小智系**上游域名**（`api.tenclass.net` / `atomvoice.atomgit.com`）只支持 TLS1.2，故设备对命中判据的 URL 走 mbedTLS；自建后台不必是 TLS1.2（见 5.1）；
- 但 ELF 实际链接的 SDK 自建 mbedtls 3.1.0 **缺 ECDHE-RSA 套件**（被 `#undef`），而 `xh-ota.atomgit.com` **只接受 ECDHE-RSA** ⇒ 不能整体切 mbedtls；
- 该库恰好保留**纯 RSA 套件**，小智后台接受纯 RSA ⇒ 结论：**小智系走 mbedtls TLS1.2（纯 RSA），xh-ota 走 mongoose TLS1.3**。

【代码】判断函数 `ota_url_needs_tls12()` 第一代位于 **`xiaohong/src/ota/ota.c:101-112`**（子串 `"tenclass"`、`"atomvoice"`、`"/xiaozhi/"`，`:95-98`）；SE 位于 **`xiaohong-se/xiaohong/src/ota/ota.c`**，子串只剩 `"atomvoice"`（`:52-56`，其余两项已注释）。**三处共用同一判据**（`ota.c:73-84` 注释）：① `ota_make_client_id()`（Client-Id 是否派生成 UUID）；② `ota_http.c:916-922` `ota_url_use_mbedtls_tls()`（OTA HTTPS 走哪条）；③ `agent_task.c:557-560` `ws_url_needs_tls12()`（语音 WSS 走 `ws_tls` 还是 mongoose）。`http_lfs_download.c:1626-1643` 另有一套按**域名后缀**判断（`atomvoice.atomgit.com` / `tenclass.net`）的分发，供字库/固件下载使用。

【代码】反例（必须不命中）：`https://xh-ota.atomgit.com/xiaohong/ota/` 无上述子串、路径是 `/xiaohong/` ⇒ 继续走 mongoose TLS1.3，零回归（`ota.c:91-93`）。

### 5.1 自建服务器该走哪条 TLS 通路（**两代固件判据不同**）

设备选择 TLS 后端的唯一依据是**拷来的 URL 是否命中判据子串**，不是「服务端叫什么」。两代固件子串不同，同一 URL 可能落到不同通路：

| 自建 URL 形态 | 第一代 `xiaohong` | 第二代 `xiaohong-se` |
|---|---|---|
| 含 `/xiaozhi/`（如 `https://your.host/xiaozhi/ota/`） | 命中 → **TLS1.2 纯 RSA** | **不命中**（`/xiaozhi/` 已注释）→ **TLS1.3** |
| 含 `atomvoice` | 命中 → TLS1.2 纯 RSA | 命中 → TLS1.2 纯 RSA |
| 其它（如 `/xiaohong/ota/`、自有域名） | 不命中 → **TLS1.3** | 不命中 → **TLS1.3** |

- 判据源码：第一代 `xiaohong/src/ota/ota.c:95-98`；SE `xiaohong-se/xiaohong/src/ota/ota.c:52-56`（`"tenclass"` 与 `"/xiaozhi/"` 都被注释掉，只剩 `"atomvoice"`）。
- 语音 `wss://` 复用同一判据，但 SE 额外要求 URL 以 `wss://` 开头（`xiaohong-se/.../agent_task.c:526-530`）；第一代无此前缀限制（`xiaohong/.../agent_task.c:557-559`）。
- **两条通路的服务端要求不同**：
  - TLS1.2 通路（mbedTLS）：必须提供 `TLS_RSA_WITH_*` **静态 RSA** 套件（该 mbedtls 被 `#undef` 掉 ECDHE-RSA）。
  - TLS1.3 通路（mongoose 内置）：ClientHello 固定 `supported_versions=[0x0304]`、cipher 固定 `TLS_CHACHA20_POLY1305_SHA256`（`MG_ENABLE_CHACHA20` 默认 1，`protocols/mongoose/mongoose.h:1096-1097`；数组见 `mongoose.c:12717`）。**服务端必须支持 TLS1.3，且不得裁掉 CHACHA20**。
- 因此「小鸿只能 TLS1.2」是**过窄的结论**：只有 `atomvoice`/`/xiaozhi/` 这类 URL 才成立。自建后台最常见的是 TLS1.3 形态。

【实测】用 OpenSSL（`mozilla_intermediate_v5` 打底 + 含静态 RSA 的 cipher list + 最低 TLS1.2）与「仅 TLS1.3 + 仅 CHACHA20」的客户端握手可成功；反过来若把 TLS1.3 套件裁到只剩 AES-GCM，则该客户端会失败。

---

## 6. 网络配置

### 6.1 Wi-Fi STA / 配网

【代码】`WiFiTask`（`net_wifi_task.c:38-78`）：开机读 settings 的 SSID/PWD/USER，有配置则 `connect_to_hotspot`（支持企业级 PEAP-MSCHAPv2，`net_wifi_config.h:69`），失败则投递 `eSettings_Wifi_Prov_Start` 进蓝牙配网；成功置 `eWifi_St_Connected`。`net_wifi_station.c:29-55` 的 `wifi_sta_wait_ready_for_tcp` 要求 **IP + DHCP 绑定 + 默认网关非 0** 才判「可 TCP」，避免 lwIP `ENETUNREACH`。

【代码】BLE 配网（`net_ble_prov.c:28-60` 注释）：GATT 0xFFC0（RX 0xFFC1 write、TX 0xFFC2 notify）；分包 `[seq][total][payload]`，MTU=23 时每片 JSON ≤18 字节；命令 `info/scan/cfg/finish/select`。`info` 返回 `{"op":"info","id":"<12位hex>","fw":"...","autoBind":1,"ent":1}`（`:201`）；`cfg` 支持 `autoBind:true`，保存后从内置 HTTPS OTA 取 6 位激活码回 `bindCode`（`:300-360`）；广播名 `XiaoHong-XXXX`、厂商数据 `[0xFF 0xFF]['X''H'][6B 设备ID]`（`:634-665`、`product_identity.h:7`）。**设备 ID 来源**：外挂 Flash ID 后 6 字节 → `XX:XX:XX:XX:XX:XX`（`settings.c:234-272`，`DEVICE_ID_STR_LEN=18`）。

### 6.2 星闪 SLE

【文档+代码】示例工程 `xh-xiaohong_samples/13_sle_uart/`：`BUILD.gn` 用 `lite_component` 分别产出 `sle_uart_server`/`sle_uart_client`；Server 广播、Client 搜索连接，配对后发 `Hello Client` / 回 `Hello Server`，握手完成再透传 UART（`13_sle_uart/README.md`）。代码里 app uuid `{0x12,0x34}`（`sle_uart_server.c:30`），基础 UUID `37:BE:A8:80:FC:70:11:EA:...`（`:50-51`）。**注意**：示例 README 的固件路径写着 `Hi3861_wifiiot_app_allinone.bin`（旧模板复制），与本仓库 `ws63-liteos-app_all.fwpkg` 不一致——以仓库 README 为准。

### 6.3 显示与字库

【代码】`LvglTask`（9KB 栈，`lvgl_task.c:198-205`）消费 `g_disp_event_qid`；配网页显示二维码+提示（`lvgl_prov_ui.c`/`.h`），二维码内容 = `XH_PROV_URL_PREFIX + 12 位 hex`（`BUILD.gn:150`、`net_ble_prov.c:133`）。字库下载：WiFi 就绪后向 OTA POST 同款 body 取 `firmware.url`，下载到 `/system/font.bin`，成功写标记并重启（`font_download.h:60-72`、`font_download.c:626-640`，24KB 任务栈）。

---

## 7. 构建与烧录

【文档】开发环境（`xh-docs/开发指南/开发环境搭建.md:11`）：Ubuntu 18.04~24.04（推荐 22.04），16GB 内存/200GB 硬盘；Windows+VSCode Remote-SSH；Samba 共享给 Windows 烧录侧（`:89-113`）。ARM64/M 系列需 QEMU 跑 x86_64 工具链（`编译小鸿源码-Mac-PD-Ubuntu-环境.md:30-40`）。

【文档】编译（`xh-docs/开发指南/编译小鸿源码.md:56-127`）：`repo init -u .../manifest.git -b OpenHarmony-6.1.0.31-Release -m default_xiaohong.xml -g ohos:mini` → `repo sync -c -j8` → `git lfs pull` → `build/prebuilts_download.sh`（可用百度网盘 2.4G 工具链包替代）→ `pip install build/hb` → `hb set`（选 mini + atomgit/xiaohong）→ `hb build -f`。
【代码】工具链与 OH 版本强相关：`sdkv106`（`ws63_sdk.gni:23`）、`config.json:12` 的 `third_party_dir=//device/soc/hisilicon/ws63v100/sdkv106/open_source`。**小鸿(第一代)必须关闭 `CONFIG_MIDDLEWARE_SUPPORT_LFS` 与 `littlefs_adapt_ws63` 组件**（因为 SE/KB 无外挂 NorFlash），否则构建配置冲突（`xh-vendor/README_CN.md:130-144`）——这条是给多产品共用 manifest 的注意事项，第一代产品本身**有**外挂 Flash（`产品概述.md:9`）。

【文档/代码】烧录：
- Windows：CH341 驱动 + `Hi3863BurnTool_5.0.39`（BurnTool）（`xh-vendor/xiaohong/README_CN.md:46-82`；`xh-docs/烧录指南/小鸿/烧录小鸿镜像-windows.md:6-22`）；选 WS63、Auto burn/Auto disconnect，Connect 后**同时按音量+/音量-两键**复位进烧录。
- macOS：CH341SER_MAC + `ws63flash` + `sscom`（`烧录小鸿镜像-macos.md:6-107`），未签名需 `xattr -r -d com.apple.quarantine`。
- 串口日志：115200 8N1（`烧录小鸿镜像-macos.md:111`）。
【代码】固件产物 `out/xiaohong/xiaohong/ws63-liteos-app/ws63-liteos-app_all.fwpkg`；OTA 包为 `*_ota.bin`（`release-notes/README.md` 固件包说明）。

---

## 8. 服务端适配视角

### 8.1 小鸿对 xiaozhi 服务端的硬性要求（共 14 条）

| # | 要求 | 代码依据 |
|---|------|----------|
| 1 | **必须 WSS（TLS）**：`wss://` 或 `https://` 才会挂 TLS；`ws://` 明文仅 mongoose 通路可用但 `ws_tls` 明确拒绝明文 | `ws_tls_client.c:714-720`（`ws:// not supported`）；`xh_tls.c:226-229` |
| 2 | **TLS 口径按固件代际**：仅当 URL 命中判据子串才走 mbedTLS TLS1.2（纯 RSA，无 ECDHE-RSA）。第一代判据 `tenclass`/`atomvoice`/**`/xiaozhi/`**（`xiaohong/src/ota/ota.c:95-98`）；**SE 仅 `atomvoice`**（`xiaohong-se/.../ota.c:52-56`，`/xiaozhi/` 已注释）。**未命中 → mongoose 内建 TLS，只实现 TLS1.3**（ClientHello 固定 `0x0304` + `TLS_CHACHA20_POLY1305_SHA256`） | 第一代 `BUILD.gn:229-231`、`ota.c:95-98`；SE `xiaohong-se/.../ota.c:52-56`、`protocols/mongoose/mongoose.c:12717` |
| 3 | **xh-ota 类后台必须支持 TLS1.3 + ECDHE-RSA**，设备内嵌 CA 为 ISRG Root X1 | `ota.c:95-98`（不命中→mongoose）；`xh_tls.c:154-157`、`:238-255` |
| 4 | **证书链必须能被内嵌 3 根 CA 校验**（ISRG X1 / DigiCert Global Root G2 / Certum Trusted Network CA），且严格校验主机名 | `xh_tls.c:34-71`、`:255`（`skip_verification=0`）；`tls_mbed.c:364` |
| 5 | **音频固定 16kHz / 单声道 / Opus / 40ms 帧声明**；上行帧是 CI1302 80B Opus，设备声明 `frame_duration=40`，不做重采样/重打包 | `mongoose_protocol.c:221-238`；`ws_tls_protocol.c:107-124`；`agent_task.c:61-64` |
| 6 | **下行 Opus 必须能被 16kHz 单声道解码**；设备按 `server hello` 的 `audio_params.sample_rate` 覆盖，但解码器/CI1302 只支持 16kHz 单声道 PCM | `agent_task.c:502-532`；`ci1302_tts_downlink.h:39` |
| 7 | **server hello 必须是 `{"type":"hello","transport":"websocket",...}`**；非 websocket transport 直接忽略并超时 | `mongoose_protocol.c:241-248`；`ws_tls_protocol.c:126-133` |
| 8 | **server hello 需在 10s 内到达**（500×20ms），否则连接失败 | `mongoose_protocol.c:516-529`；`ws_tls_protocol.c:62`、`:410-424` |
| 9 | **必须回 `session_id`**，设备后续所有 `listen/start|stop`、`abort` 都带它 | `session_id[128]`：`protocol.h:130`；`protocol.c:97-150` |
| 10 | **hello 只声明 text_delta/text_sentence**：服务端不能依赖 mcp/aec 能力；设备不发 `mcp` 消息、不填 `features.mcp` | `mongoose_protocol.c:226-229`；`protocol.c:154-162`（无调用点） |
| 11 | **OTA 头字段**：`Device-Id`、`Client-Id`、`Activation-Version: 1`、`User-Agent: xiaohong-ota/1.0`、`Accept-Language: zh-CN`；`X-Tenant-Id`/`Serial-Number` 仅在赋值时出现 | `ota_http.c:409-556`、`:477-486`、`:527-534`；`net_ble_prov.c:331` |
| 12 | **Client-Id 在小智系后台必须是 UUID v4 形状**（MAC 形式会被 400）；非小智后台原样 MAC | `ota.c:64-72`、`:168-220` |
| 13 | **OTA JSON 的 `firmware.size`（正整数）/`sha256`（64 hex）必须严格合法**（**仅第一代固件**会因非法值整包失败；SE 不解析）。压缩包模式要求下载长度与 `size` 一致 | 第一代 `xiaohong/src/ota/ota.c:568-602`、`ota_fw_upgrade.c:1230-1238`；SE 无此校验（`xiaohong-se/.../ota.c:603-613`） |
| 14 | **不能下发大 payload**：WS_TLS 通路单帧与分片聚合上限均为 **2048B**（`WS_TLS_MSG_BUF_MAX`，超限设备直接断开）、读缓冲 4096B、发送缓冲 8192B；mongoose 通路 `MG_IO_SIZE=4096` | `ws_tls_client.c:45-55`、`:437`（单帧）、`:474-478`（聚合）；`BUILD.gn:123`（SE）/`:205`（第一代） |

补充说明（同样属于硬约束，计入上表依据）：
- **WS 帧必须服务端不掩码**（收到掩码帧按协议错误断开），客户端侧必须掩码（`ws_tls_client.c:356-368`、`:243-262`）；
- **ping 必须回 pong、close 必须应答**（`ws_tls_client.c:448-465`）；
- **`listen/stop` 可能晚于最后一帧二进制**（VAD 缓冲排空后才发），服务端不能「收到 stop 就立刻禁用音频通道」（`agent_task.c:878-901`）；
- **TTS 期间若收到 `abort`，服务端应停止下发，设备会丢弃在途音频直到新的 `tts/start`**（`agent_task.c:499-500`、`:472`）；
- **OTA 的 `activation.challenge` 激活 HMAC 恒为空串**，服务端若校验 HMAC 会失败（`ota.c:1134` 传 `""`；`ota.c:745-746`）。

### 8.2 与小智 ESP32 设备的差异表

| 维度 | 小鸿（WS63 + CI1302） | 小智 ESP32 设备（参考） | 依据 |
|---|---|---|---|
| 平台/OS | WS63 RISCV，OpenHarmony 7.0 mini + LiteOS-M | ESP32-S3/C3，ESP-IDF/FreeRTOS | `config.json:9`；`main.c:148-161` |
| 音频上行 | CI1302 本地 VAD + 80B Opus（40ms），`0x0105` 上报 | ESP32 本地 AFE/AEC + Opus 编码，常见 60ms 帧 | `ci1302_data_process.c:224-246`；`agent_task.c:61-64` |
| 音频下行 | 云端 Opus → WS63 解码 PCM → UART `0x020B` 给 CI1302 | Opus 直接解码到 I2S | `agent_task.c:502-532`；`ci1302_tts_downlink.h:39` |
| AEC | **无服务端 AEC 声明**，`features` 不含 aec | 常声明 `aec:true`（服务端 AEC） | `mongoose_protocol.c:226-229` |
| MCP | 无（不发 mcp 消息、不声明 mcp） | 通常声明 mcp，支持工具调用 | `protocol.c:154-162`；对照 `up-xiaozhi/main/xiaozhi-server/core/handle/helloHandle.py:41-72` |
| TLS | 双栈：mongoose TLS1.3（xh-ota）/ mbedTLS TLS1.2 纯 RSA（tenclass） | 单栈 mbedTLS，常见 TLS1.2 全套件 | `ota.c:95-98`；`ota_http.c:916-922` |
| Client-Id | 小智系后台派生 UUID v4（MAC 确定性映射），否则 MAC | 通常 MAC 或 eFuse UUID | `ota.c:168-220` |
| 鉴权 | WSS 头 `Authorization: Bearer <ota token>`，无 HMAC 激活 | OTA 激活可带 HMAC（eFuse 密钥） | `mongoose_protocol.c:434-443`；`ota.c:745-746` |
| 配网 | BLE GATT 0xFFC0 + 微信小程序二维码 + 可选 autoBind/bindCode | BLE 配网 / AP 热点（ESP32 常见 ESP-BLE-Prov） | `net_ble_prov.c:28-60` |
| 显示 | ST7789 240×240 + LVGL + 外挂字库 `font.bin` | 常见 SPI LCD/无屏 | `board_config.h:63-75`；`xh_font_paths.h:38` |
| OTA 载具 | `.fwpkg`（fwpkg 压缩包）或 `_ota.bin`，落到 LittleFS 再 `uapi_upg_write_package_sync`；可选 A/B（默认关） | 常见 `_ota.bin` 直写分区 | `ota_fw_upgrade.c:1180-1270`；`config.gni:32` |
| 存储 | 外挂 16MB NorFlash + LittleFS `/system/config.json`；SE/KB 走 NVS 0x1001 | NVS 分区 | `settings.c:83`、`:290-330` |
| 内存 | SRAM 606KB，WS_TLS 聚合上限 2048B、`MG_IO_SIZE=4096` | 通常 512KB~8MB PSRAM，可接大帧 | `产品概述.md:9`；`ws_tls_client.c:45-55` |

---

## 9. 关键风险与验证建议（服务端侧）

1. **必须双 TLS 策略**：若你的服务端是十类/atomvoice 小智后台，必须同时提供 TLS1.2（纯 RSA）与 OTA/字库 HTTPS；若自建 xh-ota 风格后台，则必须 TLS1.3 + ECDHE-RSA。
2. **hello 不要下发 mcp 工具列表**：设备不声明 mcp，`send_mcp_initialize_message` 即便下发，设备也不会处理（无 mcp 回调）；下发了只会占用 2048B 聚合缓冲。
3. **不要在 stop 后立即切断会话**：设备 VAD 段结束发 stop，但可能仍有 1~2 帧在途音频；建议 stop 后保留 ≥200ms 收尾窗口。
4. **客户端 ID 必须稳定**：设备端由 Flash ID 派生（`ota_make_client_id`），服务端按 Client-Id 归档设备；更换 Flash/烧录擦除会导致设备被当成新设备。
5. **激活码流程**：`cfg autoBind` 依赖 `/activate` 返回 6 位数字激活码（`net_ble_prov.c:340-352`），服务端要保证 `activation.code` 是 6 位纯数字；`alreadyBound` 依赖「有 ws 配置且无 activation」的判定。

---

*本文所有 `file:line` 均基于当前工作区快照（`xiaohong` v2.1.12 构建标识见 `main.c:179`；`FW_VERSION=0x030001` 见 `xiaohong/BUILD.gn:34`）。*
