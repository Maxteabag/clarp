//! Pure heard/ambient speech transcription domain: settings validation, engine/local-only
//! filter & routing policies, transcript & timeline framing, and pure wire types.
//!
//! Carries zero `clarp-host`, `axum`, or `tokio` dependencies so transcription domain rules
//! compile and test in isolation.

pub mod catalog;
pub mod discovery;
pub mod framing;
pub mod routing;
pub mod settings;

pub use catalog::{
    IntegrationProtocol, Platform, ServiceCategory, SttServiceSpec, TOP_25_STT_SERVICES,
    find_service, openai_compatible_services, services_by_category,
};
pub use discovery::{
    DiscoveredProvider, DiscoveryReport, ProbeSignal, ReadinessTier, RecommendedProvider,
    SignalKind, rank_discovered_providers,
};

pub use framing::{
    AudioSizeError, ContentLengthOutcome, KeptJobError, build_capabilities_wire,
    build_corrupt_timeline_payload, build_kept_job_record, build_providers_status_wire,
    build_retry_timeline_payload, build_transcript_timeline_payload, build_vocab_budgets_wire,
    effective_model_label, extract_utterance_id, format_duration_ms, match_kept_job_record,
    normalize_content_type, parse_client_ts, parse_content_length, told_map,
};
pub use routing::{
    CARTESIA_INK_2, CARTESIA_INK_WHISPER, CHIRP, CLOUD_EARS_OFF, DEFAULT_WORD,
    GEMINI_TRANSCRIBE, GEMINI_TRANSCRIBE_LIVE, GEMINI_TRANSCRIBE_SMART, NAMED_CHAT, NOVA, SCRIBE,
    build_agent_hearing_entry, build_heard_as_view, filter_local_only_order,
    is_gemini_transcribe_model, is_own_engine_alias, is_unknown_setting_engine,
};
pub use settings::{
    DEFAULT_LONG_FORM_THRESHOLD_SEC, ENGINE_KEY, LIVE_STREAMING_KEY, LIVE_STREAMING_PATH,
    LONG_FORM_MAX_SEC, LONG_FORM_MIN_SEC, LONG_FORM_MODEL_KEY, LONG_FORM_THRESHOLD_KEY,
    RETAIN_AUDIO_KEY, STREAM_PATH, TURN_TAKING_KEY, clamp_long_form_threshold,
    parse_settings_body, resolve_default_engine, resolve_live_streaming, resolve_turn_taking,
    turn_taking_options_wire, validate_engine_choice, validate_live_streaming,
    validate_long_form_model, validate_long_form_threshold, validate_provider_turn_taking,
    validate_retain_audio, validate_turn_taking,
};

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod discovery_tests;

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests;
