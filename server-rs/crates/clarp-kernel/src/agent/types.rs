//! Public command, event, effect, refusal, and state-value types for [`super::Agent`].

use serde::{Deserialize, Serialize};

use crate::compaction::LastCompaction;
use crate::control::Control;
use crate::steering::Join;
use crate::turn::{
    Activity, Admission, Origin, Outcome, Queued, RunOutcome, TurnEvent, TurnId, Wait,
};

/// Who let a mailbox go that held nothing any more: the last thing that waited left to run.
pub const DRAINED: &str = "nothing waits";
/// The actor recorded on the mailbox hold in an agent import.
pub const IMPORT: &str = "move";

/// How many turns in a row may take a message of the user's into their prompt and end without
/// their tool having done anything for it ([`gives_back`]): the last of them ends it rather than
/// give it back once more.
pub const TAKEN_FOR_NOTHING: u32 = 3;

/// Who stopped a turn that a direct message replaced.
pub fn preempted_by(turn: TurnId) -> String {
    format!("message of turn {}", turn.0)
}

/// Whether a turn's Stop came from a newer message that took its place ([`preempted_by`]).
pub(super) fn preempted(by: &str) -> bool {
    by.starts_with("message of turn ")
}

/// Whether a turn that ended so gives back the user's messages it took into its prompt, when
/// its tool had done nothing for them yet (no words of an answer, no tool: what a retry asks
/// of a turn, `nothing_done`): the user did not give up on them. A turn that had begun its work
/// ends them with it, whoever stopped it, so that nothing it did (a send, a commit) is done twice. Anyone's Stop but the
/// user's own, a newer message that took the turn's place, and a process lost under it
/// (Maximus's ruling of 23 Nov 2026: nothing the user wrote ends unanswered because someone
/// else stopped the turn). The user's own Stop ends them with the turn, as it ends a message
/// steered into it.
pub(super) fn gives_back(outcome: &Outcome) -> bool {
    match outcome {
        Outcome::Interrupted { .. } => true,
        Outcome::Stopped { by, .. } => {
            preempted(by) || outcome.stopped_by().is_some_and(|by| !by.is_the_users())
        }
        _ => false,
    }
}

/// Whether a waiting message may be read into the live turn: the user's own words, said to
/// the agent, or a front desk's relay of them.
pub(super) fn joins_live(waiting: &Queued) -> bool {
    match waiting.admission {
        Admission::Queue => waiting.origin.is_user_send(),
        Admission::Later => waiting.user_word && matches!(waiting.origin, Origin::Agent { .. }),
        _ => false,
    }
}

