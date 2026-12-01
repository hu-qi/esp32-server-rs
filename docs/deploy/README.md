# 部署指南（Docker Compose + TLS 反向代理）

目标：在一台有公网域名的 Linux 主机上，用 `docker compose up -d` 起服务，让 ESP32 小智 / 小鸿 WS63
设备通过 **`wss://`** 正常接入。

> 设备端固件是已发布的第三方客户端，不能改代码。本文所有"必须"项都来自设备硬约束，
> 详见 [`docs/contracts/PROTOCOL_CONTRACT.md`](../contracts/PROTOCOL_CONTRACT.md)。

---

## 0. 前置条件（缺一不可）

| 项 | 要求 | 为什么 |
|---|---|---|
| 公网域名 | 如 `api.example.com`，A/AAAA 记录指向本机 | OTA 下发的 `websocket.url` 必须是设备可达地址 |
| TLS 证书 | 与域名匹配的有效证书（Let's Encrypt 或商业证书） | 设备走 `wss://`，无证书则握手失败 |
| 端口 | 80/443 对公网开放；8000/8003 **不必**对公网开放 | TLS 由反代终止，后端只被反代访问 |
| TLS 版本 | **同时启用 TLS 1.2 与 1.3**；TLS1.3 不得裁掉 CHACHA20 | 小鸿按 OTA/WS URL 是否命中判据子串分流：命中（第一代 `tenclass`/`atomvoice`/`/xiaozhi/`，SE 仅 `atomvoice`）走 mbedTLS **TLS1.2 + 静态 RSA**；未命中走 mongoose 内建 **TLS1.3**（ClientHello 只发 `TLS_CHACHA20_POLY1305_SHA256`）。自建域名通常走后者。详见 `docs/knowledge/03-xiaohong-device-integration.md` §5.1 |
| 主机资源 | ≥ 2 vCPU / 2 GB 内存（镜像限 1g） | Rust release 二进制 + 音频链路余量 |

证书自动签发（certbot / caddy 自动 HTTPS）不在本仓库范围内，请按所选反代自行准备。

---

## 1. 启动服务

```bash
git clone https://github.com/hu-qi/esp32-server-rs.git
cd esp32-server-rs

# 1) 改配置：至少把 server.websocket 改成公网 wss 地址（见第 3 节，必做）
vi config/config.yaml

# 2) 起服务（本地构建）
docker compose up -d --build

# 3) 确认容器 healthy（healthcheck 探 8003/healthz）
docker compose ps
```

`docker compose ps` 的 `STATUS` 应显示 `Up ... (healthy)`。

直接使用已发布镜像（无需本地编译）：

```bash
docker pull ghcr.io/hu-qi/esp32-server-rs:latest
# 把 compose.yml 中的 build: 段删掉，或直接 docker run：
docker run -d --name xiaozhi-rs --restart unless-stopped \
  -p 8000:8000 -p 8003:8003 \
  -v "$PWD/config:/app/config:ro" \
  ghcr.io/hu-qi/esp32-server-rs:latest /app/config/config.yaml
```

端口含义：

| 端口 | 用途 | 对公网 |
|---|---|---|
| 8000 | WS 对话通道（`server.port`） | 否，仅反代可达 |
| 8003 | OTA 接口 + `/healthz`（`server.http_port`） | 否，仅反代可达 |

---

## 2. 反代示例（二选一）

两个端口都要能被反代到：`/xiaozhi/ota/`、`/healthz` → 8003；`/xiaozhi/v1/` → 8000。
**WebSocket 必须带 `Upgrade` / `Connection` 头，否则设备握手会 400/断连。**

### 2.1 nginx

```nginx
# /etc/nginx/conf.d/xiaozhi.conf
map $http_upgrade $connection_upgrade {
    default upgrade;
    ''      close;
}

server {
    listen 80;
    server_name api.example.com;
    return 301 https://$host$request_uri;
}

server {
    listen 443 ssl;
    http2 on;
    server_name api.example.com;

    ssl_certificate     /etc/letsencrypt/live/api.example.com/fullchain.pem;
    ssl_certificate_key /etc/letsencrypt/live/api.example.com/privkey.pem;
    # 小鸿两代固件按 URL 判据分流：命中判据走 TLS1.2 静态 RSA，未命中走 TLS1.3+CHACHA20。
    # 因此同时保留 1.2/1.3；若设备 OTA URL 含 atomvoice（或第一代含 /xiaozhi/），
    # 还需在 ssl_ciphers 中保留静态 RSA 套件（OpenSSL 名称如 AES128-GCM-SHA256/AES256-GCM-SHA384），
    # 且 TLS1.3 的 CHACHA20 不得被裁掉。
    ssl_protocols       TLSv1.2 TLSv1.3;

    # OTA：设备上电第一个请求，GET/POST 都要放行
    location /xiaozhi/ota/ {
        proxy_pass http://127.0.0.1:8003;
        proxy_set_header Host              $host;
        proxy_set_header X-Forwarded-For   $proxy_add_x_forwarded_for;
        proxy_set_header X-Forwarded-Proto $scheme;
    }

    # 探活（外部监控用）
    location = /healthz {
        proxy_pass http://127.0.0.1:8003;
        proxy_set_header Host $host;
    }

    # WS 对话通道
    location /xiaozhi/v1/ {
        proxy_pass http://127.0.0.1:8000;
        proxy_http_version 1.1;
        proxy_set_header Upgrade    $http_upgrade;
        proxy_set_header Connection $connection_upgrade;
        proxy_set_header Host       $host;
        proxy_set_header X-Forwarded-For   $proxy_add_x_forwarded_for;
        proxy_set_header X-Forwarded-Proto $scheme;
        # 长连接：设备空闲超时由服务端配置（默认 120s），反代超时必须更长
        proxy_read_timeout 3600s;
        proxy_send_timeout 3600s;
        proxy_buffering    off;
    }
}
```

