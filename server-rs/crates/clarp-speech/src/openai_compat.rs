//! Generic OpenAI-compatible `/v1/audio/transcriptions` multipart speech-to-text adapter.
//!
//! One [`Listener`] implementation covers every cloud and local engine speaking the
//! `/v1/audio/transcriptions` multipart contract: OpenAI (`gpt-4o-transcribe` / `whisper-1`),
//! Groq (`whisper-large-v3-turbo`), Fireworks Whisper, Mistral Voxtral, Speaches,
//! `whisper.cpp` server, and LocalAI.

use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use serde_json::Value;

use crate::listen::{
    Asked, Clip, Deaf, Heard, Listener, Observation, Segment, file_name, shared_http_agent, terms,
};
use crate::scribe::{Key, form};

/// Default OpenAI audio transcriptions endpoint.
pub const OPENAI_ENDPOINT: &str = "https://api.openai.com/v1/audio/transcriptions";
/// Default Groq OpenAI-compatible audio transcriptions endpoint.
pub const GROQ_ENDPOINT: &str = "https://api.groq.com/openai/v1/audio/transcriptions";
/// Default Fireworks OpenAI-compatible Whisper Turbo endpoint.
pub const FIREWORKS_ENDPOINT: &str =
    "https://audio-turbo.us-virginia-1.direct.fireworks.ai/v1/audio/transcriptions";
/// Default Mistral Voxtral audio transcriptions endpoint.
pub const MISTRAL_ENDPOINT: &str = "https://api.mistral.ai/v1/audio/transcriptions";

/// Maximum characters of comma-joined vocabulary prompt forwarded to the provider.
const MAX_PROMPT_CHARS: usize = 800;

/// One [`Listener`] supporting any OpenAI-compatible `/v1/audio/transcriptions` endpoint.
pub struct OpenAiCompatibleListener {
    provider_name: String,
    endpoint: String,
    model: String,
    response_format: String,
    key: Key,
    requires_api_key: bool,
    timeout: Duration,
    forms: AtomicU64,
}

impl OpenAiCompatibleListener {
    /// Creates an OpenAI-compatible listener with explicit configuration.
    pub fn new(
        provider_name: impl Into<String>,
        endpoint: impl Into<String>,
        model: impl Into<String>,
        key: Key,
        requires_api_key: bool,
    ) -> Self {
        Self {
            provider_name: provider_name.into(),
            endpoint: endpoint.into(),
            model: model.into(),
            response_format: "json".to_string(),
            key,
            requires_api_key,
            timeout: Duration::from_secs(60),
            forms: AtomicU64::new(0),
        }
    }

    /// OpenAI preset (`gpt-4o-transcribe`, reads `OPENAI_API_KEY` unless overridden via [`Self::with_key`]).
    pub fn openai() -> Self {
        Self::new(
            "OpenAI",
            OPENAI_ENDPOINT,
            "gpt-4o-transcribe",
            env_key("OPENAI_API_KEY"),
            true,
        )
    }

    /// Groq preset (`whisper-large-v3-turbo`, reads `GROQ_API_KEY` unless overridden via [`Self::with_key`]).
    pub fn groq() -> Self {
        Self::new(
            "Groq",
            GROQ_ENDPOINT,
            "whisper-large-v3-turbo",
            env_key("GROQ_API_KEY"),
            true,
        )
    }

    /// Fireworks Whisper preset (`whisper-v3-turbo`, reads `FIREWORKS_API_KEY` unless overridden).
    pub fn fireworks() -> Self {
        Self::new(
            "Fireworks",
            FIREWORKS_ENDPOINT,
            "whisper-v3-turbo",
            env_key("FIREWORKS_API_KEY"),
            true,
        )
    }

    /// Mistral Voxtral preset (`voxtral-mini-latest`, reads `MISTRAL_API_KEY` unless overridden).
    pub fn mistral_voxtral() -> Self {
        Self::new(
            "Mistral Voxtral",
            MISTRAL_ENDPOINT,
            "voxtral-mini-latest",
            env_key("MISTRAL_API_KEY"),
            true,
        )
    }

