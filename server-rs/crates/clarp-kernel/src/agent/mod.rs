//! An agent as the kernel sees it: a mailbox, at most one live turn, and the rules between them.
//!
//! This is the pure core of the actor. [`Agent::decide`] takes a command and says what happens:
//! the events to append to the agent's log and the effects to carry out once they are durable.
//! It changes nothing. [`Agent::apply`] is the only way the state changes, and it is driven by
//! events alone, so the state after a restart (a replay of the log) is the state before it.
//!
//! The rules it holds:
//!
//! 1. An accepted message becomes exactly one turn, and that turn starts at most once.
//! 2. An agent runs one turn at a time. The others wait in the mailbox, oldest first.
//! 3. A Stop ends the live turn and holds the mailbox. Nothing in the mailbox is forgotten: a
//!    resume lets it run again in order. (On 15 Nov 2026 the Python Host kept two of the owner's
//!    messages held after a Stop and a resume, and counted them as work in progress, which
//!    suppressed the agent's own wakes for three hours.)
//! 4. A direct message is the user saying "this, now". It ends the live turn, goes ahead of what
//!    waits its turn, and runs even while the mailbox is held, without lifting the hold. It never
//!    ends a turn that has not started: two direct messages in a row both run, in order.


mod apply;
mod decide;
mod queries;
mod types;

use std::collections::{BTreeMap, BTreeSet, VecDeque};

use crate::compaction::LastCompaction;
use crate::control::Control;
use crate::steering::{FollowUp, Gathered};
use crate::turn::{IllegalTransition, Queued, Settled, StartOutcome, Turn, TurnId};

pub use types::{
    AgentEvent, Command, DRAINED, Decision, Effect, IMPORT, Note, Refusal, Rest, TAKEN_FOR_NOTHING,
    TRANSIT_CHECKPOINT, ToolSelection, TransitAttempt, TransitCheckpoint, preempted_by,
};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Agent {
    latest_turn_start: Option<i64>,
    latest_turn_activity: Option<i64>,
    next_turn: u64,
    mailbox: VecDeque<Queued>,
    joins: BTreeMap<TurnId, FollowUp>,
    /// Message sequences of follow-ups read into an earlier attempt of the live turn that was
    /// parked (e.g. for account recovery or retry), kept until the turn settles so the next
    /// attempt's recovery prompt quotes them too (issue #1003).
    carried_joins: Vec<u64>,
    /// The user's messages each turn took into its own prompt with the message it began for,
    /// in the order they were read, until that turn ends. Unlike the joins, they outlast an
    /// attempt: every attempt of the turn is given all of them again.
    gathered: BTreeMap<TurnId, Vec<Gathered>>,
    /// The turn that holds the agent: starting or running, never anything else.
    live: Option<Turn>,
    /// Who asked the live turn to stop and why, while it has not gone yet.
    stopping: Option<Control>,
    stopping_since_ms: Option<i64>,
    /// Who last repaired the agent, why, and when: while nothing about its state changed since.
    note: Option<Note>,
    paused: bool,
    /// The destination of a move starts no turn until the handoff resumes it.
    import_held: bool,
    /// First turn number after the most recent explicit user Stop.
    user_stop_floor: Option<u64>,
    moved: Option<crate::agent_moves::Mark>,
    stop_generation: u64,
    settled: u64,
    /// How often what waits, or whether it is held, has changed. A message that was said and
    /// starts at once never waited and does not count: this is the number a client orders
    /// queue news by.
    queue_revision: u64,
    /// The turns that went through the queue: each counts once when it joins and once when it
    /// leaves. A turn that had to wait is one, and so is every message that was left for
    /// later, even when nothing is in its way and it leaves in the same breath.
    waited: BTreeSet<TurnId>,
    /// The live turn came through the queue.
    live_from_queue: bool,
    /// Confirmed pre-spawn failures of a queued handoff, rebuilt from its parked events.
    handoff_launch_failures: u32,
    live_takeover: Option<crate::takeover::Start>,
    /// Whether the live turn started with an existing provider session to continue.
    live_resumed_session: bool,
    /// The live turn's tool has begun its work, in any attempt of it: it wrote words of its
    /// answer or used a tool. Such a turn is not given again from nothing.
    live_worked: bool,
    /// The live turn carries the user's word: a front desk's relay of it, or the user's own
    /// message given back. Such a turn is the user's, whoever sent it.
    live_user_word: bool,
    selected_takeover: Option<crate::takeover::Selection>,
    /// The owner's waiting message that took over the live turn (issue 867), and who asked:
    /// sent by hand while that turn ran. When the turn is over it is sent by hand once more,
    /// so that it runs next, ahead of what the cut turn gives back. A Stop after it holds it
    /// with the rest, and ends this.
    taking_over: Option<(TurnId, String)>,
    /// The waiting turns a hold does not hold: they came after it was placed. The next stop
    /// holds them with the rest.
    unheld: BTreeSet<TurnId>,
    /// The user's waiting sends released by Stop, until they start or are read.
    stop_released: BTreeSet<TurnId>,
    /// The last turn that held the agent and ended.
    last: Option<Settled>,
    /// The last turn carried the user's word (`live_user_word` while it ran).
    last_user_word: bool,
    /// The turns put back in the queue unsent (`HeldUnsentForMove`) that carried the user's
    /// word when they were live: they still carry it when they end. The queued flag that
    /// orders them is not raised again, so where they wait and what they may cut is as before.
    /// A turn leaves this set when it ends or is read into another turn.
    held_user_word: BTreeSet<TurnId>,
    interrupted_since_ms: Option<i64>,
    /// The user's compaction whose turn ended and whose outcome is not said yet: how it ended.
    compaction_owed: Option<Settled>,
    /// What the user's last compaction did.
    last_compaction: Option<LastCompaction>,
    /// The tool's own session, as the tool last named it: where the next turn continues.
    backend_session: Option<String>,
    refused_live_binding: bool,
    /// What the agent says it is busy with beyond its turns. Empty: nothing.
    label: String,
    /// When it said so, while it says so.
    label_at: Option<i64>,
    /// What the agent rests in since it last said so, until its next turn starts.
    resting: Option<Rest>,
    /// The agent came from another Host, where it had worked.
    arrived: bool,
    /// The tool the agent had before it changed to the one it has, while it has no session
    /// of the new one: its next turn begins one with the Host's record of the conversation.
    carried_from: Option<String>,
    /// What that turn opens with, where the change said ([`Command::ChangeTool`]).
    carried_opening: Option<String>,
    /// The tool the agent's log last changed it from and to, since it was last started
    /// again: a record elsewhere that still says the first lost the change.
    changed: Option<(String, String, Option<ToolSelection>)>,
    transit_attempt: Option<TransitAttempt>,
    transit_checkpoint: Option<TransitCheckpoint>,
    /// When that change was made: what turns ended before it said was said of the tool it
    /// left (which model answered, how full its conversation was).
    changed_at_ms: Option<i64>,
    /// Where in the agent's own log the event being applied is: a send's revisions are taken
    /// from it. Set by whoever applies events that are in the log (the journal).
    at: u64,
    /// How many times the user stopped the agent: a send admitted before the last of them and
    /// not handed over since is shown stopped.
    user_stop_generation: u64,
    /// The user sends whose delivery can still change.
    deliveries: crate::delivery::Ledger,
}