```bash
nginx -t && systemctl reload nginx
```

### 2.2 caddy

```caddyfile
# /etc/caddy/Caddyfile
api.example.com {
    # Caddy 自动申请证书；tls 内协议默认含 TLS1.2 + 1.3。
    # 注意：Caddy/Go 不支持静态 RSA 密钥交换，仅适用于 URL 未命中判据（走 TLS1.3）的小鸿；
    # 若设备 OTA URL 含 atomvoice（或第一代含 /xiaozhi/），请改用 nginx + 静态 RSA 套件。
    handle /xiaozhi/v1/* {
        reverse_proxy 127.0.0.1:8000
    }
    # OTA 与 /healthz 走 8003；Caddy 自动处理 Upgrade 头
    handle {
        reverse_proxy 127.0.0.1:8003
    }
}
```

```bash
caddy validate --config /etc/caddy/Caddyfile && systemctl reload caddy
```

---

## 3. 配置 OTA 下发的 `websocket.url`（最容易踩的坑）

`server.websocket` 为空（`null`）时，服务端会**按请求 Host 自动拼** `ws://{host}:8000/xiaozhi/v1/`。
在反向代理 + TLS 场景下这个值**是错的**（`ws://` 且端口不对），设备会连不上。

因此必须显式配置公网地址：

```yaml
server:
  ip: 0.0.0.0
  port: 8000
  http_port: 8003
  websocket: "wss://api.example.com/xiaozhi/v1/"   # ← 必须是公网 wss，且以 / 结尾
```

改完重启：

```bash
docker compose restart xiaozhi
```

验证下发值：

```bash
curl -s -H 'device-id: aa:bb:cc:dd:ee:ff' https://api.example.com/xiaozhi/ota/ | grep -o '"url":"[^"]*"'
# 期望："url":"wss://api.example.com/xiaozhi/v1/"
```

---

## 4. 端到端验收

```bash
# 健康检查（直连后端）
curl -fsS http://127.0.0.1:8003/healthz
# {"status":"ok","version":"0.1.0","uptime_secs":12}

# 走公网反代的 OTA
curl -s -H 'device-id: aa:bb:cc:dd:ee:ff' -H 'user-agent: xiaohong-ota/1.0' \
  https://api.example.com/xiaozhi/ota/ | head -c 400

# 黑盒脚本：healthz + OTA GET/POST + WS 握手（101）
BASE_HTTP=https://api.example.com WS_URL=wss://api.example.com/xiaozhi/v1/ tests/e2e/run.sh
```

最后一步 `PASS: 4 项检查全部通过` 即部署成功。

---

## 5. 排错

| 现象 | 原因 | 处理 |
|---|---|---|
| 容器 `unhealthy`，日志 `No such file or directory (os error 2)` | 配置路径不对 | compose 的 `command` 必须是 `/app/config/config.yaml`，且 `./config` 已挂载 |
| 设备 WS 握手失败 / 反复重连 | OTA 下发了 `ws://` 或错误端口 | 检查第 3 节 `server.websocket` 是否为公网 `wss://` |
| `wss://` 握手超时、nginx 无日志 | 只开了 TLS 1.3 | `ssl_protocols` 加上 `TLSv1.2`（小鸿硬约束） |
| 浏览器能连、设备连不上 | 反代缺 `Upgrade`/`Connection` 头 | 按第 2 节补 `map` + 两个 `proxy_set_header` |
| 连接约 1 分钟即断 | 反代 `proxy_read_timeout` 太短 | 调到 ≥ 3600s，且大于 `close_connection_no_voice_time` |
| 日志 `certificate verify failed` | 运行镜像缺 CA 证书 | 官方镜像已装 `ca-certificates`；自建镜像务必补上 |
| `docker compose ps` 显示 `unhealthy` 但服务可用 | healthcheck 的 curl 缺失/端口写错 | 探活地址必须是 `http://127.0.0.1:8003/healthz` |
| 设备收到 `mqtt` 配置但连不上 | 配置了 `mqtt_gateway` 但网关未部署 | 单机部署时保持 `mqtt_gateway: null` |
| 挂载配置后启动失败 `Permission denied` | 容器以 UID 10001 运行，配置文件不可读 | `chmod 644 config/config.yaml`（目录 755） |

查看日志：

```bash
docker compose logs -f --tail=200 xiaozhi
```

---

## 6. 镜像发布（维护者）

CI 的 `image` job 规则：

- **Pull Request / main push**：只构建镜像并**冒烟运行**（起容器 → `tests/e2e/run.sh` 验
  healthz / OTA GET+POST / WS 握手），不推送（防止污染 registry）。
- **`v*` tag**（如 `v1.0.0`）：构建并推送 `ghcr.io/hu-qi/esp32-server-rs`，同时打
  `1.0.0`、`1.0`、`sha-<commit>` 等 tag。tag 走推送路径，不再本地载入镜像跑冒烟。

```bash
git tag v1.0.0 && git push origin v1.0.0
```

**外部前置条件**：仓库 Actions 的 `GITHUB_TOKEN` 需要 `packages: write` 权限
（workflow 已声明 `permissions: packages: write`）。若组织策略禁用了该权限，
推送会 403，需维护者在 GitHub 的 Actions 设置中放行，或改用具备 `write:packages` 的 PAT。

首次推送后，在 GitHub → Packages 中把包可见性设为 Public（或让部署机 `docker login ghcr.io`），
否则匿名 `docker pull` 会失败。