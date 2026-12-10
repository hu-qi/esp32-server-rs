//! WebSocket 对话通道。
//!
//! 连接生命周期与上游 `core/connection.py` 对齐：
//! 1) 读 headers 取 device-id / client-id（缺失则回 400 文本并关闭，与上游一致）
//! 2) 等客户端 hello → 回 server hello（回显 audio_params）
//! 3) 文本帧走 [`xz_protocol::json::ClientMessage`] 分发；二进制帧走音频链路
//! 4) 空闲超时断开（上游 close_connection_no_voice_time，默认 120s）

use std::time::Instant;

use axum::extract::ws::{CloseCode, CloseFrame, Message, Utf8Bytes, WebSocket, WebSocketUpgrade};
use axum::extract::RawQuery;
use axum::http::HeaderMap;
use axum::response::IntoResponse;
use tokio::sync::mpsc;
use tokio::time::{timeout, Duration};
use tracing::{debug, info, warn};
use xz_protocol::binary::ProtocolVersion;
use xz_protocol::json::{ClientMessage, Features, Listen, ListenState, ServerMessage};

use crate::session::{
    spawn_session, AbortToken, FrameMode, OutputPayload, SessionCommand, SessionOutput,
    SessionParams, STOP_UPLINK_WINDOW,
};
use crate::tools::{SharedToolTable, WsSession};
use crate::AppState;

/// 缺 `device-id` 请求头时回给设备的文本。**逐字对齐上游** `core/websocket_server.py:99-102`：
/// 先回该文案再关闭连接，**不得返回 HTTP 500**。digital-human 客户端以此文案作联调提示。
pub const MISSING_DEVICE_ID_PROMPT: &str = "端口正常，如需测试连接，请启动digital-human测试";

/// 单条消息（含分片聚合后的完整文本帧）字节上限。
///
/// 小鸿 `ws_tls_client.c:45-55`：WS_TLS 通路的消息聚合缓冲就是 2048B，
/// 超出即无法解析；`MG_IO_SIZE=4096`（`BUILD.gn:205`）是 mongoose 通路的同义约束。
/// 这是**未声明 `mcp` 能力设备（含小鸿）**的上限；声明 `mcp` 的 ESP32 见
/// [`MAX_AGGREGATE_BYTES_MCP`]。
pub const MAX_AGGREGATE_BYTES: usize = 2048;

/// 声明 `mcp` 能力的设备（ESP32 小智已发布固件）的入站文本上限。
///
/// ESP32 `main/mcp_server.cc:348` 的 `kMaxPayloadSize = 8000`，`tools/list`
/// 结果最大可达 8000B，并经 `main/protocols/protocol.cc:113-117` 包成文本帧上行。
/// 若沿用小鸿的 2048B 聚合上限，服务端会在收到该请求时回 Close(1009) 并断开，
/// 使 MCP 工具调用完全不可用。这里放宽到 8192B（≥8000），且**仅对
/// `features.mcp=true` 的设备生效**；未声明 `mcp` 的设备仍保持 2048B。
pub const MAX_AGGREGATE_BYTES_MCP: usize = 8192;

/// ESP32 已发布固件 `mcp tools/list` 的实际最大 payload（`mcp_server.cc:348`）。
/// [`MAX_AGGREGATE_BYTES_MCP`] 必须不小于此值，否则仍会误断合法请求。
const ESP32_MCP_MAX_PAYLOAD_BYTES: usize = 8000;

/// 编译期约束：MCP 文本上限必须覆盖 ESP32 固件的最大 `tools/list` payload。
const _: () = assert!(MAX_AGGREGATE_BYTES_MCP >= ESP32_MCP_MAX_PAYLOAD_BYTES);

/// 单个二进制帧（音频）字节上限。小鸿 `ws_tls_client.c:388-400`。
pub const MAX_FRAME_BYTES: usize = 4096;

/// 服务端单条下发消息字节上限。小鸿 `ws_tls_client.c:388-400`、知识文档 §8.1 第 14 条。
pub const MAX_SEND_BYTES: usize = 8192;

/// 设备等待 server hello 的硬时限：500 × 20ms = 10s（`mongoose_protocol.c:516-529`）。
pub const HELLO_DEADLINE: Duration = Duration::from_secs(10);

/// 末个二进制帧之后仍需接收在途音频的宽限窗口（知识文档 §9.3 建议 ≥200ms）。
pub const TAIL_WINDOW: Duration = Duration::from_millis(200);

/// WebSocket 关闭码 1009「消息过大」。尺寸越界必须回这个码，设备侧才可诊断。
///
/// axum 0.8 的 `CloseCode` 就是裸 `u16`（不再是 tungstenite 的枚举），因此这里显式命名。
pub const CLOSE_CODE_MESSAGE_TOO_BIG: CloseCode = 1009;

