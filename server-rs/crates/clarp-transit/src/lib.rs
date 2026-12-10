//! Pure agent backend transit domain: transit manifest/book state machine, carry-budget sizing
//! and summary truncation, target backend validation/availability projection, and wire types.
//!
//! Carries zero `clarp-host`, `axum`, or `tokio` dependencies so transit rules compile and test
//! in isolation.

pub mod availability;
pub mod budget;
pub mod manifest;

pub use availability::{
    ProviderProbe, backend_shown, backend_unavailable_body, judge_provider_row, model_shown,
    version_in,
};
pub use budget::{
    CARRY_RATIO_DEN, CARRY_RATIO_NUM, CodexWindowConfig, SIGNS_PER_TOKEN, budget_of_tokens,
    codex_context_window, done_row, effective_carry_budget, fail_row, plain_reason,
    same_backend_done_row, same_store_done_row, truncate_summary_markdown,
};
pub use manifest::{
    CarriedWire, Changed, KEPT, Refused, RunningTransitView, TARGETS, TransitBook, TransitRecord,
    bound_provider_conflict_message, initial_phase, is_supported_target, is_terminal_phase,
    matches_query_session, optional_text_field,
};

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests;
