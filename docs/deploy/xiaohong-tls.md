# 小鸿 AI 设备的 WSS/TLS 部署说明

> 面向部署 `esp32-server-rs` 并让**小鸿（OpenHarmony / WS63 / CI1302）**直连的运维与开发同学。
> 结论依据：设备端固件 `file:line` 见 [`docs/knowledge/03-xiaohong-device-integration.md`](../knowledge/03-xiaohong-device-integration.md)（§5、§8.1 第 1/2/3/4 条）。

## 1. 一句话结论

小鸿两代固件按 **URL 是否命中判据子串**分流到两条 TLS 通路，服务端要**同时**满足：

- **命中判据**（第一代 `tenclass`/`atomvoice`/`/xiaozhi/`；SE 仅 `atomvoice`）→
  mbedTLS **TLS1.2 + 静态 RSA**（`TLS_RSA_WITH_*`）；
- **未命中**（自有域名、`/xiaohong/...`）→ mongoose 内建 **TLS1.3**，且 ClientHello
  **只发 `TLS_CHACHA20_POLY1305_SHA256`**。

因此：同时启用 TLS1.2/1.3；TLS1.3 不得裁掉 CHACHA20；TLS1.2 侧要保留静态 RSA 套件。
只开其一，都会有设备代际连不上。

## 2. 为什么必须是这个组合

设备端是双 TLS 栈，判据函数 `ota_url_needs_tls12()`（`ota/ota.c:101-115`）按 URL 子串命中
`tenclass` / `atomvoice` / `/xiaozhi/` 三条之一决定走哪条栈：

| 通路 | 库 | 协议/套件 | 触发条件 |
|---|---|---|---|
| 小智系后台（语音 WSS、OTA） | SDK 自建 mbedtls 3.1.0 | **TLS 1.2 + 纯 RSA** | URL 含 `tenclass`/`atomvoice`/`/xiaozhi/` |
| 自建域名 / xh-ota 类后台 | mongoose 内建 TLS | TLS 1.3，仅 `TLS_CHACHA20_POLY1305_SHA256` | URL 不含上述子串 |

原因是硬性的：

- mongoose 内建 TLS **只实现 TLS 1.3**（`BUILD.gn:193-201`），小智系后台只支持 TLS 1.2 ⇒ 直连收 `alert 70`；
- 但 ELF 实际链接的 mbedtls 把 **ECDHE-RSA 套件 `#undef` 掉了**（`BUILD.gn:229-231`、`tls_mbed.h:24-60`），恰好保留了**纯 RSA** 套件。

所以：**本仓库默认 WS 路径 `/xiaozhi/v1/` 对第一代固件命中判据（TLS1.2 静态 RSA），对 SE 不命中（TLS1.3）；两种代际都要能连，就必须两条通路同时提供。**

### 为什么不用 rustls

rustls 不实现 `TLS_RSA_WITH_*`（静态 RSA 密钥交换）套件，实测无法与只支持纯 RSA 的小鸿握手。
本仓库因此用 `openssl` + `tokio-openssl` 终结 TLS，并**显式**把静态 RSA 套件加回 cipher list
（`crates/xz-server/src/tls.rs::DEFAULT_CIPHER_LIST`）。

`native-tls` 虽然也是 OpenSSL 后端，但它不暴露 cipher list 与协议版本上下限，无法完成这件事。

## 3. 方案 A：服务端内置 TLS 监听（推荐，单进程）

`config/config.yaml`：

```yaml
server:
  port: 8000
  http_port: 8003
  tls:
    enabled: true
    cert: /etc/xz/fullchain.pem   # PEM 证书链，必须含中间证书
    key: /etc/xz/privkey.pem      # PEM 私钥
    min_version: "1.2"            # 只接受 1.2 / 1.3；不要填 1.3
    cipher_list: null             # 只作用于 ≤TLS1.2；留空即用内置「静态 RSA + ECDHE」清单
```

要点：

- `cert` 必须是**完整链**（叶子 + 中间证书），只放叶子证书会让设备因「链不完整」握手失败；
- 私钥与证书必须匹配，否则启动期 `check_private_key()` 直接报错（宁可不启动，也不起一个设备连不上的端口）；
- 启用后 WS 端口即 WSS；OTA 端口（`http_port`）仍是 HTTP/HTTPS 由反代决定——**OTA 与 WSS 必须是同一个公网域名**，
  否则设备按 OTA 下发的 `websocket.url` 连另一台机器。
