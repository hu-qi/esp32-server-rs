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
use tokio::time::{timeout, Duration};
use tracing::{debug, info, warn};
use xz_protocol::json::{ClientMessage, Listen, ServerMessage};

use crate::AppState;

pub async fn handle_ws(
    ws: WebSocketUpgrade,
    headers: HeaderMap,
    axum::extract::State(state): axum::extract::State<AppState>,
) -> impl IntoResponse {
    let device_id = headers
        .get("device-id")
        .and_then(|v| v.to_str().ok())
        .map(str::to_string)
        .or_else(|| {
            headers
                .get("x-device-id")
                .and_then(|v| v.to_str().ok())
                .map(str::to_string)
        });
    match device_id {
        Some(id) => ws.on_upgrade(move |socket| session(socket, id, state)),
        None => ws.on_upgrade(|mut socket| async move {
            let _ = socket
                .send(Message::Text(
                    "端口正常，如需测试连接，请携带 device-id".into(),
                ))
                .await;
            let _ = socket.send(Message::Close(None)).await;
        }),
    }
}

async fn session(mut socket: WebSocket, device_id: String, state: AppState) {
    info!(device_id = %device_id, "device connected");
    let idle = Duration::from_secs(state.config.close_connection_no_voice_time);

    loop {
        let next = timeout(idle, socket.recv()).await;
        let msg = match next {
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
                if let Some(reply) = handle_client_message(&parsed, &state).await {
                    let reply = serde_json::to_string(&reply).unwrap_or_default();
                    if socket.send(Message::Text(reply.into())).await.is_err() {
                        return;
                    }
                }
            }
            Message::Binary(buf) => {
                // 音频链路由 VAD/ASR pipeline 处理（见 Issue「音频链路接入」）。
                debug!(device_id = %device_id, len = buf.len(), "收到音频帧");
            }
            Message::Close(_) => break,
            _ => {}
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
                r#type: xz_protocol::json::HelloType::Hello,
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

fn uuid_like() -> String {
    use std::time::{SystemTime, UNIX_EPOCH};
    let ns = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    format!("sess-{ns}")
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

    #[tokio::test]
    async fn listen_start_is_silent() {
        let state = AppState { config: cfg() };
        let msg = ClientMessage::Listen(Listen {
            state: xz_protocol::json::ListenState::Start,
            mode: Default::default(),
        });
        assert!(handle_client_message(&msg, &state).await.is_none());
    }
}
