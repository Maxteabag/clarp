//! Host transcription capabilities, Gemini engine metadata, live streaming
//! WebSocket wire protocol state machine, and 16 kHz mono PCM16 chunking.

use serde_json::{Value, json};

use crate::json::{self, Object};

/// Feature advertised by `/server-info` when Gemini Transcribe 1 batch engines exist.
pub const FEATURE_GEMINI: &str = "transcription_gemini";
/// Feature advertised by `/server-info` when `WS /transcribe/live` exists.
pub const FEATURE_LIVE: &str = "live_transcription";

/// Batch verbatim Gemini Transcribe 1 engine ID.
pub const ENGINE_GEMINI_VERBATIM: &str = "google:gemini-transcribe-1";
/// Batch smart (filler/stutter cleanup) Gemini Transcribe 1 engine ID.
pub const ENGINE_GEMINI_SMART: &str = "google:gemini-transcribe-1-smart";
/// Live streaming Gemini Transcribe Live 1 engine ID.
pub const ENGINE_GEMINI_LIVE: &str = "google:gemini-transcribe-live-1";

/// Default Host WebSocket path for live streaming transcription.
pub const DEFAULT_LIVE_PATH: &str = "/transcribe/live";
/// Host endpoint for updating transcription settings (engine, live_streaming).
pub const SETTINGS_PATH: &str = "/transcription-settings";
/// Legacy Host endpoint for updating transcription provider/engine on pre-242 Hosts.
pub const LEGACY_PROVIDERS_PATH: &str = "/transcription-providers";

/// Required live streaming PCM sample rate (16 kHz).
pub const LIVE_SAMPLE_RATE: u32 = 16_000;
/// Required live streaming channel count (mono).
pub const LIVE_CHANNELS: u16 = 1;
/// Target binary frame size (~100 ms of 16 kHz mono 16-bit signed LE PCM).
pub const LIVE_CHUNK_BYTES: usize = 3_200;

/// Maximum buffered pre-ready chunks (~30 s at 100 ms/chunk) before dropping oldest.
const MAX_PRE_READY_CHUNKS: usize = 300;

/// Host transcription features read from `GET /server-info`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct TranscriptionFeatures {
    pub gemini: bool,
    pub live: bool,
}

impl TranscriptionFeatures {
    /// Parses `transcription_gemini` and `live_transcription` from `/server-info`.
    pub fn from_server_info(info: &Object) -> Self {
        Self {
            gemini: server_info_has_feature(info, FEATURE_GEMINI),
            live: server_info_has_feature(info, FEATURE_LIVE),
        }
    }
}

fn server_info_has_feature(info: &Object, name: &str) -> bool {
    let in_contract = info
        .get("contract")
        .and_then(|c| c.get("features"))
        .and_then(Value::as_object)
        .is_some_and(|features| features.contains_key(name));
    if in_contract {
        return true;
    }
    info.get("capabilities")
        .and_then(|c| c.get("features"))
        .and_then(Value::as_array)
        .is_some_and(|features| features.iter().any(|f| f.as_str() == Some(name)))
}

/// One transcription model entry reported by `GET /transcription-capabilities`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TranscriptionModel {
    pub id: String,
    pub name: String,
    pub provider: String,
    pub model: String,
    pub weight: String,
    pub available: bool,
}

/// Parsed response from `GET /transcription-capabilities`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TranscriptionCapabilities {
    pub available: bool,
    pub default_model: String,
    pub engine: String,
    pub models: Vec<TranscriptionModel>,
    pub live_streaming_supported: bool,
    pub live_streaming_engine: Option<String>,
    pub live_streaming_enabled: bool,
    pub live_streaming_path: String,
}

impl Default for TranscriptionCapabilities {
    fn default() -> Self {
        Self {
            available: false,
            default_model: String::new(),
            engine: String::new(),
            models: Vec::new(),
            live_streaming_supported: false,
            live_streaming_engine: None,
            live_streaming_enabled: false,
            live_streaming_path: DEFAULT_LIVE_PATH.to_owned(),
        }
    }
}

