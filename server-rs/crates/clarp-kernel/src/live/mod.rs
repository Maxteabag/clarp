//! Live items: an agent's open turn as items that appear, grow and settle in place.
//!
//! An app that shows an agent at work does not ask again and again what happened. It is sent
//! small operations (an item appeared, its text grew, a tool printed lines, it settled, the
//! status line changed, the turn ended) and changes the view it holds of the turn by them.
//! `docs/live-items.md` in the repository is the contract.
//!
//! Three things are here, none with I/O or a clock of its own:
//!
//! - [`View`], the reducer every client runs over the events and over a snapshot. The Host
//!   runs the same one, so what it answers to `GET /live` is by construction what a client
//!   that saw every event holds.
//! - [`Hub`], one agent's side of it on the Host. What is seen of a turn becomes events,
//!   numbered one by one; growth of a text or of a tool's output is held back for a moment,
//!   so that a fast stream is a few events a second and not hundreds.
//! - [`Glimpse`], what a backend saw of a running turn, in words every backend can say it in.
//!
//! All of it is the Python Host's (`server/lib/live_projection.py`, `live_core.py`,
//! `live_claude.py`, `tool_output.py`), held to it by `tests/fixtures/live-vectors.json`,
//! which `server-rs/tools/live-vectors.py` writes: the recorded streams of the contract, and
//! what the Python hub sent for many scripted turns.
//!
//! What lasts of a turn is in the agent's log. Nothing here is kept: a Host that starts
//! again builds the view of a running turn from that turn's own records, under a new epoch,
//! and a client that sees the epoch change asks for the snapshot.

use std::collections::{HashMap, HashSet};

use serde_json::{Map, Value, json};

/// How many of a tool's last lines an item holds.
pub const OUTPUT_TAIL_LINES: usize = 50;
/// What a client must do when it missed something: ask for the snapshot.
pub const FETCH_LIVE: &str = "fetch_live";
/// How long the growth of a text is held back before it is sent, in milliseconds.
pub const TEXT_PACE_MS: i64 = 100;
/// How long a tool's new lines are held back.
pub const OUTPUT_PACE_MS: i64 = 250;
/// No line of a tool's output is shown longer than this.
const LINE_SIGNS: usize = 400;
/// A reasoning item's headline is no longer than this.
const TITLE_SIGNS: usize = 80;
/// How much of what a tool was given an item shows: this many fields, none longer than
/// [`LINE_SIGNS`].
const PREVIEW_FIELDS: usize = 8;
/// How many lines of an edit an item shows.
const DIFF_LINES: usize = 40;

type Fields = Map<String, Value>;

/// Whether Python takes a value for true: nothing, zero, and what is empty are not.
pub fn truthy(value: &Value) -> bool {
    match value {
        Value::Null => false,
        Value::Bool(flag) => *flag,
        Value::String(text) => !text.is_empty(),
        Value::Number(number) => number.as_f64() != Some(0.0),
        Value::Array(items) => !items.is_empty(),
        Value::Object(fields) => !fields.is_empty(),
    }
}

fn text_of(value: &Value) -> &str {
    value.as_str().unwrap_or("")
}

fn whole_of(value: &Value) -> i64 {
    value.as_i64().unwrap_or(0)
}

fn idle() -> Value {
    json!({"state": "idle"})
}

/// Whether an item is still to settle.
fn unsettled(item: &Value) -> bool {
    matches!(text_of(&item["status"]), "pending" | "running")
}

/// Fields that are absent stay, `null` clears, objects merge, other values replace.
fn merge_patch(target: &mut Fields, patch: &Fields) {
    for (key, value) in patch {
        match (target.get_mut(key), value) {
            (Some(Value::Object(held)), Value::Object(given)) => merge_patch(held, given),
            _ => {
                target.insert(key.clone(), value.clone());
            }
        }
    }
}

/// Adds lines to the end of a tool item's output and keeps the last of them.
fn append_output(item: &mut Fields, lines: &[Value], total_lines: i64) {
    let tool = item.entry("tool").or_insert_with(|| json!({}));
    if !tool.is_object() {
        *tool = json!({});
    }
    let Some(tool) = tool.as_object_mut() else {
        return;
    };
    if !tool.get("output").is_some_and(Value::is_object) {
        tool.insert(
            "output".to_string(),
            json!({"tail": [], "total_lines": 0, "truncated": false, "exit_code": null}),
        );
    }
    let Some(output) = tool.get_mut("output").and_then(Value::as_object_mut) else {
        return;
    };
    let tail_len = match output.get_mut("tail") {
        Some(Value::Array(tail)) => {
            tail.extend(lines.iter().cloned());
            let excess = tail.len().saturating_sub(OUTPUT_TAIL_LINES);
            if excess > 0 {
                tail.drain(..excess);
            }
            tail.len()
        }
        _ => {
            let keep_from = lines.len().saturating_sub(OUTPUT_TAIL_LINES);
            let fresh = lines[keep_from..].to_vec();
            let len = fresh.len();
            output.insert("tail".to_string(), Value::Array(fresh));
            len
        }
    };
    let held = i64::try_from(tail_len).unwrap_or(i64::MAX);
    output.insert("total_lines".to_string(), json!(total_lines));
    output.insert("truncated".to_string(), json!(total_lines > held));
}

