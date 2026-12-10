//! Voice catalogue metadata, provider key lookup, Cartesia voice projection, and env-key bitmasking.

use std::collections::BTreeMap;
use std::fmt::Write as _;

use serde_json::{Value, json};

/// Canonical built-in TTS provider identifiers supported by the Host.
pub const BUILT_PROVIDERS: [&str; 5] = ["cartesia", "gemini", "deepgram", "elevenlabs", "google"];

/// Directory settings keys that override `[speech]` fields from `config.toml`.
pub const SPEECH_SETTING_OVERRIDE_KEYS: [&str; 3] = [
    "speech.provider",
    "speech.fallback",
    "speech.local_voice",
];

/// Environment variable names that can supply speech/LLM provider API keys.
pub const SPEECH_ENV_KEY_VARS: [&str; 8] = [
    "TYPESAFE_API_KEY",
    "ELEVEN_API_KEY",
    "CARTESIA_API_KEY",
    "DEEPGRAM_API_KEY",
    "OPENAI_API_KEY",
    "ANTHROPIC_API_KEY",
    "GEMINI_API_KEY",
    "GOOGLE_VERTEX_API_KEY",
];

/// Returns whether `provider` is one of the Host's built-in speech engines.
pub fn is_built_provider(provider: &str) -> bool {
    BUILT_PROVIDERS.contains(&provider)
}

/// Maps a provider identifier to the key name looked up in the owner's key store.
pub fn key_name_for_provider(provider: &str, gemini_vertex: bool) -> &'static str {
    match provider {
        "cartesia" => "cartesia",
        "deepgram" => "deepgram",
        "elevenlabs" => "elevenlabs",
        "gemini" if gemini_vertex => "vertex",
        "gemini" => "gemini",
        _ => "",
    }
}

/// Computes the 8-bit presence mask over [`SPEECH_ENV_KEY_VARS`] using the supplied lookup.
pub fn env_keys_mask_from(has_var: impl Fn(&str) -> bool) -> u8 {
    let mut mask = 0u8;
    for (bit, name) in SPEECH_ENV_KEY_VARS.iter().enumerate() {
        if has_var(name) {
            mask |= 1u8 << bit;
        }
    }
    mask
}

/// Resolves the Cartesia voice-list endpoint URL from a configured synthesis stand-in or default.
pub fn cartesia_list_endpoint(configured_endpoint: &str, default_voices_url: &str) -> String {
    match configured_endpoint {
        "" => default_voices_url.to_string(),
        stand_in => stand_in.replace("/tts/bytes", "/voices"),
    }
}

/// Indexes Cartesia voice `(id -> name)` entries from raw Cartesia catalogue JSON rows.
pub fn extract_cartesia_names(voices: &[Value]) -> BTreeMap<String, String> {
    voices
        .iter()
        .filter_map(|voice| {
            let id = voice["id"].as_str().filter(|s| !s.is_empty())?;
            let name = voice["name"].as_str()?;
            Some((id.to_string(), name.to_string()))
        })
        .collect()
}

/// Applies Host-side availability constraints to a voice catalogue payload:
/// - marks Google unavailable with its refusal code when refused,
/// - marks non-built-in providers unavailable,
/// - recomputes `voice_available` from selected/fallback built-in availability.
pub fn project_host_catalog(
    mut catalogue: Value,
    built_providers: &[&str],
    google_refusal: Option<&str>,
) -> Value {
    let mut speaks = false;
    for row in catalogue["providers"].as_array_mut().into_iter().flatten() {
        let is_google = row["id"].as_str() == Some("google");
        let is_built = row["id"].as_str().is_some_and(|id| built_providers.contains(&id));
        if is_google
            && let Some(code) = google_refusal
        {
            row["error"] = json!(code);
            row["available"] = json!(false);
        }
        if !is_built {
            row["available"] = json!(false);
        }
        speaks |= row["available"] == true && (row["selected"] == true || row["fallback"] == true);
    }
    catalogue["voice_available"] = json!(speaks);
    catalogue
}

/// Applies Host-side availability constraints to a `/tts/providers` status payload.
pub fn project_engines_status(
    mut told: Value,
    built_providers: &[&str],
    google_refusal: Option<&str>,
) -> Value {
    for row in told["providers"].as_array_mut().into_iter().flatten() {
        let id = row["id"].as_str().unwrap_or("");
        if id == "google"
            && let Some(code) = google_refusal
        {
            row["error"] = json!(code);
            row["available"] = json!(false);
        } else if id != "none" && !built_providers.contains(&id) {
            row["available"] = json!(false);
        }
    }
    told
}

/// Percent-encodes a voice ID for query-parameter embedding in `/cartesia-voice-preview?id=...`.
pub fn percent_encode_query_id(id: &str) -> String {
    let mut quoted = String::with_capacity(id.len());
    for byte in id.bytes() {
        if byte.is_ascii_alphanumeric() || b"-_.~/".contains(&byte) {
            quoted.push(byte.into());
        } else {
            let _ = write!(quoted, "%{byte:02X}");
        }
    }
    quoted
}

/// Projects one raw Cartesia catalogue voice row into the `/cartesia-voices` client shape.
pub fn build_cartesia_voice_row(raw: &Value, taken_by: Option<&str>) -> Option<Value> {
    let id = raw["id"].as_str().filter(|s| !s.is_empty())?;
    let mut row = json!({
        "id": id,
        "name": raw["name"].as_str().filter(|s| !s.is_empty()).unwrap_or(id),
        "taken_by": taken_by,
        "selection_value": json!({"cartesia": id}).to_string()
    });
    let quoted = percent_encode_query_id(id);
    row["preview_url"] = json!(format!("/cartesia-voice-preview?id={quoted}"));
    for key in ["tagline", "description", "gender", "language", "country"] {
        row[key] = json!(raw[key].as_str().unwrap_or(""));
    }
    Some(row)
}
