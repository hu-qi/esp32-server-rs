//! WebSocket 对话通道。
//!
//! 连接生命周期与上游 `core/connection.py` 对齐：
//! 1) 读 headers 取 device-id / client-id（缺失则回 400 文本并关闭，与上游一致）
//! 2) 等客户端 hello → 回 server hello（回显 audio_params）
//! 3) 文本帧走 [`xz_protocol::json::ClientMessage`] 分发；二进制帧走音频链路
//! 4) 空闲超时断开（上游 close_connection_no_voice_time，默认 120s）

use axum::extract::ws::{Message, WebSocket, WebSocketUpgrade};
use axum::http::HeaderMap;
use axum::response::IntoResponse;
use tokio::sync::mpsc;
use tokio::time::{timeout, Duration};
use tracing::{debug, info, warn};
use xz_protocol::binary::ProtocolVersion;
use xz_protocol::json::{ClientMessage, Listen, ServerMessage};

use crate::session::{
    spawn_session, AbortToken, OutputPayload, SessionCommand, SessionOutput, STOP_UPLINK_WINDOW,
};
use crate::AppState;

/// 缺 `device-id` 请求头时回给设备的文本。**逐字对齐上游** `core/websocket_server.py:99-102`：
/// 先回该文案再关闭连接，**不得返回 HTTP 500**。digital-human 客户端以此文案作联调提示。
pub const MISSING_DEVICE_ID_PROMPT: &str = "端口正常，如需测试连接，请启动digital-human测试";

/// 从握手请求头取设备标识：优先 `device-id`，其次 `x-device-id`（设备兼容回退，依据见 AGENTS.md）。
pub fn device_id_from_headers(headers: &HeaderMap) -> Option<String> {
    headers
        .get("device-id")
        .and_then(|v| v.to_str().ok())
        .map(str::to_string)
        .or_else(|| {
            headers
                .get("x-device-id")
                .and_then(|v| v.to_str().ok())
                .map(str::to_string)
        })
}

pub async fn handle_ws(
    ws: WebSocketUpgrade,
    headers: HeaderMap,
    axum::extract::State(state): axum::extract::State<AppState>,
) -> impl IntoResponse {
    match device_id_from_headers(&headers) {
        Some(id) => ws.on_upgrade(move |socket| session(socket, id, state)),
        None => ws.on_upgrade(|mut socket| async move {
            let _ = socket
                .send(Message::Text(MISSING_DEVICE_ID_PROMPT.into()))
                .await;
            let _ = socket.send(Message::Close(None)).await;
        }),
    }
}

