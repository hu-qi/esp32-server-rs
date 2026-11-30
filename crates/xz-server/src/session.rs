//! 一次 WS 语音会话的状态机与音频链路驱动。
//!
//! 上游对应 `core/connection.py`：连接/会话生命周期与「音频 → VAD → ASR → LLM → TTS」
//! 的编排。这里把编排放在 `xz-server` 的会话层（非 handler），协议编解码复用
//! `xz-protocol`，provider 能力复用 `xz-provider` 的 trait。

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use tokio::sync::mpsc;
use tracing::warn;
use xz_core::audio::AudioParams;
use xz_core::{Error, Result};
use xz_protocol::binary::{AudioFrame, ProtocolVersion, TYPE_AUDIO};
use xz_protocol::json::{ServerMessage, TextPayload, Tts, TtsState};
use xz_provider::{LlmChunk, Message, ProviderBundle, Role};

/// 下行音频末帧后到 `tts stop` 的尾窗。小鸿固件在 VAD 段结束后才发 `listen stop`，
/// 且要求 stop 后保留 ≥200ms 收尾窗口（`docs/knowledge/03-...` 第 8/9 节）。
pub const TTS_TAIL_WINDOW: Duration = Duration::from_millis(200);

const SYSTEM_PROMPT: &str = "你是一个简洁、友好的语音助手，回答尽量口语化且短。";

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
    session_id: String,
    decoder: Box<dyn xz_provider::codec::AudioCodec>,
    vad: Box<dyn xz_provider::Vad>,
    asr: Box<dyn xz_provider::Asr>,
    llm: Box<dyn xz_provider::Llm>,
    tts: Box<dyn xz_provider::Tts>,
    history: Vec<Message>,
    generation: u64,
    tail_window: Duration,
    timestamp_ms: u32,
}

impl VoiceSession {
    pub fn new(
        providers: ProviderBundle,
        audio_params: AudioParams,
        version: ProtocolVersion,
        session_id: String,
        tail_window: Duration,
    ) -> Self {
        Self {
            state: SessionState::Idle,
            audio_params,
            version,
            session_id,
            decoder: providers.codec,
            vad: providers.vad,
            asr: providers.asr,
            llm: providers.llm,
            tts: providers.tts,
            history: Vec::new(),
            generation: 0,
            tail_window,
            timestamp_ms: 0,
        }
    }

    pub fn audio_params(&self) -> &AudioParams {
        &self.audio_params
    }

    pub fn on_listen_start(&mut self, generation: u64) {
        self.generation = generation;
        self.state = next_state(self.state, SessionEvent::ListenStart);
        self.vad.reset();
    }

    pub fn on_listen_stop(&mut self) {
        self.state = next_state(self.state, SessionEvent::ListenStop);
        self.vad.reset();
    }

    pub fn abort(&mut self) {
        self.state = next_state(self.state, SessionEvent::Abort);
        self.vad.reset();
    }

    /// 处理一个设备二进制帧：按协商版本解析 → 解码 → VAD → ASR，句尾触发一轮 LLM/TTS。
    pub async fn push_frame(
        &mut self,
        buf: &[u8],
        token: &AbortToken,
        sink: &mut dyn SessionSink,
    ) -> Result<()> {
        if self.state != SessionState::Listening {
            return Ok(());
        }
        let frame =
            AudioFrame::parse(self.version, buf).map_err(|e| Error::Protocol(e.to_string()))?;
        if frame.kind != TYPE_AUDIO {
            return Ok(());
        }
        let pcm = self.decoder.decode(frame.payload)?;
        let (_speech, segment_end) = self.vad.push(&pcm);
        let _ = self.asr.feed(&pcm).await?;
        if segment_end {
            if let Some(text) = self.asr.finish().await? {
                if !text.trim().is_empty() {
                    self.run_turn(text, token, sink).await?;
                }
            }
        }
        Ok(())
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

        self.state = next_state(self.state, SessionEvent::Utterance);
        self.emit(
            sink,
            generation,
            OutputPayload::Text(ServerMessage::Stt(TextPayload {
                text: Some(text.clone()),
                session_id: Some(self.session_id.clone()),
            })),
        )
        .await?;

        self.history.push(Message {
            role: Role::User,
            content: text,
        });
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
                            text: Some(sentence.clone()),
                            session_id: Some(self.session_id.clone()),
                        })),
                    )
                    .await?;
                    let frames = self.tts.synthesize(&sentence, None).await?;
                    for frame in frames {
                        if token.is_aborted(generation) {
                            return Ok(());
                        }
                        self.emit(
                            sink,
                            generation,
                            OutputPayload::Audio(self.encode_audio(&frame)),
                        )
                        .await?;
                        self.timestamp_ms = self
                            .timestamp_ms
                            .wrapping_add(self.audio_params.frame_duration);
                    }
                    self.emit(
                        sink,
                        generation,
                        OutputPayload::Text(ServerMessage::Tts(Tts {
                            state: TtsState::SentenceEnd,
                            text: Some(sentence.clone()),
                            session_id: Some(self.session_id.clone()),
                        })),
                    )
                    .await?;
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

        if !self.tail_window.is_zero() {
            tokio::time::sleep(self.tail_window).await;
        }
        if token.is_aborted(generation) {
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
        self.history.push(Message {
            role: Role::Assistant,
            content: assistant_text,
        });
        self.state = next_state(self.state, SessionEvent::TurnDone);
        Ok(())
    }

    fn encode_audio(&self, payload: &[u8]) -> Vec<u8> {
        match self.version {
            ProtocolVersion::V1 => payload.to_vec(),
            ProtocolVersion::V2 => AudioFrame::encode_v2(TYPE_AUDIO, self.timestamp_ms, payload),
            ProtocolVersion::V3 => AudioFrame::encode_v3(TYPE_AUDIO, payload),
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
    tail_window: Duration,
    token: AbortToken,
) -> (mpsc::Sender<SessionCommand>, mpsc::Receiver<SessionOutput>) {
    let (cmd_tx, mut cmd_rx) = mpsc::channel::<SessionCommand>(64);
    let (out_tx, out_rx) = mpsc::channel::<SessionOutput>(128);

    tokio::spawn(async move {
        let mut session =
            VoiceSession::new(providers, audio_params, version, session_id, tail_window);
        let mut sink = ChannelSink { tx: out_tx };
        while let Some(cmd) = cmd_rx.recv().await {
            match cmd {
                SessionCommand::ListenStart => session.on_listen_start(token.generation()),
                SessionCommand::ListenStop => session.on_listen_stop(),
                SessionCommand::Abort => session.abort(),
                SessionCommand::Audio(buf) => {
                    if let Err(e) = session.push_frame(&buf, &token, &mut sink).await {
                        warn!(error = %e, "音频帧处理失败");
                    }
                }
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

    fn session(tail: Duration) -> VoiceSession {
        session_with(params(), tail)
    }

    fn session_with(params: AudioParams, tail: Duration) -> VoiceSession {
        VoiceSession::new(bundle(), params, ProtocolVersion::V2, "sess-1".into(), tail)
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
            |m| matches!(m, ServerMessage::Stt(t) if t.text.as_deref() == Some("你好，我是小鸿。"))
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
        let mut session = session_with(params, Duration::ZERO);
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

    #[test]
    fn default_tail_window_is_at_least_200ms() {
        assert!(TTS_TAIL_WINDOW >= Duration::from_millis(200));
    }
}
