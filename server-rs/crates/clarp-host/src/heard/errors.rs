//! Structured, actionable error classification for `POST /transcribe`.
//!
//! Preserves the legacy HTTP status codes and `error` strings expected by existing clients
//! while adding `error_code`, `detail`, and `hint` fields whenever a failure has a clear,
//! user-remediable cause (no engine configured, missing API key, missing `ffmpeg`, or
//! upstream provider rejection).

use axum::http::StatusCode;
use clarp_kernel::heard::{self, Failure};
use clarp_speech::listen::Deaf;
use serde_json::json;

use super::Told;
use super::routes::refuse;

/// Why transcription is disabled (`503 server transcription disabled`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum DisabledReason {
    /// Neither a local Whisper worker nor any cloud STT provider key is configured.
    NoEnginesConfigured,
    /// Cloud STT exists, but the caller explicitly requested local transcription without a local worker.
    LocalEngineUnavailable,
}

pub(super) enum AttemptError {
    LanguageSet,
    Disabled(DisabledReason),
    Failed {
        kind: Failure,
        detail: Option<String>,
    },
}

impl AttemptError {
    pub(super) fn word(&self) -> &'static str {
        match self {
            Self::LanguageSet => Failure::Failed.client_words().1,
            Self::Disabled(_) => heard::DISABLED,
            Self::Failed { kind, .. } => kind.client_words().1,
        }
    }

    pub(super) fn health_word(&self) -> &'static str {
        match self {
            Self::Failed {
                kind: Failure::Busy,
                ..
            } => "busy",
            other => other.word(),
        }
    }

    pub(super) fn told(self) -> Told {
        match self {
            Self::LanguageSet => refuse(StatusCode::INTERNAL_SERVER_ERROR, Failure::Failed.client_words().1),
            Self::Disabled(reason) => disabled_response(reason),
            Self::Failed {
                kind: Failure::Failed,
                detail,
            } => failed_response(detail.as_deref()),
            Self::Failed { kind, .. } => {
                let (code, word) = kind.client_words();
                let status =
                    StatusCode::from_u16(code).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
                refuse(status, word)
            }
        }
    }
}

pub(super) fn engine_failure(kind: Failure, detail: impl std::fmt::Display) -> AttemptError {
    let text = detail.to_string();
    eprintln!("clarp-host: {}: {text}", kind.client_words().1);
    AttemptError::Failed {
        kind,
        detail: (!text.is_empty()).then_some(text),
    }
}

pub(super) fn deaf(error: Deaf, model: &str) -> AttemptError {
    match error {
        Deaf::Loading => engine_failure(Failure::Loading, model),
        Deaf::Busy => engine_failure(Failure::Busy, model),
        Deaf::Failed(why) => engine_failure(Failure::Failed, why),
    }
}

pub(super) fn disabled_response(reason: DisabledReason) -> Told {
    let (error_code, detail, hint) = match reason {
        DisabledReason::NoEnginesConfigured => (
            "transcription_unconfigured",
            "No speech-to-text engine is configured on this Host.",
            "Call GET /transcription/discover (or run `clarp-admin transcription discover`), \
             install a local model, or add a cloud STT API key in Settings -> Voice & Transcription.",
        ),
        DisabledReason::LocalEngineUnavailable => (
            "local_transcription_disabled",
            "Local speech-to-text (faster-whisper) is not installed on this Host.",
            "Install a local model in Settings -> Voice & Transcription, or choose an available \
             cloud engine via GET /transcription/discover.",
        ),
    };
    (
        StatusCode::SERVICE_UNAVAILABLE,
        json!({
            "error": heard::DISABLED,
            "error_code": error_code,
            "detail": detail,
            "hint": hint,
        }),
    )
}

fn failed_response(detail: Option<&str>) -> Told {
    let word = Failure::Failed.client_words().1;
    let Some(raw) = detail else {
        return refuse(StatusCode::INTERNAL_SERVER_ERROR, word);
    };
    if let Some((error_code, user_detail, hint)) = classify_failure_detail(raw) {
        return (
            StatusCode::INTERNAL_SERVER_ERROR,
            json!({
                "error": word,
                "error_code": error_code,
                "detail": user_detail,
                "hint": hint,
            }),
        );
    }
    refuse(StatusCode::INTERNAL_SERVER_ERROR, word)
}

