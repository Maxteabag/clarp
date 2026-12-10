//! Pure quota window calculations, cooldown backoff, pool eligibility, and held-limit policies.

use std::collections::BTreeMap;
use std::time::Duration;

use serde_json::{Value, json};

use crate::types::{
    Held, LOOKED_EVERY, LoginProof, Looked, POOL_NOT_KNOWN, POOL_TAKES_IT, READ_ASKED_EVERY_MS,
    SeatFailover, VerdictPair, Verification,
};

/// Rounds an epoch-millisecond timestamp to the nearest minute bucket (half-up).
pub fn round_to_minute(ms: i64) -> i64 {
    (ms + 30_000).div_euclid(60_000)
}

/// Normalizes a `used_up` row payload by clamping `used_percentage` to `[0.0, 100.0]`
/// and formatting `resets_at` canonically.
pub fn normalize_used_up(
    mut used_up: Option<Value>,
    used: impl FnOnce(&str) -> Option<f64>,
    parse_time: impl Fn(&str) -> Option<i64>,
    format_time: impl Fn(i64) -> String,
) -> Option<Value> {
    if let Some(said) = &mut used_up {
        let window = said["window"].as_str().unwrap_or("").to_string();
        let pct = used(&window).map(|pct| pct.clamp(0.0, 100.0));
        said["used_percentage"] = json!(pct);
        let resets_at = said["resets_at"].as_str().and_then(parse_time);
        said["resets_at"] = json!(resets_at.map(format_time));
    }
    used_up
}

/// Computes the change-detection signature of a tool's shown quota status
/// `(state, window, resets_minute, floored_near_percentage)`.
pub fn shown_signature(
    looked: &Looked,
    tool: &str,
    parse_time: impl Fn(&str) -> Option<i64>,
) -> Option<(Value, Value, Option<i64>, Value)> {
    let (said, used) = match looked.used_up.get(tool) {
        Some(said) => (said, Value::Null),
        None => {
            let said = looked.near.get(tool)?;
            (
                said,
                json!(said["used_percentage"].as_f64().map(f64::floor)),
            )
        }
    };
    let resets = said["resets_at"]
        .as_str()
        .and_then(parse_time)
        .map(round_to_minute);
    Some((said["state"].clone(), said["window"].clone(), resets, used))
}

/// Returns the earliest strictly-future reset timestamp across all used-up and near rows.
pub fn earliest_reset_wake(
    looked: &Looked,
    now_ms: i64,
    parse_time: impl Fn(&str) -> Option<i64>,
) -> Option<i64> {
    looked
        .used_up
        .values()
        .chain(looked.near.values())
        .filter_map(|said| said["resets_at"].as_str().and_then(&parse_time))
        .filter(|at| *at > now_ms)
        .min()
}

/// Computes the next watcher sleep duration: capped at `LOOKED_EVERY` (5 minutes),
/// or 1 second after the earliest strictly-future window/pool wake if sooner.
pub fn next_look_delay(wake: Option<i64>, pool_wake: Option<i64>, now_ms: i64) -> Duration {
    let until = [wake, pool_wake]
        .into_iter()
        .flatten()
        .filter(|at| *at > now_ms)
        .min()
        .map(|at| at.saturating_sub(now_ms).saturating_add(1_000))
        .and_then(|ms| u64::try_from(ms).ok());
    until.map_or(LOOKED_EVERY, |ms| {
        Duration::from_millis(ms).min(LOOKED_EVERY)
    })
}

/// Returns true if `next` is a strictly-future wake earlier than the previously scheduled `prev`.
pub fn should_wake_sooner(prev: Option<i64>, next: Option<i64>, now_ms: i64) -> bool {
    next.filter(|at| *at > now_ms)
        .is_some_and(|at| prev.is_none_or(|kept| kept <= now_ms || at < kept))
}

/// Computes how long a pool judgment stays valid: the minimum of the reading's freshness
/// deadline and `now_ms + LOOKED_EVERY`.
pub fn pool_judgment_expiry(now_ms: i64, fresh_until: Option<i64>) -> i64 {
    let max_ms = i64::try_from(LOOKED_EVERY.as_millis()).unwrap_or(i64::MAX);
    let most = now_ms.saturating_add(max_ms);
    fresh_until.map_or(most, |fresh| fresh.min(most))
}

/// Computes the reset timestamp shown for a turn waiting on an account, given the pool's
/// failover verdict and earliest pool regain timestamp.
pub fn shown_reset_for_pool(
    failover: SeatFailover,
    regains: Option<i64>,
    resets_at_ms: Option<i64>,
) -> Option<i64> {
    match (failover, regains) {
        (SeatFailover::Spare, _) => None,
        (SeatFailover::None, Some(regains)) => {
            Some(resets_at_ms.map_or(regains, |reset| reset.min(regains)))
        }
        _ => resets_at_ms,
    }
}

/// Decides whether a quota keeper receipt is suppressed by pool failover verdicts.
/// Returns `None` when the receipt should be delivered, or `Some(reason)` when suppressed.
pub fn pool_cancels(
    verdicts: &BTreeMap<String, Vec<VerdictPair>>,
    provider: &str,
    spent: bool,
) -> Option<&'static str> {
    let all = verdicts.get(provider).filter(|all| !all.is_empty())?;
    if all.iter().any(|verdict| verdict.tells(spent)) {
        return None;
    }
    let judged = |verdict: &VerdictPair| if spent { verdict.used_up } else { verdict.near };
    Some(
        if all
            .iter()
            .all(|verdict| judged(verdict) == SeatFailover::Spare)
        {
            POOL_TAKES_IT
        } else {
            POOL_NOT_KNOWN
        },
    )
}

