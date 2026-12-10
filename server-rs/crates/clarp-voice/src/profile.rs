//! Voice profile resolution helpers, error messaging, and speech settings validation.

use serde_json::Value;

/// Message recorded when speech output is disabled on the Host.
pub const SPEECH_OFF_MESSAGE: &str = "speech out is turned off on this Host";

/// Message recorded when an agent's words stay off cloud speech providers.
pub const CLOUD_SPEECH_OFF_MESSAGE: &str = "cloud speech is turned off for this agent";

/// Default Deepgram voice model when not configured in the owner's settings file.
pub const DEFAULT_DEEPGRAM_MODEL: &str = "flux-haley-en";

/// Default ElevenLabs model for live agent turns.
pub const DEFAULT_ELEVEN_MODEL: &str = "eleven_flash_v2_5";

/// ElevenLabs model used for catalogue voice audition previews.
pub const PREVIEW_ELEVEN_MODEL: &str = "eleven_multilingual_v2";

/// Default ElevenLabs speaking speed for live agent turns.
pub const DEFAULT_ELEVEN_SPEED: f64 = 1.2;

/// ElevenLabs speaking speed used for catalogue voice audition previews.
pub const PREVIEW_ELEVEN_SPEED: f64 = 1.0;

/// Extracts a normalized Google TTS error prefix when the leading colon-delimited token
/// matches a known error code according to `is_known`.
pub fn extract_google_error_code(why: &str, is_known: impl Fn(&str) -> bool) -> Option<String> {
    let code = why.split(':').next().unwrap_or("").trim().to_lowercase();
    is_known(&code).then_some(code)
}

/// Formats the human-readable refusal message for an unheard line based on provider & reason.
pub fn format_unheard_reason(
    provider: &str,
    reason: &str,
    persona: &str,
    built_providers: &[&str],
) -> String {
    match reason {
        "provider_off" => SPEECH_OFF_MESSAGE.to_string(),
        "not_configured" if !built_providers.contains(&provider) => {
            format!("the engine {provider} is not built into this Host")
        }
        "not_configured" => format!("the {provider} api_key is not configured"),
        _ => format!("no {provider} voice configured for {persona}"),
    }
}

/// Checks whether `"google"` is selected as the Host provider, fallback, or any per-agent override.
pub fn is_google_named<'a, I, J>(provider: &str, fallback: &str, agent_entries: I) -> bool
where
    I: IntoIterator<Item = J>,
    J: IntoIterator<Item = (&'a str, &'a str)>,
{
    if provider == "google" || fallback == "google" {
        return true;
    }
    agent_entries
        .into_iter()
        .any(|entry| entry.into_iter().any(|(k, v)| k == "provider" && v == "google"))
}

/// Validated `POST /tts/providers` settings payload.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ValidatedSpeechSettings {
    pub provider: String,
    pub fallback: String,
    pub local_voice: Option<String>,
}

impl ValidatedSpeechSettings {
    /// Converts validated speech settings into `(key, value)` directory updates.
    pub fn into_directory_changes(self) -> Vec<(String, String)> {
        let mut changes = vec![
            ("speech.provider".into(), self.provider),
            ("speech.fallback".into(), self.fallback),
        ];
        if let Some(voice) = self.local_voice {
            changes.push(("speech.local_voice".into(), voice));
        }
        changes
    }
}

/// Validation errors for `POST /tts/providers`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SpeechSettingsError {
    Conflict(&'static str),
    BadRequest(&'static str),
}

/// Validates and normalizes a `POST /tts/providers` JSON request body.
pub fn validate_provider_selection(
    data: &Value,
    google_refusal: Option<&'static str>,
    built_providers: &[&str],
) -> Result<ValidatedSpeechSettings, SpeechSettingsError> {
    let word = |key: &str, default: &str| {
        data[key]
            .as_str()
            .filter(|s| !s.is_empty())
            .unwrap_or(default)
            .trim()
            .to_string()
    };
    let provider = word("provider", "").to_lowercase();
    let fallback = word("fallback", "none").to_lowercase();
    if (provider == "google" || fallback == "google")
        && let Some(code) = google_refusal
    {
        return Err(SpeechSettingsError::Conflict(code));
    }
    if [&provider, &fallback]
        .iter()
        .any(|p| p.as_str() != "none" && !built_providers.contains(&p.as_str()))
    {
        return Err(SpeechSettingsError::BadRequest(
            "unsupported TTS provider or fallback",
        ));
    }
    let voice = word("voice", "");
    let local_voice = (!voice.is_empty()).then_some(voice);
    Ok(ValidatedSpeechSettings {
        provider,
        fallback,
        local_voice,
    })
}

/// Validated `POST /agent-voice` assignment.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ValidatedAgentVoice {
    pub session: String,
    pub voice_id: String,
    pub provider: String,
}

/// Validation errors for `POST /agent-voice`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AgentVoiceError {
    BadRequest(&'static str),
    Conflict(&'static str),
}

/// Validates and normalizes a `POST /agent-voice` request given an optional provider inference.
pub fn validate_agent_voice_request(
    session: &str,
    voice_id: &str,
    explicit_provider: &str,
    inferred_provider: Option<&str>,
    google_refusal: Option<&'static str>,
    google_has_voice: impl Fn(&str) -> bool,
) -> Result<ValidatedAgentVoice, AgentVoiceError> {
    if session.is_empty() || voice_id.is_empty() {
        return Err(AgentVoiceError::BadRequest("session and voice_id required"));
    }
    let normalized_provider = explicit_provider.to_lowercase();
    let provider = if normalized_provider.is_empty() {
        inferred_provider.unwrap_or("elevenlabs").to_owned()
    } else {
        normalized_provider
    };
    if provider == "google" {
        if let Some(code) = google_refusal {
            return Err(AgentVoiceError::Conflict(code));
        }
        if !google_has_voice(voice_id) {
            return Err(AgentVoiceError::BadRequest("unknown voice"));
        }
    }
    Ok(ValidatedAgentVoice {
        session: session.to_owned(),
        voice_id: voice_id.to_owned(),
        provider,
    })
}
