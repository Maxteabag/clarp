//! Pure backend turn-failure windowing, deduplication, and finding formatting.

use std::collections::{BTreeMap, BTreeSet};

use serde::{Deserialize, Serialize};

use crate::book::Seen;

/// The finding's kind; its subject is the backend name.
pub const BACKEND_FAILURES_KIND: &str = "backend_failures";
const HOUR: i64 = 60 * 60 * 1_000;
/// How long the book keeps a turn's end (2 hours).
pub const BACKEND_KEPT_MS: i64 = 2 * HOUR;
/// Maximum ended turns kept in the book, newest retained.
pub const BACKEND_KEPT_MOST: usize = 20_000;
/// Maximum character length of a summarized failure reason.
pub const REASON_CHARS: usize = 80;

/// How a turn ended, for whether its backend works.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "how", rename_all = "snake_case")]
pub enum How {
    /// It said something to the chat: a reply with words, or a note.
    Answered,
    /// It ended done, and nothing it said reached the chat.
    Empty,
    /// It ended done without words on another agent's message (intentional silence, never bad).
    Silent,
    /// It failed, for this reason.
    Failed { reason: String },
    /// It failed on the backend's sign-in.
    SignIn,
}

impl How {
    pub fn bad(&self) -> Option<String> {
        match self {
            Self::Answered | Self::Silent => None,
            Self::Empty => Some("empty".to_owned()),
            Self::Failed { reason } => Some(format!("failed: {reason}")),
            Self::SignIn => Some("sign-in".to_owned()),
        }
    }
}

/// One turn's end, as an agent's thread reported it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Ended {
    pub agent_id: String,
    pub session: String,
    pub backend: String,
    pub turn: u64,
    pub at: i64,
    #[serde(flatten)]
    pub how: How,
}

/// A failure's reason as a finding names it: its first non-empty line, cut to [`REASON_CHARS`].
pub fn short_reason(reason: &str, kind: &str) -> String {
    let line = reason.lines().map(str::trim).find(|line| !line.is_empty());
    let Some(line) = line else {
        return if kind.is_empty() { "unknown" } else { kind }.to_owned();
    };
    if line.chars().count() <= REASON_CHARS {
        return line.to_owned();
    }
    let mut cut: String = line.chars().take(REASON_CHARS - 1).collect();
    cut.push('…');
    cut
}

/// Folds newly reported turn ends into `kept`: deduplicated by `(agent_id, turn)`, retaining
/// the last 2 hours up to [`BACKEND_KEPT_MOST`].
pub fn fold_ended_turns(kept: &mut Vec<Ended>, told: Vec<Ended>, now: i64) {
    let mut known: BTreeSet<(String, u64)> = kept
        .iter()
        .map(|ended| (ended.agent_id.clone(), ended.turn))
        .collect();
    for ended in told {
        if known.insert((ended.agent_id.clone(), ended.turn)) {
            kept.push(ended);
        }
    }
    let since = now.saturating_sub(BACKEND_KEPT_MS);
    kept.retain(|ended| ended.at >= since);
    kept.sort_by_key(|ended| ended.at);
    let over = kept.len().saturating_sub(BACKEND_KEPT_MOST);
    kept.drain(..over);
}

/// Evaluates `backend_failures` findings over the last hour.
///
/// Opens when two or more turns of the last hour went wrong, or when every turn of the hour
/// (at least one) did. Once open for a backend, stays open while at least one bad turn remains
/// in the last hour.
pub fn evaluate_backend_findings(
    seen: &mut Seen,
    kept: &[Ended],
    open: &BTreeSet<String>,
    host: &str,
    now: i64,
    format_hhmm: impl Fn(i64) -> String,
) {
    #[derive(Default)]
    struct Tally<'a> {
        turns: usize,
        bad: usize,
        silent: usize,
        reasons: BTreeMap<String, usize>,
        newest: Option<&'a Ended>,
    }
    let since = now.saturating_sub(HOUR);
    let mut backends: BTreeMap<&str, Tally<'_>> = BTreeMap::new();
    for ended in kept
        .iter()
        .filter(|ended| (since..=now).contains(&ended.at))
    {
        let tally = backends.entry(&ended.backend).or_default();
        tally.turns += 1;
        if ended.how == How::Silent {
            tally.silent += 1;
        }
        if let Some(reason) = ended.how.bad() {
            tally.bad += 1;
            *tally.reasons.entry(reason).or_default() += 1;
            if tally.newest.is_none_or(|newest| ended.at >= newest.at) {
                tally.newest = Some(ended);
            }
        }
    }
    for (backend, tally) in backends {
        let opens = tally.bad >= 2 || tally.bad == tally.turns;
        let Some(newest) = tally.newest.filter(|_| opens || open.contains(backend)) else {
            continue;
        };
        let reasons = tally
            .reasons
            .iter()
            .map(|(reason, count)| {
                if *count == 1 {
                    reason.clone()
                } else {
                    format!("{reason} ({count}x)")
                }
            })
            .collect::<Vec<_>>()
            .join("; ");
        let at = format_hhmm(newest.at);
        let place = if host.is_empty() {
            String::new()
        } else {
            format!(" on {host}")
        };
        let silent = match tally.silent {
            0 => String::new(),
            1 => " 1 more ended without words on another agent's message; it is not counted."
                .to_owned(),
            n => format!(
                " {n} more ended without words on another agent's message; they are not counted."
            ),
        };
        seen.add(
            BACKEND_FAILURES_KIND,
            backend,
            format!(
                "{} of {} {backend} turns{place} in the last hour did not reach the chat: {reasons}. The newest at {at}, agent {}.{silent}",
                tally.bad, tally.turns, newest.session,
            ),
        );
    }
}
