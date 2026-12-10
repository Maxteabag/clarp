//! Transcript request framing, header parsing, job-idempotency record helpers, and wire payloads.

use serde_json::{Value, json};

use crate::settings::{
    LONG_FORM_MAX_SEC, LONG_FORM_MIN_SEC, STREAM_PATH, turn_taking_options_wire,
};

/// Result of parsing and bounds-checking a clip upload's `Content-Length` header.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ContentLengthOutcome {
    Valid(usize),
    Invalid(AudioSizeError),
}

/// Diagnostic reason why a clip upload's `Content-Length` was rejected.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AudioSizeError {
    BadContentLength,
    OutOfRange(i64),
}

/// Outcome of checking a persisted transcription job record against a new clip fingerprint.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum KeptJobError {
    FingerprintMismatch,
}

/// Extracts and caps a client utterance identifier (`x-utterance-id` falling back to
/// `x-transcription-id`), trimmed and truncated to at most 128 characters.
pub fn extract_utterance_id(utterance_header: &str, transcription_header: &str) -> String {
    let raw = if utterance_header.is_empty() {
        transcription_header
    } else {
        utterance_header
    };
    raw.trim().chars().take(128).collect()
}

/// Parses an optional finite floating-point `x-client-ts` header into epoch milliseconds.
pub fn parse_client_ts(header: &str) -> Option<i64> {
    header
        .trim()
        .parse::<f64>()
        .ok()
        .filter(|t| t.is_finite())
        .map(|t| t as i64)
}

/// Parses and validates `Content-Length` against `1..=max_bytes`.
pub fn parse_content_length(header: &str, max_bytes: usize) -> ContentLengthOutcome {
    let parsed = if header.is_empty() {
        Some(0i64)
    } else {
        header.parse::<i64>().ok()
    };
    let Some(n) = parsed else {
        return ContentLengthOutcome::Invalid(AudioSizeError::BadContentLength);
    };
    if !(1..=max_bytes as i64).contains(&n) {
        return ContentLengthOutcome::Invalid(AudioSizeError::OutOfRange(n));
    }
    ContentLengthOutcome::Valid(n as usize)
}

const ALLOWED_UPLOAD_AUDIO_TYPES: &[&str] = &[
    "audio/webm",
    "audio/mp4",
    "audio/m4a",
    "audio/x-m4a",
    "audio/mpeg",
    "audio/mp3",
    "audio/wav",
    "audio/x-wav",
    "audio/wave",
    "audio/ogg",
    "audio/opus",
    "audio/flac",
    "audio/x-flac",
    "audio/aac",
    "audio/caf",
    "audio/x-caf",
    "audio/l16",
    "audio/pcm",
    "audio/3gpp",
    "audio/3gpp2",
    "audio/amr",
];

/// Normalizes an optional `Content-Type` header to `"audio/webm"` when empty and restricts
/// stored media types to allowlisted `audio/*` primary types (falling back to
/// `"application/octet-stream"` for any non-audio type such as `text/html` or `image/svg+xml`).
pub fn normalize_content_type(header: &str) -> String {
    let trimmed = header.trim();
    if trimmed.is_empty() {
        return "audio/webm".to_string();
    }
    let primary = trimmed
        .split(';')
        .next()
        .unwrap_or("")
        .trim()
        .to_ascii_lowercase();
    if let Some(allowed) = ALLOWED_UPLOAD_AUDIO_TYPES
        .iter()
        .copied()
        .find(|allowed| *allowed == primary)
    {
        allowed.to_string()
    } else {
        "application/octet-stream".to_string()
    }
}

/// Converts clip duration in seconds into rounded-ties-even 0.1ms-precision milliseconds
/// (`None` when zero).
pub fn format_duration_ms(seconds: f64) -> Option<f64> {
    (seconds != 0.0).then(|| (seconds * 10000.0).round_ties_even() / 10.0)
}

/// Resolves the effective model name recorded in voice timeline telemetry.
pub fn effective_model_label<'a>(requested: &'a str, fallback_to: Option<&'a str>) -> &'a str {
    let model = fallback_to.unwrap_or(requested);
    if model.is_empty() {
        "server-default"
    } else {
        model
    }
}

/// Builds a voice-timeline `"corrupt"` detail payload.
pub fn build_corrupt_timeline_payload(
    utterance_id: &str,
    client_ts: Option<i64>,
    detail: Value,
) -> Value {
    json!({
        "utterance_id": utterance_id,
        "client_ts": client_ts,
        "detail": detail,
    })
}

