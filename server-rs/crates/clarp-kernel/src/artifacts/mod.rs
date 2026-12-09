//! Artifacts: what an agent made for its user, and what it asks its user.
//!
//! A document, a table, a change to the code, a run of a workflow, a plan: each is kept as a
//! record of its kind with what its kind needs, shown in the apps beside the conversation,
//! and changed by the agent as the work goes on. A request to the user (an approval, a
//! question, something to type) is an artifact too, with a decision on it: see
//! [`decisions`](self::decisions).
//!
//! These are the rules of the Python Host's `server/lib/artifacts.py`, word for word in what
//! they refuse, held to it by `tests/fixtures/artifact-vectors.json`
//! (`server-rs/tools/artifact-vectors.py`). An artifact belongs to the agent that made it
//! and is kept in that agent's log; what the apps ask across agents (the library, the inbox)
//! is answered from the agents' books together, by the functions here that take several.
//!
//! A recording, a film and a file are artifacts that name a file their agent published
//! ([`crate::media`]): one of its own, and as what it is. A report is a page of HTML
//! ([`reports`]): the page is kept beside the log and the artifact names it, with what the
//! report was version by version.
//!
//! Interactive forms and countdowns have their own rules below.

use std::collections::BTreeMap;
use std::sync::Arc;

use clarp_speech::markup::strip_hidden_blocks;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

use crate::goals::GoalBook;
use crate::media::MediaBook;

pub mod answers;
pub mod countdown;
pub mod decisions;
pub mod form_events;
pub mod forms;
pub mod moved;
pub mod render_spec;
pub mod reports;
pub mod updates;
pub mod voice_match;

mod book;
mod validate;
#[cfg(test)]
mod tests;

pub(crate) use validate::payload_as;
use validate::{payload, require_payload, shown_as_it_is, text_of};
pub use decisions::{Decision, Delivery};

/// The kinds of artifact the contract knows.
const TYPES: [&str; 16] = [
    "countdown",
    "html_form",
    "decision",
    "question",
    "plan",
    "document",
    "research",
    "code_change",
    "data",
    "audio",
    "video",
    "file",
    "release",
    "directory",
    "workflow_run",
    "story",
];
const STATUSES: [&str; 7] = [
    "draft",
    "active",
    "ready",
    "failed",
    "completed",
    "cancelled",
    "expired",
];
/// The states in which an artifact's work is over.
const OVER: [&str; 3] = ["completed", "cancelled", "expired"];
/// Kinds that are presentation only and are no longer listed.
const RETIRED: [&str; 4] = ["image", "image_gallery", "live_task", "event"];
/// The largest whole number a client can hold exactly.
const SAFE_INTEGER: i64 = 9_007_199_254_740_991;
/// Maximum single-clip duration for a video story segment (90 seconds).
pub const MAX_STORY_VIDEO_DURATION_SECS: i64 = 90;
/// Maximum single-clip duration for a video story segment in milliseconds (90,000 ms).
pub const MAX_STORY_VIDEO_DURATION_MS: i64 = MAX_STORY_VIDEO_DURATION_SECS * 1_000;

