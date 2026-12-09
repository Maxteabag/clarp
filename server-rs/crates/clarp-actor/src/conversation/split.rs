//! Turn audience tracking, coordination-turn splitting, and row restamping.

use std::collections::{BTreeSet, HashSet};

use clarp_kernel::agent::AgentEvent;
use clarp_kernel::conversation::{Entry, ToolCall, TurnEnd};
use clarp_kernel::journal::{Batch, coordination_key, kind, mixed_coordination_key, mixed_turn};
use clarp_kernel::turn::{TurnEvent, TurnId};
use clarp_ports::log::{AgentLog, Item, Kinds, NewItem, Seq};
use serde::{Deserialize, Serialize};

use crate::ActorError;
use super::{CHUNK, Draft, corrupt};

/// Whether a turn answers another agent: its acceptance, found by its key when it was marked
/// so. One look by key, whatever the size of the conversation.
pub fn mark_of(log: &dyn AgentLog, turn: u64) -> Result<Option<String>, ActorError> {
    if mixed(log, turn)? {
        return Ok(None);
    }
    original_mark(log, turn)
}

pub(crate) fn original_mark(log: &dyn AgentLog, turn: u64) -> Result<Option<String>, ActorError> {
    let Some(stored) = log.find(&coordination_key(turn))? else {
        return Ok(None);
    };
    let event: AgentEvent =
        serde_json::from_slice(&stored.body).map_err(|error| corrupt(&stored, error))?;
    Ok(match event {
        AgentEvent::Turn {
            change: TurnEvent::Accepted { coordination, .. },
            ..
        } => coordination,
        _ => None,
    })
}

pub(super) fn restamp_key(id: &str) -> String {
    format!("coordination-row-{id}")
}

pub(super) fn mixed_record(log: &dyn AgentLog, turn: u64) -> Result<Option<Item>, ActorError> {
    Ok(log
        .find(&mixed_coordination_key(turn))?
        .filter(|item| item.kind == kind::MIXED_TURN))
}

/// Whether a turn that answers another agent was split by a message of the user's read into
/// it: rows after the split are the user's, until a note answers the user (rule FU).
pub(crate) fn split_by_the_user(log: &dyn AgentLog, turn: u64) -> Result<bool, ActorError> {
    Ok(
        mixed_record(log, turn)?.is_some_and(|item| !item.body.is_empty())
            && original_mark(log, turn)?.is_some(),
    )
}

pub(crate) fn mixed(log: &dyn AgentLog, turn: u64) -> Result<bool, ActorError> {
    Ok(mixed_record(log, turn)?.is_some())
}

/// Rows in flight at the echo retain their original audience even if they
/// are written or updated after the echo. All other rows follow journal order.
#[derive(Serialize, Deserialize)]
pub(super) struct Split {
    earlier: BTreeSet<String>,
}

#[derive(Clone, Copy, Default)]
pub(crate) struct OpenRows<'a> {
    pub(crate) drafts: &'a [Draft],
    pub(crate) calls: &'a [ToolCall],
}

/// Record the audience boundary just after the follow-up row, in the same
/// transaction that records the tool's read. A legacy empty mark was a full
/// reveal and keeps its meaning.
pub(crate) fn split(
    batch: &mut Batch<'_>,
    turn: TurnId,
    open: OpenRows<'_>,
    at: i64,
) -> Result<bool, ActorError> {
    if mark_of(batch.log(), turn.0)?.is_none() {
        return Ok(false);
    }
    let split = Split {
        earlier: open
            .drafts
            .iter()
            .map(|draft| draft.id.clone())
            .chain(open.calls.iter().map(|call| call.id.clone()))
            .collect(),
    };
    let mut item = mixed_turn(turn.0, at);
    item.body = serde_json::to_vec(&split).map_err(|error| {
        ActorError::Corrupt(format!("could not write audience boundary: {error}"))
    })?;
    batch.item(item);
    Ok(true)
}