/// 越界的方向/类型。区分它们是为了让日志与 Close reason 能直接定位问题。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LimitKind {
    /// 入站文本消息（分片聚合后）。
    TextAggregate,
    /// 入站二进制帧。
    BinaryFrame,
    /// 出站消息。
    Outbound,
}

impl LimitKind {
    /// 日志字段值。
    pub fn label(self) -> &'static str {
        match self {
            LimitKind::TextAggregate => "text_aggregate",
            LimitKind::BinaryFrame => "binary_frame",
            LimitKind::Outbound => "outbound",
        }
    }

    /// 该类消息的字节上限。
    pub fn limit(self) -> usize {
        match self {
            LimitKind::TextAggregate => MAX_AGGREGATE_BYTES,
            LimitKind::BinaryFrame => MAX_FRAME_BYTES,
            LimitKind::Outbound => MAX_SEND_BYTES,
        }
    }
}

/// 一次尺寸越界的事实，可转成 **可诊断** 的 Close reason 与日志字段。
///
/// 「可诊断」是本仓库对小鸿的硬要求：设备端只能看到 Close 帧的 code/reason，
/// 若只发 `Close(None)` 现场无法判断是配置、固件还是对端问题（知识文档 §8.1 第 14 条）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LimitViolation {
    pub kind: LimitKind,
    pub len: usize,
    pub limit: usize,
}

impl LimitViolation {
    /// Close 帧 reason（≤125 字节，留足余量与 UTF-8 边界）。
    pub fn close_reason(&self) -> String {
        format!(
            "{} too large: {}B > {}B",
            self.kind.label(),
            self.len,
            self.limit
        )
    }
}

impl std::fmt::Display for LimitViolation {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "{} 超限: {} 字节 > {} 字节上限",
            self.kind.label(),
            self.len,
            self.limit
        )
    }
}

fn check(kind: LimitKind, len: usize) -> Result<(), LimitViolation> {
    let limit = kind.limit();
    if len > limit {
        Err(LimitViolation { kind, len, limit })
    } else {
        Ok(())
    }
}

/// 入站文本消息上限按设备能力分层。
///
/// 声明 `mcp` 的 ESP32 放宽到 [`MAX_AGGREGATE_BYTES_MCP`]（覆盖 8000B 的
/// `tools/list`），其余设备（含小鸿）仍为 [`MAX_AGGREGATE_BYTES`]。
pub fn inbound_text_limit(features: &Features) -> usize {
    if features.supports_mcp() {
        MAX_AGGREGATE_BYTES_MCP
    } else {
        MAX_AGGREGATE_BYTES
    }
}

/// 入站文本消息（分片聚合后）尺寸检查，按设备 hello 声明的能力选择上限。
pub fn check_inbound_text(len: usize, features: &Features) -> Result<(), LimitViolation> {
    let limit = inbound_text_limit(features);
    if len > limit {
        Err(LimitViolation {
            kind: LimitKind::TextAggregate,
            len,
            limit,
        })
    } else {
        Ok(())
    }
}

/// 入站二进制帧尺寸检查。
pub fn check_inbound_binary(len: usize) -> Result<(), LimitViolation> {
    check(LimitKind::BinaryFrame, len)
}

/// 出站消息尺寸检查。
pub fn check_outbound(len: usize) -> Result<(), LimitViolation> {
    check(LimitKind::Outbound, len)
}

/// 下行能力闸：设备没声明 `mcp` 时不得下发 `mcp` 消息。
///
/// 小鸿 `features` 只有 `text_delta`/`text_sentence`，且 `protocol.c:154-162` 的
/// `protocol_send_mcp_message` 全工程无调用点——下发了设备也不会处理，
/// 只会白占 2048B 聚合缓冲（知识文档 §9.2）。
pub fn downlink_allowed(msg: &ServerMessage, features: &Features) -> bool {
    match msg {
        ServerMessage::Mcp(_) => features.supports_mcp(),
        _ => true,
    }
}

/// 尾窗：记录末个二进制帧时刻，并在 `listen/stop` 时给出还能收尾多久。
///
/// 设备侧 VAD 段结束后才发 `listen/stop`，而最后一帧音频可能还在上行队列里
/// （`agent_task.c:878-901`）。因此「收到 stop」≠「音频通道可以立刻关」。
#[derive(Debug, Clone, Default)]
pub struct TailWindow {
    last_audio: Option<Instant>,
}

impl TailWindow {
    pub fn new() -> Self {
        Self { last_audio: None }
    }

    /// 记录一次入站二进制帧。
    pub fn on_audio_frame(&mut self, now: Instant) {
        self.last_audio = Some(now);
    }

