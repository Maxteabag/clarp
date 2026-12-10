//! Bounded meeting history, staleness expiry, and audit event projection.

use std::collections::{BTreeMap, VecDeque};

use serde::{Deserialize, Serialize};

use crate::floor::{Meeting, MeetingEndReason};

/// Duration of inactivity after which a live meeting is automatically ended as stale (12 hours).
pub const STALE_MS: i64 = 12 * 60 * 60 * 1000;

/// Maximum number of ended meetings retained per principal.
pub const KEPT_ENDED: usize = 20;

/// Kind of domain audit event recorded for a meeting.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MeetingEventKind {
    Started,
    ParticipantAdded,
    ParticipantRemoved,
    ParticipantHeld,
    ParticipantResumed,
    FloorChanged,
    Ended,
}

/// Audit event emitted when a meeting changes state.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MeetingEvent {
    pub meeting_id: String,
    pub revision: u64,
    pub kind: MeetingEventKind,
    pub actor_session: Option<String>,
    pub target_session: Option<String>,
    pub at_ms: i64,
}

/// Per-principal meeting history holding at most one live meeting and up to `ended_limit`
/// newest ended meetings.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PrincipalHistory {
    pub live: Option<Meeting>,
    pub ended: VecDeque<Meeting>,
    ended_limit: usize,
}

impl Default for PrincipalHistory {
    fn default() -> Self {
        Self::with_limit(KEPT_ENDED)
    }
}

impl PrincipalHistory {
    pub fn with_limit(ended_limit: usize) -> Self {
        Self {
            live: None,
            ended: VecDeque::new(),
            ended_limit: ended_limit.max(1),
        }
    }

    /// Expires a stale live meeting and archives it into `ended`, returning its meeting id.
    pub fn sweep_stale(&mut self, now_ms: i64, stale_ms: i64) -> Option<String> {
        let is_stale = self
            .live
            .as_ref()
            .is_some_and(|meeting| meeting.is_stale(now_ms, stale_ms));
        if !is_stale {
            return None;
        }
        let mut meeting = self.live.take()?;
        let id = meeting.meeting_id.clone();
        meeting.end(MeetingEndReason::Stale, now_ms);
        self.push_ended(meeting);
        Some(id)
    }

    /// Replaces any existing live meeting (marking it `Superseded`) with `next`.
    pub fn start_live(&mut self, next: Meeting, now_ms: i64) -> Option<String> {
        let superseded = self.live.take().map(|mut prior| {
            let id = prior.meeting_id.clone();
            prior.end(MeetingEndReason::Superseded, now_ms);
            self.push_ended(prior);
            id
        });
        self.live = Some(next);
        superseded
    }

    /// Moves the current live meeting into `ended` once it is no longer live.
    pub fn archive_if_ended(&mut self) -> bool {
        let ended = self.live.as_ref().is_some_and(|m| !m.is_live());
        if !ended {
            return false;
        }
        if let Some(meeting) = self.live.take() {
            self.push_ended(meeting);
        }
        true
    }

    fn push_ended(&mut self, meeting: Meeting) {
        self.ended.push_front(meeting);
        while self.ended.len() > self.ended_limit {
            self.ended.pop_back();
        }
    }
}

/// Multi-principal meeting book coordinating live meetings and bounded history.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct MeetingBook {
    principals: BTreeMap<String, PrincipalHistory>,
}

impl MeetingBook {
    pub fn principal(&self, principal: &str) -> Option<&PrincipalHistory> {
        self.principals.get(principal)
    }

    pub fn principal_mut(&mut self, principal: &str) -> &mut PrincipalHistory {
        self.principals.entry(principal.to_string()).or_default()
    }

    /// Sweeps stale live meetings across every principal, returning expired meeting ids.
    pub fn sweep_all_stale(&mut self, now_ms: i64, stale_ms: i64) -> Vec<String> {
        self.principals
            .values_mut()
            .filter_map(|history| history.sweep_stale(now_ms, stale_ms))
            .collect()
    }
}
