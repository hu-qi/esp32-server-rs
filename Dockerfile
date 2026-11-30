# syntax=docker/dockerfile:1

# ---------------------------------------------------------------------------
# 构建阶段：rust:1-bookworm（glibc，与运行阶段 debian:bookworm-slim 一致，
# 避免 static/musl 带来的 TLS 与 DNS 行为差异）
# ---------------------------------------------------------------------------
FROM rust:1-bookworm AS builder

WORKDIR /build

# reqwest 默认启用 native-tls，openssl-sys 需要系统 OpenSSL 头与 pkg-config；
# 缺了会在构建阶段报 "Could not find directory of OpenSSL installation"。
RUN apt-get update \
 && apt-get install -y --no-install-recommends pkg-config libssl-dev \
 && rm -rf /var/lib/apt/lists/*

# 1) 先只拷入清单文件并生成"空实现"，让 cargo 把第三方依赖编译完并留在镜像层里。
#    源码变更时这一层可直接命中缓存，只有 xz-* 自身需要重编。
COPY Cargo.toml Cargo.lock ./
COPY crates/xz-core/Cargo.toml     crates/xz-core/
COPY crates/xz-protocol/Cargo.toml crates/xz-protocol/
COPY crates/xz-provider/Cargo.toml crates/xz-provider/
COPY crates/xz-server/Cargo.toml   crates/xz-server/

RUN set -eux; \
    for c in xz-core xz-protocol xz-provider xz-server; do mkdir -p "crates/$c/src"; done; \
    for c in xz-core xz-protocol xz-provider; do : > "crates/$c/src/lib.rs"; done; \
    : > crates/xz-server/src/lib.rs; \
    printf 'fn main() {}\n' > crates/xz-server/src/main.rs

# 只编译依赖（workspace 自身为空壳，编译很快）。失败不影响后续真实构建，
# 但空壳本身必须可编译，所以这里不加 `|| true`，让依赖层问题当场暴露。
RUN --mount=type=cache,target=/usr/local/cargo/registry \
    --mount=type=cache,target=/build/target \
    cargo build --release --locked --bin xiaozhi-rs

# 2) 拷入真实源码并构建。依赖已在缓存/上一层编译完成，此处只编 workspace crate。
COPY crates ./crates

# cargo 以 mtime 判断新鲜度：上一层空壳产物的时间戳比刚 COPY 进来的源码新，
# 不显式 touch 就会把真源码当作"已编译"直接沿用空壳二进制（镜像启动即退出码 0，
# /healthz 永远不会监听，CI 冒烟会抓到）。touch 强制重编 workspace crate，
# 依赖层缓存不受影响。
RUN --mount=type=cache,target=/usr/local/cargo/registry \
    --mount=type=cache,target=/build/target \
    find crates -type f \( -name '*.rs' -o -name 'Cargo.toml' \) -exec touch {} + && \
    cargo build --release --locked --bin xiaozhi-rs && \
    install -m 0755 target/release/xiaozhi-rs /usr/local/bin/xiaozhi-rs

# ---------------------------------------------------------------------------
# 运行阶段：只含二进制 + CA 证书 + curl（供容器 healthcheck 使用）
# ---------------------------------------------------------------------------
FROM debian:bookworm-slim AS runtime

# ca-certificates：出站 HTTPS（LLM/TTS 等 provider）必需，缺失会表现为
# "certificate verify failed" 而不是连接失败，排错成本高，必须预装。
# libssl3：reqwest 的 native-tls 动态链接 OpenSSL 3，debian 基础镜像虽有，仍显式保留。
# curl：供 Dockerfile HEALTHCHECK 与 compose healthcheck 调用 /healthz。
RUN apt-get update \
 && apt-get install -y --no-install-recommends ca-certificates libssl3 curl \
 && rm -rf /var/lib/apt/lists/*

# 非 root 运行：固定 UID/GID 10001，便于宿主机挂载目录授权。
RUN groupadd --gid 10001 app \
 && useradd --uid 10001 --gid 10001 --no-create-home --shell /usr/sbin/nologin app

WORKDIR /app

COPY --from=builder /usr/local/bin/xiaozhi-rs /usr/local/bin/xiaozhi-rs
# 内置一份默认配置（compose 会以 ./config:/app/config 覆盖挂载）。
COPY config/config.yaml /app/config/config.yaml

USER 10001:10001

# 8000 = WS 对话通道（server.port），8003 = OTA/HTTP（server.http_port）
EXPOSE 8000 8003

ENV RUST_LOG=info

# 与 compose 中的 healthcheck 保持一致，两者都以 8003/healthz 为准。
HEALTHCHECK --interval=30s --timeout=5s --start-period=10s --retries=3 \
    CMD curl -fsS http://127.0.0.1:8003/healthz || exit 1

# 与 main.rs 语义一致：第一个参数是配置文件路径。
ENTRYPOINT ["/usr/local/bin/xiaozhi-rs"]
CMD ["/app/config/config.yaml"]