impl TranscriptionCapabilities {
    /// Parses a `GET /transcription-capabilities` JSON object.
    pub fn from_json(object: &Object) -> Self {
        let models: Vec<TranscriptionModel> = object
            .get("models")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter_map(Value::as_object)
            .filter_map(|row| {
                let id = json::string(row, "id");
                if id.is_empty() {
                    return None;
                }
                let raw_name = json::string(row, "name");
                Some(TranscriptionModel {
                    name: engine_display_name(&id, &raw_name),
                    provider: json::string(row, "provider"),
                    model: json::string(row, "model"),
                    weight: json::string(row, "weight"),
                    // Local Host models omit `"available"` when already installed.
                    available: row.get("available").and_then(Value::as_bool).unwrap_or(true),
                    id,
                })
            })
            .collect();
        let live_streaming_supported = object
            .get("live_streaming_supported")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let live_streaming_engine = object
            .get("live_streaming_engine")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned);
        let live_streaming_enabled = object
            .get("live_streaming_enabled")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let raw_path = json::string(object, "live_streaming_path");
        let live_streaming_path = normalize_live_path(&raw_path);
        Self {
            available: object
                .get("available")
                .and_then(Value::as_bool)
                .unwrap_or(!models.is_empty()),
            default_model: json::string(object, "default_model"),
            engine: json::string(object, "engine"),
            models,
            live_streaming_supported,
            live_streaming_engine,
            live_streaming_enabled,
            live_streaming_path,
        }
    }

    /// Merges fields returned by `POST /transcription-settings` or `/transcription-providers`.
    pub fn apply_settings_reply(&mut self, object: &Object) {
        if let Some(engine) = object.get("engine").and_then(Value::as_str).map(str::trim)
            && !engine.is_empty()
        {
            self.engine = engine.to_owned();
        }
        if let Some(enabled) = object
            .get("live_streaming_enabled")
            .or_else(|| object.get("live_streaming"))
            .and_then(Value::as_bool)
        {
            self.live_streaming_enabled = enabled;
        }
        if let Some(supported) = object.get("live_streaming_supported").and_then(Value::as_bool) {
            self.live_streaming_supported = supported;
        }
        if let Some(path) = object.get("live_streaming_path").and_then(Value::as_str) {
            self.live_streaming_path = normalize_live_path(path);
        }
    }
}

/// Normalizes a Host live-streaming WebSocket path (defaults to `/transcribe/live`).
pub fn normalize_live_path(path: &str) -> String {
    let trimmed = path.trim();
    if trimmed.is_empty() {
        return DEFAULT_LIVE_PATH.to_owned();
    }
    if trimmed.starts_with('/') {
        trimmed.to_owned()
    } else {
        format!("/{trimmed}")
    }
}

/// Canonical display name for known transcription engine IDs.
pub fn engine_display_name(id: &str, host_name: &str) -> String {
    match id {
        ENGINE_GEMINI_VERBATIM => "Gemini Transcribe 1".to_owned(),
        ENGINE_GEMINI_SMART => "Gemini Transcribe 1 (Smart)".to_owned(),
        ENGINE_GEMINI_LIVE => "Gemini Transcribe Live 1".to_owned(),
        _ => {
            let trimmed = host_name.trim();
            if trimmed.is_empty() {
                id.to_owned()
            } else {
                trimmed.to_owned()
            }
        }
    }
}

/// True when Desktop should open `WS /transcribe/live` for recordings on this Host.
pub fn should_use_live(
    features: TranscriptionFeatures,
    caps: &TranscriptionCapabilities,
) -> bool {
    features.live && caps.live_streaming_supported && caps.live_streaming_enabled
}

// ---- Live WebSocket wire protocol -------------------------------------------

/// Client -> Host initial `start` JSON frame.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LiveStart {
    pub sample_rate: u32,
    pub channels: u16,
    pub session: String,
    pub language: String,
    pub transcription_id: String,
    pub hands_free: bool,
}

impl LiveStart {
    pub fn for_dictation(session: &str, transcription_id: &str) -> Self {
        Self {
            sample_rate: LIVE_SAMPLE_RATE,
            channels: LIVE_CHANNELS,
            session: session.to_owned(),
            language: String::new(),
            transcription_id: transcription_id.to_owned(),
            hands_free: false,
        }
    }