async fn session(mut socket: WebSocket, device_id: String, state: AppState) {
    info!(device_id = %device_id, "device connected");
    let idle = Duration::from_secs(state.config.close_connection_no_voice_time);
    let abort = AbortToken::new();
    let mut command_tx: Option<mpsc::Sender<SessionCommand>> = None;
    let mut output_rx: Option<mpsc::Receiver<SessionOutput>> = None;
    let mut session_id: Option<String> = None;

    loop {
        let out_fut = async {
            match output_rx.as_mut() {
                Some(rx) => rx.recv().await,
                None => std::future::pending().await,
            }
        };

        tokio::select! {
            recv = timeout(idle, socket.recv()) => {
                let msg = match recv {
                    Err(_) => {
                        info!(device_id = %device_id, "空闲超时，断开连接");
                        let _ = socket.send(Message::Close(None)).await;
                        return;
                    }
                    Ok(None) => return,
                    Ok(Some(Err(e))) => {
                        warn!(device_id = %device_id, error = %e, "读取失败");
                        return;
                    }
                    Ok(Some(Ok(m))) => m,
                };

                match msg {
                    Message::Text(text) => {
                        let parsed: ClientMessage = match serde_json::from_str(&text) {
                            Ok(p) => p,
                            Err(e) => {
                                warn!(device_id = %device_id, error = %e, raw = %text, "无法解析的文本帧");
                                continue;
                            }
                        };

                        if let ClientMessage::Listen(Listen { state: listen_state, .. }) = &parsed {
                            if let Some(tx) = &command_tx {
                                let cmd = match listen_state {
                                    xz_protocol::json::ListenState::Start => Some(SessionCommand::ListenStart),
                                    xz_protocol::json::ListenState::Stop => Some(SessionCommand::ListenStop),
                                    _ => None,
                                };
                                if let Some(cmd) = cmd {
                                    let _ = tx.send(cmd).await;
                                }
                            }
                            continue;
                        }

                        if matches!(parsed, ClientMessage::Abort(_)) {
                            // abort：先清空旧代次已排队的下行，再自增代次使在途输出失效，
                            // 最后通知 actor。actor 会用新代次补发一条 `tts stop`
                            // （docs/knowledge/02 §9.8），因此必须在自增前完成清队列，
                            // 否则会把这唯一的收尾帧一并丢掉。
                            if let Some(rx) = output_rx.as_mut() {
                                while rx.try_recv().is_ok() {}
                            }
                            abort.abort();
                            if let Some(tx) = &command_tx {
                                let _ = tx.send(SessionCommand::Abort).await;
                            }
                            continue;
                        }

                        let reply = handle_client_message(&parsed, &state).await;
                        let Some(reply) = reply else { continue };

                        if let ServerMessage::Hello(hello) = &reply {
                            if command_tx.is_none() {
                                let params = hello
                                    .audio_params
                                    .clone()
                                    .unwrap_or_else(|| state.config.xiaozhi.audio_params.clone());
                                let version = match ProtocolVersion::from_wire(
                                    state.config.xiaozhi.websocket_protocol_version,
                                ) {
                                    Ok(v) => v,
                                    Err(e) => {
                                        warn!(device_id = %device_id, error = %e, "配置的帧版本非法，断开连接");
                                        let _ = socket.send(Message::Close(None)).await;
                                        return;
                                    }
                                };
                                let providers = match xz_provider::build_session_providers(&state.config) {
                                    Ok(p) => p,
                                    Err(e) => {
                                        warn!(device_id = %device_id, error = %e, "provider 构建失败（检查 selected_module），断开连接");
                                        let _ = socket.send(Message::Close(None)).await;
                                        return;
                                    }
                                };
                                let (tx, rx) = spawn_session(
                                    providers,
                                    params,
                                    version,
                                    hello.session_id.clone(),
                                    STOP_UPLINK_WINDOW,
                                    abort.clone(),
                                );
                                command_tx = Some(tx);
                                output_rx = Some(rx);
                                session_id = Some(hello.session_id.clone());
                            }
                        }

                        if let Some(sid) = &session_id {
                            debug!(device_id = %device_id, session_id = %sid, "会话已建立");
                        }
                        let reply = serde_json::to_string(&reply).unwrap_or_default();
                        if socket.send(Message::Text(reply.into())).await.is_err() {
                            return;
                        }
                    }
                    Message::Binary(buf) => {
                        if let Some(tx) = &command_tx {
                            if tx.send(SessionCommand::Audio(buf.to_vec())).await.is_err() {
                                return;
                            }
                        } else {
                            debug!(device_id = %device_id, len = buf.len(), "hello 前的音频帧，忽略");
                        }
                    }
                    Message::Close(_) => break,
                    _ => {}
                }
            }
            out = out_fut => {
                let Some(out) = out else { continue };
                if abort.is_aborted(out.generation) {
                    continue;
                }
                match out.payload {
                    OutputPayload::Text(message) => {
                        let text = serde_json::to_string(&message).unwrap_or_default();
                        if socket.send(Message::Text(text.into())).await.is_err() {
                            return;
                        }
                    }
                    OutputPayload::Audio(frame) => {
                        if socket.send(Message::Binary(frame.into())).await.is_err() {
                            return;
                        }
                    }
                }
            }
        }
    }
    info!(device_id = %device_id, "device disconnected");
}

/// 文本消息处理：返回要回给设备的应答（None 表示不应答）。
async fn handle_client_message(msg: &ClientMessage, state: &AppState) -> Option<ServerMessage> {
    match msg {
        ClientMessage::Hello(h) => {
            let params = h
                .audio_params
                .clone()
                .unwrap_or_else(|| state.config.xiaozhi.audio_params.clone());
            Some(ServerMessage::Hello(xz_protocol::json::ServerHello {
                version: state.config.xiaozhi.version,
                transport: state.config.xiaozhi.transport.clone(),
                session_id: uuid_like(),
                audio_params: Some(params),
            }))
        }
        ClientMessage::Listen(Listen {
            state: listen_state,
            ..
        }) => {
            debug!(state = ?listen_state, "listen 状态切换");
            None
        }
        ClientMessage::Abort(_) => None,
        ClientMessage::Ping(_) => None, // TODO: 上游非 websocket 层 pong，需按协议调查后实现
        ClientMessage::Iot(_) | ClientMessage::Mcp(_) | ClientMessage::Unknown => None,
    }
}

