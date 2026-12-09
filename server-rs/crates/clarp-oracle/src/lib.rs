//! Standalone Oracle domain crate: pure configuration, voice-provider selection & projection,
//! context/roster privacy policies, session query contracts, and the ElevenLabs Realtime
//! state machine.
//!
//! Zero dependency on `clarp-host`, `axum`, or `tokio`.

pub mod config;
pub mod context;
pub mod elevenlabs;
pub mod session;
pub mod voice;

#[cfg(test)]
mod tests;

pub use config::{
    DEFAULT_PRIMARY_BACKEND, FIRST_KIND, PrimaryConfig, PrimaryUpdateError, StatusContractInput,
    build_status_payload, primary_payload, resolve_primary_config, validate_primary_update,
};
pub use context::{
    KEPT_OFF_THE_CLOUD, ROUTER_RECENT_MESSAGES, ROUTER_ROSTER_MOST, ROUTER_SNIPPET_SIGNS,
    ROUTER_TAIL_ROWS, SAID_NOTHING, TalkMessage, VOICE_ROSTER_MOST, build_router_roster_payload,
    compare_roster_rank, extract_delegation_failure_reason, format_router_recent_messages,
    is_top_level_user_agent, parse_delegation_list_query, redact_cloud_speech,
    shown_contact_session, shown_handed_session,
};
pub use elevenlabs::{ElevenEffect, ElevenHook, ElevenSession, eleven_tools_schema};
pub use session::{
    CallIdentityQuery, CallOptionsQuery, CallQuerySpec, FULL_HANDOFF_ONLY,
    parse_call_identity_query, parse_call_options_query, parse_call_query,
    resolve_handoff_principal,
};
pub use voice::{
    ELEVEN_API_BASE, ELEVEN_REALTIME_ROUTE, ElevenRealtimeUrls,
    build_elevenlabs_client_secret_body, derive_elevenlabs_urls, encode_query_secret,
    normalize_transcription_language, project_voice_picker,
};
