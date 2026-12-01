//! Edge TTS（微软 Read Aloud WSS 接口），对应上游 `core/providers/tts/edge.py`。
//!
//! 链路：WSS 握手（带 `Sec-MS-GEC` 签名）→ 发 `speech.config` → 发 SSML →
//! 收 `Path:audio` 二进制帧（mp3）→ 用本地 `ffmpeg` 转 Ogg/Opus → 按 Ogg 包边界切成
//! 一帧一个 opus 包返回给会话层。
//!
//! 为什么走 ffmpeg：设备要 opus，而纯 Rust 的 opus 编码器都绑定 C 库（`audiopus_sys`），
//! 违反「不引入 FFI」的边界；上游同样用 pydub+ffmpeg 做这步。
//!
//! 错误语义（验收项「网络/引擎不可用不得产出空音频」）：
//! - 连接/握手失败、超时、服务端关闭 → `Error::Provider`；
//! - 收到 `turn.end` 但没有任何音频帧 → `Error::Provider`；
//! - ffmpeg 不存在/非零退出/输出里没有 opus 包 → `Error::Provider`。

use std::fmt::Write as _;
use std::path::{Path, PathBuf};
use std::time::Duration;

use async_trait::async_trait;
use futures_util::{SinkExt, StreamExt};
use sha2::{Digest, Sha256};
use tokio_tungstenite::tungstenite::Message;
use xz_core::config::ProviderEntry;
use xz_core::{Error, Result};

use crate::config_ext;
use crate::tts::ogg;
use crate::Tts;

const PROVIDER: &str = "edge";

/// 注入 TrustedClientToken 的环境变量名。
///
/// 上游 edge-tts 把该值作为源码常量发布；本仓库不内置默认值，改由部署方通过
/// 配置键或本环境变量注入，避免源码/镜像里出现高熵字面量（GitGuardian 会命中）。
pub const TRUSTED_TOKEN_ENV: &str = "XZ_EDGE_TTS_TRUSTED_CLIENT_TOKEN";
/// 默认 WSS 端点（不含 query）。
pub const DEFAULT_ENDPOINT: &str =
    "wss://speech.platform.bing.com/consumer/speech/synthesize/readaloud/edge/v1";
/// 上游（edge-tts）默认语音。
pub const DEFAULT_VOICE: &str = "zh-CN-XiaoxiaoNeural";
/// `Sec-MS-GEC` 的时间取整粒度：5 分钟（与 edge-tts 一致）。
const GEC_WINDOW_NS: i64 = 3_000_000_000;

pub struct EdgeTts {
    pub voice: String,
    pub sample_rate: u32,
    pub ffmpeg: PathBuf,
    pub timeout: Duration,
    pub endpoint: String,
    pub trusted_token: String,
}

/// `type: edge` 工厂。构造期只做配置校验，不联网（启动不应被云服务拖慢）。
pub fn build(entry: &ProviderEntry) -> Result<Box<dyn Tts>> {
    Ok(Box::new(from_entry(entry)?))
}