    /// 末个二进制帧的时刻（用于日志）。
    pub fn last_audio_at(&self) -> Option<Instant> {
        self.last_audio
    }

    /// 从 `now` 起仍需等待的宽限；已过期或从未收到音频帧时返回 0。
    pub fn remaining(&self, now: Instant) -> Duration {
        match self.last_audio {
            Some(t) => TAIL_WINDOW.saturating_sub(now.saturating_duration_since(t)),
            None => Duration::ZERO,
        }
    }

    /// 从 `now` 起尾窗是否已经关闭。
    pub fn is_expired(&self, now: Instant) -> bool {
        self.remaining(now).is_zero()
    }

    /// 收到 `listen/stop` 时调用：返回仍需保留的宽限与截止时刻。
    ///
    /// 契约 D8：尾窗必须从 `listen/stop` **起算**，而不是从末个音频帧起算——
    /// 设备 VAD 排空后才发 stop，stop 可能晚于末帧数百毫秒；若以末帧为基准，
    /// 这种情况下宽限会是 0，服务端会在 stop 当刻结束音频通道，丢掉在途末帧。
    pub fn on_listen_stop(&self, now: Instant) -> (Duration, Option<Instant>) {
        (TAIL_WINDOW, Some(now + TAIL_WINDOW))
    }
}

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

/// 查询串是否精确命中 MQTT 网关标记 `from=mqtt_gateway`。
///
/// 契约 I2：网关模式**只由查询参数决定**，不得按报文首字节嗅探；其它取值
/// （如 `from=mqtt_gateway2`）一律按普通连接处理。上游依据
/// `core/connection.py:226-230` 的 `request_path.endswith("?from=mqtt_gateway")`。
pub fn is_mqtt_gateway_query(query: Option<&str>) -> bool {
    query
        .unwrap_or_default()
        .split('&')
        .any(|pair| pair == "from=mqtt_gateway")
}

pub async fn handle_ws(
    ws: WebSocketUpgrade,
    headers: HeaderMap,
    RawQuery(query): RawQuery,
    axum::extract::State(state): axum::extract::State<AppState>,
) -> impl IntoResponse {
    let gateway = is_mqtt_gateway_query(query.as_deref());
    // 握手耗时从「收到 HTTP 升级请求」算起：设备 10s 内收不到 server hello 就断（§8.1 第 8 条）。
    let connected_at = Instant::now();
    // 库层兜底上限取设备能力中的最大值（8192B），避免在 hello 之前就把声明 mcp 的
    // ESP32 的 3KB `tools/list` 拒掉；真正的按设备分层（2048/8192）在 session 内执行，
    // 超限仍由服务端回带原因的 Close(1009)，而不是让库层静默断开。
    let ws = ws
        .max_message_size(MAX_AGGREGATE_BYTES_MCP)
        .max_frame_size(MAX_AGGREGATE_BYTES_MCP);
    match device_id_from_headers(&headers) {
        Some(id) => ws.on_upgrade(move |socket| session(socket, id, state, connected_at, gateway)),
        None => ws.on_upgrade(|mut socket| async move {
            let _ = socket
                .send(Message::Text(MISSING_DEVICE_ID_PROMPT.into()))
                .await;
            let _ = socket.send(Message::Close(None)).await;
        }),
    }
}

async fn session(
    mut socket: WebSocket,
    device_id: String,
    state: AppState,
    connected_at: Instant,
    gateway: bool,
) {
    let frame_mode = if gateway {
        FrameMode::MqttGateway
    } else {
        FrameMode::Negotiated
    };
    info!(device_id = %device_id, mqtt_gateway = gateway, "device connected");
    // 每连接一份工具表：接入层收设备上行、会话 actor 每轮注入工具并执行调用；
    // 连接结束即销毁，不跨连接共享（Issue #5 边界）。
    let tools = SharedToolTable::new(WsSession::new(device_id.clone()));
    serve_connection(
        &mut socket,
        &device_id,
        &state,
        connected_at,
        &tools,
        frame_mode,
    )
    .await;
    // 清在途工具调用：等待设备回执的会话 actor 立即按「连接已关闭」收尾，
    // 不必空等 30s 工具超时。
    tools.close().await;
    info!(device_id = %device_id, "device disconnected");
}

