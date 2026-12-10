//! Speech engine routing, cloud-speech filtering, and per-agent hearing settings policies.

use serde_json::{Map, Value, json};

/// Built-in cloud engine identifiers recognized by the Host.
pub const SCRIBE: &str = "elevenlabs:scribe_v2";
pub const NOVA: &str = "deepgram:nova-3";
pub const CHIRP: &str = "google:chirp_3";
pub const GEMINI_TRANSCRIBE: &str = "google:gemini-transcribe-1";
pub const GEMINI_TRANSCRIBE_SMART: &str = "google:gemini-transcribe-1-smart";
pub const GEMINI_TRANSCRIBE_LIVE: &str = "google:gemini-transcribe-live-1";
pub const CARTESIA_INK_2: &str = "cartesia:ink-2";
pub const CARTESIA_INK_WHISPER: &str = "cartesia:ink-whisper";

/// Returns `true` when `model` is one of the Gemini Transcribe 1 batch engine IDs.
pub fn is_gemini_transcribe_model(model: &str) -> bool {
    matches!(model, GEMINI_TRANSCRIBE | GEMINI_TRANSCRIBE_SMART)
}

/// Request header naming the target chat session for a recording.
pub const NAMED_CHAT: &str = "x-transcription-session";

/// CLI keyword that clears an agent's own transcription override back to Host defaults.
pub const DEFAULT_WORD: &str = "default";

/// Refusal message returned when a local-only agent (`cloud_speech` off) has no local engine.
pub const CLOUD_EARS_OFF: &str = "This agent's conversation stays off cloud speech, and \
    this Host has no speech engine of its own to hear it. Type the message instead.";

/// Returns `true` when `model` resolves to the Host's own local transcription engine.
pub fn is_own_engine_alias(model: &str, own_id: Option<&str>) -> bool {
    matches!(model, "" | "local" | "server-default") || own_id == Some(model)
}

/// Returns `true` when a settings engine identifier is rejected as unknown:
/// a known cloud model is always accepted, and a custom `provider:model` local entry is accepted,
/// while an unrecognized cloud prefix or bare non-colon identifier is rejected.
pub fn is_unknown_setting_engine(
    engine: &str,
    is_known_cloud_model: bool,
    is_cloud_prefix: bool,
) -> bool {
    !is_known_cloud_model && (is_cloud_prefix || !engine.contains(':'))
}

/// Filters an ordered engine attempt list for an agent whose `cloud_speech` is disabled.
/// Removes all cloud engines and returns `Err(CLOUD_EARS_OFF)` when no local engine remains.
pub fn filter_local_only_order<S: AsRef<str>>(
    order: &mut Vec<S>,
    has_own_engine: bool,
    is_cloud: impl Fn(&str) -> bool,
) -> Result<(), &'static str> {
    order.retain(|model| !is_cloud(model.as_ref()));
    if order.is_empty() || !has_own_engine {
        return Err(CLOUD_EARS_OFF);
    }
    Ok(())
}

/// Builds the JSON patch entry for `clarp-admin transcription agent` setting or clearing
/// (`default`) an agent's per-session override (and unique persona key when clearing).
pub fn build_agent_hearing_entry(
    session: &str,
    persona: &str,
    persona_is_shared: bool,
    said: &str,
) -> Value {
    let mut one = Map::new();
    if said != DEFAULT_WORD {
        one.insert(session.to_string(), json!(said));
        return Value::Object(one);
    }
    one.insert(session.to_string(), Value::Null);
    let lower = persona.trim().to_lowercase();
    if !lower.is_empty() && !persona_is_shared {
        one.insert(lower, Value::Null);
    }
    Value::Object(one)
}

/// Builds the JSON status view printed by `clarp-admin transcription agent`.
pub fn build_heard_as_view(
    session: &str,
    agent_id: &str,
    own_language: Option<&str>,
    own_engines: Option<Vec<String>>,
    host_language: &str,
    host_engine: &str,
) -> Value {
    let language = own_language.unwrap_or(host_language);
    let has_own_engines = own_engines.is_some();
    json!({
        "session": session,
        "agent_id": agent_id,
        "language": language,
        "own_language": own_language.is_some(),
        "engines": own_engines.unwrap_or_default(),
        "own_engines": has_own_engines,
        "host_language": host_language,
        "host_engine": host_engine,
    })
}
