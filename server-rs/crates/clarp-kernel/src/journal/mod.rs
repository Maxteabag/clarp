//! The agent and its log together: write first, then change.
//!
//! [`Recorder`] is the agent's state with the log it is rebuilt from. Whatever happens is first
//! appended to the log in one transaction, and only when that append has succeeded is the state
//! changed and the effects handed out. If the append fails, nothing happened: the state is as it
//! was and the caller is told. Opening a recorder replays the log, so a process that died at any
//! point comes back in the state of its last successful append.
//!
//! Things that happen together are written together, as a [`Batch`]: a message and the turn it
//! becomes; what a stretch of a tool's output means, with the position in that output the log
//! has now reached. There is never one without the other.


pub mod kind;
pub mod team_transit;

mod batch;
mod recorder;
mod turn_sessions;
#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests;

use std::collections::{HashMap, HashSet};

use clarp_ports::log::{AgentLog, Kinds, LogError, NewItem, Seq};
use serde::{Deserialize, Serialize};

use crate::agent::{Agent, AgentEvent, Effect, Refusal};
use crate::artifacts::forms;
use crate::conversation::Message;
use crate::turn::{Admission, IllegalTransition, Origin, TurnEvent, TurnId};

const PAGE: usize = 256;

/// How far into a turn's spool the log has got: everything before `offset` is in the log.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct SpoolCursor {
    pub turn: TurnId,
    pub offset: u64,
}

#[derive(Debug)]
pub enum JournalError {
    Log(LogError),
    /// An item that should hold an event does not.
    Corrupt {
        seq: Seq,
        why: String,
    },
    /// The log holds a history that cannot have happened.
    Illegal {
        seq: Seq,
        transition: IllegalTransition,
    },
    /// Something could not be put into words for the log. Nothing was written.
    Encode(String),
    Refused(Refusal),
}

impl std::fmt::Display for JournalError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Log(error) => write!(f, "{error}"),
            Self::Corrupt { seq, why } => write!(f, "log item {seq} is not an event: {why}"),
            Self::Illegal { seq, transition } => write!(f, "log item {seq}: {transition}"),
            Self::Encode(why) => write!(f, "an item could not be written: {why}"),
            Self::Refused(refusal) => write!(f, "{refusal}"),
        }
    }
}

impl std::error::Error for JournalError {}

impl From<LogError> for JournalError {
    fn from(error: LogError) -> Self {
        Self::Log(error)
    }
}

/// A message on its way to an agent.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Incoming {
    /// The message's id. A second message with the same id is the same message, sent again.
    pub key: Option<String>,
    pub body: Vec<u8>,
    pub origin: Origin,
    pub admission: Admission,
    /// Another agent addresses this one: its id ("" for a peer Host's agent); `None`: the
    /// user's. The turn the message becomes is marked so in its acceptance.
    pub coordination: Option<String>,
    pub user_word: bool,
}

/// What a message did: where it is in the log, and what the actor must now do.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Accepted {
    pub message_seq: Seq,
    /// The turn the message became. `None` when this was a message the log already held.
    pub turn: Option<TurnId>,
    /// The log already held this message: nothing was written and nothing is to be done.
    pub duplicate: bool,
    /// The message is in the conversation. One that was left for later and has to wait is not,
    /// until its turn starts.
    pub entered: bool,
    pub effects: Vec<Effect>,
}

/// What a batch did, once it is in the log.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Committed {
    /// The position of the batch's first item. 0 when the batch was empty.
    pub first_seq: Seq,
    /// The position of the batch's last item. 0 when the batch was empty.
    pub last_seq: Seq,
    pub events: Vec<AgentEvent>,
    pub effects: Vec<Effect>,
}

impl Committed {
    /// The position of the item that [`Batch::item`] put at `index`.
    pub fn seq_of(&self, index: usize) -> Seq {
        self.first_seq + index as Seq
    }

    pub fn is_empty(&self) -> bool {
        self.first_seq == 0
    }
}

/// What became of the wish to change the words of a waiting message.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Reworded {
    Done,
    /// It does not wait: it ran, was taken back, or never was.
    NotWaiting,
    /// It waits its turn in the conversation, where a build before issue 491 wrote it when it
    /// was said: what was said stands.
    InConversation,
}

/// Replayed in-memory state of a [`Recorder`], detached from its log handle so a
/// read-only glance can hand its replayed state straight to the writable opening
/// when the log's tail has not moved.
#[derive(Clone)]
pub struct RecorderState {
    experience: crate::experience::History,
    turn_sessions: turn_sessions::TurnSessions,
    agent: Agent,
    shown_waiting: HashSet<TurnId>,
    waiting_answers: HashSet<TurnId>,
    cursor: Option<SpoolCursor>,
    last_seq: Seq,
    conversation_seq: Seq,
    row_ts: i64,
    team_effect_seq: Seq,
    floor: Seq,
}