/// 从配置条目解析出具体实例（单测直接核对字段）。
pub fn from_entry(entry: &ProviderEntry) -> Result<EdgeTts> {
    let voice = config_ext::str_field(entry, &["voice", "voice_name"])
        .unwrap_or_else(|| DEFAULT_VOICE.to_string());
    let sample_rate =
        config_ext::u32_field(entry, &["sample_rate", "sample-rate"]).unwrap_or(24_000);
    if !matches!(sample_rate, 8_000 | 16_000 | 24_000) {
        return Err(Error::Provider {
            provider: PROVIDER,
            source: format!("sample_rate={sample_rate} 不受支持；设备链路使用 8000/16000/24000")
                .into(),
        });
    }
    let ffmpeg = config_ext::str_field(entry, &["ffmpeg", "ffmpeg_path", "ffmpeg-path"])
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("ffmpeg"));
    let timeout = Duration::from_secs(
        config_ext::u32_field(entry, &["timeout", "timeout_secs"])
            .map(u64::from)
            .unwrap_or(30),
    );
    let endpoint = config_ext::str_field(entry, &["endpoint", "url"])
        .unwrap_or_else(|| DEFAULT_ENDPOINT.to_string());
    if !endpoint.starts_with("ws://") && !endpoint.starts_with("wss://") {
        return Err(Error::Provider {
            provider: PROVIDER,
            source: format!("endpoint 必须是 ws:// 或 wss:// 地址: {endpoint}").into(),
        });
    }

    // 取值顺序：配置键 → 环境变量；两者都缺失时构造期失败（不内置兜底值，
    // 否则又回到硬编码）。错误只提示键名/env 名，不输出任何注入值。
    let trusted_token = config_ext::str_field(
        entry,
        &["trusted_client_token", "trusted-client-token", "token"],
    )
    .or_else(|| {
        std::env::var(TRUSTED_TOKEN_ENV)
            .ok()
            .map(|v| v.trim().to_string())
            .filter(|v| !v.is_empty())
    })
    .ok_or_else(|| Error::Provider {
        provider: PROVIDER,
        source: format!(
            "缺少 trusted_client_token 配置：请设置配置键 trusted_client_token（或 trusted-client-token / token）或环境变量 {TRUSTED_TOKEN_ENV}"
        )
        .into(),
    })?;

    Ok(EdgeTts {
        voice,
        sample_rate,
        ffmpeg,
        timeout,
        endpoint,
        trusted_token,
    })
}

#[async_trait]
impl Tts for EdgeTts {
    async fn synthesize(&mut self, text: &str, voice: Option<&str>) -> Result<Vec<Vec<u8>>> {
        let text = text.trim();
        if text.is_empty() {
            return Err(err("待合成文本为空，拒绝产出静音音频"));
        }
        let voice = voice
            .map(str::to_string)
            .unwrap_or_else(|| self.voice.clone());
        let mp3 = self.fetch_mp3(text, &voice).await?;
        encode_opus(&self.ffmpeg, &mp3, self.sample_rate, self.timeout).await
    }
}

impl EdgeTts {
    /// 一次 WSS 会话，返回服务端合成的 mp3 字节。
    async fn fetch_mp3(&self, text: &str, voice: &str) -> Result<Vec<u8>> {
        // query 的 TrustedClientToken 与 Sec-MS-GEC 签名都取 self.trusted_token，
        // 由 build_url 一次性生成，避免两处取值漂移。
        let url = build_url(&self.endpoint, &self.trusted_token, system_unix_ns());

        let (mut socket, _resp) =
            tokio::time::timeout(self.timeout, tokio_tungstenite::connect_async(&url))
                .await
                .map_err(|_| err("连接 TTS 端点超时"))?
                .map_err(|e| err(format!("WSS 连接失败: {e}")))?;

        let request_id = new_request_id();
        let timestamp = chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true);

        let config = serde_json::json!({
            "context": {
                "synthesis": {
                    "audio": {
                        "metadataoptions": {"sentenceBoundaryEnabled": "false", "wordBoundaryEnabled": "false"},
                        "outputFormat": "audio-24khz-48kbitrate-mono-mp3"
                    }
                }
            }
        })
        .to_string();
        let config_msg = format!(
            "X-Timestamp:{timestamp}\r\nContent-Type:application/json; charset=utf-8\r\nPath:speech.config\r\n\r\n{config}"
        );
        send_text(&mut socket, config_msg, self.timeout).await?;

        let ssml = ssml(text, voice);
        let ssml_msg = format!(
            "X-RequestId:{request_id}\r\nContent-Type:application/ssml+xml\r\nX-Timestamp:{timestamp}\r\nPath:ssml\r\n\r\n{ssml}"
        );
        send_text(&mut socket, ssml_msg, self.timeout).await?;