/// 连接内的收发主循环；返回即表示连接结束（关闭、超限或空闲超时）。
async fn serve_connection(
    socket: &mut WebSocket,
    device_id: &str,
    state: &AppState,
    connected_at: Instant,
    tools: &SharedToolTable,
    frame_mode: FrameMode,
) {
    let idle = Duration::from_secs(state.config.close_connection_no_voice_time);
    let abort = AbortToken::new();
    let mut command_tx: Option<mpsc::Sender<SessionCommand>> = None;
    let mut output_rx: Option<mpsc::Receiver<SessionOutput>> = None;
    let mut session_id: Option<String> = None;

    // 设备能力只看 hello 声明；未收到 hello 前一律「不支持任何可选能力」。
    let mut features = Features::default();
    let mut tail = TailWindow::new();
    // `listen/stop` 之后仍要收尾的截止时刻（仅在尾窗开启时存在）。
    // 上行收尾窗口的强制力在 session actor（`STOP_UPLINK_WINDOW`）；
    // 这里用于接入层观测与迟到帧重新计时。
    let mut tail_deadline: Option<tokio::time::Instant> = None;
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
                        debug!(device_id = %device_id, len = text.len(), "收到文本帧");
                        if let Err(v) = check_inbound_text(text.len(), &features) {
                            warn!(
                                device_id = %device_id,
                                kind = v.kind.label(),
                                len = v.len,
                                limit = v.limit,
                                "入站消息超限，回带原因的 Close"
                            );
                            let _ = socket
                                .send(Message::Close(Some(CloseFrame {
                                    code: CLOSE_CODE_MESSAGE_TOO_BIG,
                                    reason: Utf8Bytes::from(v.close_reason()),
                                })))
                                .await;
                            return;
                        }

                        let parsed: ClientMessage = match serde_json::from_str(&text) {
                            Ok(p) => p,
                            Err(e) => {
                                warn!(device_id = %device_id, error = %e, raw = %text, "无法解析的文本帧");
                                continue;
                            }
                        };

                        if let ClientMessage::Hello(h) = &parsed {
                            features = h.features.clone();
                            tools.set_features(h.features.clone()).await;
                            let elapsed = connected_at.elapsed();
                            info!(
                                device_id = %device_id,
                                hello_handshake_ms = elapsed.as_millis(),
                                text_delta = features.supports_text_delta(),
                                text_sentence = features.supports_text_sentence(),
                                mcp = features.supports_mcp(),
                                aec = features.supports_aec(),
                                "收到设备 hello，按设备声明判定能力"
                            );
                            if elapsed > HELLO_DEADLINE {
                                warn!(
                                    device_id = %device_id,
                                    hello_handshake_ms = elapsed.as_millis(),
                                    deadline_ms = HELLO_DEADLINE.as_millis(),
                                    "server hello 超出设备 10s 时限，设备可能已判定连接失败"
                                );
                            }
                        }

                        if let ClientMessage::Listen(Listen { state: listen_state, .. }) = &parsed {
                            if matches!(listen_state, ListenState::Stop) {
                                // 尾窗从 stop 起算（契约 D8）：stop 可能晚于末帧数百毫秒。
                                let now = Instant::now();
                                let (grace, deadline) = tail.on_listen_stop(now);
                                tail_deadline = deadline.map(tokio::time::Instant::from_std);
                                info!(
                                    device_id = %device_id,
                                    tail_window_ms = grace.as_millis(),
                                    "收到 listen/stop；尾窗从 stop 起算，音频通道延后关闭"
                                );
                            }
                            if let Some(tx) = &command_tx {
                                let cmd = match listen_state {
                                    ListenState::Start => Some(SessionCommand::ListenStart),
                                    ListenState::Stop => Some(SessionCommand::ListenStop),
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

                        // 设备能力上报：iot 描述符与 mcp 回执都只更新本连接的工具表。
                        if let ClientMessage::Iot(uplink) = &parsed {
                            tools.handle_iot_uplink(uplink).await;
                            continue;
                        }

                        if let ClientMessage::Mcp(mcp) = &parsed {
                            match &mcp.payload {
                                Some(payload) => {
                                    for reply in tools.handle_mcp_message(payload).await {
                                        if !send_downlink(socket, device_id, reply, &features).await {
                                            return;
                                        }
                                    }
                                }
                                None => warn!(device_id = %device_id, "mcp 帧缺 payload，忽略"),
                            }
                            continue;
                        }

                        let reply = handle_client_message(&parsed, state).await;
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
                                    SessionParams {
                                        providers,
                                        audio_params: params,
                                        version,
                                        session_id: hello.session_id.clone(),
                                        tools: tools.clone(),
                                        stop_window: STOP_UPLINK_WINDOW,
                                        frame_mode,
                                    },
                                    abort.clone(),
                                );
                                command_tx = Some(tx);
                                output_rx = Some(rx);
                                session_id = Some(hello.session_id.clone());
                            }
                            tools.set_session_id(hello.session_id.clone()).await;
                        }

                        if let Some(sid) = &session_id {
                            debug!(device_id = %device_id, session_id = %sid, "会话已建立");
                        }
                        let is_hello = matches!(&reply, ServerMessage::Hello(_));
                        if !send_downlink(socket, device_id, reply, &features).await {
                            return;
                        }
                        // 声明 features.mcp 的 ESP32：server hello 之后按上游顺序补发
                        // mcp initialize(id=1) 与 tools_list(id=2)；未声明 mcp 的设备
                        // （含小鸿）不得收到任何 mcp 报文。
                        if is_hello {
                            tools.reset_tool_call_ids().await;
                            for frame in crate::tools::mcp_bootstrap_frames(&features) {
                                if !send_downlink(socket, device_id, frame, &features).await {
                                    return;
                                }
                            }
                        }
                    }
                    Message::Binary(buf) => {
                        debug!(device_id = %device_id, len = buf.len(), "收到音频帧");
                        if let Err(v) = check_inbound_binary(buf.len()) {
                            warn!(
                                device_id = %device_id,
                                kind = v.kind.label(),
                                len = v.len,
                                limit = v.limit,
                                "入站音频帧超限，回带原因的 Close"
                            );
                            let _ = socket
                                .send(Message::Close(Some(CloseFrame {
                                    code: CLOSE_CODE_MESSAGE_TOO_BIG,
                                    reason: Utf8Bytes::from(v.close_reason()),
                                })))
                                .await;
                            return;
                        }
                        // 尾窗期间仍有在途音频到达：从此刻重新计时，避免提前结束通道。
                        tail.on_audio_frame(Instant::now());
                        if tail_deadline.is_some() {
                            tail_deadline =
                                Some(tokio::time::Instant::from_std(Instant::now() + TAIL_WINDOW));
                        }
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
            _ = async {
                match tail_deadline {
                    Some(t) => tokio::time::sleep_until(t).await,
                    None => std::future::pending().await,
                }
            } => {
                // 尾窗到期：此处是 #3 音频流水线真正结束音频通道的位置。
                tail_deadline = None;
                info!(
                    device_id = %device_id,
                    tail_window_ms = TAIL_WINDOW.as_millis(),
                    "尾窗到期，音频通道收尾完成"
                );
            }
            out = out_fut => {
                let Some(out) = out else { continue };
                if abort.is_aborted(out.generation) {
                    continue;
                }
                match out.payload {
                    OutputPayload::Text(message) => {
                        if !downlink_allowed(&message, &features) {
                            warn!(
                                device_id = %device_id,
                                "设备未声明对应能力，已拒绝该下行消息（不下发 mcp）"
                            );
                            continue;
                        }
                        let text = match serde_json::to_string(&message) {
                            Ok(t) => t,
                            Err(e) => {
                                warn!(device_id = %device_id, error = %e, "下行消息序列化失败，已跳过");
                                continue;
                            }
                        };
                        if let Err(v) = check_outbound(text.len()) {
                            warn!(
                                device_id = %device_id,
                                kind = v.kind.label(),
                                len = v.len,
                                limit = v.limit,
                                "出站消息超限，拒绝发送（设备无法解析大 payload）"
                            );
                            continue;
                        }
                        if socket.send(Message::Text(text.into())).await.is_err() {
                            return;
                        }
                    }
                    OutputPayload::Audio(frame) => {
                        if let Err(v) = check_outbound(frame.len()) {
                            warn!(
                                device_id = %device_id,
                                kind = v.kind.label(),
                                len = v.len,
                                limit = v.limit,
                                "出站音频帧超限，拒绝发送"
                            );
                            continue;
                        }
                        if socket.send(Message::Binary(frame.into())).await.is_err() {
                            return;
                        }
                    }
                }
            }
        }
    }
}

