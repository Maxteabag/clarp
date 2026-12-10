//! Pure call & ring state machine, availability evaluation, wait tracking, and recents policies.

use std::collections::{HashMap, VecDeque};

use serde::{Deserialize, Serialize};

/// How long a waiting ring tool handle is retained before automatic eviction (5 minutes).
pub const WAIT_KEPT_MS: i64 = 5 * 60 * 1000;

/// Polling cadence while `clarp-admin call ring --wait` waits for ring resolution.
pub const RING_ASKED_EVERY_MS: u64 = 2_000;

/// Maximum time `clarp-admin call ring --wait` waits before returning current state.
pub const RING_WAITED_MS: i64 = 90_000;

/// Maximum number of ended recent calls kept per device by default.
pub const DEFAULT_RECENTS_LIMIT: usize = 20;

/// Lifecycle state of an incoming agent ring.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RingState {
    Ringing,
    Answered,
    Declined,
    Missed,
    Cancelled,
}

impl RingState {
    /// Parses a wire state string into [`RingState`].
    pub fn parse(raw: &str) -> Option<Self> {
        match raw {
            "ringing" => Some(Self::Ringing),
            "answered" => Some(Self::Answered),
            "declined" => Some(Self::Declined),
            "missed" => Some(Self::Missed),
            "cancelled" => Some(Self::Cancelled),
            _ => None,
        }
    }

    /// Canonical wire label for this state.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Ringing => "ringing",
            Self::Answered => "answered",
            Self::Declined => "declined",
            Self::Missed => "missed",
            Self::Cancelled => "cancelled",
        }
    }

    /// True once the ring has reached a terminal state.
    pub const fn is_terminal(self) -> bool {
        !matches!(self, Self::Ringing)
    }

    /// Attempts a legal state transition from `self` to `next`.
    pub const fn transition(self, next: Self) -> Result<Self, RingTransitionError> {
        match (self, next) {
            (
                Self::Ringing,
                Self::Answered | Self::Declined | Self::Missed | Self::Cancelled,
            ) => Ok(next),
            (Self::Ringing, Self::Ringing) => Err(RingTransitionError::NoOp),
            _ => Err(RingTransitionError::AlreadyTerminal(self)),
        }
    }
}

/// Error returned when an illegal ring state transition is attempted.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RingTransitionError {
    NoOp,
    AlreadyTerminal(RingState),
}

/// Inputs required to decide whether a ring or live call can be placed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AvailabilityInput {
    pub rings_enabled: bool,
    pub device_paired: bool,
    pub device_receives_rings: bool,
    pub agent_cloud_speech: bool,
    pub live_voice_requested: bool,
    pub active_ring_present: bool,
}

/// Result of evaluating ring/call availability policy.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CallAvailability {
    Available,
    RingsDisabled,
    DeviceNotPaired,
    DeviceOptedOut,
    CloudSpeechOff,
    RingAlreadyActive,
}

impl CallAvailability {
    pub const fn is_available(self) -> bool {
        matches!(self, Self::Available)
    }
}

/// Pure policy check deciding whether an agent ring or live call may proceed.
pub const fn evaluate_availability(input: AvailabilityInput) -> CallAvailability {
    if !input.device_paired {
        return CallAvailability::DeviceNotPaired;
    }
    if input.live_voice_requested && !input.agent_cloud_speech {
        return CallAvailability::CloudSpeechOff;
    }
    if !input.rings_enabled {
        return CallAvailability::RingsDisabled;
    }
    if !input.device_receives_rings {
        return CallAvailability::DeviceOptedOut;
    }
    if input.active_ring_present {
        return CallAvailability::RingAlreadyActive;
    }
    CallAvailability::Available
}

/// Summary record of a completed call or ring for bounded recents history.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RecentCallRecord {
    pub call_id: String,
    pub principal: String,
    pub agent_session: String,
    pub outcome: RingState,
    pub started_at_ms: i64,
    pub ended_at_ms: i64,
}

/// Bounded per-principal recent calls ring buffer (newest first, deduplicated by `call_id`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RecentsBook {
    limit: usize,
    entries: VecDeque<RecentCallRecord>,
}

impl Default for RecentsBook {
    fn default() -> Self {
        Self::with_limit(DEFAULT_RECENTS_LIMIT)
    }
}

impl RecentsBook {
    pub fn with_limit(limit: usize) -> Self {
        Self {
            limit: limit.max(1),
            entries: VecDeque::new(),
        }
    }

    /// Records a completed call, deduplicating by `call_id` and keeping the newest `limit` rows.
    pub fn record(&mut self, record: RecentCallRecord) {
        self.entries
            .retain(|existing| existing.call_id != record.call_id);
        self.entries.push_front(record);
        while self.entries.len() > self.limit {
            self.entries.pop_back();
        }
    }

    /// Returns up to `max` newest entries for a given `principal`.
    pub fn for_principal(&self, principal: &str, max: usize) -> Vec<&RecentCallRecord> {
        self.entries
            .iter()
            .filter(|entry| entry.principal == principal)
            .take(max)
            .collect()
    }

    /// Total number of stored recent records.
    pub fn len(&self) -> usize {
        self.entries.len()
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }
}

/// Tracks waiting `clarp-admin call ring --wait` handles with bounded TTL eviction.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct WaitTracker {
    entries: HashMap<String, (String, i64)>,
}

impl WaitTracker {
    /// Looks up the ring id remembered for a tool invocation key.
    pub fn get(&self, tool_call: &str) -> Option<String> {
        self.entries.get(tool_call).map(|(ring_id, _)| ring_id.clone())
    }

    /// Remembers a ring id for `tool_call` and evicts stale entries older than [`WAIT_KEPT_MS`].
    pub fn insert(&mut self, tool_call: String, ring_id: String, now_ms: i64) {
        self.entries
            .retain(|_, (_, recorded_at)| now_ms.saturating_sub(*recorded_at) < WAIT_KEPT_MS);
        self.entries.insert(tool_call, (ring_id, now_ms));
    }

    /// Clears a finished waiting handle.
    pub fn remove(&mut self, tool_call: &str) {
        self.entries.remove(tool_call);
    }

    pub fn len(&self) -> usize {
        self.entries.len()
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }
}
