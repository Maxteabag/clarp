//! Durable ledger state machine for saved Claude profile authentication repair.
//!
//! Persisted inside `Kept.repair` (`fleet.db`). Enforces host-wide and per-profile daily caps,
//! exponential failure backoff (6h -> 24h), `needs_user` stop, fail-closed uncertain cleanup and
//! crash recovery, clock-rollback / salt-rotation refusal, and quarantine/independent verification.

use std::collections::{BTreeMap, BTreeSet};

use clarp_kernel::seat_switch::Seat;
use clarp_kernel::seats::Seats;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::policy::{
    MAX_PROFILES, RepairCode, RepairProfile, repair_profile_usable, saved_inactive_profiles,
};

pub const DAY_MS: i64 = 86_400_000;
pub const HOUR_MS: i64 = 3_600_000;
pub const FIRST_BACKOFF_MS: i64 = 6 * HOUR_MS;
pub const REPEAT_BACKOFF_MS: i64 = 24 * HOUR_MS;
pub const PER_PROFILE_DAILY_CAP: u32 = 2;
pub const HOST_DAILY_CAP: u32 = 3;
pub const MAX_RECENT_RUNS: usize = 32;
const LEDGER_VERSION: u32 = 1;

/// Per-profile durable repair state.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RepairStatus {
    Cooldown,
    Failed,
    NeedsUser,
    Repaired,
    RepairedUnverified,
    Repairing,
}

impl RepairStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Cooldown => "cooldown",
            Self::Failed => "failed",
            Self::NeedsUser => "needs_user",
            Self::Repaired => "repaired",
            Self::RepairedUnverified => "repaired_unverified",
            Self::Repairing => "repairing",
        }
    }
}

