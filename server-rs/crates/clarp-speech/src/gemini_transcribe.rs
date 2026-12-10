//! Gemini Transcribe 1: batch speech-to-text over the Gemini API.
//!
//! Sends a 16 kHz mono WAV clip inline to `gemini-transcribe-1:generateContent` with
//! `generationConfig.audioTranscriptionConfig` (`VERBATIM` or `SMART` mode), optional
//! `customVocabulary` (capped at 1,000 deduplicated terms), and optional BCP-47
//! `languageCodes` (omitted when empty or `"auto"` for native 93-language auto-LID
//! and code-switching).

use std::collections::HashSet;
use std::time::Duration;

use base64::{Engine, engine::general_purpose::STANDARD};
use serde_json::{Map, Value, json};

use crate::chirp::{self, SAMPLE_RATE};
use crate::listen::{Asked, Clip, Deaf, Heard, Listener, Observation, shared_http_agent, strip};
use crate::scribe::Key;

/// Default batch Gemini Transcribe 1 endpoint.
pub const DEFAULT_ENDPOINT: &str =
    "https://generativelanguage.googleapis.com/v1beta/models/gemini-transcribe-1:generateContent";

/// Maximum number of terms accepted by `audioTranscriptionConfig.customVocabulary`.
pub const MAX_CUSTOM_VOCABULARY: usize = 1_000;

const BYTES_PER_SECOND: usize = SAMPLE_RATE as usize * 2;

/// Transcription cleanup mode for Gemini Transcribe 1.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Mode {
    /// Faithful verbatim transcription (`google:gemini-transcribe-1`).
    Verbatim,
    /// Filler/stutter cleanup transcription (`google:gemini-transcribe-1-smart`).
    Smart,
}

impl Mode {
    pub const fn as_wire(self) -> &'static str {
        match self {
            Self::Verbatim => "VERBATIM",
            Self::Smart => "SMART",
        }
    }
}

/// Standard base64 encoding helper shared with Host live streaming.
pub fn encode_base64(bytes: &[u8]) -> String {
    STANDARD.encode(bytes)
}

/// Parses comma/newline-separated terms into a deduplicated list capped at 1,000 terms.
/// Deduplication is case-insensitive while preserving the first spelling and order.
pub fn parse_custom_vocabulary(listen_for: &str) -> Vec<String> {
    let mut seen = HashSet::new();
    let mut out = Vec::new();
    for raw in listen_for.split([',', '\n', '\r']) {
        let term = strip(raw);
        if term.is_empty() {
            continue;
        }
        if seen.insert(term.to_lowercase()) {
            out.push(term.to_string());
            if out.len() >= MAX_CUSTOM_VOCABULARY {
                break;
            }
        }
    }
    out
}

/// Wraps raw 16 kHz mono 16-bit signed LE PCM bytes in a 44-byte RIFF/WAVE header.
pub(crate) fn wav_16k_mono(pcm: &[u8]) -> Vec<u8> {
    let length = u32::try_from(pcm.len()).unwrap_or(u32::MAX);
    let mut wav = Vec::with_capacity(pcm.len().saturating_add(44));
    wav.extend_from_slice(b"RIFF");
    wav.extend_from_slice(&length.saturating_add(36).to_le_bytes());
    wav.extend_from_slice(b"WAVEfmt ");
    wav.extend_from_slice(&16_u32.to_le_bytes());
    wav.extend_from_slice(&1_u16.to_le_bytes());
    wav.extend_from_slice(&1_u16.to_le_bytes());
    wav.extend_from_slice(&SAMPLE_RATE.to_le_bytes());
    wav.extend_from_slice(&(SAMPLE_RATE * 2).to_le_bytes());
    wav.extend_from_slice(&2_u16.to_le_bytes());
    wav.extend_from_slice(&16_u16.to_le_bytes());
    wav.extend_from_slice(b"data");
    wav.extend_from_slice(&length.to_le_bytes());
    wav.extend_from_slice(pcm);
    wav
}

/// Resolves optional `languageCodes` for Gemini Transcribe. Returns `None` when empty or
/// `"auto"` so the model runs native auto-LID and code-switching.
pub fn language_codes(language: Option<&str>) -> Option<Vec<String>> {
    let raw = strip(language.unwrap_or(""));
    if raw.is_empty() || raw.eq_ignore_ascii_case("auto") {
        return None;
    }
    let codes = chirp::languages_asked(raw);
    (!codes.is_empty()).then_some(codes)
}

/// Batch Gemini Transcribe 1 listener (`google:gemini-transcribe-1` and `-smart`).
pub struct GeminiTranscribe {
    key: Key,
    mode: Mode,
    endpoint: String,
    decoder: Vec<String>,
    timeout: Duration,
}

impl GeminiTranscribe {
    pub fn new(mode: Mode, key: Key) -> Self {
        Self {
            key,
            mode,
            endpoint: DEFAULT_ENDPOINT.to_string(),
            decoder: chirp::pcm_decoder(),
            timeout: Duration::from_secs(60),
        }
    }

