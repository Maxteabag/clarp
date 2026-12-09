//! Standalone Janitors domain crate: pure config/policy/schedule/run-state types, validation,
//! book-table diffing, and CLI payload builders.
//!
//! Zero dependency on `clarp-host`, `axum`, or `tokio`.

pub mod book_diff;
pub mod cli;
pub mod config;
pub mod policy;
pub mod run_state;
pub mod schedule;

#[cfg(test)]
mod tests;

pub use book_diff::{
    ALL_KEY, BOOK_KIND, BOOK_TABLES, BookGone, BookRow, diff_book_values, has_legacy_whole_tables,
};
pub use cli::{
    CreateBodyInput, CreateBodyPlan, build_attach_body, build_configuration_body,
    build_create_body, build_dry_run_envelope, build_review_body, format_http_error,
    percent_encode, parse_uuid, validate_review_label,
};
pub use config::{
    CONFIGURE_FIELDS, CREATE_FIELDS, FROM_A_JANITOR, OWN_TOOL, builtin_attachment_seeds,
    builtin_default_options, builtin_execution_candidates, builtin_session_name, can_change_tool,
    expand_home_prefix, extract_session_key, is_backend_change_requested, normalize_scope,
    parse_decimal_int, parse_json_object, parse_revision, parse_revision_with, pick_fields,
    resolve_builtin_backend,
};
pub use policy::{frozen_managed_model, policy_mentions_provider};
pub use run_state::{RunEndDecision, TurnOutcomeSummary, classify_turn_end, find_cut_off_runs};
pub use schedule::{
    DEFAULT_INTERVAL_SECS, FAST_CADENCE_THRESHOLD_MS, IDLE_CAP_MS, LABEL_AUDITOR_CAP_MS,
    MIN_SLEEP_MS, PREVIEW_COUNT_MAX, PREVIEW_COUNT_MIN, RUNS_LIMIT_MAX, RUNS_LIMIT_MIN,
    RunRouteTarget, RunnerScheduleSnapshot, VersionedTrigger, clamp_preview_count,
    clamp_runs_limit, compute_runner_wait_ms, parse_run_route, parse_versioned_trigger,
};