/// Lifecycle phase of an in-flight repair claim.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RepairPhase {
    Reserved,
    SpawnPending,
    Running,
    Cleaned,
    Uncertain,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ControllerId {
    pub pid: u32,
    pub token: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ActiveRepair {
    pub key: String,
    pub nonce: String,
    pub owner_id: String,
    pub generation: u64,
    pub run_id: String,
    pub controller: ControllerId,
    pub phase: RepairPhase,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProfileRecord {
    pub alias_key: String,
    pub status: RepairStatus,
    pub attempts: u32,
    pub failures: u32,
    pub next_retry_at: i64,
    pub last_code: RepairCode,
    pub day: i64,
    pub day_count: u32,
    pub updated_at: i64,
    pub nonce: String,
    pub unverified: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RepairClaim {
    pub key: String,
    pub nonce: String,
    pub owner_id: String,
    pub generation: u64,
    pub run_id: String,
}

fn default_version() -> u32 {
    LEDGER_VERSION
}

/// Durable Host-wide repair ledger persisted inside `Kept` in `fleet.db`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct RepairLedger {
    #[serde(default = "default_version")]
    pub v: u32,
    pub identity_binding: Option<String>,
    pub clock: i64,
    pub day: i64,
    pub day_count: u32,
    pub active: Option<ActiveRepair>,
    pub runs: Vec<String>,
    pub profiles: BTreeMap<String, ProfileRecord>,
}

impl Default for RepairLedger {
    fn default() -> Self {
        Self {
            v: LEDGER_VERSION,
            identity_binding: None,
            clock: 0,
            day: 0,
            day_count: 0,
            active: None,
            runs: Vec::new(),
            profiles: BTreeMap::new(),
        }
    }
}

impl RepairLedger {
    pub fn identity_key(seats: &Seats, alias: &str, email: &str, org_uuid: &str) -> String {
        let lower_email = email.to_ascii_lowercase();
        seats.bound_key(&[
            "identity",
            "claude",
            alias,
            &lower_email,
            org_uuid,
            "auth-repair",
        ])
    }

    pub fn alias_key(seats: &Seats, alias: &str) -> String {
        seats.bound_key(&["identity", "claude", alias, "", "", "auth-repair-alias"])
    }

    fn check_state(&self, seats: &Seats, now: i64) -> Result<(), &'static str> {
        if self.v != LEDGER_VERSION {
            return Err("invalid_state");
        }
        if now < 0 || self.clock > now {
            return Err("clock_rollback");
        }
        if !self.profiles.is_empty() {
            if !seats.has_salt() {
                return Err("invalid_identity_binding");
            }
            if self.identity_binding.as_deref() != Some(seats.salt_binding().as_str()) {
                return Err("invalid_identity_binding");
            }
        }
        Ok(())
    }

    fn apply_failure(row: &mut ProfileRecord, code: RepairCode, now: i64) {
        row.status = RepairStatus::Failed;
        row.last_code = code;
        row.failures = row.failures.saturating_add(1);
        row.updated_at = now;
        let delay = if row.failures == 1 {
            FIRST_BACKOFF_MS
        } else {
            REPEAT_BACKOFF_MS
        };
        row.next_retry_at = now.saturating_add(delay);
    }

    fn matches_claim(active: &ActiveRepair, claim: &RepairClaim) -> bool {
        active.key == claim.key
            && active.nonce == claim.nonce
            && active.owner_id == claim.owner_id
            && active.generation == claim.generation
            && active.run_id == claim.run_id
    }

    /// Atomically reserves a single repair attempt for `profile`, enforcing crash fail-closed
    /// semantics, per-profile backoff/daily cap, host-wide daily cap, and one attempt per run.
    #[allow(clippy::too_many_arguments)]
    pub fn reserve(
        &mut self,
        seats: &Seats,
        profile: &RepairProfile,
        owner_id: &str,
        generation: u64,
        run_id: &str,
        nonce: String,
        controller: ControllerId,
        controller_ended: impl Fn(&ControllerId) -> bool,
        now: i64,
    ) -> Result<Option<RepairClaim>, &'static str> {
        self.check_state(seats, now)?;
        if !seats.has_salt() {
            return Err("invalid_identity_binding");
        }
        if let Some(active) = self.active.as_mut() {
            if !controller_ended(&active.controller) {
                return Ok(None);
            }
            if let Some(row) = self.profiles.get_mut(&active.key)
                && row.status == RepairStatus::Repairing
            {
                Self::apply_failure(row, RepairCode::Interrupted, now);
            }
            if !matches!(active.phase, RepairPhase::Reserved | RepairPhase::Cleaned) {
                active.phase = RepairPhase::Uncertain;
                if let Some(row) = self.profiles.get_mut(&active.key) {
                    row.unverified = true;
                }
                self.clock = now;
                return Ok(None);
            }
            self.active = None;
        }

        let today = now / DAY_MS;
        if self.day < today {
            self.day = today;
            self.day_count = 0;
        }
        if self.day_count >= HOST_DAILY_CAP || self.runs.iter().any(|r| r == run_id) {
            return Ok(None);
        }

        let key = Self::identity_key(seats, &profile.alias, &profile.email, &profile.org_uuid);
        if let Some(row) = self.profiles.get(&key)
            && (row.next_retry_at > now
                || row.status == RepairStatus::NeedsUser
                || row.unverified
                || (row.day == today && row.day_count >= PER_PROFILE_DAILY_CAP))
        {
            return Ok(None);
        }

        if !self.profiles.contains_key(&key) {
            if self.profiles.len() >= MAX_PROFILES {
                return Err("state_capacity");
            }
            self.profiles.insert(
                key.clone(),
                ProfileRecord {
                    alias_key: Self::alias_key(seats, &profile.alias),
                    status: RepairStatus::Repairing,
                    attempts: 0,
                    failures: 0,
                    next_retry_at: 0,
                    last_code: RepairCode::Started,
                    day: today,
                    day_count: 0,
                    updated_at: now,
                    nonce: nonce.clone(),
                    unverified: false,
                },
            );
            self.identity_binding = Some(seats.salt_binding());
        }

        if let Some(row) = self.profiles.get_mut(&key) {
            if row.day != today {
                row.day = today;
                row.day_count = 0;
            }
            row.status = RepairStatus::Repairing;
            row.attempts = row.attempts.saturating_add(1);
            row.day_count = row.day_count.saturating_add(1);
            row.last_code = RepairCode::Started;
            row.nonce = nonce.clone();
            row.updated_at = now;
        }
        self.day_count = self.day_count.saturating_add(1);
        self.runs.push(run_id.to_string());
        if self.runs.len() > MAX_RECENT_RUNS {
            let drain = self.runs.len() - MAX_RECENT_RUNS;
            self.runs.drain(0..drain);
        }
        self.active = Some(ActiveRepair {
            key: key.clone(),
            nonce: nonce.clone(),
            owner_id: owner_id.to_string(),
            generation,
            run_id: run_id.to_string(),
            controller,
            phase: RepairPhase::Reserved,
        });
        self.clock = now;
        Ok(Some(RepairClaim {
            key,
            nonce,
            owner_id: owner_id.to_string(),
            generation,
            run_id: run_id.to_string(),
        }))
    }

    /// Advances the active claim's phase (`Reserved -> SpawnPending -> Running -> Cleaned|Uncertain`).
    pub fn advance_phase(
        &mut self,
        seats: &Seats,
        claim: &RepairClaim,
        controller: &ControllerId,
        next: RepairPhase,
        now: i64,
    ) -> Result<bool, &'static str> {
        self.check_state(seats, now)?;
        let Some(active) = self.active.as_mut() else {
            return Ok(false);
        };
        if !Self::matches_claim(active, claim) || &active.controller != controller {
            return Ok(false);
        }
        let valid = matches!(
            (active.phase, next),
            (RepairPhase::Reserved, RepairPhase::SpawnPending)
                | (
                    RepairPhase::SpawnPending,
                    RepairPhase::Running | RepairPhase::Uncertain
                )
                | (
                    RepairPhase::Running,
                    RepairPhase::Cleaned | RepairPhase::Uncertain
                )
        );
        if !valid {
            return Err("invalid_phase");
        }
        active.phase = next;
        if let Some(row) = self.profiles.get_mut(&claim.key) {
            row.unverified = true;
            row.updated_at = now;
        }
        self.clock = now;
        Ok(true)
    }

    /// Settles an active repair attempt with its closed primitive outcome.
    #[allow(clippy::too_many_arguments)]
    pub fn finish(
        &mut self,
        seats: &Seats,
        claim: &RepairClaim,
        controller: &ControllerId,
        code: RepairCode,
        cleanup_confirmed: bool,
        owner_current: bool,
        now: i64,
    ) -> Result<bool, &'static str> {
        if matches!(code, RepairCode::Started | RepairCode::Verified) {
            return Err("invalid_outcome");
        }
        self.check_state(seats, now)?;
        let Some(active) = self.active.as_mut() else {
            return Ok(false);
        };
        if !Self::matches_claim(active, claim) || &active.controller != controller {
            return Ok(false);
        }
        let Some(row) = self.profiles.get_mut(&claim.key) else {
            return Err("invalid_state");
        };
        if row.status != RepairStatus::Repairing {
            if active.phase != RepairPhase::Uncertain || !cleanup_confirmed {
                return Ok(false);
            }
            self.active = None;
            row.updated_at = now;
            self.clock = now;
            return Ok(true);
        }
        let effective = if owner_current {
            code
        } else {
            RepairCode::Interrupted
        };
        Self::apply_failure(row, effective, now);
        row.unverified =
            matches!(code, RepairCode::Repaired | RepairCode::AlreadyOk) || !cleanup_confirmed;
        if matches!(effective, RepairCode::Repaired | RepairCode::AlreadyOk) && cleanup_confirmed {
            row.status = RepairStatus::RepairedUnverified;
        } else if matches!(
            effective,
            RepairCode::NeedsUser | RepairCode::IdentityMismatch
        ) {
            row.status = RepairStatus::NeedsUser;
        } else if effective == RepairCode::Cooldown {
            row.status = RepairStatus::Cooldown;
        }
        if cleanup_confirmed {
            self.active = None;
        } else {
            active.phase = RepairPhase::Uncertain;
        }
        self.clock = now;
        Ok(true)
    }

    /// Read-only quarantine when `auto_repair_auth` is OFF: never mutates state, and withholds
    /// only inactive aliases with existing unverified repair debt.
    pub fn quarantine_readonly(
        &self,
        seats: &Seats,
        accounts: &mut [Seat],
        now: i64,
    ) -> Result<(), &'static str> {
        let protected: BTreeSet<&str> = self
            .profiles
            .values()
            .filter(|row| row.unverified || row.status == RepairStatus::RepairedUnverified)
            .map(|row| row.alias_key.as_str())
            .collect();
        if protected.is_empty() {
            return Ok(());
        }
        self.check_state(seats, now)?;
        for seat in accounts.iter_mut() {
            if !seat.active && protected.contains(Self::alias_key(seats, &seat.alias).as_str()) {
                seat.remaining = None;
                seat.secondary = None;
            }
        }
        Ok(())
    }

    /// Verifies unverified (and recovers manually-fixed `needs_user`) profiles against a fresh
    /// `hotseat list --json` read, and quarantines any still-unverified inactive aliases.
    /// Returns `true` if the ledger changed and should be persisted.
    pub fn verify_and_quarantine(
        &mut self,
        seats: &Seats,
        accounts: &mut [Seat],
        payload: &Value,
        requested_model: &str,
        read_started_ms: i64,
        now: i64,
    ) -> Result<bool, &'static str> {
        let needs_check = self.profiles.values().any(|row| {
            row.unverified
                || matches!(
                    row.status,
                    RepairStatus::Repairing
                        | RepairStatus::RepairedUnverified
                        | RepairStatus::NeedsUser
                )
        });
        if !needs_check {
            return Ok(false);
        }
        self.check_state(seats, now)?;

        let saved = saved_inactive_profiles(payload);
        let active_key = self.active.as_ref().map(|a| a.key.clone());
        let mut verified_keys = Vec::new();
        for profile in &saved {
            let key = Self::identity_key(seats, &profile.alias, &profile.email, &profile.org_uuid);
            if active_key.as_deref() == Some(key.as_str()) {
                continue;
            }
            let Some(row) = self.profiles.get(&key) else {
                continue;
            };
            let checkable = row.unverified
                || matches!(
                    row.status,
                    RepairStatus::RepairedUnverified | RepairStatus::NeedsUser
                );
            if !checkable || read_started_ms < row.updated_at {
                continue;
            }
            let other_unverified_same_alias = self.profiles.iter().any(|(other_key, other)| {
                other_key != &key && other.alias_key == row.alias_key && other.unverified
            });
            if other_unverified_same_alias {
                continue;
            }
            if repair_profile_usable(payload, profile, requested_model, read_started_ms, now) {
                verified_keys.push(key);
            }
        }

        let changed = !verified_keys.is_empty();
        for key in verified_keys {
            if let Some(row) = self.profiles.get_mut(&key) {
                row.status = RepairStatus::Repaired;
                row.last_code = RepairCode::Verified;
                row.unverified = false;
                row.failures = 0;
                row.updated_at = now;
            }
        }
        if changed {
            self.clock = now;
        }

        let protected: BTreeSet<&str> = self
            .profiles
            .values()
            .filter(|row| {
                row.unverified
                    || matches!(
                        row.status,
                        RepairStatus::Repairing | RepairStatus::RepairedUnverified
                    )
            })
            .map(|row| row.alias_key.as_str())
            .collect();
        for seat in accounts.iter_mut() {
            if !seat.active && protected.contains(Self::alias_key(seats, &seat.alias).as_str()) {
                seat.remaining = None;
                seat.secondary = None;
            }
        }
        Ok(changed)
    }

    /// Withholds inactive seats whose aliases are currently in flight.
    pub fn withhold_aliases(accounts: &mut [Seat], aliases: &[String]) {
        if aliases.is_empty() {
            return;
        }
        for seat in accounts.iter_mut() {
            if !seat.active && aliases.iter().any(|a| a == &seat.alias) {
                seat.remaining = None;
                seat.secondary = None;
            }
        }
    }

    /// Closed status counts for the janitor run summary; never includes raw identities.
    pub fn preview(&self) -> String {
        let mut counts: BTreeMap<RepairStatus, usize> = BTreeMap::new();
        for row in self.profiles.values() {
            if row.status != RepairStatus::Repaired {
                *counts.entry(row.status).or_insert(0) += 1;
            }
        }
        if counts.is_empty() {
            return String::new();
        }
        let parts: Vec<String> = counts
            .into_iter()
            .map(|(status, count)| format!("{}: {count}", status.as_str()))
            .collect();
        format!("Auth repair: {}", parts.join(", "))
    }
}