impl RecorderState {
    /// The log tail position this snapshot was built from.
    pub fn last_seq(&self) -> Seq {
        self.last_seq
    }
}

/// Cursor over one log kind's ascending `seq` stream, used to merge indexed single-kind reads
/// without scanning unrelated kinds (such as historical spool cursors or conversation rows).
struct KindCursor {
    kind: u16,
    after: Seq,
    page: std::vec::IntoIter<clarp_ports::log::Item>,
    head: Option<clarp_ports::log::Item>,
    done: bool,
}

impl KindCursor {
    fn open(log: &dyn AgentLog, kind: u16) -> Result<Self, JournalError> {
        let mut cursor = Self {
            kind,
            after: 0,
            page: Vec::new().into_iter(),
            head: None,
            done: false,
        };
        cursor.advance(log)?;
        Ok(cursor)
    }

    fn advance(&mut self, log: &dyn AgentLog) -> Result<(), JournalError> {
        if let Some(item) = self.page.next() {
            self.head = Some(item);
            return Ok(());
        }
        if self.done {
            self.head = None;
            return Ok(());
        }
        let fetched = log.read_after(self.after, Kinds::only(self.kind), PAGE)?;
        if let Some(last) = fetched.last() {
            self.after = last.seq;
            self.done = fetched.len() < PAGE;
            self.page = fetched.into_iter();
            self.head = self.page.next();
        } else {
            self.done = true;
            self.head = None;
        }
        Ok(())
    }

    fn peek_seq(&self) -> Option<Seq> {
        self.head.as_ref().map(|item| item.seq)
    }

    fn take(&mut self, log: &dyn AgentLog) -> Result<Option<clarp_ports::log::Item>, JournalError> {
        let item = self.head.take();
        if item.is_some() {
            self.advance(log)?;
        }
        Ok(item)
    }
}

pub struct Recorder {
    log: Box<dyn AgentLog>,
    experience: crate::experience::History,
    turn_sessions: turn_sessions::TurnSessions,
    agent: Agent,
    // In-process queue fence, deliberately separate from the agent’s journaled state.
    transit_held: bool,
    /// Legacy waiting turns that already have a conversation row.
    shown_waiting: HashSet<TurnId>,
    /// Form answer deliveries among the queued turns, recovered from their stored prompts.
    waiting_answers: HashSet<TurnId>,
    cursor: Option<SpoolCursor>,
    /// The position of the newest item. This recorder is the log's one writer, so it knows.
    last_seq: Seq,
    /// The position of the newest item of the conversation: 0 when it has none.
    conversation_seq: Seq,
    /// The time of the newest row of the conversation: a row written after it is later
    /// ([`Batch::commit`]).
    row_ts: i64,
    team_effect_seq: Seq,
    /// Where the agent was last started again: its conversation, as it is read, is what
    /// was written after this. 0: it never was.
    floor: Seq,
}

/// The key of the acceptance of a turn that answers another agent. Not `c-`, which a reply's
/// commentary is keyed by (`c-<reply id>`).
pub fn coordination_key(turn: u64) -> String {
    format!("coordination-{turn}")
}

/// The mark of a turn that also carries the user's word.
pub fn mixed_coordination_key(turn: u64) -> String {
    format!("coordination-mixed-{turn}")
}

pub fn mixed_turn(turn: u64, at: i64) -> NewItem {
    NewItem::new(kind::MIXED_TURN, at, Vec::new())
        .in_turn(turn)
        .keyed(mixed_coordination_key(turn))
}

/// Every row is later than the row above it in the conversation: a row written now that would
/// share its millisecond with the row before it, or come before it, is given that row's time
/// and one millisecond more. A client orders rows by time, and one that keeps the order rows
/// came in on a tie would otherwise draw a message that waited for its turn above the answer
/// before it, which ended in the same millisecond (issue 798). A call that is a row by itself
/// and is written again (when it ends) keeps the time of its first writing, as the log holds
/// it: it stands where it first stood. Its first writing is moved like any row. A row brought
/// from another Host keeps its own time. `newest`: the time of the newest row already in the
/// log. Answers the time of the newest row once these are written.
fn later_rows(
    items: &mut [NewItem],
    mut newest: i64,
    log: &dyn AgentLog,
) -> Result<i64, JournalError> {
    // The calls written in this batch, by key, with the time their first writing was given.
    let mut calls: HashMap<String, i64> = HashMap::new();
    for item in items.iter_mut().filter(|item| kind::ROWS.has(item.kind)) {
        let again = match (item.kind, item.key.as_deref()) {
            (kind::TOOL, Some(key)) => match calls.get(key) {
                Some(first) => Some(*first),
                None => log.find(key)?.map(|stored| stored.ts_ms),
            },
            _ => None,
        };
        match again {
            Some(first) => item.ts_ms = first,
            None if item.kind != kind::IMPORTED => {
                item.ts_ms = item.ts_ms.max(newest.saturating_add(1));
            }
            None => {}
        }
        if item.kind == kind::TOOL
            && let Some(key) = &item.key
        {
            calls.entry(key.clone()).or_insert(item.ts_ms);
        }
        newest = newest.max(item.ts_ms);
    }
    Ok(newest)
}

