//! 一次 WS 语音会话的状态机与音频链路驱动。
//!
//! 上游对应 `core/connection.py`：连接/会话生命周期与「音频 → VAD → ASR → LLM → TTS」
//! 的编排。这里把编排放在 `xz-server` 的会话层（非 handler），协议编解码复用
//! `xz-protocol`，provider 能力复用 `xz-provider` 的 trait。

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use async_trait::async_trait;
use tokio::sync::mpsc;
use tracing::{debug, warn};
use xz_core::audio::AudioParams;
use xz_core::{Error, Result};
use xz_protocol::binary::{encode_gateway, parse_gateway, AudioFrame, ProtocolVersion, TYPE_AUDIO};
use xz_protocol::json::{ServerMessage, TextPayload, Tts, TtsState};
use xz_provider::{LlmChunk, Message, ProviderBundle, Role};

use crate::text;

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
            history: Vec::new(),
            generation: 0,
            stop_window,
            stop_window_deadline: None,
            timestamp_ms: 0,
        }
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
        let history = self.history.clone();
        let mut stream = self.llm.stream(SYSTEM_PROMPT, &history, &[]).await?;

        let mut first_audio = true;
        let mut assistant_text = String::new();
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
                LlmChunk::ToolCall(_) => {}
                LlmChunk::Done => break,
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
            .push(Message::new(Role::Assistant, assistant_text));
        self.state = next_state(self.state, SessionEvent::TurnDone);
        Ok(())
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

/// 启动一个会话 actor，返回命令发送端与输出接收端。
pub fn spawn_session(
    providers: ProviderBundle,
    audio_params: AudioParams,
    version: ProtocolVersion,
    session_id: String,
    stop_window: Duration,
    frame_mode: FrameMode,
    token: AbortToken,
) -> (mpsc::Sender<SessionCommand>, mpsc::Receiver<SessionOutput>) {
    let (cmd_tx, mut cmd_rx) = mpsc::channel::<SessionCommand>(64);
    let (out_tx, out_rx) = mpsc::channel::<SessionOutput>(128);

    tokio::spawn(async move {
        let mut session = VoiceSession::new(
            providers,
            audio_params,
            version,
            session_id,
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
}