    pub fn to_json_text(&self) -> String {
        let mut payload = serde_json::Map::new();
        payload.insert("type".into(), json!("start"));
        payload.insert("sample_rate".into(), json!(self.sample_rate));
        payload.insert("channels".into(), json!(self.channels));
        if !self.session.is_empty() {
            payload.insert("session".into(), json!(self.session));
        }
        if !self.language.is_empty() {
            payload.insert("language".into(), json!(self.language));
        }
        if !self.transcription_id.is_empty() {
            payload.insert("transcription_id".into(), json!(self.transcription_id));
        }
        payload.insert("hands_free".into(), json!(self.hands_free));
        Value::Object(payload).to_string()
    }
}

/// Client -> Host `end` text frame sent when speech finishes.
pub const END_FRAME: &str = r#"{"type":"end"}"#;
/// Client -> Host `cancel` text frame sent to abort live transcription immediately.
pub const CANCEL_FRAME: &str = r#"{"type":"cancel"}"#;

/// Host -> Client text frame over `WS /transcribe/live`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LiveServerFrame {
    Ready {
        engine: String,
        trace_id: String,
    },
    Interim {
        text: String,
        delta: String,
    },
    Segment {
        text: String,
        full_text: String,
        language: String,
    },
    Final {
        text: String,
        language: String,
        engine: String,
        trace_id: String,
        transcription_id: String,
    },
    Error {
        code: String,
        message: String,
    },
    Unknown(String),
}

/// Parses one Host -> Client JSON text frame from `WS /transcribe/live`.
pub fn parse_server_frame(raw: &str) -> Result<LiveServerFrame, String> {
    let value: Value = serde_json::from_str(raw).map_err(|e| format!("invalid JSON frame: {e}"))?;
    let Some(obj) = value.as_object() else {
        return Err("live transcription frame is not a JSON object".into());
    };
    let kind = json::string(obj, "type");
    Ok(match kind.as_str() {
        "ready" => LiveServerFrame::Ready {
            engine: json::string(obj, "engine"),
            trace_id: json::string(obj, "trace_id"),
        },
        "interim" => LiveServerFrame::Interim {
            text: json::string(obj, "text"),
            delta: json::string(obj, "delta"),
        },
        "segment" => LiveServerFrame::Segment {
            text: json::string(obj, "text"),
            full_text: json::string(obj, "full_text"),
            language: json::string(obj, "language"),
        },
        "final" => LiveServerFrame::Final {
            text: json::string(obj, "text"),
            language: json::string(obj, "language"),
            engine: json::string(obj, "engine"),
            trace_id: json::string(obj, "trace_id"),
            transcription_id: json::string(obj, "transcription_id"),
        },
        "error" => LiveServerFrame::Error {
            code: json::string(obj, "code"),
            message: json::string(obj, "message"),
        },
        other => LiveServerFrame::Unknown(other.to_owned()),
    })
}

// ---- Live streaming protocol state machine ----------------------------------

/// Current lifecycle phase of one live dictation session.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LivePhase {
    Connecting,
    Streaming,
    Ending,
    Completed,
    Fallback,
    Cancelled,
}

/// Committed result produced when `WS /transcribe/live` delivers `final`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LiveFinal {
    pub text: String,
    pub language: String,
    pub engine: String,
    pub trace_id: String,
    pub transcription_id: String,
}

/// Side-effect returned by [`LiveSessionState`] transitions.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LiveAction {
    /// Send a binary PCM16 frame over the open WebSocket.
    SendAudio(Vec<u8>),
    /// Send `{"type":"end"}` over the WebSocket.
    SendEnd,
    /// Send `{"type":"cancel"}` and close the WebSocket.
    SendCancel,
    /// Update the live preview text shown in the recording bar.
    PreviewChanged(String),
    /// Commit the final live transcript directly (skipping `POST /transcribe`).
    Commit(LiveFinal),
    /// Fall back to uploading the local WAV buffer via `POST /transcribe`.
    FallbackToBatch { reason: String },
}

/// Pure state machine for one live dictation session on `WS /transcribe/live`.
///
/// Guarantees zero lost recordings: any connect failure, Host `error` frame
/// (including `cloud_speech_disabled`), unexpected disconnect, or final timeout
/// transitions cleanly into [`LivePhase::Fallback`] so the caller uploads the
/// simultaneously captured local WAV buffer via `POST /transcribe`.
#[derive(Debug, Clone)]
pub struct LiveSessionState {
    phase: LivePhase,
    transcription_id: String,
    engine: String,
    trace_id: String,
    language: String,
    accumulated: String,
    preview: String,
    pre_ready_chunks: Vec<Vec<u8>>,
    fallback_reason: String,
}