/// The fields of a payload that must be text, and are shown on the artifact itself.
const STRING_FIELDS: [&str; 30] = [
    "url",
    "thumbnail_url",
    "mime_type",
    "file_name",
    "content",
    "target_at",
    "source_url",
    "commit",
    "branch",
    "repository",
    "subject",
    "starts_at",
    "ends_at",
    "time_zone",
    "location",
    "notes",
    "version",
    "build",
    "environment",
    "diff",
    "path_label",
    "asset_id",
    "root",
    "relative_path",
    "provider",
    "run_id",
    "run_url",
    "workflow_name",
    "current_step",
    "conclusion",
];
const INTEGER_FIELDS: [&str; 9] = [
    "duration_ms",
    "size_bytes",
    "row_count",
    "source_count",
    "files_changed",
    "additions",
    "deletions",
    "total_steps",
    "completed_steps",
];
/// The fields of a payload that are shown on the artifact itself, in the order they are.
const PUBLIC_FIELDS: [&str; 51] = [
    "target_at",
    "url",
    "thumbnail_url",
    "mime_type",
    "file_name",
    "content",
    "source_url",
    "commit",
    "branch",
    "repository",
    "progress",
    "duration_ms",
    "size_bytes",
    "row_count",
    "source_count",
    "sources",
    "columns",
    "rows",
    "chart",
    "recipients",
    "subject",
    "starts_at",
    "ends_at",
    "time_zone",
    "location",
    "notes",
    "all_day",
    "version",
    "build",
    "environment",
    "files_changed",
    "additions",
    "deletions",
    "diff",
    "path_label",
    "artifact_ids",
    "asset_id",
    "asset_ids",
    "root",
    "relative_path",
    "provider",
    "run_id",
    "run_url",
    "workflow_name",
    "current_step",
    "conclusion",
    "total_steps",
    "completed_steps",
    "read_only",
    "connect_origins",
    "metadata",
];

/// How a call is refused: as a mistake of the caller's, as something the caller may not do,
/// or because what it names is taken.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Why {
    /// A mistake in what was asked: the Python Host's `ValueError`.
    Value,
    /// Not this caller's to do: `PermissionError`.
    Permission,
    /// A name that is taken: the database's own refusal, `IntegrityError`.
    Integrity,
    /// A refusal of a render spec, by its code; the message is its pointer
    /// ([`render_spec::Refusal`]).
    Spec(&'static str),
}

/// A call that is refused, in the words the Python Host uses.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Refused {
    pub why: Why,
    pub message: String,
}

impl std::fmt::Display for Refused {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for Refused {}

pub(crate) fn refuse<T>(message: impl Into<String>) -> Result<T, Refused> {
    Err(Refused {
        why: Why::Value,
        message: message.into(),
    })
}

pub(crate) fn forbid<T>(message: &str) -> Result<T, Refused> {
    Err(Refused {
        why: Why::Permission,
        message: message.to_string(),
    })
}

fn taken<T>(what: &str) -> Result<T, Refused> {
    Err(Refused {
        why: Why::Integrity,
        message: format!("UNIQUE constraint failed: {what}"),
    })
}

/// An artifact as it is kept.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Artifact {
    pub artifact_id: String,
    pub agent_id: String,
    pub session: String,
    /// Its kind: `document`, `data`, `plan`, `decision` and the others.
    #[serde(rename = "type")]
    pub kind: String,
    pub title: String,
    pub summary: String,
    pub status: String,
    /// What it is about, in the agent's own naming: a plan's id, a deployment.
    pub reference_id: String,
    pub payload: Map<String, Value>,
    pub created_at: i64,
    pub updated_at: i64,
    #[serde(default)]
    pub completed_at: Option<i64>,
    #[serde(default)]
    pub deleted_at: Option<i64>,
    #[serde(default)]
    pub archived_at: Option<i64>,
    #[serde(default)]
    pub pinned_at: Option<i64>,
    /// The request to the user, for a `decision` or a `question`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub decision: Option<Decision>,
    /// A report's page, by what it is: the page itself is kept beside the log, and the
    /// payload kept here is without it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub page: Option<reports::Page>,
    /// What a report was, version by version, without the pages themselves.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub revisions: Vec<reports::Revision>,
    /// The answers users gave to a form.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub submissions: Vec<forms::Submission>,
    /// The ids of answers to a form its user took back: never taken again, so that what
    /// they became for the agent is never mistaken for answers sent anew.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub taken_back: Vec<String>,
    /// The trace of the turn that published it, where the Host proved that turn by its token
    /// and it was the agent's running turn then: the same text as `trace_id` on that turn's
    /// rows. Set when it is made, and never after; empty otherwise, and for one kept before.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub source_trace_id: String,
}

