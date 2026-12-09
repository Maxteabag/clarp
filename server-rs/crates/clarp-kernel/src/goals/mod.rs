//! Goals: an agent's durable commitments to an outcome, and the plans it works them by.
//!
//! A goal says what is to be achieved, what counts as achieved (its criteria, each with the
//! evidence for it), and within which limits. Its plan is the agent's current way there:
//! steps that are taken up, finished, set aside, replaced. A checkpoint records where the
//! work stands and what is next, and names how the work goes on: at a time, when something
//! awaited ends, or not until someone unblocks it. Notes that belong to the goal are kept
//! with it as versioned documents.
//!
//! These are the rules of the Python Host's `server/lib/task_plans.py`, rule for rule and
//! word for word in what they refuse: agents and their skills read those words. The two are
//! held together by `clarp-host/tests/fixtures/goal-vectors.json`, which
//! `server-rs/tools/goal-vectors.py` writes from the Python tool. What a goal is given and
//! what its continuation holds come and go with what happened to it, which is why those are
//! kept as JSON here and not as fields.
//!
//! Nothing here stores anything. A method of [`GoalBook`] that changes something answers
//! with the [`Change`]; [`GoalBook::record`] says what the log keeps of it, and
//! [`GoalBook::apply`] takes what the log has.

use std::borrow::Cow;
use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::sync::Arc;

use serde::de::DeserializeSeed as _;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};

use crate::jobs::parse_handle;

pub mod bookkeeping;
pub mod delegation;
pub mod keeper;
pub mod ledger;
pub mod listener;
pub mod subgoals;
mod wake;

pub use wake::{Looked, Seen, TurnSeen, WAKE_PREFIX};

mod actions;
mod helpers;
mod mutations;
mod replay;
mod snapshot;
mod views;

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests;

pub use helpers::{excerpted, item_key};
pub use replay::GoalReplay;

use helpers::{
    bounded_key, check_revision, clip, close_running, freeze_running, generation, is_true,
    new_goal, new_item, note, plain, remember, require_completion, set, sha256_hex,
    starting_status, step_name, stripped, text, thaw_running, truthy,
};

pub const MAX_PLAN_ITEMS: usize = 500;
/// How much of its history a goal carries along. Older entries are counted, not carried:
/// the log has them all.
pub const GOAL_HISTORY_LIMIT: usize = 200;
/// How much of a checkpoint's progress and next work an entry of its goal's history keeps, in
/// characters. The goal keeps its current texts once, in `checkpoint`; an entry keeps an
/// excerpt with the text's size and digest. On 25 Nov 2026 one goal's history was 6.5 MB: 200
/// entries, each a whole copy of about 90 KB of progress and next work, sent with every plan
/// and artifact list that showed the goal.
pub const HISTORY_EXCERPT: usize = 280;
const ITEM_STATUSES: [&str; 7] = [
    "pending",
    "in_progress",
    "completed",
    "blocked",
    "skipped",
    "deferred",
    "removed",
];
const TERMINAL_ITEM_STATUSES: [&str; 4] = ["completed", "skipped", "deferred", "removed"];
const GOAL_ACTIONS: [&str; 14] = [
    "add_step",
    "block",
    "cancel",
    "checkpoint",
    "dependency",
    "document",
    "enroll",
    "pause",
    "rebind",
    "replan",
    "resume",
    "supersede",
    "unwaive",
    "waive",
];

/// A command that is refused, in the words the tool prints.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Refused(pub String);

impl std::fmt::Display for Refused {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for Refused {}

fn refuse<T>(why: &str) -> Result<T, Refused> {
    Err(Refused(why.to_string()))
}

/// The statuses the Goal keeper may give a step, and the ones it leaves alone: a step its
/// owner closed stays closed.
const KEEPER_STEP_STATUSES: [&str; 4] = ["pending", "in_progress", "completed", "blocked"];
const KEPT_CLOSED: [&str; 4] = ["completed", "skipped", "deferred", "removed"];

/// What the Goal keeper writes of a goal ([`GoalBook::updater`]).
#[derive(Debug, Clone)]
pub struct Update<'a> {
    /// The plan's revision as the keeper read it.
    pub seen_revision: i64,
    /// The steps to move, each by its whole id: its status, and a note.
    pub steps: &'a [(String, String, String)],
    pub progress: &'a str,
    pub next_work: &'a str,
    pub model: &'a str,
    /// What the update was made from: rows, jobs, an event.
    pub source_refs: &'a [String],
    /// Where the next update reads from.
    pub through_ms: i64,
    pub through_event: i64,
    pub janitor_agent_id: &'a str,
}