impl LiveSessionState {
    pub fn new(transcription_id: impl Into<String>) -> Self {
        Self {
            phase: LivePhase::Connecting,
            transcription_id: transcription_id.into(),
            engine: String::new(),
            trace_id: String::new(),
            language: String::new(),
            accumulated: String::new(),
            preview: String::new(),
            pre_ready_chunks: Vec::new(),
            fallback_reason: String::new(),
        }
    }

    pub fn phase(&self) -> LivePhase {
        self.phase
    }

    pub fn preview(&self) -> &str {
        &self.preview
    }

    pub fn accumulated(&self) -> &str {
        &self.accumulated
    }

    pub fn trace_id(&self) -> &str {
        &self.trace_id
    }

    pub fn transcription_id(&self) -> &str {
        &self.transcription_id
    }

    pub fn fallback_reason(&self) -> &str {
        &self.fallback_reason
    }

    /// Feeds one 16 kHz mono PCM16 chunk produced while recording.
    pub fn on_audio_chunk(&mut self, chunk: Vec<u8>) -> Option<LiveAction> {
        if chunk.is_empty() {
            return None;
        }
        match self.phase {
            LivePhase::Connecting => {
                if self.pre_ready_chunks.len() >= MAX_PRE_READY_CHUNKS {
                    self.pre_ready_chunks.remove(0);
                }
                self.pre_ready_chunks.push(chunk);
                None
            }
            LivePhase::Streaming => Some(LiveAction::SendAudio(chunk)),
            LivePhase::Ending | LivePhase::Completed | LivePhase::Fallback | LivePhase::Cancelled => {
                None
            }
        }
    }

    /// Handles one parsed Host -> Client frame from `WS /transcribe/live`.
    pub fn on_server_frame(&mut self, frame: LiveServerFrame) -> Vec<LiveAction> {
        if matches!(
            self.phase,
            LivePhase::Completed | LivePhase::Fallback | LivePhase::Cancelled
        ) {
            return Vec::new();
        }
        match frame {
            LiveServerFrame::Ready { engine, trace_id } => {
                if self.phase != LivePhase::Connecting {
                    return Vec::new();
                }
                self.phase = LivePhase::Streaming;
                self.engine = engine;
                self.trace_id = trace_id;
                std::mem::take(&mut self.pre_ready_chunks)
                    .into_iter()
                    .map(LiveAction::SendAudio)
                    .collect()
            }
            LiveServerFrame::Interim { text, delta } => {
                let next = if !text.trim().is_empty() {
                    text.trim().to_owned()
                } else if !delta.trim().is_empty() {
                    join_transcript_parts(&self.accumulated, delta.trim())
                } else {
                    return Vec::new();
                };
                self.set_preview(next)
            }
            LiveServerFrame::Segment {
                text,
                full_text,
                language,
            } => {
                if !language.trim().is_empty() {
                    self.language = language.trim().to_owned();
                }
                if !full_text.trim().is_empty() {
                    self.accumulated = full_text.trim().to_owned();
                } else if !text.trim().is_empty() {
                    self.accumulated = join_transcript_parts(&self.accumulated, text.trim());
                }
                self.set_preview(self.accumulated.clone())
            }
            LiveServerFrame::Final {
                text,
                language,
                engine,
                trace_id,
                transcription_id,
            } => {
                self.phase = LivePhase::Completed;
                self.pre_ready_chunks.clear();
                let mut actions = self.set_preview(String::new());
                let resolved_language = if !language.trim().is_empty() {
                    language.trim().to_owned()
                } else {
                    self.language.clone()
                };
                let resolved_engine = if !engine.trim().is_empty() {
                    engine.trim().to_owned()
                } else {
                    self.engine.clone()
                };
                let resolved_trace = if !trace_id.trim().is_empty() {
                    trace_id.trim().to_owned()
                } else {
                    self.trace_id.clone()
                };
                let resolved_id = if !transcription_id.trim().is_empty() {
                    transcription_id.trim().to_owned()
                } else {
                    self.transcription_id.clone()
                };
                actions.push(LiveAction::Commit(LiveFinal {
                    text: text.trim().to_owned(),
                    language: resolved_language,
                    engine: resolved_engine,
                    trace_id: resolved_trace,
                    transcription_id: resolved_id,
                }));
                actions
            }
            LiveServerFrame::Error { code, message } => {
                let reason = match (code.trim(), message.trim()) {
                    ("", "") => "live transcription error".to_owned(),
                    (c, "") => c.to_owned(),
                    ("", m) => m.to_owned(),
                    (c, m) => format!("{c}: {m}"),
                };
                self.fail_to_fallback(reason)
            }
            LiveServerFrame::Unknown(_) => Vec::new(),
        }
    }