        let mut audio = Vec::new();
        loop {
            let frame = tokio::time::timeout(self.timeout, socket.next())
                .await
                .map_err(|_| err("等待 TTS 音频帧超时"))?;
            match frame {
                Some(Ok(Message::Binary(data))) => {
                    // 二进制帧 = 文本头（\r\n\r\n 分隔）+ 音频负载；头里 `Path:audio` 才是正文。
                    let bytes: &[u8] = data.as_ref();
                    if let Some(split) = find_header_end(bytes) {
                        let header = String::from_utf8_lossy(&bytes[..split]);
                        if header.contains("Path:audio") {
                            audio.extend_from_slice(&bytes[split + 4..]);
                        }
                    }
                }
                Some(Ok(Message::Text(text))) => {
                    if text.contains("Path:turn.end") {
                        break;
                    }
                }
                Some(Ok(Message::Close(_))) | None => {
                    return Err(err("服务端在 turn.end 之前关闭了连接"));
                }
                Some(Ok(_)) => {}
                Some(Err(e)) => return Err(err(format!("读取 TTS 帧失败: {e}"))),
            }
        }

        if audio.is_empty() {
            return Err(err("服务端返回 turn.end 但没有音频数据"));
        }
        Ok(audio)
    }
}

async fn send_text<S>(socket: &mut S, payload: String, timeout: Duration) -> Result<()>
where
    S: futures_util::Sink<Message, Error = tokio_tungstenite::tungstenite::Error> + Unpin,
{
    tokio::time::timeout(timeout, socket.send(Message::text(payload)))
        .await
        .map_err(|_| err("发送 SSML/config 超时"))?
        .map_err(|e| err(format!("发送失败: {e}")))
}

/// 找到二进制帧里文本头结束的位置（`\r\n\r\n`）。
fn find_header_end(bytes: &[u8]) -> Option<usize> {
    bytes.windows(4).position(|w| w == b"\r\n\r\n")
}

/// SSML 里的文本必须转义，否则带 `&`/`<` 的中文句子会让服务端解析失败。
fn ssml(text: &str, voice: &str) -> String {
    let mut escaped = String::with_capacity(text.len());
    for ch in text.chars() {
        match ch {
            '&' => escaped.push_str("&amp;"),
            '<' => escaped.push_str("&lt;"),
            '>' => escaped.push_str("&gt;"),
            '"' => escaped.push_str("&quot;"),
            '\'' => escaped.push_str("&apos;"),
            other => escaped.push(other),
        }
    }
    format!(
        "<speak version='1.0' xmlns='http://www.w3.org/2001/10/synthesis' xml:lang='en-US'>\
<voice name='{voice}'><prosody pitch='+0Hz' rate='+0%' volume='+0%'>{escaped}</prosody></voice></speak>"
    )
}

/// 拼接 WSS URL：`TrustedClientToken` 与 `Sec-MS-GEC` 必须使用同一个 token。
fn build_url(endpoint: &str, token: &str, unix_ns: i64) -> String {
    format!(
        "{}?TrustedClientToken={}&Sec-MS-GEC={}&Sec-MS-GEC-Version=1-130.0.2849.68",
        endpoint,
        token,
        sec_ms_gec(unix_ns, token)
    )
}

/// `Sec-MS-GEC`：Windows FILETIME（100ns，自 1601）+ 5 分钟取整后与 token 一起 SHA-256，取大写十六进制。
fn sec_ms_gec(unix_ns: i64, token: &str) -> String {
    // FILETIME 起点 1601-01-01 与 Unix epoch 相差 11644473600 秒。
    let ticks = (unix_ns / 100) + 116_444_736_000_000_000;
    let ticks = ticks - (ticks % GEC_WINDOW_NS);
    let mut hasher = Sha256::new();
    let mut payload = String::new();
    // 不使用 format! 拼接是为了让 clippy 的 write_with_newline 等规则保持安静。
    let _ = write!(payload, "{ticks}{token}");
    hasher.update(payload.as_bytes());
    let digest = hasher.finalize();
    let mut out = String::with_capacity(64);
    for byte in digest {
        let _ = write!(out, "{byte:02X}");
    }
    out
}

