//! 一次 WS 语音会话的状态机与音频链路驱动。
//!
//! 上游对应 `core/connection.py`：连接/会话生命周期与「音频 → VAD → ASR → LLM → TTS」
//! 的编排。这里把编排放在 `xz-server` 的会话层（非 handler），协议编解码复用
//! `xz-protocol`，provider 能力复用 `xz-provider` 的 trait。

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use async_trait::async_trait;
use serde_json::Value;
use tokio::sync::mpsc;
use tracing::{debug, warn};
use xz_core::audio::AudioParams;
use xz_core::{Error, Result};
use xz_protocol::binary::{encode_gateway, parse_gateway, AudioFrame, ProtocolVersion, TYPE_AUDIO};
use xz_protocol::json::{ServerMessage, TextPayload, Tts, TtsState};
use xz_provider::{LlmChunk, Message, ProviderBundle, Role, ToolCall};

use crate::text;
use crate::tools::{SharedToolTable, ToolOutcome, TOOL_CALL_TIMEOUT};

/// `listen stop` 之后的上行收尾窗口。小鸿固件在 VAD 段结束时发 `listen stop`，
/// 但最后 1~2 帧二进制可能仍在途；服务端不能收到 stop 就立即关闭音频通道
/// （`docs/knowledge/03-xiaohong-device-integration.md` §8.1、§9.3；设备依据 `agent_task.c:878-901`）。
pub const STOP_UPLINK_WINDOW: Duration = Duration::from_millis(200);

const SYSTEM_PROMPT: &str = "你是一个简洁、友好的语音助手，回答尽量口语化且短。";

/// 连接级音频帧模式。
///
/// **模式只由 WS 查询参数 `from=mqtt_gateway` 决定，禁止按报文首字节嗅探**
/// （契约 I2；网关 16B 头与 v2 头字节 0 语义不同）。非网关连接沿用
/// [`ProtocolVersion`] 的 v1/v2/v3 行为，网关连接走网关 16B 布局。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum FrameMode {
    /// 普通 WS 直连：按 OTA 协商的 v1/v2/v3 收发。
    #[default]
    Negotiated,
    /// MQTT 网关连接：上下行均使用 16B 网关头（知识文档 §5.4）。
    MqttGateway,
}

/// 一轮对话内最多允许的工具调用往返次数。
///
/// LLM 可能反复要求调用工具（或对同一结果反复求解），没有上限会让会话卡在
/// 「执行 → 回填 → 再执行」的循环里，设备侧看到的是长时间无下行。到上限后按
/// 已产出的内容收尾（不再继续下一轮）。
pub const MAX_TOOL_ROUNDS: usize = 4;