/// Why the keeper's write was not made: by its kind, never by its words.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NotUpdated {
    /// The goal is neither active nor paused any more.
    Closed,
    /// The owner changed the plan since the keeper read it.
    OwnerAhead,
    /// What was to be written is no update.
    Invalid(&'static str),
}

impl NotUpdated {
    /// The words the Python Host refuses with.
    pub fn said(self) -> &'static str {
        match self {
            Self::Closed => "goal is closed",
            Self::OwnerAhead => "plan changed; reload before editing",
            Self::Invalid(why) => why,
        }
    }
}

/// A step of a plan.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Item {
    pub required: i64,
    pub item_id: String,
    pub plan_id: String,
    pub parent_id: Option<String>,
    pub position: i64,
    pub title: String,
    pub detail: String,
    pub status: String,
    pub created_at: i64,
    pub started_at: Option<i64>,
    pub completed_at: Option<i64>,
    pub active_ms: i64,
}

impl Item {
    fn row(&self) -> Value {
        serde_json::to_value(self).unwrap_or(Value::Null)
    }
}

/// One version of a document that belongs to a goal.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Document {
    pub plan_id: String,
    pub name: String,
    pub revision: i64,
    pub format: String,
    pub content: Value,
    pub reason: String,
    pub updated_at: i64,
}

fn is_false(flag: &bool) -> bool {
    !*flag
}

/// Limits matching the list-view slimming in `clarp-host::library`.
const SLIM_PLAN_HISTORY_LIMIT: usize = 5;
const SLIM_ITEM_DETAIL_MAX_CHARS: usize = 160;
const SLIM_GOAL_OUTCOME_MAX_CHARS: usize = 120;
const SLIM_GOAL_REASON_MAX_CHARS: usize = 120;
const SLIM_GOAL_BULKY_TEXT_BYTES: usize = 200;

fn clip_with_ellipsis(text: &str, max_chars: usize) -> Option<String> {
    if text.chars().count() <= max_chars {
        return None;
    }
    let clipped: String = text.chars().take(max_chars).collect();
    Some(format!("{clipped}…"))
}

/// Compact summary of a dehydrated goal's history, preserving exact `history_omitted`
/// fields (`count`, `last_at`, `digest`) without pinning the full history array in RAM.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct HistorySummary {
    pub count: usize,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_at: Option<Value>,
    pub digest: String,
}

/// A goal: what it was given, how its work goes on, and the newest of what happened to it.
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
pub struct Goal {
    /// The outcome, the limits, the criteria with their evidence, the last checkpoint, and
    /// whatever else the goal carries.
    pub fields: Map<String, Value>,
    /// How the work goes on: the state, the reason, when it is due, what it waits for.
    pub continuation: Map<String, Value>,
    /// The newest entries of its history, oldest first.
    pub history: Vec<Value>,
    /// How many older entries there were.
    pub history_offset: u64,
    /// Present only on a dehydrated dormant view where `history` has been stripped.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub history_summary: Option<HistorySummary>,
}

impl Goal {
    fn bound(&mut self) {
        if self.history.len() > GOAL_HISTORY_LIMIT {
            let excess = self.history.len() - GOAL_HISTORY_LIMIT;
            self.history.drain(..excess);
            self.history_offset += excess as u64;
        }
    }

    fn state(&self) -> &str {
        self.continuation
            .get("state")
            .and_then(Value::as_str)
            .unwrap_or("")
    }

    fn text(&self, field: &str) -> String {
        self.fields.get(field).map(text).unwrap_or_default()
    }

    fn excerpted_history(&self) -> Vec<Value> {
        self.history
            .iter()
            .map(|entry| {
                let mut entry = entry.clone();
                if let Some(detail) = entry.get_mut("detail") {
                    excerpted(detail);
                }
                entry
            })
            .collect()
    }

    /// Computes (or returns the already-computed) compact summary of this goal's history,
    /// matching the `history_omitted` digest format (`h1:<sha256(canonical(history))>`).
    pub fn history_summary(&self) -> HistorySummary {
        if let Some(summary) = &self.history_summary {
            return summary.clone();
        }
        let history = self.excerpted_history();
        let count = history.len();
        let last_at = history.last().and_then(|entry| entry.get("at")).cloned();
        let digest = format!(
            "h1:{}",
            sha256_hex(&crate::python::canonical(&Value::Array(history)))
        );
        HistorySummary {
            count,
            last_at,
            digest,
        }
    }