/// The key of the item that says which message a trace belongs to ([`kind::TRACE`]).
pub fn trace_key(trace: &str) -> String {
    format!("trace-{trace}")
}

fn event_item(event: &AgentEvent, ts_ms: i64) -> Result<NewItem, JournalError> {
    let body = serde_json::to_vec(event).map_err(|e| JournalError::Encode(e.to_string()))?;
    let written_as = match event {
        AgentEvent::Repaired { .. } => kind::NOTE,
        AgentEvent::TransitCheckpointExpected { .. } => kind::TRANSIT_CHECKPOINT_INTENT,
        _ => kind::AGENT_EVENT,
    };
    let mut item = NewItem::new(written_as, ts_ms, body);
    // A turn that answers another agent is found by its key: once per turn on a page, never by
    // reading the conversation.
    if let AgentEvent::Turn {
        turn,
        change: TurnEvent::Accepted {
            coordination: Some(_),
            ..
        },
    } = event
    {
        item.key = Some(coordination_key(turn.0));
    }
    item.turn = match event {
        AgentEvent::Turn { turn, .. }
        | AgentEvent::Joined { turn, .. }
        | AgentEvent::JoinRead { turn, .. }
        | AgentEvent::JoinSettled { turn, .. }
        | AgentEvent::StopRequested { turn, .. }
        | AgentEvent::SentNow { turn, .. }
        | AgentEvent::Reworded { turn, .. }
        | AgentEvent::Compacted { turn, .. }
        | AgentEvent::HeldUnsentForMove { turn } => Some(turn.0),
        AgentEvent::TransitCheckpointExpected { checkpoint } => Some(checkpoint.turn.0),
        AgentEvent::TakeoverSelected { selected } => Some(selected.start.from.0),
        AgentEvent::TakeoverOffered { from, .. } | AgentEvent::TakeoverCleared { from } => {
            Some(from.0)
        }
        AgentEvent::MoveMarked { .. }
        | AgentEvent::Paused { .. }
        | AgentEvent::StopReleasedWaiting { .. }
        | AgentEvent::Resumed { .. }
        | AgentEvent::Adopted { .. }
        | AgentEvent::TookUp { .. }
        | AgentEvent::StartedAgain { .. }
        | AgentEvent::ChangedTool { .. }
        | AgentEvent::Repaired { .. }
        | AgentEvent::Labelled { .. } => None,
    };
    Ok(item)
}

/// A waiting message's body as its row keeps it: with the moment it was sent
/// ([`crate::conversation::SENT_AT`]). A body that is no JSON object is kept as it is.
fn sent(body: Vec<u8>, at_ms: i64) -> Vec<u8> {
    let Ok(serde_json::Value::Object(mut message)) = serde_json::from_slice(&body) else {
        return body;
    };
    message.insert(crate::conversation::SENT_AT.to_string(), at_ms.into());
    serde_json::to_vec(&message).unwrap_or(body)
}

fn waiting_answer(key: Option<&str>, body: &[u8]) -> bool {
    key.is_some_and(|id| forms::is_answer_row(id) || forms::counts_as_waiting_answer(id))
        && serde_json::from_slice::<Message>(body)
            .is_ok_and(|message| forms::counts_as_waiting_answer(message.client_id()))
}

/// Things that happened together, on their way into the log as one append.
///
/// A batch works on a copy of the agent. Nothing it holds is real until [`Batch::commit`] has
/// written it; a batch that is dropped never happened.
pub struct Batch<'a> {
    recorder: &'a mut Recorder,
    work: Agent,
    items: Vec<NewItem>,
    /// The rows a turn that starts in this batch brings into the conversation: its message,
    /// waited until now. They are written after everything else of the batch, so the end of
    /// the turn before it (the row that closed it, which that end changes) comes first.
    entered: Vec<NewItem>,
    events: Vec<AgentEvent>,
    effects: Vec<Effect>,
    cursor: Option<SpoolCursor>,
    failed: Option<JournalError>,
    /// Where in this batch the agent is started again, when it is.
    started_again: Option<usize>,
    turn_bindings: Vec<(u64, Option<String>)>,
}
