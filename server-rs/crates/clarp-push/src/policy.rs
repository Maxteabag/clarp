//! Pure push delivery policies: read/ring deduplication, escalation checks,
//! badge wake coalescing/rate-limiting, and retry/backoff classification.

use std::collections::{HashMap, HashSet, VecDeque};

use crate::types::{Order, Read};

/// Sliding window for silent badge refresh budget (1 hour in ms).
pub const BADGE_WINDOW_MS: u64 = 3_600_000;
/// Minimum spacing between consecutive badge wakes (60s in ms).
pub const BADGE_SPACING_MS: u64 = 60_000;
/// Short coalescing window to merge rapid unread transitions (2s in ms).
pub const BADGE_COALESCE_MS: u64 = 2_000;
/// Maximum silent badge wakes permitted per sliding hour.
pub const BADGE_MAX_PER_HOUR: usize = 3;

/// Whether a decision held back for an active desk is still waiting to escalate:
/// status must remain `"pending"`, revision must match, and expiry (if any) must be in the future.
pub fn decision_still_waits(
    status: &str,
    revision: i64,
    expires_at: Option<i64>,
    asked_revision: i64,
    now_ms: i64,
) -> bool {
    status == "pending" && revision == asked_revision && expires_at.is_none_or(|at| at > now_ms)
}

/// Tracks which ring lifecycle events should be pushed.
/// A ring starting while calls are disabled is recorded in `withheld`, so subsequent
/// lifecycle events (`answered`, `declined`, `missed`, `cancelled`) are also suppressed
/// even if the switch is later turned on.
#[derive(Debug, Default, Clone)]
pub struct RingAlerts {
    withheld: HashSet<String>,
}

impl RingAlerts {
    pub fn pushed(&mut self, kind: &str, ring_id: &str, calls_on: bool) -> bool {
        if kind != "ring" {
            return !self.withheld.contains(ring_id);
        }
        if calls_on {
            self.withheld.remove(ring_id);
        } else {
            self.withheld.insert(ring_id.to_string());
        }
        calls_on
    }
}

/// Deduplicates chat read-clear pushes (by monotonic `Order` per session) and one-shot
/// decision-ended pushes (by `decision_id`).
#[derive(Debug, Default, Clone)]
pub struct Reads {
    ended: HashSet<String>,
    opened: HashMap<String, Order>,
}

impl Reads {
    /// Returns `true` if `read` advances the observed read boundary or is a new decision clear.
    pub fn due(&mut self, read: &Read) -> bool {
        if read.decision_id.is_empty() {
            let previous = self.opened.entry(read.session.clone()).or_default();
            if read.order <= *previous {
                return false;
            }
            *previous = read.order;
            true
        } else {
            self.ended.insert(read.decision_id.clone())
        }
    }

    /// Returns `true` if `session` was opened/read at or after `order`.
    pub fn opened_since(&self, session: &str, order: Order) -> bool {
        self.opened
            .get(session)
            .is_some_and(|opened| *opened >= order)
    }
}

/// Pure coalescing and sliding-window rate-limit calculator for silent badge wakes.
#[derive(Debug, Default, Clone)]
pub struct BadgeWakePolicy {
    sent_ms: VecDeque<u64>,
}

impl BadgeWakePolicy {
    /// Drops timestamps outside the 1-hour sliding window as of `now_ms`.
    pub fn prune(&mut self, now_ms: u64) {
        while self
            .sent_ms
            .front()
            .is_some_and(|&when| now_ms.saturating_sub(when) >= BADGE_WINDOW_MS)
        {
            self.sent_ms.pop_front();
        }
    }

    /// Computes the earliest monotonic timestamp (ms) when the next badge wake may fire.
    pub fn next_due_ms(&mut self, now_ms: u64) -> u64 {
        self.prune(now_ms);
        let mut due = now_ms.saturating_add(BADGE_COALESCE_MS);
        if let Some(&last) = self.sent_ms.back() {
            due = due.max(last.saturating_add(BADGE_SPACING_MS));
        }
        if self.sent_ms.len() >= BADGE_MAX_PER_HOUR
            && let Some(&first) = self.sent_ms.front()
        {
            due = due.max(first.saturating_add(BADGE_WINDOW_MS));
        }
        due
    }

    /// Records that a badge wake was dispatched at `now_ms`.
    pub fn record_sent(&mut self, now_ms: u64) {
        self.prune(now_ms);
        self.sent_ms.push_back(now_ms);
    }

    /// Number of wakes sent within the active sliding window.
    pub fn recent_count(&self) -> usize {
        self.sent_ms.len()
    }
}

/// APNs reasons indicating a device token is permanently invalid and should be disabled.
pub const APNS_DEAD_REASONS: &[&str] = &[
    "BadDeviceToken",
    "Unregistered",
    "DeviceTokenNotForTopic",
];

/// Classification of an outbound push HTTP response for token hygiene and retry decisions.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DeliveryClass {
    /// Accepted by push service (HTTP 200).
    Delivered,
    /// Token is permanently invalid (HTTP 410 or known dead APNs reason); disable it.
    DeadToken,
    /// Transient server/rate-limit failure (429 / 5xx); eligible for backoff retry.
    Retryable,
    /// Non-retryable client/payload refusal (4xx other than 410/429).
    PermanentRefusal,
}

/// Classifies an APNs HTTP status and optional reason string.
pub fn classify_apns_status(status: u16, reason: &str) -> DeliveryClass {
    if status == 200 {
        return DeliveryClass::Delivered;
    }
    if status == 410 || APNS_DEAD_REASONS.contains(&reason) {
        return DeliveryClass::DeadToken;
    }
    if status == 429 || status >= 500 {
        return DeliveryClass::Retryable;
    }
    DeliveryClass::PermanentRefusal
}

/// Bounded exponential retry backoff in milliseconds: `1_000 * 2^min(attempt, 5)` (1s..32s).
pub fn retry_backoff_ms(attempt: u32) -> u64 {
    1_000u64 << attempt.min(5)
}
