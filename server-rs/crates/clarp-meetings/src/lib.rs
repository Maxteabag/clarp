//! Pure Meetings & group-call domain without HTTP, Axum, Tokio, or Host runtime dependencies.
//!
//! Owns meeting participant roster resolution, floor/turn handoff state transitions,
//! bounded meeting history and staleness policies, request validation, and event
//! classification.

pub mod floor;
pub mod history;
pub mod roster;
pub mod validation;

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests;

/// `FEATURES` entries owned by the Meetings module (empty while routes remain core).
pub const CAPABILITIES: &[&str] = &[];

/// Hub event prefixes owned by the Meetings feature.
pub const EVENT_PREFIXES: &[&str] = &["meeting-", "meetings-", "meeting_"];

/// Returns whether a hub event type string belongs to the Meetings domain.
pub fn is_meeting_event_type(event_type: &str) -> bool {
    EVENT_PREFIXES
        .iter()
        .any(|prefix| event_type.starts_with(prefix))
}
