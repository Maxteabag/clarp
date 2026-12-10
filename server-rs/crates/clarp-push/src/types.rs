//! Pure push wire types, delivery counts, monotonic observation ordering, and constants.

use std::time::Duration;

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

/// Notification category for agent replies.
pub const REPLY_CATEGORY: &str = "agent-turn";
/// Notification category for failed turns.
pub const FAILED_CATEGORY: &str = "turn-failed";
/// Localization key used for a bound agent's failed turn banner.
pub const WITHHELD_FAILURE: &str = "notify.body.failed_withheld";
/// Collapse identifier for silent badge refresh pushes.
pub const BADGE_SYNC_COLLAPSE_ID: &str = "badge-sync";

/// Wait duration before a desk-suppressed decision escalates to mobile pushes.
pub const ESCALATE_AFTER: Duration = Duration::from_secs(180);

/// APNs / FCM push priority wire level.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum PushPriority {
    /// Background / silent push (`"5"`).
    Background,
    /// Immediate user-facing alert or VoIP ring (`"10"`).
    Alert,
}

impl PushPriority {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Background => "5",
            Self::Alert => "10",
        }
    }
}

/// APNs push type header value.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum PushType {
    Background,
    Alert,
    Voip,
}

impl PushType {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Background => "background",
            Self::Alert => "alert",
            Self::Voip => "voip",
        }
    }
}

/// Framing metadata attached to an outbound push request.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FrameMeta {
    pub push_type: PushType,
    pub priority: PushPriority,
    pub collapse_id: String,
}

/// Delivery counts for a single push dispatch.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Counted {
    pub enabled: bool,
    pub sent: u32,
    pub failed: u32,
    pub disabled: u32,
}

impl Counted {
    /// Serializes counts in the canonical Host wire shape.
    pub fn told(&self) -> Value {
        json!({
            "enabled": self.enabled,
            "sent": self.sent,
            "failed": self.failed,
            "disabled": self.disabled,
        })
    }

    /// Merges another transport's counts (e.g. FCM onto APNs) into `self`.
    pub fn merge(&mut self, other: Self) {
        self.enabled |= other.enabled;
        self.sent += other.sent;
        self.failed += other.failed;
        self.disabled += other.disabled;
    }
}

/// Aggregated push result for a ring lifecycle change (VoIP calls + fallback alert).
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Rang {
    pub calls: Option<Value>,
    pub alert: Option<Counted>,
}

impl Rang {
    /// Serializes delivery summary in the canonical Host wire shape.
    pub fn told(&self) -> Value {
        let mut delivery = json!({});
        if let Some(calls) = &self.calls {
            delivery["voip"] = calls.clone();
        }
        if let (Some(alert), Some(delivery)) = (&self.alert, delivery.as_object_mut())
            && let Value::Object(counted) = alert.told()
        {
            delivery.extend(counted);
        }
        delivery
    }
}

/// Monotonic Host observation order `(at_ms, seq)`. Only compare wire values within one
/// Host generation (`order_epoch`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub struct Order {
    pub at_ms: i64,
    pub seq: u64,
}

impl Order {
    /// Initial sentinel before any observation has been stamped.
    pub const INITIAL: Self = Self {
        at_ms: i64::MIN,
        seq: 0,
    };

    /// Creates an explicit observation order stamp.
    pub const fn new(at_ms: i64, seq: u64) -> Self {
        Self { at_ms, seq }
    }

    /// Advances `self` monotonically against a newly sampled clock timestamp.
    pub fn advance(&mut self, sample_ms: i64) -> Self {
        let next = Self {
            at_ms: self.at_ms.max(sample_ms),
            seq: self.seq + 1,
        };
        *self = next;
        next
    }

    /// Stamps `order_epoch` and either event (`event_at_ms`/`event_seq`) or read-boundary
    /// (`read_through_ms`/`read_through_seq`) fields onto `v`. No-op when `seq == 0`.
    pub fn stamp_into(self, epoch: &str, v: &mut Value, read_boundary: bool) {
        if self.seq == 0 {
            return;
        }
        v["order_epoch"] = json!(epoch);
        v[if read_boundary {
            "read_through_ms"
        } else {
            "event_at_ms"
        }] = self.at_ms.into();
        v[if read_boundary {
            "read_through_seq"
        } else {
            "event_seq"
        }] = self.seq.into();
    }

    /// Stamps event ordering metadata onto `v`.
    pub fn stamp_event(self, epoch: &str, v: &mut Value) {
        self.stamp_into(epoch, v, false);
    }

    /// Stamps read-boundary ordering metadata onto `v`.
    pub fn stamp_boundary(self, epoch: &str, v: &mut Value) {
        self.stamp_into(epoch, v, true);
    }
}

/// Silent read-clear job representing a chat read or a resolved/dismissed decision.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Read {
    pub order: Order,
    pub session: String,
    /// Non-empty when clearing a single decision; empty when clearing the whole chat.
    pub decision_id: String,
}
