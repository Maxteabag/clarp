//! Goals feature hub event classification, bookkeeping job/wake identifiers, and cursor bounds.

/// Exact hub event types owned by the Goals feature.
pub const GOAL_EVENT_EXACT: &[&str] = &["goal-updated", "task-plan-updated"];

/// Hub event prefixes owned by the Goals feature.
pub const GOAL_EVENT_PREFIXES: &[&str] = &["goal-", "goal_"];

/// Prefix for visible background jobs owned by bookkeeping listeners.
pub const BOOKKEEPING_JOB_PREFIX: &str = "bookkeeping-";

/// Heartbeat interval (in milliseconds) for active bookkeeping listener jobs.
pub const LISTENER_HEARTBEAT_INTERVAL_MS: i64 = 60_000;

/// Maximum events read in a single keeper ledger page ask.
pub const KEEPER_EVENTS_PAGE_LIMIT: usize = 500;

/// Builds the background job ID for a bookkeeping delegation listener.
pub fn bookkeeping_job_id(delegation_id: &str) -> String {
    format!("{BOOKKEEPING_JOB_PREFIX}{delegation_id}")
}

/// Builds the client message ID prefix for bookkeeping listener wakes.
pub fn bookkeeping_wake_prefix(delegation_id: &str) -> String {
    format!("{BOOKKEEPING_JOB_PREFIX}{delegation_id}-")
}

/// Checks whether a background job ID matches a bookkeeping listener for `delegation_id`.
pub fn is_bookkeeping_job_for(job_id: &str, delegation_id: &str) -> bool {
    job_id
        .strip_prefix(BOOKKEEPING_JOB_PREFIX)
        .is_some_and(|rest| rest == delegation_id)
}

/// Returns whether a listener job heartbeat should be emitted at `now_ms`.
pub fn listener_heartbeat_due(now_ms: i64, last_heartbeat_or_start_ms: i64) -> bool {
    now_ms.saturating_sub(last_heartbeat_or_start_ms) >= LISTENER_HEARTBEAT_INTERVAL_MS
}

/// Clamps a keeper's requested `after` event cursor into `[0, next_event_id - 1]`.
pub fn clamp_keeper_event_cursor(after: i64, next_event_id: i64) -> i64 {
    after.clamp(0, next_event_id.saturating_sub(1))
}
