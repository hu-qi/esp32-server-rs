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
use xz_protocol::mcp::{JsonRpc, MCP_TOOLS_CALL_ID_BASE, MCP_TOOLS_LIST_ID};

use crate::session::WsSession;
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
    // 会话状态随连接创建/销毁，不跨连接共享（设备工具表是该设备自己上报的）。
    let mut ws_session = WsSession::new(device_id.clone());

    loop {
        let next = timeout(idle, socket.recv()).await;
        let msg = match next {
            Err(_) => {
                info!(device_id = %device_id, "空闲超时，断开连接");
                let _ = socket.send(Message::Close(None)).await;
                ws_session.close();
                return;
            }
            Ok(None) => {
                ws_session.close();
                return;
            }
            Ok(Some(Err(e))) => {
                warn!(device_id = %device_id, error = %e, "读取失败");
                ws_session.close();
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
                for reply in handle_client_message(&parsed, &mut ws_session, &state).await {
                    let reply = serde_json::to_string(&reply).unwrap_or_default();
                    if socket.send(Message::Text(reply.into())).await.is_err() {
                        ws_session.close();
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
    ws_session.close();
    info!(device_id = %device_id, "device disconnected");
}

/// 文本消息处理：返回需要回给设备的帧序列（空表示不应答）。
///
/// 一条消息可以产生多帧：hello 在 `features.mcp=true` 时按上游顺序回
/// server hello → mcp `initialize`(id=1) → mcp `tools/list`(id=2)。
pub async fn handle_client_message(
    msg: &ClientMessage,
    session: &mut WsSession,
    state: &AppState,
) -> Vec<ServerMessage> {
    match msg {
        ClientMessage::Hello(h) => {
            session.features = h.features.clone();
            let params = h
                .audio_params
                .clone()
                .unwrap_or_else(|| state.config.xiaozhi.audio_params.clone());
            let session_id = uuid_like();
            session.session_id = Some(session_id.clone());

            let mut frames = vec![ServerMessage::Hello(xz_protocol::json::ServerHello {
                version: state.config.xiaozhi.version,
                transport: state.config.xiaozhi.transport.clone(),
                session_id,
                audio_params: Some(params),
            })];
            // 未声明 features.mcp 的设备（如小鸿固件）不得收到任何 mcp 报文。
            if session.features.mcp {
                session.next_call_id = MCP_TOOLS_CALL_ID_BASE;
                frames.push(ServerMessage::jsonrpc(JsonRpc::initialize(1)));
                frames.push(ServerMessage::jsonrpc(JsonRpc::tools_list(
                    MCP_TOOLS_LIST_ID,
                )));
                debug!(device_id = %session.device_id, "已下发 mcp initialize/tools_list");
            }
            frames
        }
        ClientMessage::Listen(Listen {
            state: listen_state,
            ..
        }) => {
            debug!(state = ?listen_state, "listen 状态切换");
            Vec::new()
        }
        ClientMessage::Abort(_) => Vec::new(),
        ClientMessage::Ping(_) => Vec::new(), // TODO: 上游非 websocket 层 pong，需按协议调查后实现
        ClientMessage::Iot(uplink) => {
            session.handle_iot_uplink(uplink);
            Vec::new()
        }
        ClientMessage::Mcp(mcp) => match &mcp.payload {
            Some(payload) => session.handle_mcp_message(payload),
            None => {
                warn!(device_id = %session.device_id, "mcp 帧缺 payload，忽略");
                Vec::new()
            }
        },
        ClientMessage::Unknown => Vec::new(),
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
        let mut session = WsSession::new("dev");
        match handle_client_message(&hello, &mut session, &state)
            .await
            .as_slice()
        {
            [ServerMessage::Hello(h)] => {
                let p = h.audio_params.clone().unwrap();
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
        let mut session = WsSession::new("dev");
        let frames = handle_client_message(&hello, &mut session, &state).await;
        let [ServerMessage::Hello(h)] = frames.as_slice() else {
            panic!("应回 server hello: {frames:?}");
        };
        let p = h.audio_params.clone().expect("必须回显 audio_params");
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
        let mut session = WsSession::new("dev");
        assert!(handle_client_message(&msg, &mut session, &state)
            .await
            .is_empty());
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
        let mut session = WsSession::new("dev");
        let frames = handle_client_message(&hello, &mut session, &state).await;
        let reply = frames.first().expect("hello 至少回 server hello");
        let v = serde_json::to_value(reply).unwrap();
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
        let mut session = WsSession::new("dev");
        let frames = handle_client_message(&hello, &mut session, &state).await;
        let [ServerMessage::Hello(h)] = frames.as_slice() else {
            panic!("应回 server hello: {frames:?}");
        };
        let p = h.audio_params.clone().expect("必须携带 audio_params");
        assert_eq!(
            (p.sample_rate, p.channels, p.frame_duration),
            (16000, 1, 40)
        );
        assert_eq!(p.format, "opus");
    }

    /// M2-2：hello 声明 features.mcp=true 时一次下发 3 帧，顺序与 id 固定。
    #[tokio::test]
    async fn hello_with_mcp_feature_sends_initialize_and_tools_list() {
        let state = AppState { config: cfg() };
        let hello = ClientMessage::Hello(xz_protocol::json::Hello {
            version: 1,
            transport: "websocket".into(),
            audio_params: None,
            features: xz_protocol::json::Features {
                mcp: true,
                ..Default::default()
            },
        });
        let mut session = WsSession::new("dev");
        let frames = handle_client_message(&hello, &mut session, &state).await;
        assert_eq!(
            frames.len(),
            3,
            "hello 后应下发 hello + initialize + tools/list"
        );
        assert!(matches!(frames[0], ServerMessage::Hello(_)));

        let init = serde_json::to_value(&frames[1]).unwrap();
        assert_eq!(init["type"], "mcp");
        assert_eq!(init["payload"]["method"], "initialize");
        assert_eq!(init["payload"]["id"], 1);
        assert_eq!(
            init["payload"]["params"]["protocolVersion"],
            xz_protocol::mcp::MCP_PROTOCOL_VERSION
        );

        let list = serde_json::to_value(&frames[2]).unwrap();
        assert_eq!(list["payload"]["method"], "tools/list");
        assert_eq!(list["payload"]["id"], 2);
        assert_eq!(session.next_call_id, 3, "tools/call 的 id 必须从 3 起自增");
    }

    /// 契约 C1 / 小鸿：features 不含 mcp 时不得下发任何 mcp 报文。
    #[tokio::test]
    async fn hello_without_mcp_feature_sends_only_server_hello() {
        let state = AppState { config: cfg() };
        let hello = ClientMessage::Hello(xz_protocol::json::Hello {
            version: 1,
            transport: "websocket".into(),
            audio_params: None,
            features: xz_protocol::json::Features::default(),
        });
        let mut session = WsSession::new("xiaohong");
        let frames = handle_client_message(&hello, &mut session, &state).await;
        assert_eq!(frames.len(), 1);
        let only = serde_json::to_value(&frames[0]).unwrap();
        assert_eq!(only["type"], "hello");
    }

    /// iot 上行只更新会话状态，不产生应答帧；mcp 无 payload 时也不应答。
    #[tokio::test]
    async fn iot_and_empty_mcp_uplink_are_silent() {
        let state = AppState { config: cfg() };
        let mut session = WsSession::new("dev");
        let iot: ClientMessage = serde_json::from_str(
            r#"{"type":"iot","descriptors":[{"name":"lamp","methods":{"set_power":{"description":"开关"}}}]}"#,
        )
        .unwrap();
        assert!(handle_client_message(&iot, &mut session, &state)
            .await
            .is_empty());
        assert_eq!(session.tool_specs().len(), 1);

        let mcp: ClientMessage = serde_json::from_str(r#"{"type":"mcp"}"#).unwrap();
        assert!(handle_client_message(&mcp, &mut session, &state)
            .await
            .is_empty());
    }
}