/// What can be asked of an agent, by a client or by the shim that runs its turn.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Command {
    /// Set or clear the durable fence on new work.
    SetMoved {
        to: Option<crate::agent_moves::Target>,
    },
    /// The actor knows this live slot never reached the tool.
    HoldUnsentForMove {
        turn: TurnId,
    },
    /// A continuation that may have reached the tool cannot be replayed here.
    InterruptMovedRetry {
        turn: TurnId,
    },
    /// A message was written to the log at `message_seq` and wants a turn.
    Accept {
        message_seq: u64,
        origin: Origin,
        admission: Admission,
        /// Another agent addresses this one: its id ("" for a peer Host's agent). `None`: the
        /// user's ([`TurnEvent::Accepted`]).
        coordination: Option<String>,
        /// The Host verified a designated front desk or a card answered by its user.
        user_word: bool,
    },
    /// Reserve a queued message for input to the live turn.
    Join {
        turn: TurnId,
        join: Join,
    },
    /// The live process echoed this follow-up.
    JoinRead {
        turn: TurnId,
    },
    /// An answer settled this follow-up, or the process ended after reading it.
    JoinSettled {
        turn: TurnId,
    },
    /// Take a waiting message back.
    Withdraw {
        turn: TurnId,
        by: String,
    },
    /// Let one waiting message run now, whatever holds the mailbox: its user sends it by
    /// hand. Only when no turn runs.
    SendNow {
        turn: TurnId,
        by: String,
    },
    /// The owner's waiting message takes over (issue 867): the live turn ends as stopped for
    /// it, as for a newer message of the owner's said direct (`owner_preempts`), and it runs
    /// the moment that turn is over, ahead of everything, held by nothing. Nothing is paused.
    /// Only while a turn runs: with none, the message is sent as any other.
    TakeOver {
        turn: TurnId,
        by: String,
    },
    /// The words of a waiting message were written anew, at `message_seq`: its turn answers
    /// those. It keeps its place among what waits.
    Reword {
        turn: TurnId,
        message_seq: u64,
    },
    /// End the live turn and hold the mailbox: who asks it, and why.
    Stop {
        by: Control,
    },
    /// A non-deferred Stop that lets the user's already waiting messages run.
    StopAndStartWaiting {
        by: Control,
    },
    /// Someone looked for a turn of the agent that nothing runs, and gives it back: nothing is
    /// ended and nothing is held or let go. What is kept is a note of who and why, on the state.
    Repair {
        by: Control,
    },
    /// Let the mailbox run again.
    Resume {
        by: String,
    },
    /// Run the first eligible message after releasing a transient launch fence.
    RunWaiting,
    ExpectTransitCheckpoint {
        checkpoint: TransitCheckpoint,
        recorded_work: bool,
    },
    ParkTransitCheckpoint {
        checkpoint: TransitCheckpoint,
    },
    HoldUnsentForTransit {
        turn: TurnId,
    },
    /// The agent says, in a few words, what it is busy with beyond its turns: work it left
    /// running. An empty label takes that back.
    Label {
        text: String,
    },
    /// A label that outlived its time is taken back, if it is still the one that was set at
    /// `set_at_ms`: one set again since stands.
    RetireLabel {
        set_at_ms: i64,
    },
    /// The shim: the tool process is up.
    TurnStarted {
        turn: TurnId,
    },
    /// The shim: the tool process could not be started.
    StartFailed {
        turn: TurnId,
        reason: String,
    },
    /// The shim: the tool named its own session.
    TurnBound {
        turn: TurnId,
        backend_session: String,
    },
    /// The shim: the tool is doing something else now.
    TurnMoved {
        turn: TurnId,
        activity: Activity,
    },
    /// The shim: the tool process is gone, and this is how it went.
    TurnEnded {
        turn: TurnId,
        outcome: RunOutcome,
    },
    /// Record who is about to ask a shim to hold, before it can send SIGSTOP.
    OfferTakeover {
        from: TurnId,
        into: TurnId,
        attempt: u32,
    },
    /// Reserve the next user's turn before asking the shim whether its hold can be consumed.
    SelectTakeover {
        selected: crate::takeover::Selection,
    },
    /// The held tool was not killed for takeover. Leave the next message in the queue.
    ClearTakeover {
        from: TurnId,
    },
    /// The shim durably marked the selected attempt and ended its tool.
    FinishTakeover {
        from: TurnId,
    },
    /// The tool process is gone on a failure that does not end the turn: it waits for its
    /// next attempt. `kind` and `reason` are the failure, read and in the tool's words.
    TurnParked {
        turn: TurnId,
        wait: Wait,
        kind: String,
        reason: String,
    },
    /// The wait is over: start the turn's next attempt.
    TurnRetried {
        turn: TurnId,
    },
    /// The turn waited for the network, which was gone, and it is back: start its next
    /// attempt. That attempt is no try against a bad line.
    NetworkBack {
        turn: TurnId,
    },
    /// The wait did not end well: the turn ends on the failure it waited on.
    WaitOver {
        turn: TurnId,
    },
    /// The turn waited for the network, and it did not come back in time: the turn ends on
    /// the failure it waited on, and says that the network was gone.
    NetworkGone {
        turn: TurnId,
    },
    /// The agent comes from another Host, with the tool's session it had there.
    Adopt {
        from: String,
        backend_session: Option<String>,
    },
    /// The agent begins with a session its tool kept on this machine: its first turn
    /// continues it. Only before its first turn.
    TakeUp {
        backend_session: String,
    },
    /// The agent goes on with another tool, `backend`, after `from`. Its conversation was
    /// written as a session of that tool, which its next turn continues; or, where none was
    /// (`None`), its next turn begins one that opens with the Host's record of it. Only
    /// while no turn runs and any waiting messages are fenced by Transit.
    ChangeTool {
        from: String,
        backend: String,
        selection: Option<ToolSelection>,
        backend_session: Option<String>,
        /// Where there is no session: what its next turn opens with, the record of the
        /// conversation as it was carried. `None`: the record is read when the turn begins.
        opening: Option<String>,
    },
    /// The agent is started again: its next turn begins a conversation with its tool
    /// instead of continuing the one it has. Only when no turn runs: a turn that runs is
    /// stopped first.
    StartAgain,
    /// What the user's compaction did, said once its turn has ended (`compaction`): only for
    /// that turn, and only once.
    RecordCompaction {
        turn: TurnId,
        said: LastCompaction,
    },
}

