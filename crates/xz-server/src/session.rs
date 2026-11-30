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

/// 逐字复刻上游 `core/utils/textUtils.py:42-83` 的 `get_string_no_punctuation_or_emoji`：
/// 只剥**首尾**的空格/中英标点/表情，保留中间标点。
///
/// `stt` 文本设备会直接上屏，上游就是剥过一遍再发的（`sendAudioHandle.py:340-342`）；
/// 不剥会让「你好，」这类首尾标点出现在屏幕上。
pub fn strip_edge_punctuation(text: &str) -> String {
    /// 上游 `is_punctuation_or_emoji` 的固定标点集（`textUtils.py:58-83`）。
    fn is_edge_punct(c: char) -> bool {
        c.is_whitespace()
            || matches!(
                c,
                '，' | ','
                    | '。'
                    | '.'
                    | '！'
                    | '!'
                    | '“'
                    | '”'
                    | '"'
                    | '：'
                    | ':'
                    | '-'
                    | '－'
                    | '、'
                    | '['
                    | ']'
                    | '【'
                    | '】'
            )
            || is_emoji(c)
    }
    /// 上游 `EMOJI_RANGES`（`textUtils.py:31-39`）逐项复刻。
    fn is_emoji(c: char) -> bool {
        const RANGES: [(u32, u32); 7] = [
            (0x1F600, 0x1F64F),
            (0x1F300, 0x1F5FF),
            (0x1F680, 0x1F6FF),
            (0x1F900, 0x1F9FF),
            (0x1FA70, 0x1FAFF),
            (0x2600, 0x26FF),
            (0x2700, 0x27BF),
        ];
        let cp = c as u32;
        RANGES.iter().any(|&(lo, hi)| (lo..=hi).contains(&cp))
    }
    let chars: Vec<char> = text.chars().collect();
    let mut start = 0;
    while start < chars.len() && is_edge_punct(chars[start]) {
        start += 1;
    }
    let mut end = chars.len();
    while end > start && is_edge_punct(chars[end - 1]) {
        end -= 1;
    }
    chars[start..end].iter().collect()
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

    /// 设备 `listen stop`：**ASR 的冲刷触发点**。
    ///
    /// 上游（`core/handle/textHandler/listenMessageHandler.py:38-58`、`asr/base.py:76-82`）
    /// 的语义是：`listen stop` 到来自持做 ASR `finish`/`handle_voice_stop`，VAD 只用来
    /// 标记 `client_voice_stop`（`providers/vad/silero.py:104-109`），**不直接触发下一轮**。
    /// 小鸿设备也在本地 VAD 段结束（0x0106）后才发 `listen stop`（`agent_task.c:875-905`），
    /// 所以服务端不再自己做能量判句——否则一轮对话会被两边 VAD 各触发一次。
    pub async fn on_listen_stop(
        &mut self,
        token: &AbortToken,
        sink: &mut dyn SessionSink,
    ) -> Result<()> {
        // 先冲刷 ASR：`Utterance` 必须从 Listening 态进入 Thinking，
        // 若先转 ListenStop（Listening→Idle）会被状态机拦掉。
        if let Some(text) = self.asr.finish().await? {
            let text = strip_edge_punctuation(&text);
            if !text.trim().is_empty() {
                self.run_turn(text, token, sink).await?;
            }
        }
        self.state = next_state(self.state, SessionEvent::ListenStop);
        self.vad.reset();
        Ok(())
    }

    /// abort：立即作废在途输出，并**必须下发 `tts stop`**。
    ///
    /// 上游 `core/handle/abortHandle.py:12-17` 在 `clear_queues()` 后显式发
    /// `{"type":"tts","state":"stop","session_id":...}`；设备据此结束 SPEAKING 状态
    /// （`agent_task.c:441-455`）。只丢帧不发 stop 会让设备停在说话态。
    pub async fn abort(&mut self, generation: u64, sink: &mut dyn SessionSink) -> Result<()> {
        self.state = next_state(self.state, SessionEvent::Abort);
        self.vad.reset();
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

    /// 处理一个设备二进制帧：按协商版本解析 → 解码 → VAD（仅观测）→ ASR 累积。
    ///
    /// **不在帧内触发轮次**：判句交给设备 `listen stop`（见 [`Self::on_listen_stop`]）。
    pub async fn push_frame(
        &mut self,
        buf: &[u8],
        _token: &AbortToken,
        _sink: &mut dyn SessionSink,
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
        // VAD 只用于观测语音活动（上游亦如此），不再作为 ASR 冲刷触发点。
        let _ = self.vad.push(&pcm);
        self.asr.feed(&pcm).await?;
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
                text: Some(strip_edge_punctuation(&text)),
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
                    // 上游没有 `tts sentence_end`（`sendAudioHandle.py:25-51` 只发
                    // start/sentence_start/stop），这里同样不发。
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
                SessionCommand::ListenStop => {
                    if let Err(e) = session.on_listen_stop(&token, &mut sink).await {
                        warn!(error = %e, "listen stop 处理失败");
                    }
                }
                SessionCommand::Abort => {
                    // abort 由 ws 层先自增代次再投递，这里用新代次发 stop，确保 stop 本身不被丢。
                    let generation = token.generation();
                    if let Err(e) = session.abort(generation, &mut sink).await {
                        warn!(error = %e, "abort 收尾发 tts stop 失败");
                    }
                }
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

    /// 一轮完整链路：帧进 →（设备 `listen stop`）→ ASR 文本 → LLM 分片 → TTS 音频帧。
    ///
    /// 判句由 `listen stop` 触发（与上游 `listenMessageHandler.py:38-58`、
    /// 小鸿 `agent_task.c:875-905` 一致），VAD 不再自动断句。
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
        // 设备在本地 VAD 段结束后才发 listen stop；服务端在此时才冲刷 ASR。
        session.on_listen_stop(&token, &mut sink).await.unwrap();

        let texts: Vec<&ServerMessage> = sink
            .outputs
            .iter()
            .filter_map(|o| match &o.payload {
                OutputPayload::Text(m) => Some(m),
                _ => None,
            })
            .collect();
        // stt 文本按上游剥掉首尾标点：「你好，我是小鸿。」→「你好，我是小鸿」
        assert!(texts.iter().any(
            |m| matches!(m, ServerMessage::Stt(t) if t.text.as_deref() == Some("你好，我是小鸿"))
        ));
        assert!(texts
            .iter()
            .any(|m| matches!(m, ServerMessage::Tts(t) if t.state == TtsState::Start)));
        assert!(texts
            .iter()
            .any(|m| matches!(m, ServerMessage::Tts(t) if t.state == TtsState::Stop)));
        // 上游没有 sentence_end：不得下发该状态
        assert!(
            !texts
                .iter()
                .any(|m| matches!(m, ServerMessage::Tts(t) if t.state == TtsState::SentenceEnd)),
            "上游只发 start/sentence_start/stop，不得发明 sentence_end"
        );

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

    /// 设备只发一帧、随后 `listen stop`：也必须完成一轮（不依赖服务端能量 VAD 判句）。
    #[tokio::test]
    async fn listen_stop_alone_triggers_turn_without_server_vad() {
        let mut session = session(Duration::ZERO);
        let token = AbortToken::new();
        session.on_listen_start(token.generation());
        let mut sink = CollectSink::default();
        // 单帧有声音频：能量 VAD 的 silence_frames=3 永远达不到
        session
            .push_frame(&frame_bytes(1200), &token, &mut sink)
            .await
            .unwrap();
        assert!(sink.outputs.is_empty(), "帧内不得自行触发轮次");
        session.on_listen_stop(&token, &mut sink).await.unwrap();
        assert!(
            sink.outputs.iter().any(|o| matches!(
                &o.payload,
                OutputPayload::Text(ServerMessage::Stt(t)) if t.text.is_some()
            )),
            "listen stop 必须冲刷 ASR 并产出一轮"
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
        session.on_listen_stop(&token, &mut sink).await.unwrap();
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

    /// abort 之后不得再下发任何二进制音频帧；且**必须**下发一条 `tts stop`
    /// （上游 `abortHandle.py:12-17`）。
    #[tokio::test]
    async fn abort_stops_binary_downlink_and_emits_tts_stop() {
        let mut session = session(Duration::ZERO);
        let token = AbortToken::new();
        session.on_listen_start(token.generation());

        let mut sink = CollectSink::default();
        let speech = frame_bytes(1200);
        session
            .push_frame(&speech, &token, &mut sink)
            .await
            .unwrap();
        assert!(sink.outputs.is_empty(), "listen stop 前不应有下行");

        token.abort();
        let generation = token.generation();
        session.abort(generation, &mut sink).await.unwrap();
        assert!(
            sink.outputs.iter().any(|o| matches!(
                &o.payload,
                OutputPayload::Text(ServerMessage::Tts(t)) if t.state == TtsState::Stop
            )),
            "abort 必须下发 tts stop，否则设备停在 SPEAKING"
        );
        assert!(
            !sink
                .outputs
                .iter()
                .any(|o| matches!(o.payload, OutputPayload::Audio(_))),
            "abort 不得附带音频"
        );
        // 旧代次在途输出仍会被 ws 层丢弃
        let before = sink.outputs.len();
        for _ in 0..3 {
            let silence = frame_bytes(0);
            session
                .push_frame(&silence, &token, &mut sink)
                .await
                .unwrap();
        }
        assert_eq!(sink.outputs.len(), before, "abort 后不再产出");
    }

    /// 首尾标点/空格按上游剥掉，中间标点保留。
    #[test]
    fn strip_edge_punctuation_matches_upstream() {
        assert_eq!(strip_edge_punctuation("你好，我是小鸿。"), "你好，我是小鸿");
        assert_eq!(strip_edge_punctuation("  ，你好、世界！ "), "你好、世界");
        assert_eq!(strip_edge_punctuation("a, b"), "a, b", "中间标点不动");
        assert_eq!(
            strip_edge_punctuation("，？！，"),
            "？",
            "上游 punctuation_set 未列全角问号，故只剥两侧逗号"
        );
        assert_eq!(strip_edge_punctuation("🙂你好"), "你好");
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
