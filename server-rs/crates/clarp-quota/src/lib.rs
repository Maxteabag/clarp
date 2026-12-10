//! Pure quota domain logic: window normalization, seat/pool failover verdicts,
//! reset-time/cooldown backoff, held provider-limit release policies, rollout record
//! parsing, and pure wire types.
//!
//! Zero `clarp-host`, `axum`, or `tokio` dependencies so quota policy tests compile and
//! run in milliseconds.

pub mod policy;
pub mod rollout;
pub mod types;

pub use policy::{
    HeldLimits, ReadBackoff, VerificationCache, earliest_reset_wake, next_look_delay,
    normalize_used_up, pool_cancels, pool_judgment_expiry, round_to_minute, should_wake_sooner,
    shown_reset_for_pool, shown_signature,
};
pub use rollout::{
    claude_oauth_marker, completed_at, extract_chatgpt_tokens, parse_rollout_record, taken,
};
pub use types::{
    CLAUDE, CODEX, Ending, Held, LOOKED_EVERY, LoginAccount, LoginProof, Looked, POOL_NOT_KNOWN,
    POOL_TAKES_IT, READ_ASKED_EVERY_MS, SAID_BY_CLAUDE, SEEN_IN, SeatFailover, TAIL, Told, UsedUp,
    VERIFICATION_MS, VerdictPair, Verification,
};

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests;