/// Launch settings recorded with the backend switch for restart recovery.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct ToolSelection {
    pub model: String,
    pub effort: String,
}

/// Associates a shim checkpoint with the exact source attempt and its held spool offset.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct TransitCheckpoint {
    pub turn: TurnId,
    pub attempt: u32,
    pub fence: u64,
}

pub const TRANSIT_CHECKPOINT: &str = "transit_checkpoint";

/// The first attempt to run on the target backend after a committed handoff.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TransitAttempt {
    pub(super) turn: TurnId,
    pub(super) attempt: u32,
}

/// What happened to an agent. These, in order, are its history.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "agent", rename_all = "kebab-case")]
pub enum AgentEvent {
    MoveMarked {
        mark: Option<crate::agent_moves::Mark>,
    },
    TransitCheckpointExpected {
        checkpoint: TransitCheckpoint,
    },
    HeldUnsentForMove {
        turn: TurnId,
    },
    Turn {
        turn: TurnId,
        change: TurnEvent,
    },
    TakeoverOffered {
        from: TurnId,
        into: TurnId,
        attempt: u32,
    },
    TakeoverSelected {
        selected: crate::takeover::Selection,
    },
    TakeoverCleared {
        from: TurnId,
    },
    Joined {
        turn: TurnId,
        join: Join,
    },
    JoinRead {
        turn: TurnId,
        at_ms: i64,
    },
    JoinSettled {
        turn: TurnId,
    },
    /// Someone asked the live turn to stop. It settles when the tool process is gone. Whether
    /// the Host knew who asked, and why, are absent from a log written before they were kept.
    StopRequested {
        turn: TurnId,
        by: String,
        #[serde(default, skip_serializing_if = "is_false")]
        verified: bool,
        #[serde(default, skip_serializing_if = "String::is_empty")]
        reason: String,
        at_ms: i64,
    },
    /// Someone repaired the agent: a note of who and why, kept on its state until the state
    /// changes. `released`: the turn that was given back, none on this Host.
    Repaired {
        by: String,
        verified: bool,
        reason: String,
        released: String,
        at_ms: i64,
    },
    /// The agent was stopped, or its mailbox held: who did it, whether the Host knew it was
    /// they, and why (`Control`), written only where they say something, as `StopRequested`.
    /// The Stop of an idle agent leaves no other line, so this is where a reader asks whose
    /// Stop it was (`Control::is_the_users`).
    Paused {
        by: String,
        #[serde(default, skip_serializing_if = "is_false")]
        verified: bool,
        #[serde(default, skip_serializing_if = "String::is_empty")]
        reason: String,
        at_ms: i64,
    },
    /// A Stop lets these waiting turns run while the rest of the mailbox stays paused.
    StopReleasedWaiting {
        turns: Vec<TurnId>,
    },
    Resumed {
        by: String,
        at_ms: i64,
    },
    /// A waiting turn was selected to run next, by hand or by the Host's owner priority rule.
    SentNow {
        turn: TurnId,
        by: String,
        at_ms: i64,
    },
    /// The words of a waiting turn's message were written anew, at `message_seq`.
    Reworded {
        turn: TurnId,
        message_seq: u64,
        at_ms: i64,
    },
    /// The agent's own label for what it is busy with beyond its turns. Empty: none any more.
    Labelled {
        text: String,
        at_ms: i64,
    },
    /// The agent was taken over from another Host. Its next turn continues the tool's session
    /// it had there.
    Adopted {
        from: String,
        backend_session: Option<String>,
        at_ms: i64,
    },
    /// The agent began with a session its tool kept on this machine. Its first turn
    /// continues that session. It has worked nowhere yet: it is as new as an agent that
    /// begins with nothing.
    TookUp {
        backend_session: String,
        at_ms: i64,
    },
    /// The agent was started again. The tool's session it had is no longer continued, and
    /// its conversation, as it is read, begins anew after this.
    StartedAgain {
        at_ms: i64,
    },
    /// The agent goes on with another tool ([`Command::ChangeTool`]). Its conversation, as
    /// it is read, goes on: only the tool's session is another.
    ChangedTool {
        from: String,
        backend: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        selection: Option<ToolSelection>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        resume: Option<TransitAttempt>,
        backend_session: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        opening: Option<String>,
        at_ms: i64,
    },
    /// What the user's compaction did, the turn it ran as having ended: what the agent's row
    /// says of its last compaction (`last_compaction`) until the next one.
    Compacted {
        turn: TurnId,
        said: LastCompaction,
    },
}

