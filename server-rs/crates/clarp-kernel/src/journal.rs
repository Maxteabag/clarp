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

pub mod team_transit;
mod turn_sessions;

use std::collections::{HashMap, HashSet};

use clarp_ports::log::{AgentLog, Kinds, LogError, NewItem, Seq};
use serde::{Deserialize, Serialize};

use crate::agent::{Agent, AgentEvent, Command, Effect, Refusal};
use crate::artifacts::forms;
use crate::conversation::Message;
use crate::turn::{Admission, IllegalTransition, Origin, Queued, Turn, TurnEvent, TurnId};

/// What an item in an agent's log is. The numbers are permanent once a log holds them.
pub mod kind {
    use clarp_ports::log::Kinds;

    // Keep the on-disk numbers and the test's inventory in one declaration,
    // including kinds outside any contiguous read range.
    macro_rules! recorded_kinds {
        ($($(#[$doc:meta])* const $name:ident = $number:literal;)*) => {
            $($(#[$doc])* pub const $name: u16 = $number;)*
            #[cfg(test)]
            pub(super) const RECORDED: &[(&str, u16)] = &[$((stringify!($name), $name)),*];
        };
    }

    recorded_kinds! {
        /// An [`AgentEvent`](crate::agent::AgentEvent) as JSON.
        const AGENT_EVENT= 1;
        /// A [`SpoolCursor`](super::SpoolCursor) as JSON: how far into a turn's spool the log has got.
        const SPOOL_CURSOR= 2;
        /// A [`Message`](crate::conversation::Message) that waits its turn outside the conversation.
        /// When its turn starts, the same message is written again as a [`MESSAGE`]: that is the
        /// moment it enters the conversation, and where it stands in it.
        const WAITING= 3;
        /// The note a repair left on the agent's state: an
        /// [`AgentEvent::Repaired`](crate::agent::AgentEvent::Repaired) as JSON. Kept apart from
        /// [`AGENT_EVENT`] so that a build that does not know the note passes it by, as it passes
        /// by every kind a newer build wrote, and still opens the agent.
        const NOTE= 4;
        /// The queue item whose row was written in this append. Older readers skip this marker.
        const QUEUE_SHOWN= 5;
        /// A pending Transit checkpoint intent. Older readers skip it before replaying turns.
        const TRANSIT_CHECKPOINT_INTENT= 6;
        /// A [`Message`](crate::conversation::Message) to the agent.
        const MESSAGE= 100;
        /// A [`Reply`](crate::conversation::Reply) of the agent.
        const REPLY= 101;
        /// A [`ToolCall`](crate::conversation::ToolCall) that is a row by itself: a call no
        /// message of the agent carries, and every call written before messages were rows.
        const TOOL= 102;
        /// A [`Notice`](crate::conversation::Notice) from the Host.
        const NOTICE= 103;
        /// An [`Imported`](crate::conversation::Imported) row: one this agent's conversation had on
        /// the Host it came from, kept as that Host served it.
        const IMPORTED= 104;
        /// A [`TurnEnd`](crate::conversation::TurnEnd): how a turn ended, for the row that closed it.
        const TURN_END= 110;
        /// A [`ToolCall`](crate::conversation::ToolCall) that names the reply its message is: a
        /// part of that row, written when the call starts and again when it ends.
        const TOOL_USE= 111;
        /// A [`Commentary`](crate::conversation::Commentary): tool work came after a reply in the
        /// same turn, for that reply's row.
        const COMMENTARY= 112;
        /// A change to helper cells on a parent message. Its place in a
        /// conversation page is still the original row.
        const HELPER_CELLS= 113;
        /// A hidden row whose turn the user joined. Its row stays where it was written.
        const AUDIENCE_ROW= 114;
        /// A row the Host now shows otherwise than when the apps first read it, named by its
        /// id: the row is sent again where it stands. An empty one only marks that a pass of
        /// such sendings was made.
        const RESENT_ROW= 115;
        /// A [`Note`](crate::conversation::Note): what an agent left for its user from a turn
        /// (`POST /agent-notes`). A row of the conversation, as a reply is.
        const AGENT_NOTE= 105;
        /// Which message a trace belongs to: its id, sender and origin, keyed by the trace
        /// ([`super::trace_key`]), written with the message. A send that names a trace another
        /// message has is refused by one look by key.
        const TRACE= 900;
        /// A coordination turn that the user joined. The original sender mark remains.
        const MIXED_TURN= 901;
        const TEAM_PROMPT= 902;
        const TEAM_EFFECT= 903;
        const TEAM_CURSOR= 904;
        /// The goal mirror and thread ownership for the persistent Codex lane.
        const NATIVE_GOAL= 905;
        /// An internal turn reservation, without a synthetic row in the conversation.
        const NATIVE_GOAL_ATTEMPT= 906;
        /// The agent's conversation fork (issue 718): the short-lived copy of its tool's
        /// session that answers the user while the agent works for other agents, keyed by
        /// [`FORK_LANE`]. The newest is the one that counts.
        const FORK= 907;
        /// The agent's chat is a helper's, keyed by [`HELPER_CHAT_KEY`], written once when it was
        /// first read as one: the turns other agents gave it are its conversation from then on,
        /// whatever its role becomes, so a row that entered that view never leaves it.
        const HELPER_CHAT= 908;

        /// A [`JobRecord`](crate::jobs::JobRecord): a background job as a change left it.
        const JOB= 300;
        const PROVIDER_JOBS= 301;
        /// A [`GoalRecord`](crate::goals::GoalRecord) as JSON: what one change set in one of the
        /// agent's plans.
        const GOAL= 400;
        /// An event or keyed ledger index in the owner’s log.
        const GOAL_LEDGER= 800;
        /// An [`ArtifactRecord`](crate::artifacts::ArtifactRecord) as JSON: an artifact of the
        /// agent's as a change left it.
        const ARTIFACT= 500;
        /// An [`Asset`](crate::media::Asset) as JSON: a file the agent published.
        const MEDIA= 600;
        /// A [`Line`](crate::spoken::Line) as JSON: a line the agent says aloud, as a change
        /// left it.
        const LINE= 700;
    }

    /// What an agent is rebuilt from.
    pub const MACHINERY: Kinds = Kinds::range(1, 99);
    /// The agent's background jobs.
    pub const JOBS: Kinds = Kinds::range(300, 399);
    /// The agent's goals and plans.
    pub const GOALS: Kinds = Kinds::range(400, 499);
    /// What the agent made for its user and what it asks its user.
    pub const ARTIFACTS: Kinds = Kinds::range(500, 599);
    /// The files the agent published for its user to see.
    pub const PUBLISHED: Kinds = Kinds::range(600, 699);
    /// What the agent says aloud.
    pub const SPEECH: Kinds = Kinds::range(700, 799);
    /// What a conversation is read from.
    pub const CONVERSATION: Kinds = Kinds::range(100, 199);
    /// The rows of a conversation: what a page of a chat is counted in. An item of one of
    /// these kinds is where its row stands. What changes a row afterwards is an item of
    /// another kind that names the row: its tools' uses, what followed it, how its turn ended.
    pub const ROWS: Kinds = Kinds::range(MESSAGE, AGENT_NOTE);
    /// The key of the agent's conversation fork, as it stands now.
    pub const FORK_LANE: &str = "fork-lane";
    /// The key of the mark that the agent's chat is a helper's ([`HELPER_CHAT`]).
    pub const HELPER_CHAT_KEY: &str = "helper-chat";
}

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

impl Recorder {
    /// Opens an agent from its log: the state is whatever its history says.
    pub fn open(log: Box<dyn AgentLog>) -> Result<Self, JournalError> {
        let last_seq = log.last_seq()?;
        if last_seq == 0 {
            return Ok(Self {
                log,
                experience: crate::experience::History::default(),
                turn_sessions: turn_sessions::TurnSessions::default(),
                agent: Agent::new(),
                transit_held: false,
                shown_waiting: HashSet::new(),
                waiting_answers: HashSet::new(),
                cursor: None,
                last_seq: 0,
                conversation_seq: 0,
                row_ts: 0,
                team_effect_seq: 0,
                floor: 0,
            });
        }
        let mut agent = Agent::new();
        let mut experience = crate::experience::History::default();
        // What changed of a send's delivery before the Host started is not told again.
        agent.deliveries_mut().folding(true);
        let mut turn_sessions = turn_sessions::TurnSessions::default();
        let mut floor = 0;
        // Only the newest spool cursor matters on open; reading it via its single-kind index
        // avoids decompressing and parsing tens of thousands of historical cursor checkpoints.
        let cursor = log
            .read_before(Seq::MAX, Kinds::only(kind::SPOOL_CURSOR), 1)?
            .pop()
            .map(|item| {
                serde_json::from_slice(&item.body).map_err(|e| JournalError::Corrupt {
                    seq: item.seq,
                    why: e.to_string(),
                })
            })
            .transpose()?;
        // Merge the four replayed machinery kinds in ascending seq order via single-kind indexed
        // reads rather than scanning the full log table.
        let mut cursors = [
            KindCursor::open(log.as_ref(), kind::AGENT_EVENT)?,
            KindCursor::open(log.as_ref(), kind::NOTE)?,
            KindCursor::open(log.as_ref(), kind::QUEUE_SHOWN)?,
            KindCursor::open(log.as_ref(), kind::TRANSIT_CHECKPOINT_INTENT)?,
        ];
        let mut apply_item = |item: clarp_ports::log::Item| -> Result<(), JournalError> {
            let corrupt = |e: serde_json::Error| JournalError::Corrupt {
                seq: item.seq,
                why: e.to_string(),
            };
            match item.kind {
                kind::AGENT_EVENT | kind::NOTE | kind::TRANSIT_CHECKPOINT_INTENT => {
                    let event: AgentEvent = serde_json::from_slice(&item.body).map_err(corrupt)?;
                    if matches!(event, AgentEvent::StartedAgain { .. }) {
                        floor = item.seq;
                    }
                    experience.observe(&event);
                    agent.at(item.seq);
                    agent
                        .apply(&event)
                        .map_err(|transition| JournalError::Illegal {
                            seq: item.seq,
                            transition,
                        })?;
                    if let Some(turn) = turn_sessions::affected(&event) {
                        turn_sessions.set(turn, agent.backend_session());
                    }
                }
                kind::QUEUE_SHOWN => agent.queue_item_shown(),
                // A kind a newer build wrote: not ours to understand, not ours to refuse.
                _ => {}
            }
            Ok(())
        };
        let active_count = cursors.iter().filter(|c| c.peek_seq().is_some()).count();
        if active_count == 1 {
            // Common fast path (99%+ of agents): only AGENT_EVENT exists, so drain pages directly
            // without per-item 4-way cursor arbitration.
            if let Some(cursor) = cursors.iter_mut().find(|c| c.peek_seq().is_some()) {
                while let Some(item) = cursor.take(log.as_ref())? {
                    apply_item(item)?;
                }
            }
        } else {
            while let Some(next_idx) = cursors
                .iter()
                .enumerate()
                .filter_map(|(idx, c)| c.peek_seq().map(|seq| (idx, seq)))
                .min_by_key(|&(_, seq)| seq)
                .map(|(idx, _)| idx)
            {
                let Some(item) = cursors[next_idx].take(log.as_ref())? else {
                    break;
                };
                apply_item(item)?;
            }
        }
        experience.shrink_to_fit();
        agent.deliveries_mut().folding(false);
        let conversation_seq = log
            .read_before(Seq::MAX, kind::CONVERSATION, 1)?
            .last()
            .map_or(0, |item| item.seq);
        let row_ts = log
            .read_before(Seq::MAX, kind::ROWS, 1)?
            .last()
            .map_or(0, |item| item.ts_ms);
        let team_effect_seq = log
            .read_before(Seq::MAX, Kinds::only(kind::TEAM_EFFECT), 1)?
            .last()
            .map_or(0, |item| item.seq);
        let mut shown_waiting = HashSet::new();
        let mut waiting_answers = HashSet::new();
        for queued in agent.waiting() {
            let items = log.read_after(
                queued.message_seq.saturating_sub(1),
                Kinds::range(kind::WAITING, kind::MESSAGE),
                1,
            )?;
            if let Some(item) = items.first().filter(|item| item.seq == queued.message_seq) {
                if item.kind == kind::MESSAGE {
                    shown_waiting.insert(queued.id);
                } else if item.kind == kind::WAITING
                    && waiting_answer(item.key.as_deref(), &item.body)
                {
                    waiting_answers.insert(queued.id);
                }
            }
        }
        Ok(Self {
            log,
            experience,
            turn_sessions,
            agent,
            transit_held: false,
            shown_waiting,
            waiting_answers,
            cursor,
            last_seq,
            conversation_seq,
            row_ts,
            team_effect_seq,
            floor,
        })
    }

    /// Snapshots the replayed journal state so a writable open at the same log tail
    /// can reuse it without scanning the log a second time.
    pub fn snapshot_state(&self) -> RecorderState {
        RecorderState {
            experience: self.experience.clone(),
            turn_sessions: self.turn_sessions.clone(),
            agent: self.agent.clone(),
            shown_waiting: self.shown_waiting.clone(),
            waiting_answers: self.waiting_answers.clone(),
            cursor: self.cursor,
            last_seq: self.last_seq,
            conversation_seq: self.conversation_seq,
            row_ts: self.row_ts,
            team_effect_seq: self.team_effect_seq,
            floor: self.floor,
        }
    }

    /// Reconstructs a recorder from a previously replayed [`RecorderState`] paired with
    /// a log positioned at the same tail.
    pub fn from_state(log: Box<dyn AgentLog>, state: RecorderState) -> Self {
        Self {
            log,
            experience: state.experience,
            turn_sessions: state.turn_sessions,
            agent: state.agent,
            transit_held: false,
            shown_waiting: state.shown_waiting,
            waiting_answers: state.waiting_answers,
            cursor: state.cursor,
            last_seq: state.last_seq,
            conversation_seq: state.conversation_seq,
            row_ts: state.row_ts,
            team_effect_seq: state.team_effect_seq,
            floor: state.floor,
        }
    }

    /// Native session of this particular turn, as its own log last bound it.
    pub fn turn_session(&self, turn: u64) -> Option<&str> {
        self.turn_sessions.get(turn)
    }

    /// Run-length encoded map of turn ranges to bound native sessions, suitable for persisting
    /// lightweight dormant read metadata without replaying `AGENT_EVENT`s.
    pub fn turn_session_runs(&self) -> &std::collections::BTreeMap<u64, Option<String>> {
        self.turn_sessions.runs()
    }

    /// The launch evidence for a failed turn written before its end carried that evidence.
    /// Called only for a legacy refusal; new ends carry the result by key.
    pub fn never_ran_before(&self, turn: u64, mut before: Seq) -> Result<bool, JournalError> {
        if let Some(last) = self.agent.last().filter(|last| last.id.0 == turn) {
            return Ok(last.never_ran);
        }
        let mut events = Vec::new();
        loop {
            let page = self
                .log
                .read_before(before, Kinds::only(kind::AGENT_EVENT), PAGE)?;
            let Some(first) = page.first() else {
                return Ok(false);
            };
            before = first.seq;
            for item in page
                .into_iter()
                .rev()
                .filter(|item| item.turn == Some(turn))
            {
                let event: AgentEvent =
                    serde_json::from_slice(&item.body).map_err(|error| JournalError::Corrupt {
                        seq: item.seq,
                        why: error.to_string(),
                    })?;
                if let AgentEvent::Turn { change, .. } = event {
                    let accepted = matches!(change, TurnEvent::Accepted { .. });
                    events.push(change);
                    if accepted {
                        let replayed = Turn::replay(events.iter().rev()).map_err(|transition| {
                            JournalError::Illegal {
                                seq: item.seq,
                                transition,
                            }
                        })?;
                        return Ok(matches!(replayed, Some(Turn::Settled(end)) if end.never_ran));
                    }
                }
            }
        }
    }

    /// The position of the newest item in the log.
    pub fn last_seq(&self) -> Seq {
        self.last_seq
    }

    /// The position of the newest item of the conversation: the conversation changed last when
    /// that item was written. 0 when there is none: nothing was ever written, or nothing
    /// since the agent was started again.
    pub fn conversation_seq(&self) -> Seq {
        if self.conversation_seq > self.floor {
            self.conversation_seq
        } else {
            0
        }
    }

    /// Where the agent was last started again: its conversation, as it is read, is what
    /// was written after this position. 0: it never was.
    pub fn floor(&self) -> Seq {
        self.floor
    }

    /// Starts the agent again: its next turn begins a conversation with its tool, and its
    /// conversation, as it is read, begins anew. What waits its turn and is in the
    /// conversation already (a build before issue 491 wrote it there) is written anew, after
    /// where the old conversation ends: it is part of the new one, and its turn answers it
    /// there. What waits outside enters the new one when its turn starts. Answers how many such messages there were; `None`,
    /// with nothing changed, while a turn of the agent runs: that turn is stopped first.
    pub fn start_again(&mut self, now_ms: i64) -> Result<Option<usize>, JournalError> {
        if self.agent.live().is_some() {
            return Ok(None);
        }
        let waiting: Vec<(TurnId, Seq)> = self
            .agent
            .waiting()
            .map(|queued| (queued.id, queued.message_seq))
            .collect();
        let mut said = Vec::new();
        for (turn, message_seq) in waiting {
            let from = message_seq.saturating_sub(1);
            let kept = self.log.read_after(from, Kinds::only(kind::MESSAGE), 1)?;
            // What waits outside the conversation enters it when its turn starts.
            if let Some(stored) = kept.into_iter().find(|item| item.seq == message_seq) {
                said.push((turn, stored));
            }
        }
        // This recorder is the log's one writer: the item it writes first is the next one.
        let first = self.last_seq + 1;
        let moved = said.len();
        let mut batch = self.batch();
        batch
            .command(Command::StartAgain, now_ms)
            .map_err(JournalError::Refused)?;
        for (turn, stored) in said {
            let mut item = NewItem::new(kind::MESSAGE, stored.ts_ms, stored.body).in_turn(turn.0);
            item.key = stored.key;
            let message_seq = first + batch.item(item) as Seq;
            let anew = Command::Reword { turn, message_seq };
            batch.command(anew, now_ms).map_err(JournalError::Refused)?;
        }
        batch.commit()?;
        Ok(Some(moved))
    }

    pub fn team_effect_seq(&self) -> Seq {
        self.team_effect_seq
    }

    pub fn agent(&self) -> &Agent {
        &self.agent
    }

    pub fn hold_for_transit(&mut self, held: bool) {
        self.transit_held = held;
    }

    pub fn transit_held(&self) -> bool {
        self.transit_held
    }

    /// The public queue contains messages whose conversation row does not exist yet.
    pub fn unshown_waiting(&self) -> impl Iterator<Item = &Queued> {
        self.agent.waiting().filter(|queued| {
            !queued.returning_to_tool() && !self.shown_waiting.contains(&queued.id)
        })
    }

    /// The waiting depth for the client's queue read and its events.
    pub fn queue_depths(&self) -> (usize, usize) {
        self.count_waiting(self.unshown_waiting())
    }

    fn count_waiting<'a>(&self, waiting: impl Iterator<Item = &'a Queued>) -> (usize, usize) {
        waiting.fold((0, 0), |(total, listed), queued| {
            let visible = !self.waiting_answers.contains(&queued.id);
            (total + 1, listed + usize::from(visible))
        })
    }

    /// What changed of the user sends' delivery since this was last asked (send_delivery_state).
    pub fn take_deliveries(&mut self) -> Vec<crate::delivery::Send> {
        self.agent.deliveries_mut().take()
    }

    /// The turns of shown sends whose tool was launched since this was last asked.
    pub fn take_launched(&mut self) -> Vec<u64> {
        self.agent.deliveries_mut().take_launched()
    }

    /// The log, for reading. Only a [`Batch`] writes to it.
    pub fn experience_window(
        &self,
        since: i64,
        now: i64,
    ) -> Result<crate::experience::Window, JournalError> {
        self.experience.window(since, now, |seq| {
            let items = self.log.read_after(seq.saturating_sub(1), Kinds::ALL, 1)?;
            let Some(item) = items.first().filter(|item| {
                item.seq == seq && matches!(item.kind, kind::MESSAGE | kind::WAITING)
            }) else {
                return Ok(false);
            };
            let message: Message =
                serde_json::from_slice(&item.body).map_err(|why| JournalError::Corrupt {
                    seq,
                    why: why.to_string(),
                })?;
            Ok(crate::experience::is_user_wait(
                &message.origin,
                message.client_id(),
                message.sender.is_some(),
            ))
        })
    }

    pub fn log(&self) -> &dyn AgentLog {
        self.log.as_ref()
    }

    pub fn log_mut(&mut self) -> &mut dyn AgentLog {
        self.log.as_mut()
    }

    /// How far into this turn's spool the log has got: 0 when none of it is in the log yet.
    pub fn spool_offset(&self, turn: TurnId) -> u64 {
        match self.cursor {
            Some(cursor) if cursor.turn == turn => cursor.offset,
            _ => 0,
        }
    }

    /// Starts a batch: things that happened together and are written together.
    pub fn batch(&mut self) -> Batch<'_> {
        Batch {
            work: self.agent.clone(),
            recorder: self,
            items: Vec::new(),
            entered: Vec::new(),
            events: Vec::new(),
            effects: Vec::new(),
            cursor: None,
            failed: None,
            started_again: None,
            turn_bindings: Vec::new(),
        }
    }

    /// Writes the words of a waiting message anew. Every message that waits does so outside the
    /// conversation, and its words can change; one that an older build wrote into the
    /// conversation while it waited was said, and stands.
    /// `rewrite` is given the message as it is kept, and answers it as it is to be kept. The
    /// message as it was stays in the log where it is, and nothing reads it there any more.
    pub fn reword(
        &mut self,
        turn: TurnId,
        rewrite: impl FnOnce(&[u8]) -> Result<Vec<u8>, JournalError>,
        now_ms: i64,
    ) -> Result<Reworded, JournalError> {
        if self.agent.joins().contains_key(&turn) {
            return Ok(Reworded::NotWaiting);
        }
        let waiting = self.agent.waiting().find(|queued| queued.id == turn);
        let Some(waiting) = waiting else {
            return Ok(Reworded::NotWaiting);
        };
        if waiting.returning_to_tool() {
            return Ok(Reworded::InConversation);
        }
        let message_seq = waiting.message_seq;
        let kept =
            self.log
                .read_after(message_seq.saturating_sub(1), Kinds::only(kind::WAITING), 1)?;
        let Some(stored) = kept.into_iter().find(|item| item.seq == message_seq) else {
            return Ok(Reworded::InConversation);
        };
        // A message a turn gave back to the queue (`Agent::give_back`) waits with its row
        // already in the conversation: new words would part the row from what the tool is
        // given. It stands as it was said, as `enter` finds it.
        if let Some(key) = stored.key.as_deref()
            && self
                .log
                .find(key)?
                .is_some_and(|row| row.kind == kind::MESSAGE)
        {
            return Ok(Reworded::InConversation);
        }
        let body = rewrite(&stored.body)?;
        // This recorder is the log's one writer: the item it writes first is the next one.
        let anew = self.last_seq + 1;
        let mut batch = self.batch();
        let mut item = NewItem::new(kind::WAITING, now_ms, body).in_turn(turn.0);
        item.key = stored.key;
        batch.item(item);
        batch
            .command(
                Command::Reword {
                    turn,
                    message_seq: anew,
                },
                now_ms,
            )
            .map_err(JournalError::Refused)?;
        batch.commit()?;
        Ok(Reworded::Done)
    }

    /// Records a command's events, then applies them. Returns the effects to carry out.
    pub fn handle(&mut self, command: Command, now_ms: i64) -> Result<Vec<Effect>, JournalError> {
        let mut batch = self.batch();
        batch
            .command(command, now_ms)
            .map_err(JournalError::Refused)?;
        Ok(batch.commit()?.effects)
    }

    /// Accepts a message that waits its turn and has no id of its own.
    pub fn accept(
        &mut self,
        body: Vec<u8>,
        origin: Origin,
        now_ms: i64,
    ) -> Result<Accepted, JournalError> {
        self.accept_message(
            Incoming {
                key: None,
                body,
                origin,
                admission: Admission::Queue,
                coordination: None,
                user_word: false,
            },
            now_ms,
        )
    }

    /// Accepts a message: the message and the turn it becomes are written in one transaction, so
    /// there is never a message without its turn or a turn without its message. A message whose
    /// id the log already holds was accepted before; it is not accepted again.
    pub fn accept_message(
        &mut self,
        message: Incoming,
        now_ms: i64,
    ) -> Result<Accepted, JournalError> {
        self.accept_message_with(message, Vec::new(), now_ms)
    }

    /// Accepts a message, and writes `with` in the same transaction: what is true only if
    /// the message was taken, and without which the message must not have been. For a message
    /// the log already holds, nothing is written.
    pub fn accept_message_with(
        &mut self,
        message: Incoming,
        with: Vec<NewItem>,
        now_ms: i64,
    ) -> Result<Accepted, JournalError> {
        if let Some(key) = &message.key
            && let Some(earlier) = self.log.find(key)?
        {
            return Ok(Accepted {
                message_seq: earlier.seq,
                turn: None,
                duplicate: true,
                entered: false,
                effects: Vec::new(),
            });
        }
        let message_seq = self.last_seq + 1;
        let turn = self.agent.next_turn();
        // A message enters the conversation when its turn starts, whoever sent it and however
        // it was admitted: at once when its turn starts at once, and otherwise in the write
        // that starts it (D14, issue 491).
        let outside = !self.agent.starts_at_once(message.admission);
        let native_goal = message.origin == Origin::NativeGoal;
        let kind = if native_goal {
            kind::NATIVE_GOAL_ATTEMPT
        } else if outside {
            kind::WAITING
        } else {
            kind::MESSAGE
        };
        let hides = kind == kind::WAITING && waiting_answer(message.key.as_deref(), &message.body);
        let mut batch = self.batch();
        let mut item = NewItem::new(kind, now_ms, message.body).in_turn(turn.0);
        item.key = message.key;
        batch.item(item);
        for item in with {
            batch.item(item);
        }
        if message.user_word && message.coordination.is_some() {
            batch.item(mixed_turn(turn.0, now_ms));
        }
        batch
            .command(
                Command::Accept {
                    message_seq,
                    origin: message.origin,
                    admission: message.admission,
                    coordination: message.coordination,
                    user_word: message.user_word,
                },
                now_ms,
            )
            .map_err(JournalError::Refused)?;
        let committed = batch.commit()?;
        if hides {
            self.waiting_answers.insert(turn);
        }
        Ok(Accepted {
            message_seq,
            turn: Some(turn),
            duplicate: false,
            entered: !outside && !native_goal,
            effects: committed.effects,
        })
    }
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

impl Batch<'_> {
    /// Decides a command against the agent as this batch has moved it, and adds its events.
    /// A command the agent refuses adds nothing: the refusal is returned and the batch stands.
    pub fn command(&mut self, command: Command, now_ms: i64) -> Result<(), Refusal> {
        let team_prompt = self.team_prompt_key(&command);
        let decision =
            self.work
                .decide_with_transit_hold(command, now_ms, self.recorder.transit_held)?;
        if let Some(key) = &team_prompt {
            self.team_prompt_read(key, now_ms);
        }
        for event in decision.events {
            match event_item(&event, now_ms) {
                Ok(item) => {
                    if matches!(event, AgentEvent::StartedAgain { .. }) {
                        self.started_again = Some(self.items.len());
                    }
                    self.items.push(item);
                    // Its position once the batch is written: the next ones after the log's last.
                    self.work
                        .at(self.recorder.last_seq + self.items.len() as Seq);
                }
                Err(error) => {
                    self.failed.get_or_insert(error);
                }
            }
            // Decided on this very state a moment ago: if it does not apply, the state machine
            // is wrong, and the batch must not be written.
            if let Err(transition) = self.work.apply(&event) {
                self.failed
                    .get_or_insert(JournalError::Illegal { seq: 0, transition });
            }
            if let Some(turn) = turn_sessions::affected(&event) {
                self.turn_bindings
                    .push((turn, self.work.backend_session().map(str::to_owned)));
            }
            // A message read into a running turn enters where it is read: right after the read,
            // which the conversation finds it by.
            if let AgentEvent::JoinRead { turn, .. } = &event
                && let Some(join) = self.work.joins().get(turn)
            {
                self.enter(*turn, join.message_seq, now_ms, false);
            }
            self.events.push(event);
        }
        // A turn that starts brings its message in after the rest of the batch.
        for effect in &decision.effects {
            if let Effect::StartTurn { turn, message_seq } = effect {
                self.enter(*turn, *message_seq, now_ms, true);
            }
        }
        self.effects.extend(decision.effects);
        Ok(())
    }

    /// Enter a queued message at its own turn's start or at Claude's read of a follow-up.
    /// A message that waited for its own turn keeps its original send time. `last`: its rows
    /// are written after the rest of the batch ([`Batch::entered`]).
    fn enter(&mut self, turn: TurnId, message_seq: Seq, now_ms: i64, last: bool) {
        if matches!(self.work.live(), Some(Turn::Starting(started)) if started.id == turn && started.origin == Origin::NativeGoal)
        {
            return;
        }
        // Work held before it reached the tool already entered the conversation on its
        // original start. Its message_seq may still point at the original WAITING item.
        if matches!(self.work.live(), Some(Turn::Starting(started)) if started.id == turn && started.attempt > 1)
        {
            return;
        }
        if message_seq > self.recorder.last_seq {
            // The message was written in this batch. If the turn went through the queue,
            // count its conversation row separately from joining and starting, as Python does.
            if self.work.live_from_queue() && self.work.live().is_some_and(|live| live.id() == turn)
            {
                self.queue_shown(turn, now_ms);
            }
            return;
        }
        let waiting = self.recorder.log.read_after(
            message_seq.saturating_sub(1),
            Kinds::only(kind::WAITING),
            1,
        );
        match waiting {
            Ok(found) => {
                if let Some(stored) = found.into_iter().find(|item| item.seq == message_seq) {
                    // A message a turn gave back to the queue (`Agent::give_back`) is in the
                    // conversation already: the turn that takes it again writes no second row.
                    let entered = stored.key.as_deref().map(|key| self.recorder.log.find(key));
                    match entered {
                        Some(Ok(Some(row))) if row.kind == kind::MESSAGE => return,
                        Some(Err(error)) => {
                            self.failed.get_or_insert(error.into());
                            return;
                        }
                        _ => {}
                    }
                    let steered = self
                        .work
                        .joins()
                        .get(&turn)
                        .is_some_and(|join| !join.join.together);
                    // The queue record keeps the send time. A steer enters at its read. A
                    // message taken into a turn's prompt is told as one whose own turn
                    // started: it waited until then.
                    let body = if steered {
                        stored.body
                    } else {
                        let sent_at = self
                            .recorder
                            .agent
                            .waiting()
                            .find(|queued| queued.id == turn);
                        let sent_at = sent_at.map_or(stored.ts_ms, |queued| queued.accepted_at_ms);
                        sent(stored.body, sent_at)
                    };
                    let mut item = NewItem::new(kind::MESSAGE, now_ms, body).in_turn(turn.0);
                    item.key = stored.key;
                    if last {
                        self.entered.push(
                            NewItem::new(kind::QUEUE_SHOWN, now_ms, Vec::new()).in_turn(turn.0),
                        );
                        self.work.queue_item_shown();
                        self.entered.push(item);
                    } else {
                        self.queue_shown(turn, now_ms);
                        self.items.push(item);
                    }
                }
            }
            Err(error) => {
                self.failed.get_or_insert(error.into());
            }
        }
    }

    fn queue_shown(&mut self, turn: TurnId, now_ms: i64) {
        self.items
            .push(NewItem::new(kind::QUEUE_SHOWN, now_ms, Vec::new()).in_turn(turn.0));
        self.work.queue_item_shown();
    }

    /// Adds an item that is not an event, such as a piece of the conversation. Returns its place
    /// in the batch, for [`Committed::seq_of`].
    pub fn item(&mut self, item: NewItem) -> usize {
        self.items.push(item);
        self.items.len() - 1
    }

    /// Records that everything before `offset` in the turn's spool is in the log with this batch.
    pub fn cursor(&mut self, turn: TurnId, offset: u64, now_ms: i64) {
        let cursor = SpoolCursor { turn, offset };
        match serde_json::to_vec(&cursor) {
            Ok(body) => {
                self.items
                    .push(NewItem::new(kind::SPOOL_CURSOR, now_ms, body).in_turn(turn.0));
                self.cursor = Some(cursor);
            }
            Err(error) => {
                self.failed
                    .get_or_insert(JournalError::Encode(error.to_string()));
            }
        }
    }

    pub fn is_empty(&self) -> bool {
        self.items.is_empty() && self.entered.is_empty()
    }

    /// The agent as it will be once this batch is in the log.
    pub fn agent(&self) -> &Agent {
        &self.work
    }

    /// Read messages from the committed portion of the transaction.
    pub fn log(&self) -> &dyn AgentLog {
        self.recorder.log()
    }

    pub fn queue_depths(&self) -> (usize, usize) {
        self.recorder
            .count_waiting(self.work.waiting().filter(|queued| {
                !queued.returning_to_tool() && !self.recorder.shown_waiting.contains(&queued.id)
            }))
    }

    /// Writes everything in one append, then changes the state.
    pub fn commit(mut self) -> Result<Committed, JournalError> {
        if let Some(error) = self.failed {
            return Err(error);
        }
        self.items.append(&mut self.entered);
        if self.items.is_empty() {
            return Ok(Committed::default());
        }
        self.recorder.row_ts = later_rows(
            &mut self.items,
            self.recorder.row_ts,
            self.recorder.log.as_ref(),
        )?;
        let last_seq = self.recorder.log.append(&self.items)?;
        // The items are durable. From here the state follows them.
        let first_seq = last_seq + 1 - self.items.len() as Seq;
        if let Some(newest) = self
            .items
            .iter()
            .rposition(|item| kind::CONVERSATION.has(item.kind))
        {
            self.recorder.conversation_seq = first_seq + newest as Seq;
        }
        if let Some(at) = self.started_again {
            self.recorder.floor = first_seq + at as Seq;
        }
        self.recorder.last_seq = last_seq;
        if let Some(last) = self
            .items
            .iter()
            .rposition(|item| item.kind == kind::TEAM_EFFECT)
        {
            self.recorder.team_effect_seq = first_seq + last as Seq;
        }
        self.recorder.agent = self.work;
        for event in &self.events {
            self.recorder.experience.observe(event);
            if let AgentEvent::Turn {
                turn,
                change: TurnEvent::Started { .. } | TurnEvent::Settled { .. },
            }
            | AgentEvent::JoinRead { turn, .. } = event
            {
                self.recorder.shown_waiting.remove(turn);
                self.recorder.waiting_answers.remove(turn);
            }
        }
        for (turn, session) in self.turn_bindings {
            self.recorder.turn_sessions.set(turn, session.as_deref());
        }
        if let Some(cursor) = self.cursor {
            self.recorder.cursor = Some(cursor);
        }
        Ok(Committed {
            first_seq,
            last_seq,
            events: self.events,
            effects: self.effects,
        })
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use std::path::Path;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    use clarp_codec::standard_set;
    use clarp_ports::log::{Item, Kinds, LogEngine};
    use clarp_store_mem::MemEngine;

    use super::*;
    use crate::control::Control;
    use crate::turn::{Activity, RunOutcome, TurnId, Wait};

    fn open(engine: &MemEngine) -> Recorder {
        Recorder::open(
            engine
                .open(Path::new("/agents/a"), standard_set("zstd").unwrap())
                .unwrap(),
        )
        .unwrap()
    }

    /// Issue 798: Codex's two messages in one millisecond, then its command. The second message
    /// is moved a millisecond after the first; the command's call, a row by itself written at
    /// that same millisecond, is moved after it too, and keeps that time when it is written
    /// again as it ends, whatever time it comes with then.
    #[test]
    fn a_call_written_first_is_later_than_the_row_above_it_and_keeps_that_time_when_it_ends() {
        let engine = MemEngine::new();
        let mut recorder = open(&engine);
        let row = |kind: u16, key: &str, at: i64| NewItem::new(kind, at, Vec::new()).keyed(key);
        let mut batch = recorder.batch();
        batch.item(row(kind::REPLY, "r-1", 100));
        batch.item(row(kind::REPLY, "r-2", 100));
        batch.item(row(kind::TOOL, "c-1", 100));
        batch.commit().unwrap();
        // It ends in a later write, told with the time it was first seen.
        let mut batch = recorder.batch();
        batch.item(row(kind::TOOL, "c-1", 100));
        batch.item(row(kind::REPLY, "r-3", 100));
        batch.commit().unwrap();
        // One that begins and ends in one write.
        let mut batch = recorder.batch();
        batch.item(row(kind::TOOL, "c-2", 100));
        batch.item(row(kind::TOOL, "c-2", 100));
        batch.commit().unwrap();
        let times: Vec<(String, i64)> = recorder
            .log()
            .read_after(0, kind::ROWS, 10)
            .unwrap()
            .into_iter()
            .map(|item| (item.key.unwrap_or_default(), item.ts_ms))
            .collect();
        let expected = [
            ("r-1", 100),
            ("r-2", 101),
            ("c-1", 102),
            ("c-1", 102),
            ("r-3", 103),
            ("c-2", 104),
            ("c-2", 104),
        ]
        .map(|(key, at)| (key.to_string(), at));
        assert_eq!(times, expected);
    }

    #[test]
    fn journal_record_kind_numbers_are_distinct() {
        let mut declared = std::collections::BTreeMap::new();
        for &(name, number) in kind::RECORDED {
            let previous = declared.insert(number, name);
            assert!(
                previous.is_none(),
                "{name} and {previous:?} share record kind {number}"
            );
        }
    }

    /// The commands of a small working life, each with what a crash right after it must preserve.
    /// One step of a script: a command applied to the recorder at a time.
    type Step = Box<dyn Fn(&mut Recorder, i64) -> Result<Vec<Effect>, JournalError>>;

    fn script() -> Vec<Step> {
        vec![
            Box::new(|r, t| {
                r.accept(b"first".to_vec(), Origin::User, t)
                    .map(|a| a.effects)
            }),
            Box::new(|r, t| {
                r.accept(b"second".to_vec(), Origin::User, t)
                    .map(|a| a.effects)
            }),
            Box::new(|r, t| r.handle(Command::TurnStarted { turn: TurnId(1) }, t)),
            Box::new(|r, t| {
                r.handle(
                    Command::TurnMoved {
                        turn: TurnId(1),
                        activity: Activity::Tool {
                            name: "Bash".to_string(),
                        },
                    },
                    t,
                )
            }),
            Box::new(|r, t| {
                r.accept(
                    b"from another agent".to_vec(),
                    Origin::Agent {
                        agent_id: "arnold".to_string(),
                    },
                    t,
                )
                .map(|a| a.effects)
            }),
            Box::new(|r, t| {
                r.handle(
                    Command::Stop {
                        by: Control::by("peter"),
                    },
                    t,
                )
            }),
            Box::new(|r, t| {
                r.handle(
                    Command::TurnEnded {
                        turn: TurnId(1),
                        outcome: RunOutcome::Completed,
                    },
                    t,
                )
            }),
            Box::new(|r, t| {
                r.handle(
                    Command::Resume {
                        by: "peter".to_string(),
                    },
                    t,
                )
            }),
            Box::new(|r, t| {
                r.accept(b"carry on".to_vec(), Origin::User, t)
                    .map(|a| a.effects)
            }),
            Box::new(|r, t| {
                r.handle(
                    Command::TurnEnded {
                        turn: TurnId(2),
                        outcome: RunOutcome::Completed,
                    },
                    t,
                )
            }),
            Box::new(|r, t| {
                r.handle(
                    Command::TurnEnded {
                        // The user's "carry on" starts before the agent's message.
                        turn: TurnId(4),
                        outcome: RunOutcome::Completed,
                    },
                    t,
                )
            }),
            Box::new(|r, t| {
                r.handle(
                    Command::TurnEnded {
                        turn: TurnId(3),
                        outcome: RunOutcome::Failed {
                            reason: "limit".to_string(),
                        },
                    },
                    t,
                )
            }),
            // A turn whose connection drops: it waits, is tried again, drops again, and
            // gives up. A crash at any of these leaves it where it was.
            Box::new(|r, t| {
                r.accept(b"over a bad line".to_vec(), Origin::User, t)
                    .map(|a| a.effects)
            }),
            Box::new(|r, t| r.handle(Command::TurnStarted { turn: TurnId(5) }, t)),
            Box::new(|r, t| r.handle(dropped(5, t), t)),
            Box::new(|r, t| r.handle(Command::TurnRetried { turn: TurnId(5) }, t)),
            Box::new(|r, t| r.handle(Command::TurnStarted { turn: TurnId(5) }, t)),
            Box::new(|r, t| r.handle(dropped(5, t), t)),
            Box::new(|r, t| r.handle(Command::WaitOver { turn: TurnId(5) }, t)),
            // And one that is stopped while it waits.
            Box::new(|r, t| {
                r.accept(b"once more".to_vec(), Origin::User, t)
                    .map(|a| a.effects)
            }),
            Box::new(|r, t| r.handle(dropped(6, t), t)),
            Box::new(|r, t| {
                r.handle(
                    Command::Stop {
                        by: Control::by("peter"),
                    },
                    t,
                )
            }),
        ]
    }

    /// The connection of a turn's tool dropped: the turn waits a second for its next attempt.
    fn dropped(turn: u64, now_ms: i64) -> Command {
        Command::TurnParked {
            turn: TurnId(turn),
            wait: Wait::Retry {
                until_ms: now_ms + 1_000,
                resume: false,
            },
            kind: "connection".to_string(),
            reason: "read ECONNRESET".to_string(),
        }
    }

    #[test]
    fn a_crash_after_any_command_comes_back_in_the_same_state() {
        let engine = MemEngine::new();
        let mut recorder = open(&engine);
        for (step, command) in script().iter().enumerate() {
            command(&mut recorder, 1_000 + step as i64)
                .unwrap_or_else(|e| panic!("step {step}: {e}"));
            let before = recorder.agent().clone();
            drop(recorder); // the process dies here
            recorder = open(&engine);
            assert_eq!(
                recorder.agent(),
                &before,
                "after a crash following step {step}"
            );
        }
        assert_eq!(
            recorder.agent().settled(),
            6,
            "all six messages reached an end"
        );
        assert!(recorder.agent().live().is_none() && recorder.agent().waiting().next().is_none());
    }

    #[test]
    fn a_message_and_its_turn_are_one_write() {
        let engine = MemEngine::new();
        let mut recorder = open(&engine);
        let accepted = recorder.accept(b"hello".to_vec(), Origin::User, 5).unwrap();
        assert_eq!(accepted.message_seq, 1);
        assert_eq!(
            accepted.effects,
            vec![Effect::StartTurn {
                turn: TurnId(1),
                message_seq: 1
            }]
        );
        let log = engine
            .open(Path::new("/agents/a"), standard_set("zstd").unwrap())
            .unwrap();
        let items = log.read_after(0, Kinds::ALL, 10).unwrap();
        let kinds: Vec<u16> = items.iter().map(|item| item.kind).collect();
        assert_eq!(
            kinds,
            vec![kind::MESSAGE, kind::AGENT_EVENT, kind::AGENT_EVENT],
            "the message, its acceptance, its start"
        );
        assert_eq!(items[0].body, b"hello");
        assert_eq!(items[1].turn, Some(1));
    }

    /// A log whose next append fails, as a full disk would make it.
    struct Failing {
        inner: Box<dyn AgentLog>,
        appends_left: Arc<AtomicUsize>,
    }

    impl AgentLog for Failing {
        fn append(&mut self, items: &[NewItem]) -> Result<Seq, LogError> {
            if self.appends_left.load(Ordering::SeqCst) == 0 {
                return Err(LogError::Storage("no space left on device".to_string()));
            }
            self.appends_left.fetch_sub(1, Ordering::SeqCst);
            self.inner.append(items)
        }
        fn last_seq(&self) -> Result<Seq, LogError> {
            self.inner.last_seq()
        }
        fn read_after(
            &self,
            after: Seq,
            kinds: Kinds,
            limit: usize,
        ) -> Result<Vec<Item>, LogError> {
            self.inner.read_after(after, kinds, limit)
        }
        fn read_before(
            &self,
            before: Seq,
            kinds: Kinds,
            limit: usize,
        ) -> Result<Vec<Item>, LogError> {
            self.inner.read_before(before, kinds, limit)
        }
        fn find(&self, key: &str) -> Result<Option<Item>, LogError> {
            self.inner.find(key)
        }
    }

    #[test]
    fn when_the_log_cannot_be_written_nothing_happened() {
        let engine = MemEngine::new();
        let appends_left = Arc::new(AtomicUsize::new(1));
        let inner = engine
            .open(Path::new("/agents/a"), standard_set("zstd").unwrap())
            .unwrap();
        let mut recorder = Recorder::open(Box::new(Failing {
            inner,
            appends_left: appends_left.clone(),
        }))
        .unwrap();
        recorder.accept(b"first".to_vec(), Origin::User, 1).unwrap();
        let before = recorder.agent().clone();

        let refused = recorder.accept(b"second".to_vec(), Origin::User, 2);
        assert!(
            matches!(refused, Err(JournalError::Log(_))),
            "the caller is told the message was not accepted"
        );
        assert_eq!(recorder.agent(), &before, "and the agent is as it was");
        assert_eq!(
            open(&engine).agent(),
            &before,
            "on disk too: no half of the message was kept"
        );

        appends_left.store(10, Ordering::SeqCst);
        let accepted = recorder
            .accept(b"second, again".to_vec(), Origin::User, 3)
            .unwrap();
        assert_eq!(
            accepted.effects,
            vec![],
            "the first turn is still live; the retried message waits"
        );
        assert_eq!(
            recorder.agent().waiting().count(),
            1,
            "and it was accepted once, not twice"
        );
    }

    #[test]
    fn a_refused_command_writes_nothing() {
        let engine = MemEngine::new();
        let mut recorder = open(&engine);
        let refused = recorder.handle(
            Command::TurnEnded {
                turn: TurnId(9),
                outcome: RunOutcome::Completed,
            },
            1,
        );
        assert!(matches!(
            refused,
            Err(JournalError::Refused(Refusal::NotLive(TurnId(9))))
        ));
        let log = engine
            .open(Path::new("/agents/a"), standard_set("zstd").unwrap())
            .unwrap();
        assert_eq!(log.last_seq().unwrap(), 0);
    }

    #[test]
    fn a_log_that_cannot_have_happened_is_refused_at_open() {
        let engine = MemEngine::new();
        let mut log = engine
            .open(Path::new("/agents/a"), standard_set("zstd").unwrap())
            .unwrap();
        let impossible = AgentEvent::Turn {
            turn: TurnId(1),
            change: crate::turn::TurnEvent::Started {
                at_ms: 1,
                takeover: None,
            },
        };
        log.append(&[event_item(&impossible, 1).unwrap()]).unwrap();
        log.append(&[NewItem::new(kind::AGENT_EVENT, 2, b"not json".to_vec())])
            .unwrap();
        drop(log);
        let opened = Recorder::open(
            engine
                .open(Path::new("/agents/a"), standard_set("zstd").unwrap())
                .unwrap(),
        );
        assert!(
            matches!(opened, Err(JournalError::Illegal { seq: 1, .. })),
            "a start with no acceptance cannot have happened"
        );
    }

    /// A Stop's line as today's build writes it: who stopped, nothing more.
    const TODAY_SETTLED: &str = r#"{"agent":"turn","turn":1,"change":{"event":"settled","outcome":{"outcome":"stopped","by":"user"},"at_ms":5}}"#;
    const TODAY_REQUESTED: &str =
        r#"{"agent":"stop-requested","turn":1,"by":"agent:omar","at_ms":5}"#;
    const TODAY_PAUSED: &str = r#"{"agent":"paused","by":"user","at_ms":5}"#;

    #[test]
    fn a_stop_written_by_todays_build_is_read_as_it_was_and_written_so_again() {
        // Read: who stopped, not known to the Host, for no reason given.
        let settled: AgentEvent = serde_json::from_str(TODAY_SETTLED).unwrap();
        let AgentEvent::Turn {
            change: crate::turn::TurnEvent::Settled { outcome, .. },
            ..
        } = &settled
        else {
            panic!("{settled:?}");
        };
        assert_eq!(outcome.stopped_by(), Some(Control::by("user")));
        let requested: AgentEvent = serde_json::from_str(TODAY_REQUESTED).unwrap();
        assert!(matches!(
            requested,
            AgentEvent::StopRequested { ref by, verified: false, ref reason, .. }
                if by == "agent:omar" && reason.is_empty()
        ));
        let paused: AgentEvent = serde_json::from_str(TODAY_PAUSED).unwrap();
        assert!(matches!(
            paused,
            AgentEvent::Paused { ref by, verified: false, ref reason, .. }
                if by == "user" && reason.is_empty()
        ));
        // Written: a Stop that is the user's claim and gives no reason is the same line.
        assert_eq!(serde_json::to_string(&settled).unwrap(), TODAY_SETTLED);
        assert_eq!(serde_json::to_string(&requested).unwrap(), TODAY_REQUESTED);
        assert_eq!(serde_json::to_string(&paused).unwrap(), TODAY_PAUSED);
    }

    #[test]
    fn a_stop_written_by_this_build_is_read_by_todays_and_a_note_is_passed_by() {
        // Today's types, as today's build has them: they deny no field they do not know.
        #[derive(Deserialize)]
        #[serde(tag = "agent", rename_all = "kebab-case")]
        #[allow(dead_code)]
        enum TodayEvent {
            Turn { turn: u64, change: TodayChange },
            StopRequested { turn: u64, by: String, at_ms: i64 },
            Paused { by: String, at_ms: i64 },
        }
        #[derive(Deserialize)]
        #[serde(tag = "event", rename_all = "kebab-case")]
        #[allow(dead_code)]
        enum TodayChange {
            Settled { outcome: TodayOutcome, at_ms: i64 },
        }
        #[derive(Deserialize)]
        #[serde(tag = "outcome", rename_all = "kebab-case")]
        #[allow(dead_code)]
        enum TodayOutcome {
            Stopped { by: String },
        }
        let by = Control {
            actor: "agent:omar".to_string(),
            verified: true,
            reason: "it loops".to_string(),
        };
        let settled = AgentEvent::Turn {
            turn: TurnId(1),
            change: crate::turn::TurnEvent::Settled {
                outcome: crate::turn::Outcome::stopped(by.clone()),
                at_ms: 5,
            },
        };
        let line = serde_json::to_string(&settled).unwrap();
        assert_eq!(
            line,
            r#"{"agent":"turn","turn":1,"change":{"event":"settled","outcome":{"outcome":"stopped","by":"agent:omar","verified":true,"reason":"it loops"},"at_ms":5}}"#
        );
        let read: TodayEvent = serde_json::from_str(&line).unwrap();
        assert!(
            matches!(read, TodayEvent::Turn { change: TodayChange::Settled { outcome: TodayOutcome::Stopped { by }, .. }, .. } if by == "agent:omar")
        );
        let requested = AgentEvent::StopRequested {
            turn: TurnId(1),
            by: by.actor.clone(),
            verified: true,
            reason: by.reason.clone(),
            at_ms: 5,
        };
        let line = serde_json::to_string(&requested).unwrap();
        assert!(serde_json::from_str::<TodayEvent>(&line).is_ok(), "{line}");
        // The Stop of an agent that runs no turn: its pause is the one line that says whose Stop
        // it was, and today's build reads it as the pause it knows.
        let engine = MemEngine::default();
        let mut recorder = open(&engine);
        recorder
            .handle(Command::Stop { by: by.clone() }, 6)
            .unwrap();
        let items = recorder.log().read_after(0, kind::MACHINERY, 10).unwrap();
        let lines: Vec<String> = items
            .iter()
            .map(|item| String::from_utf8(item.body.clone()).unwrap())
            .collect();
        let paused =
            r#"{"agent":"paused","by":"agent:omar","verified":true,"reason":"it loops","at_ms":6}"#;
        assert_eq!(lines, vec![paused.to_string()]);
        assert!(matches!(
            serde_json::from_str::<TodayEvent>(paused).unwrap(),
            TodayEvent::Paused { by, .. } if by == "agent:omar"
        ));
        let read: AgentEvent = serde_json::from_str(paused).unwrap();
        assert!(matches!(
            read,
            AgentEvent::Paused { verified: true, ref reason, .. } if reason == "it loops"
        ));
        drop(recorder);

        // A repair's note is an event today's build does not know: it is written as a kind of
        // its own, which today's build passes by (it reads only events as events), so that it
        // still opens the agent. This build reads it back.
        let engine = MemEngine::default();
        let mut recorder = open(&engine);
        recorder
            .handle(Command::Repair { by: by.clone() }, 7)
            .unwrap();
        let items = recorder.log().read_after(0, kind::MACHINERY, 10).unwrap();
        let kinds: Vec<u16> = items.iter().map(|item| item.kind).collect();
        assert_eq!(kinds, vec![kind::NOTE]);
        assert_ne!(kind::NOTE, kind::AGENT_EVENT);
        drop(recorder);
        let reopened = open(&engine);
        let note = reopened.agent().note().unwrap();
        assert_eq!((&note.by, note.at_ms), (&by, 7));
    }

    fn message(key: &str, admission: Admission) -> Incoming {
        Incoming {
            key: Some(key.to_string()),
            body: key.as_bytes().to_vec(),
            origin: Origin::User,
            admission,
            coordination: None,
            user_word: false,
        }
    }

    #[test]
    fn a_selected_takeover_survives_reopen_and_enters_the_next_message_once() {
        use crate::takeover::{Input, Selection, Start};
        use crate::turn::Outcome;

        let engine = MemEngine::new();
        let mut recorder = open(&engine);
        for (at, id) in [(1, "u-first"), (2, "u-second"), (3, "u-third")] {
            recorder
                .accept_message(message(id, Admission::Queue), at)
                .unwrap();
        }
        let selected = Selection {
            into: TurnId(2),
            attempt: 1,
            fence: 128,
            trace: Some("trace-second".to_string()),
            start: Start {
                from: TurnId(1),
                session: "session-new".to_string(),
                input: Input::ClaudeFresh {
                    first: "first text".to_string(),
                },
            },
        };
        let rows = |recorder: &Recorder| {
            recorder
                .log()
                .read_after(0, kind::ROWS, 10)
                .unwrap()
                .into_iter()
                .filter_map(|item| item.key)
                .collect::<Vec<_>>()
        };
        let select = Command::SelectTakeover {
            selected: selected.clone(),
        };
        assert!(recorder.handle(select.clone(), 4).unwrap().is_empty());
        drop(recorder);

        let mut recorder = open(&engine);
        assert_eq!(recorder.agent().selected_takeover(), Some(&selected));
        assert_eq!(rows(&recorder), ["u-first"]);
        assert!(
            recorder
                .handle(Command::ClearTakeover { from: TurnId(1) }, 5)
                .unwrap()
                .is_empty()
        );
        assert_eq!(recorder.agent().selected_takeover(), None);
        assert_eq!(rows(&recorder), ["u-first"]);
        recorder.handle(select, 6).unwrap();

        let mut batch = recorder.batch();
        batch
            .command(Command::FinishTakeover { from: TurnId(1) }, 7)
            .unwrap();
        assert_eq!(batch.agent().live_takeover(), Some(&selected.start));
        let committed = batch.commit().unwrap();
        assert!(matches!(
            committed.effects.as_slice(),
            [Effect::StartTurn {
                turn: TurnId(2),
                ..
            }]
        ));
        assert_eq!(rows(&recorder), ["u-first", "u-second"]);
        let end = recorder.agent().last().unwrap();
        assert_eq!(
            end.outcome,
            Outcome::Replaced {
                by: TurnId(2),
                trace: Some("trace-second".to_string()),
            },
        );
        let end = crate::conversation::TurnEnd::of(end, "u-first").unwrap();
        assert_eq!(end.status, "replaced");
        assert_eq!(end.replaced_by.as_deref(), Some("trace-second"));
        drop(recorder);

        let recorder = open(&engine);
        assert_eq!(recorder.agent().selected_takeover(), None);
        assert_eq!(recorder.agent().live_takeover(), Some(&selected.start));
        assert!(!recorder.agent().can_take_over(TurnId(2), TurnId(3), 1));
        assert_eq!(recorder.agent().user_stop_generation(), 0);
        assert!(!recorder.agent().is_paused());
        assert_eq!(rows(&recorder), ["u-first", "u-second"]);
    }

    #[test]
    fn a_message_sent_twice_is_accepted_once() {
        let engine = MemEngine::new();
        let mut recorder = open(&engine);
        let first = recorder
            .accept_message(message("u-1", Admission::Queue), 1)
            .unwrap();
        assert_eq!((first.turn, first.duplicate), (Some(TurnId(1)), false));
        let again = recorder
            .accept_message(message("u-1", Admission::Queue), 2)
            .unwrap();
        assert!(again.duplicate, "the same id is the same message");
        assert_eq!(again.message_seq, first.message_seq);
        assert_eq!(again.effects, vec![], "and it starts nothing");
        assert_eq!(recorder.agent().next_turn(), TurnId(2), "one turn, not two");
        // The retry may arrive after a crash: the log remembers, not the process.
        drop(recorder);
        let mut recorder = open(&engine);
        assert!(
            recorder
                .accept_message(message("u-1", Admission::Queue), 3)
                .unwrap()
                .duplicate
        );
        let other = recorder
            .accept_message(message("u-2", Admission::Queue), 4)
            .unwrap();
        assert_eq!((other.turn, other.duplicate), (Some(TurnId(2)), false));
    }

    #[test]
    fn a_same_batch_start_counts_showing_the_message_only_when_it_went_through_the_queue() {
        for (admission, expected) in [
            (Admission::Queue, 0),
            (Admission::Later, 3),
            (Admission::Background, 3),
        ] {
            let engine = MemEngine::new();
            let mut recorder = open(&engine);
            let accepted = recorder
                .accept_message(message("u-1", admission), 1)
                .unwrap();
            assert!(accepted.entered);
            assert!(recorder.unshown_waiting().next().is_none());
            assert_eq!(recorder.agent().queue_revision(), expected);
            let markers = recorder
                .log()
                .read_after(0, Kinds::only(kind::QUEUE_SHOWN), 10)
                .unwrap();
            assert_eq!(markers.len(), usize::from(expected != 0));
            assert!(markers.iter().all(|marker| marker.turn == Some(1)));
            drop(recorder);
            assert_eq!(open(&engine).agent().queue_revision(), expected);
        }
    }

    #[test]
    fn a_message_left_for_later_enters_the_conversation_when_its_turn_starts() {
        let engine = MemEngine::new();
        let mut recorder = open(&engine);
        let rows = |r: &Recorder| {
            r.log()
                .read_after(0, kind::ROWS, 100)
                .unwrap()
                .into_iter()
                .map(|item| (item.key.unwrap_or_default(), item.turn))
                .collect::<Vec<_>>()
        };
        let first = recorder
            .accept_message(message("u-1", Admission::Later), 1)
            .unwrap();
        assert!(first.entered, "nothing was in its way: it is said at once");
        let said = recorder
            .accept_message(message("u-2", Admission::Queue), 2)
            .unwrap();
        assert!(
            !said.entered,
            "said while the agent is busy: waiting, and not in the conversation yet"
        );
        let later = recorder
            .accept_message(message("u-3", Admission::Later), 3)
            .unwrap();
        assert!(!later.entered);
        assert_eq!(
            rows(&recorder),
            vec![("u-1".to_string(), Some(1))],
            "what waits is in the queue, not in the conversation"
        );
        let before = recorder.conversation_seq();
        assert!(
            recorder
                .accept_message(message("u-3", Admission::Later), 4)
                .unwrap()
                .duplicate,
            "and it is still the same message when it is sent again"
        );
        assert_eq!(recorder.conversation_seq(), before);
        // The first turn ends, the second starts: its message enters, in the same write.
        let ended = |turn| Command::TurnEnded {
            turn: TurnId(turn),
            outcome: crate::turn::RunOutcome::Completed,
        };
        recorder.handle(ended(1), 5).unwrap();
        assert_eq!(
            rows(&recorder),
            vec![("u-1".to_string(), Some(1)), ("u-2".to_string(), Some(2))]
        );
        assert_eq!(recorder.conversation_seq(), recorder.last_seq());
        // The second ends, the third starts: now its message enters, in the same write.
        let effects = recorder.handle(ended(2), 6).unwrap();
        assert_eq!(
            effects,
            vec![Effect::StartTurn {
                turn: TurnId(3),
                message_seq: later.message_seq
            }]
        );
        assert_eq!(
            rows(&recorder),
            vec![
                ("u-1".to_string(), Some(1)),
                ("u-2".to_string(), Some(2)),
                ("u-3".to_string(), Some(3))
            ]
        );
        assert_eq!(recorder.conversation_seq(), recorder.last_seq());
        // A restart finds the same conversation and the same newest change.
        let (seq, all) = (recorder.conversation_seq(), rows(&recorder));
        drop(recorder);
        let recorder = open(&engine);
        assert_eq!((recorder.conversation_seq(), rows(&recorder)), (seq, all));
        assert!(
            recorder
                .log()
                .find("u-3")
                .unwrap()
                .is_some_and(|item| item.kind == kind::MESSAGE),
            "the id finds the row, not the waiting copy"
        );
    }

    /// Issue 491: a message that must wait enters the conversation in the write that starts its
    /// turn, whoever sent it, and its row keeps when it was sent. One that starts at once is
    /// written as it always was.
    #[test]
    fn a_message_said_to_a_busy_agent_enters_the_conversation_when_its_turn_starts() {
        let engine = MemEngine::new();
        let mut recorder = open(&engine);
        let said = |key: &str, text: &str, origin: Origin, admission| Incoming {
            key: Some(key.to_string()),
            body: serde_json::to_vec(&serde_json::json!({ "id": key, "text": text })).unwrap(),
            origin,
            admission,
            coordination: None,
            user_word: false,
        };
        let items = |r: &Recorder, key: &str| {
            let all = r.log().read_after(0, Kinds::ALL, 1_000).unwrap();
            let of = all
                .into_iter()
                .filter(|item| item.key.as_deref() == Some(key));
            of.map(|item| (item.kind, item.ts_ms, item.turn, item.body))
                .collect::<Vec<_>>()
        };
        let rows = |r: &Recorder| {
            let all = r.log().read_after(0, kind::ROWS, 1_000).unwrap();
            all.into_iter()
                .map(|item| item.key.unwrap_or_default())
                .collect::<Vec<_>>()
        };
        let body = |text: &str, key: &str| {
            serde_json::to_vec(&serde_json::json!({ "id": key, "text": text })).unwrap()
        };
        let sent = |text: &str, key: &str, at: i64| {
            let row = serde_json::json!({ "id": key, "text": text, "sent_at_ms": at });
            serde_json::to_vec(&row).unwrap()
        };
        let ended = |turn| Command::TurnEnded {
            turn: TurnId(turn),
            outcome: RunOutcome::Completed,
        };

        // A free agent: the message starts at once and is written as it always was.
        let first = recorder
            .accept_message(said("u-m1", "one", Origin::User, Admission::Queue), 10)
            .unwrap();
        assert!(first.entered);
        assert_eq!(
            items(&recorder, "u-m1"),
            vec![(kind::MESSAGE, 10, Some(1), body("one", "u-m1"))],
            "no send time of its own: its row's time is when it was sent"
        );

        // The user, a trigger and a nameless agent each say something while it is busy: each
        // waits outside the conversation, the user's with its delivery receipt.
        let trigger = Origin::Trigger {
            name: "schedule".to_string(),
        };
        let nameless = Origin::Agent {
            agent_id: String::new(),
        };
        let mut waiting = Vec::new();
        for (key, origin, at) in [
            ("u-m2", Origin::User, 20),
            ("u-t3", trigger, 21),
            ("u-a4", nameless, 22),
        ] {
            let accepted = recorder
                .accept_message(said(key, key, origin, Admission::Queue), at)
                .unwrap();
            assert!(!accepted.entered && !accepted.duplicate, "{key}");
            assert_eq!(
                items(&recorder, key),
                vec![(
                    kind::WAITING,
                    at,
                    accepted.turn.map(|t| t.0),
                    body(key, key)
                )]
            );
            waiting.push(accepted);
        }
        assert_eq!(
            rows(&recorder),
            vec!["u-m1"],
            "nothing but the first is a row"
        );
        let ids = |r: &Recorder| r.agent().waiting().map(|q| q.id.0).collect::<Vec<_>>();
        assert_eq!(ids(&recorder), vec![2, 3, 4]);
        assert!(
            recorder.agent().deliveries().holds(2),
            "what was said keeps its receipt while it waits"
        );
        assert!(
            !recorder.agent().deliveries().holds(3),
            "a trigger's has none"
        );

        // The same id again: one item, and nothing new.
        let last = recorder.last_seq();
        let again = recorder
            .accept_message(said("u-m2", "u-m2", Origin::User, Admission::Queue), 23)
            .unwrap();
        assert!(again.duplicate && !again.entered);
        assert_eq!(again.message_seq, waiting[0].message_seq);
        assert_eq!(recorder.last_seq(), last);

        // The user rewords it while it waits, and takes the nameless agent's back.
        let reworded = recorder
            .reword(TurnId(2), |_| Ok(body("two, better", "u-m2")), 24)
            .unwrap();
        assert_eq!(reworded, Reworded::Done);
        recorder
            .handle(
                Command::Withdraw {
                    turn: TurnId(4),
                    by: "user".to_string(),
                },
                25,
            )
            .unwrap();
        assert_eq!(rows(&recorder), vec!["u-m1"]);

        // A crash between the acceptance and the start: what waits is still waiting, and no
        // row of it is there.
        drop(recorder);
        let mut recorder = open(&engine);
        assert_eq!(ids(&recorder), vec![2, 3]);
        assert_eq!(rows(&recorder), vec!["u-m1"]);

        // The first turn ends: the second starts, and its message enters in that very write,
        // with the words it was given last and the moment it was sent.
        let reworded_seq = recorder.agent().waiting().next().unwrap().message_seq;
        assert_ne!(reworded_seq, waiting[0].message_seq);
        let before = recorder.last_seq();
        let revision = recorder.agent().queue_revision();
        let effects = recorder.handle(ended(1), 30).unwrap();
        assert_eq!(
            effects,
            vec![Effect::StartTurn {
                turn: TurnId(2),
                message_seq: reworded_seq
            }],
            "the turn answers the reworded message"
        );
        let row = recorder.log().read_after(before, kind::ROWS, 10).unwrap();
        assert_eq!(
            row.iter()
                .map(|item| (item.kind, item.ts_ms, item.turn, item.body.clone()))
                .collect::<Vec<_>>(),
            vec![(kind::MESSAGE, 30, Some(2), sent("two, better", "u-m2", 20))],
            "the row stands where its turn starts, and keeps when it was sent"
        );
        assert_eq!(recorder.conversation_seq(), recorder.last_seq());
        assert_eq!(recorder.agent().queue_revision(), revision + 2);
        let mut recorder = open(&engine);
        assert_eq!(recorder.agent().queue_revision(), revision + 2);
        assert_eq!(
            recorder
                .reword(TurnId(2), |_| Ok(body("too late", "u-m2")), 31)
                .unwrap(),
            Reworded::NotWaiting,
            "once its turn has started there is nothing to reword"
        );
        assert_eq!(rows(&recorder), vec!["u-m1", "u-m2"]);
        recorder.handle(ended(2), 40).unwrap();
        assert_eq!(rows(&recorder), vec!["u-m1", "u-m2", "u-t3"]);
        let trigger_row = recorder.log().find("u-t3").unwrap().unwrap();
        assert_eq!(
            (trigger_row.kind, trigger_row.ts_ms, trigger_row.body),
            (kind::MESSAGE, 40, sent("u-t3", "u-t3", 21)),
            "a trigger's the same"
        );

        // A message the user wants now, while a turn runs: it ends that turn, and enters when
        // its own starts.
        let direct = recorder
            .accept_message(said("u-d5", "now", Origin::User, Admission::Direct), 50)
            .unwrap();
        assert!(!direct.entered);
        assert_eq!(direct.effects, vec![Effect::StopTurn { turn: TurnId(3) }]);
        assert_eq!(rows(&recorder), vec!["u-m1", "u-m2", "u-t3"]);
        recorder.handle(ended(3), 55).unwrap();
        assert_eq!(rows(&recorder), vec!["u-m1", "u-m2", "u-t3", "u-d5"]);
        recorder.handle(ended(5), 56).unwrap();

        // Held: background work waits, held, outside; what the user says after the hold starts
        // at once and is written as it always was.
        recorder
            .handle(
                Command::Stop {
                    by: Control::by("user"),
                },
                60,
            )
            .unwrap();
        let background = recorder
            .accept_message(
                said("u-b6", "bg", trigger_of("schedule"), Admission::Background),
                61,
            )
            .unwrap();
        assert!(!background.entered);
        let after = recorder
            .accept_message(said("u-m7", "after", Origin::User, Admission::Queue), 62)
            .unwrap();
        assert!(after.entered);
        assert_eq!(
            items(&recorder, "u-m7"),
            vec![(kind::MESSAGE, 62, Some(7), body("after", "u-m7"))]
        );
        assert_eq!(
            rows(&recorder),
            vec!["u-m1", "u-m2", "u-t3", "u-d5", "u-m7"],
            "the taken back and the held are no rows"
        );
        // Each message is a waiting item or a row, never both at once: a row is only ever
        // written after its waiting copy, in the write that started its turn.
        for key in ["u-m2", "u-t3", "u-d5"] {
            let kinds: Vec<u16> = items(&recorder, key).iter().map(|item| item.0).collect();
            assert_eq!(kinds.last(), Some(&kind::MESSAGE), "{key}");
            assert_eq!(
                kinds.iter().filter(|k| **k == kind::MESSAGE).count(),
                1,
                "{key}"
            );
        }
    }

    /// A turn that waits to be tried again, or is on its way out after a Stop, is still the
    /// agent's turn: what is sent meanwhile waits outside, and enters when its own turn starts.
    #[test]
    fn a_message_to_a_parked_or_a_stopping_turn_enters_when_its_own_turn_starts() {
        let engine = MemEngine::new();
        let mut recorder = open(&engine);
        let rows = |r: &Recorder| {
            let all = r.log().read_after(0, kind::ROWS, 100).unwrap();
            all.into_iter()
                .map(|item| item.key.unwrap_or_default())
                .collect::<Vec<_>>()
        };
        let ended = |turn| Command::TurnEnded {
            turn: TurnId(turn),
            outcome: RunOutcome::Completed,
        };
        recorder
            .accept_message(message("u-1", Admission::Queue), 1)
            .unwrap();
        recorder
            .handle(
                Command::TurnParked {
                    turn: TurnId(1),
                    wait: Wait::Retry {
                        until_ms: 5_000,
                        resume: false,
                    },
                    kind: "connection".to_string(),
                    reason: "read ECONNRESET".to_string(),
                },
                2,
            )
            .unwrap();
        let to_parked = recorder
            .accept_message(message("u-2", Admission::Queue), 3)
            .unwrap();
        assert!(!to_parked.entered);
        assert_eq!(rows(&recorder), vec!["u-1"]);
        recorder
            .handle(Command::TurnRetried { turn: TurnId(1) }, 4)
            .unwrap();
        assert_eq!(
            rows(&recorder),
            vec!["u-1"],
            "trying again starts no other turn"
        );
        recorder.handle(ended(1), 5).unwrap();
        assert_eq!(rows(&recorder), vec!["u-1", "u-2"]);

        // Stopped: the turn is on its way out, and what the user says now waits for that
        // moment only, then runs, and enters as it starts.
        recorder
            .handle(
                Command::Stop {
                    by: Control::by("user"),
                },
                6,
            )
            .unwrap();
        assert!(recorder.agent().stopping().is_some());
        let to_stopping = recorder
            .accept_message(message("u-3", Admission::Queue), 7)
            .unwrap();
        assert!(!to_stopping.entered);
        assert_eq!(rows(&recorder), vec!["u-1", "u-2"]);
        let effects = recorder.handle(ended(2), 8).unwrap();
        assert_eq!(
            effects,
            vec![Effect::StartTurn {
                turn: TurnId(3),
                message_seq: to_stopping.message_seq
            }]
        );
        assert_eq!(rows(&recorder), vec!["u-1", "u-2", "u-3"]);
    }

    /// A message said to a busy agent as a build before issue 491 wrote it: as a row at once,
    /// with its turn, in one write. Answers where the row is.
    fn said_as_before(recorder: &mut Recorder, key: &str, now_ms: i64) -> Seq {
        let message_seq = recorder.last_seq() + 1;
        let turn = recorder.agent().next_turn().0;
        let mut batch = recorder.batch();
        let mut item = NewItem::new(kind::MESSAGE, now_ms, key.as_bytes().to_vec()).in_turn(turn);
        item.key = Some(key.to_string());
        batch.item(item);
        let accept = Command::Accept {
            message_seq,
            origin: Origin::User,
            admission: Admission::Queue,
            coordination: None,
            user_word: false,
        };
        batch.command(accept, now_ms).unwrap();
        batch.commit().unwrap();
        message_seq
    }

    /// A log that a build before issue 491 wrote: a message said to a busy agent was put into
    /// the conversation at once, and waits there. It stays where it is: its words cannot change,
    /// and its turn starts without writing it again. (A start of the agent anew writes it anew:
    /// `an_agent_started_again_has_a_conversation_that_begins_after_it`.)
    #[test]
    fn a_message_an_older_build_put_into_the_conversation_while_it_waited_stays_there() {
        let engine = MemEngine::new();
        let mut recorder = open(&engine);
        let rows = |r: &Recorder| {
            let all = r.log().read_after(0, kind::ROWS, 100).unwrap();
            all.into_iter()
                .map(|item| item.key.unwrap_or_default())
                .collect::<Vec<_>>()
        };
        recorder
            .accept_message(message("u-1", Admission::Queue), 1)
            .unwrap();
        let message_seq = said_as_before(&mut recorder, "u-2", 2);
        let mut recorder = open(&engine);
        assert_eq!(
            recorder.agent().waiting().count(),
            1,
            "its turn still waits"
        );
        assert_eq!(
            recorder.unshown_waiting().count(),
            0,
            "its row is already shown"
        );
        assert_eq!(rows(&recorder), vec!["u-1", "u-2"]);
        assert_eq!(
            recorder
                .reword(TurnId(2), |_| Ok(b"x".to_vec()), 3)
                .unwrap(),
            Reworded::InConversation
        );
        let effects = recorder
            .handle(
                Command::TurnEnded {
                    turn: TurnId(1),
                    outcome: RunOutcome::Completed,
                },
                4,
            )
            .unwrap();
        assert_eq!(
            effects,
            vec![Effect::StartTurn {
                turn: TurnId(2),
                message_seq
            }]
        );
        assert_eq!(rows(&recorder), vec!["u-1", "u-2"], "not written twice");
        assert!(!recorder.shown_waiting.contains(&TurnId(2)));
    }

    fn trigger_of(name: &str) -> Origin {
        Origin::Trigger {
            name: name.to_string(),
        }
    }

    #[test]
    fn a_direct_message_is_recorded_as_one_and_replaces_the_live_turn() {
        let engine = MemEngine::new();
        let mut recorder = open(&engine);
        recorder
            .accept_message(message("u-1", Admission::Queue), 1)
            .unwrap();
        recorder
            .accept_message(message("u-2", Admission::Queue), 2)
            .unwrap();
        let direct = recorder
            .accept_message(message("u-3", Admission::Direct), 3)
            .unwrap();
        assert_eq!(direct.effects, vec![Effect::StopTurn { turn: TurnId(1) }]);
        let order = |r: &Recorder| r.agent().waiting().map(|q| q.id.0).collect::<Vec<_>>();
        assert_eq!(order(&recorder), vec![3, 2]);
        drop(recorder);
        assert_eq!(
            order(&open(&engine)),
            vec![3, 2],
            "the order survives a restart"
        );
    }

    #[test]
    fn an_agent_started_again_has_a_conversation_that_begins_after_it() {
        let engine = MemEngine::new();
        let mut recorder = open(&engine);
        assert_eq!((recorder.floor(), recorder.conversation_seq()), (0, 0));
        // A message that is answered, one that was said and waits in the conversation (as a
        // build before issue 491 wrote it), one that waits outside it.
        recorder
            .accept_message(message("u-1", Admission::Queue), 1)
            .unwrap();
        let said = said_as_before(&mut recorder, "u-2", 2);
        let later = recorder
            .accept_message(message("u-3", Admission::Queue), 3)
            .unwrap();
        let waits = |r: &Recorder| -> Vec<(u64, Seq)> {
            let waiting = r.agent().waiting();
            waiting
                .map(|queued| (queued.id.0, queued.message_seq))
                .collect()
        };
        assert_eq!(waits(&recorder), vec![(2, said), (3, later.message_seq)]);
        // While its turn runs it is not started again, and nothing is written.
        let before = recorder.last_seq();
        assert_eq!(recorder.start_again(4).unwrap(), None);
        assert_eq!((recorder.last_seq(), recorder.floor()), (before, 0));
        // The turn is stopped, and ends; the mailbox is held meanwhile.
        recorder
            .handle(
                Command::Stop {
                    by: Control::by("relaunch"),
                },
                5,
            )
            .unwrap();
        let ended = Command::TurnEnded {
            turn: TurnId(1),
            outcome: RunOutcome::Stopped {
                by: "relaunch".to_string(),
            },
        };
        recorder.handle(ended, 6).unwrap();
        let old_conversation = recorder.conversation_seq();
        assert!(old_conversation > 0);

        // Started again: one message is in the conversation already, and is written anew after
        // where the old conversation ends. The one that waits outside enters the new one when
        // it runs.
        assert_eq!(recorder.start_again(7).unwrap(), Some(1));
        let floor = recorder.floor();
        assert!(floor > old_conversation, "{floor}");
        let moved = waits(&recorder);
        assert_eq!(moved[1], (3, later.message_seq));
        assert!(moved[0].0 == 2 && moved[0].1 > floor, "{moved:?}");
        assert_eq!(
            recorder.conversation_seq(),
            moved[0].1,
            "the conversation is what was written after"
        );
        let kept = recorder
            .log()
            .read_after(moved[0].1 - 1, Kinds::only(kind::MESSAGE), 1)
            .unwrap();
        assert_eq!(kept[0].body, b"u-2".to_vec(), "in its own words");
        assert_eq!(recorder.agent().backend_session(), None);
        // The same message sent again is still the message that is known.
        let again = recorder
            .accept_message(message("u-2", Admission::Queue), 8)
            .unwrap();
        assert!(again.duplicate);

        // All of it is what a restart of the Host reads back.
        let state = recorder.agent().clone();
        drop(recorder);
        let mut recorder = open(&engine);
        assert_eq!(recorder.agent(), &state);
        assert_eq!(
            (recorder.floor(), recorder.conversation_seq()),
            (floor, moved[0].1)
        );
        // Started again once more with nothing said since: an empty conversation.
        recorder
            .handle(
                Command::Withdraw {
                    turn: TurnId(2),
                    by: "user".to_string(),
                },
                9,
            )
            .unwrap();
        assert_eq!(recorder.start_again(10).unwrap(), Some(0));
        assert!(recorder.floor() > floor);
        assert_eq!(recorder.conversation_seq(), 0, "nothing is in it yet");
    }

    #[test]
    fn a_batch_is_one_write_and_a_refused_command_does_not_spoil_it() {
        let engine = MemEngine::new();
        let mut recorder = open(&engine);
        recorder.accept(b"go".to_vec(), Origin::User, 1).unwrap();
        let before = recorder.log().last_seq().unwrap();

        let mut batch = recorder.batch();
        batch
            .command(Command::TurnStarted { turn: TurnId(1) }, 10)
            .unwrap();
        let reply = batch.item(NewItem::new(kind::REPLY, 11, b"hello".to_vec()).keyed("r-1"));
        assert_eq!(
            batch.command(
                Command::TurnMoved {
                    turn: TurnId(7),
                    activity: Activity::Waiting
                },
                12
            ),
            Err(Refusal::NotLive(TurnId(7))),
            "a signal about another turn is refused"
        );
        batch
            .command(
                Command::TurnEnded {
                    turn: TurnId(1),
                    outcome: RunOutcome::Completed,
                },
                13,
            )
            .unwrap();
        batch.cursor(TurnId(1), 4_096, 13);
        assert!(
            batch.agent().live().is_none(),
            "the batch sees the turn as over"
        );
        let committed = batch.commit().unwrap();

        assert_eq!(committed.first_seq, before + 1);
        assert_eq!(
            recorder.log().find("r-1").unwrap().unwrap().seq,
            committed.seq_of(reply),
            "an item is where the batch said it would be"
        );
        assert_eq!(committed.last_seq, recorder.log().last_seq().unwrap());
        assert!(recorder.agent().live().is_none());
        assert_eq!(recorder.agent().settled(), 1);
        assert_eq!(recorder.spool_offset(TurnId(1)), 4_096);
        assert_eq!(
            recorder.spool_offset(TurnId(2)),
            0,
            "a cursor belongs to its turn"
        );
        let after = recorder.agent().clone();
        drop(recorder);
        let reopened = open(&engine);
        assert_eq!(reopened.agent(), &after);
        assert_eq!(
            reopened.spool_offset(TurnId(1)),
            4_096,
            "the cursor is rebuilt with the agent"
        );
    }

    #[test]
    fn a_follow_up_enters_on_its_echo_and_an_unread_one_still_obeys_stop() {
        let engine = MemEngine::new();
        let mut recorder = open(&engine);
        recorder.accept(b"first".to_vec(), Origin::User, 1).unwrap();
        recorder
            .handle(Command::TurnStarted { turn: TurnId(1) }, 2)
            .unwrap();
        for (key, uuid) in [("u-two", "read"), ("u-three", "unread")] {
            let mut incoming = message(key, Admission::Queue);
            incoming.body = serde_json::to_vec(&serde_json::json!({"id": key})).unwrap();
            let accepted = recorder.accept_message(incoming, 3).unwrap();
            assert!(!accepted.entered);
            let turn = accepted.turn.unwrap();
            recorder
                .handle(
                    Command::Join {
                        turn,
                        join: crate::steering::Join {
                            into: TurnId(1),
                            uuid: uuid.to_string(),
                            recovery: None,
                            together: false,
                        },
                    },
                    3,
                )
                .unwrap();
            assert_eq!(
                recorder
                    .reword(turn, |_| panic!("the reserved text is immutable"), 4)
                    .unwrap(),
                Reworded::NotWaiting
            );
            assert!(matches!(
                recorder.handle(
                    Command::Withdraw {
                        turn,
                        by: "user".into()
                    },
                    5
                ),
                Err(JournalError::Refused(Refusal::NotWaiting(_))),
            ));
        }
        drop(recorder);
        let mut recorder = open(&engine);
        assert_eq!(recorder.agent().joins().len(), 2);
        assert_eq!(
            recorder
                .log()
                .read_after(0, Kinds::only(kind::MESSAGE), 10)
                .unwrap()
                .len(),
            1,
        );

        recorder
            .handle(Command::JoinRead { turn: TurnId(2) }, 6)
            .unwrap();
        assert!(
            recorder
                .handle(Command::JoinRead { turn: TurnId(2) }, 7)
                .is_err()
        );
        recorder
            .handle(Command::JoinSettled { turn: TurnId(2) }, 8)
            .unwrap();
        let rows = recorder
            .log()
            .read_after(0, Kinds::only(kind::MESSAGE), 10)
            .unwrap();
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[1].turn, Some(2));
        assert_eq!(rows[1].ts_ms, 6);
        let steered: serde_json::Value = serde_json::from_slice(&rows[1].body).unwrap();
        assert_eq!(steered, serde_json::json!({"id": "u-two"}));

        recorder
            .handle(
                Command::Stop {
                    by: Control::by("user"),
                },
                9,
            )
            .unwrap();
        let effects = recorder
            .handle(
                Command::TurnEnded {
                    turn: TurnId(1),
                    outcome: RunOutcome::Completed,
                },
                10,
            )
            .unwrap();
        assert!(effects.is_empty(), "Stop holds the follow-up left unread");
        assert!(recorder.agent().joins().is_empty());
        assert!(recorder.agent().holds(TurnId(3)));
        drop(recorder);

        let mut recorder = open(&engine);
        let effects = recorder
            .handle(Command::Resume { by: "user".into() }, 11)
            .unwrap();
        assert!(matches!(
            effects.as_slice(),
            [Effect::StartTurn {
                turn: TurnId(3),
                ..
            }]
        ));
        let rows = recorder
            .log()
            .read_after(0, Kinds::only(kind::MESSAGE), 10)
            .unwrap();
        assert_eq!(rows.len(), 3);
        assert_eq!(rows[2].turn, Some(3));
        let waited: serde_json::Value = serde_json::from_slice(&rows[2].body).unwrap();
        assert_eq!(
            waited,
            serde_json::json!({"id": "u-three", "sent_at_ms": 3})
        );
    }

    /// A user's send admitted behind a turn that runs, and the user's Stop, in one write: each
    /// is where its own event is in the log, the Stop strictly after the admission, and the
    /// agent folded from the log again holds the send as it was left.
    #[test]
    fn a_send_and_the_users_stop_in_one_write_are_each_at_its_own_position() {
        use crate::delivery::revision;
        let engine = MemEngine::new();
        let mut recorder = open(&engine);
        recorder
            .accept_message(message("u-1", Admission::Queue), 1)
            .unwrap();
        let mut batch = recorder.batch();
        batch
            .command(Command::TurnStarted { turn: TurnId(1) }, 2)
            .unwrap();
        batch.commit().unwrap();
        // Where turn 1 was launched: its send is handed over there.
        let launched = recorder
            .log()
            .read_after(0, Kinds::only(kind::AGENT_EVENT), 10)
            .unwrap()
            .into_iter()
            .find(|item| {
                let event: AgentEvent = serde_json::from_slice(&item.body).unwrap();
                matches!(
                    event,
                    AgentEvent::Turn {
                        turn: TurnId(1),
                        change: crate::turn::TurnEvent::Started { .. }
                    }
                )
            })
            .expect("turn 1 was launched")
            .seq;
        recorder.take_deliveries();
        recorder.take_launched();

        let message_seq = recorder.last_seq() + 1;
        let mut batch = recorder.batch();
        let mut said = NewItem::new(kind::MESSAGE, 3, b"u-2".to_vec()).in_turn(2);
        said.key = Some("u-2".to_string());
        batch.item(said);
        let accept = Command::Accept {
            message_seq,
            origin: Origin::User,
            admission: Admission::Queue,
            coordination: None,
            user_word: false,
        };
        batch.command(accept, 3).unwrap();
        let stop = Command::Stop {
            by: Control::by("user"),
        };
        batch.command(stop, 4).unwrap();
        let committed = batch.commit().unwrap();

        // Where each event of the write is.
        let items = recorder
            .log()
            .read_after(committed.first_seq - 1, Kinds::only(kind::AGENT_EVENT), 10)
            .unwrap();
        let at = |found: &dyn Fn(&AgentEvent) -> bool| -> Seq {
            let item = items.iter().find(|item| {
                let event: AgentEvent = serde_json::from_slice(&item.body).unwrap();
                found(&event)
            });
            item.expect("the event is in the write").seq
        };
        let admitted = at(&|event| {
            matches!(
                event,
                AgentEvent::Turn {
                    turn: TurnId(2),
                    change: crate::turn::TurnEvent::Accepted { .. }
                }
            )
        });
        let fenced = at(&|event| matches!(event, AgentEvent::Paused { .. }));
        assert!(committed.first_seq < admitted && admitted < fenced);
        assert!(fenced <= committed.last_seq);

        let told: Vec<(u64, bool, bool, u64, u64)> = recorder
            .take_deliveries()
            .iter()
            .map(|send| (send.turn, send.fenced, send.handed, send.rev, send.seq))
            .collect();
        assert_eq!(
            told,
            [
                (2, false, false, 1, revision(admitted, 0)),
                (2, true, false, 2, revision(fenced, 0)),
            ],
            "admitted at its own event's position, fenced at the Stop's"
        );
        assert_eq!(recorder.agent().user_stop_generation(), 1);

        // Folded from the log: the same sends, at the same places. The turn that ran is not
        // over (it was asked to stop), so its send is held too, handed over at its launch.
        let held = recorder.agent().deliveries().clone();
        drop(recorder);
        let mut reopened = open(&engine);
        assert_eq!(reopened.agent().deliveries(), &held);
        let sends: Vec<(u64, bool, bool, u64, u64)> = reopened
            .agent()
            .deliveries()
            .sends()
            .map(|send| (send.turn, send.fenced, send.handed, send.rev, send.seq))
            .collect();
        assert_eq!(
            sends,
            [
                (1, false, true, 2, revision(launched, 0)),
                (2, true, false, 2, revision(fenced, 0)),
            ]
        );
        assert!(
            reopened.take_deliveries().is_empty(),
            "a fold tells nothing as changed"
        );
    }

    #[test]
    fn a_batch_that_is_dropped_or_cannot_be_written_never_happened() {
        let engine = MemEngine::new();
        let appends_left = Arc::new(AtomicUsize::new(1));
        let inner = engine
            .open(Path::new("/agents/a"), standard_set("zstd").unwrap())
            .unwrap();
        let mut recorder = Recorder::open(Box::new(Failing {
            inner,
            appends_left: appends_left.clone(),
        }))
        .unwrap();
        recorder.accept(b"go".to_vec(), Origin::User, 1).unwrap();
        let before = recorder.agent().clone();

        let mut dropped = recorder.batch();
        dropped
            .command(Command::TurnStarted { turn: TurnId(1) }, 2)
            .unwrap();
        drop(dropped);
        assert_eq!(recorder.agent(), &before, "a dropped batch changes nothing");

        let mut batch = recorder.batch();
        batch
            .command(Command::TurnStarted { turn: TurnId(1) }, 3)
            .unwrap();
        batch.cursor(TurnId(1), 100, 3);
        assert!(matches!(batch.commit(), Err(JournalError::Log(_))));
        assert_eq!(recorder.agent(), &before, "nor does one the disk refused");
        assert_eq!(recorder.spool_offset(TurnId(1)), 0);

        assert!(
            recorder.batch().commit().unwrap().is_empty(),
            "an empty batch writes nothing and succeeds"
        );
    }

    fn start_with_waiting_messages(recorder: &mut Recorder, into: u64, t: &mut i64) -> Vec<u64> {
        let mut next = |recorder: &mut Recorder, command: Command| {
            *t += 10;
            recorder.handle(command, *t).unwrap();
        };
        let taken = recorder.agent().waiting_together();
        for turn in &taken {
            let join = crate::steering::Join {
                into: TurnId(into),
                uuid: format!("together-{}", turn.0),
                recovery: None,
                together: true,
            };
            next(recorder, Command::Join { turn: *turn, join });
            next(recorder, Command::JoinRead { turn: *turn });
        }
        next(recorder, Command::TurnStarted { turn: TurnId(into) });
        for turn in &taken {
            next(recorder, Command::JoinSettled { turn: *turn });
        }
        taken.iter().map(|turn| turn.0).collect()
    }

    fn lost_with_nothing_done(recorder: &mut Recorder, into: u64, t: &mut i64) -> Vec<u64> {
        let taken = start_with_waiting_messages(recorder, into, t);
        *t += 10;
        recorder
            .handle(
                Command::TurnEnded {
                    turn: TurnId(into),
                    outcome: RunOutcome::Interrupted {
                        reason: "the tool ended and nothing said how".into(),
                    },
                },
                *t,
            )
            .unwrap();
        taken
    }

    fn start_give_back_history(recorder: &mut Recorder, t: i64) {
        recorder.accept(b"first".to_vec(), Origin::User, t).unwrap();
        recorder
            .handle(Command::TurnStarted { turn: TurnId(1) }, t)
            .unwrap();
        for words in ["two", "three", "four", "five"] {
            recorder
                .accept(words.as_bytes().to_vec(), Origin::User, t)
                .unwrap();
        }
        recorder
            .handle(
                Command::TurnEnded {
                    turn: TurnId(1),
                    outcome: RunOutcome::Completed,
                },
                t,
            )
            .unwrap();
    }

    /// Issue 927: how often a message was given back is the log's, so a Host started again
    /// counts on from where it was and ends the message with the third turn that did nothing.
    #[test]
    fn the_give_backs_of_a_message_are_counted_across_a_reopen() {
        let engine = MemEngine::new();
        let mut recorder = open(&engine);
        let mut t = 10;
        start_give_back_history(&mut recorder, t);
        let counts = |recorder: &Recorder| -> Vec<(u64, u32)> {
            recorder
                .agent()
                .waiting()
                .map(|queued| (queued.id.0, queued.given_back))
                .collect()
        };
        assert_eq!(
            lost_with_nothing_done(&mut recorder, 2, &mut t),
            vec![3, 4, 5]
        );
        drop(recorder);
        let mut reopened = open(&engine);
        assert_eq!(counts(&reopened), vec![(4, 1), (5, 1)]);
        assert_eq!(lost_with_nothing_done(&mut reopened, 3, &mut t), vec![4, 5]);
        drop(reopened);
        let mut reopened = open(&engine);
        assert_eq!(counts(&reopened), vec![(5, 2)]);
        assert_eq!(
            start_with_waiting_messages(&mut reopened, 4, &mut t),
            vec![5]
        );
        reopened
            .accept(b"sixth".to_vec(), Origin::User, t + 1)
            .unwrap();
        let after = reopened.last_seq();
        reopened
            .handle(
                Command::TurnEnded {
                    turn: TurnId(4),
                    outcome: RunOutcome::Interrupted {
                        reason: "the tool ended and nothing said how".into(),
                    },
                },
                t + 2,
            )
            .unwrap();
        assert!(counts(&reopened).is_empty());
        assert!(matches!(
            reopened.agent().live(),
            Some(Turn::Starting(turn)) if turn.id == TurnId(6)
        ));
        assert_eq!(reopened.agent().last().unwrap().id, TurnId(4));
        assert!(!reopened.agent().deliveries().holds(5));
        // The ordinary queued settlement is replayable by a Host that never kept counts.
        let written = reopened
            .log()
            .read_after(after, Kinds::only(kind::AGENT_EVENT), 10)
            .unwrap();
        let events: Vec<AgentEvent> = written
            .iter()
            .map(|item| serde_json::from_slice(&item.body).unwrap())
            .collect();
        assert!(matches!(
            events.as_slice(),
            [
                AgentEvent::Turn {
                    turn: TurnId(4),
                    change: TurnEvent::Settled {
                        outcome: crate::turn::Outcome::Interrupted { .. },
                        ..
                    },
                },
                AgentEvent::Turn {
                    turn: TurnId(5),
                    change: TurnEvent::Settled {
                        outcome: crate::turn::Outcome::Withdrawn { .. },
                        ..
                    },
                },
                AgentEvent::Turn {
                    turn: TurnId(6),
                    change: TurnEvent::Started { .. },
                },
            ]
        ));
        let before = reopened.agent().clone();
        drop(reopened);
        assert_eq!(open(&engine).agent(), &before);
    }

    #[test]
    fn a_legacy_give_back_journal_replays_a_third_return_and_next_start() {
        let engine = MemEngine::new();
        let mut recorder = open(&engine);
        let mut t = 10;
        start_give_back_history(&mut recorder, t);
        assert_eq!(
            lost_with_nothing_done(&mut recorder, 2, &mut t),
            vec![3, 4, 5]
        );
        assert_eq!(lost_with_nothing_done(&mut recorder, 3, &mut t), vec![4, 5]);
        assert_eq!(
            start_with_waiting_messages(&mut recorder, 4, &mut t),
            vec![5]
        );
        assert_eq!(recorder.agent().gathered(TurnId(4))[0].given_back, 2);
        drop(recorder);

        // The first two settlements need no cap decision and use the old wire shape.
        // Finish the history with what the old Host wrote after the third interruption.
        let mut log = engine
            .open(Path::new("/agents/a"), standard_set("zstd").unwrap())
            .unwrap();
        let at = t + 10;
        let ended = serde_json::json!({
            "agent": "turn", "turn": 4,
            "change": {
                "event": "settled", "at_ms": at,
                "outcome": {"outcome": "interrupted", "reason": "the process is gone"}
            }
        });
        let started = serde_json::json!({
            "agent": "turn", "turn": 5,
            "change": { "event": "started", "at_ms": at }
        });
        log.append(
            &[ended, started].map(|event| {
                NewItem::new(kind::AGENT_EVENT, at, serde_json::to_vec(&event).unwrap())
            }),
        )
        .unwrap();
        drop(log);

        let reopened = open(&engine);
        assert!(matches!(
            reopened.agent().live(),
            Some(Turn::Starting(turn)) if turn.id == TurnId(5)
        ));
    }
}