fn system_unix_ns() -> i64 {
    use std::time::{SystemTime, UNIX_EPOCH};
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos() as i64)
        .unwrap_or(0)
}

fn new_request_id() -> String {
    uuid::Uuid::new_v4().simple().to_string()
}

/// mp3 → Ogg/Opus → 逐包拆分。任一步失败都必须报错，不得返回空帧。
async fn encode_opus(
    ffmpeg: &Path,
    mp3: &[u8],
    sample_rate: u32,
    timeout: Duration,
) -> Result<Vec<Vec<u8>>> {
    let dir = tempfile::tempdir().map_err(|e| Error::Provider {
        provider: PROVIDER,
        source: Box::new(e),
    })?;
    let input = dir.path().join("in.mp3");
    let output = dir.path().join("out.ogg");
    std::fs::write(&input, mp3).map_err(|e| err(format!("写入临时 mp3 失败: {e}")))?;

    let output_proc = tokio::time::timeout(
        timeout,
        tokio::process::Command::new(ffmpeg)
            .arg("-hide_banner")
            .arg("-loglevel")
            .arg("error")
            .arg("-y")
            .arg("-i")
            .arg(&input)
            .arg("-ac")
            .arg("1")
            .arg("-ar")
            .arg(sample_rate.to_string())
            .arg("-c:a")
            .arg("libopus")
            .arg("-b:a")
            .arg("48k")
            .arg("-f")
            .arg("ogg")
            .arg(&output)
            .output(),
    )
    .await
    .map_err(|_| err(format!("ffmpeg {:?} 超时", ffmpeg)))?
    .map_err(|e| {
        err(format!(
            "启动 ffmpeg {:?} 失败: {e}（可用配置项 ffmpeg 指定可执行文件）",
            ffmpeg
        ))
    })?;

    if !output_proc.status.success() {
        return Err(err(format!(
            "ffmpeg 退出码 {:?}: {}",
            output_proc.status.code(),
            String::from_utf8_lossy(&output_proc.stderr).trim()
        )));
    }
    let ogg = std::fs::read(&output).map_err(|e| err(format!("读取 ffmpeg 输出失败: {e}")))?;
    ogg::opus_packets(&ogg)
}