    /// Creates a verbatim (`google:gemini-transcribe-1`) listener.
    pub fn verbatim(key: Key) -> Self {
        Self::new(Mode::Verbatim, key)
    }

    /// Creates a smart cleanup (`google:gemini-transcribe-1-smart`) listener.
    pub fn smart(key: Key) -> Self {
        Self::new(Mode::Smart, key)
    }

    /// Overrides the HTTP endpoint (for deterministic mock-HTTP tests).
    pub fn at(mut self, endpoint: impl Into<String>) -> Self {
        self.endpoint = endpoint.into();
        self
    }

    /// Overrides the audio decoder command (defaults to `ffmpeg`).
    pub fn decoded_by(mut self, decoder: Vec<String>) -> Self {
        self.decoder = decoder;
        self
    }

    /// Overrides the per-request HTTP timeout.
    pub fn with_timeout(mut self, timeout: Duration) -> Self {
        self.timeout = timeout;
        self
    }

    fn build_request_body(
        &self,
        wav: &[u8],
        listen_for: &str,
        language: Option<&str>,
    ) -> Value {
        let mut audio_cfg = Map::new();
        audio_cfg.insert("mode".to_string(), json!(self.mode.as_wire()));
        let vocab = parse_custom_vocabulary(listen_for);
        if !vocab.is_empty() {
            audio_cfg.insert("customVocabulary".to_string(), json!(vocab));
        }
        if let Some(codes) = language_codes(language) {
            audio_cfg.insert("languageCodes".to_string(), json!(codes));
        }
        json!({
            "contents": [{
                "role": "user",
                "parts": [{
                    "inlineData": {
                        "mimeType": "audio/wav",
                        "data": STANDARD.encode(wav),
                    }
                }]
            }],
            "generationConfig": {
                "audioTranscriptionConfig": Value::Object(audio_cfg),
            }
        })
    }

    fn post_once(
        &self,
        key: &str,
        body: &[u8],
        observed: &Observation,
    ) -> Result<Value, String> {
        let request = shared_http_agent()
            .post(&self.endpoint)
            .config()
            .timeout_global(Some(self.timeout))
            .build()
            .header("x-goog-api-key", key)
            .header("Content-Type", "application/json");
        let failed = |error: &dyn std::fmt::Display| {
            format!("Gemini Transcribe request failed: {error}")
        };
        let mut response = observed
            .send_http(|| request.send(body))
            .map_err(|error| failed(&error))?;
        let status = response.status().as_u16();
        let said = response
            .body_mut()
            .read_to_string()
            .map_err(|error| failed(&error))?;
        if !(200..300).contains(&status) {
            let detail: String = said.chars().take(300).collect();
            let detail = if detail.is_empty() {
                "no reason given"
            } else {
                detail.as_str()
            };
            return Err(format!("Gemini Transcribe HTTP {status}: {detail}"));
        }
        serde_json::from_str(&said).map_err(|error| failed(&error))
    }

    fn extract_text(response: &Value) -> String {
        let Some(parts) = response
            .get("candidates")
            .and_then(Value::as_array)
            .and_then(|candidates| candidates.first())
            .and_then(|candidate| candidate.get("content"))
            .and_then(|content| content.get("parts"))
            .and_then(Value::as_array)
        else {
            return String::new();
        };
        let mut combined = String::new();
        for part in parts {
            if let Some(text) = part.get("text").and_then(Value::as_str) {
                combined.push_str(text);
            }
        }
        strip(&combined).to_string()
    }
}

impl Listener for GeminiTranscribe {
    fn hear_observed(
        &self,
        clip: Clip<'_>,
        asked: Asked<'_>,
        observed: &mut Observation,
    ) -> Result<Heard, Deaf> {
        observed.note_handed(asked.language);
        let Some(key) = (self.key)().filter(|k| !k.trim().is_empty()) else {
            return Err(Deaf::Failed(
                "gemini API key is not configured".to_string(),
            ));
        };
        let sound = chirp::pcm(&self.decoder, clip.audio).map_err(Deaf::Failed)?;
        let seconds = sound.len() as f64 / BYTES_PER_SECOND as f64;
        if sound.is_empty() {
            return Ok(Heard::default());
        }
        let wav = wav_16k_mono(&sound);
        let body = self
            .build_request_body(&wav, asked.listen_for, asked.language)
            .to_string();
        let mut answer = Err(String::new());
        for attempt in 0..2 {
            answer = self.post_once(&key, body.as_bytes(), observed);
            let Err(why) = &answer else { break };
            let transient =
                why.contains("timed out") || why.contains("HTTP 5") || why.contains("HTTP 429");
            if attempt == 1 || !transient {
                break;
            }
        }
        let response = answer.map_err(Deaf::Failed)?;
        let text = Self::extract_text(&response);
        Ok(Heard::text(text, seconds))
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
#[path = "gemini_transcribe_tests.rs"]
mod tests;
