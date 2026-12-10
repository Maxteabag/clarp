//! Pure vocabulary, transcription judgment, and diagnostic audio-clip domain.
//!
//! Contains zero HTTP server, HTTP client, or async runtime dependencies so decision-model
//! resolution, circuit-breaker policy, prompt/response framing, settings validation, clip
//! framing & retention sweeps, and run indexing can be compiled and unit-tested in isolation.

pub mod audio;
pub mod judge;
pub mod runs;

pub use audio::{
    CLIP_MAX_AGE, CLIP_MAX_COUNT, ClipMeta, MAX_CLIP_META_BYTES, RETAIN_AUDIO_SETTING,
    clip_content_type, decode_clip_frame, encode_clip_frame, select_expired_clips, valid_trace_id,
};
pub use judge::{
    ANTHROPIC_MESSAGES_URL, ChatRequestSpec, DEFAULT_TIMEOUT_MS, GEMINI_BASE_URL,
    JUNK_SYSTEM_PROMPT, Judge, LABELS_SYSTEM_PROMPT, MAX_MODEL_LEN, MAX_TIMEOUT_MS, MIN_TIMEOUT_MS,
    OPENAI_CHAT_URL, Provider, ProviderAvailability, Resolved, SITES, SettingsSnapshot,
    TYPESAFE_URL, available_providers, build_chat_request, build_settings_response, build_status,
    clamp_timeout_ms, normalize_batch_response, normalize_model_override, normalize_provider,
    parse_chat_response, parse_json_text, parse_junk_probability, parse_timeout_setting,
    provider_endpoint, recommended_models, resolve_provider, strip_code_fences,
    validate_settings_patch,
};
pub use runs::{
    DEFAULT_RUNS_LIMIT, PAGE_SIZE, RECENT_SPOKEN_LIMIT, Run, SessionIndex, WORKSPACE_MAX_BRANCHES,
    WORKSPACE_MAX_PATHS, build_stream_run_audit, clamp_runs_limit, parse_git_branches,
    parse_git_paths, parse_git_subjects, remember_id, select_provider_model, summarize_pack_totals,
};

#[cfg(test)]
mod tests;