mod format;
mod hub;
mod items;
mod view;

#[cfg(test)]
mod tests;

pub use format::{diff_stats, output_tail, preview, reasoning_title};
pub use hub::empty_snapshot;
pub use view::View;

/// A tool call as it is first shown, or shown again with more known of it.
#[derive(Debug, Clone, Copy)]
pub struct ToolStart<'a> {
    pub name: &'a str,
    /// The provider's own id of the call.
    pub call_id: &'a str,
    pub category: &'a str,
    pub label: &'a str,
    pub command: Option<&'a str>,
    /// The short fields of what the tool was given. `None`: not known yet.
    pub input_preview: Option<&'a Fields>,
}

/// What a backend saw of a running turn. The same for every backend: what each reads in its
/// own tool's output becomes these, and the hub makes the items of them.
#[derive(Debug, Clone, PartialEq)]
pub enum Glimpse {
    /// A message of the agent, as it stands now. `row` is the row of the conversation the
    /// text is written into, said when the message is first seen.
    Message {
        id: String,
        text: String,
        row: Option<String>,
    },
    /// The summary of what the model thinks, as it stands now.
    Reasoning {
        id: String,
        text: String,
    },
    /// A tool call: first by its name alone, and when what it was given is whole, with that.
    Tool {
        id: String,
        call_id: String,
        name: String,
        input: Value,
        whole: bool,
    },
    Output {
        id: String,
        lines: Vec<String>,
        total: i64,
    },
    Patch {
        id: String,
        fields: Value,
    },
    /// A call whose output was already followed to its last line.
    Settled {
        id: String,
        failed: bool,
        exit_code: Option<i64>,
    },
    /// A tool returned. `exit_code` is the code its command ended with, for a tool that
    /// says one; without one, a tool that failed is told as 1 and one that did not as 0.
    Returned {
        id: String,
        content: Value,
        failed: bool,
        exit_code: Option<i64>,
    },
    /// The agent's plan for the turn, whole: each step with its text and where it stands
    /// (`pending`, `in_progress`, `completed`). `prefix` is what the ids of this backend's
    /// items begin with.
    Plan {
        prefix: String,
        steps: Value,
    },
    /// A message or a summary is whole.
    Done {
        id: String,
    },
    /// The context is being made smaller, or that is over. `prefix` is what the ids of this
    /// backend's items begin with.
    Compacting {
        prefix: String,
        over: bool,
    },
}

/// How many of the rows read into a turn it carries, the newest ([`Hub::read_rows`]).
pub const READ_ROWS_KEPT: usize = 20;

/// A message read with the turn's own at its start, in its prompt (`read_rows_at`).
pub const READ_AT_START: &str = "start";
/// A message steered into the turn's process as it ran (`read_rows_at`).
pub const STEER: &str = "steer";

/// One agent's live items on the Host.
#[derive(Debug, Clone)]
pub struct Hub {
    /// Names this run of the Host: a client that sees another one asks for the snapshot.
    epoch: String,
    agent_id: String,
    session: String,
    /// The conversation the view is of. Empty before the first turn.
    conv: String,
    begun: bool,
    view: View,
    /// Growth that is held back: of texts, and of tools' output with the count of all lines.
    pending_text: HashMap<String, String>,
    pending_output: HashMap<String, (Vec<String>, i64)>,
    /// The items with growth held back, in the order it came.
    order: Vec<String>,
    /// When what is held back is sent at the latest.
    due_ms: Option<i64>,
    ordinal: i64,
    /// The group a tool that looks at things joins: the first of the run it is in.
    explore_group: Option<String>,
    /// Why the turn waits for an account, while it does.
    account_wait: Option<String>,
    /// What the tool says while it asks a provider again that would not answer.
    provider_retry: Option<String>,
    /// The messages only grow into answers ([`Hub::growing`]): a message is not an answer
    /// (`commentary`) until the turn decides it is one, and is then `final` for good. Else,
    /// as the recorded streams of the live layer have it, a message is `final` from its
    /// start and the next tool makes it narration.
    grows: bool,
    /// The newest message no work came after: an answer if the turn decides so.
    pending: Option<String>,
    /// The newest message since the last that was decided: the turn's end decides it.
    last_words: Option<String>,
    /// Every row the running turn read, also those its `read_rows` no longer holds: a row is
    /// added once, however often the rows read are told again (issue 808).
    read_seen: HashSet<String>,
}