/// An artifact hidden from the inbox, or shown there again, as the owner asks: with whether
/// that changed anything. One that changed since the owner saw it is refused.
pub fn archived(
    current: &Artifact,
    archived: bool,
    expected_updated_at: i64,
    now: i64,
) -> Result<(Artifact, bool), Refused> {
    if current.archived_at.is_some() == archived {
        return Ok((current.clone(), false));
    }
    if current.updated_at != expected_updated_at {
        return refuse("artifact changed");
    }
    let now = now.max(current.updated_at + 1);
    let changed = Artifact {
        archived_at: archived.then_some(now),
        updated_at: now,
        ..current.clone()
    };
    Ok((changed, true))
}

/// An artifact taken out of the library: the record stays, and nothing it points at is
/// touched. A request to the user has its own way out.
pub fn discarded(
    current: &Artifact,
    expected_updated_at: i64,
    now: i64,
) -> Result<(Artifact, bool), Refused> {
    if matches!(current.kind.as_str(), "decision" | "question") {
        return refuse("decisions and questions must use their dedicated dismissal endpoint");
    }
    if current.deleted_at.is_some() {
        return Ok((current.clone(), false));
    }
    if current.updated_at != expected_updated_at {
        return refuse("artifact changed");
    }
    let now = now.max(current.updated_at + 1);
    let changed = Artifact {
        deleted_at: Some(now),
        updated_at: now,
        pinned_at: None,
        ..current.clone()
    };
    Ok((changed, true))
}

/// What making or changing an artifact comes to.
#[derive(Debug, Clone, PartialEq)]
pub struct Made {
    pub artifact: Artifact,
    /// A report's page that came with the change: to be kept under [`reports::Page::blob`]
    /// before the artifact is written.
    pub page: Option<String>,
    /// Whether there is anything to write. A report that is published again as it is, or as
    /// it once was, is answered with the report as it stands.
    pub changed: bool,
}

impl Made {
    fn of(artifact: Artifact) -> Self {
        Self {
            artifact,
            page: None,
            changed: true,
        }
    }
}

/// What the log keeps of a change to an artifact: the artifact as the change left it.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ArtifactRecord {
    pub at_ms: i64,
    pub artifact: Artifact,
}

/// Who an artifact is made for: the agent, the name its session has, and what it is called.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Maker<'a> {
    pub agent_id: &'a str,
    pub session: &'a str,
    pub persona: &'a str,
}

/// What a call needs of the world around the artifacts.
pub struct Ctx<'a> {
    pub now_ms: i64,
    /// A new piece of an id: this many bytes, in hex.
    pub token_hex: &'a mut dyn FnMut(usize) -> String,
    /// Whether an artifact has this id anywhere on the Host.
    pub taken: &'a dyn Fn(&str) -> bool,
    /// The files the artifact's agent published: what a recording, a film or a file names.
    pub published: &'a MediaBook,
    /// Whether another agent has an artifact with this id that was not thrown away.
    pub elsewhere: &'a dyn Fn(&str) -> bool,
    /// The page that is kept under this name, when it is.
    pub page: &'a dyn Fn(&reports::Page) -> Option<String>,
}

/// What an artifact is to be made from.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct New {
    pub kind: String,
    pub title: String,
    pub summary: String,
    pub status: String,
    pub reference_id: String,
    /// `None` and null are an empty payload.
    pub payload: Option<Value>,
    pub artifact_id: String,
    /// The version a report that is published again follows.
    pub expected_version: Option<Value>,
    /// Only check it: what only a render spec can be (`?validate_only=1`).
    pub validate_only: bool,
    /// The trace of the turn that publishes it, as the Host proved it from the turn's token:
    /// never anything the caller wrote. Kept on a new artifact only.
    pub source_trace_id: String,
}

