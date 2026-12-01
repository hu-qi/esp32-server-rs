//! 可选的原生 TLS（WSS）监听。
//!
//! # 为什么同时需要 TLS1.2 静态 RSA 与 TLS1.3
//!
//! 小鸿两代固件按 **URL 是否命中判据子串**选择 TLS 后端（`docs/knowledge/03` §5.1）：
//! - 命中判据（第一代 `tenclass`/`atomvoice`/`/xiaozhi/`；SE 仅 `atomvoice`）→
//!   SDK 自建 mbedtls 3.1.0。其 ECDHE-RSA 套件被 `#undef` 掉
//!   （`BUILD.gn:229-231`、`tls_mbed.h:24-60`），只剩 **静态 RSA**（`TLS_RSA_WITH_*`）
//!   且只支持 **TLS1.2**；
//! - 未命中（自有域名、`/xiaohong/...`）→ mongoose 内建 TLS，只实现 **TLS1.3**，
//!   ClientHello 仅发 `TLS_CHACHA20_POLY1305_SHA256`（`ota.c:75-99`）。
//! 依据见 `docs/knowledge/03-xiaohong-device-integration.md` §5、§5.1 与 §8.1。
//!
//! `rustls` 不实现静态 RSA 套件，因此 TLS 终结只能用 OpenSSL；这也是本仓库
//! 直接依赖 `openssl` / `tokio-openssl` 而不是 rustls 的唯一原因。
//! `native-tls` 虽然也是 OpenSSL 后端，但它不暴露 cipher list 与协议版本上下限，
//! 无法把「纯 RSA 套件」显式加回来，所以这里直接用 OpenSSL 绑定。
//!
//! # 缺省行为
//!
//! `server.tls.enabled` 缺省 `false`：监听行为与改动前完全一致（明文）。
//! 未编译 `tls-openssl` 特性时启用 TLS 会得到明确错误，而不是静默降级成明文
//! （AGENTS.md §3「不要静默降级」）。

use std::net::SocketAddr;
use std::pin::Pin;
use std::time::Duration;

use axum::Router;
use openssl::ssl::{Ssl, SslAcceptor, SslFiletype, SslMethod, SslVersion};
use tokio::net::{TcpListener, TcpStream};
use tracing::{info, warn};
use xz_core::config::TlsConfig;

/// 服务端 cipher list（仅作用于 ≤TLS1.2）。
///
/// 前半是常规 ECDHE 套件（供 ESP32、浏览器、其它现代客户端），**后半是静态 RSA 套件**
/// ——小鸿 mbedTLS 去掉 ECDHE-RSA 后只剩这些：
/// `TLS_RSA_WITH_AES_128_GCM_SHA256`(AES128-GCM-SHA256)、
/// `TLS_RSA_WITH_AES_128_CBC_SHA`(AES128-SHA) 等。
/// 只保留现代强套件会让小鸿**握手直接失败**，因此必须显式列全。
///
/// 注意：`set_cipher_list` **只影响 TLS1.2 及以下**；TLS1.3 的套件由 OpenSSL 默认
/// `ciphersuites` 决定（默认含 `TLS_CHACHA20_POLY1305_SHA256`）。因此本清单既不能
/// 裁掉、也不能补上 TLS1.3 的 CHACHA20——覆盖第二条通路靠的是不限制 TLS1.3 默认套件。
pub const DEFAULT_CIPHER_LIST: &str = concat!(
    // ECDHE-RSA（常规客户端优先）
    "ECDHE-RSA-AES128-GCM-SHA256:",
    "ECDHE-RSA-AES256-GCM-SHA384:",
    "ECDHE-RSA-AES128-SHA256:",
    "ECDHE-RSA-AES256-SHA384:",
    // 静态 RSA（小鸿 mbedTLS 唯一可用的一组）
    "AES128-GCM-SHA256:",
    "AES256-GCM-SHA384:",
    "AES128-SHA256:",
    "AES256-SHA256:",
    "AES128-SHA:",
    "AES256-SHA",
);

