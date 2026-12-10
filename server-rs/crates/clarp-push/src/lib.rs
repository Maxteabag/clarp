//! Pure push notification domain logic: payload framing metadata, badge/collapse-key/priority
//! rules, device token validation, monotonic observation ordering, read & ring deduplication,
//! badge wake coalescing, and delivery retry/backoff policies.
//!
//! Zero `clarp-host`, `axum`, or `tokio` dependencies so push domain tests compile and
//! run in milliseconds.

pub mod framing;
pub mod policy;
pub mod types;

pub use framing::{
    bound_answered_loc_key, display_name, failed_extra_fields, frame_meta,
    is_live_ring_eligible_row, preview_for_agent, token_preview, validate_device_token,
};
pub use policy::{
    BADGE_COALESCE_MS, BADGE_MAX_PER_HOUR, BADGE_SPACING_MS, BADGE_WINDOW_MS, BadgeWakePolicy,
    DeliveryClass, Reads, RingAlerts, classify_apns_status, decision_still_waits,
    retry_backoff_ms,
};
pub use types::{
    BADGE_SYNC_COLLAPSE_ID, Counted, ESCALATE_AFTER, FAILED_CATEGORY, FrameMeta, Order,
    PushPriority, PushType, REPLY_CATEGORY, Rang, Read, WITHHELD_FAILURE,
};

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests;
