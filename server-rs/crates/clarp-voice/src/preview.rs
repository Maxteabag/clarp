//! Voice audition preview prompt formatting, cache filename/ETag derivation, and fallback rules.

use crate::profile::CLOUD_SPEECH_OFF_MESSAGE;

/// Default audition sentence for legacy `/preview` requests without explicit text.
pub const LEGACY_PREVIEW_DEFAULT_TEXT: &str = "Hi there, this is what I sound like.";

/// Character cap for legacy `/preview` text input.
pub const LEGACY_PREVIEW_MAX_CHARS: usize = 200;

/// Character cap for Cartesia voice display names embedded in audition prompts.
pub const CARTESIA_PREVIEW_NAME_MAX_CHARS: usize = 80;

/// Fallback display name when a Cartesia catalogue entry omits a voice name.
pub const CARTESIA_PREVIEW_FALLBACK_NAME: &str = "this voice";

/// Error codes that must never trigger a fallback voice engine during previews.
pub const NON_FALLBACK_PREVIEW_ERRORS: [&str; 3] = [
    "voice_unavailable",
    "google_id_collision",
    "google_id_unverifiable",
];

/// Returns whether a failed primary preview synthesis may fall back to the configured fallback engine.
pub fn should_try_preview_fallback(error_code: &str) -> bool {
    !NON_FALLBACK_PREVIEW_ERRORS.contains(&error_code)
}

/// Returns whether a legacy preview error maps to HTTP 409 Conflict instead of 500.
pub fn legacy_preview_error_is_conflict(error: &str) -> bool {
    matches!(error, "google_id_collision" | "google_id_unverifiable")
        || error == CLOUD_SPEECH_OFF_MESSAGE
}

/// Formats the canonical audition prompt for a voice preview.
pub fn preview_prompt(voice_name: &str) -> String {
    format!("Hello, I'm {voice_name}. This is how I'll sound in Clarp.")
}

/// Sanitizes and bounds a raw Cartesia voice name for audition prompt generation.
pub fn cartesia_preview_display_name(raw_name: Option<&str>) -> String {
    raw_name
        .filter(|s| !s.is_empty())
        .unwrap_or(CARTESIA_PREVIEW_FALLBACK_NAME)
        .chars()
        .take(CARTESIA_PREVIEW_NAME_MAX_CHARS)
        .collect()
}

/// Builds the canonical hash preimage for `/voice-preview` cache keys.
pub fn catalogue_preview_hash_input(provider: &str, voice: &str, text: &str) -> String {
    format!("v3\0{provider}\0{voice}\0\0{text}")
}

/// Builds the canonical hash preimage for `/cartesia-voice-preview` cache keys.
pub fn cartesia_preview_hash_input(id: &str, name: &str, model: &str, prompt: &str) -> String {
    format!("v1\0{id}\0{name}\0{model}\0{prompt}")
}

/// Derives the preview cache filename under `<data>/voice-previews`.
pub fn preview_cache_filename(
    key: &str,
    is_narration: bool,
    provider: &str,
    cartesia_lang: Option<&str>,
) -> String {
    let prefix = if is_narration { "narration-" } else { "" };
    match cartesia_lang.filter(|_| provider == "cartesia") {
        Some(code) => format!("{prefix}{key}-{code}.mp3"),
        None => format!("{prefix}{key}.mp3"),
    }
}

/// Derives the preview response ETag value (unquoted).
pub fn preview_etag(key: &str, provider: &str, cartesia_lang: Option<&str>) -> String {
    match cartesia_lang.filter(|_| provider == "cartesia") {
        Some(code) => format!("{key}-{code}"),
        None => key.to_owned(),
    }
}

/// Computes the stripe-lock bucket index for concurrent preview cache population.
pub fn preview_lock_bucket(key: &str, buckets: usize) -> usize {
    if buckets == 0 {
        return 0;
    }
    key.bytes().next().unwrap_or_default() as usize % buckets
}