/// TLS 监听相关错误。
#[derive(Debug, thiserror::Error)]
pub enum TlsBuildError {
    #[error("TLS 配置错误: {0}")]
    Config(String),
    #[error("OpenSSL 初始化失败: {0}")]
    Openssl(#[from] openssl::error::ErrorStack),
}

/// 按配置构造 OpenSSL acceptor。
///
/// 关键点：
/// - 用 `mozilla_intermediate_v5` 打底（已设最低版本 TLS1.2、关闭压缩与重协商隐患），
///   但它的套件清单按「排除静态 RSA」设计，**必须再用 [`DEFAULT_CIPHER_LIST`] 覆盖**；
/// - `server.tls.min_version` 只接受 `1.2` / `1.3`，由 [`TlsConfig::validate`] 把关；
/// - 证书链文件必须含中间证书：设备内嵌根 CA 只有 3 根（ISRG X1 / DigiCert Global Root G2 /
///   Certum Trusted Network CA），且严格校验主机名（`xh_tls.c:34-71`、`:255`）。
pub fn build_acceptor(cfg: &TlsConfig) -> Result<SslAcceptor, TlsBuildError> {
    cfg.validate()
        .map_err(|e| TlsBuildError::Config(e.to_string()))?;
    let cert = cfg
        .cert
        .as_deref()
        .ok_or_else(|| TlsBuildError::Config("缺少 server.tls.cert".into()))?;
    let key = cfg
        .key
        .as_deref()
        .ok_or_else(|| TlsBuildError::Config("缺少 server.tls.key".into()))?;

    let mut builder = SslAcceptor::mozilla_intermediate_v5(SslMethod::tls())?;
    // 覆盖为「含静态 RSA」的清单：这是小鸿能握手的前提。
    builder.set_cipher_list(cfg.cipher_list.as_deref().unwrap_or(DEFAULT_CIPHER_LIST))?;
    if cfg.min_version == "1.3" {
        warn!(
            "server.tls.min_version=1.3：命中判据子串的小鸿（第一代 /xiaozhi/ 等、\
             SE atomvoice）走 mbedTLS TLS1.2，将被拒绝；需要兼容这些 URL 时请改为 \"1.2\""
        );
        builder.set_min_proto_version(Some(SslVersion::TLS1_3))?;
    }
    builder.set_certificate_chain_file(cert)?;
    builder.set_private_key_file(key, SslFiletype::PEM)?;
    builder.check_private_key()?;
    Ok(builder.build())
}

/// 把 [`TcpListener`] 包成「先做 TLS 握手再交出去」的 axum 监听器。
///
/// 握手失败只丢弃该连接并告警，**不得**让整台服务器退出——
/// 设备侧常见的失败是协议版本不符（只开 TLS1.3）或证书链不被内嵌根 CA 认可，
/// 这些都需要在日志里可诊断，同时不影响其它设备。
pub struct TlsListener {
    inner: TcpListener,
    acceptor: SslAcceptor,
}

impl TlsListener {
    pub fn new(inner: TcpListener, acceptor: SslAcceptor) -> Self {
        Self { inner, acceptor }
    }
}

impl axum::serve::Listener for TlsListener {
    type Io = tokio_openssl::SslStream<TcpStream>;
    type Addr = SocketAddr;

    async fn accept(&mut self) -> (Self::Io, Self::Addr) {
        loop {
            let (stream, addr) = match self.inner.accept().await {
                Ok(v) => v,
                Err(e) => {
                    // 与 axum 的内置监听器一致：accept 错误不能终止服务。
                    warn!(error = %e, "TCP accept 失败，稍后重试");
                    tokio::time::sleep(Duration::from_millis(100)).await;
                    continue;
                }
            };
            match handshake(self.acceptor.context(), stream).await {
                Ok(s) => return (s, addr),
                Err(e) => {
                    warn!(peer = %addr, error = %e, "TLS 握手失败（协议版本/套件/证书链），已丢弃该连接");
                    continue;
                }
            }
        }
    }