/// 等待设备工具回执期间检查 `abort` 的间隔：设备 abort 时不必等满 30s 超时。
const TOOL_ABORT_POLL: Duration = Duration::from_millis(50);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SessionState {
    Idle,
    Listening,
    Thinking,
    Speaking,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SessionEvent {
    ListenStart,
    ListenStop,
    Utterance,
    FirstAudio,
    TurnDone,
    Abort,
}

/// 状态转移，对齐上游 `core/connection.py` 的 Idle→Listening→Thinking→Speaking 语义。
pub fn next_state(state: SessionState, event: SessionEvent) -> SessionState {
    match (state, event) {
        (_, SessionEvent::Abort) => SessionState::Idle,
        (SessionState::Idle, SessionEvent::ListenStart) => SessionState::Listening,
        (SessionState::Listening, SessionEvent::ListenStop) => SessionState::Idle,
        (SessionState::Listening, SessionEvent::Utterance) => SessionState::Thinking,
        (SessionState::Thinking, SessionEvent::FirstAudio) => SessionState::Speaking,
        (SessionState::Speaking, SessionEvent::TurnDone) => SessionState::Idle,
        (state, _) => state,
    }
}

/// 取消令牌：abort 时自增代次，所有携带旧代次的输出都被视为过期。
#[derive(Debug, Clone, Default)]
pub struct AbortToken {
    generation: Arc<AtomicU64>,
}

impl AbortToken {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn generation(&self) -> u64 {
        self.generation.load(Ordering::SeqCst)
    }

    /// 立即作废当前轮次（设备 abort / 新唤醒）。
    pub fn abort(&self) {
        self.generation.fetch_add(1, Ordering::SeqCst);
    }

    pub fn is_aborted(&self, generation: u64) -> bool {
        self.generation() != generation
    }
}

#[derive(Debug, Clone, PartialEq)]
pub enum OutputPayload {
    Text(ServerMessage),
    Audio(Vec<u8>),
}

#[derive(Debug, Clone, PartialEq)]
pub struct SessionOutput {
    pub generation: u64,
    pub payload: OutputPayload,
}

#[async_trait]
pub trait SessionSink: Send {
    async fn publish(&mut self, out: SessionOutput) -> Result<()>;
}

pub struct ChannelSink {
    tx: mpsc::Sender<SessionOutput>,
}

#[async_trait]
impl SessionSink for ChannelSink {
    async fn publish(&mut self, out: SessionOutput) -> Result<()> {
        self.tx
            .send(out)
            .await
            .map_err(|_| Error::Protocol("会话输出通道已关闭".into()))
    }
}

pub struct VoiceSession {
    pub state: SessionState,
    audio_params: AudioParams,
    version: ProtocolVersion,
    frame_mode: FrameMode,
    gateway_sequence: u32,
    session_id: String,
    decoder: Box<dyn xz_provider::codec::AudioCodec>,
    vad: Box<dyn xz_provider::Vad>,
    asr: Box<dyn xz_provider::Asr>,
    llm: Box<dyn xz_provider::Llm>,
    tts: Box<dyn xz_provider::Tts>,
    /// 本连接的工具表：每轮 LLM 请求前取 `ToolSpec`，工具调用经它执行（契约 H6/H7）。
    tools: SharedToolTable,
    /// 等待设备工具回执的超时（缺省 [`TOOL_CALL_TIMEOUT`]，即上游的 30s）。
    tool_timeout: Duration,
    history: Vec<Message>,
    generation: u64,
    stop_window: Duration,
    stop_window_deadline: Option<Instant>,
    timestamp_ms: u32,
}

impl VoiceSession {
    pub fn new(
        providers: ProviderBundle,
        audio_params: AudioParams,
        version: ProtocolVersion,
        session_id: String,
        tools: SharedToolTable,
        stop_window: Duration,
        frame_mode: FrameMode,
    ) -> Self {
        Self {
            state: SessionState::Idle,
            audio_params,
            version,
            frame_mode,
            gateway_sequence: 0,
            session_id,
            decoder: providers.codec,
            vad: providers.vad,
            asr: providers.asr,
            llm: providers.llm,
            tts: providers.tts,
            tools,
            tool_timeout: TOOL_CALL_TIMEOUT,
            history: Vec::new(),
            generation: 0,
            stop_window,
            stop_window_deadline: None,
            timestamp_ms: 0,
        }
    }

    /// 覆盖工具回执超时（生产用缺省 30s，测试用小值以免等满整轮）。
    pub fn with_tool_timeout(mut self, tool_timeout: Duration) -> Self {
        self.tool_timeout = tool_timeout;
        self
    }

    /// 本轮对话累积的历史（含 `assistant(tool_calls)` 与 `tool` 回填）。
    pub fn history(&self) -> &[Message] {
        &self.history
    }

    pub fn audio_params(&self) -> &AudioParams {
        &self.audio_params
    }

    pub fn on_listen_start(&mut self, generation: u64) {
        self.generation = generation;
        self.state = next_state(self.state, SessionEvent::ListenStart);
        self.stop_window_deadline = None;
        self.vad.reset();
    }

    /// `listen stop`：当前句立即收尾并驱动一轮 LLM/TTS，同时开启上行收尾窗口，
    /// 窗口内继续接纳在途音频帧（不依赖服务端 VAD 是否已经切句）。
    pub async fn on_listen_stop(
        &mut self,
        token: &AbortToken,
        sink: &mut dyn SessionSink,
    ) -> Result<()> {
        if self.state != SessionState::Listening {
            debug!(
                state = ?self.state,
                "非 Listening 状态收到 listen stop，忽略 ASR 收尾"
            );
            return Ok(());
        }
        self.finalize_asr(token, sink).await?;
        // 收尾窗口从「本轮 LLM/TTS 完成、actor 重新可处理命令」起算：
        // 期间到达（或已排队）的在途帧仍能进入 VAD/ASR，不会被下行耗时挤掉。
        self.stop_window_deadline = Some(Instant::now() + self.stop_window);
        if self.state == SessionState::Listening {
            self.state = next_state(self.state, SessionEvent::ListenStop);
        }
        Ok(())
    }

    /// 收尾窗口到期：关闭上行通道并回到 Idle。
    pub fn close_stop_window(&mut self) {
        if self.stop_window_deadline.take().is_some() {
            self.state = SessionState::Idle;
            self.vad.reset();
        }
    }

    pub fn stop_window_deadline(&self) -> Option<Instant> {
        self.stop_window_deadline
    }

    pub async fn abort(&mut self, generation: u64, sink: &mut dyn SessionSink) -> Result<()> {
        self.generation = generation;
        self.state = next_state(self.state, SessionEvent::Abort);
        self.stop_window_deadline = None;
        self.vad.reset();
        // 上游 abortHandler.py:9-19：清队列后补一条 `tts stop`，设备靠它结束播放态。
        self.emit(
            sink,
            generation,
            OutputPayload::Text(ServerMessage::Tts(Tts {
                state: TtsState::Stop,
                text: None,
                session_id: Some(self.session_id.clone()),
            })),
        )
        .await
    }

    /// 处理一个设备二进制帧：按协商版本解析 → 解码 → VAD → ASR，句尾触发一轮 LLM/TTS。
    pub async fn push_frame(
        &mut self,
        buf: &[u8],
        token: &AbortToken,
        sink: &mut dyn SessionSink,
    ) -> Result<()> {
        let accepting =
            self.state == SessionState::Listening || self.stop_window_deadline.is_some();
        if !accepting {
            debug!(
                state = ?self.state,
                len = buf.len(),
                "非 Listening 且无 stop 收尾窗口，丢弃上行音频帧"
            );
            return Ok(());
        }
        let payload = match self.frame_mode {
            FrameMode::MqttGateway => {
                // 契约 I5/I6：只读 [8:12] timestamp，音频取 [16..] 到结尾；
                // len < 16 回退裸 opus（不校验首字节，网关帧没有可嗅探的版本）。
                parse_gateway(buf).payload
            }
            FrameMode::Negotiated => {
                let frame = AudioFrame::parse(self.version, buf)
                    .map_err(|e| Error::Protocol(e.to_string()))?;
                if frame.kind != TYPE_AUDIO {
                    debug!(kind = frame.kind, "非音频类型的二进制帧，忽略");
                    return Ok(());
                }
                frame.payload
            }
        };
        let pcm = self.decoder.decode(payload)?;
        let (_speech, segment_end) = self.vad.push(&pcm)?;
        let _ = self.asr.feed(&pcm).await?;
        // 收尾窗口内只接纳在途帧，不再发起新的一轮对话。
        if segment_end
            && self.state == SessionState::Listening
            && self.stop_window_deadline.is_none()
        {
            self.finalize_asr(token, sink).await?;
        }
        Ok(())
    }

    async fn finalize_asr(&mut self, token: &AbortToken, sink: &mut dyn SessionSink) -> Result<()> {
        match self.asr.finish().await? {
            Some(text) if !text.trim().is_empty() => self.run_turn(text, token, sink).await,
            Some(_) => {
                debug!("ASR 收尾返回空文本，忽略");
                Ok(())
            }
            None => {
                debug!("ASR 收尾无文本，忽略");
                Ok(())
            }
        }
    }

    async fn run_turn(
        &mut self,
        text: String,
        token: &AbortToken,
        sink: &mut dyn SessionSink,
    ) -> Result<()> {
        let generation = self.generation;
        if token.is_aborted(generation) || self.state == SessionState::Idle {
            return Ok(());
        }

        // 下行展示清洗：speaker JSON 只取 content，并剥除首尾标点/emoji
        // （上游 sendAudioHandle.py:318-347、textUtils.py:31-83）。
        // 清洗后为空（纯标点/空白/emoji）说明本轮无可展示内容，整轮跳过，
        // 避免下发空 stt 与空轮次触发的 LLM/TTS；原文只用于历史与 LLM 输入。
        let display_text = text::sanitize_stt_text(&text);
        if display_text.is_empty() {
            debug!(raw = %text, "stt 清洗后为空，跳过本轮，不下发 stt/tts");
            return Ok(());
        }

        self.state = next_state(self.state, SessionEvent::Utterance);
        self.emit(
            sink,
            generation,
            OutputPayload::Text(ServerMessage::Stt(TextPayload {
                text: Some(display_text),
                session_id: Some(self.session_id.clone()),
            })),
        )
        .await?;

        self.history.push(Message::user(text));

        let mut first_audio = true;
        // 最终回答的文本（最后一次 LLM 请求的产出），用于回填 assistant 历史。
        let mut answer: Option<String> = None;
        // 一轮用户输入可能触发多次 LLM 请求：LLM 要求调用设备工具时，服务端执行、
        // 把结果回填历史，再让 LLM 基于结果继续生成（契约 H9，上游
        // `intentHandler.py` 的「工具结果二次请求」等价路径）。
        for round in 0..=MAX_TOOL_ROUNDS {
            // 每轮重新取工具表：工具是设备 hello 后按连接上报的，可能在对话中途才到齐，
            // 不能只在会话启动时快照一次（契约 H6）。
            let tools = self.tools.tool_specs().await;
            let history = self.history.clone();
            let mut stream = self.llm.stream(SYSTEM_PROMPT, &history, &tools).await?;

            let mut assistant_text = String::new();
            let mut calls: Vec<ToolCall> = Vec::new();
            loop {
                if token.is_aborted(generation) {
                    return Ok(());
                }
                let Some(chunk) = stream.next_chunk().await? else {
                    break;
                };
                match chunk {
                    LlmChunk::Text(sentence) => {
                        if token.is_aborted(generation) {
                            return Ok(());
                        }
                        if first_audio {
                            self.state = next_state(self.state, SessionEvent::FirstAudio);
                            self.emit(
                                sink,
                                generation,
                                OutputPayload::Text(ServerMessage::Tts(Tts {
                                    state: TtsState::Start,
                                    text: None,
                                    session_id: Some(self.session_id.clone()),
                                })),
                            )
                            .await?;
                            first_audio = false;
                        }
                        self.emit(
                            sink,
                            generation,
                            OutputPayload::Text(ServerMessage::Tts(Tts {
                                state: TtsState::SentenceStart,
                                // 上游 send_tts_message 对 text 一律 check_emoji（去全部 emoji 与换行），
                                // 合成仍用原句，见 docs/knowledge/02 §9.10。
                                text: Some(text::strip_emoji(&sentence)),
                                session_id: Some(self.session_id.clone()),
                            })),
                        )
                        .await?;
                        let frames = self.tts.synthesize(&sentence, None).await?;
                        for frame in frames {
                            if token.is_aborted(generation) {
                                return Ok(());
                            }
                            let encoded = self.encode_audio(&frame);
                            self.emit(sink, generation, OutputPayload::Audio(encoded))
                                .await?;
                            self.timestamp_ms = self
                                .timestamp_ms
                                .wrapping_add(self.audio_params.frame_duration);
                        }
                        // `sentence_end` 服务端从不发送（docs/knowledge/02 §6、§9.10），
                        // 仅设备/digital-human 客户端解析，Rust 服务端不得主动下发。
                        assistant_text.push_str(&sentence);
                    }
                    // 工具调用本身不是可播报内容：先执行并回填结果，再继续下一轮 LLM，
                    // 由 LLM 决定还要不要再调用或直接回答（契约 H7/H8）。
                    LlmChunk::ToolCall(call) => calls.push(call),
                    LlmChunk::Done => break,
                }
            }

            if calls.is_empty() {
                answer = Some(assistant_text);
                break;
            }
            if round == MAX_TOOL_ROUNDS {
                warn!(
                    rounds = MAX_TOOL_ROUNDS,
                    calls = calls.len(),
                    "工具调用往返次数达上限，按已产出的内容收尾"
                );
                break;
            }

            // assistant 轮次必须携带 tool_calls，否则紧随其后的 `role=tool` 消息没有
            // 可对应的 id，OpenAI 兼容接口会 400（契约 H8、上游 message 组装语义）。
            // 记录 push 前的长度，供 abort 时整体回滚。
            let history_len = self.history.len();
            self.history
                .push(Message::assistant_tool_calls(assistant_text, calls.clone()));
            for call in calls {
                let Some(result) = self.execute_call(&call, token, sink).await? else {
                    // abort 打断工具等待：同一 `assistant(tool_calls)` 里可能有多个 call，
                    // 尚未回填的 id 会让历史出现「assistant(tool_calls) 无对应 tool 结果」，
                    // OpenAI 兼容端点会在该连接下一轮请求按 tools 协议 400（契约 H8）。
                    // 本轮整体作废，回滚到 push assistant 之前，避免遗留残缺序列；
                    // 不伪造 `success:false` 的伪回填（契约 H7）。
                    self.history.truncate(history_len);
                    return Ok(());
                };
                self.history
                    .push(Message::tool_result(call.id.clone(), result.to_string()));
            }
        }

        if first_audio {
            self.state = next_state(self.state, SessionEvent::TurnDone);
            return Ok(());
        }

        self.emit(
            sink,
            generation,
            OutputPayload::Text(ServerMessage::Tts(Tts {
                state: TtsState::Stop,
                text: None,
                session_id: Some(self.session_id.clone()),
            })),
        )
        .await?;
        self.history
            .push(Message::new(Role::Assistant, answer.unwrap_or_default()));
        self.state = next_state(self.state, SessionEvent::TurnDone);
        Ok(())
    }

    /// 执行一次 LLM 工具调用，返回回填给 LLM 的结果（`None` 表示期间收到 abort）。
    ///
    /// 未知工具由 `WsSession::execute_tool_call` 直接给出错误结果、`outbound` 为空
    /// （契约 H7：绝不下发成功帧）；命中工具时下行帧经会话输出通道发往设备，
    /// 本函数等待设备回执，超时按失败处理。
    async fn execute_call(
        &mut self,
        call: &ToolCall,
        token: &AbortToken,
        sink: &mut dyn SessionSink,
    ) -> Result<Option<Value>> {
        let generation = self.generation;
        let exec = self.tools.execute_tool_call(call).await;
        for frame in exec.outbound {
            self.emit(sink, generation, OutputPayload::Text(frame))
                .await?;
        }
        match exec.outcome {
            ToolOutcome::Ready(value) => Ok(Some(value)),
            ToolOutcome::Waiting(pending) => {
                let resolver = pending.resolve(self.tool_timeout);
                tokio::pin!(resolver);
                loop {
                    tokio::select! {
                        value = &mut resolver => return Ok(Some(value)),
                        _ = tokio::time::sleep(TOOL_ABORT_POLL) => {
                            if token.is_aborted(generation) {
                                return Ok(None);
                            }
                        }
                    }
                }
            }
        }
    }

    fn encode_audio(&mut self, payload: &[u8]) -> Vec<u8> {
        match self.frame_mode {
            FrameMode::MqttGateway => {
                // 契约 I4：timestamp = 系统毫秒 % 2^32（上游 `int(time.time()*1000) % 2**32`），
                // sequence 每包 +1。不复用 v2 的帧时长累加值。
                let timestamp_ms =
                    (chrono::Utc::now().timestamp_millis() as u64 % (1 << 32)) as u32;
                let sequence = self.gateway_sequence;
                self.gateway_sequence = self.gateway_sequence.wrapping_add(1);
                encode_gateway(sequence, timestamp_ms, payload)
            }
            FrameMode::Negotiated => match self.version {
                ProtocolVersion::V1 => payload.to_vec(),
                ProtocolVersion::V2 => {
                    AudioFrame::encode_v2(TYPE_AUDIO, self.timestamp_ms, payload)
                }
                ProtocolVersion::V3 => AudioFrame::encode_v3(TYPE_AUDIO, payload),
            },
        }
    }

    async fn emit(
        &self,
        sink: &mut dyn SessionSink,
        generation: u64,
        payload: OutputPayload,
    ) -> Result<()> {
        sink.publish(SessionOutput {
            generation,
            payload,
        })
        .await
    }
}

pub enum SessionCommand {
    ListenStart,
    ListenStop,
    Abort,
    Audio(Vec<u8>),
}

/// 启动会话 actor 所需的连接级参数（连接内固定不变）。
///
/// `tools` 是该连接的工具表句柄：接入层（`ws.rs`）收上行、会话 actor 取 `ToolSpec`
/// 并执行 `ToolCall`，两者共享同一份、随连接销毁，不跨连接共享。
pub struct SessionParams {
    pub providers: ProviderBundle,
    pub audio_params: AudioParams,
    pub version: ProtocolVersion,
    pub session_id: String,
    pub tools: SharedToolTable,
    pub stop_window: Duration,
    pub frame_mode: FrameMode,
}

/// 启动一个会话 actor，返回命令发送端与输出接收端。
pub fn spawn_session(
    params: SessionParams,
    token: AbortToken,
) -> (mpsc::Sender<SessionCommand>, mpsc::Receiver<SessionOutput>) {
    let SessionParams {
        providers,
        audio_params,
        version,
        session_id,
        tools,
        stop_window,
        frame_mode,
    } = params;
    let (cmd_tx, mut cmd_rx) = mpsc::channel::<SessionCommand>(64);
    let (out_tx, out_rx) = mpsc::channel::<SessionOutput>(128);

    tokio::spawn(async move {
        let mut session = VoiceSession::new(
            providers,
            audio_params,
            version,
            session_id,
            tools,
            stop_window,
            frame_mode,
        );
        let mut sink = ChannelSink { tx: out_tx };
        loop {
            let deadline = session
                .stop_window_deadline()
                .map(tokio::time::Instant::from_std);
            let timer = async {
                match deadline {
                    Some(deadline) => tokio::time::sleep_until(deadline).await,
                    None => std::future::pending().await,
                }
            };
            tokio::select! {
                cmd = cmd_rx.recv() => {
                    let Some(cmd) = cmd else { break };
                    match cmd {
                        SessionCommand::ListenStart => session.on_listen_start(token.generation()),
                        SessionCommand::ListenStop => {
                            if let Err(e) = session.on_listen_stop(&token, &mut sink).await {
                                warn!(error = %e, "listen stop 收尾失败");
                            }
                        }
                        SessionCommand::Abort => {
                            if let Err(e) = session.abort(token.generation(), &mut sink).await {
                                warn!(error = %e, "abort 处理失败");
                            }
                        }
                        SessionCommand::Audio(buf) => {
                            if let Err(e) = session.push_frame(&buf, &token, &mut sink).await {
                                warn!(error = %e, "音频帧处理失败");
                            }
                        }
                    }
                }
                _ = timer => session.close_stop_window(),
            }
        }
    });

    (cmd_tx, out_rx)
}

#[cfg(test)]
mod tests {
    use super::*;
    use xz_provider::codec::PcmLeCodec;
    use xz_provider::fixtures::{EnergyVad, FixtureAsr, FixtureLlm, FixtureTts};

    fn params() -> AudioParams {
        AudioParams {
            sample_rate: 16000,
            channels: 1,
            frame_duration: 40,
            format: "opus".into(),
        }
    }

    fn bundle() -> ProviderBundle {
        ProviderBundle {
            codec: Box::new(PcmLeCodec),
            vad: Box::new(EnergyVad::from_entry(&fixture_entry(
                "VAD",
                serde_json::json!({"silence_frames": 3}),
            ))),
            asr: Box::new(FixtureAsr::from_entry(&fixture_entry(
                "ASR",
                serde_json::json!({"text": "你好，我是小鸿。"}),
            ))),
            llm: Box::new(FixtureLlm::from_entry(&fixture_entry(
                "LLM",
                serde_json::json!({"chunks": ["你好，", "我是小智。"]}),
            ))),
            tts: Box::new(FixtureTts::from_entry(&fixture_entry(
                "TTS",
                serde_json::json!({"frames_per_sentence": 2, "frame_size": 8}),
            ))),
        }
    }

    fn fixture_entry(_name: &str, extra: serde_json::Value) -> xz_core::config::ProviderEntry {
        xz_core::config::ProviderEntry {
            r#type: "fixture".into(),
            extra: extra.as_object().cloned().unwrap_or_default(),
        }
    }

    /// 空工具表：设备尚未上报任何 `iot`/`mcp` 能力。
    fn empty_tools() -> SharedToolTable {
        SharedToolTable::new(crate::tools::WsSession::new("dev"))
    }

    fn session(stop_window: Duration) -> VoiceSession {
        session_with(params(), ProtocolVersion::V2, stop_window)
    }

    fn session_with(
        params: AudioParams,
        version: ProtocolVersion,
        stop_window: Duration,
    ) -> VoiceSession {
        VoiceSession::new(
            bundle(),
            params,
            version,
            "sess-1".into(),
            empty_tools(),
            stop_window,
            FrameMode::Negotiated,
        )
    }

    #[derive(Default)]
    struct CollectSink {
        outputs: Vec<SessionOutput>,
    }

    #[async_trait]
    impl SessionSink for CollectSink {
        async fn publish(&mut self, out: SessionOutput) -> Result<()> {
            self.outputs.push(out);
            Ok(())
        }
    }

    #[test]
    fn state_machine_follows_idle_listening_thinking_speaking() {
        let s = SessionState::Idle;
        let s = next_state(s, SessionEvent::ListenStart);
        assert_eq!(s, SessionState::Listening);
        let s = next_state(s, SessionEvent::Utterance);
        assert_eq!(s, SessionState::Thinking);
        let s = next_state(s, SessionEvent::FirstAudio);
        assert_eq!(s, SessionState::Speaking);
        let s = next_state(s, SessionEvent::TurnDone);
        assert_eq!(s, SessionState::Idle);
    }

    #[test]
    fn abort_forces_idle_from_any_state() {
        for state in [
            SessionState::Idle,
            SessionState::Listening,
            SessionState::Thinking,
            SessionState::Speaking,
        ] {
            assert_eq!(next_state(state, SessionEvent::Abort), SessionState::Idle);
        }
    }

    /// 构造最小 WAV（16kHz/16bit/单声道），供集成测试验证「wav 样本 → 文本/音频帧」。
    fn wav_bytes(speech_frames: usize, silence_frames: usize) -> Vec<u8> {
        let samples_per_frame = params().samples_per_frame();
        let mut pcm: Vec<i16> = Vec::new();
        for _ in 0..speech_frames {
            pcm.extend(vec![1200i16; samples_per_frame]);
        }
        for _ in 0..silence_frames {
            pcm.extend(vec![0i16; samples_per_frame]);
        }
        let data_len = (pcm.len() * 2) as u32;
        let mut out = Vec::new();
        out.extend_from_slice(b"RIFF");
        out.extend_from_slice(&(36 + data_len).to_le_bytes());
        out.extend_from_slice(b"WAVEfmt ");
        out.extend_from_slice(&16u32.to_le_bytes());
        out.extend_from_slice(&1u16.to_le_bytes());
        out.extend_from_slice(&1u16.to_le_bytes());
        out.extend_from_slice(&16000u32.to_le_bytes());
        out.extend_from_slice(&32000u32.to_le_bytes());
        out.extend_from_slice(&2u16.to_le_bytes());
        out.extend_from_slice(&16u16.to_le_bytes());
        out.extend_from_slice(b"data");
        out.extend_from_slice(&data_len.to_le_bytes());
        for s in pcm {
            out.extend_from_slice(&s.to_le_bytes());
        }
        out
    }

    fn wav_to_pcm(wav: &[u8]) -> Vec<i16> {
        wav[44..]
            .chunks(2)
            .map(|b| i16::from_le_bytes([b[0], b[1]]))
            .collect()
    }

    fn frame_bytes(amplitude: i16) -> Vec<u8> {
        let mut payload = Vec::new();
        for _ in 0..params().samples_per_frame() {
            payload.extend_from_slice(&amplitude.to_le_bytes());
        }
        AudioFrame::encode_v2(TYPE_AUDIO, 0, &payload)
    }

    #[tokio::test]
    async fn wav_sample_drives_full_chain_with_v2_downlink_frames() {
        let mut session = session(Duration::ZERO);
        let token = AbortToken::new();
        session.on_listen_start(token.generation());

        let wav = wav_bytes(4, 3);
        let pcm = wav_to_pcm(&wav);
        let mut sink = CollectSink::default();
        let frame_len = params().samples_per_frame();
        let mut ts = 0u32;
        for chunk in pcm.chunks(frame_len) {
            let mut payload = Vec::with_capacity(chunk.len() * 2);
            for s in chunk {
                payload.extend_from_slice(&s.to_le_bytes());
            }
            let frame = AudioFrame::encode_v2(TYPE_AUDIO, ts, &payload);
            session.push_frame(&frame, &token, &mut sink).await.unwrap();
            ts += 40;
        }

        let texts: Vec<&ServerMessage> = sink
            .outputs
            .iter()
            .filter_map(|o| match &o.payload {
                OutputPayload::Text(m) => Some(m),
                _ => None,
            })
            .collect();
        assert!(texts.iter().any(
            |m| matches!(m, ServerMessage::Stt(t) if t.text.as_deref() == Some("你好，我是小鸿"))
        ));
        assert!(texts
            .iter()
            .any(|m| matches!(m, ServerMessage::Tts(t) if t.state == TtsState::Start)));
        assert!(texts
            .iter()
            .any(|m| matches!(m, ServerMessage::Tts(t) if t.state == TtsState::Stop)));

        let audio: Vec<&Vec<u8>> = sink
            .outputs
            .iter()
            .filter_map(|o| match &o.payload {
                OutputPayload::Audio(b) => Some(b),
                _ => None,
            })
            .collect();
        assert_eq!(audio.len(), 4, "两句 × 每句 2 帧");
        for frame in audio {
            let parsed = AudioFrame::parse_v2(frame).expect("下行必须是合法 v2 帧");
            assert_eq!(parsed.version, ProtocolVersion::V2);
            assert_eq!(parsed.kind, TYPE_AUDIO);
            assert_eq!(parsed.payload.len(), 8);
        }
        assert_eq!(session.state, SessionState::Idle);

        // 下行文本顺序：stt → tts start → 每句 sentence_start → 帧 → 下一句，末句后 tts stop。
        let stt_pos = texts
            .iter()
            .position(|m| matches!(m, ServerMessage::Stt(_)))
            .expect("必须有 stt");
        let start_pos = texts
            .iter()
            .position(|m| matches!(m, ServerMessage::Tts(t) if t.state == TtsState::Start))
            .expect("必须有 tts start");
        assert!(stt_pos < start_pos, "stt 必须在 tts start 之前");
        assert_eq!(
            texts
                .iter()
                .filter(
                    |m| matches!(m, ServerMessage::Tts(t) if t.state == TtsState::SentenceStart)
                )
                .count(),
            2,
            "两句应各有一次 sentence_start"
        );
        assert!(
            !texts
                .iter()
                .any(|m| matches!(m, ServerMessage::Tts(t) if t.state == TtsState::SentenceEnd)),
            "服务端不得下发 tts sentence_end（docs/knowledge/02 §9.10）"
        );
        assert!(
            matches!(texts.last().copied(), Some(ServerMessage::Tts(t)) if t.state == TtsState::Stop),
            "最后一条文本必须是 tts stop"
        );

        // 每句音频帧必须在该句 sentence_start 之后发出，且所有帧都落在两句之内。
        let first_sentence_start = sink
            .outputs
            .iter()
            .position(|o| {
                matches!(
                    &o.payload,
                    OutputPayload::Text(ServerMessage::Tts(t)) if t.state == TtsState::SentenceStart
                )
            })
            .expect("必须有 sentence_start");
        let first_audio = sink
            .outputs
            .iter()
            .position(|o| matches!(&o.payload, OutputPayload::Audio(_)))
            .expect("必须有音频帧");
        assert!(
            first_sentence_start < first_audio,
            "音频帧必须在该句 sentence_start 之后"
        );
    }

    /// 下行帧时间戳按设备 hello 上报的 frame_duration 递增（24k/60ms 用例），不使用服务端默认。
    #[tokio::test]
    async fn downlink_timestamps_follow_device_frame_duration() {
        let params = AudioParams {
            sample_rate: 24000,
            channels: 1,
            frame_duration: 60,
            format: "opus".into(),
        };
        let frame_len = params.samples_per_frame();
        assert_eq!(frame_len, 1440);
        let mut session = session_with(params, ProtocolVersion::V2, Duration::ZERO);
        let token = AbortToken::new();
        session.on_listen_start(token.generation());
        let mut sink = CollectSink::default();

        for _ in 0..2 {
            let mut payload = Vec::new();
            for _ in 0..frame_len {
                payload.extend_from_slice(&1200i16.to_le_bytes());
            }
            let frame = AudioFrame::encode_v2(TYPE_AUDIO, 0, &payload);
            session.push_frame(&frame, &token, &mut sink).await.unwrap();
        }
        for _ in 0..3 {
            let mut payload = Vec::new();
            for _ in 0..frame_len {
                payload.extend_from_slice(&0i16.to_le_bytes());
            }
            let frame = AudioFrame::encode_v2(TYPE_AUDIO, 0, &payload);
            session.push_frame(&frame, &token, &mut sink).await.unwrap();
        }
        let timestamps: Vec<u32> = sink
            .outputs
            .iter()
            .filter_map(|o| match &o.payload {
                OutputPayload::Audio(b) => {
                    Some(AudioFrame::parse_v2(b).unwrap().timestamp_ms.unwrap())
                }
                _ => None,
            })
            .collect();
        assert_eq!(timestamps, vec![0, 60, 120, 180]);
    }

    /// abort 之后不得再下发任何二进制音频帧。
    #[tokio::test]
    async fn abort_prevents_further_binary_downlink() {
        let mut session = session(Duration::ZERO);
        let token = AbortToken::new();
        session.on_listen_start(token.generation());

        let mut sink = CollectSink::default();
        let speech = frame_bytes(1200);
        session
            .push_frame(&speech, &token, &mut sink)
            .await
            .unwrap();
        assert!(sink.outputs.is_empty(), "句尾前不应有下行");

        // abort 后句尾到达：不得产出任何文本或二进制帧
        token.abort();
        let before = sink.outputs.len();
        for _ in 0..3 {
            let silence = frame_bytes(0);
            session
                .push_frame(&silence, &token, &mut sink)
                .await
                .unwrap();
        }
        assert_eq!(
            sink.outputs.len(),
            before,
            "abort 之后不得再有下行输出（含二进制音频帧）"
        );
        assert!(!sink.outputs[before..]
            .iter()
            .any(|o| matches!(o.payload, OutputPayload::Audio(_))));
    }

    /// 已在轮次中 abort：run_turn 在发出首个文本后即停止，不再发音频帧。
    #[tokio::test]
    async fn abort_mid_turn_stops_before_audio() {
        struct AbortAfterTextSink {
            token: AbortToken,
            outputs: Vec<SessionOutput>,
        }
        #[async_trait]
        impl SessionSink for AbortAfterTextSink {
            async fn publish(&mut self, out: SessionOutput) -> Result<()> {
                let is_stt = matches!(out.payload, OutputPayload::Text(ServerMessage::Stt(_)));
                self.outputs.push(out);
                if is_stt {
                    self.token.abort();
                }
                Ok(())
            }
        }

        let mut session = session(Duration::ZERO);
        let token = AbortToken::new();
        session.on_listen_start(token.generation());
        let mut sink = AbortAfterTextSink {
            token: token.clone(),
            outputs: Vec::new(),
        };
        session
            .run_turn("你好".into(), &token, &mut sink)
            .await
            .unwrap();
        assert!(
            !sink
                .outputs
                .iter()
                .any(|o| matches!(o.payload, OutputPayload::Audio(_))),
            "abort 后不得有二进制音频帧"
        );
    }

    /// 真机等价路径：设备本地 VAD 已切句、只发 `listen stop`，服务端也必须收尾出 stt/tts。
    #[tokio::test]
    async fn listen_stop_finalizes_asr_and_drives_turn_without_vad_end() {
        let mut session = session(Duration::ZERO);
        let token = AbortToken::new();
        session.on_listen_start(token.generation());
        let mut sink = CollectSink::default();

        // 纯上行语音帧，没有尾随静音，服务端 VAD 不会自行切句。
        for _ in 0..4 {
            session
                .push_frame(&frame_bytes(1200), &token, &mut sink)
                .await
                .unwrap();
        }
        assert!(sink.outputs.is_empty(), "VAD 未切句前不应有下行");

        session.on_listen_stop(&token, &mut sink).await.unwrap();

        let texts: Vec<&ServerMessage> = sink
            .outputs
            .iter()
            .filter_map(|o| match &o.payload {
                OutputPayload::Text(m) => Some(m),
                _ => None,
            })
            .collect();
        assert!(texts.iter().any(
            |m| matches!(m, ServerMessage::Stt(t) if t.text.as_deref() == Some("你好，我是小鸿"))
        ));
        assert!(texts
            .iter()
            .any(|m| matches!(m, ServerMessage::Tts(t) if t.state == TtsState::Start)));
        assert!(
            matches!(texts.last().copied(), Some(ServerMessage::Tts(t)) if t.state == TtsState::Stop)
        );
        assert!(!texts
            .iter()
            .any(|m| matches!(m, ServerMessage::Tts(t) if t.state == TtsState::SentenceEnd)));
    }

    /// 会话级两侧夹具：指定 ASR 文本与 LLM 分片。
    fn session_with_text(asr_text: &str, llm_chunks: serde_json::Value) -> VoiceSession {
        let bundle = ProviderBundle {
            codec: Box::new(PcmLeCodec),
            vad: Box::new(EnergyVad::from_entry(&fixture_entry(
                "VAD",
                serde_json::json!({"silence_frames": 3}),
            ))),
            asr: Box::new(FixtureAsr::from_entry(&fixture_entry(
                "ASR",
                serde_json::json!({"text": asr_text}),
            ))),
            llm: Box::new(FixtureLlm::from_entry(&fixture_entry(
                "LLM",
                serde_json::json!({"chunks": llm_chunks}),
            ))),
            tts: Box::new(FixtureTts::from_entry(&fixture_entry(
                "TTS",
                serde_json::json!({"frames_per_sentence": 1, "frame_size": 8}),
            ))),
        };
        VoiceSession::new(
            bundle,
            params(),
            ProtocolVersion::V2,
            "sess-1".into(),
            empty_tools(),
            Duration::ZERO,
            FrameMode::Negotiated,
        )
    }

    /// 契约 §9.9：stt.text 剥除首尾 emoji 与标点（上游 textUtils.py:31-83）。
    #[tokio::test]
    async fn stt_text_strips_leading_emoji_and_trailing_punctuation() {
        let mut session = session_with_text("🙂你好，我是小鸿。", serde_json::json!(["好的。"]));
        let token = AbortToken::new();
        session.on_listen_start(token.generation());
        let mut sink = CollectSink::default();
        session
            .run_turn("🙂你好，我是小鸿。".into(), &token, &mut sink)
            .await
            .unwrap();

        let stt = sink
            .outputs
            .iter()
            .find_map(|o| match &o.payload {
                OutputPayload::Text(ServerMessage::Stt(t)) => Some(t.text.clone()),
                _ => None,
            })
            .expect("必须下发 stt");
        assert_eq!(stt.as_deref(), Some("你好，我是小鸿"));
    }

    /// 契约 §9.9：speaker JSON 只下发 content，且 content 仍做首尾清洗。
    #[tokio::test]
    async fn speaker_json_content_is_the_only_displayed_text() {
        let raw = r#"{"speaker":"小明","content":"你好，我是小鸿。"}"#;
        let mut session = session_with_text(raw, serde_json::json!(["好的。"]));
        let token = AbortToken::new();
        session.on_listen_start(token.generation());
        let mut sink = CollectSink::default();
        session
            .run_turn(raw.into(), &token, &mut sink)
            .await
            .unwrap();

        let stt = sink
            .outputs
            .iter()
            .find_map(|o| match &o.payload {
                OutputPayload::Text(ServerMessage::Stt(t)) => Some(t.text.clone()),
                _ => None,
            })
            .expect("必须下发 stt");
        assert_eq!(stt.as_deref(), Some("你好，我是小鸿"));
        assert!(
            !stt.unwrap().contains("speaker"),
            "speaker JSON 不得原样上屏"
        );
    }

    /// 契约 §9.9：清洗后为空（纯标点/空白/emoji）→ 不下发空 stt，也不触发 LLM/TTS。
    /// 注意上游标点集合不含 `？`，`。！？` 清洗后为 `？`（非空）——见 `text` 模块单测。
    #[tokio::test]
    async fn punctuation_only_asr_skips_turn_without_stt_or_tts() {
        for raw in ["。！，", "\"  \"", "🙂"] {
            let mut session = session_with_text(raw, serde_json::json!(["不应出现。"]));
            let token = AbortToken::new();
            session.on_listen_start(token.generation());
            let mut sink = CollectSink::default();
            session
                .run_turn(raw.into(), &token, &mut sink)
                .await
                .unwrap();
            assert!(sink.outputs.is_empty(), "raw={raw:?} 不得产生任何下行");
            assert_eq!(session.state, SessionState::Listening, "空轮次不得推进状态");
        }
    }

    /// 契约 §9.10：sentence_start.text 删除全部 emoji 与换行（上游 check_emoji），
    /// 但 TTS 合成仍使用原句。
    #[tokio::test]
    async fn sentence_start_text_strips_all_emoji() {
        let mut session = session_with_text(
            "讲个笑话。",
            serde_json::json!(["第一句🙂\n", "第二句😭。"]),
        );
        let token = AbortToken::new();
        session.on_listen_start(token.generation());
        let mut sink = CollectSink::default();
        session
            .run_turn("讲个笑话。".into(), &token, &mut sink)
            .await
            .unwrap();

        let sentence_texts: Vec<Option<&str>> = sink
            .outputs
            .iter()
            .filter_map(|o| match &o.payload {
                OutputPayload::Text(ServerMessage::Tts(t))
                    if t.state == TtsState::SentenceStart =>
                {
                    Some(t.text.as_deref())
                }
                _ => None,
            })
            .collect();
        assert_eq!(sentence_texts, vec![Some("第一句"), Some("第二句。")]);
    }

    struct CountingAsr {
        samples: Arc<std::sync::atomic::AtomicUsize>,
    }

    #[async_trait]
    impl xz_provider::Asr for CountingAsr {
        async fn feed(&mut self, pcm: &[i16]) -> Result<Option<String>> {
            self.samples
                .fetch_add(pcm.len(), std::sync::atomic::Ordering::SeqCst);
            Ok(None)
        }
        async fn finish(&mut self) -> Result<Option<String>> {
            Ok(None)
        }
        fn sample_rate(&self) -> u32 {
            16000
        }
    }

    fn counting_bundle(samples: Arc<std::sync::atomic::AtomicUsize>) -> ProviderBundle {
        ProviderBundle {
            codec: Box::new(PcmLeCodec),
            vad: Box::new(EnergyVad::from_entry(&fixture_entry(
                "VAD",
                serde_json::json!({"silence_frames": 3}),
            ))),
            asr: Box::new(CountingAsr { samples }),
            llm: Box::new(FixtureLlm::from_entry(&fixture_entry(
                "LLM",
                serde_json::json!({}),
            ))),
            tts: Box::new(FixtureTts::from_entry(&fixture_entry(
                "TTS",
                serde_json::json!({}),
            ))),
        }
    }

    /// stop 收尾窗口内到达的在途帧必须继续喂给 ASR，不得静默丢弃。
    #[tokio::test]
    async fn inflight_frames_within_stop_window_are_fed_to_asr() {
        let samples = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let mut session = VoiceSession::new(
            counting_bundle(samples.clone()),
            params(),
            ProtocolVersion::V2,
            "sess-1".into(),
            empty_tools(),
            Duration::from_millis(200),
            FrameMode::Negotiated,
        );
        let token = AbortToken::new();
        session.on_listen_start(token.generation());
        let mut sink = CollectSink::default();

        session
            .push_frame(&frame_bytes(1200), &token, &mut sink)
            .await
            .unwrap();
        session.on_listen_stop(&token, &mut sink).await.unwrap();
        assert_eq!(session.state, SessionState::Idle);
        let before = samples.load(std::sync::atomic::Ordering::SeqCst);

        // stop 之后、窗口到期前到达的两帧属于在途音频。
        for _ in 0..2 {
            session
                .push_frame(&frame_bytes(1200), &token, &mut sink)
                .await
                .unwrap();
        }
        let after = samples.load(std::sync::atomic::Ordering::SeqCst);
        assert_eq!(
            after - before,
            2 * params().samples_per_frame(),
            "窗口内每帧都必须进入 ASR"
        );

        session.close_stop_window();
        session
            .push_frame(&frame_bytes(1200), &token, &mut sink)
            .await
            .unwrap();
        assert_eq!(
            samples.load(std::sync::atomic::Ordering::SeqCst),
            after,
            "窗口到期后的帧必须被丢弃"
        );
    }

    #[test]
    fn default_stop_window_is_at_least_200ms() {
        assert!(STOP_UPLINK_WINDOW >= Duration::from_millis(200));
    }

    /// abort 清队列后必须用新代次补发一条 `tts stop`（docs/knowledge/02 §9.8）。
    #[tokio::test]
    async fn abort_emits_tts_stop_with_current_generation() {
        let mut session = session(Duration::ZERO);
        let token = AbortToken::new();
        session.on_listen_start(token.generation());
        let mut sink = CollectSink::default();

        token.abort();
        let generation = token.generation();
        session.abort(generation, &mut sink).await.unwrap();

        assert_eq!(sink.outputs.len(), 1);
        let out = &sink.outputs[0];
        assert_eq!(out.generation, generation);
        assert!(matches!(
            &out.payload,
            OutputPayload::Text(ServerMessage::Tts(t)) if t.state == TtsState::Stop
        ));
        assert!(!token.is_aborted(out.generation), "收尾帧必须使用当前代次");
    }

    /// 契约 I4（会话层）：网关模式下行帧必须是 16B 网关头，sequence 每帧 +1。
    #[tokio::test]
    async fn gateway_downlink_frames_use_16b_header_and_increment_sequence() {
        let mut session = VoiceSession::new(
            bundle(),
            params(),
            ProtocolVersion::V1,
            "sess-1".into(),
            empty_tools(),
            Duration::ZERO,
            FrameMode::MqttGateway,
        );
        let token = AbortToken::new();
        session.on_listen_start(token.generation());
        let mut sink = CollectSink::default();
        session
            .run_turn("你好。".into(), &token, &mut sink)
            .await
            .unwrap();

        let audio: Vec<&Vec<u8>> = sink
            .outputs
            .iter()
            .filter_map(|o| match &o.payload {
                OutputPayload::Audio(b) => Some(b),
                _ => None,
            })
            .collect();
        assert!(!audio.is_empty(), "必须下发音频帧");
        for (i, frame) in audio.iter().enumerate() {
            assert_eq!(frame[0], xz_protocol::binary::GATEWAY_TYPE, "byte0=type=1");
            assert_eq!(frame[1], 0, "byte1 保留恒 0");
            let opus_len = frame.len() - xz_protocol::binary::GATEWAY_HEADER_LEN;
            assert_eq!(&frame[2..4], &(opus_len as u16).to_be_bytes());
            assert_eq!(&frame[12..16], &(opus_len as u32).to_be_bytes());
            // 毫秒时间戳应落在当前年代（> 2020 年的时间戳模 2^32 仍很大）。
            let ts = u32::from_be_bytes([frame[8], frame[9], frame[10], frame[11]]);
            assert_ne!(ts, 0, "timestamp 必须是当前毫秒");
            if i > 0 {
                let prev = u32::from_be_bytes([
                    audio[i - 1][4],
                    audio[i - 1][5],
                    audio[i - 1][6],
                    audio[i - 1][7],
                ]);
                let seq = u32::from_be_bytes([frame[4], frame[5], frame[6], frame[7]]);
                assert_eq!(seq, prev + 1, "sequence 每包 +1");
            }
        }
    }

    /// 契约 I5/I6（会话层）：网关上行 16B 帧可取出 payload 喂给 ASR，`len<16` 回退裸 opus。
    #[tokio::test]
    async fn gateway_uplink_frame_payload_reaches_asr_and_short_frame_falls_back() {
        let samples = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let mut session = VoiceSession::new(
            counting_bundle(samples.clone()),
            params(),
            ProtocolVersion::V1,
            "sess-1".into(),
            empty_tools(),
            Duration::ZERO,
            FrameMode::MqttGateway,
        );
        let token = AbortToken::new();
        session.on_listen_start(token.generation());
        let mut sink = CollectSink::default();

        let pcm_bytes = params().samples_per_frame() * 2;
        let payload: Vec<u8> = (0..pcm_bytes).map(|i| i as u8).collect();
        let frame = encode_gateway(0, 1234, &payload);
        session.push_frame(&frame, &token, &mut sink).await.unwrap();
        assert_eq!(
            samples.load(std::sync::atomic::Ordering::SeqCst),
            params().samples_per_frame(),
            "网关帧 [16..] 必须作为 payload 进入 ASR"
        );

        // len < 16：回退裸 opus（整段即 payload，测 8 字节 = 4 个采样）
        let before = samples.load(std::sync::atomic::Ordering::SeqCst);
        let bare: Vec<u8> = (0..8).map(|i| i as u8).collect();
        session.push_frame(&bare, &token, &mut sink).await.unwrap();
        assert_eq!(
            samples.load(std::sync::atomic::Ordering::SeqCst) - before,
            4,
            "短帧必须回退裸 opus 并进入 ASR"
        );
    }

    /// 下行二进制帧必须按协商版本编码：v1 裸载荷 / v3 4 字节头。
    #[test]
    fn downlink_encodes_negotiated_version() {
        let payload = vec![0xFCu8, 1, 2, 3];
        let mut v1 = session_with(params(), ProtocolVersion::V1, Duration::ZERO);
        assert_eq!(v1.encode_audio(&payload), payload, "v1 必须是裸载荷");
        let mut v3 = session_with(params(), ProtocolVersion::V3, Duration::ZERO);
        let encoded = v3.encode_audio(&payload);
        let parsed = AudioFrame::parse_v3(&encoded).expect("v3 帧必须合法");
        assert_eq!(parsed.kind, TYPE_AUDIO);
        assert_eq!(parsed.payload, payload);
        assert_eq!(encoded.len(), payload.len() + 4, "v3 头固定 4 字节");
    }

    // ---- 工具链闭环（契约 H9）：LLM 请求带 tools → 执行 → 回填 → 下一轮 ----

    /// 一次 `Llm::stream` 的入参快照，用于断言「工具表真的进了 LLM 请求」。
    #[derive(Debug, Clone)]
    struct LlmRequest {
        tools: Vec<xz_provider::ToolSpec>,
        history: Vec<Message>,
    }

    /// 按脚本逐轮吐 chunk 的 LLM：第 n 次 `stream` 返回脚本的第 n 段。
    struct ScriptedLlm {
        requests: Arc<std::sync::Mutex<Vec<LlmRequest>>>,
        script: Vec<Vec<LlmChunk>>,
    }

    #[async_trait]
    impl xz_provider::Llm for ScriptedLlm {
        async fn stream(
            &mut self,
            _system_prompt: &str,
            history: &[Message],
            tools: &[xz_provider::ToolSpec],
        ) -> Result<Box<dyn xz_provider::LlmStream>> {
            let index = {
                let mut requests = self.requests.lock().expect("请求记录锁不可中毒");
                requests.push(LlmRequest {
                    tools: tools.to_vec(),
                    history: history.to_vec(),
                });
                requests.len() - 1
            };
            let chunks = self.script.get(index).cloned().unwrap_or_default();
            Ok(Box::new(ScriptedStream {
                chunks: chunks.into(),
            }))
        }
    }

    struct ScriptedStream {
        chunks: std::collections::VecDeque<LlmChunk>,
    }

    #[async_trait]
    impl xz_provider::LlmStream for ScriptedStream {
        async fn next_chunk(&mut self) -> Result<Option<LlmChunk>> {
            Ok(Some(self.chunks.pop_front().unwrap_or(LlmChunk::Done)))
        }
    }

    /// 等价 `ws.rs` 接入层：收集会话下行，并在看到工具下行帧时模拟设备回执。
    struct DeviceSink {
        tools: SharedToolTable,
        outputs: Vec<SessionOutput>,
        /// 设备是否回执（`false` 用于超时用例）。
        reply: bool,
    }

    impl DeviceSink {
        fn new(tools: SharedToolTable, reply: bool) -> Self {
            Self {
                tools,
                outputs: Vec::new(),
                reply,
            }
        }

        fn tool_frames(&self) -> Vec<&ServerMessage> {
            self.outputs
                .iter()
                .filter_map(|o| match &o.payload {
                    OutputPayload::Text(m @ (ServerMessage::Iot(_) | ServerMessage::Mcp(_))) => {
                        Some(m)
                    }
                    _ => None,
                })
                .collect()
        }
    }

    #[async_trait]
    impl SessionSink for DeviceSink {
        async fn publish(&mut self, out: SessionOutput) -> Result<()> {
            self.outputs.push(out.clone());
            if !self.reply {
                return Ok(());
            }
            match &out.payload {
                // iot 命令：设备随后上报同名设备的 states（契约 H1/H7）。
                OutputPayload::Text(ServerMessage::Iot(downlink)) => {
                    for cmd in &downlink.commands {
                        let mut state = serde_json::Map::new();
                        if let Some(Value::Object(params)) = &cmd.parameters {
                            state.extend(params.clone());
                        }
                        let uplink: xz_protocol::iot::IotUplink =
                            serde_json::from_value(serde_json::json!({
                                "states": [{"name": cmd.name, "state": state}]
                            }))
                            .expect("states 上行帧必须可解析");
                        self.tools.handle_iot_uplink(&uplink).await;
                    }
                }
                // mcp `tools/call`：设备用同一个 JSON-RPC id 回 result（契约 H4）。
                OutputPayload::Text(ServerMessage::Mcp(mcp)) => {
                    if let Some(payload) = &mcp.payload {
                        if payload["method"] == "tools/call" {
                            self.tools
                                .handle_mcp_message(&serde_json::json!({
                                    "jsonrpc": "2.0",
                                    "id": payload["id"],
                                    "result": {"content": [{"type": "text", "text": "晴，26 度"}]}
                                }))
                                .await;
                        }
                    }
                }
                _ => {}
            }
            Ok(())
        }
    }

    fn bundle_with_llm(llm: impl xz_provider::Llm + 'static) -> ProviderBundle {
        ProviderBundle {
            codec: Box::new(PcmLeCodec),
            vad: Box::new(EnergyVad::from_entry(&fixture_entry(
                "VAD",
                serde_json::json!({"silence_frames": 3}),
            ))),
            asr: Box::new(FixtureAsr::from_entry(&fixture_entry(
                "ASR",
                serde_json::json!({"text": "把音量调到60。"}),
            ))),
            llm: Box::new(llm),
            tts: Box::new(FixtureTts::from_entry(&fixture_entry(
                "TTS",
                serde_json::json!({"frames_per_sentence": 1, "frame_size": 8}),
            ))),
        }
    }

    /// 设备上报一个 `speaker.set_volume` 能力（契约 H2/H6）。
    async fn register_speaker(tools: &SharedToolTable) {
        let uplink: xz_protocol::iot::IotUplink = serde_json::from_value(serde_json::json!({
            "descriptors": [{
                "name": "speaker",
                "description": "扬声器",
                "methods": {"set_volume": {
                    "description": "设置音量",
                    "parameters": {"volume": {"description": "0-100", "type": "number"}}
                }}
            }]
        }))
        .expect("能力描述必须可解析");
        tools.handle_iot_uplink(&uplink).await;
    }

    fn tool_message(history: &[Message]) -> &Message {
        history
            .iter()
            .find(|m| m.role == Role::Tool)
            .unwrap_or_else(|| panic!("历史里必须有 tool 结果回填: {history:#?}"))
    }

    fn tool_result_json(message: &Message) -> Value {
        serde_json::from_str(&message.content).expect("tool 结果必须是 JSON")
    }

    /// 契约 H9（验收第 1 条的可运行版）：LLM 请求确实带上设备工具表；`ToolCall`
    /// 被真正执行（iot 下行帧经会话输出通道发给设备）；设备回执用 `Message::tool_result`
    /// 回填历史，并据此继续下一轮生成。
    #[tokio::test]
    async fn turn_injects_device_tools_executes_call_and_backfills_result() {
        let tools = empty_tools();
        register_speaker(&tools).await;
        let requests = Arc::new(std::sync::Mutex::new(Vec::new()));
        let llm = ScriptedLlm {
            requests: requests.clone(),
            script: vec![
                vec![LlmChunk::ToolCall(ToolCall {
                    id: "call_1".into(),
                    name: "speaker_set_volume".into(),
                    arguments: serde_json::json!({"volume": 60}),
                })],
                vec![LlmChunk::Text("已把音量调到 60。".into())],
            ],
        };
        let mut session = VoiceSession::new(
            bundle_with_llm(llm),
            params(),
            ProtocolVersion::V2,
            "sess-1".into(),
            tools.clone(),
            Duration::ZERO,
            FrameMode::Negotiated,
        );
        let token = AbortToken::new();
        session.on_listen_start(token.generation());
        let mut sink = DeviceSink::new(tools.clone(), true);

        session
            .run_turn("把音量调到60".into(), &token, &mut sink)
            .await
            .unwrap();

        let requests = requests.lock().expect("请求记录锁不可中毒");
        assert_eq!(
            requests.len(),
            2,
            "工具调用后必须再发起一轮 LLM 请求: {requests:#?}"
        );

        // ① 工具表真的进入了 LLM 请求（不是只存在于 WsSession 里）
        let specs = &requests[0].tools;
        assert_eq!(specs.len(), 1, "LLM 请求必须注入设备工具: {specs:#?}");
        assert_eq!(specs[0].name, "speaker_set_volume");
        assert_eq!(specs[0].description, "设置音量");
        assert_eq!(
            specs[0].parameters["properties"]["volume"]["type"], "number",
            "参数必须转成 JSON Schema: {specs:#?}"
        );
        assert_eq!(
            requests[0].history.last().map(|m| m.role),
            Some(Role::User),
            "首轮请求的历史以用户语句结尾"
        );

        // ② ToolCall 真的被执行：iot 下行帧经会话输出通道发出，且不含内部字段
        let frames = sink.tool_frames();
        assert_eq!(
            frames.len(),
            1,
            "一次调用只下发一条 iot 命令帧: {frames:#?}"
        );
        assert_eq!(
            serde_json::to_value(frames[0]).unwrap(),
            serde_json::json!({
                "type": "iot",
                "commands": [{"name": "speaker", "method": "set_volume", "parameters": {"volume": 60}}]
            })
        );
        let frame_json = serde_json::to_value(frames[0]).unwrap();
        assert!(
            frame_json.get("success").is_none(),
            "iot 下行帧不得带 success"
        );
        assert!(
            frame_json.get("payload").is_none(),
            "iot 下行帧不得带 payload"
        );

        // ③ 设备回执被回填成 tool 消息，且与 assistant.tool_calls 的 id 一一对应
        let history = &requests[1].history;
        let assistant_pos = history
            .iter()
            .position(|m| m.role == Role::Assistant && !m.tool_calls.is_empty())
            .unwrap_or_else(|| panic!("历史里必须有带 tool_calls 的 assistant 轮次: {history:#?}"));
        assert_eq!(history[assistant_pos].tool_calls[0].id, "call_1");
        assert_eq!(
            history[assistant_pos].tool_calls[0].name,
            "speaker_set_volume"
        );
        let tool = &history[assistant_pos + 1];
        assert_eq!(tool.role, Role::Tool, "assistant 之后必须紧跟 tool 结果");
        assert_eq!(tool.tool_call_id.as_deref(), Some("call_1"));
        let result = tool_result_json(tool);
        assert_eq!(result["success"], true, "设备回执必须回填为成功: {result}");
        assert_eq!(result["result"]["state"]["volume"], 60);

        // ④ 闭环：第二轮的回答照常下发，并以 tts stop 收尾
        assert!(
            sink.outputs.iter().any(|o| matches!(
                &o.payload,
                OutputPayload::Text(ServerMessage::Tts(t))
                    if t.state == TtsState::SentenceStart
                        && t.text.as_deref() == Some("已把音量调到 60。")
            )),
            "工具结果回来后必须继续生成并下发第二轮文本"
        );
        assert!(matches!(
            sink.outputs.last().map(|o| &o.payload),
            Some(OutputPayload::Text(ServerMessage::Tts(t))) if t.state == TtsState::Stop
        ));
        assert_eq!(session.state, SessionState::Idle);
    }

    /// 契约 H7/H9：设备不回执（30s 量级超时）→ 按失败回填，轮次继续而不是静默成功或卡死。
    #[tokio::test]
    async fn tool_call_timeout_backfills_failure_and_turn_continues() {
        let tools = empty_tools();
        register_speaker(&tools).await;
        let requests = Arc::new(std::sync::Mutex::new(Vec::new()));
        let llm = ScriptedLlm {
            requests: requests.clone(),
            script: vec![
                vec![LlmChunk::ToolCall(ToolCall {
                    id: "call_1".into(),
                    name: "speaker_set_volume".into(),
                    arguments: serde_json::json!({"volume": 60}),
                })],
                vec![LlmChunk::Text("设备没有响应。".into())],
            ],
        };
        let mut session = VoiceSession::new(
            bundle_with_llm(llm),
            params(),
            ProtocolVersion::V2,
            "sess-1".into(),
            tools.clone(),
            Duration::ZERO,
            FrameMode::Negotiated,
        )
        .with_tool_timeout(Duration::from_millis(20));
        let token = AbortToken::new();
        session.on_listen_start(token.generation());
        // 设备收到了命令但不回执
        let mut sink = DeviceSink::new(tools.clone(), false);

        session
            .run_turn("把音量调到60".into(), &token, &mut sink)
            .await
            .unwrap();

        assert_eq!(sink.tool_frames().len(), 1, "命令仍然要下行给设备");
        let requests = requests.lock().expect("请求记录锁不可中毒");
        assert_eq!(requests.len(), 2, "超时后也必须继续下一轮: {requests:#?}");
        let result = tool_result_json(tool_message(&requests[1].history));
        assert_eq!(result["success"], false, "超时必须按失败回填: {result}");
        assert!(
            result["error"]
                .as_str()
                .unwrap_or_default()
                .contains("timeout"),
            "错误必须可诊断: {result}"
        );
        assert!(
            sink.outputs.iter().any(|o| matches!(
                &o.payload,
                OutputPayload::Text(ServerMessage::Tts(t))
                    if t.state == TtsState::SentenceStart
            )),
            "超时后仍应继续生成回答"
        );
    }

    /// 契约 H7/H9：未知工具不得下发任何 iot/mcp 帧，错误结果回填后继续下一轮。
    #[tokio::test]
    async fn unknown_tool_call_sends_no_downlink_and_backfills_error() {
        let tools = empty_tools();
        register_speaker(&tools).await;
        let requests = Arc::new(std::sync::Mutex::new(Vec::new()));
        let llm = ScriptedLlm {
            requests: requests.clone(),
            script: vec![
                vec![LlmChunk::ToolCall(ToolCall {
                    id: "call_1".into(),
                    name: "speaker_explode".into(),
                    arguments: serde_json::json!({}),
                })],
                vec![LlmChunk::Text("没有这个工具。".into())],
            ],
        };
        let mut session = VoiceSession::new(
            bundle_with_llm(llm),
            params(),
            ProtocolVersion::V2,
            "sess-1".into(),
            tools.clone(),
            Duration::ZERO,
            FrameMode::Negotiated,
        );
        let token = AbortToken::new();
        session.on_listen_start(token.generation());
        let mut sink = DeviceSink::new(tools.clone(), true);

        session
            .run_turn("炸了扬声器".into(), &token, &mut sink)
            .await
            .unwrap();

        assert!(
            sink.tool_frames().is_empty(),
            "未知工具不得下发任何 iot/mcp 帧: {:#?}",
            sink.tool_frames()
        );
        let requests = requests.lock().expect("请求记录锁不可中毒");
        assert_eq!(requests.len(), 2);
        let result = tool_result_json(tool_message(&requests[1].history));
        assert_eq!(result["success"], false);
        assert_eq!(result["error"], "unknown tool: speaker_explode");
    }

    /// 契约 H4/H9：mcp 工具同样走「tools/call 下行 → 设备 result → 回填 → 下一轮」。
    #[tokio::test]
    async fn mcp_tool_call_roundtrip_closes_the_loop() {
        let tools = empty_tools();
        tools
            .handle_mcp_message(&serde_json::json!({
                "jsonrpc": "2.0",
                "id": 2,
                "result": {"tools": [{
                    "name": "get_weather",
                    "description": "查询天气",
                    "inputSchema": {
                        "type": "object",
                        "properties": {"city": {"type": "string"}},
                        "required": ["city"]
                    }
                }]}
            }))
            .await;
        let requests = Arc::new(std::sync::Mutex::new(Vec::new()));
        let llm = ScriptedLlm {
            requests: requests.clone(),
            script: vec![
                vec![LlmChunk::ToolCall(ToolCall {
                    id: "call_1".into(),
                    name: "get_weather".into(),
                    arguments: serde_json::json!({"city": "深圳"}),
                })],
                vec![LlmChunk::Text("深圳晴，26 度。".into())],
            ],
        };
        let mut session = VoiceSession::new(
            bundle_with_llm(llm),
            params(),
            ProtocolVersion::V2,
            "sess-1".into(),
            tools.clone(),
            Duration::ZERO,
            FrameMode::Negotiated,
        );
        let token = AbortToken::new();
        session.on_listen_start(token.generation());
        let mut sink = DeviceSink::new(tools.clone(), true);

        session
            .run_turn("深圳天气怎么样".into(), &token, &mut sink)
            .await
            .unwrap();

        let frames = sink.tool_frames();
        assert_eq!(frames.len(), 1);
        let frame_json = serde_json::to_value(frames[0]).unwrap();
        assert_eq!(frame_json["type"], "mcp");
        // 契约 H4：tools/call 的 id 从 3 起自增，参数沿用设备上报的原始工具名
        assert_eq!(frame_json["payload"]["id"], 3);
        assert_eq!(frame_json["payload"]["method"], "tools/call");
        assert_eq!(frame_json["payload"]["params"]["name"], "get_weather");
        assert_eq!(frame_json["payload"]["params"]["arguments"]["city"], "深圳");

        let requests = requests.lock().expect("请求记录锁不可中毒");
        assert_eq!(requests[0].tools.len(), 1);
        assert_eq!(requests[0].tools[0].name, "get_weather");
        assert_eq!(requests.len(), 2);
        let result = tool_result_json(tool_message(&requests[1].history));
        assert_eq!(result["success"], true);
        assert_eq!(result["result"]["content"][0]["text"], "晴，26 度");
    }

    /// abort 落在等待设备回执期间：立即结束本轮，不等满工具超时。
    #[tokio::test]
    async fn abort_while_waiting_for_tool_result_ends_the_turn() {
        let tools = empty_tools();
        register_speaker(&tools).await;
        let requests = Arc::new(std::sync::Mutex::new(Vec::new()));
        let llm = ScriptedLlm {
            requests: requests.clone(),
            script: vec![vec![LlmChunk::ToolCall(ToolCall {
                id: "call_1".into(),
                name: "speaker_set_volume".into(),
                arguments: serde_json::json!({"volume": 60}),
            })]],
        };
        let mut session = VoiceSession::new(
            bundle_with_llm(llm),
            params(),
            ProtocolVersion::V2,
            "sess-1".into(),
            tools.clone(),
            Duration::ZERO,
            FrameMode::Negotiated,
        )
        // 超时远大于断言窗口：若实现没有 abort 打断，这个用例会超时失败。
        .with_tool_timeout(Duration::from_secs(30));
        let token = AbortToken::new();
        session.on_listen_start(token.generation());

        /// 看到 iot 下行帧就 abort（设备侧真实的「用户打断」时序）。
        struct AbortOnToolSink {
            token: AbortToken,
        }
        #[async_trait]
        impl SessionSink for AbortOnToolSink {
            async fn publish(&mut self, out: SessionOutput) -> Result<()> {
                if matches!(&out.payload, OutputPayload::Text(ServerMessage::Iot(_))) {
                    self.token.abort();
                }
                Ok(())
            }
        }

        let started = Instant::now();
        let mut sink = AbortOnToolSink {
            token: token.clone(),
        };
        session
            .run_turn("把音量调到60".into(), &token, &mut sink)
            .await
            .unwrap();
        assert!(
            started.elapsed() < Duration::from_secs(5),
            "abort 必须打断工具等待，实际耗时 {:?}",
            started.elapsed()
        );
        assert_eq!(
            requests.lock().expect("请求记录锁不可中毒").len(),
            1,
            "abort 之后不得再发起 LLM 请求"
        );
        assert!(
            session.history().iter().all(|m| m.role != Role::Tool),
            "abort 期间拿不到结果，不得伪造 tool 回填"
        );
        // 契约 H8：abort 后历史不得残留无人回填的 assistant(tool_calls)，否则该连接
        // 下一轮 LLM 请求会被 OpenAI 兼容端点按 tools 协议 400。回滚后以用户语句结尾。
        let history = session.history();
        assert!(
            history.iter().all(|m| m.tool_calls.is_empty()),
            "abort 后历史不得遗留 assistant(tool_calls): {history:#?}"
        );
        assert_eq!(
            history.last().map(|m| m.role),
            Some(Role::User),
            "abort 回滚后历史应回到本轮用户语句: {history:#?}"
        );
    }

    /// 契约 H8：一轮内有多个 call，首个已回填、第二个被 abort 打断时，也不得遗留
    /// 未回填的 tool_call id——整轮回滚到 push assistant 之前。
    #[tokio::test]
    async fn abort_mid_multi_tool_round_leaves_no_dangling_tool_calls() {
        let tools = empty_tools();
        register_speaker(&tools).await;
        let requests = Arc::new(std::sync::Mutex::new(Vec::new()));
        let llm = ScriptedLlm {
            requests: requests.clone(),
            script: vec![vec![
                LlmChunk::ToolCall(ToolCall {
                    id: "call_1".into(),
                    name: "speaker_set_volume".into(),
                    arguments: serde_json::json!({"volume": 60}),
                }),
                LlmChunk::ToolCall(ToolCall {
                    id: "call_2".into(),
                    name: "speaker_set_volume".into(),
                    arguments: serde_json::json!({"volume": 30}),
                }),
            ]],
        };
        let mut session = VoiceSession::new(
            bundle_with_llm(llm),
            params(),
            ProtocolVersion::V2,
            "sess-1".into(),
            tools.clone(),
            Duration::ZERO,
            FrameMode::Negotiated,
        )
        .with_tool_timeout(Duration::from_secs(30));
        let token = AbortToken::new();
        session.on_listen_start(token.generation());

        /// 首个 iot 帧回执（让 call_1 完成），第二个 iot 帧上 abort（打断 call_2 等待）。
        struct ReplyThenAbortOnSecondSink {
            tools: SharedToolTable,
            token: AbortToken,
            iot_frames: usize,
        }
        #[async_trait]
        impl SessionSink for ReplyThenAbortOnSecondSink {
            async fn publish(&mut self, out: SessionOutput) -> Result<()> {
                if let OutputPayload::Text(ServerMessage::Iot(downlink)) = &out.payload {
                    self.iot_frames += 1;
                    if self.iot_frames >= 2 {
                        self.token.abort();
                        return Ok(());
                    }
                    for cmd in &downlink.commands {
                        let mut state = serde_json::Map::new();
                        if let Some(Value::Object(params)) = &cmd.parameters {
                            state.extend(params.clone());
                        }
                        let uplink: xz_protocol::iot::IotUplink =
                            serde_json::from_value(serde_json::json!({
                                "states": [{"name": cmd.name, "state": state}]
                            }))
                            .expect("states 上行帧必须可解析");
                        self.tools.handle_iot_uplink(&uplink).await;
                    }
                }
                Ok(())
            }
        }

        let mut sink = ReplyThenAbortOnSecondSink {
            tools: tools.clone(),
            token: token.clone(),
            iot_frames: 0,
        };
        session
            .run_turn("把音量调到60".into(), &token, &mut sink)
            .await
            .unwrap();

        let history = session.history();
        assert!(
            history.iter().all(|m| m.tool_calls.is_empty()),
            "abort 后不得遗留未回填的 assistant(tool_calls): {history:#?}"
        );
        assert!(
            history.iter().all(|m| m.role != Role::Tool),
            "整轮回滚后不应留下孤立 tool 消息: {history:#?}"
        );
        assert_eq!(
            history.last().map(|m| m.role),
            Some(Role::User),
            "回滚后历史应回到本轮用户语句: {history:#?}"
        );
    }
}