- 未显式配置 `server.websocket` 时，OTA 会按 `server.tls.enabled` 自动下发 `wss://<host>:<port>/xiaozhi/v1/`；
  若显式配置（例如域名与 OTA 主机不同），必须自己写成 `wss://<证书 SAN 域名>/xiaozhi/v1/`，否则小鸿 `ws_tls` 拒绝明文。

内置监听默认包含的套件（顺序即优先级）：

```
ECDHE-RSA-AES128-GCM-SHA256:ECDHE-RSA-AES256-GCM-SHA384:ECDHE-RSA-AES128-SHA256:ECDHE-RSA-AES256-SHA384:
AES128-GCM-SHA256:AES256-GCM-SHA384:AES128-SHA256:AES256-SHA256:AES128-SHA:AES256-SHA
```

后半段（`AES*-SHA*`，无 `ECDHE` 前缀）就是**静态 RSA** 套件，是小鸿唯一能用的一组。
自建 cipher list 时**不要删掉它们**，否则设备立刻无法握手。

> 该清单只控制 **≤TLS1.2** 的套件。TLS1.3 的套件由 OpenSSL 默认 `ciphersuites` 决定
> （默认含 `TLS_CHACHA20_POLY1305_SHA256`），`cipher_list` 既裁不掉也补不了；覆盖
> 「TLS1.3 + CHACHA20」通路靠的是**不限制 TLS1.3 默认套件**，而非改写此清单。

## 4. 方案 B：nginx 反向代理终结 TLS

适合已有网关、或不想给服务进程证书权限的场景。服务端保持明文（`tls.enabled: false`），
由 nginx 在 443 上终结 TLS 并转发到 `127.0.0.1:8000`：

```nginx
server {
    listen 443 ssl;
    server_name voice.example.com;

    ssl_certificate     /etc/nginx/certs/fullchain.pem;
    ssl_certificate_key /etc/nginx/certs/privkey.pem;

    # 关键：允许 TLS 1.2，并保留纯 RSA 套件
    ssl_protocols TLSv1.2 TLSv1.3;
    # OpenSSL 3 的默认安全级别会禁用 SHA1-MAC 的套件；小鸿需要 AES128-SHA 时用 @SECLEVEL=1
    ssl_ciphers ECDHE-RSA-AES128-GCM-SHA256:ECDHE-RSA-AES256-GCM-SHA384:AES128-GCM-SHA256:AES128-SHA256:AES128-SHA:AES256-SHA:@SECLEVEL=1;
    ssl_prefer_server_ciphers on;

    location /xiaozhi/v1/ {
        proxy_pass http://127.0.0.1:8000;
        proxy_http_version 1.1;
        proxy_set_header Upgrade $http_upgrade;
        proxy_set_header Connection "upgrade";
        proxy_set_header Host $host;
        # 设备侧 server hello 只有 10s 预期待，不要让代理缓冲拖长握手
        proxy_buffering off;
        proxy_read_timeout 300s;
    }

    # OTA 与 WSS 同域名，否则设备会连到另一台机器
    location /xiaozhi/ota/ {
        proxy_pass http://127.0.0.1:8003;
        proxy_set_header Host $host;
    }
}
```

若 `openssl s_client` 报告 `no shared cipher` 且确认 cipher 名正确，通常是 OpenSSL 3 的安全级别拦住
SHA1-MAC 套件，需要给该 server 加 `ssl_ciphers ...:@SECLEVEL=1`（或改用带 `-SHA256` 的静态 RSA 套件）。

## 5. 证书链：设备只认 3 根根 CA

设备内嵌的根 CA 只有（`xh_tls.c:34-71`）：

1. **ISRG Root X1**（Let's Encrypt 现行根）
2. **DigiCert Global Root G2**
3. **Certum Trusted Network CA**

并且 `skip_verification = 0`、严格校验主机名（`xh_tls.c:255`、`tls_mbed.c:364`）。因此：

- 证书必须由上述三条链之一签发；**自签证书、内网 CA 一律不可用**；
- Let's Encrypt 的 **ISRG Root X1 交叉签名**链要完整下发（叶子 → R3/R10 → ISRG Root X1）；
- 证书的 SAN 必须**精确匹配** OTA 下发的 `websocket.url` 主机名（不能是 IP，不能用其它域名）；
- 过期/吊销都会导致握手失败，设备侧只表现为「连接失败」，日志在服务端 TLS 握手阶段。

## 6. 验证命令（部署后必做）