/// Maps safe, user-remediable STT runtime/configuration errors into structured client fields.
/// Returns `None` for generic internal worker errors so raw stderr details stay private.
fn classify_failure_detail(raw: &str) -> Option<(&'static str, String, &'static str)> {
    let lower = raw.to_ascii_lowercase();
    if lower.contains("api key is not configured")
        || lower.contains("credentials are not configured")
        || lower.contains("project is not configured")
    {
        let user_detail = missing_credential_detail(raw, &lower);
        return Some((
            "missing_api_key",
            user_detail,
            "Add the provider API key to ~/.config/clarp-host/env (or config.toml), or switch \
             engines via Settings -> Voice & Transcription or GET /transcription/discover.",
        ));
    }
    if lower.contains("ffmpeg is not installed") || lower.contains("ffmpeg is required") {
        return Some((
            "missing_ffmpeg",
            "ffmpeg is not installed on this Host (required to decode audio for this transcription provider)."
                .to_owned(),
            "Install ffmpeg on the Host machine, or choose another engine in Settings -> Voice & Transcription.",
        ));
    }
    if lower.contains("http 401") || lower.contains("http 403") {
        return Some((
            "provider_auth_failed",
            "The transcription provider rejected the configured credentials (HTTP 401/403)."
                .to_owned(),
            "Verify your provider API key in ~/.config/clarp-host/env or Settings -> Voice & Transcription.",
        ));
    }
    if lower.contains("http 402") || lower.contains("http 429") {
        return Some((
            "provider_quota_exceeded",
            "The transcription provider refused the request due to billing or rate limits (HTTP 402/429)."
                .to_owned(),
            "Check your provider account quota/credits, or switch to another engine via GET /transcription/discover.",
        ));
    }
    if lower.contains("http 5") {
        return Some((
            "provider_unavailable",
            "The upstream transcription provider returned a temporary server error.".to_owned(),
            "Try again shortly, or switch to another engine in Settings -> Voice & Transcription.",
        ));
    }
    if raw.starts_with("unknown transcription engine:") {
        return Some((
            "unknown_engine",
            raw.to_owned(),
            "Call GET /transcription/discover or open Settings -> Voice & Transcription to see available engines.",
        ));
    }
    None
}

fn missing_credential_detail(raw: &str, lower: &str) -> String {
    if lower.contains("deepgram") {
        "Deepgram API key is not configured (set DEEPGRAM_API_KEY in ~/.config/clarp-host/env or [deepgram] api_key in config.toml)."
            .to_owned()
    } else if lower.contains("elevenlabs") {
        "ElevenLabs API key is not configured (set ELEVEN_API_KEY in ~/.config/clarp-host/env or [elevenlabs] api_key in config.toml)."
            .to_owned()
    } else if lower.contains("cartesia") {
        "Cartesia API key is not configured (set CARTESIA_API_KEY in ~/.config/clarp-host/env or [cartesia] api_key in config.toml)."
            .to_owned()
    } else if lower.contains("gemini") {
        "Gemini API key is not configured (set GEMINI_API_KEY in ~/.config/clarp-host/env, [gemini] api_key in config.toml, or ~/.config/gemini-api/config.yaml)."
            .to_owned()
    } else if lower.contains("google") {
        "Google Chirp STT credentials are not configured (set GOOGLE_APPLICATION_CREDENTIALS and [google_stt] project in ~/.config/clarp-host/config.toml)."
            .to_owned()
    } else {
        format!("{raw}.")
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    #[test]
    fn disabled_errors_preserve_503_and_surface_actionable_guidance() {
        let (status, body) = AttemptError::Disabled(DisabledReason::NoEnginesConfigured).told();
        assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(body["error"], heard::DISABLED);
        assert_eq!(body["error_code"], "transcription_unconfigured");
        assert!(body["hint"].as_str().unwrap().contains("/transcription/discover"));

        let (status, body) = AttemptError::Disabled(DisabledReason::LocalEngineUnavailable).told();
        assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(body["error"], heard::DISABLED);
        assert_eq!(body["error_code"], "local_transcription_disabled");
    }

    #[test]
    fn missing_api_key_and_ffmpeg_surface_structured_500_while_generic_stays_minimal() {
        let (status, body) =
            engine_failure(Failure::Failed, "deepgram API key is not configured").told();
        assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
        assert_eq!(body["error"], "transcription failed");
        assert_eq!(body["error_code"], "missing_api_key");
        assert!(body["detail"].as_str().unwrap().contains("DEEPGRAM_API_KEY"));

        let (status, body) = engine_failure(Failure::Failed, "ffmpeg is not installed").told();
        assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
        assert_eq!(body["error"], "transcription failed");
        assert_eq!(body["error_code"], "missing_ffmpeg");
        assert!(body["hint"].as_str().unwrap().contains("Install ffmpeg"));

        let (status, body) =
            engine_failure(Failure::Failed, "ElevenLabs HTTP 401: invalid_api_key").told();
        assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
        assert_eq!(body["error"], "transcription failed");
        assert_eq!(body["error_code"], "provider_auth_failed");
        assert!(!body.to_string().contains("invalid_api_key"));

        // Generic internal failures keep minimal body without leaking worker stderr.
        let (status, body) = engine_failure(Failure::Failed, "test refusal").told();
        assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
        assert_eq!(body, json!({ "error": "transcription failed" }));
    }

    #[test]
    fn loading_and_busy_keep_exact_legacy_wire_bodies() {
        let (status, body) = deaf(Deaf::Loading, "faster-whisper:small.en").told();
        assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(body, json!({ "error": "transcription model loading" }));

        let (status, body) = deaf(Deaf::Busy, "faster-whisper:small.en").told();
        assert_eq!(status, StatusCode::TOO_MANY_REQUESTS);
        assert_eq!(body, json!({ "error": "whisper busy" }));
    }
}