    /// The goal as it is read: one document. Its history's checkpoints keep excerpts, also
    /// the entries written whole before that was so.
    pub fn document(&self) -> Value {
        let mut whole = self.fields.clone();
        if let Some(summary) = &self.history_summary {
            whole.insert(
                "history_omitted".to_string(),
                json!({
                    "reason": "summary",
                    "count": summary.count,
                    "last_at": summary.last_at,
                    "digest": summary.digest,
                }),
            );
        } else {
            whole.insert("history".to_string(), json!(self.excerpted_history()));
        }
        whole.insert("continuation".to_string(), json!(self.continuation));
        if self.history_offset > 0 {
            whole.insert("history_offset".to_string(), json!(self.history_offset));
        }
        Value::Object(whole)
    }
}

/// A plan as it stands: its own fields, its goal if it has one, and its steps.
#[derive(Debug, Clone, PartialEq)]
pub struct Plan {
    pub plan_id: String,
    pub agent_id: String,
    pub session: String,
    pub title: String,
    pub status: String,
    pub created_at: i64,
    pub updated_at: i64,
    pub completed_at: Option<i64>,
    pub revision: i64,
    pub recovery_enabled: i64,
    /// `None` for a plan that is only a list of steps.
    pub goal: Option<Goal>,
    pub subgoals: std::sync::Arc<Vec<Value>>,
    /// What happened to a plan without a goal.
    pub history: Vec<Value>,
    /// The steps, in the order they were made.
    pub items: Vec<Item>,
    /// How many entries the goal's ledger has, and when the last was made.
    pub event_count: i64,
    pub last_event_at: Option<i64>,
    /// The order plans were made in: it tells apart two that changed in the same moment.
    pub order: u64,
    /// True when bulky fields (history, document bodies, subgoals, step details, etc.) were
    /// stripped for a dormant/boot-view cache and must be hydrated lazily for full plan views.
    pub dehydrated: bool,
}

/// What a command changed: the plan as it now stands, and the document versions it added.
#[derive(Debug, Clone, PartialEq)]
pub struct Change {
    pub plan: Plan,
    pub documents: Vec<Document>,
}

/// How a history went on from what it was.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Grown {
    /// These entries were added at its end.
    By(Vec<Value>),
    /// It is this now, with so many older entries before it: it did not only grow.
    To(Vec<Value>, u64),
}

impl Default for Grown {
    fn default() -> Self {
        Self::By(Vec::new())
    }
}

impl Grown {
    fn is_nothing(&self) -> bool {
        matches!(self, Self::By(added) if added.is_empty())
    }

    /// How `new` came from `old`, when neither carries more than `limit` entries.
    fn between(old: (&[Value], u64), new: (&[Value], u64), limit: usize) -> Self {
        let before = old.1 + old.0.len() as u64;
        let after = new.1 + new.0.len() as u64;
        if let Some(added) = after.checked_sub(before)
            && let Ok(added) = usize::try_from(added)
            && added <= new.0.len()
        {
            let grown = Self::By(new.0[new.0.len() - added..].to_vec());
            let mut entries = old.0.to_vec();
            let mut offset = old.1;
            grown.onto(&mut entries, &mut offset, limit);
            if entries == new.0 && offset == new.1 {
                return grown;
            }
        }
        Self::To(new.0.to_vec(), new.1)
    }

    fn onto(&self, entries: &mut Vec<Value>, offset: &mut u64, limit: usize) {
        match self {
            Self::By(added) => {
                entries.extend(added.iter().cloned());
                if entries.len() > limit {
                    let excess = entries.len() - limit;
                    entries.drain(..excess);
                    *offset += excess as u64;
                }
            }
            Self::To(whole, before) => {
                entries.clone_from(whole);
                *offset = *before;
            }
        }
    }
    fn onto_owned(self, entries: &mut Vec<Value>, offset: &mut u64, limit: usize) {
        match self {
            Self::By(added) => {
                entries.extend(added);
                if entries.len() > limit {
                    let excess = entries.len() - limit;
                    entries.drain(..excess);
                    *offset += excess as u64;
                }
            }
            Self::To(whole, before) => {
                *entries = whole;
                *offset = before;
            }
        }
    }
}