/// 生成 `session_id`：上游用 `uuid4()`（`core/connection.py:242-243`）；小鸿对 UUID
/// 形状有硬要求。这里直接生成 RFC 4122 v4，不引入 uuid crate（16 字节布局固定，
/// 手写即可，代价低于多一个依赖）。
fn uuid_like() -> String {
    use std::collections::hash_map::RandomState;
    use std::hash::{BuildHasher, Hasher};

    // RandomState 由 OS 随机种子构造，足以充当会话 ID 的随机源。
    let mut h = RandomState::new().build_hasher();
    h.write_u64(0x9E37_79B9_7F4A_7C15);
    let a = h.finish();
    h.write_u64(a ^ 0xA5A5_5A5A_0123_4567);
    let b = h.finish();

    let mut bytes = [0u8; 16];
    bytes[0..8].copy_from_slice(&a.to_be_bytes());
    bytes[8..16].copy_from_slice(&b.to_be_bytes());
    bytes[6] = (bytes[6] & 0x0f) | 0x40; // version 4
    bytes[8] = (bytes[8] & 0x3f) | 0x80; // variant 10xx
    format!(
        "{:02x}{:02x}{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}{:02x}{:02x}{:02x}{:02x}",
        bytes[0], bytes[1], bytes[2], bytes[3], bytes[4], bytes[5], bytes[6], bytes[7],
        bytes[8], bytes[9], bytes[10], bytes[11], bytes[12], bytes[13], bytes[14], bytes[15]
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;

    fn cfg() -> Arc<xz_core::config::Config> {
        std::sync::Arc::new(
            serde_yaml::from_str::<xz_core::config::Config>(
                r#"
server:
  ip: 127.0.0.1
  port: 8000
  http_port: 8003
xiaozhi:
  type: hello
  version: 1
  transport: websocket
  audio_params:
    format: opus
    sample_rate: 16000
    channels: 1
    frame_duration: 40
close_connection_no_voice_time: 120
"#,
            )
            .unwrap(),
        )
    }

    #[tokio::test]
    async fn hello_echoes_device_audio_params() {
        let state = AppState { config: cfg() };
        let hello = ClientMessage::Hello(xz_protocol::json::Hello {
            version: 1,
            transport: "websocket".into(),
            audio_params: Some(xz_core::audio::AudioParams {
                sample_rate: 16000,
                channels: 1,
                frame_duration: 40,
                format: "opus".into(),
            }),
            features: Default::default(),
        });
        match handle_client_message(&hello, &state).await {
            Some(ServerMessage::Hello(h)) => {
                let p = h.audio_params.unwrap();
                assert_eq!(
                    p.sample_rate, 16000,
                    "必须回显设备上报的采样率，而非服务端默认"
                );
                assert_eq!(p.frame_duration, 40);
            }
            other => panic!("应回 server hello: {other:?}"),
        }
    }

    /// 契约 C2：设备上报与服务端默认不同的参数时必须回显设备值（24k/60ms ESP32 用例）。
    #[tokio::test]
    async fn hello_echoes_esp32_24k_params_not_server_default() {
        let state = AppState { config: cfg() }; // 服务端配置是 16000/40
        let hello = ClientMessage::Hello(xz_protocol::json::Hello {
            version: 1,
            transport: "websocket".into(),
            audio_params: Some(xz_core::audio::AudioParams {
                sample_rate: 24000,
                channels: 1,
                frame_duration: 60,
                format: "opus".into(),
            }),
            features: Default::default(),
        });
        let Some(ServerMessage::Hello(h)) = handle_client_message(&hello, &state).await else {
            panic!("应回 server hello");
        };
        let p = h.audio_params.expect("必须回显 audio_params");
        assert_eq!(
            (p.sample_rate, p.frame_duration),
            (24000, 60),
            "不得强制替换成服务端默认 16000/40"
        );
    }

    #[tokio::test]
    async fn listen_start_is_silent() {
        let state = AppState { config: cfg() };
        let msg = ClientMessage::Listen(Listen {
            state: xz_protocol::json::ListenState::Start,
            mode: Default::default(),
        });
        assert!(handle_client_message(&msg, &state).await.is_none());
    }

    fn hm(pairs: &[(&str, &str)]) -> HeaderMap {
        let mut h = HeaderMap::new();
        for (k, v) in pairs {
            h.insert(
                k.parse::<axum::http::HeaderName>().unwrap(),
                v.parse().unwrap(),
            );
        }
        h
    }

    /// 契约 B1：缺 device-id / x-device-id 时返回 None，接入层据此回文案并关闭连接（非 500）。
    #[test]
    fn missing_device_id_yields_none_and_fixed_prompt() {
        let h = hm(&[("client-id", "0f1e2d3c-4b5a-6978-8796-a5b4c3d2e1f0")]);
        assert_eq!(device_id_from_headers(&h), None);
        // 文案逐字对齐上游 core/websocket_server.py:99-102，不得改写
        assert_eq!(
            MISSING_DEVICE_ID_PROMPT,
            "端口正常，如需测试连接，请启动digital-human测试"
        );
    }

    /// 契约 B2：device-id 优先，x-device-id 作为兼容回退。
    #[test]
    fn device_id_prefers_device_id_header_and_falls_back() {
        let h = hm(&[("device-id", "aa:bb:cc:dd:ee:ff")]);
        assert_eq!(
            device_id_from_headers(&h).as_deref(),
            Some("aa:bb:cc:dd:ee:ff")
        );
        let h = hm(&[("x-device-id", "11:22:33:44:55:66")]);
        assert_eq!(
            device_id_from_headers(&h).as_deref(),
            Some("11:22:33:44:55:66")
        );
        let h = hm(&[
            ("device-id", "aa:bb:cc:dd:ee:ff"),
            ("x-device-id", "11:22:33:44:55:66"),
        ]);
        assert_eq!(
            device_id_from_headers(&h).as_deref(),
            Some("aa:bb:cc:dd:ee:ff")
        );
    }

    /// 契约 C5：server hello 必须带非空 session_id、transport=websocket，且 type=hello。
    #[tokio::test]
    async fn server_hello_contains_session_id_and_transport() {
        let state = AppState { config: cfg() };
        let hello = ClientMessage::Hello(xz_protocol::json::Hello {
            version: 1,
            transport: "websocket".into(),
            audio_params: None,
            features: Default::default(),
        });
        let reply = handle_client_message(&hello, &state).await.unwrap();
        let v = serde_json::to_value(&reply).unwrap();
        assert_eq!(v["type"], "hello");
        assert_eq!(v["transport"], "websocket");
        let sid = v["session_id"].as_str().expect("session_id 必须是字符串");
        assert!(!sid.is_empty(), "server hello 必须携带非空 session_id: {v}");
        // 上游用 uuid4()；小鸿也要求 UUID 形状，因此必须是 RFC 4122 v4。
        let parts: Vec<&str> = sid.split('-').collect();
        assert_eq!(parts.len(), 5, "session_id 必须是 UUID 形状: {sid}");
        assert_eq!(
            [
                parts[0].len(),
                parts[1].len(),
                parts[2].len(),
                parts[3].len(),
                parts[4].len()
            ],
            [8, 4, 4, 4, 12],
            "UUID 分组长度不符: {sid}"
        );
        assert!(parts[2].starts_with('4'), "必须是 v4 UUID: {sid}");
        assert!(
            ["8", "9", "a", "b"].contains(&&parts[3][..1]),
            "variant 必须是 10xx: {sid}"
        );
    }

    /// 契约 C6：设备未上报 audio_params 时才回落到服务端配置（上报了就必须回显）。
    #[tokio::test]
    async fn hello_without_audio_params_falls_back_to_config() {
        let state = AppState { config: cfg() };
        let hello = ClientMessage::Hello(xz_protocol::json::Hello {
            version: 1,
            transport: "websocket".into(),
            audio_params: None,
            features: Default::default(),
        });
        let Some(ServerMessage::Hello(h)) = handle_client_message(&hello, &state).await else {
            panic!("应回 server hello");
        };
        let p = h.audio_params.expect("必须携带 audio_params");
        assert_eq!(
            (p.sample_rate, p.channels, p.frame_duration),
            (16000, 1, 40)
        );
        assert_eq!(p.format, "opus");
    }
}