/// Which artifacts are listed.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct Listing {
    pub session: String,
    pub agent_id: String,
    pub kind: String,
    pub search: String,
    pub created_from: Option<i64>,
    pub created_to: Option<i64>,
    pub limit: i64,
    pub offset: i64,
    /// By when they were made, instead of by when they last changed.
    pub by_creation: bool,
}

/// The artifacts of one agent.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct ArtifactBook {
    artifacts: BTreeMap<String, Arc<Artifact>>,
}

pub(crate) fn is_true(value: &Value) -> bool {
    match value {
        Value::Null => false,
        Value::Bool(flag) => *flag,
        Value::String(text) => !text.is_empty(),
        Value::Number(number) => number.as_f64() != Some(0.0),
        Value::Array(items) => !items.is_empty(),
        Value::Object(fields) => !fields.is_empty(),
    }
}

pub(crate) fn clip(text: &str, max: usize) -> String {
    text.chars().take(max).collect()
}

/// A new id of a kind: `artifact-` or `decision-` and twelve bytes.
pub(crate) fn new_id(prefix: &str, ctx: &mut Ctx<'_>) -> String {
    format!("{prefix}-{}", (ctx.token_hex)(12))
}

fn valid_id(id: &str) -> bool {
    let plain = |c: char| c.is_ascii_alphanumeric() || "._:-".contains(c);
    (1..=180).contains(&id.chars().count()) && id.chars().all(plain)
}

/// A JSON value without the blocks that are never shown, in every text of it.
fn sanitized(value: &Value) -> Value {
    match value {
        Value::String(text) => Value::String(strip_hidden_blocks(text)),
        Value::Array(items) => Value::Array(items.iter().map(sanitized).collect()),
        Value::Object(fields) => Value::Object(
            fields
                .iter()
                .map(|(key, value)| (key.clone(), sanitized(value)))
                .collect(),
        ),
        other => other.clone(),
    }
}

/// A whole number, which a truth value is not.
fn whole(value: &Value) -> Option<i64> {
    match value {
        Value::Number(number) if number.is_i64() || number.is_u64() => number.as_i64(),
        _ => None,
    }
}


/// What a new artifact is, by what was asked for.
pub(crate) struct Opening {
    pub(crate) kind: String,
    pub(crate) status: String,
    pub(crate) title: String,
    pub(crate) artifact_id: String,
}

/// The state a change asks for: the one it names, or the one the artifact is in.
pub(crate) fn status_asked(current: &Artifact, data: &Value) -> Result<String, Refused> {
    let status = data
        .get("status")
        .filter(|value| is_true(value))
        .map_or_else(|| current.status.clone(), text_of)
        .to_lowercase();
    if !STATUSES.contains(&status.as_str()) {
        return refuse("unsupported artifact status");
    }
    Ok(status)
}

/// An artifact as a change leaves it: in the state, under the title and with the summary
/// the change names, with this payload.
pub(crate) fn applied(
    current: &Artifact,
    data: &Value,
    status: String,
    payload: Map<String, Value>,
    now: i64,
) -> Result<Artifact, Refused> {
    let given = |key: &str| data.get(key).filter(|value| is_true(value));
    let title = given("title").map_or_else(|| current.title.clone(), text_of);
    let title = strip_hidden_blocks(&title).trim().to_string();
    if title.is_empty() {
        return refuse("artifact title required");
    }
    let now = now.max(current.updated_at + 1);
    let completed_at = if status == current.status {
        current.completed_at
    } else {
        OVER.contains(&status.as_str()).then_some(now)
    };
    let summary = match data.get("summary") {
        Some(Value::Null) => "None".to_string(),
        Some(summary) => text_of(summary),
        None => current.summary.clone(),
    };
    Ok(Artifact {
        title: clip(&title, 300),
        summary: clip(&strip_hidden_blocks(&summary), 4_000),
        status,
        payload,
        updated_at: now,
        completed_at,
        ..current.clone()
    })
}