    /// Local OpenAI-compatible server preset (Speaches, `whisper.cpp` server, LocalAI).
    ///
    /// Normalizes `base_url` to end with `/v1/audio/transcriptions` unless it already ends with
    /// `/audio/transcriptions` or `/inference`. No API key is required by default, though an
    /// optional bearer key can still be attached via [`Self::with_key`].
    pub fn local_openai_compat(base_url: impl AsRef<str>, model: impl Into<String>) -> Self {
        Self::new(
            "Local OpenAI-compatible",
            normalize_transcription_endpoint(base_url.as_ref()),
            model,
            Box::new(|| None),
            false,
        )
    }

    /// Overrides the dynamic API key lookup closure.
    pub fn with_key(mut self, key: Key) -> Self {
        self.key = key;
        self
    }

    /// Overrides the target model name (for example `"whisper-1"` on the OpenAI preset).
    pub fn with_model(mut self, model: impl Into<String>) -> Self {
        self.model = model.into();
        self
    }

    /// Overrides the full HTTP endpoint URL (useful for proxies or local loopback stand-ins).
    pub fn at(mut self, endpoint: impl Into<String>) -> Self {
        self.endpoint = endpoint.into();
        self
    }

    /// Overrides the `response_format` multipart field (for example `"verbose_json"`).
    pub fn with_response_format(mut self, format: impl Into<String>) -> Self {
        self.response_format = format.into();
        self
    }

    /// Overrides the per-request HTTP timeout.
    pub fn with_timeout(mut self, timeout: Duration) -> Self {
        self.timeout = timeout;
        self
    }

    /// Overrides the display provider label used in diagnostics.
    pub fn with_provider_name(mut self, name: impl Into<String>) -> Self {
        self.provider_name = name.into();
        self
    }

    pub fn provider_name(&self) -> &str {
        &self.provider_name
    }

    pub fn endpoint(&self) -> &str {
        &self.endpoint
    }

    pub fn model(&self) -> &str {
        &self.model
    }

    pub fn response_format(&self) -> &str {
        &self.response_format
    }

    pub fn requires_api_key(&self) -> bool {
        self.requires_api_key
    }

    /// Builds the multipart text fields preceding the `file` part.
    ///
    /// Multi-language sets (`"en,nb"`) are omitted so the engine auto-detects the spoken language.
    pub fn fields(&self, asked: &Asked<'_>) -> Vec<(&'static str, String)> {
        let mut fields = vec![("model", self.model.clone())];
        if !self.response_format.is_empty() {
            fields.push(("response_format", self.response_format.clone()));
        }
        let single_language = |lang: &&str| {
            let trimmed = lang.trim();
            !trimmed.is_empty() && !trimmed.contains(',')
        };
        if let Some(language) = asked.language.filter(single_language) {
            fields.push(("language", language.trim().to_string()));
        }
        if let Some(prompt) = build_prompt(asked.listen_for) {
            fields.push(("prompt", prompt));
        }
        fields
    }
}

impl Listener for OpenAiCompatibleListener {
    fn hear_observed(
        &self,
        clip: Clip<'_>,
        asked: Asked<'_>,
        observed: &mut Observation,
    ) -> Result<Heard, Deaf> {
        observed.note_handed(asked.language);
        let key = (self.key)()
            .map(|k| k.trim().to_string())
            .filter(|k| !k.is_empty());
        if self.requires_api_key && key.is_none() {
            return Err(Deaf::Failed(format!(
                "{} API key is not configured",
                self.provider_name
            )));
        }

        let content_type = if clip.content_type.is_empty() {
            "audio/webm"
        } else {
            clip.content_type
        };
        let number = self.forms.fetch_add(1, Ordering::Relaxed);
        let boundary = format!("----clarp{:016x}{number:08x}", clip.audio.len());
        let body = form(
            &boundary,
            &self.fields(&asked),
            ("file", file_name(content_type)),
            content_type,
            clip.audio,
        );

        let mut request = shared_http_agent()
            .post(&self.endpoint)
            .config()
            .timeout_global(Some(self.timeout))
            .build()
            .header(
                "Content-Type",
                format!("multipart/form-data; boundary={boundary}"),
            );
        if let Some(token) = key.as_deref() {
            request = request.header("Authorization", format!("Bearer {token}"));
        }

        let mut response = observed
            .send_http(|| request.send(&body[..]))
            .map_err(|error| Deaf::Failed(format!("{} request failed: {error}", self.provider_name)))?;

        let status = response.status().as_u16();
        let said = response.body_mut().read_to_string().unwrap_or_default();
        if !(200..300).contains(&status) {
            return Err(Deaf::Failed(refused(&self.provider_name, status, &said)));
        }
        let answer: Value = serde_json::from_str(&said).map_err(|error| {
            Deaf::Failed(format!("{} response was not valid JSON: {error}", self.provider_name))
        })?;
        parse_response(&self.provider_name, &answer)
    }
}