    /// Called when the user stops recording and wants the dictation sent.
    pub fn on_stop_recording(&mut self) -> Vec<LiveAction> {
        match self.phase {
            LivePhase::Streaming => {
                self.phase = LivePhase::Ending;
                let mut actions = self.set_preview(String::new());
                actions.push(LiveAction::SendEnd);
                actions
            }
            LivePhase::Connecting => {
                self.phase = LivePhase::Fallback;
                self.pre_ready_chunks.clear();
                self.fallback_reason = "live stream not ready before recording stopped".to_owned();
                let mut actions = self.set_preview(String::new());
                actions.push(LiveAction::SendCancel);
                actions.push(LiveAction::FallbackToBatch {
                    reason: self.fallback_reason.clone(),
                });
                actions
            }
            LivePhase::Fallback => {
                let reason = if self.fallback_reason.is_empty() {
                    "live stream unavailable".to_owned()
                } else {
                    self.fallback_reason.clone()
                };
                vec![LiveAction::FallbackToBatch { reason }]
            }
            LivePhase::Ending | LivePhase::Completed | LivePhase::Cancelled => Vec::new(),
        }
    }

    /// Called when the WebSocket fails to connect or closes unexpectedly.
    pub fn on_disconnect(&mut self, reason: &str) -> Vec<LiveAction> {
        let reason = if reason.trim().is_empty() {
            "live transcription disconnected".to_owned()
        } else {
            reason.trim().to_owned()
        };
        self.fail_to_fallback(reason)
    }

    /// Called if the Host does not deliver `final` within the post-EOF deadline.
    pub fn on_final_timeout(&mut self) -> Vec<LiveAction> {
        if self.phase != LivePhase::Ending {
            return Vec::new();
        }
        self.phase = LivePhase::Fallback;
        self.fallback_reason = "timed out waiting for live final transcript".to_owned();
        vec![
            LiveAction::SendCancel,
            LiveAction::FallbackToBatch {
                reason: self.fallback_reason.clone(),
            },
        ]
    }

    /// Called when the user cancels recording or switches Host.
    pub fn on_cancel(&mut self) -> Vec<LiveAction> {
        let needs_cancel = matches!(
            self.phase,
            LivePhase::Connecting | LivePhase::Streaming | LivePhase::Ending
        );
        self.phase = LivePhase::Cancelled;
        self.pre_ready_chunks.clear();
        let mut actions = self.set_preview(String::new());
        if needs_cancel {
            actions.push(LiveAction::SendCancel);
        }
        actions
    }

    fn fail_to_fallback(&mut self, reason: String) -> Vec<LiveAction> {
        let was_ending = self.phase == LivePhase::Ending;
        if matches!(
            self.phase,
            LivePhase::Completed | LivePhase::Fallback | LivePhase::Cancelled
        ) {
            return Vec::new();
        }
        self.phase = LivePhase::Fallback;
        self.pre_ready_chunks.clear();
        self.fallback_reason = reason.clone();
        let mut actions = self.set_preview(String::new());
        if was_ending {
            actions.push(LiveAction::FallbackToBatch { reason });
        }
        actions
    }

    fn set_preview(&mut self, next: String) -> Vec<LiveAction> {
        if self.preview == next {
            return Vec::new();
        }
        self.preview = next.clone();
        vec![LiveAction::PreviewChanged(next)]
    }
}