/// What the actor must do after the events are in the log.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Effect {
    StartTurn {
        turn: TurnId,
        message_seq: u64,
    },
    /// Start the tool again for a turn that has run before: its attempt number `attempt`.
    RetryTurn {
        turn: TurnId,
        message_seq: u64,
        attempt: u32,
    },
    StopTurn {
        turn: TurnId,
    },
}

/// The answer to a command: what to record, then what to do.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Decision {
    pub events: Vec<AgentEvent>,
    pub effects: Vec<Effect>,
}

/// Why a command changes nothing.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Refusal {
    Moved(crate::agent_moves::Mark),
    AlreadyMoved(crate::agent_moves::Mark),
    UnsentNotProven(TurnId),
    /// The turn is not waiting in the mailbox, so it cannot be withdrawn.
    NotWaiting(TurnId),
    /// A signal about a turn that is not the live one: late, or from a shim we no longer follow.
    NotLive(TurnId),
    /// The turn does not wait between two attempts.
    NotParked(TurnId),
    /// The turn waits between two attempts, but not for the network.
    NotOffline(TurnId),
    /// A resume for an agent that is not held.
    NotPaused,
    /// A turn of the agent runs: nothing that waits is sent by hand past it.
    AtWork,
    /// An agent that has run a turn here is not one that just arrived.
    AlreadyAtWork,
    /// The turn is not a compaction that ended and whose outcome is still owed.
    NoCompactionOwed(TurnId),
    /// The live turn or its next waiting user message changed during takeover.
    TakeoverStale,
    /// Messages wait for the agent: what changes under them would answer them otherwise.
    Waiting,
    /// Only a message of the owner's own (the user's, or the Oracle's for the user) takes over
    /// the live turn.
    NotTheOwners(TurnId),
    /// The live turn is not one a waiting message may cut: a native goal's own turn (a Stop
    /// pauses its goal first), or the tool's compaction or its summary for a move.
    Uncuttable,
    /// No turn runs: there is nothing to take over.
    NoTurn,
}

impl std::fmt::Display for Refusal {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Moved(_) => f.write_str(crate::agent_moves::MOVED),
            Self::AlreadyMoved(_) => f.write_str("already_moved"),
            Self::UnsentNotProven(turn) => {
                write!(f, "turn {} may already have reached the tool", turn.0)
            }
            Self::NotWaiting(turn) => write!(f, "turn {} is not waiting", turn.0),
            Self::NotLive(turn) => write!(f, "turn {} is not the live turn", turn.0),
            Self::NotParked(turn) => write!(f, "turn {} does not wait for an attempt", turn.0),
            Self::NotOffline(turn) => write!(f, "turn {} does not wait for the network", turn.0),
            Self::NotPaused => write!(f, "the agent is not paused"),
            Self::AtWork => write!(f, "a turn of the agent runs"),
            Self::AlreadyAtWork => write!(f, "the agent has already worked on this Host"),
            Self::NoCompactionOwed(turn) => {
                write!(f, "turn {} is no compaction whose outcome is owed", turn.0)
            }
            Self::TakeoverStale => write!(f, "the selected turn can no longer be taken over"),
            Self::Waiting => write!(f, "messages wait for the agent"),
            Self::NotTheOwners(turn) => write!(f, "turn {} is not the owner's message", turn.0),
            Self::Uncuttable => write!(f, "the live turn cannot be cut by a waiting message"),
            Self::NoTurn => write!(f, "no turn runs"),
        }
    }
}

impl std::error::Error for Refusal {}

/// What a repair left on the agent's state: who repaired it and why, the turn it gave back (none
/// on this Host), and when.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Note {
    pub by: Control,
    pub released: String,
    pub at_ms: i64,
}

#[allow(clippy::trivially_copy_pass_by_ref)]
fn is_false(value: &bool) -> bool {
    !*value
}

/// What an agent that runs no turn rests in, when it has said so itself.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum Rest {
    /// Work it left running goes on in the background.
    Background,
    /// It took its label back: nothing goes on.
    Idle,
}