/// Exponential backoff cooldown tracker for stale seat-reading refreshes.
/// Starts at `READ_ASKED_EVERY_MS` (60s) and doubles per consecutive failure up to 16 minutes.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct ReadBackoff {
    pub last_ms: Option<i64>,
    pub consecutive_failures: u32,
}

impl ReadBackoff {
    /// Current minimum cooldown interval in milliseconds (`60s << min(failures, 4)`).
    pub fn interval_ms(&self) -> i64 {
        READ_ASKED_EVERY_MS << self.consecutive_failures.min(4)
    }

    /// Returns `true` and records `now_ms` if enough time has elapsed for another read.
    pub fn may_read(&mut self, now_ms: i64) -> bool {
        let every = self.interval_ms();
        let due = self.last_ms.is_none_or(|at| now_ms - at >= every);
        if due {
            self.last_ms = Some(now_ms);
        }
        due
    }

    /// Updates failure streak after a seat read completes.
    pub fn record_result(&mut self, fresh: bool) {
        self.consecutive_failures = if fresh {
            0
        } else {
            self.consecutive_failures.saturating_add(1)
        };
    }
}

/// Pure state machine holding withheld provider-limit events per tool until either
/// the pool can no longer cover the turn, the seat switches, or the window resets.
#[derive(Debug, Default, Clone)]
pub struct HeldLimits {
    entries: BTreeMap<String, Held>,
}

impl HeldLimits {
    /// Records the result of filtering an incoming `provider-limit` event through pool state.
    pub fn record_outcome(
        &mut self,
        tool: &str,
        kind: &str,
        event: Value,
        seat: Option<String>,
        was_told: bool,
    ) {
        match (kind, was_told) {
            ("hard_limit", false) => {
                self.entries
                    .insert(tool.to_string(), Held { event, seat });
            }
            ("warning", false) => {
                let has_hard = self
                    .entries
                    .get(tool)
                    .is_some_and(|held| held.event["kind"] == "hard_limit");
                if !has_hard {
                    self.entries
                        .insert(tool.to_string(), Held { event, seat });
                }
            }
            ("hard_limit" | "recovered" | "unknown", true) => {
                self.entries.remove(tool);
            }
            _ => {}
        }
    }

    /// Evaluates whether a held event for `tool` should be released now under the latest
    /// pool judgment, returning `(event, is_warning)` if ready to emit.
    pub fn take_ready(
        &mut self,
        tool: &str,
        current_seat: &Option<String>,
        failover: SeatFailover,
        near: SeatFailover,
        now_ms: i64,
        parse_time: impl Fn(&str) -> Option<i64>,
    ) -> Option<(Value, bool)> {
        let of = self.entries.get_mut(tool)?;
        if of.seat.is_none() {
            of.seat.clone_from(current_seat);
        }
        if of.seat != *current_seat {
            self.entries.remove(tool);
            return None;
        }
        let warning = of.event["kind"] == "warning";
        let ready = if warning {
            near == SeatFailover::None
        } else {
            failover != SeatFailover::Spare
        };
        if !ready {
            return None;
        }
        let event = self.entries.remove(tool)?.event;
        let resets = event["resets_at"].as_str().and_then(parse_time);
        if resets.is_some_and(|resets| resets <= now_ms) {
            return None;
        }
        Some((event, warning))
    }

    /// Whether a held event currently exists for `tool`.
    pub fn contains(&self, tool: &str) -> bool {
        self.entries.contains_key(tool)
    }
}

/// Pure cache of credential verification outcomes keyed by tool name.
#[derive(Debug, Default, Clone)]
pub struct VerificationCache {
    entries: BTreeMap<String, Verification>,
}

impl VerificationCache {
    /// Returns the cached verification `(at_ms, proof)` if current for `stamp`.
    pub fn proof(&self, tool: &str, stamp: [u8; 32], now: i64) -> Option<(i64, LoginProof)> {
        self.entries
            .get(tool)
            .filter(|seen| seen.is_current(stamp, now))
            .map(|seen| (seen.at, seen.proof.clone()))
    }

    /// Returns whether the cached verification succeeded (`Some(true)`), failed (`Some(false)`),
    /// or is absent/expired (`None`).
    pub fn result(&self, tool: &str, stamp: [u8; 32], now: i64) -> Option<bool> {
        self.proof(tool, stamp, now)
            .map(|(_, proof)| !matches!(proof, LoginProof::Failed))
    }

    /// Stores a verification result unconditionally.
    pub fn keep(&mut self, tool: &str, stamp: [u8; 32], at: i64, proof: LoginProof) {
        self.entries
            .insert(tool.to_string(), Verification { stamp, at, proof });
    }

    /// Stores a usage-refresh verification without extending a current `Described` entry's expiry.
    pub fn keep_usage(&mut self, tool: &str, stamp: [u8; 32], at: i64, valid: bool) {
        if valid
            && self.entries.get(tool).is_some_and(|seen| {
                seen.is_current(stamp, at) && matches!(seen.proof, LoginProof::Described(_))
            })
        {
            return;
        }
        let proof = if valid {
            LoginProof::Verified
        } else {
            LoginProof::Failed
        };
        self.entries
            .insert(tool.to_string(), Verification { stamp, at, proof });
    }
}