/// The writes that reveal an existing turn when a trusted relay uses its trace.
/// A waiting message still has no rows to restamp.
pub(crate) fn loosen_from(
    log: &dyn AgentLog,
    turn: TurnId,
    first: Option<Seq>,
    at: i64,
) -> Result<Vec<NewItem>, ActorError> {
    let mut items = Vec::new();
    if mark_of(log, turn.0)?.is_none() {
        return Ok(items);
    }
    if let Some(first) = first {
        let end = log
            .find(&format!("t-{}", turn.0))?
            .map_or(Seq::MAX, |row| row.seq);
        let mut after = first.saturating_sub(1);
        let mut stamped = HashSet::new();
        while after < end {
            let rows = log.read_after(after, kind::ROWS, CHUNK)?;
            let Some(last) = rows.last() else { break };
            after = last.seq;
            for row in rows
                .iter()
                .take_while(|row| row.seq < end)
                .filter(|row| row.turn == Some(turn.0))
            {
                let Some(entry) = Entry::from_item(row).map_err(|error| corrupt(row, error))?
                else {
                    continue;
                };
                let id = entry.id();
                if stamped.insert(id.to_owned()) {
                    items.push(
                        NewItem::new(kind::AUDIENCE_ROW, at, id.as_bytes().to_vec())
                            .in_turn(turn.0)
                            .keyed(restamp_key(id)),
                    );
                }
            }
        }
    }
    items.push(mixed_turn(turn.0, at));
    Ok(items)
}

pub(super) fn recorded_end(log: &dyn AgentLog, turn: u64) -> Result<Option<(TurnEnd, Seq)>, ActorError> {
    if let Some(stored) = log.find(&format!("t-{turn}"))?
        && let Some(Entry::TurnEnd(end)) =
            Entry::from_item(&stored).map_err(|error| corrupt(&stored, error))?
    {
        return Ok(Some((end, stored.seq)));
    }
    Ok(None)
}

/// What happened in a split turn from its split on, in the log's order: each of the turn's notes
/// (`true`) and each message of the user's read into it (`false`), by place. A reply written
/// after a note that came after the user's latest message there belongs to the agents again:
/// the agent answered the user in the note, and what it says after is for the agent it works
/// for (rule FU). Decided by place alone, so a row is never shown and later hidden.
pub(super) fn split_marks(log: &dyn AgentLog, turn: u64, split: Seq) -> Result<Vec<(Seq, bool)>, ActorError> {
    let end = recorded_end(log, turn)?.map_or(Seq::MAX, |(_, seq)| seq);
    // The echo writes the joined message immediately before the split marker.
    let mut after = split.saturating_sub(2);
    let mut marks = Vec::new();
    loop {
        let rows = log.read_after(after, Kinds::range(kind::MESSAGE, kind::AGENT_NOTE), CHUNK)?;
        let Some(last) = rows.last() else {
            break;
        };
        after = last.seq;
        for row in rows.iter().take_while(|row| row.seq < end) {
            match row.kind {
                kind::AGENT_NOTE if row.turn == Some(turn) => marks.push((row.seq, true)),
                kind::MESSAGE if row.turn != Some(turn) => {
                    let entry = Entry::from_item(row).map_err(|error| corrupt(row, error))?;
                    if let Some(Entry::Message(message)) = entry
                        && message.origin.is_user_send()
                        && joined_read(log, row)?
                    {
                        marks.push((row.seq, false));
                    }
                }
                _ => {}
            }
        }
        if rows.len() < CHUNK || last.seq >= end {
            break;
        }
    }
    Ok(marks)
}

/// Whether this message row was written by the read of a message joined into a running turn:
/// the receipt of that read is written immediately before it.
pub(super) fn joined_read(log: &dyn AgentLog, row: &Item) -> Result<bool, ActorError> {
    let Some(receipt) = log
        .read_before(row.seq, Kinds::only(kind::AGENT_EVENT), 1)?
        .pop()
    else {
        return Ok(false);
    };
    Ok(receipt.turn == row.turn
        && matches!(
            serde_json::from_slice::<AgentEvent>(&receipt.body)
                .map_err(|error| corrupt(&receipt, error))?,
            AgentEvent::JoinRead { .. }
        ))
}

/// Whether the latest of the marks before this place is a note.
fn after_a_note(marks: &[(Seq, bool)], seq: Seq) -> bool {
    marks
        .iter()
        .take_while(|(at, _)| *at < seq)
        .last()
        .is_some_and(|(_, note)| *note)
}

pub(super) enum TurnAudience {
    User {
        restamped: bool,
    },
    Agents {
        sender: String,
        split: Option<(Seq, Split)>,
        /// The notes and the user's messages after the split, by place ([`split_marks`]).
        marks: Vec<(Seq, bool)>,
    },
}

impl TurnAudience {
    /// The agent a row at this place answers, when the row is the agents' (`reply`: the row
    /// is the agent's text, as a draft or written).
    pub(super) fn sender(&self, id: &str, seq: Seq, reply: bool) -> Option<&str> {
        match self {
            Self::Agents {
                sender,
                split,
                marks,
            } if split.as_ref().is_none_or(|(at, split)| {
                seq < *at || split.earlier.contains(id) || (reply && after_a_note(marks, seq))
            }) =>
            {
                Some(sender)
            }
            _ => None,
        }
    }
}