    fn local_addr(&self) -> std::io::Result<SocketAddr> {
        self.inner.local_addr()
    }
}

async fn handshake(
    ctx: &openssl::ssl::SslContextRef,
    stream: TcpStream,
) -> Result<tokio_openssl::SslStream<TcpStream>, String> {
    let ssl = Ssl::new(ctx).map_err(|e| e.to_string())?;
    let mut s = tokio_openssl::SslStream::new(ssl, stream).map_err(|e| e.to_string())?;
    Pin::new(&mut s).accept().await.map_err(|e| e.to_string())?;
    let version = s.ssl().version_str().to_string();
    let cipher = s
        .ssl()
        .current_cipher()
        .map(|c| c.name().to_string())
        .unwrap_or_default();
    if version == "TLSv1" || version == "TLSv1.1" {
        return Err(format!("协商出的协议版本过低: {version}"));
    }
    info!(version, cipher, "TLS 握手完成");
    Ok(s)
}

/// 启动 WS 监听：`server.tls.enabled` 为真时走 WSS，否则保持明文。
///
/// 未编译 `tls-openssl` 特性却启用了 TLS 时返回错误——绝不静默降级成明文，
/// 那会让设备以为拿到了 WSS 地址、实际连的是明文端口，故障更难定位。
pub async fn serve_ws(app: Router, tls: &TlsConfig, addr: SocketAddr) -> std::io::Result<()> {
    let listener = TcpListener::bind(addr).await?;
    #[cfg(feature = "tls-openssl")]
    {
        if tls.enabled {
            let acceptor = build_acceptor(tls).map_err(std::io::Error::other)?;
            info!(
                addr = %addr,
                min_version = %tls.min_version,
                "WS 监听已启用 TLS（WSS）"
            );
            return axum::serve(TlsListener::new(listener, acceptor), app).await;
        }
    }
    #[cfg(not(feature = "tls-openssl"))]
    {
        if tls.enabled {
            return Err(std::io::Error::other(
                "server.tls.enabled=true 但本二进制未编译 tls-openssl 特性；\
                 请重新编译或改用反向代理终结 TLS",
            ));
        }
    }
    info!(addr = %addr, "WS 监听为明文（未启用 TLS）");
    axum::serve(listener, app).await
}

/// 便于测试：判断某套件名是否属于静态 RSA 族。
pub fn is_static_rsa_suite(name: &str) -> bool {
    !name.starts_with("ECDHE") && !name.starts_with("DHE") && !name.starts_with("TLS_")
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::{Path, PathBuf};

    use openssl::asn1::Asn1Time;
    use openssl::hash::MessageDigest;
    use openssl::pkey::PKey;
    use openssl::rsa::Rsa;
    use openssl::ssl::{SslConnector, SslVerifyMode};
    use openssl::x509::{X509NameBuilder, X509};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    /// 生成自签名证书用于本机握手测试（不写入仓库、不含任何密钥材料）。
    fn self_signed() -> (PathBuf, PathBuf, tempfile::TempDir) {
        let dir = tempfile::tempdir().unwrap();
        let rsa = Rsa::generate(2048).unwrap();
        let key = PKey::from_rsa(rsa).unwrap();

        let mut name = X509NameBuilder::new().unwrap();
        name.append_entry_by_text("CN", "localhost").unwrap();
        let name = name.build();

        let mut builder = X509::builder().unwrap();
        builder.set_version(2).unwrap();
        builder.set_subject_name(&name).unwrap();
        builder.set_issuer_name(&name).unwrap();
        builder.set_pubkey(&key).unwrap();
        builder
            .set_not_before(&Asn1Time::days_from_now(0).unwrap())
            .unwrap();
        builder
            .set_not_after(&Asn1Time::days_from_now(1).unwrap())
            .unwrap();
        builder.sign(&key, MessageDigest::sha256()).unwrap();
        let cert = builder.build();

        let cert_path = dir.path().join("cert.pem");
        let key_path = dir.path().join("key.pem");
        std::fs::write(&cert_path, cert.to_pem().unwrap()).unwrap();
        std::fs::write(&key_path, key.private_key_to_pem_pkcs8().unwrap()).unwrap();
        (cert_path, key_path, dir)
    }

    fn tls_cfg(cert: &Path, key: &Path) -> TlsConfig {
        TlsConfig {
            enabled: true,
            cert: Some(cert.display().to_string()),
            key: Some(key.display().to_string()),
            ..Default::default()
        }
    }

    /// 契约 F3：默认套件清单必须同时含静态 RSA（小鸿）与 ECDHE（常规客户端），
    /// 且静态 RSA 项一个都不能少——少了小鸿直接握手失败。
    #[test]
    fn default_cipher_list_covers_static_rsa_and_ecdhe() {
        for required in [
            "AES128-GCM-SHA256",
            "AES256-GCM-SHA384",
            "AES128-SHA256",
            "AES256-SHA256",
            "AES128-SHA",
            "AES256-SHA",
            "ECDHE-RSA-AES128-GCM-SHA256",
        ] {
            assert!(
                DEFAULT_CIPHER_LIST.split(':').any(|c| c == required),
                "cipher list 缺少 {required}: {DEFAULT_CIPHER_LIST}"
            );
        }
        assert!(is_static_rsa_suite("AES128-SHA"));
        assert!(!is_static_rsa_suite("ECDHE-RSA-AES128-GCM-SHA256"));
    }

    /// 契约 F3：`server.tls.enabled=true` 但证书文件不存在时必须报错，
    /// 不得静默降级成明文监听。
    #[test]
    fn build_acceptor_fails_loudly_on_missing_files() {
        let cfg = TlsConfig {
            enabled: true,
            cert: Some("/nonexistent/fullchain.pem".into()),
            key: Some("/nonexistent/privkey.pem".into()),
            ..Default::default()
        };
        assert!(build_acceptor(&cfg).is_err());
        // 未启用时不做任何文件读取，配置本身也不参与监听
        let off = TlsConfig::default();
        assert_eq!(off.validate(), Ok(()));
    }

    /// 契约 F3（核心证据）：服务端 acceptor 必须能与「只支持 TLS1.2 + 纯 RSA」的
    /// 客户端完成握手——这正是小鸿 mbedTLS 的能力边界。
    #[tokio::test]
    async fn acceptor_negotiates_tls12_with_static_rsa_only_client() {
        let (cert, key, _dir) = self_signed();
        let cfg = tls_cfg(&cert, &key);
        let acceptor = build_acceptor(&cfg).expect("应能构造 acceptor");

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let mut s = handshake(acceptor.context(), stream).await.unwrap();
            s.write_all(b"ok").await.unwrap();
            s.flush().await.unwrap();
            // 留出时间让客户端读完
            tokio::time::sleep(Duration::from_millis(200)).await;
        });