/// Normalizes a local base URL into a `/v1/audio/transcriptions` endpoint.
pub fn normalize_transcription_endpoint(base_url: &str) -> String {
    let trimmed = base_url.trim().trim_end_matches('/');
    if trimmed.ends_with("/audio/transcriptions") || trimmed.ends_with("/inference") {
        trimmed.to_string()
    } else if trimmed.ends_with("/v1") {
        format!("{trimmed}/audio/transcriptions")
    } else {
        format!("{trimmed}/v1/audio/transcriptions")
    }
}

/// Joins non-empty comma-separated vocabulary terms into an OpenAI `prompt` hint, bounded to
/// [`MAX_PROMPT_CHARS`] characters.
fn build_prompt(listen_for: &str) -> Option<String> {
    let words = terms(listen_for);
    if words.is_empty() {
        return None;
    }
    let mut prompt = String::new();
    let mut chars = 0usize;
    for word in words {
        let word_len = word.chars().count();
        let sep_len = if prompt.is_empty() { 0 } else { 2 };
        if chars + sep_len + word_len > MAX_PROMPT_CHARS {
            break;
        }
        if !prompt.is_empty() {
            prompt.push_str(", ");
        }
        prompt.push_str(&word);
        chars += sep_len + word_len;
    }
    (!prompt.is_empty()).then_some(prompt)
}

fn env_key(var_name: &'static str) -> Key {
    Box::new(move || {
        std::env::var(var_name)
            .ok()
            .map(|value| value.trim().to_string())
            .filter(|value| !value.is_empty())
    })
}

fn refused(provider_name: &str, status: u16, said: &str) -> String {
    let detail: String = said.chars().take(200).collect();
    let detail = if detail.is_empty() {
        "no reason given"
    } else {
        detail.as_str()
    };
    format!("{provider_name} HTTP {status}: {detail}")
}

/// Parses both compact OpenAI `json` (`{"text": "..."}`) and `verbose_json`
/// (`{"text": "...", "duration": ..., "segments": [{"text": "...", "no_speech_prob": ...}]}`)
/// responses into [`Heard`].
pub(crate) fn parse_response(provider_name: &str, answer: &Value) -> Result<Heard, Deaf> {
    let duration = answer["duration"]
        .as_f64()
        .or_else(|| answer["duration"].as_str()?.trim().parse().ok())
        .or_else(|| {
            answer["segments"]
                .as_array()?
                .last()?
                .get("end")?
                .as_f64()
        })
        .unwrap_or(0.0);

    if let Some(raw_segments) = answer["segments"].as_array() {
        let segments: Vec<Segment> = raw_segments
            .iter()
            .filter_map(|item| {
                let text = item["text"].as_str()?;
                let no_speech_prob = item["no_speech_prob"].as_f64().unwrap_or(0.0);
                Some(Segment {
                    text: text.to_string(),
                    no_speech_prob,
                })
            })
            .collect();
        if !segments.is_empty() {
            return Ok(Heard {
                segments,
                seconds: duration,
            });
        }
    }

    let Some(text) = answer["text"].as_str() else {
        return Err(Deaf::Failed(format!(
            "{provider_name} response had no text"
        )));
    };
    Ok(Heard::text(text, duration))
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
#[path = "openai_compat_tests.rs"]
mod tests;