/// Builds a voice-timeline `"retry"` payload for an idempotent replayed transcription.
pub fn build_retry_timeline_payload(
    utterance_id: &str,
    client_ts: Option<i64>,
    answer: &Value,
    bytes: usize,
    content_type: &str,
) -> Value {
    json!({
        "utterance_id": utterance_id,
        "client_ts": client_ts,
        "trace_id": answer["trace_id"],
        "text": answer["text"],
        "detail": {
            "bytes": bytes,
            "content_type": content_type,
        },
    })
}

/// Builds a voice-timeline `"transcript"` payload.
#[allow(clippy::too_many_arguments)]
pub fn build_transcript_timeline_payload(
    session: &str,
    trace_id: &str,
    utterance_id: &str,
    client_ts: Option<i64>,
    duration_ms: Option<f64>,
    text: &str,
    bytes: usize,
    content_type: &str,
    hands_free: bool,
    answer: &Value,
    model: &str,
) -> Value {
    json!({
        "session": session,
        "trace_id": trace_id,
        "utterance_id": utterance_id,
        "client_ts": client_ts,
        "duration_ms": duration_ms,
        "text": text,
        "detail": {
            "bytes": bytes,
            "content_type": content_type,
            "hands_free": hands_free,
            "ends_terminal": answer["ends_terminal"],
            "herald_consumed": answer["herald_consumed"],
            "model": model,
        },
    })
}

/// Builds the persisted idempotent job JSON record.
pub fn build_kept_job_record(fingerprint: &str, answer: &Value) -> Value {
    json!({ "fingerprint": fingerprint, "answer": answer })
}

/// Checks a persisted job JSON record against an incoming request fingerprint.
pub fn match_kept_job_record(kept: &Value, fingerprint: &str) -> Result<Option<Value>, KeptJobError> {
    if kept["fingerprint"].as_str() != Some(fingerprint) {
        return Err(KeptJobError::FingerprintMismatch);
    }
    Ok(Some(kept["answer"].clone()))
}

/// Converts `(key, value)` pairs into a flat JSON string object.
pub fn told_map(entries: Vec<(String, String)>) -> Value {
    Value::Object(
        entries
            .into_iter()
            .map(|(name, text)| (name, Value::String(text)))
            .collect(),
    )
}

/// Builds the `GET /transcription-capabilities` wire response payload.
pub fn build_capabilities_wire(
    default_model: &str,
    engine: &str,
    turn_taking: &str,
    models: Vec<Value>,
    catalog: Value,
) -> Value {
    json!({
        "available": !models.is_empty(),
        "default_model": default_model,
        "engine": engine,
        "turn_taking": turn_taking,
        "models": models,
        "catalog": catalog,
        "adapters": [],
        "custom_adapters_supported": false,
    })
}

/// Builds the `GET /vocab/budgets` wire response payload.
pub fn build_vocab_budgets_wire(budgets: Value, engine: &str, models: Vec<Value>) -> Value {
    json!({
        "budgets": budgets,
        "engine": engine,
        "models": models,
    })
}

/// Builds the `GET /transcription-providers` wire response payload.
#[allow(clippy::too_many_arguments)]
pub fn build_providers_status_wire(
    engine: &str,
    language: &str,
    agent_languages: Vec<(String, String)>,
    agent_engines: Vec<(String, String)>,
    call_languages: &str,
    call_engines: &str,
    call_policy_error: &str,
    turn_taking: &str,
    retain_audio: bool,
    long_form_model: &str,
    long_form_threshold_sec: i64,
    provider_detects_turns: bool,
    provider_turn_taking_available: bool,
    providers: Vec<Value>,
    models: Vec<Value>,
) -> Value {
    json!({
        "engine": engine,
        "language": language,
        "agent_languages": told_map(agent_languages),
        "agent_engines": told_map(agent_engines),
        "call_languages": call_languages,
        "call_engines": call_engines,
        "call_policy_error": call_policy_error,
        "turn_taking": turn_taking,
        "retain_audio": retain_audio,
        "long_form_model": long_form_model,
        "long_form_threshold_sec": long_form_threshold_sec,
        "long_form_threshold_range": { "min": LONG_FORM_MIN_SEC, "max": LONG_FORM_MAX_SEC },
        "stream_path": STREAM_PATH,
        "provider_turn_taking_available": provider_turn_taking_available,
        "turn_taking_options": turn_taking_options_wire(provider_detects_turns),
        "providers": providers,
        "models": models,
    })
}
