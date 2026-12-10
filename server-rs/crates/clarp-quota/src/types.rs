//! Pure quota wire types, constants, and seat/pool failover verdict structures.

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

use serde::{Deserialize, Serialize};
use serde_json::Value;

/// How much of a rollout's end is read for its newest record of limits (1 MiB).
pub const TAIL: u64 = 1024 * 1024;
/// What is said of where a Codex rollout record was seen.
pub const SEEN_IN: &str = "rollout/token_count";
/// Base interval (ms) between automatic seat readings when a tool's reading is old.
pub const READ_ASKED_EVERY_MS: i64 = 60_000;
/// Periodic interval for re-checking whether an account is still used up or near a limit.
pub const LOOKED_EVERY: Duration = Duration::from_secs(300);
/// TTL (ms) for a cached credential verification stamp.
pub const VERIFICATION_MS: i64 = 60_000;
/// Canonical provider ID for Codex.
pub const CODEX: &str = "codex";
/// Canonical provider ID for Claude.
pub const CLAUDE: &str = "claude";
/// Source tag for rate-limit observations emitted by Claude Code.
pub const SAID_BY_CLAUDE: &str = "claude-code/rate_limit_event";

/// Reason a quota notice is withheld because another seat in the pool would take the turn.
pub const POOL_TAKES_IT: &str =
    "Another seat of the pool would take the turn; the Host moves to it";
/// Reason a near-limit warning is withheld when pool failover status cannot be determined.
pub const POOL_NOT_KNOWN: &str = "Whether another seat of the pool would take the turn could not be told; no warning is given on that";

/// How a turn ended, insofar as it says something about its tool's account quota.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum Ending {
    /// Completed at this epoch-ms timestamp: the account served the turn.
    Completed(i64),
    /// Failed due to a usage limit: the account did not serve the turn.
    Refused,
    /// Cut off, stopped, or failed for another reason: says nothing about quota.
    Otherwise,
}

/// Which tools' accounts are used up or near a limit, keyed by tool name.
pub type UsedUp = BTreeMap<String, Value>;

/// What apps were last told of whether another seat would take turns of a tool,
/// keyed by `(tool, model)` to `(failover_word, regains_minute)`.
pub type Told = BTreeMap<(String, String), (&'static str, Option<i64>)>;

/// Snapshot of used-up, near-limit, and per-window meter payloads by tool name.
#[derive(Clone, Default, PartialEq, Debug)]
pub struct Looked {
    pub used_up: Arc<UsedUp>,
    pub near: Arc<UsedUp>,
    pub meter: Arc<UsedUp>,
}

/// Pure failover classification for whether another seat in a tool's pool can take a turn.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SeatFailover {
    /// Another seat in the pool has room and this Host switches to it.
    Spare,
    /// No other seat in the pool can take the turn.
    None,
    /// Pool state is stale, missing, or otherwise indeterminate.
    Unknown,
}

impl SeatFailover {
    /// Wire string representation matching `backend_quota.failover`.
    pub fn word(self) -> &'static str {
        match self {
            Self::Spare => "spare",
            Self::None => "none",
            Self::Unknown => "unknown",
        }
    }
}

/// Pair of pool failover verdicts for one model: near-limit and used-up.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct VerdictPair {
    pub near: SeatFailover,
    pub used_up: SeatFailover,
}

impl VerdictPair {
    /// Whether a notice of the account in use should be delivered:
    /// - near-limit warnings require confirmed `None` (no spare seat);
    /// - spent/used-up limits are delivered unless confirmed `Spare`.
    pub fn tells(self, spent: bool) -> bool {
        if spent {
            self.used_up != SeatFailover::Spare
        } else {
            self.near == SeatFailover::None
        }
    }
}

/// A hard limit or warning event held back while a pool seat was expected to take over.
#[derive(Debug, Clone, PartialEq)]
pub struct Held {
    pub event: Value,
    pub seat: Option<String>,
}

/// Described credential account returned after login verification.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LoginAccount {
    pub account: String,
    pub method: &'static str,
}

/// Cached login verification outcome for a specific credential digest.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LoginProof {
    Failed,
    Verified,
    Described(LoginAccount),
}

/// Timestamped credential verification entry keyed by its 32-byte digest.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Verification {
    pub stamp: [u8; 32],
    pub at: i64,
    pub proof: LoginProof,
}

impl Verification {
    /// Whether this verification matches `stamp` and is still within `VERIFICATION_MS`.
    pub fn is_current(&self, stamp: [u8; 32], now: i64) -> bool {
        self.stamp == stamp && (0..VERIFICATION_MS).contains(&(now - self.at))
    }
}