        // 客户端侧模拟小鸿：只开 TLS1.2，且只允许静态 RSA 套件
        let mut b = SslConnector::builder(SslMethod::tls_client()).unwrap();
        b.set_verify(SslVerifyMode::NONE);
        b.set_min_proto_version(Some(SslVersion::TLS1_2)).unwrap();
        b.set_max_proto_version(Some(SslVersion::TLS1_2)).unwrap();
        b.set_cipher_list("AES128-SHA").unwrap();
        let connector = b.build();

        let tcp = TcpStream::connect(addr).await.unwrap();
        let ssl = connector
            .configure()
            .unwrap()
            .into_ssl("localhost")
            .unwrap();
        let mut client = tokio_openssl::SslStream::new(ssl, tcp).unwrap();
        Pin::new(&mut client)
            .connect()
            .await
            .expect("TLS1.2 + AES128-SHA(纯 RSA) 必须握手成功");

        assert_eq!(client.ssl().version_str(), "TLSv1.2", "必须协商 TLS1.2");
        let cipher = client.ssl().current_cipher().unwrap();
        assert_eq!(cipher.name(), "AES128-SHA", "必须协商纯 RSA 套件");
        assert!(is_static_rsa_suite(cipher.name()));

        let mut buf = [0u8; 2];
        client.read_exact(&mut buf).await.unwrap();
        assert_eq!(&buf, b"ok");
        server.await.unwrap();
    }

    /// 契约 F3（核心证据）：服务端 acceptor 必须能与「只支持 TLS1.3 + 仅 CHACHA20」
    /// 的客户端完成握手——这正是小鸿自有域名 / mongoose TLS 通路的能力边界
    /// （`ota.c:75-99`：ClientHello 只发 `0x0304` + `TLS_CHACHA20_POLY1305_SHA256`）。
    #[tokio::test]
    async fn acceptor_negotiates_tls13_with_chacha20_only_client() {
        let (cert, key, _dir) = self_signed();
        let cfg = tls_cfg(&cert, &key);
        let acceptor = build_acceptor(&cfg).expect("应能构造 acceptor");

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let mut s = handshake(acceptor.context(), stream).await.unwrap();
            s.write_all(b"ok").await.unwrap();
            s.flush().await.unwrap();
            tokio::time::sleep(Duration::from_millis(200)).await;
        });

        // 客户端侧模拟小鸿 mongoose 通路：只开 TLS1.3，且只允许 CHACHA20 套件。
        let mut b = SslConnector::builder(SslMethod::tls_client()).unwrap();
        b.set_verify(SslVerifyMode::NONE);
        b.set_min_proto_version(Some(SslVersion::TLS1_3)).unwrap();
        b.set_max_proto_version(Some(SslVersion::TLS1_3)).unwrap();
        b.set_ciphersuites("TLS_CHACHA20_POLY1305_SHA256").unwrap();
        let connector = b.build();

        let tcp = TcpStream::connect(addr).await.unwrap();
        let ssl = connector
            .configure()
            .unwrap()
            .into_ssl("localhost")
            .unwrap();
        let mut client = tokio_openssl::SslStream::new(ssl, tcp).unwrap();
        Pin::new(&mut client)
            .connect()
            .await
            .expect("TLS1.3 + CHACHA20 必须握手成功");

        assert_eq!(client.ssl().version_str(), "TLSv1.3", "必须协商 TLS1.3");
        let cipher = client.ssl().current_cipher().unwrap();
        assert_eq!(
            cipher.name(),
            "TLS_CHACHA20_POLY1305_SHA256",
            "必须协商 CHACHA20 套件"
        );

        let mut buf = [0u8; 2];
        client.read_exact(&mut buf).await.unwrap();
        assert_eq!(&buf, b"ok");
        server.await.unwrap();
    }

    /// 契约 F3：`min_version = 1.3` 时必须拒绝只支持 TLS1.2 的客户端
    /// （用于验证「不要把服务端配成只开 1.3」的后果是设备连不上，配置需自证）。
    #[tokio::test]
    async fn tls13_only_acceptor_rejects_tls12_client() {
        let (cert, key, _dir) = self_signed();
        let mut cfg = tls_cfg(&cert, &key);
        cfg.min_version = "1.3".into();
        let acceptor = build_acceptor(&cfg).expect("应能构造 acceptor");

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            // 期望失败：把结果回传给测试
            handshake(acceptor.context(), stream).await.is_err()
        });

        let mut b = SslConnector::builder(SslMethod::tls_client()).unwrap();
        b.set_verify(SslVerifyMode::NONE);
        b.set_min_proto_version(Some(SslVersion::TLS1_2)).unwrap();
        b.set_max_proto_version(Some(SslVersion::TLS1_2)).unwrap();
        b.set_cipher_list("AES128-SHA").unwrap();
        let connector = b.build();
        let tcp = TcpStream::connect(addr).await.unwrap();
        let ssl = connector
            .configure()
            .unwrap()
            .into_ssl("localhost")
            .unwrap();
        let mut client = tokio_openssl::SslStream::new(ssl, tcp).unwrap();
        assert!(
            Pin::new(&mut client).connect().await.is_err(),
            "只开 TLS1.3 时小鸿（仅 TLS1.2）必须连不上——这正是部署文档要警告的场景"
        );
        assert!(server.await.unwrap(), "服务端也应记录握手失败");
    }
}