fn err(msg: impl Into<String>) -> Error {
    Error::Provider {
        provider: PROVIDER,
        source: msg.into().into(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const TEST_TOKEN: &str = "test-trusted-client-token";

    fn entry(extra: serde_json::Value) -> ProviderEntry {
        ProviderEntry {
            r#type: "edge".into(),
            extra: extra.as_object().cloned().unwrap_or_default(),
        }
    }

    /// 带合法 token 的条目；token 相关用例显式构造，其余用例统一走这里。
    fn entry_with_token(extra: serde_json::Value) -> ProviderEntry {
        let mut map = extra.as_object().cloned().unwrap_or_default();
        map.insert(
            "trusted_client_token".into(),
            serde_json::Value::String(TEST_TOKEN.into()),
        );
        ProviderEntry {
            r#type: "edge".into(),
            extra: map,
        }
    }

    /// 环境变量是进程级的，涉及 env 的用例必须串行，避免互相污染。
    static ENV_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

    #[test]
    fn token_from_config_is_used() {
        let tts = from_entry(&entry_with_token(serde_json::json!({}))).unwrap();
        assert_eq!(tts.trusted_token, TEST_TOKEN);
    }

    #[test]
    fn token_falls_back_to_env() {
        let _guard = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        std::env::set_var(TRUSTED_TOKEN_ENV, "env-token");
        let tts = from_entry(&entry(serde_json::json!({}))).unwrap();
        std::env::remove_var(TRUSTED_TOKEN_ENV);
        assert_eq!(tts.trusted_token, "env-token");
    }

    #[test]
    fn missing_token_is_rejected_without_echo() {
        let _guard = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        std::env::remove_var(TRUSTED_TOKEN_ENV);
        let err = build(&entry(serde_json::json!({})))
            .err()
            .expect("缺少 token 必须构造失败");
        let msg = err.to_string();
        assert!(matches!(err, Error::Provider { .. }), "{err:?}");
        assert!(msg.contains("trusted_client_token"), "{msg}");
        assert!(msg.contains(TRUSTED_TOKEN_ENV), "{msg}");
        assert!(
            !msg.contains("TrustedClientToken="),
            "不得回显任何注入值: {msg}"
        );
    }

    #[test]
    fn signature_uses_same_token_as_request() {
        let ns = 1_796_000_000_000_000_000i64;
        let url = build_url("wss://example.test/v1", TEST_TOKEN, ns);
        assert!(
            url.contains(&format!("TrustedClientToken={TEST_TOKEN}&")),
            "{url}"
        );
        assert!(
            url.contains(&format!("Sec-MS-GEC={}&", sec_ms_gec(ns, TEST_TOKEN))),
            "签名必须使用同一 token: {url}"
        );
    }

    #[test]
    fn sec_ms_gec_depends_on_token() {
        let ns = 1_796_000_000_000_000_000i64;
        assert_ne!(sec_ms_gec(ns, "token-a"), sec_ms_gec(ns, "token-b"));
    }

    /// 需求要求兼容三个配置键名：任一提供都应原样生效。
    #[test]
    fn token_from_each_config_key_alias() {
        for key in ["trusted_client_token", "trusted-client-token", "token"] {
            let tts = from_entry(&entry(serde_json::json!({ key: "cfg-token-abc" }))).unwrap();
            assert_eq!(tts.trusted_token, "cfg-token-abc", "配置键 {key} 未生效");
        }
    }

    /// 配置键优先于环境变量；仅空白的环境变量等同未配置，仍须构造期报错。
    #[test]
    fn config_token_precedes_env_and_blank_env_is_missing() {
        let _guard = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        std::env::set_var(TRUSTED_TOKEN_ENV, "env-loses");
        let tts = from_entry(&entry(serde_json::json!({"token": "cfg-wins"}))).unwrap();
        assert_eq!(tts.trusted_token, "cfg-wins");

        std::env::set_var(TRUSTED_TOKEN_ENV, "   ");
        let err = build(&entry(serde_json::json!({})))
            .err()
            .expect("仅空白的环境变量等同未配置，必须构造期失败");
        std::env::remove_var(TRUSTED_TOKEN_ENV);
        let msg = err.to_string();
        assert!(
            msg.contains("trusted_client_token") && msg.contains(TRUSTED_TOKEN_ENV),
            "错误应点明配置键与环境变量名: {msg}"
        );
    }

    #[test]
    fn default_voice_and_sample_rate() {
        let tts = from_entry(&entry_with_token(serde_json::json!({}))).unwrap();
        assert_eq!(tts.voice, DEFAULT_VOICE);
        assert_eq!(tts.sample_rate, 24_000);
    }

    #[test]
    fn voice_override_is_honored() {
        let tts = from_entry(&entry_with_token(
            serde_json::json!({"voice": "zh-CN-YunxiNeural"}),
        ))
        .unwrap();
        assert_eq!(tts.voice, "zh-CN-YunxiNeural");
    }

    #[test]
    fn invalid_endpoint_is_rejected_at_construction() {
        let err = build(&entry(
            serde_json::json!({"endpoint": "https://example.com"}),
        ))
        .err()
        .expect("非 ws 地址应被拒");
        assert!(err.to_string().contains("ws://"), "{err}");
    }

    #[test]
    fn unsupported_sample_rate_is_rejected() {
        let err = build(&entry(serde_json::json!({"sample_rate": 44100})))
            .err()
            .expect("44100 应被拒");
        assert!(err.to_string().contains("8000/16000/24000"), "{err}");
    }

    #[test]
    fn ssml_escapes_markup() {
        let out = ssml("你好 & <世界>", "zh-CN-XiaoxiaoNeural");
        assert!(out.contains("你好 &amp; &lt;世界&gt;"), "{out}");
        assert!(out.contains("voice name='zh-CN-XiaoxiaoNeural'"), "{out}");
    }

    #[test]
    fn sec_ms_gec_is_stable_within_window_and_uppercase_hex() {
        // 2026-11-30T00:00:00Z 附近的纳秒时间戳。
        let base = 1_796_000_000_000_000_000i64;
        let a = sec_ms_gec(base, TEST_TOKEN);
        let b = sec_ms_gec(base + 1_000_000_000, TEST_TOKEN); // 同 5 分钟窗口
        assert_eq!(a, b, "同一 5 分钟窗口内签名必须相同");
        assert_eq!(a.len(), 64, "SHA-256 十六进制长度");
        assert!(a.chars().all(|c| c.is_ascii_hexdigit()));
        assert_eq!(a.to_uppercase(), a, "edge 要求大写十六进制");
        let c = sec_ms_gec(base + GEC_WINDOW_NS * 100, TEST_TOKEN); // 跨到下一个 5 分钟窗口
        assert_ne!(a, c, "跨窗口后签名必须变化");
    }

    #[tokio::test]
    async fn empty_text_errors_instead_of_empty_audio() {
        let mut tts = build(&entry_with_token(serde_json::json!({}))).unwrap();
        let err = tts
            .synthesize("   ", None)
            .await
            .expect_err("空文本必须报错");
        assert!(err.to_string().contains("待合成文本为空"), "{err}");
    }

    #[tokio::test]
    async fn missing_ffmpeg_is_reported() {
        let err = encode_opus(
            Path::new("/nonexistent/ffmpeg"),
            b"not really mp3",
            24_000,
            Duration::from_secs(5),
        )
        .await
        .expect_err("ffmpeg 缺失必须报错");
        assert!(matches!(err, Error::Provider { .. }), "{err:?}");
        assert!(err.to_string().contains("ffmpeg"), "{err}");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn fake_ffmpeg_output_is_reassembled_into_packets() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().unwrap();
        let script = dir.path().join("fake-ffmpeg.sh");
        // 假 ffmpeg：把一段预置 Ogg（OpusHead + 两个音频包）写到最后一个参数。
        let ogg = {
            fn page(header_type: u8, packets: &[&[u8]], seq: u32) -> Vec<u8> {
                let mut lacing = Vec::new();
                let mut body = Vec::new();
                for packet in packets {
                    lacing.push(packet.len() as u8);
                    body.extend_from_slice(packet);
                }
                let mut out = b"OggS".to_vec();
                out.push(0);
                out.push(header_type);
                out.extend_from_slice(&0u64.to_le_bytes());
                out.extend_from_slice(&1u32.to_le_bytes());
                out.extend_from_slice(&seq.to_le_bytes());
                out.extend_from_slice(&0u32.to_le_bytes());
                out.push(lacing.len() as u8);
                out.extend_from_slice(&lacing);
                out.extend_from_slice(&body);
                out
            }
            let mut all = page(0x02, &[b"OpusHead"], 0);
            all.extend_from_slice(&page(0x00, &[&[7, 7], &[8, 8, 8]], 1));
            all
        };
        let fixture = dir.path().join("fixture.ogg");
        std::fs::write(&fixture, &ogg).unwrap();
        // 假 ffmpeg 只做「把预置 Ogg 拷到最后一个参数那个路径」，不依赖 xxd/python 等外部工具。
        std::fs::write(
            &script,
            format!(
                "#!/bin/sh\nfor last; do true; done\ncp '{}' \"$last\"\n",
                fixture.display()
            ),
        )
        .unwrap();
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();

        let packets = encode_opus(&script, b"mp3", 24_000, Duration::from_secs(10))
            .await
            .unwrap();
        assert_eq!(packets, vec![vec![7, 7], vec![8, 8, 8]]);
    }
}