/// 下发一条消息，统一走能力闸与发送尺寸闸。
///
/// 返回 `false` 表示连接不可继续（发送失败或出站消息非法），调用方应结束会话。
async fn send_downlink(
    socket: &mut WebSocket,
    device_id: &str,
    reply: ServerMessage,
    features: &Features,
) -> bool {
    if !downlink_allowed(&reply, features) {
        warn!(
            device_id = %device_id,
            "设备未声明对应能力，已拒绝该下行消息（不下发 mcp）"
        );
        return true;
    }
    let text = match serde_json::to_string(&reply) {
        Ok(t) => t,
        Err(e) => {
            warn!(device_id = %device_id, error = %e, "下行消息序列化失败，已跳过");
            return true;
        }
    };
    if let Err(v) = check_outbound(text.len()) {
        warn!(
            device_id = %device_id,
            kind = v.kind.label(),
            len = v.len,
            limit = v.limit,
            "出站消息超限，拒绝发送（设备无法解析大 payload）"
        );
        return true;
    }
    socket.send(Message::Text(text.into())).await.is_ok()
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
        ClientMessage::Iot(_) | ClientMessage::Mcp(_) => None,
        // `type=server` 是管理端控制消息（manager-api → server），设备 WS 上出现只说明对端
        // 用错了通道；记日志但不改变会话状态（Issue #10 第 3 项：显式建模而非 Unknown）。
        ClientMessage::Server(control) => {
            debug!(action = %control.action, "忽略设备 WS 上的管理端 server 控制消息");
            None
        }
        ClientMessage::Unknown => None,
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
    /// 小鸿 hello 的真实报文（知识文档 §3.2）：仅 `text_delta`/`text_sentence`。
    const XIAOHONG_HELLO: &str = r#"{"type":"hello","version":1,"features":{"text_delta":true,"text_sentence":true},"transport":"websocket","audio_params":{"format":"opus","sample_rate":16000,"channels":1,"frame_duration":40}}"#;

    fn cfg() -> xz_core::config::Config {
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
        .unwrap()
    }

    #[tokio::test]
    async fn hello_echoes_device_audio_params() {
        let state = AppState::new(cfg());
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
        let state = AppState::new(cfg()); // 服务端配置是 16000/40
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
        let state = AppState::new(cfg());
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

    /// 契约 I2：查询串必须精确命中 `from=mqtt_gateway` 才进入网关帧模式。
    #[test]
    fn mqtt_gateway_query_requires_exact_match() {
        assert!(is_mqtt_gateway_query(Some("from=mqtt_gateway")));
        assert!(is_mqtt_gateway_query(Some("a=1&from=mqtt_gateway")));
        assert!(is_mqtt_gateway_query(Some("from=mqtt_gateway&b=2")));
        // 非精确取值不得进入网关模式
        assert!(!is_mqtt_gateway_query(Some("from=mqtt_gateway2")));
        assert!(!is_mqtt_gateway_query(Some("from=other")));
        assert!(!is_mqtt_gateway_query(Some("xfrom=mqtt_gateway")));
        assert!(!is_mqtt_gateway_query(Some("")));
        assert!(!is_mqtt_gateway_query(None));
    }

    /// 契约 C5：server hello 必须带非空 session_id、transport=websocket，且 type=hello。
    #[tokio::test]
    async fn server_hello_contains_session_id_and_transport() {
        let state = AppState::new(cfg());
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
        assert_uuid_v4(sid);
    }

    /// 契约 C4：`session_id` 必须是 RFC 4122 **UUID v4**——用正则做形状校验，
    /// 而不是数连字符（`4` 版本位与 `[89ab]` 变体位都要卡住）。
    #[tokio::test]
    async fn session_id_matches_rfc4122_v4_regex() {
        let state = AppState::new(cfg());
        let hello = ClientMessage::Hello(xz_protocol::json::Hello {
            version: 1,
            transport: "websocket".into(),
            audio_params: None,
            features: Default::default(),
        });
        // 多轮生成，降低「碰巧合法」的概率
        for _ in 0..32 {
            let Some(ServerMessage::Hello(h)) = handle_client_message(&hello, &state).await else {
                panic!("应回 server hello");
            };
            assert_uuid_v4(&h.session_id);
        }
    }

    /// RFC 4122 v4 的字面正则（版本位 `4`、变体位 `[89ab]`），不引入 regex 依赖，
    /// 因此在这里手写等价校验并显式对照正则的每一段。
    fn assert_uuid_v4(s: &str) {
        let hex = |c: char| c.is_ascii_hexdigit();
        let b = s.as_bytes();
        assert_eq!(b.len(), 36, "UUID 长度必须是 36: {s}");
        for (i, c) in s.chars().enumerate() {
            match i {
                8 | 13 | 18 | 23 => assert_eq!(c, '-', "第 {i} 位必须是连字符: {s}"),
                _ => assert!(hex(c), "第 {i} 位必须是十六进制字符: {s}"),
            }
        }
        assert_eq!(&s[14..15], "4", "版本位必须是 4（UUIDv4）: {s}");
        assert!(
            ["8", "9", "a", "b", "A", "B"].contains(&&s[19..20]),
            "变体位必须是 10xx: {s}"
        );
        assert!(
            s.chars()
                .all(|c| c.is_ascii_lowercase() || c == '-' || c.is_ascii_digit()),
            "输出使用小写十六进制: {s}"
        );
    }

    /// 契约 C6：设备未上报 audio_params 时才回落到服务端配置（上报了就必须回显）。
    #[tokio::test]
    async fn hello_without_audio_params_falls_back_to_config() {
        let state = AppState::new(cfg());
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
    /// 契约 C1（接入层）：真实小鸿 hello 样本走 handler 后，
    /// 回包必须携带设备参数且应答路径是「即时」的（远小于设备 10s 时限）。
    #[tokio::test]
    async fn real_xiaohong_hello_is_answered_immediately() {
        let state = AppState::new(cfg());
        let ClientMessage::Hello(hello) = serde_json::from_str(XIAOHONG_HELLO).unwrap() else {
            panic!("小鸿 hello 样本必须可解析");
        };
        // 能力判定只看设备声明：小鸿不声明 mcp/aec
        assert!(!hello.features.supports_mcp());
        assert!(!hello.features.supports_aec());

        let started = Instant::now();
        let reply = handle_client_message(&ClientMessage::Hello(hello), &state)
            .await
            .expect("必须回 server hello");
        let elapsed = started.elapsed();
        assert!(
            elapsed < HELLO_DEADLINE,
            "server hello 构造耗时 {elapsed:?} 超出设备 10s 时限"
        );
        // 即时性：纯内存构造，本机应在毫秒量级（留三个数量级的余量避免抖动）
        assert!(
            elapsed < Duration::from_secs(1),
            "应答必须即时生成，实际 {elapsed:?}"
        );
        let v = serde_json::to_value(&reply).unwrap();
        assert_eq!(v["audio_params"]["sample_rate"], 16000);
        assert_eq!(v["audio_params"]["frame_duration"], 40);
        assert!(v.get("session_id").is_some());
    }

    /// 契约 C7：server hello 序列化后必须远小于设备 2048B 聚合上限
    /// （否则设备连 hello 都解析不了）。
    #[tokio::test]
    async fn server_hello_fits_device_aggregate_limit() {
        let state = AppState::new(cfg());
        let hello = ClientMessage::Hello(xz_protocol::json::Hello {
            version: 1,
            transport: "websocket".into(),
            audio_params: None,
            features: Default::default(),
        });
        let reply = handle_client_message(&hello, &state).await.unwrap();
        let text = serde_json::to_string(&reply).unwrap();
        assert_eq!(check_outbound(text.len()), Ok(()));
        assert!(
            text.len() < MAX_AGGREGATE_BYTES,
            "server hello {}B 必须小于设备聚合上限 {}B",
            text.len(),
            MAX_AGGREGATE_BYTES
        );
    }

    /// 契约 B4：未声明 `mcp` 的设备入站文本消息（分片聚合后）超过 2048B 必须被判为越界，
    /// 且 Close reason 可诊断（带类型、实际长度与上限）。
    #[test]
    fn inbound_text_over_aggregate_limit_is_diagnosable() {
        let features = Features::default();
        assert_eq!(check_inbound_text(MAX_AGGREGATE_BYTES, &features), Ok(()));
        let v = check_inbound_text(MAX_AGGREGATE_BYTES + 1, &features).unwrap_err();
        assert_eq!(v.kind, LimitKind::TextAggregate);
        assert_eq!((v.len, v.limit), (2049, 2048));
        let reason = v.close_reason();
        assert!(reason.contains("text_aggregate"), "{reason}");
        assert!(reason.contains("2049"), "{reason}");
        assert!(reason.contains("2048"), "{reason}");
        // Close reason 有 123 字节的协议上限，必须留余量
        assert!(reason.len() < 123, "close reason 过长: {reason}");
        assert_eq!(
            v.to_string(),
            "text_aggregate 超限: 2049 字节 > 2048 字节上限"
        );
    }

    /// 契约 B4：声明 `mcp` 的 ESP32 设备，3KB 的 `tools/list` 文本帧必须放行，
    /// 不得被小鸿的 2048B 聚合上限打断（`mcp_server.cc:348` kMaxPayloadSize=8000）。
    #[test]
    fn mcp_device_three_kb_tools_list_passes_text_limit() {
        let features = Features {
            mcp: true,
            ..Default::default()
        };
        assert_eq!(inbound_text_limit(&features), MAX_AGGREGATE_BYTES_MCP);
        // 3KB 的 tools/list 请求
        assert_eq!(check_inbound_text(3 * 1024, &features), Ok(()));
        // ESP32 声明的最大 payload 同样必须放行
        assert_eq!(
            check_inbound_text(ESP32_MCP_MAX_PAYLOAD_BYTES, &features),
            Ok(())
        );
    }

    /// 契约 B4：小鸿未声明 `mcp`，2049B 文本仍判越界，会话据此回 Close(1009)。
    #[test]
    fn xiaohong_text_over_aggregate_limit_still_closes_1009() {
        let ClientMessage::Hello(xh) = serde_json::from_str(XIAOHONG_HELLO).unwrap() else {
            panic!("小鸿 hello 样本必须可解析");
        };
        assert!(!xh.features.supports_mcp());
        assert_eq!(inbound_text_limit(&xh.features), MAX_AGGREGATE_BYTES);
        let v = check_inbound_text(MAX_AGGREGATE_BYTES + 1, &xh.features).unwrap_err();
        assert_eq!(v.kind, LimitKind::TextAggregate);
        assert_eq!((v.len, v.limit), (2049, 2048));
        assert_eq!(CLOSE_CODE_MESSAGE_TOO_BIG, 1009);
    }

    /// 契约 B4：入站二进制帧超过 4096B 必须被判为越界。
    #[test]
    fn inbound_binary_over_frame_limit_is_diagnosable() {
        assert_eq!(check_inbound_binary(MAX_FRAME_BYTES), Ok(()));
        let v = check_inbound_binary(MAX_FRAME_BYTES + 1).unwrap_err();
        assert_eq!(v.kind, LimitKind::BinaryFrame);
        assert_eq!((v.len, v.limit), (4097, 4096));
        assert!(v.close_reason().contains("binary_frame"));
        // 小鸿实际上行帧只有 80B opus，4096 已是很宽的上限
        assert_eq!(check_inbound_binary(80), Ok(()));
    }

    /// 契约 B4：出站消息超过 8192B 必须被拒绝发送（设备解析不了大 payload）。
    #[test]
    fn outbound_over_send_limit_is_diagnosable() {
        assert_eq!(check_outbound(MAX_SEND_BYTES), Ok(()));
        let v = check_outbound(MAX_SEND_BYTES + 1).unwrap_err();
        assert_eq!(v.kind, LimitKind::Outbound);
        assert_eq!((v.len, v.limit), (8193, 8192));
        assert!(v.close_reason().contains("outbound"));
        // 三个上限的关系必须成立：聚合 < 单帧 < 发送（编译期常量断言）
        const { assert!(MAX_AGGREGATE_BYTES < MAX_FRAME_BYTES) };
        const { assert!(MAX_FRAME_BYTES < MAX_SEND_BYTES) };
    }

    /// 契约 C8：设备只声明 `text_delta`/`text_sentence` 时不得下发 `mcp`；
    /// 声明了 `mcp` 的 ESP32 设备则允许。
    #[test]
    fn mcp_downlink_is_gated_by_declared_capability() {
        let ClientMessage::Hello(xh) = serde_json::from_str(XIAOHONG_HELLO).unwrap() else {
            panic!()
        };
        let mcp = ServerMessage::Mcp(xz_protocol::json::Mcp { payload: None });
        assert!(
            !downlink_allowed(&mcp, &xh.features),
            "小鸿不声明 mcp，不得下发 mcp 消息"
        );
        // 其它下行消息不受该闸影响
        assert!(downlink_allowed(
            &ServerMessage::Tts(xz_protocol::json::Tts {
                state: xz_protocol::json::TtsState::Stop,
                text: None,
                session_id: None,
            }),
            &xh.features
        ));

        let mut esp32 = xh.features.clone();
        esp32.mcp = true;
        assert!(downlink_allowed(&mcp, &esp32));
    }

    /// 契约 D8：尾窗——末个二进制帧之后 200ms 内仍算「在途音频未排空」。
    #[test]
    fn tail_window_grace_after_last_binary_frame() {
        let mut tail = TailWindow::new();
        assert_eq!(tail.remaining(Instant::now()), Duration::ZERO);

        let t0 = Instant::now();
        tail.on_audio_frame(t0);
        assert_eq!(tail.remaining(t0), TAIL_WINDOW);
        assert_eq!(
            tail.remaining(t0 + Duration::from_millis(150)),
            Duration::from_millis(50)
        );
        assert!(tail.remaining(t0 + TAIL_WINDOW).is_zero());
        assert!(tail.is_expired(t0 + Duration::from_millis(201)));

        // 新的二进制帧重新计时
        tail.on_audio_frame(t0 + Duration::from_millis(100));
        assert_eq!(
            tail.remaining(t0 + Duration::from_millis(150)),
            Duration::from_millis(150)
        );
    }

    /// 契约 D8：尾窗从 `listen/stop` 起算，至少保留 200ms——
    /// 即使 stop 晚于末个二进制帧 300ms（设备 VAD 排空耗时），也不得在 stop 当刻结束通道。
    #[test]
    fn listen_stop_inside_tail_window_keeps_audio_open() {
        let mut tail = TailWindow::new();
        let t0 = Instant::now();
        tail.on_audio_frame(t0);

        let stop = t0 + Duration::from_millis(120);
        let (grace, deadline) = tail.on_listen_stop(stop);
        assert_eq!(grace, TAIL_WINDOW);
        assert_eq!(deadline, Some(stop + TAIL_WINDOW));

        // stop 落在末帧 + 200ms 之外：仍须从 stop 起算满 200ms，而不是 grace=0。
        let stop = t0 + Duration::from_millis(300);
        let (grace, deadline) = tail.on_listen_stop(stop);
        assert_eq!(grace, TAIL_WINDOW, "尾窗必须从 stop 起算");
        assert_eq!(deadline, Some(stop + TAIL_WINDOW));
    }
}