/// What the log keeps of one change to a plan: the plan's own fields as the change left
/// them, and of everything that grows only what the change set or added. A goal with a long
/// history is not written again for every step.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct GoalRecord {
    /// New accounting summaries in event order. An initial empty list also
    /// distinguishes a known-empty plan from an import made before this field.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub accounting: Option<Vec<Value>>,
    pub at_ms: i64,
    pub plan_id: String,
    pub agent_id: String,
    pub session: String,
    pub title: String,
    pub status: String,
    pub created_at: i64,
    pub updated_at: i64,
    pub completed_at: Option<i64>,
    pub revision: i64,
    pub recovery_enabled: i64,
    pub event_count: i64,
    pub last_event_at: Option<i64>,
    /// Subgoal rows this write added or replaced.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub subgoals: Vec<Value>,
    /// Whether the plan has a goal.
    pub goal: bool,
    /// The goal's fields the change set.
    #[serde(default, skip_serializing_if = "Map::is_empty")]
    pub set: Map<String, Value>,
    /// The goal's fields the change took away.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub unset: Vec<String>,
    /// The goal's continuation, when the change touched it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub continuation: Option<Map<String, Value>>,
    /// How the goal's history went on.
    #[serde(default, skip_serializing_if = "Grown::is_nothing")]
    pub history: Grown,
    /// How the history of a plan without a goal went on.
    #[serde(default, skip_serializing_if = "Grown::is_nothing")]
    pub plan_history: Grown,
    /// The steps the change made or changed, each whole.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub items: Vec<Item>,
    /// The document versions the change added.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub documents: Vec<Document>,
}

impl GoalRecord {
    /// A legacy keeper had counted history entries in this goal. Its surviving
    /// history is the baseline in the new ledger. An incoming ledger already
    /// uses event IDs, so preserve outstanding events and cap at its own tail.
    pub fn import_keeper_cursor(
        &mut self,
        plan: &Plan,
        source: Option<&[ledger::Event]>,
        baseline: i64,
    ) {
        let Some(updater) = plan
            .goal
            .as_ref()
            .and_then(|goal| goal.fields.get("updater"))
            .and_then(Value::as_object)
        else {
            return;
        };
        if !updater.get("through_ms").is_some_and(crate::python::truthy) {
            return;
        }
        let mut updater = updater.clone();
        let through = match source {
            None => baseline,
            Some(events) => updater
                .get("through_event")
                .and_then(Value::as_i64)
                .unwrap_or(0)
                .clamp(0, events.last().map_or(0, |event| event.event_id)),
        };
        updater.insert("through_event".into(), json!(through));
        self.set.insert("updater".into(), Value::Object(updater));
    }
}

/// Whose plan it is: the agent, and the name its session has.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Owner<'a> {
    pub agent_id: &'a str,
    pub session: &'a str,
}

/// What a command needs to know of the world around the goals.
pub struct World<'a> {
    pub now_ms: i64,
    /// The owner's conversation with its tool as it is bound right now, or empty.
    pub native_session: &'a str,
    /// The revision of the owner's queue.
    pub queue_revision: u64,
    /// A new piece of an id: this many bytes, in hex.
    pub token_hex: &'a mut dyn FnMut(usize) -> String,
    /// Whether the owner has a background job with this id in this generation.
    pub has_job: &'a dyn Fn(&str, u64) -> bool,
}

/// Serializable snapshot of a [`Plan`] for persisted idle boot-view caching.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PlanSnapshot {
    pub plan_id: String,
    pub agent_id: String,
    pub session: String,
    pub title: String,
    pub status: String,
    pub created_at: i64,
    pub updated_at: i64,
    pub completed_at: Option<i64>,
    pub revision: i64,
    pub recovery_enabled: i64,
    pub goal: Option<Goal>,
    pub subgoals: Vec<Value>,
    pub history: Vec<Value>,
    pub items: Vec<Item>,
    pub event_count: i64,
    pub last_event_at: Option<i64>,
    pub order: u64,
    #[serde(default, skip_serializing_if = "is_false")]
    pub dehydrated: bool,
}

/// Serializable snapshot of a [`GoalBook`] for persisted idle boot-view caching.
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
pub struct GoalBookSnapshot {
    pub accounting: BTreeMap<String, Vec<Value>>,
    pub plans: BTreeMap<String, PlanSnapshot>,
    pub documents: Vec<Document>,
    pub made: u64,
    #[serde(default, skip_serializing_if = "is_false")]
    pub documents_dehydrated: bool,
}

/// The goals and plans of one agent.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct GoalBook {
    // Bounded projections, shared by readers of the immutable agent view.
    accounting: BTreeMap<String, Arc<std::collections::VecDeque<Value>>>,
    plans: BTreeMap<String, Arc<Plan>>,
    /// Every version of every document, oldest first.
    documents: Vec<Arc<Document>>,
    made: u64,
    documents_dehydrated: bool,
}