/// What making an artifact is refused with when nobody has the session it is asked for.
pub fn create_of_nobody(new: &New) -> Refused {
    let reserved = matches!(
        new.kind.trim().to_lowercase().as_str(),
        "decision" | "question" | "plan"
    );
    let message = if reserved {
        format!("{} must use its dedicated lifecycle endpoint", new.kind)
    } else {
        "unknown agent session".to_string()
    };
    Refused {
        why: Why::Value,
        message,
    }
}

/// An agent's artifacts with what is needed to show them: who the agent is, and its plans.
#[derive(Clone, Copy)]
pub struct Shelf<'a> {
    pub maker: Maker<'a>,
    pub artifacts: &'a ArtifactBook,
    pub goals: &'a GoalBook,
}

/// One artifact by its id, among the artifacts of several agents, as it is shown.
pub fn get(shelves: &[Shelf<'_>], artifact_id: &str, now: i64) -> Option<Value> {
    shelves.iter().find_map(|shelf| {
        let artifact = shelf.artifacts.get(artifact_id)?;
        let mut row = artifact.public(shelf.maker.persona, shelf.goals, now);
        if let Some(submission) = artifact.latest_html_submission() {
            row["latest_submission"] = submission.receipt(artifact_id);
        }
        Some(row)
    })
}

/// The library: the artifacts of several agents that fit, newest first, one page of them.
pub fn list(shelves: &[Shelf<'_>], listing: &Listing, now: i64) -> Vec<Value> {
    let needle = clip(&listing.search.to_lowercase(), 200);
    let fits = |artifact: &&Artifact| {
        artifact.listed()
            && (listing.session.is_empty() || artifact.session == listing.session)
            && (listing.agent_id.is_empty() || artifact.agent_id == listing.agent_id)
            && (listing.kind.is_empty() || artifact.kind == listing.kind)
            && (needle.is_empty()
                || artifact.title.to_lowercase().contains(&needle)
                || artifact.summary.to_lowercase().contains(&needle))
            && listing
                .created_from
                .is_none_or(|from| artifact.created_at >= from)
            && listing.created_to.is_none_or(|to| artifact.created_at < to)
    };
    let mut found: Vec<(&Shelf<'_>, &Artifact)> = shelves
        .iter()
        .flat_map(|shelf| {
            shelf
                .artifacts
                .artifacts()
                .filter(fits)
                .map(move |a| (shelf, a))
        })
        .collect();
    let time = |artifact: &Artifact| {
        if listing.by_creation {
            artifact.created_at
        } else {
            artifact.updated_at
        }
    };
    found.sort_by(|(_, left), (_, right)| {
        time(right)
            .cmp(&time(left))
            .then_with(|| right.artifact_id.cmp(&left.artifact_id))
    });
    let limit = usize::try_from(listing.limit.clamp(1, 500)).unwrap_or(1);
    let offset = usize::try_from(listing.offset.max(0)).unwrap_or(0);
    found
        .into_iter()
        .skip(offset)
        .take(limit)
        .map(|(shelf, artifact)| artifact.public(shelf.maker.persona, shelf.goals, now))
        .collect()
}

/// The artifacts their owner pinned, the one pinned last first.
pub fn list_pinned(shelves: &[Shelf<'_>], limit: i64, now: i64) -> Vec<Value> {
    let mut found: Vec<(&Shelf<'_>, &Artifact, i64)> = shelves
        .iter()
        .flat_map(|shelf| {
            shelf.artifacts.artifacts().filter_map(move |artifact| {
                let pinned_at = artifact.pinned_at.filter(|_| artifact.listed())?;
                Some((shelf, artifact, pinned_at))
            })
        })
        .collect();
    found.sort_by_key(|(_, artifact, pinned_at)| {
        std::cmp::Reverse((*pinned_at, artifact.artifact_id.clone()))
    });
    found
        .into_iter()
        .take(usize::try_from(limit.clamp(1, 500)).unwrap_or(1))
        .map(|(shelf, artifact, _)| artifact.public(shelf.maker.persona, shelf.goals, now))
        .collect()
}

