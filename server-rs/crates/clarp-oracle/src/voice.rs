//! Pure Oracle voice-provider projection, transcription language normalization, and
//! upstream realtime request/URL builders.

use serde_json::{Value, json};

use crate::elevenlabs::eleven_tools_schema;

/// Default ElevenLabs API base URL.
pub const ELEVEN_API_BASE: &str = "https://api.elevenlabs.io";

/// ElevenLabs Realtime ConvAI route path.
pub const ELEVEN_REALTIME_ROUTE: &str = "/v1/convai/realtime";

/// Projects a `/oracle/voice-provider` response for either modern (`provider_models=1`) or
/// legacy two-provider pickers.
///
/// Earlier pickers render any effective provider other than Gemini as OpenAI. Keep the actual
/// provider and hide their two-provider control when it cannot represent the current choice.
pub fn project_voice_picker(provider_models: Option<&str>, mut choice: Value) -> Value {
    if provider_models == Some("1") {
        return choice;
    }
    if choice["provider"] == "elevenlabs" {
        choice["available"] = json!(["elevenlabs"]);
    } else if let Some(available) = choice["available"].as_array_mut() {
        available.retain(|provider| provider.as_str() != Some("elevenlabs"));
    }
    if let Some(fields) = choice.as_object_mut() {
        fields.remove("elevenlabs");
    }
    choice
}

/// Normalizes a BCP-47/ISO-639 transcription language hint into a 2–3 letter lowercase code
/// (mapping Norwegian Bokmål `nb` and Nynorsk `nn` to `no`).
pub fn normalize_transcription_language(code: &str) -> Option<String> {
    let normalized = code
        .trim()
        .split(['-', '_'])
        .next()
        .unwrap_or("")
        .to_ascii_lowercase();
    let normalized = match normalized.as_str() {
        "nb" | "nn" => "no".to_string(),
        _ => normalized,
    };
    ((2..=3).contains(&normalized.len()) && normalized.bytes().all(|b| b.is_ascii_lowercase()))
        .then_some(normalized)
}

/// Percent-encodes every byte of an upstream API key for inclusion in a WebSocket query string.
pub fn encode_query_secret(secret: &str) -> String {
    secret.bytes().map(|b| format!("%{b:02X}")).collect()
}

/// Derived HTTP client-secret mint URL and WebSocket realtime URL for ElevenLabs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ElevenRealtimeUrls {
    pub mint_url: String,
    pub socket_url: String,
}

/// Derives the ElevenLabs Realtime mint and WebSocket URLs from an optional custom base URL.
/// Returns `None` if `base` does not start with `http`.
pub fn derive_elevenlabs_urls(base: &str) -> Option<ElevenRealtimeUrls> {
    let effective = if base.is_empty() {
        ELEVEN_API_BASE
    } else {
        base
    };
    let rest = effective.strip_prefix("http")?;
    Some(ElevenRealtimeUrls {
        mint_url: format!("{effective}{ELEVEN_REALTIME_ROUTE}/client_secrets"),
        socket_url: format!("ws{rest}{ELEVEN_REALTIME_ROUTE}"),
    })
}

/// Builds the JSON payload posted to ElevenLabs `/v1/convai/realtime/client_secrets`.
pub fn build_elevenlabs_client_secret_body(
    model: &str,
    voice: &str,
    direct: bool,
    transcription_language: Option<&str>,
) -> Value {
    let transcription = match transcription_language {
        Some(lang) if !lang.is_empty() => json!({"language": lang}),
        _ => json!({}),
    };
    json!({
        "session": {
            "type": "realtime",
            "model": model,
            "output_modalities": ["audio"],
            "tools": eleven_tools_schema(direct),
            "tool_choice": if direct { "none" } else { "auto" },
            "audio": {
                "input": {
                    "format": {"type": "audio/pcm", "rate": 24000},
                    "transcription": transcription,
                    "turn_detection": {
                        "type": "semantic_vad",
                        "eagerness": "medium",
                        "create_response": true,
                        "interrupt_response": false,
                    },
                },
                "output": {"format": {"type": "audio/pcm"}, "voice": voice},
            },
            "max_duration_seconds": 7200,
        },
        "expires_after": {"anchor": "created_at", "seconds": 120},
    })
}