fn join_transcript_parts(prefix: &str, suffix: &str) -> String {
    let a = prefix.trim();
    let b = suffix.trim();
    match (a.is_empty(), b.is_empty()) {
        (true, true) => String::new(),
        (true, false) => b.to_owned(),
        (false, true) => a.to_owned(),
        (false, false) => format!("{a} {b}"),
    }
}

/// Formats live transcript text for the single-line recording bar without
/// vertical layout jumps: normalizes whitespace and keeps the latest words.
pub fn format_live_preview(text: &str, max_chars: usize) -> String {
    let collapsed = text.split_whitespace().collect::<Vec<_>>().join(" ");
    if collapsed.is_empty() || max_chars == 0 {
        return String::new();
    }
    let count = collapsed.chars().count();
    if count <= max_chars {
        return collapsed;
    }
    let keep = max_chars.saturating_sub(1);
    let skip = count.saturating_sub(keep);
    let tail: String = collapsed.chars().skip(skip).collect();
    let trimmed = tail
        .find(' ')
        .filter(|&idx| idx > 0 && idx + 1 < tail.len())
        .map_or(tail.as_str(), |idx| &tail[idx + 1..]);
    format!("…{trimmed}")
}

// ---- Streaming 16 kHz mono PCM16 resampler & chunker ------------------------

/// Stateful downmixer + linear resampler + fixed-size PCM16 chunker that turns
/// arbitrary microphone `f32` streams into 16 kHz mono 16-bit LE chunks of
/// [`LIVE_CHUNK_BYTES`] bytes (~100 ms each).
#[derive(Debug, Clone)]
pub struct Pcm16kChunker {
    input_rate: u32,
    channels: usize,
    channel_acc: f32,
    channel_pos: usize,
    step: f64,
    phase: f64,
    prev_sample: Option<f32>,
    pending: Vec<u8>,
}

impl Pcm16kChunker {
    pub fn new(input_sample_rate: u32, input_channels: u16) -> Self {
        let rate = input_sample_rate.max(1);
        let channels = usize::from(input_channels.max(1));
        Self {
            input_rate: rate,
            channels,
            channel_acc: 0.0,
            channel_pos: 0,
            step: f64::from(rate) / f64::from(LIVE_SAMPLE_RATE),
            phase: 0.0,
            prev_sample: None,
            pending: Vec::with_capacity(LIVE_CHUNK_BYTES * 2),
        }
    }

    /// Pushes interleaved `f32` samples and invokes `emit` for every full
    /// [`LIVE_CHUNK_BYTES`] 16 kHz mono PCM16 chunk produced.
    pub fn push_f32(&mut self, samples: &[f32], emit: &mut impl FnMut(Vec<u8>)) {
        for &sample in samples {
            let mono = if self.channels == 1 {
                sample
            } else {
                self.channel_acc += sample;
                self.channel_pos += 1;
                if self.channel_pos < self.channels {
                    continue;
                }
                let avg = self.channel_acc / self.channels as f32;
                self.channel_acc = 0.0;
                self.channel_pos = 0;
                avg
            };
            self.push_mono(mono);
            while self.pending.len() >= LIVE_CHUNK_BYTES {
                let chunk: Vec<u8> = self.pending.drain(..LIVE_CHUNK_BYTES).collect();
                emit(chunk);
            }
        }
    }

    /// Emits any remaining buffered PCM16 bytes at the end of a recording.
    pub fn flush(&mut self, emit: &mut impl FnMut(Vec<u8>)) {
        if !self.pending.is_empty() {
            emit(std::mem::take(&mut self.pending));
        }
    }

    fn push_mono(&mut self, sample: f32) {
        if self.input_rate == LIVE_SAMPLE_RATE {
            self.push_pcm16(sample);
            return;
        }
        let Some(prev) = self.prev_sample else {
            self.prev_sample = Some(sample);
            self.push_pcm16(sample);
            self.phase = self.step;
            return;
        };
        while self.phase <= 1.0 {
            let frac = self.phase as f32;
            let interp = prev + (sample - prev) * frac;
            self.push_pcm16(interp);
            self.phase += self.step;
        }
        self.phase -= 1.0;
        self.prev_sample = Some(sample);
    }

    fn push_pcm16(&mut self, sample: f32) {
        let clamped = (sample.clamp(-1.0, 1.0) * 32_767.0).round() as i16;
        self.pending.extend_from_slice(&clamped.to_le_bytes());
    }
}