```bash
# 1) 协议版本 + 纯 RSA 套件能否协商（模拟小鸿的能力边界）
openssl s_client -connect voice.example.com:443 -tls1_2 -cipher AES128-SHA \
  -servername voice.example.com </dev/null 2>&1 | grep -E "Protocol|Cipher|Verify return code"
# 期望：Protocol = TLSv1.2、Cipher = AES128-SHA（或 AES256-SHA）、Verify return code = 0

# 2) 只看协议版本是否包含 TLS1.2（不能只有 TLS1.3）
openssl s_client -connect voice.example.com:443 </dev/null 2>&1 | grep "Protocol"

# 3) 证书链是否完整（叶子 + 中间证书都要出现）
openssl s_client -connect voice.example.com:443 -showcerts </dev/null 2>&1 | grep -c "BEGIN CERTIFICATE"
# 期望 >= 2

# 4) 证书 SAN 是否与 OTA 下发的 WS 域名一致
openssl s_client -connect voice.example.com:443 -servername voice.example.com </dev/null 2>/dev/null \
  | openssl x509 -noout -subject -ext subjectAltName

# 5) OTA 下发的地址是不是同一个域名（别把设备引到别的机器）
curl -s -H 'Device-Id: aa:bb:cc:dd:ee:ff' https://voice.example.com/xiaozhi/ota/ | python3 -m json.tool

# 6) 服务端日志里必须能看到握手结果（tls.rs 会打印 version / cipher）
#    注意：默认日志级别只输出 error，必须显式开 info，否则诊断信息全部不可见
RUST_LOG=info,xz_server=info ./target/release/xiaozhi-rs config/config.yaml
#    want: "TLS 握手完成" version="TLSv1.2" cipher="AES128-SHA"
#    want: "收到设备 hello，按设备声明判定能力" hello_handshake_ms=...
```

## 7. 常见故障对照

| 现象 | 原因 | 处理 |
|---|---|---|
| 设备一直连不上，服务端无握手日志 | 只开了 TLS 1.3 | `min_version: "1.2"`，并确认 cipher list 含静态 RSA |
| 握手日志出现 `no shared cipher` | cipher list 删掉了纯 RSA 套件 / OpenSSL 安全级别过高 | 保留 `AES128-SHA` 等静态套件，必要时 `@SECLEVEL=1` |
| 握手失败在证书校验 | 链不完整或根 CA 不在设备内嵌的 3 根里 | 用 DigiCert G2 / ISRG X1 / Certum 链，且下发中间证书 |
| 主机名不匹配 | 证书 SAN 与 OTA 下发的域名不一致 | 让 OTA 的 `server.websocket` / `Host` 与证书 SAN 完全一致 |
| 设备收到 502/断连 | 反代开了 buffering 或 WS upgrade 头没配对 | `proxy_buffering off` + `Upgrade`/`Connection` 头 |
| 能连但 hello 超时 | server hello 超出 10s（设备 500×20ms） | 先确认 `RUST_LOG=info`，再看 `crates/xz-server/src/ws.rs` 的 `hello_handshake_ms` 日志 |
| 日志里什么都看不到 | 日志级别缺省只输出 error | 用 `RUST_LOG=info,xz_server=info` 启动 |
| 消息被 Close(1009) 断开 | 单条消息超设备上限（未声明 mcp 的聚合 2048B、声明 mcp 的 ESP32 8192B；单帧 4096B；发送 8192B） | 见日志里的 `kind`/`len`/`limit` 字段，缩减下发 payload |

## 8. 相关代码与测试

| 关注点 | 代码 | 测试 |
|---|---|---|
| 套件清单常量 | `crates/xz-server/src/tls.rs::DEFAULT_CIPHER_LIST` | `tls::tests::default_cipher_list_covers_static_rsa_and_ecdhe` |
| acceptor 构造（缺文件必须报错） | `tls::build_acceptor` | `tls::tests::build_acceptor_fails_loudly_on_missing_files` |
| TLS1.2 + 纯 RSA 真实握手 | `tls::TlsListener` | `tls::tests::acceptor_negotiates_tls12_with_static_rsa_only_client` |
| 只开 1.3 时设备连不上 | `SslVersion::TLS1_3` 分支 | `tls::tests::tls13_only_acceptor_rejects_tls12_client` |
| 配置缺省关闭 | `xz-core` `TlsConfig` | `xz_core::config::tests::tls_is_disabled_by_default` |

> 本节内容与 [`docs/contracts/PROTOCOL_CONTRACT.md`](../contracts/PROTOCOL_CONTRACT.md) §F3 同口径，改动需双向同步。