impl Default for Agent {
    fn default() -> Self {
        Self {
            latest_turn_start: None,
            latest_turn_activity: None,
            next_turn: 1,
            mailbox: VecDeque::new(),
            joins: BTreeMap::new(),
            carried_joins: Vec::new(),
            gathered: BTreeMap::new(),
            live: None,
            stopping: None,
            stopping_since_ms: None,
            note: None,
            paused: false,
            import_held: false,
            user_stop_floor: None,
            moved: None,
            settled: 0,
            queue_revision: 0,
            stop_generation: 0,
            waited: BTreeSet::new(),
            live_from_queue: false,
            handoff_launch_failures: 0,
            live_takeover: None,
            live_resumed_session: false,
            live_worked: false,
            live_user_word: false,
            selected_takeover: None,
            taking_over: None,
            unheld: BTreeSet::new(),
            stop_released: BTreeSet::new(),
            last: None,
            last_user_word: false,
            held_user_word: BTreeSet::new(),
            interrupted_since_ms: None,
            compaction_owed: None,
            last_compaction: None,
            backend_session: None,
            refused_live_binding: false,
            label: String::new(),
            label_at: None,
            resting: None,
            arrived: false,
            carried_from: None,
            carried_opening: None,
            changed: None,
            transit_attempt: None,
            transit_checkpoint: None,
            changed_at_ms: None,
            at: 0,
            user_stop_generation: 0,
            deliveries: crate::delivery::Ledger::default(),
        }
    }
}

impl Agent {
    pub fn new() -> Self {
        Self::default()
    }

    /// Rebuilds an agent from its history, oldest event first.
    pub fn replay<'a>(
        events: impl IntoIterator<Item = &'a AgentEvent>,
    ) -> Result<Self, IllegalTransition> {
        let mut agent = Self::new();
        for event in events {
            agent.apply(event)?;
        }
        Ok(agent)
    }
}

// `StartOutcome` is part of the turn's typed API; the agent reaches the same states through events.
const _: fn(StartOutcome) = |_| {};

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests;
