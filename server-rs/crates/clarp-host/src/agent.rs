//! One agent's thread: the actor, a mailbox in front of it, and the doing of what it decides.
//!
//! The thread is the only thing that touches the actor, so the actor needs no lock, and
//! everything an agent does costs that agent's time and nobody else's. It blocks on its own log
//! and its own files, which is why it is a thread and not a task of the server's runtime.
//!
//! When the actor reports that its log or files failed, the thread drops it and opens it again
//! from the log: the same path as after a restart, and the only way back to a known state.

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::future::Future;
use std::path::PathBuf;
use std::sync::atomic::{AtomicI64, AtomicUsize, Ordering};
use std::sync::mpsc::{self, RecvTimeoutError};
use std::sync::{Arc, Condvar, Mutex, PoisonError};
use std::time::{Duration, Instant};

use clarp_actor::conversation::{Page, Versioned, Which};
use clarp_actor::{
    Action, Actor, ActorError, ByHand, Changed, ImportedRow, JoinedRead, Kept, Outputs, Profile,
    QueueState, Sent, ShimOrder, Status, Steered, TakenOver, TurnFate, Waiting,
};
use clarp_backend::Backend;
use clarp_kernel::artifacts::decisions as requests;
use clarp_kernel::artifacts::reports;
use clarp_kernel::artifacts::{Artifact, Ctx, Maker, Refused, Shelf};
use clarp_kernel::control::Control;
use clarp_kernel::conversation::{Entry, Message, TurnEnd};
use clarp_kernel::goals::{Change as GoalChange, GoalBook, Looked, Owner, Seen, TurnSeen, World};
use clarp_kernel::jobs::{Job, JobChange, JobCommand, JobRecord, JobRefusal, Worker as JobWorker};
use clarp_kernel::journal::Reworded;
use clarp_kernel::media::Asset;
use clarp_kernel::oracle::attention;
use clarp_kernel::spoken::{Line as SpokenLine, Said, SpeechBook};
use clarp_kernel::turn::{Activity, Admission, Origin, Outcome, Settled, TurnId};
use clarp_kernel::turn_identity::Standing;
use clarp_ports::blobs::Blobs;
use clarp_ports::clock::Clock;
use clarp_ports::codec::CodecSet;
use clarp_ports::log::LogEngine;
use serde_json::{Value, json};
use tokio::sync::{oneshot, watch};

use crate::audio::Receipts;
use crate::fleet::{AgentRecord, non_empty};
use crate::goaltool;
use crate::hub::Hub;
use crate::ids;
use crate::launcher::{self, Launcher, Told};
use crate::library::{self, Books, Done, Want};
use crate::pusher::{Pusher, TurnDone};
use crate::revisions::Revisions;
use crate::tools::ToolAnswer;
use crate::voice::Speaks;
use crate::{process, wire};

/// The least time between two "the conversation changed" events for one agent. A reply that
/// grows is told a few times a second, and once more when it stops growing.
const TRANSCRIPT_EVERY: Duration = Duration::from_millis(250);

/// A job nobody is named for is remarked on after this long without a sign of life, and
/// given up after twice as long: the Python Host's `job_stale_after_minutes` and its grace.
const JOB_STALE_AFTER_MS: i64 = 15 * 60_000;
const JOB_LOST_AFTER_MS: i64 = 30 * 60_000;
/// How long a job that has ended is still shown.
pub const JOB_SHOWN_FOR_MS: i64 = 24 * 60 * 60_000;
/// The wall clock went this much further than the time that passed here: the machine slept.
const CLOCK_JUMP_MS: i64 = 5_000;

/// What an agent's view says before its thread has opened it for the first time.
pub const OPENING: &str = "the agent is being opened";

const REOPEN_FIRST: Duration = Duration::from_millis(200);
const REOPEN_MOST: Duration = Duration::from_secs(30);

/// The agent could not answer: its log or its files are failing, or it is closed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Unavailable(pub String, pub Option<clarp_kernel::agent::Refusal>);

impl Unavailable {
    pub fn new(why: String) -> Self {
        Self(why, None)
    }

    /// A terminal asked for while a turn of the agent runs (issue #770).
    pub fn turn_runs() -> Self {
        Self(
            crate::terminal::TURN_RUNS.to_string(),
            Some(clarp_kernel::agent::Refusal::AtWork),
        )
    }

    fn move_refusal(why: clarp_kernel::agent::Refusal) -> Self {
        Self(why.to_string(), Some(why))
    }
}

pub type Answer<T> = oneshot::Sender<Result<T, Unavailable>>;

/// The terminal owns this permit from actor admission until the socket closes. If the
/// upgrade is cancelled, dropping the permit still releases the actor's reservation.
pub struct TerminalLease(mpsc::Sender<Ask>);

impl Drop for TerminalLease {
    fn drop(&mut self) {
        let _ = self.0.send(Ask::Terminal { open: false });
    }
}

/// How a freshly rotated session is seeded after `log.db` is cleared and reopened.
#[derive(Debug, Clone)]
pub enum SessionSeed {
    /// Brand-new empty conversation.
    Fresh,
    /// New session seeded with compacted context and a visible handoff notice row.
    Compacted {
        opening: String,
        notice: Option<ImportedRow>,
    },
    /// Restored archived session rows, with optional native `backend_session` or carried opening.
    Restored {
        rows: Vec<ImportedRow>,
        backend_session: Option<String>,
        opening: Option<String>,
    },
}

/// Why a session rotation was refused without changing anything.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RotateRefused {
    Busy,
}

/// The state of the contact's newly rotated live session.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RotatedSession {
    pub conversation_id: String,
    pub head_revision: u64,
    pub backend_session: Option<String>,
}

/// What a Stop did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Stopped {
    /// How many turns were told to end.
    pub told: u32,
    /// How many goals that were being worked are paused now.
    pub goals_paused: usize,
    /// Whether the agent's queue is held as the Stop left it, read in the same step. A Stop
    /// of the conversation fork's turn leaves the agent's own turn and its queue as they were.
    pub paused: bool,
    /// The messages that still wait, as the apps list them, read in the same step.
    pub waiting: usize,
}

/// Caller identity established by the Host before the goal command reaches its owner.
#[derive(Clone, Debug, Default)]
pub enum GoalCaller {
    #[default]
    Default,
    Verified(String),
    Peer(String, bool),
    System,
}

/// A line that was said to its end, together with its engine and voice.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Spoke {
    pub bytes: u64,
    pub provider: String,
    pub voice: String,
}

pub(crate) struct ClaimedLine {
    pub line: SpokenLine,
    pub owner_reply: bool,
}

/// What an agent's thread is asked.
pub enum DelegationCommand {
    Inspect(Option<String>),
    Baseline(usize),
    Applied(String, i64),
    ListenerRead(
        String,
        String,
        i64,
        Option<clarp_actor::bookkeeping::ActivityVersion>,
    ),
    ListenerWrite(
        String,
        String,
        i64,
        clarp_actor::bookkeeping::ListenerUpdate,
    ),
    #[cfg(test)]
    Receipt {
        id: String,
        caller: String,
    },
    Change(clarp_actor::delegation::Transition),
}

#[derive(Debug)]
pub struct DelegationState {
    pub activity: Option<clarp_kernel::goals::listener::Activity>,
    pub version: Option<clarp_actor::bookkeeping::ActivityVersion>,
    pub active: Option<clarp_actor::delegation::Binding>,
    pub prior: Option<(clarp_actor::delegation::Transition, i64)>,
    pub accepted: bool,
    pub baseline: i64,
    pub applied: Option<clarp_actor::bookkeeping::Applied>,
}

mod claude_lane;
mod muse_lane;
mod native_goal;
mod opencode_lane;
mod while_busy;

use clarp_kernel::while_busy::{Done as BusyDone, WhileBusy};
pub use while_busy::{Busy, Plan};

enum Ask {
    /// What the launch of a Claude lane's turn asks of the agent's thread.
    ClaudeLane(claude_lane::Ask),
    /// A Codex chat turn found no lane place free and reached no lane: it runs in a process of
    /// its own (issue 786).
    CodexLaneFull(Box<ShimOrder>),
    NativeGoal {
        action: clarp_shim::codex_lane::GoalAction,
        objective: String,
        answer: native_goal::GoalAnswer,
    },
    NativeGoalReply {
        result: Result<clarp_shim::codex_lane::Snapshot, String>,
        answer: Option<native_goal::GoalAnswer>,
    },
    NativeGoalSeen(clarp_shim::codex_lane::Snapshot),
    NativeGoalWatchLost,
    NativeGoalReconciled(Result<clarp_shim::codex_lane::Snapshot, String>),
    NativeGoalRetired {
        thread: String,
        released: bool,
    },
    /// The Muse lane did not take this attempt, and nothing of it reached Muse: it runs on exec.
    MuseMissed(Box<ShimOrder>),
    /// An exec turn of a Muse agent is gone: the lane may take the session.
    MuseTake,
    /// The Muse lane's take of the session answered.
    MuseTaken,
    /// The OpenCode lane refused an attempt before anything reached OpenCode: it runs on its
    /// own server.
    OpenCodeOwnServer(Box<ShimOrder>),
    SetMove {
        to: Option<clarp_kernel::agent_moves::Target>,
        answer: Answer<clarp_kernel::agent_moves::Receipt>,
    },
    LaunchPermit {
        turn: TurnId,
        attempt: u32,
        answer: mpsc::SyncSender<bool>,
    },
    RefreshTelling,
    Bookkeeping {
        cmd: crate::bookkeeping::Command,
        answer: Answer<ToolAnswer>,
    },
    Delegation {
        command: DelegationCommand,
        answer: mpsc::Sender<Result<DelegationState, Unavailable>>,
    },
    VisitProvider(String),
    ExpireProviderLinks(String),
    HistoricalRead {
        source: Box<crate::helper_source::HelperSource>,
        visit: Option<clarp_kernel::provider_tasks::Visit>,
        generation: u64,
    },
    HelperRead {
        source: Box<crate::helper_source::HelperSource>,
        session: String,
        cwd: String,
        generation: u64,
        provider: Option<clarp_kernel::provider_tasks::Visit>,
        more_helpers: bool,
        changed: bool,
    },
    Send {
        reservation: Option<Value>,
        message: Message,
        admission: Admission,
        /// Whether it is another agent's, and whether its caller named its trace.
        marks: clarp_actor::Marks,
        /// What the owner's send does while the agent works (feature `send_while_busy`).
        while_busy: Busy,
        answer: Answer<Result<Sent, clarp_actor::TraceTaken>>,
    },
    /// A note the agent leaves for its user from its running turn: what became of it, and the
    /// user's notification of it when one was made (`Err`: why nobody was told).
    LeaveNote {
        turn: u64,
        id: String,
        text: String,
        answer: Answer<(clarp_actor::Noted, Option<Result<Value, String>>)>,
    },
    Stop {
        by: Control,
        start_waiting: bool,
        /// A turn of the agent's conversation fork that runs is stopped instead, alone.
        fork_first: bool,
        answer: Answer<Stopped>,
    },
    /// A turn nothing runs is looked for and given back, and a note of who and why is kept.
    Repair {
        by: Control,
        answer: Answer<()>,
    },
    /// Answers whether the mailbox was held, and where the queue stands after.
    Resume {
        by: String,
        answer: Answer<(bool, QueueState)>,
    },
    /// Starts the agent again: its next turn begins a conversation with its tool, and its
    /// conversation begins anew. Answers whether it was: not while a turn of it runs.
    StartAgain {
        answer: Answer<bool>,
    },
    /// Rotates the agent's live `log.db` to a brand-new `conversation_id`, retiring any kept
    /// backend lane, preserving durable contact books (goals, artifacts, media), and seeding
    /// fresh, compacted, or restored session state atomically on the agent's thread.
    RotateSession {
        conversation_id: String,
        seed: SessionSeed,
        answer: Answer<Result<RotatedSession, RotateRefused>>,
    },
    /// What waits, in the order it will run.
    Queue {
        answer: Answer<(Vec<Waiting>, QueueState)>,
    },
    Experience {
        since: i64,
        now: i64,
        answer: Answer<crate::experience_watch::AgentFacts>,
    },
    /// What became of the turn that answers a message, by the message's id.
    OpeningRow {
        id: String,
        answer: Answer<Value>,
    },
    Fate {
        message_id: String,
        answer: Answer<TurnFate>,
    },
    UnrunRequest {
        message_id: String,
        requester: String,
        answer: Answer<Option<String>>,
    },
    /// Where one of the agent's turns stands, by its number.
    Standing {
        turn: u64,
        answer: Answer<Standing>,
    },
    /// The trace of one of the agent's turns, when it is the running one now.
    RunningTrace {
        turn: u64,
        answer: Answer<Option<String>>,
    },
    /// Everything that is shown of the agent's turn as it runs: what `GET /live` answers.
    Shown {
        answer: Answer<Value>,
    },
    /// What was said in the conversation, up to `most` signs of its end and one more thing
    /// ([`clarp_actor::Actor::said_so_far`]).
    SaidSoFar {
        most: usize,
        answer: Answer<Vec<clarp_backend::transit::Said>>,
    },
    TransitHold {
        held: bool,
        answer: Answer<()>,
    },
    /// Go on with another tool, carrying the conversation ([`crate::agent_transit`]).
    ChangeTool {
        change: crate::agent_transit::Change,
        answer: Answer<Result<crate::agent_transit::Changed, crate::agent_transit::Refused>>,
    },
    /// Take over the conversation the agent had on another Host. Answers how many rows came,
    /// or why it cannot be done.
    Import {
        from: String,
        backend_session: Option<String>,
        rows: Vec<ImportedRow>,
        answer: Answer<Result<usize, String>>,
    },
    /// Begin with a session the agent's tool kept on this machine. Answers how many rows
    /// came, or why it cannot be done.
    TakeUp {
        helpers: Option<Box<crate::helper_source::HelperSource>>,
        session: String,
        rows: Vec<ImportedRow>,
        answer: Answer<Result<usize, String>>,
    },
    Withdraw {
        turn: TurnId,
        by: String,
        answer: Answer<(bool, QueueState)>,
    },
    /// Send one waiting message now, past whatever holds the mailbox.
    SendNow {
        turn: TurnId,
        by: String,
        /// Whether it is answered aloud, where the app says it now.
        speak: Option<bool>,
        answer: Answer<ByHand>,
    },
    /// The owner's waiting message is read into the running turn now (issue 867).
    Steer {
        turn: TurnId,
        answer: Answer<Steered>,
    },
    /// The owner's waiting message takes over the running turn (issue 867).
    TakeOver {
        turn: TurnId,
        by: String,
        answer: Answer<TakenOver>,
    },
    /// Change the words of a message that waits outside the conversation.
    Reword {
        turn: TurnId,
        text: String,
        /// Whether it is answered aloud, where the app says it now.
        speak: Option<bool>,
        answer: Answer<Reworded>,
    },
    /// The Host says something quiet in the conversation, once under its id.
    Note {
        id: String,
        text: String,
        answer: Answer<bool>,
    },
    KeeperEvents {
        plan: String,
        after: i64,
        answer: Answer<(i64, Vec<clarp_kernel::goals::ledger::Event>, bool)>,
    },
    GoalEvents {
        plan: String,
        after: i64,
        limit: usize,
        answer: Answer<(Vec<clarp_kernel::goals::ledger::Event>, bool)>,
    },
    /// Lazy read-only hydration of full goals/documents for a dormant agent whose `View` holds a
    /// slimmed `GoalBook`.
    GoalList {
        now_ms: i64,
        answer: Answer<Value>,
    },
    GoalShowForClient {
        now_ms: i64,
        answer: Answer<Value>,
    },
    GoalGet {
        plan_id: String,
        now_ms: i64,
        answer: Answer<Option<Value>>,
    },
    GoalReadDocument {
        plan_id: String,
        name: String,
        revision: Option<i64>,
        answer: Answer<Result<Value, String>>,
    },
    Tail {
        limit: usize,
        which: Which,
        answer: Answer<Page>,
    },
    After {
        revision: u64,
        limit: usize,
        which: Which,
        answer: Answer<Page>,
    },
    Before {
        id: String,
        limit: usize,
        which: Which,
        answer: Answer<Option<Page>>,
    },
    /// The agent's own label for what it is busy with beyond its turns. Empty takes it back.
    Label {
        text: String,
        answer: Answer<()>,
    },
    /// A label that outlived its time is taken back, if it is still the one set then.
    RetireLabel {
        set_at_ms: i64,
        answer: Answer<bool>,
    },
    /// Something asked of one of the agent's background jobs. The inner error is a command
    /// that makes no sense.
    Job {
        command: JobCommand,
        origin: Option<clarp_kernel::provider_tasks::RegistrationOrigin>,
        answer: Answer<Result<JobChange, JobRefusal>>,
    },
    /// The agent's goal tool was called about this agent's goals. Answers what it prints.
    Goal {
        ask: goaltool::Ask,
        caller: GoalCaller,
        answer: Answer<ToolAnswer>,
    },
    /// Something is asked of the agent's artifacts: one is made or changed, a request to
    /// the user is asked, answered, discarded or taken back.
    Artifact {
        want: Box<Want>,
        answer: Answer<Result<Done, Refused>>,
    },
    /// What the agent made and asked on the Host it comes from: each artifact as that Host
    /// showed it, a report with the versions it had. Answers how many there are now, or
    /// why one cannot be taken.
    TakeLibrary {
        artifacts: Vec<(Value, Vec<Value>)>,
        answer: Answer<Result<usize, String>>,
    },
    /// Holds the mailbox during a move or relaunch and stops a live turn.
    Hold {
        by: Control,
        answer: Answer<()>,
    },
    /// The plans the agent had on the Host it comes from, each as that Host showed it, with
    /// the documents of its goal. Answers how many there are now, or why one cannot be taken.
    TakePlans {
        source: String,
        plans: Vec<crate::edge::MovedPlan>,
        answer: Answer<Result<usize, String>>,
    },
    /// The agent published a file: its bytes are kept, and this is what is to be written
    /// of it.
    Publish {
        assets: Vec<Asset>,
        answer: Answer<()>,
    },
    /// The newest changes of a job, oldest first.
    JobRecord {
        id: String,
        answer: Answer<Option<Job>>,
    },
    JobTimeline {
        id: String,
        limit: usize,
        answer: Answer<Vec<JobRecord>>,
    },
    /// One thing of the conversation, by its id, as it is now.
    Row {
        id: String,
        answer: Answer<Option<Versioned>>,
    },
    /// The delivery fields of a `GET /log` answer, for the rows of its page.
    Delivery {
        turns: Vec<Value>,
        query: clarp_kernel::delivery::Query,
        scope: clarp_kernel::delivery::Scope,
        answer: Answer<(Vec<Value>, serde_json::Map<String, Value>)>,
    },
    /// The revision the conversation had at a time.
    RevisionAt {
        ts_ms: i64,
        answer: Answer<u64>,
    },
    /// The one that speaks takes the agent's next line. `None`: nothing of this agent's is
    /// to be said now.
    ClaimLine {
        answer: Answer<Option<ClaimedLine>>,
    },
    /// The line that was taken has a clip: its number and its file, the engine and the
    /// voice that are asked first, and the event the clip was announced with. Answers
    /// whether it was still that one's line.
    LineBegun {
        id: String,
        clip: (u64, String),
        asked: (String, String),
        event_id: Option<u64>,
        answer: Answer<bool>,
    },
    /// The one that took a line is done with it: the clip it made of it, when it made
    /// one, and how it ended. Answers whether it was still that one's line.
    LineEnded {
        id: String,
        clip: Option<u64>,
        outcome: Result<Spoke, String>,
        answer: Answer<bool>,
    },
    /// A clip that was held back is announced with this event. Answers whether the agent
    /// has that clip.
    LineAnnounced {
        clip: u64,
        event_id: u64,
        /// To be played whichever agent is open.
        across: bool,
        answer: Answer<bool>,
    },
    /// The desk has kept a receipt. Copy its latest playback state when speech drains.
    MirrorPlayback(Arc<Receipts>),
    /// From a turn's thread: the live turn's spool may have grown.
    TakeoverHeld {
        offer: clarp_actor::takeover::Offer,
        held: clarp_shim::Held,
    },
    TransitCheckpointHeld {
        offer: clarp_actor::takeover::TransitOffer,
        held: clarp_shim::Held,
    },
    SpoolChanged,
    /// From a turn's thread: nothing answers at the shim of this attempt of the turn any more.
    ShimGone {
        turn: TurnId,
        attempt: u32,
    },
    /// From a turn's thread: no shim could be started for this attempt of the turn. With
    /// `opening_tries`, a call's opening gave up after that many tries.
    LaunchFailed {
        turn: TurnId,
        attempt: u32,
        reason: String,
        opening_tries: Option<u32>,
    },
    /// From the fleet: the user changed something about the agent. This is the agent as it
    /// now is. Nobody is refused: `taken` is done when the thread has it.
    Amended {
        record: Box<AgentRecord>,
        taken: oneshot::Sender<()>,
    },
    /// The login of the agent's tool has changed: a turn that waits for an account is tried
    /// on the one that is there now.
    LoginChanged,
    /// From a check of the network for an attempt of a turn that waits for it: whether this
    /// machine reaches the provider of the agent's tool.
    NetworkChecked {
        turn: TurnId,
        attempts: u32,
        up: bool,
    },
    /// A terminal on the agent's own tool is to be opened: what the tool is started with
    /// there, of what the agent's turns are started with.
    TerminalFacts {
        answer: Answer<TerminalFacts>,
    },
    OpenTerminal {
        answer: Answer<TerminalLease>,
    },
    /// A terminal on the agent's own tool was opened, or closed. While one is open no
    /// turn's tool is started: two processes on one conversation would spoil it.
    Terminal {
        open: bool,
    },
    /// From the pool of the tool's accounts: nothing of the agent's turn may run while
    /// another login is put in place.
    AccountStop,
    /// From the pool: the agent's turn, which waited for an account, is taken up.
    AccountBack,
    /// From the pool: the agent's turn, which waited for an account whose plan offers its
    /// model, ends with what the provider said.
    AccountEnd,
    /// From the pool: the agent's turn waits for an account that serves its model, while
    /// the rest of the pool works.
    AccountHeld,
    /// From the explainer of the use of tools: fields to put on an item of what is shown.
    Explained {
        item: String,
        fields: Value,
    },
    /// The agent was removed: the thread ends.
    Close(CloseReply),
}

impl Ask {
    /// The name of the request, for the journal line of one that held the thread long.
    fn kind(&self) -> &'static str {
        match self {
            Self::ClaudeLane(..) => "ClaudeLane",
            Self::CodexLaneFull(..) => "CodexLaneFull",
            Self::MuseMissed(..) => "MuseMissed",
            Self::MuseTake => "MuseTake",
            Self::MuseTaken => "MuseTaken",
            Self::NativeGoal { .. } => "NativeGoal",
            Self::NativeGoalReply { .. } => "NativeGoalReply",
            Self::NativeGoalSeen(..) => "NativeGoalSeen",
            Self::NativeGoalWatchLost => "NativeGoalWatchLost",
            Self::NativeGoalReconciled(..) => "NativeGoalReconciled",
            Self::NativeGoalRetired { .. } => "NativeGoalRetired",
            Self::OpenCodeOwnServer(..) => "OpenCodeOwnServer",
            Self::SetMove { .. } => "SetMove",
            Self::LaunchPermit { .. } => "LaunchPermit",
            Self::RefreshTelling => "RefreshTelling",
            Self::Bookkeeping { .. } => "Bookkeeping",
            Self::Delegation { .. } => "Delegation",
            Self::VisitProvider(..) => "VisitProvider",
            Self::ExpireProviderLinks(..) => "ExpireProviderLinks",
            Self::HistoricalRead { .. } => "HistoricalRead",
            Self::HelperRead { .. } => "HelperRead",
            Self::Send { .. } => "Send",
            Self::LeaveNote { .. } => "LeaveNote",
            Self::Stop { .. } => "Stop",
            Self::Repair { .. } => "Repair",
            Self::Resume { .. } => "Resume",
            Self::StartAgain { .. } => "StartAgain",
            Self::RotateSession { .. } => "RotateSession",
            Self::Queue { .. } => "Queue",
            Self::Experience { .. } => "Experience",
            Self::OpeningRow { .. } => "OpeningRow",
            Self::Fate { .. } => "Fate",
            Self::UnrunRequest { .. } => "UnrunRequest",
            Self::Standing { .. } => "Standing",
            Self::RunningTrace { .. } => "RunningTrace",
            Self::Shown { .. } => "Shown",
            Self::SaidSoFar { .. } => "SaidSoFar",
            Self::ChangeTool { .. } => "ChangeTool",
            Self::TransitHold { .. } => "TransitHold",
            Self::Import { .. } => "Import",
            Self::TakeUp { .. } => "TakeUp",
            Self::Withdraw { .. } => "Withdraw",
            Self::SendNow { .. } => "SendNow",
            Self::TakeOver { .. } => "TakeOver",
            Self::Steer { .. } => "Steer",
            Self::Reword { .. } => "Reword",
            Self::Note { .. } => "Note",
            Self::KeeperEvents { .. } => "KeeperEvents",
            Self::GoalEvents { .. } => "GoalEvents",
            Self::GoalList { .. } => "GoalList",
            Self::GoalShowForClient { .. } => "GoalShowForClient",
            Self::GoalGet { .. } => "GoalGet",
            Self::GoalReadDocument { .. } => "GoalReadDocument",
            Self::Tail { .. } => "Tail",
            Self::After { .. } => "After",
            Self::Before { .. } => "Before",
            Self::Label { .. } => "Label",
            Self::RetireLabel { .. } => "RetireLabel",
            Self::Job { .. } => "Job",
            Self::Goal { .. } => "Goal",
            Self::Artifact { .. } => "Artifact",
            Self::TakeLibrary { .. } => "TakeLibrary",
            Self::Hold { .. } => "Hold",
            Self::TakePlans { .. } => "TakePlans",
            Self::Publish { .. } => "Publish",
            Self::JobRecord { .. } => "JobRecord",
            Self::JobTimeline { .. } => "JobTimeline",
            Self::Row { .. } => "Row",
            Self::Delivery { .. } => "Delivery",
            Self::RevisionAt { .. } => "RevisionAt",
            Self::ClaimLine { .. } => "ClaimLine",
            Self::LineBegun { .. } => "LineBegun",
            Self::LineEnded { .. } => "LineEnded",
            Self::LineAnnounced { .. } => "LineAnnounced",
            Self::MirrorPlayback(_) => "MirrorPlayback",
            Self::TakeoverHeld { .. } => "TakeoverHeld",
            Self::TransitCheckpointHeld { .. } => "TransitCheckpointHeld",
            Self::SpoolChanged => "SpoolChanged",
            Self::ShimGone { .. } => "ShimGone",
            Self::LaunchFailed { .. } => "LaunchFailed",
            Self::Amended { .. } => "Amended",
            Self::LoginChanged => "LoginChanged",
            Self::NetworkChecked { .. } => "NetworkChecked",
            Self::TerminalFacts { .. } => "TerminalFacts",
            Self::OpenTerminal { .. } => "OpenTerminal",
            Self::Terminal { .. } => "Terminal",
            Self::AccountStop => "AccountStop",
            Self::AccountBack => "AccountBack",
            Self::AccountEnd => "AccountEnd",
            Self::AccountHeld => "AccountHeld",
            Self::Explained { .. } => "Explained",
            Self::Close(..) => "Close",
        }
    }

    /// Whether handling this request represents real agent activity that should extend the
    /// idle retirement countdown. Passive background provider polling, fleet broadcasts, and
    /// pure read-only probes must not keep an idle worker thread pinned awake indefinitely;
    /// `Ask::Amended` manages `idle_retire_at` explicitly inside `Worker::amended`.
    fn resets_idle_retire(&self) -> bool {
        !matches!(
            self,
            Self::Amended { .. }
                | Self::VisitProvider(_)
                | Self::ExpireProviderLinks(_)
                | Self::HistoricalRead { .. }
                | Self::HelperRead { .. }
                | Self::RefreshTelling
                | Self::LoginChanged
                | Self::AccountBack
                | Self::AccountHeld
                | Self::AccountEnd
                | Self::Explained { .. }
                | Self::Experience { .. }
                | Self::Queue { .. }
                | Self::OpeningRow { .. }
                | Self::Fate { .. }
                | Self::UnrunRequest { .. }
                | Self::Standing { .. }
                | Self::RunningTrace { .. }
                | Self::Shown { .. }
                | Self::SaidSoFar { .. }
                | Self::KeeperEvents { .. }
                | Self::GoalEvents { .. }
                | Self::GoalList { .. }
                | Self::GoalShowForClient { .. }
                | Self::GoalGet { .. }
                | Self::GoalReadDocument { .. }
                | Self::Tail { .. }
                | Self::After { .. }
                | Self::Before { .. }
                | Self::JobRecord { .. }
                | Self::JobTimeline { .. }
                | Self::Row { .. }
                | Self::Delivery { .. }
                | Self::RevisionAt { .. }
                | Self::TerminalFacts { .. }
                | Self::Delegation {
                    command: DelegationCommand::Inspect(_)
                        | DelegationCommand::Applied(..)
                        | DelegationCommand::Baseline(_)
                        | DelegationCommand::ListenerRead(..),
                    ..
                }
        )
    }
}

/// What an agent is doing, as anyone may read it at any time without asking the agent.
#[derive(Debug, Clone, PartialEq)]
pub struct View {
    pub team_activity_ms: i64,
    pub last_real_message_ms: i64,
    pub(crate) native_goal: Option<clarp_kernel::agent_goal::Goal>,
    pub latest_turn_start: i64,
    pub(crate) latest_turn_activity: Option<i64>,
    pub(crate) stalled_since: Option<i64>,
    pub status: Status,
    /// The newest row of the conversation: what a list of chats shows of it.
    pub newest: Option<Versioned>,
    pub(crate) visible_previews: (Option<Versioned>, Option<Versioned>),
    pub(crate) working: Option<wire::WorkingWith>,
    pub(crate) can_leave_note: bool,
    /// How the last turn ended, with what its tool said of itself.
    pub ended: Option<TurnEnd>,
    /// What the agent last finished for its user, of which the user was told and to which
    /// neither he nor the Oracle wrote since: as the rule that shows it to the Oracle's
    /// voice takes it ([`attention::finished`]).
    pub finished: Option<Arc<Value>>,
    pub backend: &'static str,
    /// The agent's background jobs: the ones that run, and the ones that ended within a day.
    pub jobs: Vec<Job>,
    pub provider_mirrors: BTreeMap<String, Option<String>>,
    /// Idle native bindings and the last known runtime end, for the shared runner.
    pub provider_bindings: Vec<(String, Option<i64>, Option<i64>)>,
    /// What the agent made and asks, and its goals: what the apps read across agents.
    pub books: Arc<Books>,
    /// What the agent says aloud, and the clips it became: where a clip is looked for.
    pub speech: Arc<SpeechBook>,
    /// Why the agent cannot answer right now, when it cannot.
    pub broken: Option<String>,
    /// What keeps a message of the owner's said now waiting, and what runs before it
    /// ([`Worker::owner_waits`]): read on the agent's thread with the status above.
    pub(crate) owner_waits: crate::availability::OwnerWaits,
    /// The view was read from what the agent's log had committed while its thread still opens
    /// it ([`OPENING`], issue 935): its row is its own, read and never written.
    pub glanced: bool,
}

impl View {
    pub fn mirrored_provider(&self, id: &str) -> bool {
        self.provider_mirrors.get(id).is_some_and(Option::is_some)
    }
}

/// Everything an agent's thread is given.
pub struct Setup {
    pub teams: Option<Arc<crate::features::teams::runtime::TurnTeams>>,
    pub(crate) versions: Arc<crate::cli_version::Cache>,
    pub(crate) delegation_rejoin: crate::fleet::delegations::Rejoin,
    pub runtime: tokio::runtime::Handle,
    pub opening_gate: crate::calls::opening_launch::Gate,
    pub record: AgentRecord,
    pub(crate) mcp_strict: bool,
    pub profile: Profile,
    pub backend: Arc<dyn Backend>,
    pub engine: Arc<dyn LogEngine>,
    pub codecs: CodecSet,
    pub launcher: Arc<Launcher>,
    pub clock: Arc<dyn Clock + Send + Sync>,
    pub hub: Arc<Hub>,
    pub revisions: Arc<Revisions>,
    /// How often an agent that has running jobs looks whether somebody still runs them.
    pub jobs_checked_every: Duration,
    pub stalled_turn_ms: i64,
    /// The way to the phones that are not listening.
    pub pusher: Pusher,
    /// Where the pages of the agent's reports are kept.
    pub blobs: Arc<dyn Blobs>,
    /// The way to the one that speaks: told when the agent has something to say.
    pub speaks: Speaks,
    /// What the agent's tool is told, by what holds when it is asked.
    pub telling: crate::telling::Telling,
    /// The way to the tally of what turns used.
    pub tally: crate::usage::Tally,
    /// What signs the token each turn is given, which tells whose turn calls.
    pub turns: Arc<crate::turn_identity::Signer>,
    /// The pool of the accounts of the agent's tool, on a Host that runs the owner's
    /// selector itself and has one for this tool.
    pub pools: Vec<Arc<crate::pool::Service>>,
    /// What says whether this machine reaches the provider of the agent's tool.
    pub network: Arc<dyn crate::network::Check>,
    /// The turns that start their tool anew, counted for the apps (`cold_starts_last_hour`).
    pub(crate) cold_starts: Arc<crate::cold_starts::ColdStarts>,
}

impl Setup {
    /// The pool of the accounts its tool runs on. An agent bound to a provider of its own runs
    /// on none of the machine's accounts, and never waits for one.
    fn pool(&self) -> Option<&Arc<crate::pool::Service>> {
        if self.record.bound() {
            return None;
        }
        self.pools
            .iter()
            .find(|pool| pool.tool() == self.record.backend)
    }
}

/// What an agent's tool is started with in a terminal, of what its turns are started with.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TerminalFacts {
    /// The tool's own session the agent's conversation is in, when it has one.
    pub tool_session: Option<String>,
    /// Where the agent works.
    pub cwd: std::path::PathBuf,
    /// What is set on top of the Host's environment for a turn of the agent.
    pub env: Vec<(String, String)>,
    /// Where the agent's lanes listen: an idle one makes way before the terminal opens.
    pub run_dir: std::path::PathBuf,
}

/// How long a lazily woken archived agent's thread stays warm after its last request before
/// retiring back to dormant storage.
const ARCHIVED_IDLE_RETIRE: Duration = Duration::from_secs(30);

/// How long an idle active agent's thread stays warm after its last request before retiring
/// back to dormant storage when it has no running turn, queue, jobs, speech, or pending timers.
const ACTIVE_IDLE_RETIRE: Duration = Duration::from_secs(120);

/// Minimum log sequence number for an active agent to qualify for keeping an Arc-shared
/// `BooksSnapshot` in `ChannelState::Dormant` when retiring.
const HEAVY_AGENT_SEQ: u64 = 15_000;

/// Maximum age since the agent's newest conversation row for retaining `BooksSnapshot`
/// across idle retirement (older heavy agents release their snapshot back to the OS).
const HEAVY_RECENT_MS: i64 = 12 * 60 * 60 * 1_000;

/// Whether a retiring idle worker should retain its in-memory `BooksSnapshot` inside
/// `ChannelState::Dormant` for sub-2ms wake-ups. Only unpaused, unarchived, non-janitor heavy
/// agents (`last_seq >= 15,000`) with recent conversation activity (within 12h) keep their
/// snapshot; older, paused, archived, or janitor agents drop it so `RecorderState`, `JobBook`,
/// `ArtifactBook`, and `GoalBook` return to the OS.
fn should_keep_dormant_books(
    is_janitor: bool,
    is_archived: bool,
    paused: bool,
    last_seq: u64,
    newest_ts_ms: Option<i64>,
    now_ms: i64,
) -> bool {
    if is_janitor || is_archived || paused || last_seq < HEAVY_AGENT_SEQ {
        return false;
    }
    newest_ts_ms.is_some_and(|ts_ms| now_ms.saturating_sub(ts_ms) <= HEAVY_RECENT_MS)
}

fn take_warm_slot(warm_budget: &AtomicUsize) -> bool {
    let mut current = warm_budget.load(Ordering::Acquire);
    while let Some(next) = current.checked_sub(1) {
        match warm_budget.compare_exchange_weak(current, next, Ordering::AcqRel, Ordering::Acquire)
        {
            Ok(_) => return true,
            Err(observed) => current = observed,
        }
    }
    false
}

/// Maximum number of idle non-janitor active agents kept warm immediately after Host boot.
/// Set to 0 so every completely idle active agent (including heavy ones) parks straight to
/// dormant state once its initial view is populated and writes `boot-view.json` for sub-second
/// warm restarts, while busy agents (live turns, active timers, unpaused queues) keep running.
pub(crate) const WARM_ACTIVE_AT_BOOT: usize = 0;

/// Active idle retirement window, overridden by `CLARP_ACTIVE_IDLE_RETIRE_SECS` (`0` disables).
fn active_idle_retire() -> Option<Duration> {
    match std::env::var("CLARP_ACTIVE_IDLE_RETIRE_SECS")
        .ok()
        .and_then(|raw| raw.trim().parse::<u64>().ok())
    {
        Some(0) => None,
        Some(secs) => Some(Duration::from_secs(secs)),
        None => Some(ACTIVE_IDLE_RETIRE),
    }
}

fn idle_retire_for(record: &AgentRecord) -> Option<Instant> {
    if record.archived_at_ms.is_some() {
        Some(Instant::now() + ARCHIVED_IDLE_RETIRE)
    } else {
        active_idle_retire().map(|window| Instant::now() + window)
    }
}

/// Where an agent's mailbox lives: either on a running worker thread, or parked in dormant state
/// (for archived agents) until a read, write, or restore wakes a worker thread on demand.
enum ChannelState {
    Running(mpsc::Sender<Ask>),
    Dormant(Box<Dormant>),
    Closed,
}

struct Dormant {
    setup: Setup,
    view_tx: watch::Sender<Arc<View>>,
    /// Replayed journal and book state captured when an active idle worker retired so its next
    /// wake at the same `last_seq()` opens in <2ms without replaying `log.db`.
    books: Option<clarp_actor::BooksSnapshot>,
    /// Minimal read-only log metadata so `/log` reads on an idle dormant agent can read committed
    /// SQLite rows directly without waking the agent's OS thread or replaying its books.
    dormant_log: Option<clarp_actor::DormantLogMeta>,
    /// Timestamp (ms since epoch) after which no experience-window events (user send reads or
    /// failures) occurred while this agent was idle/dormant. Periodic experience sweeps whose
    /// `since` is strictly newer than this timestamp can answer directly without waking the agent.
    experience_quiet_since_ms: Option<i64>,
}

/// The way to an agent's thread (or its dormant record when archived).
#[derive(Clone)]
pub struct AgentHandle {
    slot: Arc<Mutex<ChannelState>>,
    view: watch::Receiver<Arc<View>>,
    close: Arc<CloseState>,
    /// The running turn's last sign of life (its tool's last output, else its start), 0 where
    /// no turn runs: kept apart from the view, which is not made anew for every line a tool
    /// prints (`availability`, issue 918).
    alive: Arc<AtomicI64>,
    /// The agent as its committed log says, while its thread still opens it (issue 935).
    glance: Arc<GlanceSlot>,
    /// Where a plain send of the owner's goes: `false` while the agent is opened, when it is
    /// kept for it (`crate::accepted`), `true` once its thread has taken what was kept and its
    /// mailbox takes every send. Held by a send while it is kept, and by the thread while it
    /// takes what was kept: no send is kept after that, nor lost between the two.
    route: Arc<tokio::sync::Mutex<bool>>,
    /// Serializes background dormant `log.db` compaction against a waking worker's initial open.
    /// Never acquired while holding `slot` or `close`.
    log_maintenance: Arc<Mutex<()>>,
}

/// Where an agent's glance is kept between its reading and its opening: what is asked of an
/// agent that is still being opened is answered from it, and nothing else is.
struct GlanceSlot(watch::Sender<Glanced>);

/// How far an agent's glance has come.
#[derive(Clone)]
enum Glanced {
    /// Not read yet: a read asked of the agent waits for it.
    Pending,
    /// Read: what is asked of the agent while it opens is answered from it.
    Ready(Arc<Glance>),
    /// Not had (no log yet, an engine that reads only through its writer, a log that could not be
    /// read) or done with: the agent's own thread answers, once it is open.
    Gone,
}

impl Default for GlanceSlot {
    fn default() -> Self {
        Self(watch::Sender::new(Glanced::Pending))
    }
}

impl GlanceSlot {
    fn set(&self, glance: Option<Arc<Glance>>) -> bool {
        let previous = self
            .0
            .send_replace(glance.map_or(Glanced::Gone, Glanced::Ready));
        let had_ready = matches!(previous, Glanced::Ready(_));
        drop(previous);
        had_ready
    }

    /// The glance once it is decided: `None` where there is none to read.
    async fn decided(&self) -> Option<Arc<Glance>> {
        let mut seen = self.0.subscribe();
        let decided = seen
            .wait_for(|glanced| !matches!(glanced, Glanced::Pending))
            .await;
        match decided.as_deref() {
            Ok(Glanced::Ready(glance)) => Some(glance.clone()),
            _ => None,
        }
    }
}

/// The side of an agent's glance slot that decides it: its worker's. However the worker goes (its
/// thread could not be started, it ended, it panicked), its glance goes with it, pending or read:
/// a read that waits for it, or comes after, goes to the mailbox, which says the agent is closed.
struct GlanceProducer(Arc<GlanceSlot>);

impl GlanceProducer {
    fn set(&self, glance: Option<Arc<Glance>>) -> bool {
        self.0.set(glance)
    }
}

impl Drop for GlanceProducer {
    fn drop(&mut self) {
        (self.0).0.send_if_modified(|glanced| {
            let had = !matches!(glanced, Glanced::Gone);
            *glanced = Glanced::Gone;
            had
        });
    }
}

/// What became of a plain send of the owner's to an agent that is still being opened.
#[derive(Debug)]
pub enum Early {
    /// Kept on disk for the agent, placed against the glance it was checked against.
    Kept(Box<KeptEarly>),
    /// The agent's log has it already: the same message, sent again.
    Had,
    /// Its caller named a trace another message has: refused, as the agent's send refuses it.
    TraceTaken,
    /// The store did not keep it: it goes to the agent's mailbox, as every send did before.
    Unkept(String),
}

/// A send kept for an agent while it is opened, with what its answer and its word to those who
/// watch say of it, all from the one glance it was checked against.
#[derive(Debug)]
pub struct KeptEarly {
    pub kept: crate::accepted::Kept,
    /// The agent as its glance has it: what places the send and what its word is told with.
    pub status: Status,
    /// It waits when the agent takes it: a turn runs, something waits, the mailbox is held, or
    /// another kept send is ahead of it. Else its turn starts with it.
    pub queued: bool,
    /// The agent's route, held until what is told of the send is told: the agent takes nothing
    /// kept before that, so its own events of the send come after it (drop it then).
    pub route: tokio::sync::OwnedMutexGuard<bool>,
}

/// An agent read from what its log committed ([`Actor::glance`]): one reading at a time, as
/// on its own thread, and with its own clock.
struct Glance {
    actor: Mutex<Actor>,
    clock: Arc<dyn Clock + Send + Sync>,
}

#[derive(Default)]
struct CloseState {
    state: Mutex<Closing>,
    changed: Condvar,
}

impl CloseState {
    fn lock(&self) -> std::sync::MutexGuard<'_, Closing> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

#[derive(Clone, Copy, Default, PartialEq, Eq)]
enum Closing {
    #[default]
    Open,
    Preparing,
    Requested,
    Closed,
}

/// Dropping the reply also covers a thread that exits without receiving the request.
struct CloseReply(Arc<CloseState>);

impl Drop for CloseReply {
    fn drop(&mut self) {
        *self.0.lock() = Closing::Closed;
        self.0.changed.notify_all();
    }
}

/// How long a caller waits for an agent's thread to close. The fleet is one worker, and a close
/// is answered after the asks put before it: the same three seconds a delegation is given.
pub const CLOSE_WITHIN: Duration = Duration::from_secs(3);
pub(crate) const REMOVING: &str =
    "This agent is being removed. Ask to remove it again to finish removal.";
pub(crate) const REMOVING_CODE: &str = "agent_removing";

impl AgentHandle {
    /// Resolves once the agent's row is its own (issue 935): read from what its log committed,
    /// or open, or known not to open.
    pub async fn row_is_its_own(&self) {
        let mut view = self.view.clone();
        let _ = view
            .wait_for(|view| view.glanced || view.broken.as_deref() != Some(OPENING))
            .await;
    }

    /// Resolves once the agent is no longer in its initial `OPENING` state (opened or failed).
    pub async fn opened(&self) {
        let mut view = self.view.clone();
        let _ = view
            .wait_for(|view| view.broken.as_deref() != Some(OPENING))
            .await;
    }

    /// The running turn's last sign of life, where a turn runs.
    pub fn last_alive_ms(&self) -> Option<i64> {
        Some(self.alive.load(Ordering::Relaxed)).filter(|at| *at > 0)
    }

    /// Whether this agent is currently parked in dormant state (no OS worker thread running).
    pub fn is_dormant(&self) -> bool {
        matches!(
            *self.slot.lock().unwrap_or_else(PoisonError::into_inner),
            ChannelState::Dormant(_)
        )
    }

    /// Runs a bounded offline compaction pass on this agent's SQLite `log.db` only when the
    /// agent is parked in [`ChannelState::Dormant`] with no live or queued work. Never wakes a
    /// dormant agent and never races a waking worker thread.
    pub(crate) fn compact_if_dormant<T>(
        &self,
        compact: impl FnOnce(&std::path::Path, &clarp_ports::codec::CodecSet) -> T,
    ) -> Option<T> {
        let Ok(_maintenance) = self.log_maintenance.try_lock() else {
            return None;
        };
        let (dir, codecs) = {
            let view = self.view.borrow().clone();
            if view.broken.as_deref() == Some(OPENING)
                || view.status.live.is_some()
                || !view.status.waiting.is_empty()
                || view.status.queue_depth > 0
            {
                return None;
            }
            let slot = self.slot.lock().unwrap_or_else(PoisonError::into_inner);
            let ChannelState::Dormant(dormant) = &*slot else {
                return None;
            };
            if dormant.setup.engine.name() != "sqlite" {
                return None;
            }
            (
                dormant.setup.profile.dir.clone(),
                dormant.setup.codecs.clone(),
            )
        };
        Some(compact(&dir, &codecs))
    }

    /// Sends a fire-and-forget notification only if the agent currently has a running thread.
    /// Dormant archived agents are never woken by fleet-wide broadcasts.
    fn send_if_running(&self, ask: Ask) {
        let slot = self.slot.lock().unwrap_or_else(PoisonError::into_inner);
        if let ChannelState::Running(tx) = &*slot {
            let _ = tx.send(ask);
        }
    }

    /// Sends `ask`, lazily spawning a worker thread first if this agent is currently dormant.
    /// Caller must hold `self.close` (or have checked it) according to lock order `close -> slot`.
    fn send_or_wake(&self, ask: Ask) -> Result<(), Unavailable> {
        let mut slot = self.slot.lock().unwrap_or_else(PoisonError::into_inner);
        match &*slot {
            ChannelState::Running(tx) => tx
                .send(ask)
                .map_err(|_| Unavailable::new("the agent is closed".into())),
            ChannelState::Closed => Err(Unavailable::new("the agent is closed".into())),
            ChannelState::Dormant(_) => {
                let ChannelState::Dormant(dormant) =
                    std::mem::replace(&mut *slot, ChannelState::Closed)
                else {
                    unreachable!()
                };
                let Dormant {
                    setup,
                    view_tx,
                    books,
                    dormant_log: _,
                    experience_quiet_since_ms: _,
                } = *dormant;
                let (tx, rx) = mpsc::channel();
                let name = format!("agent-{}", setup.record.session);
                let retire_at = idle_retire_for(&setup.record);
                let mut worker = Worker::new(
                    setup,
                    tx.clone(),
                    view_tx,
                    self.slot.clone(),
                    self.close.clone(),
                    self.alive.clone(),
                    self.glance.clone(),
                    self.route.clone(),
                    self.log_maintenance.clone(),
                    true,
                    retire_at,
                );
                worker.glanced_books = books;
                match std::thread::Builder::new()
                    .name(name)
                    .spawn(move || worker.run(&rx))
                {
                    Ok(_) => {
                        *slot = ChannelState::Running(tx.clone());
                        tx.send(ask)
                            .map_err(|_| Unavailable::new("the agent is closed".into()))
                    }
                    Err(error) => {
                        eprintln!("clarp-host: an agent's thread could not be started: {error}");
                        Err(Unavailable::new(format!(
                            "the agent's thread could not be started: {error}"
                        )))
                    }
                }
            }
        }
    }

    pub(crate) fn refresh_telling(&self) {
        self.send_if_running(Ask::RefreshTelling);
    }

    pub(crate) fn expire_provider_links(&self, native: &str) {
        self.send_if_running(Ask::ExpireProviderLinks(native.to_owned()));
    }
    pub(crate) fn visit_provider(&self, native: &str) {
        self.send_if_running(Ask::VisitProvider(native.to_owned()));
    }

    /// What is read of an agent that is still being opened, read from its glance (issue 935):
    /// `None` once it is open (or failed to open), or where it has no glance, and the agent's
    /// own thread answers. A read that comes before the glance is decided waits for it, not for
    /// the opening behind it. A glance is only ever read: nothing it answers is written.
    async fn read_glance<T: Send + 'static>(
        &self,
        read: impl FnOnce(&mut Actor, i64) -> Result<T, ActorError> + Send + 'static,
    ) -> Option<Result<T, Unavailable>> {
        if self.view.borrow().broken.as_deref() != Some(OPENING) {
            return None;
        }
        let glance = self.glance.decided().await?;
        // Opened meanwhile: the agent answers for itself.
        if self.view.borrow().broken.as_deref() != Some(OPENING) {
            return None;
        }
        let read = tokio::task::spawn_blocking(move || {
            let now = glance.clock.now_ms();
            let mut actor = glance.actor.lock().unwrap_or_else(PoisonError::into_inner);
            read(&mut actor, now).map_err(|error| unavailable(&error))
        })
        .await;
        Some(read.unwrap_or_else(|error| Err(Unavailable::new(error.to_string()))))
    }

    /// Keeps a plain send of the owner's for this agent while it is being opened (issue 935): on
    /// disk before this answers, taken by the agent's thread, in order, through its ordinary
    /// send once it is open (`crate::accepted`). It is checked first against what the agent's
    /// log committed, as the agent's send checks it: a message the log has already is had (and
    /// kept nowhere), a trace its caller named that another message has is refused. `None`
    /// where it goes to the mailbox instead: the agent is open (or could not be opened), it has
    /// no glance to check against, or this process keeps no sends.
    pub async fn keep_while_opening(
        &self,
        accepted: crate::accepted::Accepted,
    ) -> Option<Result<Early, Unavailable>> {
        let desk = crate::accepted::shared()?;
        if self.view.borrow().broken.as_deref() != Some(OPENING) {
            return None;
        }
        let glance = self.glance.decided().await?;
        let route = self.route.clone().lock_owned().await;
        if *route || self.view.borrow().broken.as_deref() != Some(OPENING) {
            return None;
        }
        if let Err(why) = self.accepting_work() {
            return Some(Err(why));
        }
        let (desk_again, agent_id) = (desk.clone(), accepted.agent_id.clone());
        let kept = tokio::task::spawn_blocking(move || {
            // Held until it is on disk, and handed on with it: the agent takes nothing kept
            // until what is told of it is told.
            let checked = {
                let actor = glance.actor.lock().unwrap_or_else(PoisonError::into_inner);
                let had = actor.has_message(&accepted.message.id);
                let taken = accepted.trace_named && !matches!(had, Ok(true));
                let taken = if taken {
                    actor.named_trace_taken(&accepted.message)
                } else {
                    Ok(false)
                };
                had.and_then(|had| taken.map(|taken| (had, taken, actor.status())))
            };
            match checked {
                Err(error) => Err(unavailable(&error)),
                Ok((true, _, _)) => Ok(Early::Had),
                Ok((false, true, _)) => Ok(Early::TraceTaken),
                Ok((false, false, status)) => match desk.keep(accepted) {
                    Ok(kept) => {
                        let queued = !crate::accepted::takes_at_once(&status) || kept.ahead > 0;
                        Ok(Early::Kept(Box::new(KeptEarly {
                            kept,
                            status,
                            queued,
                            route,
                        })))
                    }
                    Err(crate::accepted::Refused::TraceTaken) => Ok(Early::TraceTaken),
                    Err(crate::accepted::Refused::Store(why)) => Ok(Early::Unkept(why)),
                },
            }
        })
        .await;
        let kept = kept.unwrap_or_else(|error| Err(Unavailable::new(error.to_string())));
        // An agent whose removal began while its send was kept takes nothing more: what was
        // kept for it now is let go, and the send refused as a send to it is.
        if let (Ok(Early::Kept(early)), Err(why)) = (&kept, self.accepting_work())
            && !early.kept.again
        {
            let (desk, agent_id, key) = (desk_again, agent_id, early.kept.key.clone());
            let _ = tokio::task::spawn_blocking(move || desk.taken(&agent_id, &key)).await;
            return Some(Err(why));
        }
        Some(kept)
    }

    /// The sends kept for this agent while it is being opened, in its order: what its `/log`
    /// and its queue show of them meanwhile. None once it is open. Never waits for the store.
    pub fn kept_while_opening(&self, agent_id: &str) -> Vec<crate::accepted::Accepted> {
        let Some(desk) = crate::accepted::shared() else {
            return Vec::new();
        };
        if self.view.borrow().broken.as_deref() != Some(OPENING) {
            return Vec::new();
        }
        desk.waiting_now(agent_id)
    }

    /// The agent's queue while it is being opened, from its glance (issue 935). `None` once it
    /// is open, or where it has no glance.
    /// Its queue as its sends will make it, read from one glance: the glance's own, then every
    /// send kept for it (`kept`, all of them, in order) that will wait when it takes them: all but
    /// the first where the glance's agent takes a send at once, and none its log has already
    /// (taken before a crash and kept still). Placed against the same glance that answers the
    /// queue, never against a view read before it was decided.
    pub async fn queue_while_opening(
        &self,
        kept: Vec<crate::accepted::Accepted>,
    ) -> Option<Result<(Vec<Waiting>, QueueState), Unavailable>> {
        self.read_glance(move |actor, _| {
            let mut waiting = actor.queue()?;
            let at_once = crate::accepted::takes_at_once(&actor.status());
            for accepted in kept.iter().skip(usize::from(at_once)) {
                let item = accepted.waiting();
                let listed = waiting.iter().any(|had| had.client_id == item.client_id);
                if !listed && !actor.has_message(&item.message_id)? {
                    waiting.push(item);
                }
            }
            Ok((waiting, actor.queue_state()))
        })
        .await
    }

    /// Whether the agent's glance takes a send at once (`accepted::takes_at_once`): what places
    /// the first send kept for it in its log rather than its queue. `None` once it is open.
    pub async fn glance_takes_at_once(&self) -> Option<bool> {
        self.read_glance(|actor, _| Ok(crate::accepted::takes_at_once(&actor.status())))
            .await?
            .ok()
    }

    /// The sends kept for this agent while it is being opened, once what was kept is read: what
    /// its queue lists, which never says a kept send is gone. None once it is open.
    pub async fn kept_while_opening_read(&self, agent_id: &str) -> Vec<crate::accepted::Accepted> {
        let Some(desk) = crate::accepted::shared() else {
            return Vec::new();
        };
        if self.view.borrow().broken.as_deref() != Some(OPENING) {
            return Vec::new();
        }
        let agent_id = agent_id.to_string();
        tokio::task::spawn_blocking(move || desk.waiting(&agent_id))
            .await
            .unwrap_or_default()
            .into_iter()
            .map(|(_, accepted)| accepted)
            .collect()
    }

    async fn ask<T>(&self, make: impl FnOnce(Answer<T>) -> Ask) -> Result<T, Unavailable> {
        let (answer, reply) = oneshot::channel();
        self.enqueue(make(answer))?;
        reply
            .await
            .map_err(|_| Unavailable::new("the agent did not answer".to_string()))?
    }

    pub(crate) fn accepting_work(&self) -> Result<(), Unavailable> {
        Self::check_open(*self.close.lock())
    }

    fn check_open(state: Closing) -> Result<(), Unavailable> {
        if state != Closing::Open {
            return Err(Unavailable::new(REMOVING.into()));
        }
        Ok(())
    }

    fn enqueue(&self, ask: Ask) -> Result<(), Unavailable> {
        // An ask either enters before Close or is refused, even through an old handle.
        let _state = self.close.lock();
        Self::check_open(*_state)?;
        self.send_or_wake(ask)
    }

    /// Fence admission before committing the tombstone. The fleet is the only caller.
    pub(crate) fn keep_removal(
        &self,
        keep: impl FnOnce() -> Result<(), Unavailable>,
    ) -> Result<(), Unavailable> {
        *self.close.lock() = Closing::Preparing;
        let kept = keep();
        if kept.is_err() {
            *self.close.lock() = Closing::Open;
        }
        kept
    }

    pub async fn set_move(
        &self,
        to: Option<clarp_kernel::agent_moves::Target>,
    ) -> Result<clarp_kernel::agent_moves::Receipt, Unavailable> {
        self.ask(|answer| Ask::SetMove { to, answer }).await
    }

    pub fn require_here(&self) -> Result<(), Unavailable> {
        if let Some(mark) = &self.view().status.moved {
            return Err(Unavailable::move_refusal(
                clarp_kernel::agent::Refusal::Moved(mark.clone()),
            ));
        }
        Ok(())
    }

    pub async fn send(&self, message: Message, admission: Admission) -> Result<Sent, Unavailable> {
        self.send_reserved(message, admission, None).await
    }

    pub async fn send_reserved(
        &self,
        message: Message,
        admission: Admission,
        reservation: Option<Value>,
    ) -> Result<Sent, Unavailable> {
        let marks = clarp_actor::Marks::default();
        match self
            .send_marked(message, admission, reservation, marks)
            .await?
        {
            Ok(sent) => Ok(sent),
            // A send whose caller named no trace is never refused for it.
            Err(clarp_actor::TraceTaken) => {
                Err(Unavailable::new(clarp_actor::TRACE_TAKEN.to_string()))
            }
        }
    }

    /// Sends as the Host decided it at the send ([`clarp_actor::Actor::send_marked`]): refused
    /// when the caller named a trace another message of the agent has.
    pub async fn send_marked(
        &self,
        message: Message,
        admission: Admission,
        reservation: Option<Value>,
        marks: clarp_actor::Marks,
    ) -> Result<Result<Sent, clarp_actor::TraceTaken>, Unavailable> {
        self.send_while_busy(message, admission, reservation, marks, Busy::Unasked)
            .await
    }

    /// Sends as [`AgentHandle::send_marked`] does, with what the owner's send does while the
    /// agent works (feature `send_while_busy`): what was done is on the answer's `while_busy`.
    pub async fn send_while_busy(
        &self,
        message: Message,
        admission: Admission,
        reservation: Option<Value>,
        marks: clarp_actor::Marks,
        while_busy: Busy,
    ) -> Result<Result<Sent, clarp_actor::TraceTaken>, Unavailable> {
        self.ask(|answer| Ask::Send {
            reservation,
            message,
            admission,
            marks,
            while_busy,
            answer,
        })
        .await
    }

    /// Leaves a note for the user from the agent's turn `turn` under the row id `id`
    /// ([`clarp_actor::Actor::leave_note`]), and tells the user of it.
    pub async fn leave_note(
        &self,
        turn: u64,
        id: String,
        text: String,
    ) -> Result<(clarp_actor::Noted, Option<Result<Value, String>>), Unavailable> {
        self.ask(|answer| Ask::LeaveNote {
            turn,
            id,
            text,
            answer,
        })
        .await
    }

    pub(crate) async fn native_goal(
        &self,
        action: clarp_shim::codex_lane::GoalAction,
        objective: String,
    ) -> Result<Result<Option<clarp_kernel::agent_goal::Goal>, String>, Unavailable> {
        self.ask(|answer| Ask::NativeGoal {
            action,
            objective,
            answer,
        })
        .await
    }

    pub async fn stop(&self, by: String) -> Result<Stopped, Unavailable> {
        self.ask(|answer| Ask::Stop {
            by: Control::by(by),
            start_waiting: false,
            fork_first: false,
            answer,
        })
        .await
    }

    /// The non-deferred Stop requested through the API or admin tool. `fork_first`: while the
    /// agent's conversation fork runs a turn, that turn is what is stopped, alone, in the same
    /// step (clarp-ios#139); `false` stops the agent's own turn.
    pub async fn stop_as(&self, by: Control, fork_first: bool) -> Result<Stopped, Unavailable> {
        self.ask(|answer| Ask::Stop {
            by,
            start_waiting: true,
            fork_first,
            answer,
        })
        .await
    }

    /// Gives back a turn of the agent that nothing runs, and keeps a note of who and why.
    pub async fn repair(&self, by: Control) -> Result<(), Unavailable> {
        self.ask(|answer| Ask::Repair { by, answer }).await
    }

    pub async fn resume(&self, by: String) -> Result<(bool, QueueState), Unavailable> {
        self.ask(|answer| Ask::Resume { by, answer }).await
    }

    /// Starts the agent again: a new conversation with its tool, and an empty one for those
    /// who read it. Answers whether it was: `false` while a turn of it runs, which whoever
    /// starts an agent again stops first.
    pub async fn start_again(&self) -> Result<bool, Unavailable> {
        self.ask(|answer| Ask::StartAgain { answer }).await
    }

    /// Rotates the contact's live session (`log.db`, spools, kept lanes) to `conversation_id`
    /// with `seed`, refusing with [`RotateRefused::Busy`] if the agent has a live or waiting turn.
    pub async fn rotate_session(
        &self,
        conversation_id: String,
        seed: SessionSeed,
    ) -> Result<Result<RotatedSession, RotateRefused>, Unavailable> {
        self.ask(|answer| Ask::RotateSession {
            conversation_id,
            seed,
            answer,
        })
        .await
    }

    pub(crate) async fn experience(
        &self,
        since: i64,
        now: i64,
    ) -> Result<crate::experience_watch::AgentFacts, Unavailable> {
        let dormant_facts = {
            let view = self.view.borrow().clone();
            if view.broken.is_none()
                && !view.glanced
                && view.status.live.is_none()
                && view.status.waiting.is_empty()
                && view.status.queue_depth == 0
            {
                let slot = self.slot.lock().unwrap_or_else(PoisonError::into_inner);
                match &*slot {
                    ChannelState::Dormant(dormant)
                        if dormant
                            .experience_quiet_since_ms
                            .is_some_and(|quiet| since > quiet) =>
                    {
                        Some(crate::experience_watch::AgentFacts {
                            queue: Vec::new(),
                            parked: None,
                            paused: view.status.paused,
                            window: clarp_kernel::experience::Window::default(),
                        })
                    }
                    _ => None,
                }
            } else {
                None
            }
        };
        if let Some(facts) = dormant_facts {
            return Ok(facts);
        }
        self.ask(|answer| Ask::Experience { since, now, answer })
            .await
    }

    pub async fn queue(&self) -> Result<(Vec<Waiting>, QueueState), Unavailable> {
        let dormant_queue = {
            let view = self.view.borrow().clone();
            if view.broken.is_none()
                && !view.glanced
                && view.status.live.is_none()
                && view.status.waiting.is_empty()
                && view.status.queue_depth == 0
            {
                let slot = self.slot.lock().unwrap_or_else(PoisonError::into_inner);
                matches!(&*slot, ChannelState::Dormant(_)).then(|| {
                    (
                        Vec::new(),
                        QueueState {
                            waiting: 0,
                            listed: view.status.listed_queue_depth,
                            paused: view.status.paused,
                            revision: view.status.queue_revision,
                            steerable: false,
                        },
                    )
                })
            } else {
                None
            }
        };
        if let Some(queue) = dormant_queue {
            return Ok(queue);
        }
        self.ask(|answer| Ask::Queue { answer }).await
    }

    /// What became of the turn that answers the message with this id: asked by whoever
    /// handed the agent that message and follows what comes of it.
    pub async fn opening_row(&self, id: &str) -> Result<Value, Unavailable> {
        self.ask(|answer| Ask::OpeningRow {
            id: id.into(),
            answer,
        })
        .await
    }

    pub async fn fate(&self, message_id: String) -> Result<TurnFate, Unavailable> {
        self.ask(|answer| Ask::Fate { message_id, answer }).await
    }

    pub async fn unrun_request(
        &self,
        message_id: &str,
        requester: &str,
    ) -> Result<Option<String>, Unavailable> {
        self.ask(|answer| Ask::UnrunRequest {
            message_id: message_id.to_owned(),
            requester: requester.to_owned(),
            answer,
        })
        .await
    }

    /// Where one of the agent's turns stands, by its number: whether it runs, or when it ended,
    /// as its log says.
    pub async fn standing(&self, turn: u64) -> Result<Standing, Unavailable> {
        self.ask(|answer| Ask::Standing { turn, answer }).await
    }

    /// The trace of this turn when it is the agent's running turn now (`Actor::running_trace`).
    pub async fn running_trace(&self, turn: u64) -> Result<Option<String>, Unavailable> {
        let dormant_idle = {
            let view = self.view.borrow().clone();
            view.broken.is_none()
                && !view.glanced
                && view.status.live.is_none()
                && self.is_dormant()
        };
        if dormant_idle {
            return Ok(None);
        }
        self.ask(|answer| Ask::RunningTrace { turn, answer }).await
    }

    /// Everything that is shown of the agent's turn as it runs.
    pub async fn shown(&self) -> Result<Value, Unavailable> {
        if let Some(read) = self
            .read_glance(|actor, now| Ok(actor.shown_whole(now)))
            .await
        {
            return read;
        }
        self.ask(|answer| Ask::Shown { answer }).await
    }

    /// What was said in the agent's conversation, the newest `most` signs of it and one more
    /// thing, with the tools each answer used.
    pub async fn said_so_far(
        &self,
        most: usize,
    ) -> Result<Vec<clarp_backend::transit::Said>, Unavailable> {
        self.ask(|answer| Ask::SaidSoFar { most, answer }).await
    }

    pub async fn hold_for_transit(&self, held: bool) -> Result<(), Unavailable> {
        self.ask(|answer| Ask::TransitHold { held, answer }).await
    }

    /// The hold fences the next launch while an existing turn finishes.
    pub async fn await_transit_boundary(&self) -> Result<(), Unavailable> {
        let mut watch = self.view.clone();
        let view = watch
            .wait_for(|view| {
                view.broken.is_some()
                    || view.status.live.as_ref().is_none_or(|live| {
                        live.parked.as_ref().is_some_and(|parked| {
                            (parked.wait.is_for_an_account()
                                || parked.kind == clarp_kernel::agent::TRANSIT_CHECKPOINT)
                                && parked.origin != clarp_kernel::turn::Origin::NativeGoal
                        })
                    })
            })
            .await
            .map_err(|_| Unavailable::new("the agent is no longer open".to_string()))?;
        if let Some(why) = &view.broken {
            return Err(Unavailable::new(why.clone()));
        }
        Ok(())
    }

    /// Goes on with another tool at the boundary, leaving held messages in the mailbox.
    pub async fn change_tool(
        &self,
        change: crate::agent_transit::Change,
    ) -> Result<Result<crate::agent_transit::Changed, crate::agent_transit::Refused>, Unavailable>
    {
        self.ask(|answer| Ask::ChangeTool { change, answer }).await
    }

    /// Takes over the conversation the agent had on another Host.
    pub async fn import(
        &self,
        from: String,
        backend_session: Option<String>,
        rows: Vec<ImportedRow>,
    ) -> Result<Result<usize, String>, Unavailable> {
        self.ask(|answer| Ask::Import {
            from,
            backend_session,
            rows,
            answer,
        })
        .await
    }

    /// Begins with a session the agent's tool kept on this machine: what was said in it,
    /// and the session to continue.
    pub async fn take_up(
        &self,
        session: String,
        rows: Vec<ImportedRow>,
        helpers: Option<Box<crate::helper_source::HelperSource>>,
    ) -> Result<Result<usize, String>, Unavailable> {
        self.ask(|answer| Ask::TakeUp {
            helpers,
            session,
            rows,
            answer,
        })
        .await
    }

    /// Takes a waiting message back. Answers whether it waited, and how the queue stands.
    pub async fn withdraw(
        &self,
        turn: TurnId,
        by: String,
    ) -> Result<(bool, QueueState), Unavailable> {
        self.ask(|answer| Ask::Withdraw { turn, by, answer }).await
    }

    /// Sends one waiting message now, past whatever holds the mailbox.
    /// `speak`, where it is given, replaces whether the message is answered aloud.
    pub async fn send_now(
        &self,
        turn: TurnId,
        by: String,
        speak: Option<bool>,
    ) -> Result<ByHand, Unavailable> {
        self.ask(|answer| Ask::SendNow {
            turn,
            by,
            speak,
            answer,
        })
        .await
    }

    /// The owner's waiting message is read into the running turn now, after the user's older
    /// waiting words, where the turn's tool takes it now (issue 867).
    pub async fn steer(&self, turn: TurnId) -> Result<Steered, Unavailable> {
        self.ask(|answer| Ask::Steer { turn, answer }).await
    }

    /// The owner's waiting message takes over the running turn: that turn ends as stopped for
    /// it, and it runs next. The queue is not held (issue 867).
    pub async fn take_over(&self, turn: TurnId, by: String) -> Result<TakenOver, Unavailable> {
        self.ask(|answer| Ask::TakeOver { turn, by, answer }).await
    }

    /// Changes the words of a message that waits outside the conversation, and with `speak`
    /// whether it is answered aloud.
    pub async fn reword(
        &self,
        turn: TurnId,
        text: String,
        speak: Option<bool>,
    ) -> Result<Reworded, Unavailable> {
        self.ask(|answer| Ask::Reword {
            turn,
            text,
            speak,
            answer,
        })
        .await
    }

    /// Writes a quiet word of the Host's into the conversation, once under its id: that the
    /// agent was asked into a call, put on hold, that the call ended. Answers whether it was
    /// written now.
    pub async fn note(&self, id: String, text: String) -> Result<bool, Unavailable> {
        self.ask(|answer| Ask::Note { id, text, answer }).await
    }

    /// Reads conversation pages from a committed read-only snapshot of an idle dormant agent
    /// without waking its OS thread, creating a `-wal` file, or replaying its journal and books.
    /// Returns `None` if the agent is awake, opening, missing metadata, needs a first-time helper
    /// chat mark, or wakes concurrently while reading (falling back cleanly to the live actor).
    async fn read_dormant_log<T: Send + 'static>(
        &self,
        which: Which,
        read: impl FnOnce(
            &dyn clarp_ports::log::AgentLog,
            &clarp_actor::DormantLogMeta,
            u64,
            Which,
        ) -> Result<T, ActorError>
        + Send
        + 'static,
    ) -> Option<T> {
        let (view, engine, dir, codecs, meta) = {
            let view = self.view.borrow().clone();
            if view.broken.is_some()
                || view.glanced
                || view.status.live.is_some()
                || !view.status.waiting.is_empty()
            {
                return None;
            }
            let slot = self.slot.lock().unwrap_or_else(PoisonError::into_inner);
            let ChannelState::Dormant(dormant) = &*slot else {
                return None;
            };
            let meta = dormant.dormant_log.as_ref()?;
            if which.is_helper_chat() && !meta.helper_chat_marked {
                return None;
            }
            (
                view,
                dormant.setup.engine.clone(),
                dormant.setup.profile.dir.clone(),
                dormant.setup.codecs.clone(),
                meta.clone(),
            )
        };
        let head_revision = view.status.head_revision;
        let effective_which = if matches!(which, Which::Chat { .. }) {
            which.of_helper(which.is_helper_chat() || meta.helper_chat_marked)
        } else {
            which
        };
        let result = crate::packed::run_heavy(move || {
            let log = engine.read_committed(&dir, codecs).ok()?;
            read(&*log, &meta, head_revision, effective_which).ok()
        })
        .await
        .flatten()?;
        if self.is_dormant() && Arc::ptr_eq(&self.view(), &view) {
            Some(result)
        } else {
            None
        }
    }

    pub async fn tail(&self, limit: usize, which: Which) -> Result<Page, Unavailable> {
        if let Some(read) = self
            .read_glance(move |actor, _| actor.tail_of(limit, actor.chat_read(which)))
            .await
        {
            return read;
        }
        if let Some(page) = self
            .read_dormant_log(which, move |log, meta, head, eff| {
                clarp_actor::dormant_tail(log, meta, head, limit, eff)
            })
            .await
        {
            return Ok(page);
        }
        self.ask(|answer| Ask::Tail {
            limit,
            which,
            answer,
        })
        .await
    }

    /// Reads the tail of a chat only if it is already awake or has read-only dormant metadata.
    /// Never spawns an agent worker thread (used by fleet-wide scans like `GET /agent-conversations`).
    pub async fn tail_without_waking(&self, limit: usize, which: Which) -> Option<Page> {
        if let Some(read) = self
            .read_glance(move |actor, _| actor.tail_of(limit, actor.chat_read(which)))
            .await
        {
            return read.ok();
        }
        if let Some(page) = self
            .read_dormant_log(which, move |log, meta, head, eff| {
                clarp_actor::dormant_tail(log, meta, head, limit, eff)
            })
            .await
        {
            return Some(page);
        }
        if self.is_dormant() {
            return None;
        }
        self.ask(|answer| Ask::Tail {
            limit,
            which,
            answer,
        })
        .await
        .ok()
    }

    pub async fn after(
        &self,
        revision: u64,
        limit: usize,
        which: Which,
    ) -> Result<Page, Unavailable> {
        if let Some(read) = self
            .read_glance(move |actor, _| actor.after_of(revision, limit, actor.chat_read(which)))
            .await
        {
            return read;
        }
        if let Some(page) = self
            .read_dormant_log(which, move |log, meta, head, eff| {
                clarp_actor::dormant_after(log, meta, head, revision, limit, eff)
            })
            .await
        {
            return Ok(page);
        }
        self.ask(|answer| Ask::After {
            revision,
            limit,
            which,
            answer,
        })
        .await
    }

    pub async fn before(
        &self,
        id: String,
        limit: usize,
        which: Which,
    ) -> Result<Option<Page>, Unavailable> {
        let asked = id.clone();
        if let Some(read) = self
            .read_glance(move |actor, _| actor.before_of(&asked, limit, actor.chat_read(which)))
            .await
        {
            return read;
        }
        let dormant_id = id.clone();
        if let Some(page) = self
            .read_dormant_log(which, move |log, meta, head, eff| {
                clarp_actor::dormant_before(log, meta, head, &dormant_id, limit, eff)
            })
            .await
        {
            return Ok(page);
        }
        self.ask(|answer| Ask::Before {
            id,
            limit,
            which,
            answer,
        })
        .await
    }

    /// Sets the agent's own label for what it is busy with beyond its turns.
    pub async fn label(&self, text: String) -> Result<(), Unavailable> {
        self.ask(|answer| Ask::Label { text, answer }).await
    }

    /// Takes back the agent's label that outlived its time, if it is still the one set at
    /// `set_at_ms`. Answers whether it was taken back.
    pub async fn retire_label(&self, set_at_ms: i64) -> Result<bool, Unavailable> {
        self.ask(|answer| Ask::RetireLabel { set_at_ms, answer })
            .await
    }

    /// Asks something of one of the agent's background jobs.
    pub async fn job(
        &self,
        command: JobCommand,
    ) -> Result<Result<JobChange, JobRefusal>, Unavailable> {
        self.job_with_origin(command, None).await
    }

    pub async fn job_with_origin(
        &self,
        command: JobCommand,
        origin: Option<clarp_kernel::provider_tasks::RegistrationOrigin>,
    ) -> Result<Result<JobChange, JobRefusal>, Unavailable> {
        self.ask(|answer| Ask::Job {
            command,
            origin,
            answer,
        })
        .await
    }

    pub async fn job_record(&self, id: String) -> Result<Option<Job>, Unavailable> {
        let dormant_hit = {
            let view = self.view.borrow().clone();
            if view.broken.is_none() && !view.glanced && self.is_dormant() {
                view.jobs.iter().find(|job| job.id == id).cloned()
            } else {
                None
            }
        };
        if let Some(job) = dormant_hit {
            return Ok(Some(job));
        }
        self.ask(|answer| Ask::JobRecord { id, answer }).await
    }
    pub async fn job_timeline(
        &self,
        id: String,
        limit: usize,
    ) -> Result<Vec<JobRecord>, Unavailable> {
        self.ask(|answer| Ask::JobTimeline { id, limit, answer })
            .await
    }

    /// One thing of the agent's conversation, by its id. `None`: there is no such thing.
    pub async fn goal_events(
        &self,
        plan: String,
        after: i64,
        limit: usize,
    ) -> Result<(Vec<clarp_kernel::goals::ledger::Event>, bool), Unavailable> {
        self.ask(|answer| Ask::GoalEvents {
            plan,
            after,
            limit,
            answer,
        })
        .await
    }

    /// The keeper's first page and bounded starting cursor come from one actor ask.
    pub async fn keeper_events(
        &self,
        plan: String,
        after: i64,
    ) -> Result<(i64, Vec<clarp_kernel::goals::ledger::Event>, bool), Unavailable> {
        self.ask(|answer| Ask::KeeperEvents {
            plan,
            after,
            answer,
        })
        .await
    }

    pub async fn row(&self, id: String) -> Result<Option<Versioned>, Unavailable> {
        let asked = id.clone();
        if let Some(read) = self.read_glance(move |actor, _| actor.row(&asked)).await {
            return read;
        }
        self.ask(|answer| Ask::Row { id, answer }).await
    }

    /// The delivery of the user sends of a page (send_delivery_state): the page's rows with
    /// theirs, and the fields of the answer, as the query asks.
    pub async fn delivery(
        &self,
        mut turns: Vec<Value>,
        query: clarp_kernel::delivery::Query,
        scope: clarp_kernel::delivery::Scope,
    ) -> Result<(Vec<Value>, serde_json::Map<String, Value>), Unavailable> {
        if self.view.borrow().broken.as_deref() == Some(OPENING) {
            let (glanced, asked, scoped) = (turns.clone(), query.clone(), scope.clone());
            if let Some(read) = self
                .read_glance(move |actor, _| {
                    let mut turns = glanced;
                    let top = actor.delivery(&mut turns, &asked, &scoped);
                    Ok((turns, top))
                })
                .await
            {
                return read;
            }
        }
        let dormant_delivery = {
            let view = self.view.borrow().clone();
            if view.broken.is_none()
                && !view.glanced
                && view.status.live.is_none()
                && view.status.waiting.is_empty()
            {
                let slot = self.slot.lock().unwrap_or_else(PoisonError::into_inner);
                match &*slot {
                    ChannelState::Dormant(dormant) => Some((
                        dormant.setup.record.agent_id.clone(),
                        view.status.stop_generation,
                    )),
                    _ => None,
                }
            } else {
                None
            }
        };
        if let Some((agent_id, stop_generation)) = dormant_delivery {
            let top = clarp_actor::dormant_delivery(
                &agent_id,
                stop_generation,
                &mut turns,
                &query,
                &scope,
            );
            return Ok((turns, top));
        }
        self.ask(|answer| Ask::Delivery {
            turns,
            query,
            scope,
            answer,
        })
        .await
    }

    /// The revision the agent's conversation had at a time: what is newer than it
    /// ([`Self::after`]) is what was written after that time.
    pub async fn revision_at(&self, ts_ms: i64) -> Result<u64, Unavailable> {
        self.ask(|answer| Ask::RevisionAt { ts_ms, answer }).await
    }

    /// Takes the agent's next line to be said and says whether it answers the owner.
    pub(crate) async fn claim_line(&self) -> Result<Option<ClaimedLine>, Unavailable> {
        self.ask(|answer| Ask::ClaimLine { answer }).await
    }

    /// Writes that a line that was taken has a clip. Answers whether it was still the
    /// taker's line.
    pub fn line_begun(
        &self,
        id: String,
        clip: (u64, String),
        asked: (String, String),
        event_id: Option<u64>,
    ) -> impl Future<Output = Result<bool, Unavailable>> + use<> {
        // Enqueue before the Herald can release this clip. Waiting for the write
        // must not hold the Herald lock.
        let (answer, reply) = oneshot::channel();
        let queued = self.enqueue(Ask::LineBegun {
            id,
            clip,
            asked,
            event_id,
            answer,
        });
        async move {
            queued?;
            reply
                .await
                .map_err(|_| Unavailable::new("the agent did not answer".into()))?
        }
    }

    /// Writes how a line that was taken ended. Answers whether it was still the taker's.
    pub async fn line_ended(
        &self,
        id: String,
        clip: Option<u64>,
        outcome: Result<Spoke, String>,
    ) -> Result<bool, Unavailable> {
        self.ask(|answer| Ask::LineEnded {
            id,
            clip,
            outcome,
            answer,
        })
        .await
    }

    /// Records the announcement through its agent's writer after publishing it.
    pub fn line_announced(&self, clip: u64, event_id: u64, across: bool) {
        let (answer, _) = oneshot::channel();
        let _ = self.enqueue(Ask::LineAnnounced {
            clip,
            event_id,
            across,
            answer,
        });
    }

    pub(crate) fn mirror_playback(&self, book: Arc<Receipts>) {
        self.send_if_running(Ask::MirrorPlayback(book));
    }

    /// What the agent is doing, as it last said.
    /// Asks something of the agent's artifacts. The inner error is what the rules refuse.
    pub async fn artifact(&self, want: Want) -> Result<Result<Done, Refused>, Unavailable> {
        let want = Box::new(want);
        self.ask(|answer| Ask::Artifact { want, answer }).await
    }

    /// Gives the agent the library it had where it comes from. The inner error is an
    /// artifact that cannot be taken.
    pub async fn take_library(
        &self,
        artifacts: Vec<(Value, Vec<Value>)>,
    ) -> Result<Result<usize, String>, Unavailable> {
        self.ask(|answer| Ask::TakeLibrary { artifacts, answer })
            .await
    }

    /// Holds the agent's mailbox: nothing starts by itself until it is resumed.
    pub async fn hold(&self, by: Control) -> Result<(), Unavailable> {
        self.ask(|answer| Ask::Hold { by, answer }).await
    }

    /// Gives the agent the plans it had where it comes from. The inner error is a plan
    /// that cannot be taken.
    pub(crate) async fn take_plans(
        &self,
        source: String,
        plans: Vec<crate::edge::MovedPlan>,
    ) -> Result<Result<usize, String>, Unavailable> {
        self.ask(|answer| Ask::TakePlans {
            source,
            plans,
            answer,
        })
        .await
    }

    /// Writes a file the agent published into its log. Its bytes are kept already.
    pub async fn publish(&self, asset: Asset) -> Result<(), Unavailable> {
        self.ask(|answer| Ask::Publish {
            assets: vec![asset],
            answer,
        })
        .await
    }

    pub(crate) async fn publish_portraits(&self, assets: [Asset; 2]) -> Result<(), Unavailable> {
        self.ask(|answer| Ask::Publish {
            assets: Vec::from(assets),
            answer,
        })
        .await
    }

    /// Answers the goal tool from this agent's goals.
    pub(crate) async fn bookkeeping(
        &self,
        cmd: crate::bookkeeping::Command,
    ) -> Result<ToolAnswer, Unavailable> {
        self.ask(|answer| Ask::Bookkeeping { cmd, answer }).await
    }

    pub async fn goal(&self, ask: goaltool::Ask) -> Result<ToolAnswer, Unavailable> {
        self.goal_as(ask, GoalCaller::Default).await
    }
    pub async fn goal_as(
        &self,
        ask: goaltool::Ask,
        caller: GoalCaller,
    ) -> Result<ToolAnswer, Unavailable> {
        self.ask(|answer| Ask::Goal {
            ask,
            caller,
            answer,
        })
        .await
    }

    /// Reads the agent's full plan list, lazily waking a dormant agent only when its cached
    /// `GoalBook` is dehydrated or uninitialized (`glanced`).
    pub async fn goal_list(&self, now_ms: i64) -> Result<Value, Unavailable> {
        let view = self.view();
        if view.broken.is_some()
            || (!view.glanced && (view.books.goals.is_empty() || !view.books.goals.is_dehydrated()))
        {
            return Ok(view.books.goals.list(now_ms));
        }
        self.ask(|answer| Ask::GoalList { now_ms, answer }).await
    }

    /// Reads the agent's active or paused plan for client display, lazily waking a dormant agent
    /// only when it has an active/paused plan whose cached `GoalBook` is dehydrated (or `glanced`).
    pub async fn goal_show_for_client(&self, now_ms: i64) -> Result<Value, Unavailable> {
        let view = self.view();
        if view.broken.is_some()
            || (!view.glanced
                && (!view.books.goals.has_active_or_paused()
                    || !view.books.goals.active_or_paused_needs_hydration()))
        {
            return Ok(view.books.goals.show_for_client(now_ms));
        }
        self.ask(|answer| Ask::GoalShowForClient { now_ms, answer })
            .await
    }

    /// Reads one full plan by id, lazily waking a dormant agent only when it owns that plan and
    /// its cached `GoalBook` is dehydrated (or `glanced`).
    pub async fn goal_get(
        &self,
        plan_id: String,
        now_ms: i64,
    ) -> Result<Option<Value>, Unavailable> {
        let view = self.view();
        if view.broken.is_some()
            || (!view.glanced
                && (view.books.goals.plan(&plan_id).is_none()
                    || !view.books.goals.plan_needs_hydration(&plan_id)))
        {
            return Ok(view.books.goals.get(&plan_id, now_ms));
        }
        self.ask(|answer| Ask::GoalGet {
            plan_id,
            now_ms,
            answer,
        })
        .await
    }

    /// Reads one version of a goal's document, lazily waking a dormant agent only when it owns
    /// that plan and its cached documents are dehydrated (or `glanced`).
    pub async fn goal_read_document(
        &self,
        plan_id: String,
        name: String,
        revision: Option<i64>,
    ) -> Result<Result<Value, String>, Unavailable> {
        let view = self.view();
        if view.broken.is_some()
            || (!view.glanced
                && (view.books.goals.plan(&plan_id).is_none()
                    || !view.books.goals.documents_are_dehydrated()))
        {
            return Ok(view
                .books
                .goals
                .read(&plan_id, &name, revision)
                .map_err(|why| why.to_string()));
        }
        self.ask(|answer| Ask::GoalReadDocument {
            plan_id,
            name,
            revision,
            answer,
        })
        .await
    }

    pub fn view(&self) -> Arc<View> {
        self.view.borrow().clone()
    }

    /// Reads the cached `View` and current dormancy state without ever waking a dormant worker.
    pub fn peek_dormant_or_running<T>(&self, read: impl FnOnce(&View, bool) -> T) -> T {
        let view = self.view.borrow().clone();
        let dormant = self.is_dormant();
        read(&view, dormant)
    }

    /// Returns the agent's cached `Books` when its authoritative `View` is already loaded
    /// (whether running or parked in `Dormant`), without waking a dormant worker thread.
    pub fn books_if_loaded(&self) -> Option<Arc<Books>> {
        let view = self.view.borrow().clone();
        (view.broken.is_none() && !view.glanced).then(|| view.books.clone())
    }

    /// Tells the agent's thread what the agent now is: its name, whether it is muted or put
    /// away, its model. Does not wait; `taken` is done when the thread has it.
    pub fn amended(&self, record: AgentRecord, taken: oneshot::Sender<()>) {
        // Restore (unarchive) wakes a dormant agent; edits to an already-dormant archived agent
        // update its stored setup in place without spawning an OS thread.
        if record.archived_at_ms.is_none() {
            let _ = self.send_or_wake(Ask::Amended {
                record: Box::new(record),
                taken,
            });
            return;
        }
        let mut slot = self.slot.lock().unwrap_or_else(PoisonError::into_inner);
        match &mut *slot {
            ChannelState::Running(tx) => {
                let _ = tx.send(Ask::Amended {
                    record: Box::new(record),
                    taken,
                });
            }
            ChannelState::Dormant(dormant) => {
                let (reopen, _, _, _) = apply_record_to_setup(&mut dormant.setup, record);
                if reopen {
                    dormant.books = None;
                }
                let _ = taken.send(());
            }
            ChannelState::Closed => {}
        }
    }

    /// Tells the agent's thread that the login of its tool has changed. Does not wait.
    pub fn login_changed(&self) {
        self.send_if_running(Ask::LoginChanged);
    }

    /// What a terminal on the agent's own tool is started with.
    pub async fn terminal_facts(&self) -> Result<TerminalFacts, Unavailable> {
        self.ask(|answer| Ask::TerminalFacts { answer }).await
    }

    /// Tells the agent's thread that a terminal on its tool was opened, or closed. Does
    /// not wait.
    pub async fn open_terminal(&self) -> Result<TerminalLease, Unavailable> {
        self.ask(|answer| Ask::OpenTerminal { answer }).await
    }

    /// Tells the agent's thread that nothing of its tool may run for a while: the account
    /// is out, and another is about to be put in place. Does not wait.
    pub fn stop_for_an_account(&self) {
        self.send_if_running(Ask::AccountStop);
    }

    /// Tells the agent's thread that its turn, which waited for an account, is taken up.
    /// Does not wait.
    pub fn account_back(&self) {
        self.send_if_running(Ask::AccountBack);
    }

    /// Tells the agent's thread that its turn waits for an account that serves its model,
    /// while the account now active serves the other turns of the tool. Does not wait.
    pub fn account_held(&self) {
        self.send_if_running(Ask::AccountHeld);
    }

    /// Tells the agent's thread that its turn, which waited for an account whose plan
    /// offers its model, ends: there is none. Does not wait.
    pub fn account_end(&self) {
        self.send_if_running(Ask::AccountEnd);
    }

    /// Has fields put on an item of what is shown of the agent's turn: the explanation of
    /// a tool's use on its row. Does not wait.
    pub fn explained(&self, item: String, fields: Value) {
        self.send_if_running(Ask::Explained { item, fields });
    }

    /// The fleet is a serial worker. Wait for the principal's mailbox reply before
    /// releasing any reservation. The actor never asks the fleet to handle this command.
    pub(crate) fn delegation(
        &self,
        command: DelegationCommand,
    ) -> Result<DelegationState, Unavailable> {
        self.delegation_reply(command)?
    }
    /// A mailbox timeout is distinct from a refusal returned by the actor.
    /// Do not undo a START that might still be executing.
    pub(crate) fn delegation_reply(
        &self,
        command: DelegationCommand,
    ) -> Result<Result<DelegationState, Unavailable>, Unavailable> {
        // Three seconds allows a durable append while bounding how long this
        // single fleet worker can delay unrelated requests per mailbox ask.
        self.enqueue_delegation(command)?
            .recv_timeout(Duration::from_secs(3))
            .map_err(|e| Unavailable::new(format!("delegation mailbox unavailable: {e}")))
    }
    pub(crate) fn enqueue_delegation(
        &self,
        command: DelegationCommand,
    ) -> Result<mpsc::Receiver<Result<DelegationState, Unavailable>>, Unavailable> {
        let (answer, reply) = mpsc::channel();
        self.enqueue(Ask::Delegation { command, answer })?;
        Ok(reply)
    }

    /// Ends the agent's thread, waiting for it no longer than `within`. Its turn, if one runs,
    /// is not touched. Every attempt waits on the same reply, including after a timeout.
    pub fn close(&self, within: Duration) -> bool {
        let mut state = self.close.lock();
        if matches!(*state, Closing::Open | Closing::Preparing) {
            let running = {
                let mut slot = self.slot.lock().unwrap_or_else(PoisonError::into_inner);
                match &*slot {
                    ChannelState::Running(tx) => Some(tx.clone()),
                    ChannelState::Dormant(_) | ChannelState::Closed => {
                        *slot = ChannelState::Closed;
                        None
                    }
                }
            };
            let Some(tx) = running else {
                *state = Closing::Closed;
                self.close.changed.notify_all();
                return true;
            };
            *state = Closing::Requested;
            // A failed send drops the reply and takes the lock to mark the thread closed.
            drop(state);
            let _ = tx.send(Ask::Close(CloseReply(self.close.clone())));
            state = self.close.lock();
        }
        let (state, _) = self
            .close
            .changed
            .wait_timeout_while(state, within, |state| *state == Closing::Requested)
            .unwrap_or_else(PoisonError::into_inner);
        *state == Closing::Closed
    }
}

/// What an agent that has never run a turn is doing: nothing, and nothing waits.
pub(crate) fn never_ran() -> Status {
    Status {
        moved: None,
        live: None,
        last: None,
        interrupted_since_ms: None,
        waiting: Vec::new(),
        queue_depth: 0,
        listed_queue_depth: 0,
        paused: false,
        queue_revision: 0,
        stop_generation: 0,
        head_revision: 0,
        backend_session: None,
        label: String::new(),
        label_at_ms: None,
        resting: None,
        context_tokens: None,
        last_compaction: None,
        completed_at_ms: None,
        answered_by: None,
        arrived: false,
        note: None,
    }
}

/// Starts an agent's thread. The agent is opened on that thread, not here.
pub fn spawn(setup: Setup) -> AgentHandle {
    let (handle, unopened) = prepare(setup);
    unopened.begin();
    handle
}

/// An agent whose handle is there and whose thread is not started yet: what is asked of it
/// waits in its mailbox, as for any agent still being opened (issue 935).
pub struct Unopened {
    worker: Worker,
    rx: mpsc::Receiver<Ask>,
}

impl Unopened {
    /// Starts the agent's thread, which reads it and then opens it.
    pub fn begin(self) {
        let Self { worker, rx } = self;
        let name = format!("agent-{}", worker.setup.record.session);
        let spawned = std::thread::Builder::new()
            .name(name)
            .spawn(move || worker.run(&rx));
        if let Err(error) = spawned {
            eprintln!("clarp-host: an agent's thread could not be started: {error}");
        }
    }

    /// Sort key for boot opening: non-janitors before janitors, newest `log.db` mtime first,
    /// breaking ties by newest `created_at_ms`.
    pub(crate) fn boot_sort_key(&self) -> (bool, std::cmp::Reverse<u64>, std::cmp::Reverse<i64>) {
        let log_mtime_ms = std::fs::metadata(self.worker.setup.profile.dir.join("log.db"))
            .and_then(|meta| meta.modified())
            .ok()
            .and_then(|modified| modified.duration_since(std::time::UNIX_EPOCH).ok())
            .map_or(0, |dur| u64::try_from(dur.as_millis()).unwrap_or(u64::MAX));
        (
            self.worker.setup.record.is_janitor,
            std::cmp::Reverse(log_mtime_ms),
            std::cmp::Reverse(self.worker.setup.record.created_at_ms),
        )
    }

    /// Marks the initial read-only glance absent upfront so early boot requests queue directly
    /// onto the agent's mailbox while the bounded boot opener opens its log directly.
    pub(crate) fn clear_glance(&self) {
        self.worker.glance.set(None);
    }

    /// Phase 1 fast path: if this agent has a valid persisted `boot-view.json`, publishes its
    /// authoritative `View` and parks it straight into [`ChannelState::Dormant`] without opening
    /// `log.db`. Returns `None` if handled, or `Some(self)` on cache miss for Phase 2.
    pub(crate) fn try_fast_boot_cached(self) -> Option<Self> {
        let Self { mut worker, rx } = self;
        worker.glance_read = true;
        worker.glance.set(None);
        let slot = worker.slot.clone();
        let close = worker.close.clone();
        let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(move || match worker
            .try_boot_from_cached_view(&rx)
        {
            FastBoot::Parked => None,
            FastBoot::Spawn(stay, pending_ask) => {
                stay.spawn_worker(rx, None, pending_ask.map(|ask| *ask));
                None
            }
            FastBoot::Miss(worker) => Some(Self {
                worker: *worker,
                rx,
            }),
        }));
        match outcome {
            Ok(miss) => miss,
            Err(_) => {
                let mut state = close.lock();
                *slot.lock().unwrap_or_else(PoisonError::into_inner) = ChannelState::Closed;
                *state = Closing::Closed;
                close.changed.notify_all();
                None
            }
        }
    }

    /// Phase 2 boot path for agents that missed `boot-view.json`: opens `log.db` on a shared
    /// boot opener thread, parking idle agents straight into [`ChannelState::Dormant`] without
    /// spawning a dedicated OS thread or leaving their SQLite `log.db` open.
    pub(crate) fn open_for_boot_uncached(self, warm_budget: &AtomicUsize) {
        let Self { worker, rx } = self;
        let slot = worker.slot.clone();
        let close = worker.close.clone();
        let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(move || {
            worker.boot_open_uncached(rx, warm_budget);
        }));
        if outcome.is_err() {
            let mut state = close.lock();
            *slot.lock().unwrap_or_else(PoisonError::into_inner) = ChannelState::Closed;
            *state = Closing::Closed;
            close.changed.notify_all();
        }
    }
}

/// Creates a handle for an archived agent without spawning an OS thread or opening its log.
/// The first active request (conversation read, send, restore, ...) lazily wakes a worker thread,
/// which retires back to dormant state once idle if the agent remains archived.
pub fn dormant(setup: Setup) -> AgentHandle {
    let (view_tx, view) = watch::channel(Arc::new(View {
        team_activity_ms: setup.record.created_at_ms,
        last_real_message_ms: 0,
        native_goal: None,
        latest_turn_start: 0,
        latest_turn_activity: None,
        stalled_since: None,
        status: never_ran(),
        newest: None,
        visible_previews: Default::default(),
        working: None,
        can_leave_note: false,
        ended: None,
        finished: None,
        backend: setup.backend.id(),
        jobs: Vec::new(),
        provider_mirrors: BTreeMap::new(),
        provider_bindings: Vec::new(),
        books: Arc::default(),
        speech: Arc::default(),
        broken: None,
        owner_waits: Default::default(),
        glanced: true,
    }));
    let glance = Arc::new(GlanceSlot(watch::Sender::new(Glanced::Gone)));
    let route = Arc::new(tokio::sync::Mutex::new(true));
    let slot = Arc::new(Mutex::new(ChannelState::Dormant(Box::new(Dormant {
        setup,
        view_tx,
        books: None,
        dormant_log: None,
        experience_quiet_since_ms: None,
    }))));
    AgentHandle {
        slot,
        view,
        close: Arc::default(),
        alive: Arc::new(AtomicI64::new(0)),
        glance,
        route,
        log_maintenance: Arc::default(),
    }
}

/// An agent's handle, and its thread to be started.
pub fn prepare(setup: Setup) -> (AgentHandle, Unopened) {
    let (tx, rx) = mpsc::channel();
    let idle = never_ran();
    let (view_tx, view) = watch::channel(Arc::new(View {
        team_activity_ms: setup.record.created_at_ms,
        last_real_message_ms: 0,
        native_goal: None,
        latest_turn_start: 0,
        latest_turn_activity: None,
        stalled_since: None,
        status: idle,
        newest: None,
        visible_previews: Default::default(),
        working: None,
        can_leave_note: false,
        ended: None,
        finished: None,
        backend: setup.backend.id(),
        jobs: Vec::new(),
        provider_mirrors: BTreeMap::new(),
        provider_bindings: Vec::new(),
        books: Arc::default(),
        speech: Arc::default(),
        broken: Some(OPENING.to_string()),
        owner_waits: Default::default(),
        glanced: false,
    }));
    let alive = Arc::new(AtomicI64::new(0));
    let glance: Arc<GlanceSlot> = Arc::default();
    let route: Arc<tokio::sync::Mutex<bool>> = Arc::default();
    let close: Arc<CloseState> = Arc::default();
    let log_maintenance: Arc<Mutex<()>> = Arc::default();
    let slot = Arc::new(Mutex::new(ChannelState::Running(tx.clone())));
    let retire_at = idle_retire_for(&setup.record);
    let worker = Worker::new(
        setup,
        tx,
        view_tx,
        slot.clone(),
        close.clone(),
        alive.clone(),
        glance.clone(),
        route.clone(),
        log_maintenance.clone(),
        false,
        retire_at,
    );
    let handle = AgentHandle {
        slot,
        view,
        close,
        alive,
        glance,
        route,
        log_maintenance,
    };
    (handle, Unopened { worker, rx })
}

enum QueueEdit {
    Edited {
        item: Waiting,
        text: String,
    },
    Deleted(Waiting),
    /// A waiting message was changed in a way the queue's own events do not name: whether it
    /// is answered aloud, by a Send now that had to wait.
    Changed,
}

struct Worker {
    native: native_goal::Native,
    /// The attempt the Claude lane did not take: it runs in a process of its own.
    claude_bypass: Option<(TurnId, u32)>,
    /// The Codex chat attempt that found no lane place free: it runs in a process of its own.
    codex_bypass: Option<(TurnId, u32)>,
    /// The last turn of a tool that steers on a lane which was launched in a process of its
    /// own instead (an exec turn, a turn on its own server): it takes no steered words.
    exec_turn: Option<TurnId>,
    /// The owner's messages that wait to be read into the running turn once it can take them
    /// ([`Worker::steer_when_can`]).
    steer_pending: Vec<(TurnId, TurnId)>,
    /// The attempt the Muse lane gave back: it runs on exec.
    muse: muse_lane::State,
    /// The agent's OpenCode lane, for an agent of OpenCode or DeepSeek (issue 763).
    opencode: opencode_lane::OpenCode,
    setup: Setup,
    actor: Option<Actor>,
    /// The way to this thread, for the turns' threads.
    tx: mpsc::Sender<Ask>,
    view: watch::Sender<Arc<View>>,
    /// What the clients were last told, so that only a change is told.
    told: Option<Status>,
    /// How the agent stood at each point where its live turn moved on to something else
    /// since the clients were last told, in order: told before the state it is in now.
    passed: Vec<Status>,
    /// The launch of an attempt that waits for an account: carried out when the pool of the
    /// tool's accounts takes the turn up.
    held: Option<Box<ShimOrder>>,
    /// Socket requests from this agent are written in the order it accepted them.
    followups: Option<mpsc::Sender<(PathBuf, clarp_actor::Steering)>>,
    /// The turn the pool was last told of.
    pooled: Option<TurnId>,
    /// How many terminals are open on the agent's own tool.
    terminals: usize,
    /// The launch of an attempt that waits for those terminals to be closed.
    behind_terminal: Option<Box<ShimOrder>>,
    /// The launches of this agent's turns whose shims are starting: a Stop of one of those
    /// turns is carried out by its launch.
    launches: launcher::Launches,
    /// Its user let the mailbox go a moment ago: the clients are told so in a word of its
    /// own. A hold that ended because the last thing it held went to run is told with the
    /// news of that turn.
    let_go_by_hand: bool,
    /// The edit or withdrawal committed by the request this worker is handling.
    queue_edit: Option<QueueEdit>,
    /// Whether the owner's setting runs the chat turns of this agent's tool on its lane, as it
    /// was read for the running turn: a lane's turn is told whether it can be steered by it
    /// (issue 867), and the file is read once a turn for that, not at every window.
    lane_word: Option<(TurnId, bool)>,
    /// Commands that could change the selected turns while a consume verdict is uncertain.
    takeover_wait: VecDeque<Ask>,
    /// The newest row of the conversation.
    newest: Option<Versioned>,
    listed_preview: Option<Versioned>,
    visible_previews: (Option<Versioned>, Option<Versioned>),
    /// How the last turn ended.
    ended: Option<TurnEnd>,
    /// What the agent last finished for its user, as the view shows it.
    finished: Option<Arc<Value>>,
    transcript_sent: Option<Instant>,
    /// The conversation and head revision the last "the conversation changed" told: where the
    /// rows the next one stands for begin (`rows_from`, feature `events_rows`, issue 879).
    transcript_told: Option<(String, u64)>,
    helper_change_session: Option<String>,
    /// When a held-back "the conversation changed" is to be sent.
    transcript_due: Option<Instant>,
    /// The revision of each job the clients were last told.
    jobs_told: BTreeMap<String, (u64, String)>,
    /// The ends of jobs the owner was notified of, by their notification's id.
    jobs_alerted: BTreeSet<String>,
    /// When this thread began: what ended before it was told by an earlier one.
    born_ms: i64,
    /// When the running jobs were last looked at.
    jobs_checked: Instant,
    helper_rows: clarp_actor::helper_cells::HelperRows,
    helper_source: Option<Box<crate::helper_source::HelperSource>>,
    helper_clock: crate::helper_source::RefreshClock,
    provider_requested: bool,
    provider_retry_at: Option<Instant>,
    /// The agent's checks of the network: one at a time.
    network_checks: Arc<crate::network::Checks>,
    historical_reading: bool,
    historical_sources: BTreeMap<String, Box<crate::helper_source::HelperSource>>,
    helper_generation: u64,
    helper_owner: Option<(String, String)>,
    /// When the goals were last looked at, on the Host's clock. A goal that was due then and
    /// woke nobody is looked at again when something happens, not when the time comes.
    goals_looked_at: i64,
    /// The agent's books as they were last published: written anew when one of them changes.
    books: Arc<Books>,
    /// What the agent says aloud, as it was last published. A week of lines at most: it is
    /// written anew whenever a line changes, which is a few times for every line.
    speech: Arc<SpeechBook>,
    /// A receipt is waiting to be copied after the speech already in the agent's log.
    playback_to_mirror: Option<Arc<Receipts>>,
    /// Each artifact as the clients were last told of it.
    artifacts_told: BTreeMap<String, ToldArtifact>,
    /// The two clocks as they were read together last: what tells a sleep of the machine.
    clock_seen: (Instant, i64),
    stall: Stall,
    /// The running turn's last sign of life, shared with the agent's handle.
    alive: Arc<AtomicI64>,
    /// Where the agent's glance is kept while it is opened, shared with its handle.
    glance: GlanceProducer,
    /// Where a plain send of the owner's goes, shared with its handle.
    route: Arc<tokio::sync::Mutex<bool>>,
    /// Shared channel slot with [`AgentHandle`] so an idle archived worker can retire cleanly
    /// back to dormant state without losing concurrent asks.
    slot: Arc<Mutex<ChannelState>>,
    /// Shared close state with [`AgentHandle`], always locked before `slot`.
    close: Arc<CloseState>,
    /// Shared maintenance barrier with [`AgentHandle`] so waking waits for any in-flight dormant
    /// hygiene compaction before opening `log.db`.
    log_maintenance: Arc<Mutex<()>>,
    /// When an idle worker (archived or active) may retire its OS thread back to dormant state.
    idle_retire_at: Option<Instant>,
    /// Clears speech counts whenever this worker leaves (close, retirement, or panic).
    _speaks_guard: SpeaksGuard,
    /// Whether the agent was read before its first opening.
    glance_read: bool,
    /// What its glance showed, while the clients may hold it: told again where its opening
    /// found it otherwise.
    glanced: Option<Status>,
    /// Wall-clock timestamp of the read-only glance, used to safely reuse glance previews on open.
    glanced_at_ms: i64,
    /// Replayed journal and book state from the read-only glance so the immediately following
    /// writable open can skip a duplicate full replay when the log tail has not moved.
    glanced_books: Option<clarp_actor::BooksSnapshot>,
}

struct SpeaksGuard {
    speaks: Speaks,
    agent_id: String,
}

impl Drop for SpeaksGuard {
    fn drop(&mut self) {
        self.speaks.counted(&self.agent_id, &[]);
    }
}

impl Worker {
    #[allow(clippy::too_many_arguments)]
    fn new(
        setup: Setup,
        tx: mpsc::Sender<Ask>,
        view: watch::Sender<Arc<View>>,
        slot: Arc<Mutex<ChannelState>>,
        close: Arc<CloseState>,
        alive: Arc<AtomicI64>,
        glance: Arc<GlanceSlot>,
        route: Arc<tokio::sync::Mutex<bool>>,
        log_maintenance: Arc<Mutex<()>>,
        glance_read: bool,
        idle_retire_at: Option<Instant>,
    ) -> Self {
        let now_ms = setup.clock.now_ms();
        let speaks_guard = SpeaksGuard {
            speaks: setup.speaks.clone(),
            agent_id: setup.record.agent_id.clone(),
        };
        Self {
            native: native_goal::Native::default(),
            claude_bypass: None,
            codex_bypass: None,
            exec_turn: None,
            steer_pending: Vec::new(),
            muse: muse_lane::State::default(),
            opencode: opencode_lane::OpenCode::default(),
            setup,
            actor: None,
            tx,
            view,
            told: None,
            passed: Vec::new(),
            held: None,
            followups: None,
            pooled: None,
            terminals: 0,
            behind_terminal: None,
            launches: launcher::Launches::default(),
            let_go_by_hand: false,
            queue_edit: None,
            lane_word: None,
            takeover_wait: VecDeque::new(),
            newest: None,
            listed_preview: None,
            visible_previews: Default::default(),
            ended: None,
            finished: None,
            transcript_sent: None,
            transcript_told: None,
            helper_change_session: None,
            transcript_due: None,
            jobs_told: BTreeMap::new(),
            jobs_alerted: BTreeSet::new(),
            born_ms: now_ms,
            helper_rows: Default::default(),
            helper_source: Some(Default::default()),
            helper_clock: Default::default(),
            provider_requested: false,
            provider_retry_at: None,
            network_checks: Arc::default(),
            historical_reading: false,
            historical_sources: BTreeMap::new(),
            helper_generation: 0,
            helper_owner: None,
            jobs_checked: Instant::now(),
            goals_looked_at: 0,
            books: Arc::default(),
            speech: Arc::default(),
            playback_to_mirror: None,
            artifacts_told: BTreeMap::new(),
            clock_seen: (Instant::now(), now_ms),
            stall: Stall::default(),
            alive,
            glance: GlanceProducer(glance),
            route,
            slot,
            close,
            log_maintenance,
            idle_retire_at,
            _speaks_guard: speaks_guard,
            glance_read,
            glanced: None,
            glanced_at_ms: 0,
            glanced_books: None,
        }
    }
}

#[derive(Default)]
struct Stall {
    queue_revision: Option<u64>,
    oldest_user: Option<i64>,
    due: Option<i64>,
    since: Option<i64>,
}

/// Applies a fleet record amendment onto [`Setup`], shared between live workers and dormant
/// archived agents. Returns `(reopen_actor, model, effort, told)`.
fn apply_record_to_setup(
    setup: &mut Setup,
    record: AgentRecord,
) -> (
    bool,
    Option<String>,
    Option<String>,
    Option<clarp_kernel::told::Told>,
) {
    let (model, effort) = (non_empty(&record.model), non_empty(&record.effort));
    let told = Some(setup.telling.of(&record));
    setup.profile.model.clone_from(&model);
    setup.profile.effort.clone_from(&effort);
    setup.profile.told.clone_from(&told);
    let was = &setup.record;
    let another = record.backend != was.backend;
    let moved = record.cwd != was.cwd || record.conversation_id != was.conversation_id;
    let rebound = (record.codex_home != was.codex_home
        || record.codex_provider != was.codex_provider
        || record.agy_home != was.agy_home
        || record.agy_provider != was.agy_provider)
        && !another;
    let mut reopen = false;
    if let Some(backend) = clarp_backend::by_id(&record.backend).filter(|_| another) {
        setup.backend = match crate::fleet::backend_of(&record) {
            Ok(bound) => bound,
            Err(why) => {
                eprintln!("clarp-host: {why}; it starts no turn until it is put right");
                backend
            }
        };
        reopen = true;
    }
    if rebound {
        match crate::fleet::backend_of(&record) {
            Ok(backend) => setup.backend = backend,
            Err(why) => eprintln!("clarp-host: {why}; it starts no turn until it is put right"),
        }
        reopen = true;
    }
    if moved {
        setup.profile.cwd = std::path::PathBuf::from(&record.cwd);
        setup
            .profile
            .conversation_id
            .clone_from(&record.conversation_id);
        reopen = true;
    }
    setup.record = record;
    (reopen, model, effort, told)
}

/// The view the owner reads this agent's chat in, by the setting kept with the queue.
fn chat_view(setup: &Setup) -> clarp_kernel::chat_view::View {
    setup
        .hub
        .queue_directory()
        .as_deref()
        .map(|directory| crate::chat_view::preference(directory, &setup.record.agent_id))
        .unwrap_or_default()
}

/// The id of the message a goal's owner is woken with, from the wake's own id: it is a
/// message to the agent like any other.
fn wake_message_id(request_id: &str) -> String {
    format!("u-{request_id}")
}

/// A turn that ended, as the goals are told of it. A turn that was taken back before it
/// started is nothing the agent did.
fn seen_end(last: &Settled) -> Option<TurnSeen> {
    let (outcome, message) = match &last.outcome {
        Outcome::Completed => ("completed", String::new()),
        Outcome::Failed { reason, .. } => ("failed", reason.clone()),
        Outcome::Interrupted { reason } => ("interrupted", reason.clone()),
        Outcome::Stopped { by, .. } => ("interrupted", format!("Stopped by {by}")),
        Outcome::Withdrawn { .. } | Outcome::Replaced { .. } => return None,
    };
    Some(TurnSeen {
        outcome: outcome.to_string(),
        started: last.started_at_ms.is_some(),
        ended_at_ms: last.ended_at_ms,
        code: String::new(),
        message,
    })
}

/// What of an artifact a client is told when it changes: when it was last changed, what its
/// user did with it, and where its request or latest HTML form answer stands.
#[derive(PartialEq, Eq)]
struct ToldArtifact {
    updated_at: i64,
    by_user: [Option<i64>; 3],
    request: Option<(i64, bool)>,
    latest_html_answer: Option<(usize, bool)>,
}

fn told_artifact(artifact: &Artifact) -> ToldArtifact {
    let request = artifact
        .decision
        .as_ref()
        .map(|decision| (decision.revision, decision.delivery_pending()));
    let by_user = [
        artifact.pinned_at,
        artifact.archived_at,
        artifact.deleted_at,
    ];
    // Any form's latest answer: a render spec's held answer that goes to its agent is told too.
    let latest_html_answer = artifact
        .submissions
        .last()
        .map(|answer| (artifact.submissions.len(), answer.delivered_at.is_some()));
    ToldArtifact {
        updated_at: artifact.updated_at,
        by_user,
        request,
        latest_html_answer,
    }
}

fn kept_goal(change: &GoalChange) -> Kept<'_> {
    Kept {
        goal: Some(change),
        ..Kept::default()
    }
}

/// The artifact a plan is shown as in the apps, as a change of the plan leaves it: made
/// with the plan, under the title the plan was given, and following its state from then on.
fn plan_shown(
    actor: &Actor,
    record: &AgentRecord,
    change: &GoalChange,
    title: Option<&str>,
    now_ms: i64,
) -> Option<Artifact> {
    let maker = Maker {
        agent_id: &record.agent_id,
        session: &record.session,
        persona: &record.persona,
    };
    let mut ctx = Ctx {
        now_ms,
        token_hex: &mut ids::hex,
        // An id of twelve random bytes is nobody else's.
        taken: &|_| false,
        published: actor.media(),
        elsewhere: &|_| false,
        page: &|_| None,
    };
    let given = title.unwrap_or(&change.plan.title);
    actor
        .artifacts()
        .plan_synced(maker, &change.plan, given, title.is_some(), &mut ctx)
        .ok()
}

/// Writes a change of a goal and, with it, the artifact its plan is shown as.
fn keep_goal(
    actor: &mut Actor,
    record: &AgentRecord,
    change: &GoalChange,
    title: Option<&str>,
    author: clarp_kernel::goals::ledger::Author,
    now_ms: i64,
) -> Result<Outputs, ActorError> {
    let shown = plan_shown(actor, record, change, title, now_ms);
    let kept = Kept {
        goal: Some(change),
        author,
        artifacts: shown.as_slice(),
        ..Kept::default()
    };
    actor.keep(&kept, now_ms)
}

/// Why a goal is bound to another conversation after its tool let go of the one it was
/// bound to: the Python Host's words for it.
const CARRIED: &str = "Antigravity pruned the conversation; Clarp continued it in a new one that \
                       opens with its record of the old one";

/// Asks an agent's book of goals something, with the world around it as its actor has it.
fn with_goals<T>(
    actor: &Actor,
    now_ms: i64,
    ask: impl FnOnce(&GoalBook, &mut World<'_>) -> T,
) -> T {
    let status = actor.status();
    let jobs = actor.jobs();
    ask(
        actor.goals(),
        &mut World {
            now_ms,
            native_session: status.backend_session.as_deref().unwrap_or(""),
            queue_revision: status.queue_revision,
            token_hex: &mut ids::hex,
            has_job: &|id, generation| jobs.get(id).is_some_and(|job| job.generation == generation),
        },
    )
}

fn unavailable(error: &ActorError) -> Unavailable {
    use clarp_kernel::{agent::Refusal, journal::JournalError};
    match error {
        ActorError::Journal(JournalError::Refused(
            why @ (Refusal::Moved(_) | Refusal::AlreadyMoved(_)),
        )) => Unavailable::move_refusal(why.clone()),
        _ => Unavailable::new(error.to_string()),
    }
}

// A burst of 32 messages amortizes a forced timer turn while bounding the
// number of mailbox handlers that can run ahead of an already-due deadline.
const MAILBOX_BURST: usize = 32;

struct Mailbox<T> {
    handled: usize,
    buffered: VecDeque<T>,
}

impl<T> Default for Mailbox<T> {
    fn default() -> Self {
        Self {
            handled: 0,
            buffered: VecDeque::new(),
        }
    }
}

impl<T> Mailbox<T> {
    fn is_empty(&self) -> bool {
        self.buffered.is_empty()
    }

    fn next(
        &mut self,
        rx: &mpsc::Receiver<T>,
        due: Option<Instant>,
        now: Instant,
    ) -> Result<T, RecvTimeoutError> {
        if self.handled >= MAILBOX_BURST && due.is_some_and(|at| at <= now) {
            self.handled = 0;
            return Err(RecvTimeoutError::Timeout);
        }
        if let Some(item) = self.buffered.pop_front() {
            self.handled = (self.handled + 1).min(MAILBOX_BURST);
            return Ok(item);
        }
        let result = match due {
            Some(at) => rx.recv_timeout(at.saturating_duration_since(now)),
            None => rx.recv().map_err(|_| RecvTimeoutError::Disconnected),
        };
        match result {
            Ok(_) => self.handled = (self.handled + 1).min(MAILBOX_BURST),
            Err(_) => self.handled = 0,
        }
        result
    }

    /// Coalesces already-queued duplicate notifications matching `pred` from `rx` while
    /// preserving the exact FIFO order of all other pending requests.
    fn drain_matching(&mut self, rx: &mpsc::Receiver<T>, mut pred: impl FnMut(&T) -> bool) {
        while let Ok(item) = rx.try_recv() {
            if !pred(&item) {
                self.buffered.push_back(item);
            }
        }
    }
}

/// Sidecar cache file written beside `log.db` when a completely idle SQLite agent parks
/// cleanly into `Dormant`, allowing subsequent Host boots to populate its authoritative
/// `View` and keep it `Dormant` without opening `log.db` or replaying its journal.
const BOOT_VIEW_FILE: &str = "boot-view.json";
const BOOT_VIEW_VERSION: u32 = 2;
const LEGACY_BOOT_VIEW_VERSION: u32 = 1;

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
struct FileSig {
    len: u64,
    mtime_ns: i128,
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
struct LogStamp {
    log: FileSig,
    wal: Option<FileSig>,
}

fn file_sig_from_meta(meta: &std::fs::Metadata) -> Option<FileSig> {
    let modified = meta
        .modified()
        .ok()?
        .duration_since(std::time::UNIX_EPOCH)
        .ok()?;
    let mtime_ns = i128::try_from(modified.as_nanos()).ok()?;
    Some(FileSig {
        len: meta.len(),
        mtime_ns,
    })
}

fn file_sig(path: &std::path::Path) -> Option<FileSig> {
    let meta = std::fs::metadata(path).ok()?;
    file_sig_from_meta(&meta)
}

fn log_stamp(dir: &std::path::Path) -> Option<LogStamp> {
    let log = file_sig(&dir.join("log.db"))?;
    let wal_path = dir.join("log.db-wal");
    // A 0-byte WAL file contains zero SQLite frames (SQLite creates an empty `-wal` on any
    // WAL-mode open and leaves it behind on SIGTERM). Treating 0-byte WAL identically to
    // absent prevents read-only wakes from invalidating `boot-view.json` across restarts.
    let wal = match std::fs::metadata(&wal_path) {
        Ok(meta) if meta.len() == 0 => None,
        Ok(meta) => Some(file_sig_from_meta(&meta)?),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => None,
        Err(_) => return None,
    };
    Some(LogStamp { log, wal })
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
struct IdleStatusCache {
    moved: Option<clarp_kernel::agent_moves::Mark>,
    last: Option<Settled>,
    interrupted_since_ms: Option<i64>,
    waiting: Vec<TurnId>,
    queue_depth: usize,
    listed_queue_depth: usize,
    paused: bool,
    queue_revision: u64,
    stop_generation: u64,
    head_revision: u64,
    backend_session: Option<String>,
    label: String,
    label_at_ms: Option<i64>,
    resting: Option<clarp_kernel::agent::Rest>,
    context_tokens: Option<u64>,
    last_compaction: Option<clarp_kernel::compaction::LastCompaction>,
    completed_at_ms: Option<i64>,
    answered_by: Option<String>,
    arrived: bool,
    note: Option<clarp_kernel::agent::Note>,
}

impl IdleStatusCache {
    fn from_status(status: &Status) -> Option<Self> {
        if status.live.is_some() {
            return None;
        }
        Some(Self {
            moved: status.moved.clone(),
            last: status.last.clone(),
            interrupted_since_ms: status.interrupted_since_ms,
            waiting: status.waiting.clone(),
            queue_depth: status.queue_depth,
            listed_queue_depth: status.listed_queue_depth,
            paused: status.paused,
            queue_revision: status.queue_revision,
            stop_generation: status.stop_generation,
            head_revision: status.head_revision,
            backend_session: status.backend_session.clone(),
            label: status.label.clone(),
            label_at_ms: status.label_at_ms,
            resting: status.resting,
            context_tokens: status.context_tokens,
            last_compaction: status.last_compaction.clone(),
            completed_at_ms: status.completed_at_ms,
            answered_by: status.answered_by.clone(),
            arrived: status.arrived,
            note: status.note.clone(),
        })
    }

    fn into_status(self) -> Status {
        Status {
            moved: self.moved,
            live: None,
            last: self.last,
            interrupted_since_ms: self.interrupted_since_ms,
            waiting: self.waiting,
            queue_depth: self.queue_depth,
            listed_queue_depth: self.listed_queue_depth,
            paused: self.paused,
            queue_revision: self.queue_revision,
            stop_generation: self.stop_generation,
            head_revision: self.head_revision,
            backend_session: self.backend_session,
            label: self.label,
            label_at_ms: self.label_at_ms,
            resting: self.resting,
            context_tokens: self.context_tokens,
            last_compaction: self.last_compaction,
            completed_at_ms: self.completed_at_ms,
            answered_by: self.answered_by,
            arrived: self.arrived,
            note: self.note,
        }
    }
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
struct BootViewCache {
    version: u32,
    stamp: LogStamp,
    backend: String,
    conversation_id: String,
    cwd: String,
    is_janitor: bool,
    hides_coordination: bool,
    team_activity_ms: i64,
    last_real_message_ms: i64,
    latest_turn_start: i64,
    latest_turn_activity: Option<i64>,
    status: IdleStatusCache,
    newest: Option<Versioned>,
    visible_previews: (Option<Versioned>, Option<Versioned>),
    ended: Option<TurnEnd>,
    finished: Option<Value>,
    jobs: Vec<Job>,
    provider_mirrors: BTreeMap<String, Option<String>>,
    provider_bindings: Vec<(String, Option<i64>, Option<i64>)>,
    artifacts: Vec<Artifact>,
    goals: clarp_kernel::goals::GoalBookSnapshot,
    media: Vec<Asset>,
    speech: Vec<SpokenLine>,
    owner_waits_ahead: usize,
    #[serde(default)]
    dormant_log: Option<clarp_actor::DormantLogMeta>,
    #[serde(default)]
    experience_quiet_since_ms: Option<i64>,
}

struct LoadedBootView {
    view: Arc<View>,
    dormant_log: Option<clarp_actor::DormantLogMeta>,
    experience_quiet_since_ms: Option<i64>,
}

#[allow(clippy::too_many_arguments)]
fn persist_boot_view(
    dir: &std::path::Path,
    backend: &str,
    conversation_id: &str,
    cwd: &str,
    is_janitor: bool,
    hides_coordination: bool,
    view: &View,
    dormant_log: Option<clarp_actor::DormantLogMeta>,
    experience_quiet_since_ms: Option<i64>,
) {
    if view.broken.is_some()
        || view.glanced
        || view.native_goal.is_some()
        || view.stalled_since.is_some()
        || view.working.is_some()
        || view.owner_waits.steer.is_some()
        || view.owner_waits.after_turn.is_some()
        || view.owner_waits.take_over.is_some()
        || view.jobs.iter().any(|job| job.status.is_active())
        || view.speech.has_active()
        || view.books.goals.next_due().is_some()
        || view.books.artifacts.next_expiry().is_some()
        || view.books.artifacts.next_hold().is_some()
    {
        return;
    }
    let Some(status) = IdleStatusCache::from_status(&view.status) else {
        return;
    };
    let Some(stamp) = log_stamp(dir) else {
        return;
    };
    let cache = BootViewCache {
        version: BOOT_VIEW_VERSION,
        stamp: stamp.clone(),
        backend: backend.to_owned(),
        conversation_id: conversation_id.to_owned(),
        cwd: cwd.to_owned(),
        is_janitor,
        hides_coordination,
        team_activity_ms: view.team_activity_ms,
        last_real_message_ms: view.last_real_message_ms,
        latest_turn_start: view.latest_turn_start,
        latest_turn_activity: view.latest_turn_activity,
        status,
        newest: view.newest.clone(),
        visible_previews: view.visible_previews.clone(),
        ended: view.ended.clone(),
        finished: view.finished.as_deref().cloned(),
        jobs: view.jobs.clone(),
        provider_mirrors: view.provider_mirrors.clone(),
        provider_bindings: view.provider_bindings.clone(),
        artifacts: view.books.artifacts.artifacts().cloned().collect(),
        goals: view.books.goals.to_dormant_slim().to_snapshot(),
        media: view.books.media.assets().cloned().collect(),
        speech: view.speech.lines().to_vec(),
        owner_waits_ahead: view.owner_waits.ahead,
        dormant_log,
        experience_quiet_since_ms,
    };
    let Ok(bytes) = serde_json::to_vec(&cache) else {
        return;
    };
    static TMP_SEQ: AtomicUsize = AtomicUsize::new(0);
    let seq = TMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let tmp = dir.join(format!("{BOOT_VIEW_FILE}.tmp.{}.{seq}", std::process::id()));
    if std::fs::write(&tmp, &bytes).is_err() {
        return;
    }
    if log_stamp(dir).as_ref() == Some(&stamp) {
        if let Err(err) = std::fs::rename(&tmp, dir.join(BOOT_VIEW_FILE)) {
            drop(err);
            if let Err(rm_err) = std::fs::remove_file(&tmp) {
                drop(rm_err);
            }
        }
    } else if let Err(rm_err) = std::fs::remove_file(&tmp) {
        drop(rm_err);
    }
}

fn load_boot_view(setup: &Setup, now_ms: i64) -> Option<LoadedBootView> {
    let dir = &setup.profile.dir;
    let stamp = log_stamp(dir)?;
    let bytes = std::fs::read(dir.join(BOOT_VIEW_FILE)).ok()?;
    let cache: BootViewCache = serde_json::from_slice(&bytes).ok()?;
    let is_legacy_v1 = cache.version == LEGACY_BOOT_VIEW_VERSION;
    if (cache.version != BOOT_VIEW_VERSION && !is_legacy_v1)
        || cache.stamp != stamp
        || cache.backend != setup.record.backend
        || cache.conversation_id != setup.record.conversation_id
        || cache.cwd != setup.record.cwd
        || cache.is_janitor != setup.record.is_janitor
        || cache.hides_coordination != setup.profile.hides_coordination
    {
        return None;
    }
    let shown_since = now_ms - JOB_SHOWN_FOR_MS;
    let mut jobs: Vec<Job> = cache
        .jobs
        .into_iter()
        .filter(|job| job.status.is_active() || job.updated_at_ms >= shown_since)
        .collect();
    jobs.shrink_to_fit();
    let mut provider_bindings = cache.provider_bindings;
    provider_bindings.shrink_to_fit();
    let mut media = clarp_kernel::media::MediaBook::new();
    for asset in cache.media {
        media.apply_owned(asset);
    }
    media.shrink_to_fit();
    let loaded_goals = GoalBook::from_snapshot(cache.goals);
    let goals = if is_legacy_v1 {
        loaded_goals.to_dormant_slim()
    } else {
        loaded_goals
    };
    let books = Arc::new(Books {
        artifacts: clarp_kernel::artifacts::ArtifactBook::from_artifacts(cache.artifacts),
        goals,
        media: Arc::new(media),
    });
    let mut speech = SpeechBook::from_lines(cache.speech);
    speech.forget_before(now_ms - clarp_kernel::spoken::KEPT_FOR_MS);
    let speech = Arc::new(speech);
    let view = Arc::new(View {
        team_activity_ms: cache.team_activity_ms,
        last_real_message_ms: cache.last_real_message_ms,
        native_goal: None,
        latest_turn_start: cache.latest_turn_start,
        latest_turn_activity: cache.latest_turn_activity,
        stalled_since: None,
        status: cache.status.into_status(),
        newest: cache.newest,
        visible_previews: cache.visible_previews,
        working: None,
        can_leave_note: setup.profile.hides_coordination,
        ended: cache.ended,
        finished: cache.finished.map(Arc::new),
        backend: setup.backend.id(),
        jobs,
        provider_mirrors: cache.provider_mirrors,
        provider_bindings,
        books,
        speech,
        broken: None,
        owner_waits: crate::availability::OwnerWaits {
            steer: None,
            after_turn: None,
            take_over: None,
            ahead: cache.owner_waits_ahead,
        },
        glanced: false,
    });
    // Upgrade legacy v1 boot-view files in place to slim v2 so subsequent boots skip parsing
    // multi-MB historical goal histories and document bodies.
    if is_legacy_v1 {
        persist_boot_view(
            dir,
            &setup.record.backend,
            &setup.record.conversation_id,
            &setup.record.cwd,
            setup.record.is_janitor,
            setup.profile.hides_coordination,
            &view,
            cache.dormant_log.clone(),
            cache.experience_quiet_since_ms,
        );
    }
    Some(LoadedBootView {
        view,
        dormant_log: cache.dormant_log,
        experience_quiet_since_ms: cache.experience_quiet_since_ms,
    })
}

fn count_requests_for(record: &AgentRecord, hub: &Hub, books: &Books, now: i64) -> usize {
    let shelf = Shelf {
        maker: Maker {
            agent_id: &record.agent_id,
            session: &record.session,
            persona: &record.persona,
        },
        artifacts: &books.artifacts,
        goals: &books.goals,
    };
    let waiting = requests::attention(&[shelf], true, false, now).len();
    hub.waiting_for_user(&record.agent_id, waiting)
}

enum FastBoot {
    Parked,
    Miss(Box<Worker>),
    Spawn(Box<Worker>, Option<Box<Ask>>),
}

impl Worker {
    fn try_boot_from_cached_view(self, rx: &mpsc::Receiver<Ask>) -> FastBoot {
        let can_fast_park = active_idle_retire().is_some()
            && self.setup.engine.name() == "sqlite"
            && self.setup.record.archived_at_ms.is_none()
            && self.setup.record.backend != clarp_backend::LEGACY_AGY
            && !crate::agent_transit::holds_mailbox(&self.setup.record.agent_id)
            && !self
                .setup
                .delegation_rejoin
                .has_principal(&self.setup.record.agent_id);
        if !can_fast_park {
            return FastBoot::Miss(Box::new(self));
        }
        let now_ms = self.now_ms();
        let Some(LoadedBootView {
            view,
            dormant_log,
            experience_quiet_since_ms,
        }) = load_boot_view(&self.setup, now_ms)
        else {
            return FastBoot::Miss(Box::new(self));
        };
        let route = self.route.clone();
        let mut open = route.blocking_lock();
        if !*open {
            if let Some(desk) = crate::accepted::shared()
                && !desk.waiting(&self.setup.record.agent_id).is_empty()
            {
                drop(open);
                return FastBoot::Miss(Box::new(self));
            }
            *open = true;
        }
        drop(open);
        count_requests_for(&self.setup.record, &self.setup.hub, &view.books, now_ms);
        let prior_broken = self.view.borrow().broken.is_some();
        self.view.send_replace(view);
        if prior_broken {
            self.setup
                .hub
                .availability_moved(&self.setup.record.agent_id);
        }
        let close = self.close.clone();
        let slot_arc = self.slot.clone();
        let close_state = close.lock();
        if *close_state != Closing::Open {
            drop(close_state);
            return FastBoot::Spawn(Box::new(self), None);
        }
        let mut slot = slot_arc.lock().unwrap_or_else(PoisonError::into_inner);
        match rx.try_recv() {
            Ok(ask) => {
                drop(slot);
                drop(close_state);
                return FastBoot::Spawn(Box::new(self), Some(Box::new(ask)));
            }
            Err(mpsc::TryRecvError::Disconnected) => {
                drop(slot);
                drop(close_state);
                return FastBoot::Parked;
            }
            Err(mpsc::TryRecvError::Empty) => {}
        }
        if !matches!(*slot, ChannelState::Running(_)) {
            drop(slot);
            drop(close_state);
            return FastBoot::Spawn(Box::new(self), None);
        }
        let Self { setup, view, .. } = self;
        *slot = ChannelState::Dormant(Box::new(Dormant {
            setup,
            view_tx: view,
            books: None,
            dormant_log,
            experience_quiet_since_ms,
        }));
        drop(slot);
        drop(close_state);
        FastBoot::Parked
    }

    fn boot_open_uncached(mut self, rx: mpsc::Receiver<Ask>, warm_budget: &AtomicUsize) {
        // Direct writable open on the bounded boot pool avoids 3x SQLite opens per agent
        // (read-only glance -> RW open -> pending-FD reopen) and 257-way thread contention.
        self.glance_read = true;
        self.glance.set(None);
        let thread = self.thread_name();
        let opened = {
            let _held = crate::held::Held::new(&thread, "its opening");
            self.open()
        };
        if let Err(why) = opened {
            eprintln!(
                "clarp-host: agent {} cannot be opened: {why}",
                self.setup.record.session
            );
            self.show_broken(&why);
            self.spawn_worker(rx, Some(why), None);
            return;
        }
        self.idle_retire_at = idle_retire_for(&self.setup.record);
        let has_active_timers = self.check_active_timers();
        let should_park = self.can_retire_idle(has_active_timers)
            && (self.setup.record.is_janitor || !take_warm_slot(warm_budget));
        // Retain Arc-shared `BooksSnapshot` only for unpaused recently-active heavy
        // non-janitor agents (active within 12h and `last_seq >= 15,000`) so hot heavy agents
        // wake in <2ms while older or paused heavy agents release their RecorderState/JobBook.
        if should_park {
            let keep_books = self.keep_dormant_books();
            match self.try_retire_to_dormant(&rx, false, keep_books) {
                Ok(()) => return,
                Err(boxed) => {
                    let (stay, pending_ask) = *boxed;
                    stay.spawn_worker(rx, None, pending_ask);
                    return;
                }
            }
        }
        self.spawn_worker(rx, None, None);
    }

    fn spawn_worker(
        self,
        rx: mpsc::Receiver<Ask>,
        initial_broken: Option<String>,
        initial_ask: Option<Ask>,
    ) {
        let name = format!("agent-{}", self.setup.record.session);
        let slot = self.slot.clone();
        let close = self.close.clone();
        let spawned = std::thread::Builder::new()
            .name(name)
            .spawn(move || self.run_loop(&rx, initial_broken, initial_ask));
        if let Err(error) = spawned {
            eprintln!("clarp-host: an agent's thread could not be started: {error}");
            let mut state = close.lock();
            *slot.lock().unwrap_or_else(PoisonError::into_inner) = ChannelState::Closed;
            *state = Closing::Closed;
            close.changed.notify_all();
        }
    }

    /// Read-only check for any pending worker timer right after opening at boot.
    fn check_active_timers(&self) -> bool {
        if self.transcript_due.is_some()
            || self.stall.due.is_some()
            || self.native.folder_look.is_some()
            || self.provider_requested
            || self.provider_retry_at.is_some()
        {
            return true;
        }
        let Some(actor) = self.actor.as_ref() else {
            return true;
        };
        let has_jobs = actor.jobs().active().next().is_some();
        let has_goals = actor.moved().is_none()
            && actor
                .goals()
                .next_due()
                .is_some_and(|due| due > self.goals_looked_at);
        let has_requests = actor.artifacts().next_expiry().is_some()
            || (actor.moved().is_none() && actor.artifacts().next_hold().is_some());
        let has_provider_final = self.setup.record.backend == "claude"
            && actor
                .provider_sessions()
                .any(|(_, session)| session.final_read.is_some());
        has_jobs
            || has_goals
            || has_requests
            || has_provider_final
            || actor.retry_at().is_some()
            || actor.linger_due_at().is_some()
            || actor.shown_due_ms().is_some()
    }

    fn run(self, rx: &mpsc::Receiver<Ask>) {
        self.run_loop(rx, None, None);
    }

    fn run_loop(
        mut self,
        rx: &mpsc::Receiver<Ask>,
        initial_broken: Option<String>,
        initial_ask: Option<Ask>,
    ) {
        let mut wait = REOPEN_FIRST;
        let mut mailbox = Mailbox::default();
        if let Some(ask) = initial_ask {
            mailbox.buffered.push_back(ask);
        }
        if let Some(why) = initial_broken {
            if !refuse_for(rx, wait, &why, &mut |record| self.amended(record)) {
                return;
            }
            wait = (wait * 2).min(REOPEN_MOST);
        }
        // How the journal names this thread when one request holds it long.
        let thread = self.thread_name();
        loop {
            if self.actor.is_none() {
                // Wait for any in-flight dormant hygiene compaction to finish before reading or
                // opening `log.db`. Because `slot` is already `Running`, no new compaction starts.
                drop(
                    self.log_maintenance
                        .lock()
                        .unwrap_or_else(PoisonError::into_inner),
                );
            }
            if self.actor.is_none() && !self.glance_read {
                self.glance_read = true;
                // Said as a slow hold of its thread is said, in the one line, with how long each
                // of its steps took, once it is decided (issue 935).
                let began = Instant::now();
                let steps = self.glance();
                let held = began.elapsed();
                if held >= crate::held::SLOW {
                    eprintln!(
                        "clarp-host: {thread} was held {} ms by its glance (steps, ms: {})",
                        held.as_millis(),
                        steps.said()
                    );
                }
            }
            if self.actor.is_none() {
                let opened = {
                    let _held = crate::held::Held::new(&thread, "its opening");
                    self.open()
                };
                match opened {
                    Ok(()) => wait = REOPEN_FIRST,
                    Err(why) => {
                        eprintln!(
                            "clarp-host: agent {} cannot be opened: {why}",
                            self.setup.record.session
                        );
                        self.show_broken(&why);
                        if !refuse_for(rx, wait, &why, &mut |record| self.amended(record)) {
                            return;
                        }
                        wait = (wait * 2).min(REOPEN_MOST);
                        continue;
                    }
                }
            }
            // An agent with running jobs wakes on its own now and then to look after them.
            let has_jobs = self
                .actor
                .as_ref()
                .is_some_and(|actor| actor.jobs().active().next().is_some());
            let jobs_due = has_jobs.then(|| self.jobs_checked + self.setup.jobs_checked_every);
            // And an agent with a goal that is due later wakes for that.
            let goals_due = self
                .actor
                .as_ref()
                .filter(|actor| actor.moved().is_none())
                .and_then(|actor| actor.goals().next_due())
                .filter(|due| *due > self.goals_looked_at)
                .map(|due| {
                    let wait = u64::try_from(due - self.now_ms()).unwrap_or(0);
                    Instant::now() + Duration::from_millis(wait)
                });
            // And an agent with a request that runs out wakes to close it, and one with a held
            // answer to tell it (not once it moved away: nothing is told there any more).
            let requests_due = self
                .actor
                .as_ref()
                .and_then(|actor| {
                    let held = actor
                        .moved()
                        .is_none()
                        .then(|| actor.artifacts().next_hold())
                        .flatten();
                    actor
                        .artifacts()
                        .next_expiry()
                        .into_iter()
                        .chain(held)
                        .min()
                })
                .map(|due| {
                    let wait = u64::try_from(due - self.now_ms()).unwrap_or(0);
                    Instant::now() + Duration::from_millis(wait)
                });
            // And an agent whose goal waits for its folder to be back looks at it again.
            let folder_due = self.native.folder_look;
            // And an agent whose turn waits for its next attempt wakes to start it.
            let retry_due = self.actor.as_ref().and_then(Actor::retry_at).map(|due| {
                let wait = u64::try_from(due - self.now_ms()).unwrap_or(0);
                Instant::now() + Duration::from_millis(wait)
            });
            // And an agent whose last turn's process runs on after the turn wakes to stop it,
            // or to go on without it.
            let linger_due = self
                .actor
                .as_ref()
                .and_then(Actor::linger_due_at)
                .map(|due| {
                    let wait = u64::try_from(due - self.now_ms()).unwrap_or(0);
                    Instant::now() + Duration::from_millis(wait)
                });
            // And an agent whose turn holds something back from those who watch it (a text
            // that grows, lines a tool prints) wakes to send it.
            let shown_due = self
                .actor
                .as_ref()
                .and_then(Actor::shown_due_ms)
                .map(|due| {
                    let wait = u64::try_from(due - self.now_ms()).unwrap_or(0);
                    Instant::now() + Duration::from_millis(wait)
                });
            let helper_due = self.helper_due();
            let stall_due = self.stall.due.and_then(|due| {
                let wait = u64::try_from(due.saturating_sub(self.now_ms())).unwrap_or(0);
                Instant::now().checked_add(Duration::from_millis(wait))
            });
            let has_active_timers = helper_due.is_some()
                || self.transcript_due.is_some()
                || jobs_due.is_some()
                || goals_due.is_some()
                || requests_due.is_some()
                || retry_due.is_some()
                || linger_due.is_some()
                || shown_due.is_some()
                || stall_due.is_some()
                || folder_due.is_some();
            let retire_due = self
                .can_retire_idle(has_active_timers)
                .then_some(self.idle_retire_at)
                .flatten();
            let due = [
                helper_due,
                self.transcript_due,
                jobs_due,
                goals_due,
                requests_due,
                retry_due,
                linger_due,
                shown_due,
                stall_due,
                folder_due,
                retire_due,
            ]
            .into_iter()
            .flatten()
            .min();
            let resolved = self
                .actor
                .as_ref()
                .is_some_and(|actor| actor.selected_takeover().is_none());
            let queued = if resolved {
                self.takeover_wait.pop_front()
            } else {
                None
            };
            let request = if queued.is_none()
                && mailbox.is_empty()
                && retire_due.is_some_and(|at| at <= Instant::now())
                && self.can_retire_idle(has_active_timers)
            {
                let keep_books = self.keep_dormant_books();
                match self.try_retire_to_dormant(rx, true, keep_books) {
                    Ok(()) => return,
                    Err(boxed) => match *boxed {
                        (stay, Some(pending)) => {
                            self = stay;
                            Ok(pending)
                        }
                        (stay, None) => {
                            self = stay;
                            mailbox.next(rx, due, Instant::now())
                        }
                    },
                }
            } else {
                queued.map_or_else(|| mailbox.next(rx, due, Instant::now()), Ok)
            };
            let ask = match request {
                Ok(ask) => ask,
                Err(RecvTimeoutError::Timeout) => {
                    let _held = crate::held::Held::new(&thread, "its timed work");
                    let now = Instant::now();
                    if self.transcript_due.is_some_and(|due| due <= now) {
                        self.tell_transcript();
                    }
                    let mut looked = Ok(());
                    if jobs_due.is_some_and(|due| due <= now) {
                        looked = self.check_jobs();
                    }
                    if looked.is_ok() && goals_due.is_some_and(|due| due <= now) {
                        looked = self.check_goals();
                    }
                    if looked.is_ok() && requests_due.is_some_and(|due| due <= now) {
                        looked = self.settle_requests();
                    }
                    if looked.is_ok() && retry_due.is_some_and(|due| due <= now) {
                        looked = self.retry_turn();
                    }
                    if looked.is_ok() && linger_due.is_some_and(|due| due <= now) {
                        looked = self.end_lingering();
                    }
                    if looked.is_ok() && stall_due.is_some_and(|due| due <= now) {
                        looked = self.check_stall();
                    }
                    if looked.is_ok() && folder_due.is_some_and(|due| due <= now) {
                        self.native.folder_look = None;
                        looked = self.advance_native_goal();
                    }
                    if let Err(error) = looked {
                        eprintln!(
                            "clarp-host: agent {} failed and is opened again: {error}",
                            self.setup.record.session
                        );
                        self.actor = None;
                    }
                    if shown_due.is_some_and(|due| due <= now) {
                        let now_ms = self.now_ms();
                        if let Some(actor) = self.actor.as_mut() {
                            actor.shown_due(now_ms);
                        }
                    }
                    self.tell_shown();
                    self.steer_when_can();
                    continue;
                }
                Err(RecvTimeoutError::Disconnected) => return,
            };
            let _held = crate::held::Held::new(&thread, ask.kind());
            if let Ask::Close(closed) = ask {
                // The agent is gone: the pool of its tool's accounts does not wait for its
                // turn, and does not take it up.
                if let (Some(pool), Some(_)) = (self.setup.pool(), self.pooled) {
                    pool.disowned(&self.setup.record.agent_id);
                }
                self.actor = None;
                *self.slot.lock().unwrap_or_else(PoisonError::into_inner) = ChannelState::Closed;
                drop(closed);
                return;
            }
            let resets_idle = ask.resets_idle_retire();
            if matches!(&ask, Ask::SpoolChanged) {
                mailbox.drain_matching(rx, |pending| matches!(pending, Ask::SpoolChanged));
            }
            // Whatever happened may have left a goal's owner resting, or ended what a goal
            // waits for.
            let speech_before = self
                .playback_to_mirror
                .as_ref()
                .map(|_| self.speech.clone());
            if let Err(error) = self.handle(ask).and_then(|()| {
                let _held = crate::held::Held::new(&thread, "its goals after a request");
                self.check_goals().and_then(|()| self.advance_native_goal())
            }) {
                eprintln!(
                    "clarp-host: agent {} failed and is opened again: {error}",
                    self.setup.record.session
                );
                self.actor = None;
            }
            if resets_idle {
                self.idle_retire_at = idle_retire_for(&self.setup.record);
            }
            self.tell_shown();
            self.steer_when_can();
            if self.playback_to_mirror.is_some()
                && speech_before.is_none_or(|before| !Arc::ptr_eq(&before, &self.speech))
            {
                self.keep_playback_mirror();
            }
        }
    }

    /// Whether this worker has no live work or pending timers, so its OS thread and
    /// SQLite log handle can be released back into [`ChannelState::Dormant`].
    fn can_retire_idle(&self, has_active_timers: bool) -> bool {
        let is_archived = self.setup.record.archived_at_ms.is_some();
        if !is_archived
            && (active_idle_retire().is_none()
                || has_active_timers
                || !self.steer_pending.is_empty()
                || self.followups.is_some()
                || self.pooled.is_some())
        {
            return false;
        }
        if self.terminals > 0
            || self.held.is_some()
            || self.behind_terminal.is_some()
            || !self.takeover_wait.is_empty()
            || self.transcript_due.is_some()
            || self.native.is_busy()
            || self.muse.is_busy()
            || self.historical_reading
            || self.playback_to_mirror.is_some()
        {
            return false;
        }
        let Some(actor) = self.actor.as_ref() else {
            return false;
        };
        let status = actor.status();
        status.live.is_none()
            && (status.waiting.is_empty() || status.paused)
            && actor.jobs().active().next().is_none()
            && actor.retry_at().is_none()
            && actor.linger_due_at().is_none()
            && actor.selected_takeover().is_none()
            && !actor.fork_runs()
            && (is_archived || !actor.speech().has_active())
    }

    fn keep_dormant_books(&self) -> bool {
        let Some(actor) = self.actor.as_ref() else {
            return false;
        };
        should_keep_dormant_books(
            self.setup.record.is_janitor,
            self.setup.record.archived_at_ms.is_some(),
            actor.status().paused,
            actor.last_seq(),
            self.newest.as_ref().map(|row| row.ts_ms),
            self.now_ms(),
        )
    }

    /// Atomically parks an idle worker back into [`ChannelState::Dormant`], respecting
    /// the global `close -> slot` lock order and draining any concurrently enqueued request.
    /// - `Ok(())`: retired cleanly; caller must return and end the thread.
    /// - `Err((self, Some(ask)))`: a concurrent ask arrived in `rx`; caller keeps running and handles it.
    /// - `Err((self, None))`: retirement was skipped (closing in progress or slot already closed).
    fn try_retire_to_dormant(
        mut self,
        rx: &mpsc::Receiver<Ask>,
        prune_cursors: bool,
        keep_books: bool,
    ) -> Result<(), Box<(Self, Option<Ask>)>> {
        // Prune obsolete historical spool & provider-job cursors before taking the retirement
        // locks (no disk I/O under locks) so `log.db` stays compact and `last_seq()` remains
        // unchanged. Skipped on boot-time parking so startup remains read-only for idle agents.
        if prune_cursors && let Some(actor) = self.actor.as_mut() {
            let _ = actor.prune_obsolete_cursors();
        }
        // Compute a sound lower bound for empty experience windows before locking `close -> slot`
        // so periodic `experience_watch` sweeps never wake long-idle dormant agents.
        let now_ms = self.now_ms();
        let experience_quiet_since_ms = self.actor.as_ref().map(|actor| {
            const QUIET_PROBE_MS: i64 = 24 * 60 * 60 * 1_000;
            let probe_since = now_ms.saturating_sub(QUIET_PROBE_MS);
            let view = self.view.borrow();
            let looks_quiet_24h = view.last_real_message_ms < probe_since
                && view.team_activity_ms < probe_since
                && view.latest_turn_start < probe_since
                && view
                    .status
                    .completed_at_ms
                    .is_none_or(|at| at < probe_since)
                && view
                    .status
                    .last
                    .as_ref()
                    .is_none_or(|last| last.ended_at_ms < probe_since);
            if looks_quiet_24h
                && let Ok(window) = actor.experience_window(probe_since, now_ms)
                && window.reads.is_empty()
                && window.failed == 0
            {
                probe_since
            } else {
                now_ms
            }
        });
        // For SQLite logs during idle/archive retirement (never boot-time parking), drop the
        // actor's sole writer connection off-locks and run superseded-key + consolidated-goal
        // compaction plus legacy auto_vacuum migration / incremental_vacuum reclamation. Keeping a
        // `BooksSnapshot` lets the rare concurrent-Ask abort reopen the actor in <2ms without
        // replaying `log.db`.
        let mut compacted_snapshot: Option<clarp_actor::BooksSnapshot> = None;
        let mut compacted_dormant_log: Option<clarp_actor::DormantLogMeta> = None;
        if prune_cursors
            && self.setup.engine.name() == "sqlite"
            && self
                .actor
                .as_ref()
                .is_some_and(|actor| actor.last_seq() > 0)
        {
            if let Some(actor) = self.actor.as_ref() {
                compacted_snapshot = Some(actor.snapshot_books());
                compacted_dormant_log = Some(actor.dormant_log_meta());
            }
            self.actor = None;
            if let Some(snapshot) = compacted_snapshot.as_ref() {
                let mut goal_snapshot: Option<clarp_kernel::goals::GoalBookSnapshot> = None;
                let _ = clarp_store_sqlite::compact_log(
                    &self.setup.profile.dir,
                    &self.setup.codecs,
                    clarp_store_sqlite::CompactLogSpec {
                        expected_last_seq: snapshot.last_seq(),
                        superseded_kinds: clarp_actor::log_compaction::SUPERSEDED_KEYED_KINDS,
                        consolidated_kind: Some(
                            clarp_actor::log_compaction::CONSOLIDATED_GOAL_KIND,
                        ),
                    },
                    |key, touches_max| {
                        let goals =
                            goal_snapshot.get_or_insert_with(|| snapshot.goals().to_snapshot());
                        clarp_actor::log_compaction::build_goal_compaction_bodies(
                            goals,
                            key,
                            touches_max,
                        )
                        .map(|opt| {
                            opt.map(|bodies| clarp_store_sqlite::ConsolidatedKeyPayload {
                                consolidated_body: bodies.consolidated,
                                noop_tail_body: bodies.noop_tail,
                            })
                        })
                        .map_err(|e| clarp_ports::log::LogError::Storage(e.to_string()))
                    },
                );
            }
        }
        let close = self.close.clone();
        let slot_arc = self.slot.clone();
        let close_state = close.lock();
        if *close_state != Closing::Open {
            drop(close_state);
            if let Some(snapshot) = compacted_snapshot {
                self.restore_actor_from_compaction(snapshot);
            }
            return Err(Box::new((self, None)));
        }
        let mut slot = slot_arc.lock().unwrap_or_else(PoisonError::into_inner);
        match rx.try_recv() {
            Ok(ask) => {
                drop(slot);
                drop(close_state);
                if let Some(snapshot) = compacted_snapshot {
                    self.restore_actor_from_compaction(snapshot);
                }
                return Err(Box::new((self, Some(ask))));
            }
            Err(mpsc::TryRecvError::Disconnected) => {
                drop(slot);
                drop(close_state);
                return Ok(());
            }
            Err(mpsc::TryRecvError::Empty) => {}
        }
        if !matches!(*slot, ChannelState::Running(_)) {
            drop(slot);
            drop(close_state);
            if let Some(snapshot) = compacted_snapshot {
                self.restore_actor_from_compaction(snapshot);
            }
            return Err(Box::new((self, None)));
        }
        if let (Some(pool), Some(_)) = (self.setup.pool(), self.pooled) {
            pool.disowned(&self.setup.record.agent_id);
        }
        // Keep a lightweight BooksSnapshot for recently-used active agents so waking them is
        // instantaneous (<2ms, zero log replay); boot-parked and archived agents release all memory.
        let books = if keep_books && self.setup.record.archived_at_ms.is_none() {
            compacted_snapshot.or_else(|| self.actor.as_ref().map(Actor::snapshot_books))
        } else {
            None
        };
        let dormant_log =
            compacted_dormant_log.or_else(|| self.actor.as_ref().map(Actor::dormant_log_meta));
        // Replace the published `View`'s `GoalBook` with its slimmed dormant projection so bulky
        // historical goal histories and working document bodies return to the OS while parked.
        let parked_view = {
            let current = self.view.borrow().clone();
            let slim_goals = current.books.goals.to_dormant_slim();
            if slim_goals != current.books.goals {
                let mut next = (*current).clone();
                next.books = Arc::new(Books {
                    artifacts: current.books.artifacts.clone(),
                    goals: slim_goals,
                    media: current.books.media.clone(),
                });
                let next = Arc::new(next);
                self.view.send_replace(next.clone());
                next
            } else {
                current
            }
        };
        let persist_meta = (self.setup.engine.name() == "sqlite"
            && self.setup.record.archived_at_ms.is_none()
            && self.setup.record.backend != clarp_backend::LEGACY_AGY
            && !crate::agent_transit::holds_mailbox(&self.setup.record.agent_id)
            && !self
                .setup
                .delegation_rejoin
                .has_principal(&self.setup.record.agent_id))
        .then(|| {
            (
                self.setup.profile.dir.clone(),
                self.setup.record.backend.clone(),
                self.setup.record.conversation_id.clone(),
                self.setup.record.cwd.clone(),
                self.setup.record.is_janitor,
                self.setup.profile.hides_coordination,
                parked_view,
                dormant_log.clone(),
            )
        });
        // Drop the actor (and its SQLite log handle) before releasing the slot lock so a
        // subsequent wake never contends with the closing connection.
        self.actor = None;
        self.setup.profile.told = None;
        let Self { setup, view, .. } = self;
        *slot = ChannelState::Dormant(Box::new(Dormant {
            setup,
            view_tx: view,
            books,
            dormant_log,
            experience_quiet_since_ms,
        }));
        drop(slot);
        drop(close_state);
        if let Some((
            dir,
            backend,
            conversation_id,
            cwd,
            is_janitor,
            hides_coordination,
            view,
            dormant_log,
        )) = persist_meta
        {
            persist_boot_view(
                &dir,
                &backend,
                &conversation_id,
                &cwd,
                is_janitor,
                hides_coordination,
                &view,
                dormant_log,
                experience_quiet_since_ms,
            );
        }
        Ok(())
    }

    /// Reopens the actor from its pre-compaction [`clarp_actor::BooksSnapshot`] when a concurrent
    /// request or close aborts dormant retirement after `compact_log` closed the SQLite handle.
    fn restore_actor_from_compaction(&mut self, snapshot: clarp_actor::BooksSnapshot) {
        let Ok(log) = self
            .setup
            .engine
            .open(&self.setup.profile.dir, self.setup.codecs.clone())
        else {
            return;
        };
        let telling = self.setup.telling.clone();
        let teams = self
            .setup
            .teams
            .clone()
            .map(|teams| teams as Arc<dyn clarp_actor::teams::Runtime>);
        let launch_defaults: Option<clarp_actor::LaunchDefaults> = if !self.setup.record.bound() {
            Some(Box::new(move |backend| telling.launch_defaults(backend)))
        } else {
            None
        };
        let legacy_agy = self.setup.record.backend == clarp_backend::LEGACY_AGY;
        let doing_transit =
            legacy_agy || crate::agent_transit::holds_mailbox(&self.setup.record.agent_id);
        let now = self.now_ms();
        let opened = if log.last_seq().ok() == Some(snapshot.last_seq()) {
            Actor::open_from_snapshot(
                snapshot,
                self.setup.profile.clone(),
                self.setup.backend.clone(),
                log,
                now,
                teams,
                launch_defaults,
                doing_transit,
            )
        } else {
            Actor::open_with_teams(
                self.setup.profile.clone(),
                self.setup.backend.clone(),
                log,
                now,
                teams,
                launch_defaults,
                doing_transit,
            )
        };
        if let Ok((mut actor, _)) = opened {
            if let Some(pool) = self.setup.pool() {
                actor.pooled(pool.of(&self.setup.record.agent_id, None));
            }
            self.actor = Some(actor);
        }
    }

    /// How the journal names this thread when something holds it long.
    fn thread_name(&self) -> String {
        format!("the thread of agent {}", self.setup.record.session)
    }

    /// Reads one window of the live turn's spool: what the turn's live view shows of it (its
    /// rows, the turn's end) is sent as soon as it is in the log, and what follows from it (the
    /// next turn it starts) is done after that. Answers what is left to do and to tell of the
    /// window, the agent's state with the rest, once that next turn is what the actor follows,
    /// and whether the spool may hold more (issue 831).
    fn spool_step(&mut self) -> Result<(Outputs, bool), ActorError> {
        let mut out = Outputs::default();
        loop {
            let now = self.now_ms();
            let Some(actor) = self.actor.as_mut() else {
                return Ok((out, false));
            };
            let (step, stepped) = actor.spool_step(now)?;
            out.absorb(step);
            match stepped {
                clarp_actor::Stepped::Wrote => {
                    let thread = self.thread_name();
                    let _held = crate::held::Held::new(&thread, "a window's showing");
                    self.tell_shown();
                }
                clarp_actor::Stepped::More => return Ok((out, true)),
                clarp_actor::Stepped::Done => return Ok((out, false)),
            }
        }
    }

    /// Sends those who watch the agent what its turn has to show since they were last sent
    /// something: after everything that was asked of the agent, and after every time it
    /// woke on its own.
    fn tell_shown(&mut self) {
        let now = self.now_ms();
        let view = self.view.borrow().clone();
        // Whether the running turn can take a message of the owner's now (issue 867), on the
        // same terms as a send offers one to it: a tool that steers on its input always, a
        // lane's tool while the owner's setting runs its chat turns there.
        let offered = match self.setup.backend.steers() {
            clarp_backend::Steers::Stdin => true,
            clarp_backend::Steers::No => false,
            clarp_backend::Steers::Words => {
                let live = view.status.live.as_ref().map(|live| live.turn);
                let asks = self
                    .actor
                    .as_ref()
                    .is_some_and(Actor::steering_needs_the_lane_setting);
                match (live, self.lane_word) {
                    (Some(turn), Some((read_for, on))) if read_for == turn => on,
                    (Some(turn), _) if asks => {
                        let on = self.chat_lane();
                        self.lane_word = Some((turn, on));
                        on
                    }
                    _ => false,
                }
            }
        };
        let Some(actor) = self.actor.as_mut() else {
            return;
        };
        actor.tell_steerable(offered, now);
        let trace = view
            .status
            .live
            .as_ref()
            .and_then(|live| live.trace_id.as_deref());
        for event in actor.take_shown(now) {
            self.setup
                .hub
                .show(event, now, trace.zip(view.working.as_ref()));
        }
        // Whether the owner's word would wait follows whether the turn takes it now, which
        // moves without the status (issue 918): the row and its event are told of it.
        if view.broken.is_none() && self.owner_waits() != view.owner_waits {
            self.publish_view();
            self.setup
                .hub
                .availability_moved(&self.setup.record.agent_id);
        }
    }

    fn helper_due(&mut self) -> Option<Instant> {
        if self.setup.record.backend != "claude" {
            return None;
        }
        let now_ms = self.now_ms();
        let actor = self.actor.as_mut()?;
        let (live, session) = actor.helper_context();
        let now = Instant::now();
        let helper_due = self.helper_clock.due(live, now);
        if let Some(retry) = self.provider_retry_at.take()
            && retry > now
        {
            self.provider_retry_at = Some(retry);
            return Some(retry);
        }
        self.helper_source.as_ref()?;
        let session = session
            .or_else(|| {
                actor
                    .provider_session(&self.setup.profile.conversation_id)
                    .map(|_| self.setup.profile.conversation_id.as_str())
            })?
            .to_owned();
        let attempt = actor.provider_attempt();
        let newest = actor
            .provider_session(&session)
            .and_then(|s| s.newest_owner());
        if newest.is_some() && newest != attempt {
            let root = crate::past::projects(&crate::config::home());
            if crate::helper_source::boundary(&root, &self.setup.record.cwd, &session)
                .ok()
                .is_none_or(|identity| {
                    actor
                        .provider_boundary(&session, None, identity, now_ms)
                        .is_err()
                })
            {
                let retry = now + Duration::from_secs(1);
                self.provider_retry_at = Some(retry);
                return Some(retry);
            }
        }
        let saved = actor.provider_session(&session);
        let due = if saved.is_some_and(|s| s.final_read.is_some()) || self.provider_requested {
            now
        } else {
            helper_due?
        };
        if due > now {
            return Some(due);
        }
        let mut visit = saved.map_or_else(
            || clarp_kernel::provider_tasks::Session::default().visit(session.clone()),
            |s| s.visit(session.clone()),
        );
        if visit.bound_at == 0 {
            visit.bound_at = match actor.first_provider_binding(&session) {
                Ok(Some(time)) => time,
                Ok(None) => now_ms,
                Err(_) => return Some(now + Duration::from_secs(1)),
            };
        }
        let helpers = helper_due.is_some_and(|t| t <= now)
            && actor.track_helpers(&mut self.helper_rows).unwrap_or(false);
        if helper_due.is_some_and(|t| t <= now) {
            self.helper_clock.started(now);
        }
        self.provider_requested = false;
        let session = session.to_owned();
        let cwd = self.setup.record.cwd.clone();
        let owner = (cwd.clone(), session.clone());
        if self.helper_owner.as_ref() != Some(&owner) {
            self.helper_source = Some(Default::default());
            self.helper_owner = Some(owner);
        }
        let mut source = self.helper_source.take()?;
        let missed = if !live && self.helper_rows.needs_receipt() {
            actor.status().last.as_ref().map(|last| last.id.0)
        } else {
            None
        };
        let at = now_ms;
        let mut request = crate::helper_source::ProviderRead {
            helpers,
            parent: helpers && (self.helper_rows.has_imported || missed.is_some()),
            visit,
        };
        let generation = self.helper_generation;
        let tx = self.tx.clone();
        self.setup.runtime.spawn_blocking(move || {
            let root = crate::past::projects(&crate::config::home());
            let result = source.read_visit(&root, &cwd, &mut request, at);
            let complete = result.is_ok() && request.visit.eof;
            let more_helpers = result.is_ok() && request.parent && !complete;
            let provider = result.is_ok().then_some(request.visit);
            let changed = result.unwrap_or(false);
            if missed.is_some() && complete {
                source.recovered_through = missed;
            }
            let _ = tx.send(Ask::HelperRead {
                source,
                provider,
                more_helpers,
                cwd,
                session,
                generation,
                changed: changed || missed.is_some(),
            });
        });
        None
    }

    /// A runner hint never interrupts an active read of the same transcript.
    fn visit_idle_provider(&mut self, native: String) {
        let Some(actor) = self.actor.as_ref() else {
            return;
        };
        let (live, current) = actor.helper_context();
        if self.setup.record.backend == "claude" && current == Some(&native) {
            if !live {
                self.provider_requested = true;
            }
            return;
        }
        let Some(binding) = actor.provider_session(&native) else {
            return;
        };
        if self.historical_reading {
            return;
        }
        self.historical_reading = true;
        let mut source = self.historical_sources.remove(&native).unwrap_or_default();
        let mut request = crate::helper_source::ProviderRead {
            helpers: false,
            parent: false,
            visit: binding.visit(native),
        };
        let cwd = if binding.cwd.is_empty() {
            self.setup.record.cwd.clone()
        } else {
            binding.cwd.clone()
        };
        let generation = self.helper_generation;
        let tx = self.tx.clone();
        let now = self.now_ms();
        self.setup.runtime.spawn_blocking(move || {
            let root = crate::past::projects(&crate::config::home());
            let visit = source
                .read_visit(&root, &cwd, &mut request, now)
                .ok()
                .map(|_| request.visit);
            let _ = tx.send(Ask::HistoricalRead {
                source,
                visit,
                generation,
            });
        });
    }

    fn now_ms(&self) -> i64 {
        self.setup.clock.now_ms()
    }

    /// Takes the agent as the fleet now has it. Its next turn runs with the model and the
    /// effort it now has, and its tool is told who the agent now is; a turn that runs keeps
    /// what it was started with.
    fn amended(&mut self, record: AgentRecord) {
        let was_archived = self.setup.record.archived_at_ms.is_some();
        let now_archived = record.archived_at_ms.is_some();
        let (reopen, model, effort, told) = apply_record_to_setup(&mut self.setup, record);
        if let Some(actor) = self.actor.as_mut() {
            actor.retune(model, effort);
            actor.retell(told);
        }
        if reopen {
            self.actor = None;
            self.glanced_books = None;
        }
        if now_archived && !was_archived {
            // Freshly archived: retire the worker thread as soon as no active work remains.
            self.idle_retire_at = Some(Instant::now());
        } else if !now_archived {
            self.idle_retire_at = idle_retire_for(&self.setup.record);
        }
    }

    fn open(&mut self) -> Result<(), String> {
        self.helper_rows = Default::default();
        self.helper_source = Some(Default::default());
        self.helper_clock = Default::default();
        self.provider_requested = false;
        self.historical_reading = false;
        self.historical_sources.clear();
        self.helper_owner = None;
        self.helper_generation += 1;
        self.helper_change_session = None;
        // Compute fresh telling clauses lazily on open rather than eagerly for every dormant
        // agent at fleet load time.
        self.setup.profile.told = Some(self.setup.telling.of(&self.setup.record));
        let log = self
            .setup
            .engine
            .open(&self.setup.profile.dir, self.setup.codecs.clone())
            .map_err(|error| error.to_string())?;
        let telling = self.setup.telling.clone();
        let legacy_agy = self.setup.record.backend == clarp_backend::LEGACY_AGY;
        let teams = self
            .setup
            .teams
            .clone()
            .map(|teams| teams as Arc<dyn clarp_actor::teams::Runtime>);
        // An agent bound to a provider of its own takes no default of the Host's: the
        // machine's models are not its provider's, and Codex takes its home's own.
        let launch_defaults: Option<clarp_actor::LaunchDefaults> = if !self.setup.record.bound() {
            Some(Box::new(move |backend| telling.launch_defaults(backend)))
        } else {
            None
        };
        let snapshot = self
            .glanced_books
            .take()
            .filter(|snap| log.last_seq().ok() == Some(snap.last_seq()));
        let used_snapshot = snapshot.is_some();
        let (mut actor, mut out) = match snapshot {
            Some(snapshot) => Actor::open_from_snapshot(
                snapshot,
                self.setup.profile.clone(),
                self.setup.backend.clone(),
                log,
                self.now_ms(),
                teams,
                launch_defaults,
                legacy_agy,
            ),
            None => Actor::open_with_teams(
                self.setup.profile.clone(),
                self.setup.backend.clone(),
                log,
                self.now_ms(),
                teams,
                launch_defaults,
                legacy_agy,
            ),
        }
        .map_err(|error| error.to_string())?;
        // The agent's log changed its tool, and its record still says the tool it changed
        // from: the Host stopped between the two writes. The log is what the agent runs on.
        if let Some((from, to)) = actor.changed_tool()
            && from == self.setup.record.backend
            && to != from
            && let Some(backend) = clarp_backend::by_id(&to)
        {
            eprintln!(
                "clarp-host: agent {} runs on {to}, as its log says (its record said {from})",
                self.setup.record.session
            );
            let selection = actor.changed_tool_selection().cloned();
            drop(actor);
            let (model, effort) = selection.map_or_else(
                || {
                    let effort = Some(self.setup.record.effort.clone())
                        .filter(|effort| clarp_backend::efforts(&to).contains(&effort.as_str()))
                        .unwrap_or_default();
                    (String::new(), effort)
                },
                |selection| (selection.model, selection.effort),
            );
            self.adopt_tool(backend, &to, &model, &effort);
            return self.open();
        }
        // A re-open in this process must keep an active Transit fenced. Otherwise the
        // journal's waiting messages can safely go on using the recorded backend.
        let doing_transit =
            legacy_agy || crate::agent_transit::holds_mailbox(&self.setup.record.agent_id);
        out.absorb(
            actor
                .hold_for_transit(doing_transit, self.now_ms())
                .map_err(|error| error.to_string())?,
        );
        self.setup
            .delegation_rejoin
            .reconcile(&mut actor, self.now_ms());
        if self.setup.record.backend == "claude" {
            // No jobs view escapes this rejoin until every ended attempt's
            // final byte boundary has been consumed and its tasks reconciled.
            let current = actor.provider_attempt();
            let recovering: Vec<_> = actor
                .provider_sessions()
                .filter(|(_, s)| {
                    s.final_read.is_some()
                        || s.newest_owner().is_some() && s.newest_owner() != current
                })
                .map(|(id, _)| id.clone())
                .collect();
            let root = crate::past::projects(&crate::config::home());
            for session in recovering {
                let mut source = crate::helper_source::HelperSource::default();
                if actor
                    .provider_session(&session)
                    .and_then(|s| s.newest_owner())
                    .is_some_and(|t| Some(t) != current)
                {
                    let boundary =
                        crate::helper_source::boundary(&root, &self.setup.record.cwd, &session)
                            .map_err(|e| e.to_string())?;
                    actor
                        .provider_boundary(&session, None, boundary, self.now_ms())
                        .map_err(|e| e.to_string())?;
                }
                while let Some(saved) = actor
                    .provider_session(&session)
                    .filter(|s| s.final_read.is_some())
                {
                    let now = self.now_ms();
                    let mut read = crate::helper_source::ProviderRead {
                        helpers: false,
                        parent: false,
                        visit: clarp_kernel::provider_tasks::Visit {
                            native: session.clone(),
                            expected: saved.revision,
                            cursor: saved.cursor.clone(),
                            bound_at: saved.bound_at,
                            owner: saved.owner,
                            final_read: saved.final_read.clone(),
                            actions: Vec::new(),
                            eof: false,
                        },
                    };
                    source
                        .read_visit(&root, &self.setup.record.cwd, &mut read, now)
                        .map_err(|e| e.to_string())?;

                    let changes = actor
                        .apply_provider_visit(read.visit, now, || self.setup.revisions.next(now))
                        .map_err(|e| e.to_string())?;
                    out.changed.jobs |= changes.changed.jobs;
                }
            }
        }
        self.native.record = actor.native_goal().map_err(|error| error.to_string())?;
        self.actor = Some(actor);
        self.stall = Stall::default();
        if let (Some(pool), Some(actor)) = (self.setup.pool(), self.actor.as_mut()) {
            actor.pooled(pool.of(&self.setup.record.agent_id, None));
            // A turn that waited for an account when the Host last stopped waits on, in
            // the recovery it waited in: the pool asks the selector for it and takes it up.
            if !actor.transit_resume_pending()
                && let Some((turn, since)) = actor.waits_for_an_account()
            {
                let agent = self.setup.record.agent_id.clone();
                let model = actor.turn_model().unwrap_or_default();
                let resets = actor.waits_until_reset();
                pool.carried_turn(
                    since,
                    &agent,
                    turn,
                    &model,
                    actor.parked_for_its_plan(),
                    resets,
                );
                self.pooled = Some(turn);
            }
        }
        // What the agent is doing when it is opened is not news: a client that connects is
        // told to look at everything anyway. What follows from opening it is.
        self.told = self.actor.as_ref().map(Actor::status);

        // Nor are the jobs it has: only what changes from here on is told.
        self.jobs_told.clear();
        if let Some(actor) = self.actor.as_mut() {
            actor.take_job_events();
        }
        let reuse_glance = used_snapshot
            && !out.changed.conversation
            && !out.changed.status
            && self.glanced.is_some()
            && self.glanced == self.told
            && self.now_ms().saturating_sub(self.glanced_at_ms) < 10_000;
        if !reuse_glance {
            self.update_previews();
            self.ended = self.last_end();
            self.finished = self.last_finished();
        }
        // Nor are its artifacts: only what changes from here on is told. How many of its
        // requests wait for the user is counted from the start.
        self.refresh_books(true);
        self.artifacts_told = self
            .books
            .artifacts
            .artifacts()
            .map(|artifact| (artifact.artifact_id.clone(), told_artifact(artifact)))
            .collect();
        self.count_requests(self.now_ms());
        self.read_speech();
        // What was kept for it while it was opened is taken first, in the order it was kept,
        // before anything of its mailbox (issue 935).
        let route = self.route.clone();
        let mut open = route.blocking_lock();
        let taken = if *open {
            Vec::new()
        } else {
            match self.take_accepted() {
                Ok(taken) => {
                    *open = true;
                    taken
                }
                // Not open: the agent is opened again, as after any failed opening, and takes
                // what stays kept again first, in its order (what it took already is had once),
                // before anything of its mailbox.
                Err(error) => {
                    self.actor = None;
                    return Err(error.to_string());
                }
            }
        };
        drop(open);
        self.publish_view();
        // Its own view is out: what is asked of it is answered by it from now on.
        // Closing the overlapping read-only glance connection leaves its FD parked in SQLite's
        // POSIX pending-close queue until the writer releases its inode lock once.
        let closed_glance = self.glance.set(None);
        if closed_glance && let Some(actor) = self.actor.as_mut() {
            let _ = actor.reclaim_pending_fds();
        }
        // Only now is what was kept let go: until its own view was out, a reader was answered
        // from its glance and what was kept, and a send it took is in its log, its queue or both
        // only from here. Kept a moment longer is had once at a next opening; let go sooner, a
        // reader would have found it in neither (an app takes that for a send deleted).
        // Not waited for: the store's writer may be held by a keep that waits for the disk, and
        // this agent answers from now on. Until it is let go, a next opening has it once.
        if let Some(desk) = crate::accepted::shared()
            && !taken.is_empty()
        {
            desk.let_go(&self.setup.record.agent_id, taken);
        }
        self.after(out);
        self.tell_glanced();
        self.watch_native();
        self.reconcile_native();
        self.advance_native_goal()
            .map_err(|error| error.to_string())?;
        // An answer that was given and not yet told when the Host went away is told now.
        self.settle_requests().map_err(|error| error.to_string())?;
        Ok(())
    }

    /// Reads the agent's books anew for those who read them without asking the agent. The
    /// files it published are many and are only ever added to: they are read anew when one
    /// was.
    fn refresh_books(&mut self, published: bool) {
        if let Some(actor) = &self.actor {
            let media = if published {
                Arc::new(actor.media().clone())
            } else {
                self.books.media.clone()
            };
            self.books = Arc::new(Books {
                artifacts: actor.artifacts().clone(),
                goals: actor.goals().clone(),
                media,
            });
        }
    }

    /// Reads what the agent says aloud anew, for those who read it without asking the
    /// agent. Answers whether it is not as it was last published.
    fn read_speech(&mut self) -> bool {
        match &self.actor {
            Some(actor) if *self.speech != *actor.speech() => {
                self.setup
                    .speaks
                    .counted(&self.setup.record.agent_id, actor.speech().lines());
                self.speech = Arc::new(actor.speech().clone());
                true
            }
            _ => false,
        }
    }

    /// Something is asked about what the agent says aloud. What changed is published
    /// before the one who asked is answered: where it looks next, it finds what it was
    /// told.
    fn handle_speech<T>(
        &mut self,
        ask: impl FnOnce(&mut Actor, i64) -> Result<T, ActorError>,
        answer: Answer<T>,
    ) -> Result<(), ActorError> {
        let now = self.now_ms();
        let Some(actor) = self.actor.as_mut() else {
            return Ok(());
        };
        match ask(actor, now) {
            Ok(done) => {
                if self.read_speech() {
                    self.publish_view();
                }
                let _ = answer.send(Ok(done));
                Ok(())
            }
            Err(error) => {
                let _ = answer.send(Err(unavailable(&error)));
                Err(error)
            }
        }
    }

    fn keep_playback_mirror(&mut self) {
        let now = self.now_ms();
        let Some((actor, book)) = self.actor.as_mut().zip(self.playback_to_mirror.as_ref()) else {
            return;
        };
        let agent = &self.setup.record.agent_id;
        let project = |line: &SpokenLine| match book.shown(agent, line) {
            std::borrow::Cow::Owned(copied) => Some(copied),
            std::borrow::Cow::Borrowed(_) => None,
        };
        match actor.mirror_playback(project, now) {
            Ok(false) => {}
            Ok(true) => {
                self.playback_to_mirror = None;
                if self.read_speech() {
                    self.publish_view();
                }
            }
            Err(why) => {
                eprintln!("clarp-host: playback copy failed for {agent}: {why}");
                self.playback_to_mirror = None;
                self.actor = None;
            }
        }
    }

    /// Closes the requests whose time ran out and tells the agent every end that still
    /// waits to be told.
    fn settle_requests(&mut self) -> Result<(), ActorError> {
        let now = self.now_ms();
        let Some(actor) = self.actor.as_mut() else {
            return Ok(());
        };
        for out in library::settle(actor, now)? {
            self.after(out);
        }
        Ok(())
    }

    /// Tells the apps of every artifact that is not as they were last told, and how many
    /// requests wait for the user now.
    fn tell_artifacts(&mut self) {
        let now = self.now_ms();
        let record = &self.setup.record;
        let mut news = false;
        for artifact in self.books.artifacts.artifacts() {
            let state = told_artifact(artifact);
            if self.artifacts_told.get(&artifact.artifact_id) != Some(&state) {
                self.artifacts_told
                    .insert(artifact.artifact_id.clone(), state);
                let changed = wire::artifact_updated(record, &artifact.artifact_id);
                self.setup.hub.publish(changed, now);
                news = true;
            }
        }
        let in_all = self.count_requests(now);
        if news {
            self.setup.hub.publish(wire::attention_updated(in_all), now);
        }
    }

    /// Says how many of the agent's requests wait for the user, and answers how many wait
    /// in all.
    fn count_requests(&self, now: i64) -> usize {
        count_requests_for(&self.setup.record, &self.setup.hub, &self.books, now)
    }

    fn request_transit_checkpoint(&self, offer: clarp_actor::takeover::TransitOffer) {
        let backend = self.setup.record.backend.clone();
        let Some(program) = clarp_backend::program(&backend) else {
            return;
        };
        let versions = self.setup.versions.clone();
        let tx = self.tx.clone();
        self.setup.runtime.spawn(async move {
            if !crate::takeover::can_use(&backend, program.into(), &versions).await {
                return;
            }
            let socket = offer.socket.clone();
            let held = tokio::task::spawn_blocking(move || {
                crate::launcher::takeover_request(
                    &socket,
                    clarp_shim::Request::Hold {
                        ms: clarp_shim::HOLD_MOST_MS,
                    },
                )
                .and_then(|reply| reply.held)
            })
            .await;
            if let Ok(Some(held)) = held {
                let _ = tx.send(Ask::TransitCheckpointHeld { offer, held });
            }
        });
    }

    /// Carries the agent's conversation into another tool and goes on with it: in this
    /// thread, so that nothing starts a turn in between. The agent is opened again on the new
    /// tool before anything else is asked of it.
    fn handle_change_tool(
        &mut self,
        change: &crate::agent_transit::Change,
        answer: Answer<Result<crate::agent_transit::Changed, crate::agent_transit::Refused>>,
    ) -> Result<(), ActorError> {
        let now = self.now_ms();
        let Some(actor) = self.actor.as_mut() else {
            let _ = answer.send(Err(Unavailable::new("the agent is not open".to_string())));
            return Ok(());
        };
        if let Err(why) = actor.require_here() {
            let _ = answer.send(Err(unavailable(&why)));
            return Ok(());
        }
        if actor.backend_id() != change.from {
            let refused = crate::agent_transit::Refused::Failed {
                stage: "switching",
                why: "the agent already changed backend".into(),
            };
            let _ = answer.send(Ok(Err(refused)));
            return Ok(());
        }
        let current = change.preserve_selection.then(|| {
            let mut current = change.clone();
            current.model.clone_from(&self.setup.record.model);
            current.effort.clone_from(&self.setup.record.effort);
            current.shown_as.1 = non_empty(&current.model).unwrap_or_else(|| "default".into());
            current
        });
        let change = current.as_ref().unwrap_or(change);
        let Some(backend) = clarp_backend::by_id(&change.backend) else {
            let refused = crate::agent_transit::Refused::Failed {
                stage: "switch",
                why: format!("this Host has no backend named `{}`", change.backend),
            };
            let _ = answer.send(Ok(Err(refused)));
            return Ok(());
        };
        match crate::agent_transit::carry(actor, &self.setup.record, change, now) {
            Ok((Ok(changed), out)) => {
                self.after(out);
                if self.pooled.take().is_some()
                    && let Some(pool) = self.setup.pool()
                {
                    pool.disowned(&self.setup.record.agent_id);
                    self.held = None;
                }
                self.adopt_tool(backend, &change.backend, &change.model, &change.effort);
                let _ = answer.send(Ok(Ok(changed)));
                Ok(())
            }
            Ok((Err(refused), _)) => {
                let _ = answer.send(Ok(Err(refused)));
                Ok(())
            }
            Err(error) => {
                let _ = answer.send(Err(unavailable(&error)));
                Err(error)
            }
        }
    }

    /// The agent runs on another tool from now on, as its log says: it is opened again on it.
    fn adopt_tool(&mut self, backend: Arc<dyn Backend>, id: &str, model: &str, effort: &str) {
        self.setup.backend = backend;
        self.setup.record.backend = id.to_string();
        self.setup.record.model = model.to_string();
        self.setup.record.effort = effort.to_string();
        self.setup.profile.model = non_empty(model);
        self.setup.profile.effort = non_empty(effort);
        self.setup.profile.told = Some(self.setup.telling.of(&self.setup.record));
        self.actor = None;
    }

    /// Synchronously retires any kept backend lane so a rotated session never reuses an old
    /// backend process or conversation state.
    fn retire_kept_lanes_sync(&mut self) {
        match self.setup.record.backend.as_str() {
            "claude" => {
                let lane = self.claude_lane();
                let hold = lane.hold();
                let _held = crate::lane::claude::held(&hold);
                if let Err(error) = lane.retire_within(crate::lane::LEAVE_WAIT) {
                    eprintln!("clarp-host: session rotation could not retire Claude lane: {error}");
                }
            }
            "codex" => {
                let lane = self.lane();
                if let Err(error) = lane.endpoint().retire_within(crate::lane::LEAVE_WAIT) {
                    eprintln!("clarp-host: session rotation could not retire Codex lane: {error}");
                }
            }
            "muse" => {
                let lane = self.muse_lane();
                if let Err(error) = lane.endpoint().retire_within(crate::lane::LEAVE_WAIT) {
                    eprintln!("clarp-host: session rotation could not retire Muse lane: {error}");
                }
            }
            backend if crate::lane::Tool::of(backend) == Some(crate::lane::Tool::OpenCode) => {
                let lane = self.opencode_lane_of();
                if let Err(error) = lane.endpoint().retire_within(crate::lane::LEAVE_WAIT) {
                    eprintln!(
                        "clarp-host: session rotation could not retire OpenCode lane: {error}"
                    );
                }
            }
            _ => {}
        }
    }

    /// Rotates `log.db` and turn spools cleanly on the agent's thread, preserving durable contact
    /// books (goals, goal ledger, artifacts, media) and seeding fresh, compacted, or restored rows.
    fn handle_rotate_session(
        &mut self,
        new_conversation_id: String,
        seed: SessionSeed,
        answer: Answer<Result<RotatedSession, RotateRefused>>,
    ) -> Result<(), ActorError> {
        let now = self.now_ms();
        let Some(actor) = self.actor.as_mut() else {
            let _ = answer.send(Err(Unavailable::new("the agent is not open".to_string())));
            return Ok(());
        };
        if let Err(why) = actor.require_here() {
            let _ = answer.send(Err(unavailable(&why)));
            return Ok(());
        }
        let status = actor.status();
        if status.live.is_some()
            || status.queue_depth > 0
            || !status.waiting.is_empty()
            || actor.fork_runs()
            || self.native.owns()
            || self.terminals > 0
            || self.muse.is_busy()
        {
            let _ = answer.send(Ok(Err(RotateRefused::Busy)));
            return Ok(());
        }
        let preserved = match actor.preserved_contact_items() {
            Ok(items) => items,
            Err(error) => {
                let _ = answer.send(Err(unavailable(&error)));
                return Err(error);
            }
        };
        self.retire_kept_lanes_sync();
        self.actor = None;
        self.glance.set(None);
        self.glanced_books = None;
        self.glanced = None;
        let dir = self.setup.profile.dir.clone();
        for name in ["log.db", "log.db-wal", "log.db-shm", BOOT_VIEW_FILE] {
            let path = dir.join(name);
            if let Err(err) = std::fs::remove_file(&path)
                && err.kind() != std::io::ErrorKind::NotFound
            {
                if let Err(reopen_err) = self.open() {
                    eprintln!(
                        "clarp-host: could not reopen agent after failed rotation: {reopen_err}"
                    );
                }
                let _ = answer.send(Err(Unavailable::new(format!(
                    "could not remove {}: {err}",
                    path.display()
                ))));
                return Ok(());
            }
        }
        let spool_dir = dir.join("spool");
        if let Err(err) = std::fs::remove_dir_all(&spool_dir)
            && err.kind() != std::io::ErrorKind::NotFound
        {
            if let Err(reopen_err) = self.open() {
                eprintln!("clarp-host: could not reopen agent after failed rotation: {reopen_err}");
            }
            let _ = answer.send(Err(Unavailable::new(format!(
                "could not clear {}: {err}",
                spool_dir.display()
            ))));
            return Ok(());
        }
        self.setup.record.conversation_id = new_conversation_id.clone();
        self.setup.profile.conversation_id = new_conversation_id.clone();
        if !preserved.is_empty() {
            let mut fresh_log = match self.setup.engine.open(&dir, self.setup.codecs.clone()) {
                Ok(log) => log,
                Err(err) => {
                    let _ = answer.send(Err(Unavailable::new(err.to_string())));
                    return Ok(());
                }
            };
            if let Err(err) = fresh_log.append(&preserved) {
                drop(fresh_log);
                let _ = answer.send(Err(Unavailable::new(err.to_string())));
                return Ok(());
            }
        }
        if let Err(why) = self.open() {
            let _ = answer.send(Err(Unavailable::new(why)));
            return Ok(());
        }
        let seed_result = match (self.actor.as_mut(), seed) {
            (Some(_), SessionSeed::Fresh) => Ok(Outputs::default()),
            (Some(actor), SessionSeed::Compacted { opening, notice }) => {
                actor.seed_compacted_context(&opening, notice, now)
            }
            (
                Some(actor),
                SessionSeed::Restored {
                    rows,
                    backend_session,
                    opening,
                },
            ) => actor.restore_session(rows, backend_session, opening, now),
            (None, _) => Err(ActorError::Io("agent did not reopen after rotation".into())),
        };
        if let Err(error) = seed_result {
            let _ = answer.send(Err(unavailable(&error)));
            return Err(error);
        }
        self.newest = None;
        self.listed_preview = None;
        self.visible_previews = (None, None);
        self.ended = None;
        self.finished = None;
        self.transcript_told = None;
        self.transcript_due = None;
        self.transcript_sent = None;
        self.update_previews();
        self.ended = self.last_end();
        self.finished = self.last_finished();
        let rotated = self.actor.as_ref().map(|actor| {
            let status = actor.status();
            RotatedSession {
                conversation_id: new_conversation_id,
                head_revision: status.head_revision,
                backend_session: status.backend_session,
            }
        });
        self.told = self.actor.as_ref().map(Actor::status);
        self.publish_view();
        match rotated {
            Some(rotated) => {
                let _ = answer.send(Ok(Ok(rotated)));
                Ok(())
            }
            None => {
                let _ = answer.send(Err(Unavailable::new(
                    "agent actor unavailable after rotation".to_string(),
                )));
                Ok(())
            }
        }
    }

    /// Something is asked of the agent's artifacts. What changed is published before the
    /// one who asked is answered, so that what it reads next is what it was told.
    fn handle_artifact(
        &mut self,
        want: &Want,
        answer: Answer<Result<Done, Refused>>,
    ) -> Result<(), ActorError> {
        let now = self.now_ms();
        let Some(actor) = self.actor.as_mut() else {
            return Ok(());
        };
        let pages = self.setup.blobs.as_ref();
        match library::carry_out(actor, &self.setup.record, want, now, pages) {
            Ok(carried) => {
                if let Some(item) = carried.taken_back {
                    self.queue_edit = Some(QueueEdit::Deleted(item));
                }
                for out in carried.outs {
                    self.after(out);
                }
                let _ = answer.send(Ok(carried.said));
                Ok(())
            }
            Err(error) => {
                let _ = answer.send(Err(unavailable(&error)));
                Err(error)
            }
        }
    }

    /// The goal tool, or an app for its user, asks something of the agent's goals. What the
    /// tool prints of a change is true once the change is written, and it is published
    /// before the one who asked is answered: the plan it reads next, from the routes or in
    /// the library, is the plan it was told.
    fn handle_goal(
        &mut self,
        ask: &goaltool::Ask,
        caller: GoalCaller,
        answer: Answer<ToolAnswer>,
    ) -> Result<(), ActorError> {
        let now = self.now_ms();
        let Some(actor) = self.actor.as_mut() else {
            return Ok(());
        };
        if let Some(active) = actor.active_delegation() {
            use goaltool::Ask as Goal;
            let guarded = matches!(
                ask,
                Goal::Create { .. }
                    | Goal::Step { .. }
                    | Goal::Act { .. }
                    | Goal::Finish { .. }
                    | Goal::Subgoal { .. }
            );
            let identity = match &caller {
                GoalCaller::Verified(id) => Some((id.as_str(), "owner", true)),
                GoalCaller::Peer(id, verified) => Some((id.as_str(), "peer", *verified)),
                GoalCaller::Default => Some((self.setup.record.agent_id.as_str(), "owner", false)),
                GoalCaller::System => None,
            };
            if guarded && let Some((id, kind, verified)) = identity {
                let ancestry = &self.setup.delegation_rejoin;
                if let Err(why) = clarp_kernel::goals::delegation::guard(
                    kind,
                    verified,
                    ancestry.descends_from(id, &active.delegate_agent_id),
                    ancestry.backend(id).as_deref(),
                ) {
                    let _ = answer.send(Ok(ToolAnswer::said(4, format!("agent_tasks: {why}"))));
                    return Ok(());
                }
            }
        }
        let owner = Owner {
            agent_id: &self.setup.record.agent_id,
            session: &self.setup.record.session,
        };
        if let goaltool::Ask::Subgoal {
            plan_id,
            action,
            data,
        } = ask
        {
            let verified = match &caller {
                GoalCaller::Verified(id) => Some(id.as_str()),
                _ => None,
            };
            let (said, written) =
                goaltool::subgoal(actor.goals(), plan_id, action, data, verified, now);
            let Some((change, event)) = written else {
                let _ = answer.send(Ok(said));
                return Ok(());
            };
            let out = actor.keep(
                &Kept {
                    goal: Some(&change),
                    subgoal_event: Some(&event),
                    ..Kept::default()
                },
                now,
            );
            match out {
                Ok(out) => {
                    self.after(out);
                    let _ = answer.send(Ok(said));
                    return Ok(());
                }
                Err(error) => {
                    let _ = answer.send(Err(unavailable(&error)));
                    return Err(error);
                }
            }
        }
        let (said, change) = with_goals(actor, now, |book, world| {
            goaltool::answer(book, owner, ask, world)
        });
        // A plan that is made is shown under the title it was given.
        let title = match ask {
            goaltool::Ask::Create { title, .. } => Some(title.trim()),
            _ => None,
        };
        use clarp_kernel::goals::ledger::Author;
        let author = match (&caller, ask) {
            (GoalCaller::Verified(id), _) => Author::Owner(Some(id)),
            (GoalCaller::Peer(id, verified), _) => Author::Peer(id, *verified),
            (GoalCaller::System, _) => Author::System,
            (_, goaltool::Ask::UserAct { .. }) => Author::User,
            (_, goaltool::Ask::Keeper { written, .. }) => Author::Keeper(&written.janitor_agent_id),
            _ => Author::Owner(None),
        };
        let written = match &change {
            Some(change) => keep_goal(actor, &self.setup.record, change, title, author, now),
            None => Ok(Outputs::default()),
        };
        match written {
            Ok(out) => {
                self.after(out);
                let _ = answer.send(Ok(said));
                Ok(())
            }
            Err(error) => {
                let _ = answer.send(Err(unavailable(&error)));
                Err(error)
            }
        }
    }

    /// Takes the library an agent brings from the Host it was on: every artifact as it
    /// was shown there, the pages of its reports kept first, all of it in one write.
    fn handle_library(
        &mut self,
        artifacts: &[(Value, Vec<Value>)],
        answer: Answer<Result<usize, String>>,
    ) -> Result<(), ActorError> {
        let now = self.now_ms();
        let Some(actor) = self.actor.as_mut() else {
            return Ok(());
        };
        let record = &self.setup.record;
        let maker = Maker {
            agent_id: &record.agent_id,
            session: &record.session,
            persona: &record.persona,
        };
        let mut arrived: Vec<Artifact> = Vec::new();
        for (shown, revisions) in artifacts {
            let here = |id: &str| {
                actor.artifacts().any(id).is_some()
                    || arrived.iter().any(|artifact| artifact.artifact_id == id)
            };
            let came = match actor.artifacts().taken_over(maker, shown, revisions, &here) {
                Ok(came) => came,
                Err(refused) => {
                    let _ = answer.send(Ok(Err(refused.message)));
                    return Ok(());
                }
            };
            for content in &came.pages {
                let name = reports::Page::of(content).blob();
                if let Err(error) = self.setup.blobs.put(&name, content.as_bytes()) {
                    let error = ActorError::Io(format!("a report's page was not kept: {error}"));
                    let _ = answer.send(Err(unavailable(&error)));
                    return Err(error);
                }
            }
            arrived.push(came.artifact);
        }
        let kept = Kept {
            artifacts: &arrived,
            ..Kept::default()
        };
        match actor.keep(&kept, now) {
            Ok(out) => {
                self.after(out);
                let _ = answer.send(Ok(Ok(arrived.len())));
                Ok(())
            }
            Err(error) => {
                let _ = answer.send(Err(unavailable(&error)));
                Err(error)
            }
        }
    }

    /// Takes the plans an agent brings from the Host it was on: each is written as it
    /// stood there, with the artifact it is shown as, and published before the answer.
    fn handle_plans(
        &mut self,
        source: &str,
        plans: &[crate::edge::MovedPlan],
        answer: Answer<Result<usize, String>>,
    ) -> Result<(), ActorError> {
        let now = self.now_ms();
        let Some(actor) = self.actor.as_mut() else {
            return Ok(());
        };
        let owner = Owner {
            agent_id: &self.setup.record.agent_id,
            session: &self.setup.record.session,
        };
        let mut outs = Vec::new();
        let mut taken = Ok(0);
        let imports: Vec<_> = plans
            .iter()
            .map(|p| {
                (
                    p.plan["plan_id"].as_str().unwrap_or("").to_owned(),
                    p.events.as_deref().unwrap_or_default(),
                )
            })
            .collect();
        if let Err(why) = actor.validate_goal_import(&imports) {
            let _ = answer.send(Ok(Err(why.to_string())));
            return Ok(());
        }
        let import_high = imports
            .iter()
            .filter_map(|(_, rows)| rows.last().map(|e| e.event_id))
            .max()
            .unwrap_or(0);
        let entering_existing = actor.next_goal_event_id()? > 1;
        for moved in plans {
            let change = match actor
                .goals()
                .taken_over(owner, &moved.plan, &moved.documents)
            {
                Ok(change) => change,
                Err(why) => {
                    taken = Err(why.0);
                    break;
                }
            };
            let shown = if actor.artifacts().of_plan(&change.plan.plan_id).is_none() {
                plan_shown(
                    actor,
                    &self.setup.record,
                    &change,
                    Some(&change.plan.title),
                    now,
                )
            } else {
                None
            };
            let kept = Kept {
                goal: Some(&change),
                imported_events: moved.events.as_deref(),
                author: clarp_kernel::goals::ledger::Author::Legacy,
                entry_source: entering_existing.then_some(source),
                import_high,
                artifacts: shown.as_slice(),
                ..Kept::default()
            };
            let written = actor.keep(&kept, now);
            match written {
                Ok(out) => outs.push(out),
                Err(error) => {
                    let _ = answer.send(Err(unavailable(&error)));
                    return Err(error);
                }
            }
            taken = taken.map(|count| count + 1);
        }
        for out in outs {
            self.after(out);
        }
        let _ = answer.send(Ok(taken));
        Ok(())
    }

    fn handle(&mut self, ask: Ask) -> Result<(), ActorError> {
        let ask = match ask {
            Ask::NativeGoal {
                action,
                objective,
                answer,
            } => {
                return self.request_native_goal(action, objective, answer);
            }
            Ask::NativeGoalReply { result, answer } => {
                return self.finish_native_reply(result, answer);
            }
            Ask::NativeGoalSeen(state) => return self.observe_native(state),
            Ask::NativeGoalReconciled(result) => return self.finish_native_reconcile(result),
            Ask::NativeGoalWatchLost => {
                self.lost_native_watch();
                return Ok(());
            }
            Ask::NativeGoalRetired { thread, released } => {
                return self.finish_native_retirement(&thread, released);
            }
            Ask::ClaudeLane(ask) => {
                self.claude_lane_ask(ask);
                return Ok(());
            }
            Ask::CodexLaneFull(order) => {
                self.codex_bypass = Some((order.turn, order.attempt));
                if self.terminals > 0 {
                    self.behind_terminal = Some(order);
                } else {
                    self.carry_out_now(Action::Launch(order));
                }
                return Ok(());
            }
            // A Claude lane runs on the login it started with: it leaves once idle, and the
            // next turn starts on the new login (review of #774). The actor is told as before.
            Ask::LoginChanged => {
                self.end_claude_lane();
                Ask::LoginChanged
            }
            Ask::MuseTake => {
                self.muse_take();
                return Ok(());
            }
            Ask::MuseTaken => {
                self.muse_taken();
                return Ok(());
            }
            Ask::MuseMissed(order) => {
                self.muse_missed(order);
                return Ok(());
            }
            Ask::OpenCodeOwnServer(order) => {
                self.opencode_own_server(order);
                return Ok(());
            }
            other => other,
        };
        let mut ask = ask;
        // What the owner's send does while the agent works is read against the turn as its
        // spool says it is now (feature `send_while_busy`). A take-over is said direct from
        // here on, so that what holds the turn for the tool's own takeover lets it go first.
        if let Ask::Send {
            message,
            admission,
            reservation: None,
            marks,
            while_busy,
            ..
        } = &mut ask
            && let Busy::Asked(asked) = *while_busy
        {
            loop {
                let (read, more) = self.spool_step()?;
                self.after(read);
                self.tell_shown();
                if !more {
                    break;
                }
            }
            let plan =
                self.plan_while_busy(asked, message, *admission, marks.coordination.is_some());
            if matches!(plan, Plan::Direct(_)) {
                *admission = Admission::Direct;
            }
            *while_busy = Busy::Planned(plan);
        }
        // A Stop of the fork's turn touches nothing of the agent's own: its goals, its
        // takeover, its pool.
        let fork_stop = matches!(
            &ask,
            Ask::Stop {
                fork_first: true,
                ..
            }
        ) && self.actor.as_ref().is_some_and(Actor::fork_runs);
        if matches!(&ask, Ask::Stop { .. })
            && !fork_stop
            && self
                .actor
                .as_ref()
                .is_some_and(|actor| actor.moved().is_none())
        {
            self.stop_native_goal()?;
        }
        if matches!(&ask, Ask::AccountStop) {
            self.hold_native_for_account()?;
        }
        if !fork_stop
            && matches!(
                &ask,
                Ask::Stop { .. }
                    | Ask::Hold { .. }
                    | Ask::SetMove { to: Some(_), .. }
                    | Ask::Withdraw { .. }
                    | Ask::Reword { .. }
                    | Ask::SendNow { .. }
                    | Ask::TakeOver { .. }
                    | Ask::Send {
                        admission: Admission::Direct,
                        ..
                    }
            )
            && let Some((from, socket)) = self
                .actor
                .as_ref()
                .and_then(Actor::selected_takeover_socket)
        {
            // Release is ordered against the consume in the shim. Once it replies, a
            // missing marker means the old tool was never committed for takeover. If
            // the commit won, finish its journal batch before applying this command.
            let replied = crate::launcher::takeover_request(&socket, clarp_shim::Request::Release)
                .and_then(|reply| reply.let_go)
                .is_some();
            let now = self.now_ms();
            if let Some(actor) = self.actor.as_mut() {
                let out = actor.spool_changed(now)?;
                if replied && !actor.selected_takeover_has_marker()? {
                    actor.clear_takeover(from, now)?;
                }
                let defer = actor.selected_takeover().is_some();
                self.after(out);
                if defer {
                    self.takeover_wait.push_back(ask);
                    return Ok(());
                }
            }
        }
        let mut ask = match ask {
            Ask::OpenTerminal { answer } => {
                if let Some(actor) = self.actor.as_ref()
                    && let Err(why) = actor.require_here()
                {
                    let _ = answer.send(Err(unavailable(&why)));
                    return Ok(());
                }
                // The terminal takes up the tool's own conversation: while a turn's tool may
                // write it, the terminal is refused rather than opened as a second writer
                // (issue #770). Asked here, in the agent's thread, so no turn starts between
                // the look and the terminal counted as open.
                if self.turn_runs() {
                    let _ = answer.send(Err(Unavailable::turn_runs()));
                    return Ok(());
                }
                let result = self.terminal(true);
                let _ = answer.send(
                    result
                        .as_ref()
                        .map(|_| TerminalLease(self.tx.clone()))
                        .map_err(unavailable),
                );
                return result;
            }
            Ask::Artifact { want, answer } => return self.handle_artifact(&want, answer),
            Ask::ChangeTool { change, answer } => return self.handle_change_tool(&change, answer),
            Ask::RotateSession {
                conversation_id,
                seed,
                answer,
            } => return self.handle_rotate_session(conversation_id, seed, answer),
            Ask::TransitHold { held, answer } => {
                let held = held || self.setup.record.backend == clarp_backend::LEGACY_AGY;
                let now = self.now_ms();
                let Some(actor) = self.actor.as_mut() else {
                    let _ = answer.send(Err(Unavailable::new("the agent is not open".to_string())));
                    return Ok(());
                };
                if let Err(why) = actor.require_here() {
                    let _ = answer.send(Err(unavailable(&why)));
                    return Ok(());
                }
                match actor.hold_for_transit(held, now) {
                    Ok(out) => {
                        let offer = held.then(|| actor.transit_checkpoint_offer()).flatten();
                        self.after(out);
                        if let Some(offer) = offer {
                            self.request_transit_checkpoint(offer);
                        }
                        let _ = answer.send(Ok(()));
                        return Ok(());
                    }
                    Err(error) => {
                        let _ = answer.send(Err(unavailable(&error)));
                        return Err(error);
                    }
                }
            }
            Ask::TakePlans {
                source,
                plans,
                answer,
            } => return self.handle_plans(&source, &plans, answer),
            Ask::TakeLibrary { artifacts, answer } => {
                return self.handle_library(&artifacts, answer);
            }
            Ask::Goal {
                ask,
                caller,
                answer,
            } => return self.handle_goal(&ask, caller, answer),
            Ask::Amended { record, taken } => {
                self.amended(*record);
                // What it last finished is told by the name it now has.
                if self.finished.is_some() && self.actor.is_some() {
                    self.finished = self.last_finished();
                    self.publish_view();
                }
                let _ = taken.send(());
                return Ok(());
            }
            Ask::VisitProvider(native) => {
                self.visit_idle_provider(native);
                return Ok(());
            }
            Ask::Terminal { open } => {
                self.terminal(open)?;
                return Ok(());
            }
            Ask::ClaimLine { answer } => {
                return self.handle_speech(
                    |actor, now| {
                        Ok(actor.claim_line(now)?.map(|line| {
                            let owner_reply = actor.line_answers_owner(&line);
                            ClaimedLine { line, owner_reply }
                        }))
                    },
                    answer,
                );
            }
            Ask::LineBegun {
                id,
                clip,
                asked,
                event_id,
                answer,
            } => {
                let begun = |actor: &mut Actor, now| {
                    let asked = (asked.0.as_str(), asked.1.as_str());
                    let begun =
                        actor.line_begun(&id, (clip.0, clip.1.as_str()), asked, event_id, now);
                    begun.map(|line| line.is_some())
                };
                return self.handle_speech(begun, answer);
            }
            Ask::LineEnded {
                id,
                clip,
                outcome,
                answer,
            } => {
                let ended = |actor: &mut Actor, now| {
                    let outcome = match &outcome {
                        Ok(spoke) => Ok(Said {
                            bytes: spoke.bytes,
                            provider: &spoke.provider,
                            voice: &spoke.voice,
                        }),
                        Err(why) => Err(why.as_str()),
                    };
                    let ended = actor.line_ended(&id, clip, outcome, now);
                    ended.map(|line| line.is_some())
                };
                return self.handle_speech(ended, answer);
            }
            Ask::LineAnnounced {
                clip,
                event_id,
                across,
                answer,
            } => {
                let announced =
                    |actor: &mut Actor, now| actor.line_announced(clip, (event_id, across), now);
                return self.handle_speech(announced, answer);
            }
            Ask::MirrorPlayback(book) => {
                self.playback_to_mirror = Some(book);
                return Ok(());
            }
            other => other,
        };
        let now = self.now_ms();
        // How the journal names this thread when a part of this request holds it long.
        let thread = self.thread_name();
        // A tool whose running turn takes another message on its input (Claude Code, agy-acp)
        // is offered the user's. A Codex, Muse or OpenCode turn takes steered words only on its
        // lane, and only while the owner's setting runs chat turns there: with it off, a goal
        // turn is not steered, as before (review of 23 Nov 2026). The actor reads from the
        // turn's spool whether it can, and decides by the message's text.
        let transit_holds_queue = self.actor.as_ref().is_some_and(Actor::transit_holds_queue);
        let mut can_offer_steering = match self.setup.backend.steers() {
            clarp_backend::Steers::Stdin => true,
            clarp_backend::Steers::Words => self.chat_lane(),
            clarp_backend::Steers::No => false,
        } && match &ask {
            Ask::Send {
                message,
                admission,
                reservation: None,
                marks,
                ..
            } => {
                let direct_user = *admission == Admission::Queue
                    && message.origin.is_user_send()
                    && marks.coordination.is_none();
                let desk_relay = *admission == Admission::Later
                    && marks.user_word
                    && marks.coordination.is_some();
                !transit_holds_queue && (direct_user || desk_relay)
            }
            // The owner asks for a waiting message of theirs to be read in (issue 867).
            Ask::Steer { .. } => true,
            _ => false,
        } && !matches!(
            &ask,
            Ask::Send {
                while_busy: Busy::Planned(Plan::Wait(_)),
                ..
            }
        );
        if can_offer_steering {
            // Read any input fence that reached the spool before this send, even if its
            // wakeup is still behind the send in the mailbox: to its end, each window shown
            // as soon as it is on disk (issue 831).
            let _held = crate::held::Held::new(&thread, "a send's reading of the spool first");
            loop {
                let (read, more) = self.spool_step()?;
                self.after(read);
                self.tell_shown();
                if !more {
                    break;
                }
            }
        }
        // The owner's message never waits behind a turn that is not a person's (issue 839):
        // another agent's, a trigger's, a goal's wake. Where that turn takes it on its input
        // now, it is steered in and nothing is cut: from its reading on, the turn is his and
        // its words are shown in his chat (rule FU). Where it cannot be steered and no
        // conversation fork answers it beside that turn, it is said direct: the turn makes way
        // at once and the owner's starts, and the agent is left a note behind it to take the
        // cut work up again.
        let mut made_way = None;
        if let Ask::Send {
            message,
            admission,
            reservation: None,
            marks,
            while_busy,
            ..
        } = &mut ask
            && *admission == Admission::Queue
            && marks.coordination.is_none()
            && !transit_holds_queue
            // The owner asked for it to wait for the running turn (feature `send_while_busy`).
            && !matches!(while_busy, Busy::Planned(Plan::Wait(_) | Plan::Steer))
            && let Some(actor) = self.actor.as_ref()
            && let Some(goes) = actor.owner_goes_first(&message.origin)?
            && !(can_offer_steering && actor.can_steer(message))
            && !(Actor::fork_answers(message)
                && actor.fork_beside()?.is_some()
                && crate::conversation_forks::may_fork(
                    &self.setup.record.backend,
                    chat_view(&self.setup),
                    &self.setup.record.agent_id,
                    &self.setup.record.session,
                ))
        {
            *admission = Admission::Direct;
            made_way = goes.note.map(|note| (note, goes.coordination));
            can_offer_steering = false;
        } else if let Ask::Send {
            message,
            reservation: None,
            while_busy: Busy::Planned(Plan::Direct(_)),
            ..
        } = &ask
            && let Some(actor) = self.actor.as_ref()
            && let Some(goes) = actor.owner_goes_first(&message.origin)?
        {
            // The owner's take-over of a turn that was not a person's leaves the agent the
            // same note to take its work up again, as `POST /turn-queue/<id>/take-over` does.
            made_way = goes.note.map(|note| (note, goes.coordination));
        }
        let Some(actor) = self.actor.as_mut() else {
            return Ok(());
        };
        // A message may start a turn, and a turn's tool is told what holds when it starts:
        // the owner's settings and file are read now.
        if matches!(ask, Ask::Send { .. }) {
            let told = self.setup.telling.of(&self.setup.record);
            // The Codex lane is started with what the profile says of the agent, and is
            // started again when that changes: the same as the turn's tool is told.
            self.setup.profile.told = Some(told.clone());
            actor.retell(Some(told));
            // Whether its turns that answer another agent are shown as such: the key may have
            // been read since the agent was opened.
            actor.hide_coordination(clarp_kernel::coordination::can_leave_note(
                &self.setup.record.agent_id,
                Some(&self.setup.record.backend),
                self.setup.turns.has_key(),
            ));
        }
        let (out, owed) = match ask {
            Ask::NativeGoal { .. }
            | Ask::NativeGoalReply { .. }
            | Ask::NativeGoalSeen(_)
            | Ask::NativeGoalWatchLost
            | Ask::NativeGoalReconciled(_)
            | Ask::NativeGoalRetired { .. }
            | Ask::ClaudeLane(_)
            | Ask::CodexLaneFull(_)
            | Ask::MuseMissed(_)
            | Ask::MuseTake
            | Ask::MuseTaken
            | Ask::OpenCodeOwnServer(_) => unreachable!("lane asks handled above"),
            Ask::SetMove { to, answer } => {
                let held = self
                    .held
                    .as_ref()
                    .or(self.behind_terminal.as_ref())
                    .map(|order| order.turn);
                let was_moved = actor.moved().is_some();
                let (receipt, out) = match actor.set_move(to, held, now) {
                    Ok(done) => done,
                    Err(error) => {
                        let refusal = unavailable(&error);
                        let expected = refusal.1.is_some();
                        let _ = answer.send(Err(refusal));
                        return if expected { Ok(()) } else { Err(error) };
                    }
                };
                if receipt.changed && !was_moved {
                    self.behind_terminal = None;
                }
                self.after(out);
                if receipt.changed {
                    // The conversation goes to another Host: a lane kept for it here leaves.
                    if receipt.moved.is_some() {
                        self.end_claude_lane();
                        self.end_muse_lane();
                    }
                    self.setup
                        .hub
                        .publish(wire::roster("agent-moved", &self.setup.record.session), now);
                    if receipt.moved.is_none() {
                        self.settle_requests()?;
                    }
                }
                let _ = answer.send(Ok(receipt));
                return Ok(());
            }
            Ask::LaunchPermit {
                turn,
                attempt,
                answer,
            } => {
                if !actor.launch_pending(turn, attempt) {
                    let _ = answer.send(false);
                } else if actor.moved().is_some() {
                    let held = actor.refuse_moved_launch(turn, now)?;
                    self.after(held);
                    // A lane this turn started, or had take its session, before it asked (issue
                    // 833) leaves too: the move's own end may have run before that start.
                    self.end_claude_lane();
                    self.end_muse_lane();
                    let _ = answer.send(false);
                } else if actor.is_leader_tick()
                    && !self
                        .setup
                        .teams
                        .as_ref()
                        .is_some_and(|teams| teams.nudge_allowed(&self.setup.record.agent_id))
                {
                    let refused = actor.refuse_leader_launch(turn, now)?;
                    self.after(refused);
                    let _ = answer.send(false);
                } else {
                    let _ = answer.send(true);
                }
                return Ok(());
            }
            Ask::Send {
                message,
                admission,
                reservation,
                mut marks,
                while_busy,
                answer,
            } => {
                if let Err(why) = actor.require_here() {
                    let _ = answer.send(Err(unavailable(&why)));
                    return Ok(());
                }
                if message.origin.name() == clarp_kernel::teams::runtime::LEADER_TICK
                    && !self
                        .setup
                        .teams
                        .as_ref()
                        .is_some_and(|teams| teams.nudge_allowed(&self.setup.record.agent_id))
                {
                    let why = clarp_kernel::teams::runtime::NUDGE_DISABLED;
                    let _ = answer.send(Err(Unavailable::new(why.into())));
                    return Ok(());
                }
                let waits = matches!(while_busy, Busy::Planned(Plan::Wait(_)));
                marks.wait_for_turn = waits;
                let live = actor.live_turn();
                let held = crate::held::Held::new(&thread, "a send's commit");
                let mut sent = actor
                    .send_marked(&message, admission, reservation, &marks, now)
                    .map(|sent| match sent {
                        Ok((sent, out)) => (Ok(sent), out),
                        Err(taken) => (Err(taken), Outputs::default()),
                    });
                drop(held);
                if !matches!(&sent, Ok((Ok(sent), _)) if !sent.duplicate && sent.turn.is_some()) {
                    made_way = None;
                }
                if let Ok((Ok(sent), out)) = &mut sent
                    && !sent.duplicate
                    && let Some(turn) = sent.turn
                {
                    if let Some(c) = &self.setup.hub.capture {
                        c.turn(now, "accepted", &self.setup.record.agent_id, turn.0);
                    }
                    // In Conversation view, a message of the user's to an agent whose own turn
                    // works for other agents is answered at once by its fork (issue 718).
                    let direct_user = admission == Admission::Queue
                        && message.origin.is_user_send()
                        && marks.coordination.is_none();
                    // One the owner asked to wait for the running turn waits for it.
                    let forked = if sent.queued
                        && !transit_holds_queue
                        && direct_user
                        && !waits
                        && crate::conversation_forks::may_fork(
                            &self.setup.record.backend,
                            chat_view(&self.setup),
                            &self.setup.record.agent_id,
                            &self.setup.record.session,
                        ) {
                        let (taken, fork) = actor.fork_take(turn, now)?;
                        if taken {
                            out.actions.extend(fork.actions);
                            out.changed.status |= fork.changed.status;
                            out.changed.queue |= fork.changed.queue;
                        }
                        taken
                    } else {
                        false
                    };
                    let steer = if forked {
                        None
                    } else if sent.queued
                        && can_offer_steering
                        && let Some(uuid) = message
                            .trace_id
                            .as_deref()
                            .and_then(clarp_kernel::takeover::prompt_uuid)
                    {
                        // The user's older messages that wait go in first (issue 839).
                        out.actions.extend(actor.steer_older(turn, now)?);
                        actor.steer_active(turn, uuid, &message.text, now)?
                    } else {
                        None
                    };
                    // What the owner's send did while the agent worked (feature
                    // `send_while_busy`). One the turn could not take yet waits, and is read in
                    // once the turn can take it.
                    sent.while_busy = match while_busy {
                        Busy::Planned(Plan::Steer) if sent.queued || forked => {
                            if steer.is_none()
                                && !forked
                                && let Some(live) = live
                            {
                                self.steer_pending.push((live, turn));
                            }
                            Some(BusyDone::as_asked(WhileBusy::Steer))
                        }
                        Busy::Planned(Plan::Wait(done)) if sent.queued => Some(done),
                        Busy::Planned(Plan::Direct(done)) => Some(done),
                        _ => None,
                    };
                    if let Some(action) = steer {
                        out.actions.push(action);
                    } else if forked {
                    } else if sent.queued
                        && !waits
                        && matches!(self.setup.record.backend.as_str(), "claude" | "agy")
                        && let Ok(Some(offer)) = actor.request_takeover_hold(turn, now)
                        && let Some(program) = clarp_backend::program(&self.setup.record.backend)
                    {
                        let tx = self.tx.clone();
                        let backend = self.setup.record.backend.clone();
                        let versions = self.setup.versions.clone();
                        self.setup.runtime.spawn(async move {
                            if !crate::takeover::can_use(&backend, program.into(), &versions).await
                            {
                                return;
                            }
                            let socket = offer.socket.clone();
                            let request = clarp_shim::Request::Hold {
                                ms: clarp_shim::HOLD_MOST_MS,
                            };
                            let held = tokio::task::spawn_blocking(move || {
                                crate::launcher::takeover_request(&socket, request)
                                    .and_then(|reply| reply.held)
                            })
                            .await;
                            if let Ok(Some(held)) = held {
                                let _ = tx.send(Ask::TakeoverHeld { offer, held });
                            }
                        });
                    }
                }
                answered(sent, answer)?
            }
            Ask::LeaveNote {
                turn,
                id,
                text,
                answer,
            } => {
                let left = actor.leave_note(turn, &id, &text, now);
                let left = left.map(|(noted, out)| {
                    // Only a note written now tells the user: one asked again was told.
                    let told = match &noted {
                        clarp_actor::Noted::Written { id, .. } => {
                            Some(wire::note_notification(&self.setup.record, id, &text, now))
                        }
                        _ => None,
                    };
                    ((noted, told), out)
                });
                if let Ok(((_, Some(Ok(told))), _)) = &left {
                    let record = &self.setup.record;
                    let mut told = told.clone();
                    // The owner's choice of updates, for the push and for a desk's popup.
                    let directory = self.setup.hub.queue_directory();
                    let event = clarp_kernel::notify_events::Event::Update;
                    let alert =
                        crate::notify_settings::alerts_in(directory.as_deref(), event, record);
                    told["event"] = json!(event.id());
                    told["alert"] = json!(alert);
                    told["message_id"] = told["source_message_id"].clone();
                    let order = crate::pusher::Order::observe(self.setup.clock.as_ref());
                    order.event(&mut told);
                    let (body_loc, extra) = crate::pusher::preview_keys(record, &told);
                    // A phone that is not listening is pushed to, when the rule says so.
                    if told["push"] == true && alert {
                        self.setup.pusher.turn_done(TurnDone {
                            order,
                            badge: true,
                            unread: true,
                            session: record.session.clone(),
                            persona: record.persona.clone(),
                            notification_id: told["notification_id"]
                                .as_str()
                                .unwrap_or("")
                                .to_string(),
                            preview: crate::pusher::preview_of(
                                record,
                                told["preview"].as_str().unwrap_or(""),
                            ),
                            needs_response: actor.artifacts().has_pending_decision(now),
                            event,
                            agent_id: record.agent_id.clone(),
                            message_id: told["message_id"].as_str().unwrap_or("").to_string(),
                            category: crate::pusher::REPLY_CATEGORY.to_string(),
                            body_loc,
                            extra,
                            ..TurnDone::default()
                        });
                    }
                    self.setup.hub.publish(told, now);
                }
                answered(left, answer)?
            }
            // While the agent's conversation fork runs a turn, a Stop is the fork's: the user
            // stops what they talk to, never the agent's own turn by mistake. That one takes a
            // Stop that names it (`target: main`). One step, so the fork cannot end in between.
            Ask::Stop {
                fork_first: true,
                answer,
                ..
            } if actor.fork_runs() => {
                let (_, out) = actor.fork_halt();
                let queue = actor.queue_state();
                let stopped = Stopped {
                    told: 1,
                    goals_paused: 0,
                    paused: queue.paused,
                    waiting: queue.listed,
                };
                answered(Ok((stopped, out)), answer)?
            }
            Ask::Stop {
                by,
                start_waiting,
                answer,
                ..
            } => {
                // The turn is no longer the agent's to finish: the pool of its tool's
                // accounts does not wait for it, and does not take it up.
                if let (Some(pool), Some(_)) = (self.setup.pool(), self.pooled) {
                    pool.disowned(&self.setup.record.agent_id);
                }
                // A Stop holds the agent's goals too: each one that is being worked is paused
                // until someone resumes it, so that none wakes the agent the user just stopped.
                let reason = clarp_kernel::control::paused_by(&by);
                let stopped = if start_waiting {
                    actor.stop_and_start_waiting(by, now)
                } else {
                    actor.stop_as(by, now)
                };
                let stopped = stopped.and_then(|(told, mut out)| {
                    let paused = with_goals(actor, now, |book, world| book.stopped(&reason, world));
                    for change in &paused {
                        let kept = keep_goal(
                            actor,
                            &self.setup.record,
                            change,
                            None,
                            clarp_kernel::goals::ledger::Author::User,
                            now,
                        )?;
                        out.changed.goals |= kept.changed.goals;
                        out.changed.artifacts |= kept.changed.artifacts;
                    }
                    Ok(((told, paused.len()), out))
                });
                let queue = actor.queue_state();
                let stopped = stopped.map(|((told, goals_paused), out)| {
                    let stopped = Stopped {
                        told,
                        goals_paused,
                        paused: queue.paused,
                        waiting: queue.listed,
                    };
                    (stopped, out)
                });
                answered(stopped, answer)?
            }
            Ask::Repair { by, answer } => {
                answered(actor.repair(by, now).map(|out| ((), out)), answer)?
            }
            // The mailbox alone: the agent's goals stay as they are, and wait with it.
            Ask::Hold { by, answer } => {
                if let Err(why) = actor.require_here() {
                    let _ = answer.send(Err(unavailable(&why)));
                    return Ok(());
                }
                answered(actor.stop_as(by, now).map(|(_, out)| ((), out)), answer)?
            }
            Ask::Resume { by, answer } => {
                if let Err(why) = actor.require_here() {
                    let _ = answer.send(Err(unavailable(&why)));
                    return Ok(());
                }
                let resumed = actor.resume(&by, now);
                self.let_go_by_hand = true;
                let queue = actor.queue_state();
                answered(resumed.map(|(held, out)| ((held, queue), out)), answer)?
            }
            Ask::StartAgain { answer } => {
                if let Err(why) = actor.require_here() {
                    let _ = answer.send(Err(unavailable(&why)));
                    return Ok(());
                }
                answered(actor.start_again(now), answer)?
            }
            Ask::Queue { answer } => {
                let waiting = actor.queue().map(|waiting| (waiting, actor.queue_state()));
                return read(waiting, answer);
            }
            Ask::Experience { since, now, answer } => {
                let facts = actor.queue().and_then(|queue| {
                    let status = actor.status();
                    let parked = status.live.and_then(|live| {
                        live.parked
                            .filter(|turn| {
                                clarp_kernel::experience::is_user_wait(
                                    &turn.origin,
                                    &live.client_id,
                                    actor.live_sender_agent_id(turn.id).is_some(),
                                )
                            })
                            .map(|turn| turn.accepted_at_ms)
                    });
                    Ok(crate::experience_watch::AgentFacts {
                        queue,
                        parked,
                        paused: status.paused,
                        window: actor.experience_window(since, now)?,
                    })
                });
                return read(facts, answer);
            }
            Ask::OpeningRow { id, answer } => return read(actor.opening_row(&id), answer),
            Ask::Fate { message_id, answer } => return read(actor.fate_of(&message_id), answer),
            Ask::UnrunRequest {
                message_id,
                requester,
                answer,
            } => {
                return read(actor.unrun_request(&message_id, &requester), answer);
            }
            Ask::Standing { turn, answer } => return read(actor.standing_of(turn), answer),
            Ask::RunningTrace { turn, answer } => return read(actor.running_trace(turn), answer),
            Ask::Shown { answer } => return read(Ok(actor.shown_whole(now)), answer),
            Ask::SaidSoFar { most, answer } => return read(actor.said_so_far(most), answer),
            Ask::Import {
                from,
                backend_session,
                rows,
                answer,
            } => answered(actor.import(&from, backend_session, rows, now), answer)?,
            Ask::TakeUp {
                helpers,
                session,
                rows,
                answer,
            } => {
                let result = actor.take_up(&session, rows, now);
                if matches!(&result, Ok((Ok(_), _)))
                    && let Some(source) = helpers
                {
                    self.helper_source = Some(source);
                    self.helper_owner = Some((self.setup.record.cwd.clone(), session));
                    self.helper_generation += 1;
                }
                answered(result, answer)?
            }
            Ask::RefreshTelling => {
                let told = self.setup.telling.of(&self.setup.record);
                self.setup.profile.told = Some(told.clone());
                actor.retell(Some(told));
                return Ok(());
            }
            Ask::ExpireProviderLinks(native) => {
                if actor.expire_provider_links(&native, now)? {
                    self.publish_view();
                }
                return Ok(());
            }
            Ask::HistoricalRead {
                source,
                visit,
                generation,
            } => {
                if generation != self.helper_generation {
                    return Ok(());
                }
                self.historical_reading = false;
                if let Some(visit) = visit {
                    if source.has_uncommitted_bytes(&visit.cursor) {
                        self.historical_sources.insert(visit.native.clone(), source);
                    }
                    let revisions = &self.setup.revisions;
                    let out = actor.apply_provider_visit(visit, now, || revisions.next(now))?;
                    self.after(out);
                }
                return Ok(());
            }
            Ask::HelperRead {
                source,
                provider,
                more_helpers,
                cwd,
                session,
                generation,
                changed,
            } => {
                if self.helper_generation == generation {
                    if self.setup.record.cwd == cwd
                        && actor
                            .helper_context()
                            .1
                            .unwrap_or(&self.setup.profile.conversation_id)
                            == session.as_str()
                    {
                        {
                            if provider.is_none() {
                                self.provider_retry_at =
                                    Some(Instant::now() + Duration::from_secs(1));
                            }
                            if more_helpers {
                                self.helper_clock.finish_later();
                            }
                            let mut jobs_changed = false;
                            if let Some(visit) = provider {
                                let more = !visit.eof;
                                let revisions = &self.setup.revisions;
                                let applied = actor
                                    .apply_provider_visit(visit, now, || revisions.next(now))?;
                                jobs_changed = applied.changed.jobs;
                                if more && actor.helper_context().0 {
                                    self.provider_requested = true;
                                }
                            }
                            actor.track_helpers(&mut self.helper_rows)?;
                            let mut out = actor.refresh_helpers(
                                &mut self.helper_rows,
                                changed,
                                now,
                                |cell, imported, turn| source.apply(cell, imported, turn),
                            )?;
                            if out.changed.conversation {
                                self.helper_change_session = Some(session);
                            }
                            out.changed.jobs |= jobs_changed;
                            if out.changed.conversation || out.changed.jobs {
                                self.after(out);
                            }
                        }
                        self.helper_source = Some(source);
                    } else {
                        self.helper_source = Some(Default::default());
                        self.helper_owner = None;
                    }
                }
                return Ok(());
            }
            Ask::Withdraw { turn, by, answer } => {
                let item = actor.queue_item(turn)?;
                let withdrawn = actor.withdraw(turn, &by, now);
                if matches!(withdrawn, Ok((true, _))) {
                    self.queue_edit = item.map(QueueEdit::Deleted);
                }
                let queue = actor.queue_state();
                answered(withdrawn.map(|(was, out)| ((was, queue), out)), answer)?
            }
            Ask::SendNow {
                turn,
                by,
                speak,
                answer,
            } => {
                if let Err(why) = actor.require_here() {
                    let _ = answer.send(Err(unavailable(&why)));
                    return Ok(());
                }
                let sent = actor.send_now(turn, &by, speak, now);
                if matches!(&sent, Ok((ByHand::AtWork, out)) if out.changed.queue) {
                    self.queue_edit = Some(QueueEdit::Changed);
                }
                answered(sent, answer)?
            }
            Ask::Steer { turn, answer } => {
                if let Err(why) = actor.require_here() {
                    let _ = answer.send(Err(unavailable(&why)));
                    return Ok(());
                }
                let steered = actor.steer_waiting(turn, can_offer_steering, now);
                answered(steered, answer)?
            }
            Ask::TakeOver { turn, by, answer } => {
                if let Err(why) = actor.require_here() {
                    let _ = answer.send(Err(unavailable(&why)));
                    return Ok(());
                }
                let taken = actor.take_over(turn, &by, now).map(|(taken, goes, out)| {
                    // A turn that was not a person's leaves the agent a note to take its work
                    // up again, as when the owner's message is said direct.
                    made_way =
                        goes.and_then(|goes| goes.note.map(|note| (note, goes.coordination)));
                    (taken, out)
                });
                answered(taken, answer)?
            }
            Ask::Reword {
                turn,
                text,
                speak,
                answer,
            } => {
                let item = actor.queue_item(turn)?;
                let reworded = actor.reword(turn, &text, speak, now);
                if matches!(reworded, Ok((Reworded::Done, _))) {
                    self.queue_edit = item.map(|item| QueueEdit::Edited { item, text });
                }
                answered(reworded, answer)?
            }
            Ask::Note { id, text, answer } => answered(actor.note(&id, &text, now), answer)?,
            Ask::Tail {
                limit,
                which,
                answer,
            } => {
                // A chat once read as a helper's stays one ([`Actor::chat_of`]).
                let which = actor.chat_of(which, now);
                return read(actor.tail_of(limit, which), answer);
            }
            Ask::After {
                revision,
                limit,
                which,
                answer,
            } => {
                let which = actor.chat_of(which, now);
                return read(actor.after_of(revision, limit, which), answer);
            }
            Ask::Before {
                id,
                limit,
                which,
                answer,
            } => {
                let which = actor.chat_of(which, now);
                return read(actor.before_of(&id, limit, which), answer);
            }
            Ask::Label { text, answer } => {
                answered(actor.label(&text, now).map(|out| ((), out)), answer)?
            }
            Ask::RetireLabel { set_at_ms, answer } => {
                answered(actor.retire_label(set_at_ms, now), answer)?
            }
            Ask::Job {
                mut command,
                origin,
                answer,
            } => {
                if let (JobCommand::Register { metadata, .. }, Some(origin)) =
                    (&mut command, origin)
                {
                    let bound = actor.helper_context().1.filter(|native| {
                        actor
                            .provider_session(native)
                            .is_some_and(|s| s.ended_at.is_none() || s.newest_owner().is_some())
                    });
                    *metadata = origin
                        .metadata(
                            &self.setup.record.agent_id,
                            &self.setup.record.backend,
                            bound,
                        )
                        .unwrap_or(Value::Null);
                }
                answered(
                    actor.job(command, now, || self.setup.revisions.next(now)),
                    answer,
                )?
            }
            Ask::Publish { assets, answer } => {
                let kept = Kept {
                    media: &assets,
                    ..Kept::default()
                };
                answered(actor.keep(&kept, now).map(|out| ((), out)), answer)?
            }
            Ask::JobRecord { id, answer } => {
                return read(Ok(actor.jobs().get(&id).cloned()), answer);
            }
            Ask::JobTimeline { id, limit, answer } => {
                return read(actor.job_timeline(&id, limit), answer);
            }
            Ask::Delegation { command, answer } => {
                let result = (|| -> Result<DelegationState, ActorError> {
                    let mut version = None;
                    let mut activity = None;
                    let mut baseline = 0;
                    let mut applied = None;
                    let (prior, accepted) = match command {
                        #[cfg(test)]
                        DelegationCommand::Receipt { id, caller } => {
                            let written = actor.as_delegate(&id, Some(&caller), |a| {
                                a.keep(
                                    &Kept {
                                        applied_cursor: Some((&id, 0)),
                                        ..Kept::default()
                                    },
                                    now,
                                )
                            })?;
                            (None, written.is_some())
                        }
                        DelegationCommand::ListenerRead(id, caller, initial, known) => {
                            let accepted = actor.admits_delegate(&id, Some(&caller));
                            if accepted {
                                let progress = actor.applied_bookkeeping(&id, initial)?;
                                version = Some(actor.activity_version(&progress)?);
                                if version != known {
                                    activity = Some(actor.listener_activity(
                                        &id,
                                        &caller,
                                        &progress,
                                        crate::wire::row,
                                    )?);
                                }
                                applied = Some(progress);
                            }
                            (None, accepted)
                        }
                        DelegationCommand::ListenerWrite(id, caller, initial, update) => {
                            let accepted = actor.admits_delegate(&id, Some(&caller));
                            if accepted {
                                actor.keep_listener(&id, initial, update, now)?;
                            }
                            (None, accepted)
                        }
                        DelegationCommand::Applied(id, initial) => {
                            applied = Some(actor.applied_bookkeeping(&id, initial)?);
                            (None, true)
                        }
                        DelegationCommand::Baseline(offset) => {
                            baseline = actor.delegation_baseline(offset)?;
                            (None, true)
                        }
                        DelegationCommand::Inspect(id) => (
                            match id {
                                Some(id) => actor.recorded_delegation(&id)?,
                                None => None,
                            },
                            true,
                        ),
                        DelegationCommand::Change(t) => {
                            let id = match &t {
                                clarp_actor::delegation::Transition::Start { binding }
                                | clarp_actor::delegation::Transition::Stop { binding, .. } => {
                                    binding.delegation_id.clone()
                                }
                            };
                            let accepted = actor.change_delegation(t, now)?;
                            (actor.recorded_delegation(&id)?, accepted)
                        }
                    };
                    Ok(DelegationState {
                        version,
                        activity,
                        applied,
                        baseline,
                        active: actor.active_delegation().cloned(),
                        prior,
                        accepted,
                    })
                })();
                match result {
                    Ok(state) => {
                        let _ = answer.send(Ok(state));
                        return Ok(());
                    }
                    Err(error) => {
                        let _ = answer.send(Err(unavailable(&error)));
                        return Err(error);
                    }
                }
            }
            Ask::Bookkeeping { cmd, answer } => {
                answered(crate::bookkeeping::execute(actor, cmd, now), answer)?
            }
            Ask::KeeperEvents {
                plan,
                after,
                answer,
            } => {
                let page = actor.next_goal_event_id().and_then(|next| {
                    let after = after.clamp(0, next - 1);
                    actor
                        .goal_events(&plan, after, 500)
                        .map(|(events, more)| (after, events, more))
                });
                return read(page, answer);
            }
            Ask::GoalEvents {
                plan,
                after,
                limit,
                answer,
            } => return read(actor.goal_events(&plan, after, limit), answer),
            Ask::GoalList { now_ms, answer } => {
                return read(Ok(actor.goals().list(now_ms)), answer);
            }
            Ask::GoalShowForClient { now_ms, answer } => {
                return read(Ok(actor.goals().show_for_client(now_ms)), answer);
            }
            Ask::GoalGet {
                plan_id,
                now_ms,
                answer,
            } => {
                return read(Ok(actor.goals().get(&plan_id, now_ms)), answer);
            }
            Ask::GoalReadDocument {
                plan_id,
                name,
                revision,
                answer,
            } => {
                return read(
                    Ok(actor
                        .goals()
                        .read(&plan_id, &name, revision)
                        .map_err(|why| why.to_string())),
                    answer,
                );
            }
            Ask::Row { id, answer } => return read(actor.row(&id), answer),
            Ask::Delivery {
                mut turns,
                query,
                scope,
                answer,
            } => {
                let top = actor.delivery(&mut turns, &query, &scope);
                return read(Ok((turns, top)), answer);
            }
            Ask::RevisionAt { ts_ms, answer } => return read(actor.revision_at(ts_ms), answer),
            // Answered above, where what they change is published first.
            Ask::Artifact { .. }
            | Ask::ChangeTool { .. }
            | Ask::RotateSession { .. }
            | Ask::TransitHold { .. }
            | Ask::Goal { .. }
            | Ask::Amended { .. }
            | Ask::OpenTerminal { .. }
            | Ask::Terminal { .. }
            | Ask::VisitProvider(_)
            | Ask::TakeLibrary { .. }
            | Ask::TakePlans { .. }
            | Ask::ClaimLine { .. }
            | Ask::LineBegun { .. }
            | Ask::LineEnded { .. }
            | Ask::LineAnnounced { .. }
            | Ask::MirrorPlayback(_) => return Ok(()),
            Ask::TransitCheckpointHeld { offer, held } => {
                let whole = held.left_ms > 0
                    && held.partial_out == 0
                    && held.partial_err == 0
                    && held.partial_reports == 0;
                let acceptable = if whole
                    && let Some(native) = crate::takeover::native_transit_progress(
                        &crate::config::home(),
                        &self.setup.record.cwd,
                        &offer,
                    ) {
                    actor.expect_transit_checkpoint(&offer, held.spool, &native, now)?
                } else {
                    false
                };
                if !acceptable {
                    crate::launcher::takeover_request(&offer.socket, clarp_shim::Request::Release);
                    return Ok(());
                }
                let receipt = crate::launcher::takeover_request(
                    &offer.socket,
                    clarp_shim::Request::CheckpointForTransit { fence: held.spool },
                );
                if receipt.and_then(|reply| reply.killed) != Some(true) {
                    crate::launcher::takeover_request(&offer.socket, clarp_shim::Request::Release);
                }
                // The socket result alone never starts another writer. Process the physical
                // exit and its durable checkpoint through the source spool.
                let _ = self.tx.send(Ask::SpoolChanged);
                return Ok(());
            }
            Ask::TakeoverHeld { offer, held } => {
                let release = || {
                    crate::launcher::takeover_request(&offer.socket, clarp_shim::Request::Release);
                };
                let plan = if held.partial_out == 0
                    && held.partial_err == 0
                    && held.partial_reports == 0
                    && held.left_ms > 0
                    && actor.takeover_quiet(&offer, held.spool)?
                {
                    crate::takeover::plan(
                        &self.setup.record.backend,
                        &crate::config::home(),
                        &self.setup.record.cwd,
                        &offer,
                    )
                } else {
                    None
                };
                let Some((session, input)) = plan else {
                    release();
                    return Ok(());
                };
                if !actor.select_takeover(&offer, held.spool, session, input, now)? {
                    release();
                    return Ok(());
                }
                let reply = crate::launcher::takeover_request(
                    &offer.socket,
                    clarp_shim::Request::ConsumeHold {
                        fence: held.spool,
                        replaced_by: offer.into.0,
                    },
                );
                let now = self.setup.clock.now_ms();
                let out = match reply.and_then(|reply| reply.killed) {
                    Some(true) => actor.finish_takeover(offer.from, now)?,
                    Some(false) => {
                        actor.clear_takeover(offer.from, now)?;
                        release();
                        Outputs::default()
                    }
                    None => actor.spool_changed(now)?,
                };
                (out, nobody())
            }
            Ask::SpoolChanged => {
                // One window of the spool at a time: what it wrote is shown when this ask is
                // done, and the next window is read with another, behind what waits in the
                // mailbox (issue 831).
                let (out, more) = self.spool_step()?;
                if more {
                    let _ = self.tx.send(Ask::SpoolChanged);
                }
                (out, nobody())
            }
            Ask::LoginChanged => (actor.login_changed(now)?, nobody()),
            Ask::NetworkChecked { turn, attempts, up } => {
                (actor.network_checked(turn, attempts, up, now)?, nobody())
            }
            Ask::TerminalFacts { answer } => {
                if let Err(why) = actor.require_here() {
                    let _ = answer.send(Err(unavailable(&why)));
                    return Ok(());
                }
                // Its OpenCode in a terminal finds the agent's own database, as its turns do.
                opencode_lane::store(
                    &self.setup.record,
                    &self.setup.profile.dir,
                    actor.status().backend_session,
                );
                let profile = actor.profile();
                // A turn of the agent is told the agent's name and where its tools find
                // their Host: so is its tool in a terminal.
                let named = (
                    clarp_backend::SESSION_ENV.to_string(),
                    profile.session.clone(),
                );
                let facts = TerminalFacts {
                    tool_session: actor.status().backend_session,
                    cwd: profile.cwd.clone(),
                    env: std::iter::once(named)
                        .chain(profile.tool_env.iter().cloned())
                        .collect(),
                    run_dir: profile.run_dir.clone(),
                };
                return read(Ok(facts), answer);
            }
            Ask::AccountStop => {
                if self.held.is_some() {
                    // Its launch is held: nothing of it runs.
                    if let Some(pool) = self.setup.pool() {
                        pool.stopped(&self.setup.record.agent_id);
                    }
                    return Ok(());
                }
                (actor.stop_for_an_account(now)?, nobody())
            }
            Ask::AccountBack => match self.held.take() {
                // The launch that was held is carried out now, if the pool lets it.
                Some(order) => {
                    actor.held_for_an_account(false, now);
                    let out = Outputs {
                        actions: vec![Action::Launch(order)],
                        changed: Changed {
                            status: true,
                            ..Changed::default()
                        },
                        ..Outputs::default()
                    };
                    (out, nobody())
                }
                None => (actor.login_changed(now)?, nobody()),
            },
            Ask::AccountEnd => (actor.end_waiting(now)?, nobody()),
            Ask::AccountHeld => {
                actor.held_for_its_model();
                let out = Outputs {
                    changed: Changed {
                        status: true,
                        ..Changed::default()
                    },
                    ..Outputs::default()
                };
                (out, nobody())
            }
            Ask::Explained { item, fields } => {
                // Whoever watches is told with what else is shown, after this.
                actor.shown_patch(&item, &fields, now);
                return Ok(());
            }
            Ask::ShimGone { turn, attempt } => (actor.shim_gone(turn, attempt, now)?, nobody()),
            Ask::LaunchFailed {
                turn,
                attempt,
                reason,
                opening_tries,
            } => match opening_tries {
                Some(tries) => (
                    actor.opening_gave_up(turn, attempt, tries, &reason, now)?,
                    nobody(),
                ),
                None => (actor.launch_failed(turn, attempt, &reason, now)?, nobody()),
            },
            Ask::Close(_) => return Ok(()),
        };
        // What follows from a command is done and published before its answer is given.
        let held = crate::held::Held::new(&thread, "what follows a request, and its publishing");
        self.after(out);
        drop(held);
        // The note behind the owner's message that went first: work nobody sits waiting for,
        // which a Stop of the owner's holds like the rest.
        if let Some((note, coordination)) = made_way
            && let Some(actor) = self.actor.as_mut()
        {
            // It carries the cut turn's coordination mark: its turn is the agents' exactly when
            // the cut one was.
            let marks = clarp_actor::Marks {
                coordination,
                ..clarp_actor::Marks::default()
            };
            match actor.send_marked(&note, Admission::Background, None, &marks, now) {
                Ok(Ok((_, noted))) => self.after(noted),
                Ok(Err(_)) => eprintln!(
                    "clarp-host: agent {}: the note to take up a turn that made way was not \
                     left: its trace belongs to another message",
                    self.setup.record.session
                ),
                Err(error) => eprintln!(
                    "clarp-host: agent {}: the note to take up a turn that made way was not \
                     left: {error}",
                    self.setup.record.session
                ),
            }
        }
        if let Some(actor) = self.actor.as_mut()
            && let Some(held) = actor.settle_moved_wait(now)?
        {
            self.after(held);
        }
        owed();
        Ok(())
    }

    /// Whether a turn's tool may run now: a turn starts or runs, and its launch does not wait
    /// for a terminal already open. A turn between two attempts has no tool running, and its
    /// next attempt waits for the terminal as any launch does.
    fn turn_runs(&self) -> bool {
        self.behind_terminal.is_none()
            && self.actor.as_ref().is_some_and(|actor| {
                actor
                    .status()
                    .live
                    .is_some_and(|live| live.parked.is_none())
            })
    }

    /// A terminal on the agent's own tool was opened, or closed. When one is closed, the
    /// launch that waited is carried out by the way of any launch: where another terminal
    /// is still open it waits again.
    fn terminal(&mut self, open: bool) -> Result<(), ActorError> {
        if self.setup.record.backend == "claude"
            && ((open && self.terminals == 0) || (!open && self.terminals == 1))
        {
            let now = self.now_ms();
            if let Some(actor) = self.actor.as_mut()
                && let Some(native) = actor.helper_context().1.map(str::to_owned)
            {
                actor.provider_terminal(&native, open, now)?;
                self.publish_view();
            }
        }
        if open {
            // The terminal resumes the conversation itself: a lane kept for it leaves first.
            if self.terminals == 0 {
                self.end_claude_lane();
                self.end_muse_lane();
            }
            self.terminals += 1;
            return Ok(());
        }
        self.terminals = self.terminals.saturating_sub(1);
        if let Some(order) = self.behind_terminal.take() {
            self.carry_out(Action::Launch(order));
        }
        Ok(())
    }

    /// Starts the next attempt of a turn whose wait is over.
    fn retry_turn(&mut self) -> Result<(), ActorError> {
        let now = self.now_ms();
        let Some(actor) = self.actor.as_mut() else {
            return Ok(());
        };
        let out = actor.retry_due(now)?;
        self.after(out);
        Ok(())
    }

    /// Stops the process of a turn that is over and runs on too long, or goes on without it.
    fn end_lingering(&mut self) -> Result<(), ActorError> {
        let now = self.now_ms();
        let Some(actor) = self.actor.as_mut() else {
            return Ok(());
        };
        let out = actor.linger_due(now)?;
        self.after(out);
        Ok(())
    }

    /// Does what the actor decided, and tells the clients what changed.
    fn after(&mut self, mut out: Outputs) {
        let cut_short = out.cut_short.take();
        // What the agent passed through while its tool's output was read is told before the
        // state at the end.
        self.passed = std::mem::take(&mut out.passed);
        // The agent's conversation with its tool was carried over into a new one: its goals
        // are bound to that conversation and follow it, each with the artifact it is shown as.
        for (from, to) in std::mem::take(&mut out.carried) {
            let now = self.now_ms();
            let Some(actor) = self.actor.as_mut() else {
                break;
            };
            let moved = with_goals(actor, now, |book, _| book.carried(&from, &to, CARRIED, now));
            for change in &moved {
                match keep_goal(
                    actor,
                    &self.setup.record,
                    change,
                    None,
                    clarp_kernel::goals::ledger::Author::System,
                    now,
                ) {
                    Ok(kept) => {
                        out.changed.goals |= kept.changed.goals;
                        out.changed.artifacts |= kept.changed.artifacts;
                    }
                    Err(error) => eprintln!(
                        "clarp-host: agent {}: a goal did not follow its conversation: {error}",
                        self.setup.record.session
                    ),
                }
            }
        }
        if out.damaged_lines > 0 {
            eprintln!(
                "clarp-host: agent {}: {} damaged line(s) in a spool were passed over",
                self.setup.record.session, out.damaged_lines
            );
        }
        for action in out.actions {
            self.carry_out(action);
        }
        // The pool of the tool's accounts is told when the turn it knows is over.
        if let (Some(pool), Some(turn)) = (self.setup.pool(), self.pooled) {
            let live = self.actor.as_ref().and_then(|actor| actor.status().live);
            if live.map(|live| live.turn) != Some(turn) {
                pool.over(&self.setup.record.agent_id, turn);
                self.pooled = None;
                self.held = None;
            }
        }
        // The books are published before anything is told of them, and before whoever
        // asked for the change is answered.
        if out.changed.goals || out.changed.artifacts || out.changed.media {
            let prior = self.books.clone();
            self.refresh_books(out.changed.media);
            self.publish_view();
            if out.changed.goals {
                let record = &self.setup.record;
                let now = self.now_ms();
                for plan in self.books.goals.plans() {
                    if prior
                        .goals
                        .plan(&plan.plan_id)
                        .is_none_or(|old| old.revision != plan.revision)
                    {
                        self.setup.hub.publish(
                            json!({
                                "type": "task-plan-updated",
                                "session": record.session,
                                "agent_id": record.agent_id,
                                "plan_id": plan.plan_id,
                                "revision": plan.revision,
                            }),
                            now,
                        );
                    }
                }
            }
        }
        if out.changed.artifacts {
            self.tell_artifacts();
        }
        // What the agent says aloud is published before the one that speaks is told of it.
        if out.changed.speech {
            if self.read_speech() {
                self.publish_view();
            }
            self.setup.speaks.wake(&self.setup.record.agent_id);
        }
        self.tell_deliveries();
        self.show(out.changed, &out.joined_reads);
        // A turn cut short by a restart or external kill without answering leaves one automated
        // note naming the turn's own message and every message read into it (issue #863).
        if let Some(cut) = cut_short {
            let now = self.now_ms();
            let marks = clarp_actor::Marks {
                coordination: cut.coordination,
                ..clarp_actor::Marks::default()
            };
            let result = self.actor.as_mut().map(|actor| {
                actor.send_marked(&cut.note, Admission::Background, None, &marks, now)
            });
            match result {
                Some(Ok(Ok((_, noted)))) => self.after(noted),
                Some(Ok(Err(_))) | None => {}
                Some(Err(error)) => eprintln!(
                    "clarp-host: agent {}: the note to take up a cut-short turn was not left: {error}",
                    self.setup.record.session
                ),
            }
        }
    }

    /// A user send's delivery moved (fenced by the user's Stop, or handed over): the apps are
    /// told which, by its id alone, and read what it is from the log.
    fn tell_deliveries(&mut self) {
        let now = self.now_ms();
        let Some(actor) = self.actor.as_mut() else {
            return;
        };
        match actor.take_deliveries(now) {
            Ok(told) => {
                let record = &self.setup.record;
                for message_id in told {
                    let hint = wire::delivery_updated(record, &message_id);
                    self.setup.hub.publish(hint, now);
                }
            }
            Err(error) => eprintln!(
                "clarp-host: agent {}: the delivery of its sends was not read: {error}",
                self.setup.record.session
            ),
        }
    }

    /// Where the background tasks of the agent's Claude conversation pass from the process that
    /// ran before to this attempt's: a new process starts. A lane's turns after its first run in
    /// the same process, and record none.
    fn provider_turn_boundary(&mut self, turn: TurnId, attempt: u32) -> Result<(), String> {
        let at = self.now_ms();
        let Some(actor) = self.actor.as_mut() else {
            return Ok(());
        };
        let native = actor
            .helper_context()
            .1
            .unwrap_or(&self.setup.profile.conversation_id)
            .to_owned();
        let root = crate::past::projects(&crate::config::home());
        crate::helper_source::boundary(&root, &self.setup.record.cwd, &native)
            .map_err(|e| e.to_string())
            .and_then(|identity| {
                actor
                    .provider_boundary(
                        &native,
                        Some(clarp_kernel::provider_tasks::Attempt {
                            turn: turn.0,
                            attempt,
                        }),
                        identity,
                        at,
                    )
                    .map_err(|e| e.to_string())
            })
    }

    /// Each turn has a thread of its own for as long as its shim lives. It does the waiting, so
    /// the agent's thread never does.
    fn carry_out(&mut self, action: Action) {
        let action = match action {
            // No turn's tool is started while a terminal is open on the same tool: the
            // launch waits until the terminal is closed.
            Action::Launch(order) if self.terminals > 0 => {
                self.behind_terminal = Some(order);
                return;
            }
            // A turn whose launch waits for a terminal has no shim to stop: it is gone at
            // once.
            Action::Stop { turn, .. }
                if self
                    .behind_terminal
                    .as_ref()
                    .is_some_and(|order| order.turn == turn) =>
            {
                let attempt = self.behind_terminal.take().map_or(1, |order| order.attempt);
                tell(&self.tx, turn, attempt, Told::Gone);
                return;
            }
            other => other,
        };
        let action = match action {
            // An attempt of a turn is about to be launched: the pool of the tool's accounts
            // says whether it has to wait for an account instead. One that does is launched
            // when the pool takes the turn up.
            Action::Launch(order) if self.setup.pool().is_some() => {
                let now = self.now_ms();
                let model = self.actor.as_ref().and_then(|actor| actor.turn_model());
                let waits = self.setup.pool().is_some_and(|pool| {
                    let model = model.as_deref().unwrap_or("");
                    pool.starting(&self.setup.record.agent_id, order.turn, model)
                });
                self.pooled = Some(order.turn);
                if waits {
                    if let Some(actor) = self.actor.as_mut() {
                        actor.held_for_an_account(true, now);
                    }
                    self.held = Some(order);
                    return;
                }
                if let (Some(pool), Some(actor)) = (self.setup.pool(), self.actor.as_mut()) {
                    actor.pooled(pool.of(
                        &self.setup.record.agent_id,
                        Some((order.turn, order.attempt)),
                    ));
                }
                Action::Launch(order)
            }
            // A turn that ran on while the Host was down is the pool's as well. Where the
            // pool says it has to wait (a recovery was under way), it is stopped for its
            // account like any turn that runs when one begins.
            Action::Follow {
                turn,
                attempt,
                socket,
            } if self.setup.pool().is_some() => {
                let model = self.actor.as_ref().and_then(|actor| actor.turn_model());
                let waits = self.setup.pool().is_some_and(|pool| {
                    let model = model.as_deref().unwrap_or("");
                    pool.starting(&self.setup.record.agent_id, turn, model)
                });
                self.pooled = Some(turn);
                if waits {
                    let _ = self.tx.send(Ask::AccountStop);
                }
                Action::Follow {
                    turn,
                    attempt,
                    socket,
                }
            }
            // A turn whose launch is held has no shim to stop: it is gone at once.
            Action::Stop { turn, .. }
                if self.held.as_ref().is_some_and(|order| order.turn == turn) =>
            {
                let attempt = self.held.take().map_or(1, |order| order.attempt);
                tell(&self.tx, turn, attempt, Told::Gone);
                return;
            }
            other => other,
        };
        self.carry_out_now(action);
    }

    /// Carries out an action that neither a terminal nor the account pool holds back.
    fn carry_out_now(&mut self, action: Action) {
        if matches!(action, Action::Launch(_) | Action::Fork(_)) {
            self.opencode_store();
        }
        // A turn the owner sent, by himself or through the Oracle, makes this agent's lanes his
        // for a while: they keep their place ahead of the agents' own (the owner's rule of
        // 25 Nov 2026). The while counts again from the turn's end.
        if matches!(action, Action::Launch(_))
            && self
                .actor
                .as_ref()
                .and_then(|actor| actor.status().live)
                .is_some_and(|live| live.origin.is_user_send())
        {
            crate::lane::mark_owners_turn(&self.setup.profile.run_dir, &self.setup.record.agent_id);
        }
        let action = match action {
            // Who holds a Muse agent's session next is decided on this thread: while its lane
            // takes the session, a launch waits for the take, and a Stop ends it where it waits.
            Action::Stop { turn, .. } if self.muse_stopped_waiting(turn) => return,
            Action::Launch(order) => match self.muse_holds(order) {
                Some(order) => Action::Launch(order),
                None => return,
            },
            other => other,
        };
        let action = match action {
            // An opening turn keeps its own gated launch.
            Action::Launch(order)
                if self.native.owns()
                    || (self.setup.record.backend == "codex"
                        && self.chat_lane()
                        && order.opening.is_none()
                        && self.codex_bypass != Some((order.turn, order.attempt))) =>
            {
                self.launch_on_native_lane(order);
                return;
            }
            // A Claude turn runs on the agent's kept Claude Code, where one is there for it.
            Action::Launch(order) if self.claude_lane_turn(&order) => {
                self.launch_on_claude_lane(order);
                return;
            }
            // A Muse chat turn runs on the agent's kept `muse serve`, where one holds its session.
            Action::Launch(order) if self.muse_lane_turn(&order) => {
                self.launch_on_muse_lane(order);
                return;
            }
            // An OpenCode turn runs on the agent's kept server when it is ready now.
            Action::Launch(order) if order.opening.is_none() && self.opencode_lane() => {
                match self.opencode_on_lane(order) {
                    Some(order) => Action::Launch(order),
                    None => return,
                }
            }
            other => other,
        };
        let tx = self.tx.clone();
        // A turn of a tool that steers on a lane, launched in a process of its own: it takes
        // no steered words (feature `send_while_busy`).
        if let Action::Launch(order) = &action
            && self.setup.backend.steers() == clarp_backend::Steers::Words
        {
            self.exec_turn = Some(order.turn);
        }
        let spawned = match action {
            Action::Launch(mut order) => {
                if self.setup.record.backend == "codex"
                    && let Some(thread) = self
                        .actor
                        .as_ref()
                        .and_then(|actor| actor.status().backend_session)
                    && let Err(error) = crate::lane::guard_exec(
                        &mut order,
                        &crate::lane::codex::locks(&self.setup.profile.run_dir),
                        &thread,
                        self.setup.launcher.shim(),
                    )
                {
                    tell(
                        &tx,
                        order.turn,
                        order.attempt,
                        Told::Failed(error.to_string()),
                    );
                    return;
                }
                // An OpenCode turn on its own server holds its session's lock shared, so the
                // agent's lane never takes the session while this server may write it.
                let opencode = self.opencode_beside(&order);
                let opencode_session = opencode
                    .as_ref()
                    .and_then(|_| crate::lane::opencode::Words::of(&order).ok())
                    .map(|words| words.session)
                    .filter(|session| !session.is_empty());
                if let Some(session) = &opencode_session
                    && let Err(error) = crate::lane::guard_exec(
                        &mut order,
                        &crate::lane::opencode::locks(&self.setup.profile.run_dir),
                        session,
                        self.setup.launcher.shim(),
                    )
                {
                    tell(
                        &tx,
                        order.turn,
                        order.attempt,
                        Told::Failed(error.to_string()),
                    );
                    return;
                }
                if self.setup.record.backend == "claude" {
                    if let Some(settings) = self
                        .setup
                        .launcher
                        .claude_settings(&self.setup.record.agent_id)
                    {
                        // Joined with what the turn has already (the edit guard of a turn
                        // that only reads), as a fork's are.
                        crate::conversation_forks::add_settings(&mut order.args, &settings);
                    }
                    if let Err(why) = self.provider_turn_boundary(order.turn, order.attempt) {
                        tell(
                            &tx,
                            order.turn,
                            order.attempt,
                            Told::Failed(format!("could not record provider turn boundary: {why}")),
                        );
                        return;
                    }
                }
                let pool = self.setup.pool().cloned();
                // Whose turn this is: a Clarp tool of the turn that presents its token is known
                // to be this agent's. Nothing is written for it.
                let agent_id = &self.setup.record.agent_id;
                if let Some(token) = self.setup.turns.token(agent_id, order.turn.0) {
                    let named = crate::turn_identity::TURN_ENV.to_string();
                    order.env.push((named, token));
                }
                let launcher = self.setup.launcher.clone();
                let opening_gate = self.setup.opening_gate.clone();
                let versions = self.setup.versions.clone();
                let runtime = self.setup.runtime.clone();
                let (turn, attempt) = (order.turn, order.attempt);
                let starting = self.launches.begin(turn, &order.socket);
                // The turn's tool is started anew, with no lane: counted for the apps.
                self.setup.cold_starts.started(&self.setup.record.backend);
                // A lane left from when chat turns ran on it, or from before the agent moved to
                // another tool, holds the thread: it leaves first, once idle.
                let lane = self.lane();
                // A Muse lane that holds the session leaves before exec runs it, and one starts
                // beside the turn to take the session after it.
                let muse = self.muse_beside(&order);
                let claude_mcp = (self.setup.record.backend == "claude")
                    .then(|| (self.setup.mcp_strict, self.setup.record.mcp_servers.clone()));
                // While the owner runs Claude turns on kept processes, this turn's process takes
                // its conversation's lock shared, and the agent's lane is started once it is
                // gone, for the next turn.
                let claude_lane = (self.setup.record.backend == "claude" && self.chat_lane())
                    .then(|| self.claude_lane_start());
                // A Claude lane left from when the switch was on leaves before this turn too.
                let claude_kept =
                    (self.setup.record.backend == "claude").then(|| self.claude_lane());
                let claude_run = (self.setup.record.backend == "claude")
                    .then(|| self.setup.profile.run_dir.clone());
                let claude_agent_id = self.setup.record.agent_id.clone();
                let binding = self.setup.record.binding();
                std::thread::Builder::new()
                    .name(format!("turn-{}", turn.0))
                    .spawn(move || {
                        // An agent bound to a provider of its own starts no Codex whose home
                        // would run it on another: refused before anything starts, and the
                        // turn ends as a provider mismatch.
                        if let Err(why) = crate::fleet::admitted(&binding) {
                            tell(&tx, turn, attempt, Told::Failed(why));
                            return;
                        }
                        // An agent whose folder is gone starts nothing, and is told so:
                        // started in it, the tool would fail with words that name only its
                        // program (issue 758). A call's opening keeps its own gated rule: it
                        // tries again a few times, each a growing pause apart, and its gate
                        // holds what was claimed (issue 769).
                        if order.opening.is_none()
                            && let Some(why) = clarp_spool::folder_gone(&order.cwd)
                        {
                            tell(&tx, turn, attempt, Told::Failed(why));
                            return;
                        }
                        // Retired as a turn's must be (issue 861): this turn will write the
                        // conversation, so it never runs beside a lane that holds it.
                        let _ = lane.endpoint().retire_for_a_turn();
                        let claude_held = claude_kept.as_ref().map(|kept| kept.hold());
                        let claude_guard = claude_held.as_deref().map(crate::lane::claude::held);
                        if let Some(kept) = &claude_kept {
                            match kept.endpoint().retire_for_a_turn() {
                                Ok(true) => {}
                                Ok(false) => {
                                    tell(
                                        &tx,
                                        turn,
                                        attempt,
                                        Told::Failed(
                                            "the Claude lane has not released the conversation yet"
                                                .into(),
                                        ),
                                    );
                                    return;
                                }
                                Err(error) => {
                                    tell(&tx, turn, attempt, Told::Failed(error.to_string()));
                                    return;
                                }
                            }
                        }
                        // A Muse lane that holds the session lets go first, within its bound; the
                        // lane for the next turn starts beside this one, which does not wait for it.
                        let muse_warming = match &muse {
                            Some(muse) => {
                                if let Err(why) = muse.make_way() {
                                    tell(&tx, turn, attempt, Told::Failed(why));
                                    return;
                                }
                                muse.warm(&launcher)
                            }
                            None => None,
                        };
                        runtime.block_on(launcher::gate_steering(&mut order, &versions));
                        // What a lane for the next turn is started with: this turn's order as
                        // its process would be started, before it is wrapped for it.
                        let warm = claude_lane
                            .zip(claude_mcp.clone())
                            .and_then(|(start, mcp)| {
                                let fit = crate::lane::claude::fits(&order, &mcp)?;
                                Some((start, order.clone(), fit, mcp))
                            });
                        if let Some(pool) = pool {
                            pool.guard_turn(&mut order);
                        }
                        // Every non-fork per-turn Claude launch holds its per-agent session lock
                        // exclusively so two turns of the same agent can never write or fork the
                        // same session concurrently (issue #1003). When the chat lane is enabled,
                        // it also holds the lane's shared session lock.
                        if let Some(run) = &claude_run
                            && let Some(session) =
                                crate::lane::claude::session_name(&order).map(str::to_owned)
                            && let Err(error) = crate::lane::claude::guard_agent_session(
                                &mut order,
                                run,
                                &claude_agent_id,
                                &session,
                            )
                        {
                            tell(&tx, turn, attempt, Told::Failed(error.to_string()));
                            return;
                        }
                        if let Some((start, _, fit, _)) = &warm
                            && let Err(error) = crate::lane::claude::guard_turn(
                                &mut order,
                                &start.run,
                                &fit.session,
                            )
                        {
                            tell(&tx, turn, attempt, Told::Failed(error.to_string()));
                            return;
                        }
                        drop(claude_guard);
                        let _mcp = claude_mcp.and_then(|(strict, servers)| {
                            crate::mcp::configure(&mut order, strict, servers.as_deref())
                        });
                        if let Some(opening) = order.opening.as_deref() {
                            let (id, trace) = (opening.id.as_str(), opening.trace.as_str());
                            use crate::launcher::Launched;
                            use clarp_kernel::launch_refused::{self, Next};
                            use clarp_kernel::rings::opening::Gate as Phase;
                            // The tries that could not start a shim, this attempt.
                            let mut refused = 0;
                            loop {
                                if !opening_gate.ask(Phase::Claim, opening, attempt)
                                    || !opening_gate.ask(Phase::Parked, opening, attempt)
                                {
                                    tell(
                                        &tx,
                                        turn,
                                        attempt,
                                        Told::Failed("call opening is no longer authorized".into()),
                                    );
                                    return;
                                }
                                if !launch_permitted(&tx, turn, attempt) {
                                    return;
                                }
                                match launcher.launch(&order, &starting) {
                                    // Stopped before anything was started: the opening
                                    // was never sent, and the turn is gone at once.
                                    Launched::Stopped => {
                                        let _ = opening_gate.ask(
                                            Phase::ReleaseUnsent,
                                            opening,
                                            attempt,
                                        );
                                        tell(&tx, turn, attempt, Told::Gone);
                                        return;
                                    }
                                    Launched::NoShim(reason) => {
                                        if !opening_gate.ask(Phase::ReleaseUnsent, opening, attempt)
                                        {
                                            tell(&tx, turn, attempt, Told::Failed(reason));
                                            return;
                                        }
                                        refused += 1;
                                        match launch_refused::after_opening_refused(refused) {
                                            Next::Wait { ms } => {
                                                std::thread::sleep(Duration::from_millis(
                                                    u64::try_from(ms).unwrap_or(0),
                                                ))
                                            }
                                            Next::End => {
                                                let gave_up = Told::OpeningGaveUp {
                                                    tries: refused,
                                                    reason,
                                                };
                                                tell(&tx, turn, attempt, gave_up);
                                                return;
                                            }
                                        }
                                    }
                                    Launched::Failed(_) => {
                                        opening_gate.failed(id, trace);
                                        tell(&tx, turn, attempt, Told::Gone);
                                        return;
                                    }
                                    Launched::SaidWhy => {
                                        // The actor parks from the synced SpawnFailed record.
                                        // Its next attempt presents that proof to the gate.
                                        tell(&tx, turn, attempt, Told::SpoolChanged);
                                        return;
                                    }
                                    Launched::TurnTaken => {
                                        crate::launcher::follow(&order.socket, &|told| {
                                            tell(&tx, turn, attempt, told)
                                        });
                                        return;
                                    }
                                    Launched::Ready(mut child) => {
                                        crate::launcher::follow(&order.socket, &|told| {
                                            tell(&tx, turn, attempt, told)
                                        });
                                        let _ = child.wait();
                                        return;
                                    }
                                }
                            }
                        }
                        if let Some(opencode) = opencode {
                            let session = opencode_session.unwrap_or_default();
                            opencode.make_way(&session);
                            opencode.start(session);
                        }
                        if launch_permitted(&tx, turn, attempt) {
                            launcher.launch_and_follow(&order, &starting, &|told| {
                                tell(&tx, turn, attempt, told)
                            });
                            // The turn's process is gone: the lane takes the conversation.
                            if let Some((start, lane_order, fit, mcp)) = warm {
                                start.warm(&launcher, &lane_order, &fit, &mcp);
                            }
                        }
                        // Exec's process is gone: the agent's thread decides whether the lane takes
                        // the session.
                        if let Some(muse) = &muse {
                            muse.after(muse_warming);
                        }
                    })
            }
            // A turn this Host did not launch, whose shim ran on while the Host was away. One
            // whose spool was written a moment ago may have a shim that has not begun to listen
            // yet: it is waited for (issue 728).
            Action::Follow {
                turn,
                attempt,
                socket,
            } => {
                let starting = self.shim_may_be_starting(turn, Some(attempt));
                std::thread::Builder::new()
                    .name(format!("turn-{}", turn.0))
                    .spawn(move || {
                        launcher::follow_rejoined(&socket, starting, &|told| {
                            tell(&tx, turn, attempt, told)
                        })
                    })
            }
            // The process of a turn that is over for the user, which ran on while the Host was
            // away: followed until it is gone, so that the next launch waits for it. It is no
            // turn of the pool's any more.
            Action::FollowExit {
                turn,
                attempt,
                socket,
            } => {
                let starting = self.shim_may_be_starting(turn, Some(attempt));
                std::thread::Builder::new()
                    .name(format!("exit-{}", turn.0))
                    .spawn(move || {
                        launcher::follow_rejoined(&socket, starting, &|told| {
                            tell(&tx, turn, attempt, told)
                        })
                    })
            }
            // A turn whose shim is still starting is stopped by its launch: nothing is started,
            // or the shim is told as soon as it is ready. Any other is told at its socket, once
            // it listens where its shim may still be starting (issue 728).
            Action::Stop {
                turn,
                socket,
                grace_ms,
            } if self.launches.stop(turn, &socket, grace_ms) => return,
            Action::Stop {
                turn,
                socket,
                grace_ms,
            } => {
                let starting = self.shim_may_be_starting(turn, None);
                std::thread::Builder::new()
                    .name("stop".to_string())
                    .spawn(move || launcher::stop_rejoined(&socket, grace_ms, starting))
            }
            Action::Steer { socket, input } => {
                self.write_followup(socket, input);
                return;
            }
            Action::Fork(order) => self.launch_fork(*order, tx),
            // The check can take seconds: it runs on a thread of its own, and its answer
            // comes back as any other. One runs at a time: a check asked for meanwhile is
            // made when it is over, the newest of them only.
            Action::CheckNetwork { turn, attempts } => {
                let checks = self.network_checks.clone();
                if !checks.ask((turn, attempts)) {
                    return;
                }
                let network = self.setup.network.clone();
                let backend = self.setup.record.backend.clone();
                let spawned = std::thread::Builder::new()
                    .name("network".to_string())
                    .spawn({
                        let checks = checks.clone();
                        move || {
                            checks.run(
                                network.as_ref(),
                                &backend,
                                (turn, attempts),
                                |asked, up| {
                                    let (turn, attempts) = asked;
                                    let _ = tx.send(Ask::NetworkChecked { turn, attempts, up });
                                },
                            );
                        }
                    });
                if spawned.is_err() {
                    checks.not_started();
                }
                spawned
            }
            Action::ForkFollow {
                turn,
                attempt,
                socket,
            } => {
                let starting = self.shim_may_be_starting(turn, Some(attempt));
                std::thread::Builder::new()
                    .name(format!("fork-{}", turn.0))
                    .spawn(move || {
                        launcher::follow_rejoined(&socket, starting, &|told| {
                            tell(&tx, turn, attempt, told)
                        })
                    })
            }
        };
        if let Err(error) = spawned {
            eprintln!("clarp-host: a turn's thread could not be started: {error}");
        }
    }

    /// Whether a shim of this turn may still be starting, by when its spool was last written:
    /// that attempt's, or any attempt's of the turn. Reads the files' times only.
    fn shim_may_be_starting(&self, turn: TurnId, attempt: Option<u32>) -> bool {
        let Some(actor) = self.actor.as_ref() else {
            return false;
        };
        let profile = actor.profile();
        let spools = match attempt {
            Some(attempt) => vec![profile.spool_path_of(turn, attempt)],
            None => profile
                .spool_path(turn)
                .parent()
                .map(|dir| launcher::spools_of(dir, turn))
                .unwrap_or_default(),
        };
        launcher::may_be_starting(&spools)
    }

    /// Starts a turn of the agent's conversation fork: with the agent's own tool settings, so
    /// that it reads what the provider cached for the agent's session, and as one of the
    /// agent's turns for its tools. Nothing waits for an account, a terminal or a permit: the
    /// fork's message is the agent's own again if it cannot start.
    fn launch_fork(
        &mut self,
        mut order: clarp_actor::ShimOrder,
        tx: mpsc::Sender<Ask>,
    ) -> std::io::Result<std::thread::JoinHandle<()>> {
        if let Some(settings) = self
            .setup
            .launcher
            .claude_settings(&self.setup.record.agent_id)
        {
            // Into the fork's own settings, which carry its edit guard: one `--settings`.
            crate::conversation_forks::add_settings(&mut order.args, &settings);
        }
        if let Some(token) = self
            .setup
            .turns
            .token(&self.setup.record.agent_id, order.turn.0)
        {
            order
                .env
                .push((crate::turn_identity::TURN_ENV.to_string(), token));
        }
        let launcher = self.setup.launcher.clone();
        let pool = self.setup.pool().cloned();
        let (strict, servers) = (self.setup.mcp_strict, self.setup.record.mcp_servers.clone());
        let (turn, attempt) = (order.turn, order.attempt);
        let starting = self.launches.begin(turn, &order.socket);
        let binding = self.setup.record.binding();
        std::thread::Builder::new()
            .name(format!("fork-{}", turn.0))
            .spawn(move || {
                // The agent's fork runs on the agent's provider, or not at all.
                if let Err(why) = crate::fleet::admitted(&binding) {
                    tell(&tx, turn, attempt, Told::Failed(why));
                    return;
                }
                // Nor in a folder that is gone.
                if let Some(why) = clarp_spool::folder_gone(&order.cwd) {
                    tell(&tx, turn, attempt, Told::Failed(why));
                    return;
                }
                if let Some(pool) = pool {
                    pool.guard_turn(&mut order);
                }
                let _mcp = crate::mcp::configure(&mut order, strict, servers.as_deref());
                launcher
                    .launch_and_follow(&order, &starting, &|told| tell(&tx, turn, attempt, told));
            })
    }

    fn write_followup(&mut self, socket: PathBuf, input: clarp_actor::Steering) {
        if self.followups.is_none() {
            let (send, receive) = mpsc::channel::<(PathBuf, clarp_actor::Steering)>();
            if let Err(error) = std::thread::Builder::new()
                .name("follow-up-input".to_string())
                .spawn(move || {
                    let Ok(runtime) = tokio::runtime::Builder::new_current_thread()
                        .enable_all()
                        .build()
                    else {
                        return;
                    };
                    for (socket, input) in receive {
                        runtime.block_on(launcher::steer(&socket, input));
                    }
                })
            {
                eprintln!("clarp-host: follow-up input thread could not be started: {error}");
                return;
            }
            self.followups = Some(send);
        }
        if let Some(send) = &self.followups {
            let _ = send.send((socket, input));
        }
    }

    /// Looks whether somebody still runs the agent's running jobs, and ends the ones nobody
    /// does. A job whose process is gone drops out here at once, not a timeout later.
    /// Looks at the agent's goals: notes what happened around them, and wakes the agent for
    /// one that is due while it rests.
    fn check_goals(&mut self) -> Result<(), ActorError> {
        let now = self.now_ms();
        self.goals_looked_at = now;
        let Some(actor) = self.actor.as_mut() else {
            return Ok(());
        };
        if actor.moved().is_some() || actor.goals().watched().next().is_none() {
            return Ok(());
        }
        let watched: Vec<String> = actor
            .goals()
            .watched()
            .map(|plan| plan.plan_id.clone())
            .collect();
        let mut outs = Vec::new();
        for plan_id in watched {
            // Read anew for every goal: a wake for one makes the agent busy for the next.
            let status = actor.status();
            // What a Stop left held is not work the agent still has: nothing runs it until
            // someone resumes it, and a goal that is being worked was resumed after that Stop.
            let resting = status.live.is_none() && (status.waiting.is_empty() || status.paused);
            // An agent that waits for an answer it said it cannot go on without is not woken
            // to go on. A card asked without that does not hold it: the agent goes on with
            // other work meanwhile, and its jobs and timers must still reach it.
            let busy = if actor.artifacts().has_blocking_decision(now) {
                Some(("approval", "Waiting for an answer or approval"))
            } else if resting {
                None
            } else {
                Some(("working", "Owner has live or queued work"))
            };
            let last = status.last.as_ref().filter(|_| status.live.is_none());
            let rested = last.and_then(seen_end);
            let looked = {
                let actor = &*actor;
                let jobs = actor.jobs();
                let wake = |request: &str| {
                    let end = actor.end_of(&wake_message_id(request)).ok().flatten()?;
                    // Why a turn failed is known of the last one that ended.
                    let known = status.last.as_ref().filter(|last| last.id.0 == end.turn);
                    Some(known.and_then(seen_end).unwrap_or(TurnSeen {
                        outcome: end.status,
                        started: end.started_at_ms.is_some(),
                        ended_at_ms: end.ended_at_ms,
                        ..TurnSeen::default()
                    }))
                };
                actor.goals().look(
                    &plan_id,
                    &mut Seen {
                        now_ms: now,
                        session: &self.setup.record.session,
                        native_session: status.backend_session.as_deref().unwrap_or(""),
                        busy,
                        rested: rested.as_ref(),
                        job: &|id| jobs.get(id),
                        wake: &wake,
                        token_hex: &mut ids::hex,
                    },
                )
            };
            match looked {
                Looked::Nothing => {}
                Looked::Noted(change) => outs.push(actor.keep(&kept_goal(&change), now)?),
                Looked::Wake {
                    change,
                    request_id,
                    prompt,
                } => {
                    let message = Message {
                        id: wake_message_id(&request_id),
                        text: prompt,
                        origin: Origin::Trigger {
                            name: "automation".to_string(),
                        },
                        trace_id: Some(request_id),
                        sender: None,
                        client: None,
                        ..Message::default()
                    };
                    // Left for the agent, as the Python Host leaves it: it goes through the
                    // queue, where an app shows it while it waits. A hold that was placed
                    // before does not hold it: a goal that is being worked was resumed or made
                    // after the last Stop.
                    let woken = actor.keep_with(
                        &kept_goal(&change),
                        &message,
                        Admission::Later,
                        &clarp_actor::Marks::default(),
                        now,
                    )?;
                    outs.push(woken.1);
                }
            }
        }
        for out in outs {
            self.after(out);
        }
        Ok(())
    }

    fn check_jobs(&mut self) -> Result<(), ActorError> {
        let checked = Instant::now();
        let now = self.now_ms();
        let (seen_at, seen_ms) = self.clock_seen;
        let passed_here = i64::try_from(checked.duration_since(seen_at).as_millis()).unwrap_or(0);
        let slept = (now - seen_ms) - passed_here > CLOCK_JUMP_MS;
        self.clock_seen = (checked, now);
        self.jobs_checked = checked;
        let Some(actor) = self.actor.as_mut() else {
            return Ok(());
        };
        if slept {
            // What was not heard while the machine slept says nothing about the workers.
            actor.jobs_heard_at(now);
            return Ok(());
        }
        let alive = |worker: &JobWorker| process::is_alive(worker.pid, &worker.start_token);
        let overdue = actor
            .jobs()
            .overdue(now, JOB_STALE_AFTER_MS, JOB_LOST_AFTER_MS, &alive);
        let mut all = Outputs::default();
        for command in overdue {
            let (_, out) = actor.job(command, now, || self.setup.revisions.next(now))?;
            all.changed.jobs |= out.changed.jobs;
        }
        self.after(all);
        Ok(())
    }

    /// The newest row of the conversation that a list of chats shows, as the actor has it
    /// now: the newest thing someone said, not a tool call and nothing automated.
    fn newest_row(&self, which: Which) -> Option<Versioned> {
        let actor = self.actor.as_ref()?;
        // Nearly always it is the newest row itself. Otherwise look back, as far as the
        // Python Host does. Also into a conversation that ended when the agent was started
        // again: what it last said is shown of it until it says something new.
        let newest = actor
            .tail_of_any(1, which)
            .ok()?
            .entries
            .into_iter()
            .last()?;
        if wire::previewed(&newest) {
            return Some(newest);
        }
        // Audit rows and empty-text tool/status steps inside long turns (e.g. 90+ tool calls)
        // must not exhaust the 50-row lookback and drop the chat back to `created_at_ms`.
        const MAX_SCAN_ROWS: usize = 2_048;
        let mut limit = 64;
        loop {
            let page = actor.tail_of_any(limit, which).ok()?;
            let mut ordinary = 0;
            let mut scanned = 0;
            for row in page.entries.into_iter().rev() {
                if wire::previewed(&row) {
                    return Some(row);
                }
                scanned += 1;
                if scanned >= MAX_SCAN_ROWS {
                    return None;
                }
                let is_turn_step = matches!(
                    &row.entry,
                    Entry::Tool(_) | Entry::TurnEnd(_) | Entry::Commentary(_)
                ) || matches!(&row.entry, Entry::Reply(reply) if reply.text.is_empty())
                    || matches!(
                        &row.entry,
                        Entry::Notice(n) if n.code == clarp_kernel::conversation::Notice::TRANSIT
                    );
                if !is_turn_step {
                    ordinary += 1;
                    if ordinary >= 50 {
                        return None;
                    }
                }
            }
            if !page.has_more || limit >= MAX_SCAN_ROWS {
                return None;
            }
            limit = limit.saturating_mul(2).min(MAX_SCAN_ROWS);
        }
    }

    fn update_previews(&mut self) {
        const HIDDEN_PREVIEW_ROWS: usize = 200;

        self.newest = self.newest_row(Which::All);
        let Some(newest) = &self.newest else {
            self.listed_preview = None;
            self.visible_previews = Default::default();
            return;
        };
        self.listed_preview = if clarp_kernel::artifacts::forms::is_answer_row(newest.entry.id()) {
            self.newest_row(Which::chat(true))
        } else {
            Some(newest.clone())
        };
        self.visible_previews = self
            .actor
            .as_ref()
            .filter(|actor| actor.profile().hides_coordination)
            .and_then(|actor| {
                actor
                    .visible_previews(
                        |entry| {
                            !clarp_kernel::artifacts::forms::is_answer_row(entry.id())
                                && wire::previewed_entry(entry)
                        },
                        HIDDEN_PREVIEW_ROWS,
                    )
                    .ok()
            })
            .unwrap_or_default();
    }

    /// How the last turn ended, as the log has it.
    fn last_end(&self) -> Option<TurnEnd> {
        let actor = self.actor.as_ref()?;
        if actor.status().head_revision == 0 {
            return None;
        }
        actor.last_end().ok()?
    }

    /// What the agent last finished for its user, as the log has it and as the agent is
    /// now named: nothing where the user or the Oracle wrote to it since, where the user
    /// was told of nothing, or where it is too long ago for anyone to be shown it.
    fn last_finished(&self) -> Option<Arc<Value>> {
        let actor = self.actor.as_ref()?;
        let status = actor.status();
        if status.head_revision == 0 {
            return None;
        }
        let since = self.now_ms() - attention::FINISHED_SHOWN_FOR_MS;
        let (asked, answer) = actor
            .last_finished_for(attention::for_the_user, since)
            .ok()??;
        let finished = wire::finished(&self.setup.record, &status, &asked, &answer);
        finished.map(Arc::new)
    }

    fn check_stall(&mut self) -> Result<(), ActorError> {
        let now = self.now_ms();
        if let Some(actor) = self.actor.as_mut() {
            // A receipt may be waiting in the mailbox while output is already on disk.
            let out = actor.spool_changed(now)?;
            self.after(out);
        }
        Ok(())
    }

    fn refresh_stall(&mut self) -> bool {
        let now = self.now_ms();
        let Some(actor) = &self.actor else {
            return false;
        };
        let stall = actor.running_silence_since().and_then(|quiet| {
            let queue = actor.queue_state();
            if self.stall.queue_revision != Some(queue.revision) {
                let waiting = actor.queue().ok()?;
                self.stall.oldest_user = waiting
                    .iter()
                    .filter(|row| {
                        row.status != clarp_actor::QueueItemStatus::Started
                            && clarp_kernel::experience::is_user_wait(
                                &row.origin,
                                &row.client_id,
                                row.sender_agent_id.is_some(),
                            )
                    })
                    .map(|row| row.accepted_at_ms)
                    .min();
                self.stall.queue_revision = Some(queue.revision);
            }
            let oldest = self.stall.oldest_user?;
            let at = quiet.saturating_add(self.setup.stalled_turn_ms).max(oldest);
            Some((quiet, at))
        });
        self.stall.due = stall.map(|(_, at)| at).filter(|at| *at > now);
        let since = stall.filter(|(_, at)| *at <= now).map(|(quiet, _)| quiet);
        std::mem::replace(&mut self.stall.since, since) != since
    }

    /// Reads the agent from what its log committed, before its thread opens it (issue 935): its
    /// view is published from that reading, still being opened, and what is asked of it meanwhile
    /// is answered from it. Read on a connection that writes nothing ([`LogEngine::read_committed`])
    /// by the actor's own opening, without its repairs ([`Actor::glance`]). Where it cannot be
    /// read so, nothing is published and the agent is read once it is open, as before.
    fn glance(&mut self) -> clarp_actor::Phases {
        // Each step timed on the monotonic clock (issue 935): said only with the line of a slow
        // glance, where the whole was all that was known.
        let mut phases = clarp_actor::Phases::default();
        let now = self.now_ms();
        phases.begin("open");
        let glanced = self
            .setup
            .engine
            .read_committed(&self.setup.profile.dir, self.setup.codecs.clone())
            .map_err(|error| error.to_string())
            .and_then(|log| {
                Actor::glance_with_snapshot(
                    self.setup.profile.clone(),
                    self.setup.backend.clone(),
                    log,
                    now,
                    &mut phases,
                )
                .map_err(|error| error.to_string())
            });
        let (actor, snapshot) = match glanced {
            Ok(pair) => pair,
            Err(why) => {
                // What it took is what it took until its read answered: not the look below.
                phases.stop();
                // Quietly: a new agent has no log yet, and the memory engine reads only through
                // its writer. Said where the log is there and could not be read, with the step it
                // stopped in.
                if self.setup.profile.dir.join("log.db").is_file() {
                    eprintln!(
                        "clarp-host: agent {} is read once it is open: {why} (its glance stopped \
                         in {})",
                        self.setup.record.session,
                        phases.under_way().unwrap_or("open")
                    );
                }
                self.glance.set(None);
                self.glanced_at_ms = 0;
                self.glanced_books = None;
                return phases;
            }
        };
        self.glanced_books = Some(snapshot);
        self.actor = Some(actor);
        phases.begin("previews");
        self.update_previews();
        phases.begin("ends");
        self.ended = self.last_end();
        self.finished = self.last_finished();
        phases.begin("books");
        self.refresh_books(true);
        if let Some(actor) = &self.actor {
            self.speech = Arc::new(actor.speech().clone());
            self.glanced = Some(actor.status());
            self.glanced_at_ms = now;
        }
        phases.begin("view");
        let view = self.view_as(Some(OPENING));
        // Its opening reads its lines again, and counts them where they are new to it.
        self.speech = Arc::default();
        phases.begin("publish");
        // The glance is there before its view says so: whoever sees the view finds it.
        if let Some(actor) = self.actor.take() {
            self.glance.set(Some(Arc::new(Glance {
                actor: Mutex::new(actor),
                clock: self.setup.clock.clone(),
            })));
        }
        if let Some(view) = view {
            self.view.send_replace(view);
        }
        phases.end();
        phases
    }

    /// Takes every send kept for the agent while it was opened (`crate::accepted`), in order,
    /// through its ordinary send, and answers where each was kept, to be let go once its log has
    /// it and its own view is out ([`Worker::open`]). One its log has
    /// already (kept again after a crash between the two) is had, and let go. A send its agent
    /// refuses is let go too, and said in the journal: its sender had its receipt.
    fn take_accepted(&mut self) -> Result<Vec<String>, ActorError> {
        let Some(desk) = crate::accepted::shared() else {
            return Ok(Vec::new());
        };
        let agent_id = self.setup.record.agent_id.clone();
        let mut taken = Vec::new();
        for (key, accepted) in desk.waiting(&agent_id) {
            let while_busy = accepted
                .while_busy
                .as_deref()
                .and_then(clarp_kernel::while_busy::WhileBusy::named)
                .map_or(Busy::Unasked, Busy::Asked);
            let (answer, mut reply) = oneshot::channel();
            let mark = crate::accepted::mark(&accepted.message.id);
            self.handle(Ask::Send {
                reservation: None,
                message: accepted.message,
                admission: accepted.admission,
                marks: clarp_actor::Marks {
                    trace_named: accepted.trace_named,
                    ..clarp_actor::Marks::default()
                },
                while_busy,
                answer,
            })?;
            let now = self.now_ms();
            // Let go only once the agent's log has it: taken now, or had already. Anything else
            // leaves it kept, and this opening fails: it is taken at the next one, in its order,
            // never lost and never passed by what was kept after it.
            let sent = match reply.try_recv() {
                Ok(Ok(Ok(sent))) => sent,
                refused => {
                    let why = match refused {
                        Ok(Ok(Err(_))) => "its trace is another message's".to_string(),
                        Ok(Err(why)) => why.0,
                        _ => "the agent did not answer".to_string(),
                    };
                    return Err(ActorError::Io(format!(
                        "send {mark} kept for it was not taken, and stays kept: {why}"
                    )));
                }
            };
            taken.push(key);
            eprintln!(
                "clarp-host: send {mark} kept for agent {} was taken {} ms after it was kept \
                 (queued {}, again {})",
                self.setup.record.session,
                now - accepted.at_ms,
                sent.queued,
                sent.duplicate
            );
        }
        Ok(taken)
    }

    /// What its glance showed and its opening found otherwise is told: its state, and that its
    /// conversation changed. Nothing else of the opening is news.
    fn tell_glanced(&mut self) {
        let Some(glanced) = self.glanced.take() else {
            return;
        };
        let Some(status) = self.actor.as_ref().map(Actor::status) else {
            return;
        };
        if glanced.head_revision != status.head_revision
            || glanced.backend_session != status.backend_session
        {
            self.tell_transcript();
        }
        if let Some(actor) = &self.actor
            && told_state(&glanced) != told_state(&status)
        {
            tell_work(
                &self.setup.hub,
                actor,
                &self.setup.record,
                &status,
                actor.backend_id(),
                (self.ended.as_ref(), self.stall.since),
                self.now_ms(),
            );
        }
    }

    /// Publishes the agent's view, which says it can answer.
    fn publish_view(&self) {
        let prior_broken = self.view.borrow().broken.is_some();
        if let Some(view) = self.view_as(None) {
            self.view.send_replace(view);
            // An agent that was being opened can answer now (`availability`).
            if prior_broken {
                self.setup
                    .hub
                    .availability_moved(&self.setup.record.agent_id);
            }
        }
    }

    /// The agent's view as its actor has it: `broken` says why it cannot answer, `None` where it
    /// can. `None` without an actor.
    fn view_as(&self, broken: Option<&str>) -> Option<Arc<View>> {
        let Some(actor) = &self.actor else {
            return None;
        };
        let shown_since = self.now_ms() - JOB_SHOWN_FOR_MS;
        let status = actor.status();
        let working = status
            .live
            .as_ref()
            .map(|live| working_with(actor, live, &self.setup.hub));
        use clarp_kernel::teams::runtime::routine;
        let prior = self.view.borrow().clone();
        let origin = status
            .live
            .as_ref()
            .map(|live| live.origin.name())
            .or_else(|| status.last.as_ref().map(|last| last.origin.name()));
        let state = wire::state_kind(&status);
        let at = if !origin.is_some_and(routine)
            && !matches!(state, clarp_protocol::events::AgentStateKind::Tool)
        {
            let observed = wire::state_since(&self.setup.record, &status);
            if prior.broken.is_none() && state != wire::state_kind(&prior.status) {
                observed.max(self.now_ms())
            } else {
                observed
            }
        } else {
            0
        };
        let last_real_message_ms = self
            .newest
            .as_ref()
            .filter(|row| {
                matches!(
                    row.entry,
                    clarp_kernel::conversation::Entry::Message(_)
                        | clarp_kernel::conversation::Entry::Reply(_)
                        | clarp_kernel::conversation::Entry::Imported(_)
                ) && !routine(row.entry.origin_name())
            })
            .map_or(0, |row| row.ts_ms)
            .max(prior.last_real_message_ms);
        Some(Arc::new(View {
            team_activity_ms: prior.team_activity_ms.max(at).max(last_real_message_ms),
            last_real_message_ms,
            native_goal: self.native.goal(),
            latest_turn_start: actor.latest_turn_start(),
            latest_turn_activity: actor.latest_turn_activity(),
            stalled_since: self.stall.since,
            status,
            newest: self.listed_preview.clone(),
            visible_previews: self.visible_previews.clone(),
            working,
            can_leave_note: actor.profile().hides_coordination,
            ended: self.ended.clone(),
            finished: self.finished.clone(),
            backend: actor.backend_id(),
            provider_bindings: actor
                .provider_sessions()
                .map(|(id, s)| {
                    (
                        id.clone(),
                        s.ended_at,
                        s.links.values().filter_map(|link| link.exited_at).min(),
                    )
                })
                .collect(),
            provider_mirrors: actor
                .jobs()
                .jobs()
                .filter(|j| j.provider_owned())
                .map(|j| {
                    (
                        j.id.clone(),
                        actor.jobs().provider_replacement(j).map(str::to_owned),
                    )
                })
                .collect(),
            jobs: actor
                .jobs()
                .jobs()
                .filter(|job| job.status.is_active() || job.updated_at_ms >= shown_since)
                .cloned()
                .collect(),
            books: self.books.clone(),
            speech: self.speech.clone(),
            broken: broken.map(str::to_string),
            owner_waits: self.owner_waits(),
            glanced: broken.is_some(),
        }))
    }

    /// Publishes the agent's view and tells the clients what changed since they were last told.
    fn show(&mut self, changed: Changed, joined_reads: &[JoinedRead]) {
        let by_hand = std::mem::take(&mut self.let_go_by_hand);
        let queue_edit = self.queue_edit.take();
        let passed = std::mem::take(&mut self.passed);
        let stall_changed = self.refresh_stall();
        if let Some(actor) = &self.actor {
            let alive = actor.running_silence_since().unwrap_or(0);
            self.alive.store(alive, Ordering::Relaxed);
        }
        if !(changed.conversation
            || changed.status
            || changed.queue
            || changed.jobs
            || stall_changed)
        {
            return;
        }
        if stall_changed {
            self.publish_view();
        }
        // A turn that began with its message's row (a send that waited for it): the row and
        // the start committed together (issue 798).
        let began_with_row = changed.conversation
            && self.actor.as_ref().is_some_and(|actor| {
                let now = actor.status().live.map(|live| live.turn);
                let was = self
                    .told
                    .as_ref()
                    .and_then(|told| told.live.as_ref())
                    .map(|was| was.turn);
                now.is_some() && now != was
            });
        let tell_read = changed.conversation && (!joined_reads.is_empty() || began_with_row);
        if changed.conversation {
            self.update_previews();
        }
        if tell_read {
            // The read, or the start, and the row committed together. Tell clients to read the
            // row before telling them to remove its queue item, or that the turn works.
            self.tell_transcript();
        }
        let job_events = self
            .actor
            .as_mut()
            .map(Actor::take_job_events)
            .unwrap_or_default();
        let Some(actor) = &self.actor else {
            return;
        };
        let status = actor.status();
        let backend = actor.backend_id();
        let before = self.told.take();
        let was_live = before.as_ref().and_then(|told| told.live.as_ref());
        let was_waiting: &[TurnId] = before.as_ref().map_or(&[], |told| told.waiting.as_slice());
        // The messages that have joined the queue since the clients were last told.
        let joined: Vec<Waiting> = if status
            .waiting
            .iter()
            .any(|turn| !was_waiting.contains(turn))
        {
            actor
                .queue()
                .unwrap_or_default()
                .into_iter()
                .filter(|waiting| !was_waiting.contains(&waiting.turn))
                .collect()
        } else {
            Vec::new()
        };
        let turn_ended = status.last.as_ref().map(|last| last.id)
            != before
                .as_ref()
                .and_then(|told| told.last.as_ref())
                .map(|was| was.id);
        let now = self.now_ms();
        // A process that said its first word measures how long the next start takes.
        if let (Some(was), Some(live)) = (was_live, status.live.as_ref())
            && was.turn == live.turn
            && was.starting
            && !live.starting
        {
            crate::availability::started(backend, now - was.moved_at_ms);
        }
        // What the agent last finished for its user is another thing once a turn of the
        // user's or the Oracle's began or ended, and once something came to wait for the
        // agent or was taken back: whatever else it does between leaves that as it was.
        // (An agent that is started again is opened anew, and it is read then.)
        let began = status
            .live
            .as_ref()
            .filter(|live| Some(live.turn) != was_live.map(|was| was.turn));
        let ended = status.last.as_ref().filter(|_| turn_ended);
        if let Some(c) = &self.setup.hub.capture {
            if let Some(live) = began {
                c.turn(now, "started", &self.setup.record.agent_id, live.turn.0);
            }
            if let Some(last) = ended {
                c.turn(now, "settled", &self.setup.record.agent_id, last.id.0);
            }
        }
        // A turn of the owner's that ended starts his while again, so a long turn's lane stays
        // his after it.
        if ended.is_some_and(|last| last.origin.is_user_send()) {
            crate::lane::mark_owners_turn(&self.setup.profile.run_dir, &self.setup.record.agent_id);
        }
        if let Some(last) = ended
            && matches!(
                last.outcome,
                Outcome::Interrupted { .. } | Outcome::Failed { .. }
            )
            && let Ok(message) = actor.message_of(last)
            && message.unminted
            && message.client_id().starts_with("call-open:")
            && let Some(trace) = message
                .trace_id
                .as_deref()
                .filter(|s| s.starts_with(clarp_kernel::calls::OPENING_TRACE))
        {
            self.setup.opening_gate.failed(message.client_id(), trace);
        }

        let theirs = |origin: &Origin| attention::for_the_user(origin.name());
        if began.is_some_and(|live| theirs(&live.origin))
            || ended.is_some_and(|last| theirs(&last.origin))
            || status.waiting != was_waiting
        {
            self.finished = self.last_finished();
        }
        if turn_ended {
            self.ended = self.last_end();
            // How the turn ended, for whether its backend works (the experience watcher's
            // `backend_failures`): a done turn answered when it left a note or any row of it,
            // in any audience, is a reply with words; a coordination reply hidden from the user
            // still answered. A front desk's relay of the user's word is the user's turn: its
            // silence counts. What cannot be read is never counted against the backend.
            if let Some(last) = ended
                && !self.setup.record.is_test
                && let Some(end) = self.ended.as_ref().filter(|end| end.turn == last.id.0)
            {
                use crate::experience_watch::said;
                let answered = end.note_count > 0
                    || match actor.row(&end.closes) {
                        Ok(Some(closing)) if said([&closing.entry], end.turn) => true,
                        Ok(Some(_)) => match actor.before(&end.closes, 200) {
                            Ok(Some(page)) => {
                                said(page.entries.iter().map(|row| &row.entry), end.turn)
                            }
                            Ok(None) | Err(_) => true,
                        },
                        Ok(None) | Err(_) => true,
                    };
                if let Some(how) = crate::experience_watch::judged(
                    &last.outcome,
                    &last.origin,
                    answered,
                    actor.carried_user_word(last),
                ) {
                    self.setup.hub.turn_ended(crate::experience_watch::Ended {
                        agent_id: self.setup.record.agent_id.clone(),
                        session: self.setup.record.session.clone(),
                        backend: backend.to_owned(),
                        turn: last.id.0,
                        at: last.ended_at_ms,
                        how,
                    });
                }
            }
            // What the turn used is told to the Host's tally, under the turn's own name: a
            // Host that starts again tells an agent's last turn once more, and it is still
            // counted once. What is too old to be counted is not told again.
            let counted_since = now - clarp_kernel::usage::KEPT_FOR_MS;
            if let Some(end) = self
                .ended
                .as_ref()
                .filter(|end| end.ended_at_ms > counted_since)
                && let Some(mut used) = clarp_kernel::usage::Used::said(
                    backend,
                    end.ended_at_ms,
                    (end.tokens_in, end.tokens_out),
                    end.cost_micros.map(|micros| micros as f64 / 1_000_000.0),
                    end.cost_so_far.is_some(),
                )
            {
                let agent_id = &self.setup.record.agent_id;
                used.providers.clone_from(&end.provider_usage);
                used.agent_id = Some(agent_id.clone());
                used.turn_id = Some(end.trace_id.clone().unwrap_or_else(|| end.turn.to_string()));
                used.parent_agent_id = self.setup.record.parent_agent_id.clone();
                used.parent_turn_id = self.setup.record.parent_turn_id.clone();
                self.setup.tally.ended(agent_id, end.turn, used);
            }
            // And what the tool wrote of its account's limits meanwhile is read, whatever
            // became of the turn: Codex writes it into its conversation's own record.
            if backend == crate::quota::CODEX || backend == crate::quota::CLAUDE {
                let session = status.backend_session.as_deref().unwrap_or("");
                // How it ended: where it completed, by the turn's own end, which is the same
                // when a Host that starts again tells the turn once more.
                use crate::quota::Ending;
                let refused = clarp_kernel::failures::USAGE_LIMIT;
                let how = match status.last.as_ref().map(|last| (&last.outcome, last)) {
                    Some((Outcome::Completed, last)) => Ending::Completed(last.ended_at_ms),
                    Some((Outcome::Failed { kind, .. }, _)) if kind == refused => Ending::Refused,
                    _ => Ending::Otherwise,
                };
                // And what the tool itself said of its account in the turn, where it did.
                let said = self.ended.as_ref().and_then(|end| end.limits.clone());
                self.setup.tally.over(backend, session, how, said);
            }
        }
        let (hub, record) = (self.setup.hub.clone(), self.setup.record.clone());
        if record.is_oracle_internal {
            self.told = Some(status);
            self.publish_view();
            return;
        }
        // A helper that reported is shown working while a turn of its runs: when a turn
        // begins or ends, the apps are told to read the list again to see it, once the view
        // they read has the new status (below). A turn its parent's message began is told by
        // the fleet, which moves the helper back to work for that message, so it is not told
        // twice.
        let shown =
            |in_turn| clarp_kernel::helpers::shown_state(record.helper_state.as_deref(), in_turn);
        let for_its_parent = was_live.is_none()
            && status.live.as_ref().is_some_and(|live| {
                record.parent_agent_id.is_some()
                    && actor.live_sender_agent_id(live.turn) == record.parent_agent_id.as_deref()
            });
        // A helper that does not read `running` by its own state works for its makers while a
        // turn of its runs (issue 936): the turn's start and end move the rows above it though
        // its own state reads the same, and they are told the same way.
        let works_above = was_live.is_some() != status.live.is_some()
            && record.is_helper()
            && record.parent_agent_id.is_some()
            && shown(was_live.is_some()) != Some("running")
            && shown(status.live.is_some()) != Some("running");
        let helper_moved = (shown(was_live.is_some()) != shown(status.live.is_some())
            && !for_its_parent)
            || works_above;

        let began_from_the_queue = status
            .live
            .as_ref()
            .is_some_and(|live| live.from_queue && was_live.map(|was| was.turn) != Some(live.turn));
        let directory = if !joined.is_empty()
            || !joined_reads.is_empty()
            || began_from_the_queue
            || queue_edit.is_some()
        {
            hub.queue_directory()
        } else {
            None
        };
        let name = |sender| wire::queue_sender_name(sender, directory.as_deref());

        // The queue: a message joined it, one left it to run, it was held or let go.
        for waiting in &joined {
            let sender = waiting.sender_agent_id.as_deref();
            let item = wire::QueueIdentity {
                client_id: &waiting.told_id,
                origin: &waiting.origin,
                sender_agent_id: sender,
                sender_name: name(sender),
            };
            hub.publish(
                wire::queue_joined(&record, &status, item, waiting.read_together),
                now,
            );
        }
        for read in joined_reads {
            let sender = read.sender_agent_id.as_deref();
            let item = wire::QueueIdentity {
                client_id: &read.client_id,
                origin: &read.origin,
                sender_agent_id: sender,
                sender_name: name(sender),
            };
            let mut event = wire::queue_updated(&record, &status, wire::QueueUpdate::Started(item));
            event["queue_depth"] = json!(read.queue.listed);
            event["queue_paused"] = json!(read.queue.paused);
            event["queue_revision"] = json!(read.queue.revision);
            hub.publish(event, now);
        }
        // A turn began: the word a send is answered with, for every client that did not send it.
        if let Some(live) = &status.live
            && was_live.map(|was| was.turn) != Some(live.turn)
        {
            // It left the queue to run: it had waited there, or it was left for later and
            // nothing was in its way.
            if live.from_queue {
                let sender = actor.live_sender_agent_id(live.turn);
                hub.publish(
                    wire::queue_updated(
                        &record,
                        &status,
                        wire::QueueUpdate::Started(wire::QueueIdentity {
                            client_id: &live.client_id,
                            origin: &live.origin,
                            sender_agent_id: sender,
                            sender_name: name(sender),
                        }),
                    ),
                    now,
                );
            }
            hub.publish(
                wire::dispatched(
                    &record,
                    live,
                    status.queue_depth,
                    &working_with(actor, live, &hub),
                ),
                now,
            );
        }
        // A turn that waited for an account is taken up: the word is said once more, as the
        // Python Host says it when it gives the turn to its tool anew.
        if let (Some(live), Some(was)) = (&status.live, was_live)
            && was.turn == live.turn
            && waits_for_an_account(was)
            && !waits_for_an_account(live)
        {
            hub.publish(
                wire::dispatched(
                    &record,
                    live,
                    status.queue_depth,
                    &working_with(actor, live, &hub),
                ),
                now,
            );
        }
        // The mailbox was held or let go, or a waiting message was taken back: it left the
        // queue and no turn began for it. A hold that ended by itself, because the last
        // thing it held went to run, was told with that turn a moment ago.
        let held_or_let_go = before
            .as_ref()
            .is_some_and(|told| told.paused != status.paused);
        let told_with_its_turn = !status.paused && !by_hand && began_from_the_queue;
        let taken_back = was_waiting.iter().any(|turn| {
            !status.waiting.contains(turn)
                && !joined_reads.iter().any(|read| read.turn == *turn)
                && status.live.as_ref().map(|live| live.turn) != Some(*turn)
                && status.last.as_ref().map(|last| last.id) != Some(*turn)
        });
        let update = match &queue_edit {
            Some(QueueEdit::Edited { item, text }) => Some(wire::QueueUpdate::Edited {
                item,
                text,
                sender_name: name(item.sender_agent_id.as_deref()),
            }),
            Some(QueueEdit::Deleted(item)) => Some(wire::QueueUpdate::Deleted {
                item,
                sender_name: name(item.sender_agent_id.as_deref()),
            }),
            Some(QueueEdit::Changed) => Some(wire::QueueUpdate::Mailbox),
            None if (held_or_let_go && !told_with_its_turn)
                || taken_back
                || changed.stop_released_waiting =>
            {
                Some(wire::QueueUpdate::Mailbox)
            }
            None => None,
        };
        if let Some(update) = update {
            hub.publish(wire::queue_updated(&record, &status, update), now);
        }
        // What the agent passed through on the way: each state in its turn, as it stood. A
        // tool that prints a whole turn in one breath is told as one that took its time.
        let mut last_told = before.as_ref().map(told_state);
        let live_now = status.live.as_ref().map(|live| live.turn);
        for stood in &passed {
            // Of the turn that holds the agent, or of the one that ended with nothing begun
            // after it: what a turn passed through that another has followed in the same
            // breath is not told after that one began.
            let of = stood.live.as_ref().map(|live| live.turn);
            let in_order = of.is_some() && (live_now.is_none() || live_now == of);
            if in_order && last_told != Some(told_state(stood)) {
                tell_work(&hub, actor, &record, stood, backend, (None, None), now);
                last_told = Some(told_state(stood));
            }
        }
        // What the agent is doing changed: its state, and the line that describes it.
        if last_told != Some(told_state(&status)) || stall_changed {
            // How a turn ended is told once, a Stop's `interrupted` too: here when the next
            // turn began in the same breath, else by the state told below.
            if turn_ended && status.live.is_some() {
                // The agent as it stood when the turn had ended and the next had not begun,
                // told first: a client that waits for an agent to be done hears that it was.
                let rested = Status {
                    live: None,
                    ..status.clone()
                };
                hub.publish(
                    wire::state(&record, &rested, backend, self.ended.as_ref()),
                    now,
                );
                hub.publish(wire::activity(&record, &rested), now);
            }
            tell_work(
                &hub,
                actor,
                &record,
                &status,
                backend,
                (self.ended.as_ref(), self.stall.since),
                now,
            );
        }
        let mut alert_queued = false;
        // A turn ended with an answer: the user is told, once.
        let answered = status
            .last
            .as_ref()
            .filter(|last| turn_ended && last.outcome == Outcome::Completed);
        // The answer is the row that closed the turn. It need not be the newest row: a message
        // that was left for later enters the conversation in the same breath.
        let answer = answered.and_then(|ended| {
            let end = self.ended.as_ref().filter(|end| end.turn == ended.id.0)?;
            let closed = actor.row(&end.closes).ok()??;
            matches!(closed.entry, Entry::Reply(_)).then_some((ended, closed))
        });
        if let Some((ended, reply)) = &answer {
            // The message the turn answered, and the app it came from: a user who asked at
            // the desk is not paged.
            let (message_id, client) = actor.message_of(ended).map_or_else(
                |_| (String::new(), String::new()),
                |message| (message.id, message.client.unwrap_or_default()),
            );
            let asked = wire::Asked {
                message_id: &message_id,
                client: &client,
            };
            let id = clarp_kernel::notify::id(&record.agent_id, ended.ended_at_ms);
            // A reply with nothing for the user in it is not something to be told of, and
            // neither is what agents say to each other.
            if let Some(mut told) =
                wire::user_notification(&record, &id, &asked, reply, ended.ended_at_ms)
            {
                // A reply while a request waits for the user is something to answer: the
                // owner switches it as such (`needs_you`).
                let needs_response = actor.artifacts().has_pending_decision(now);
                let event = if needs_response {
                    clarp_kernel::notify_events::Event::NeedsYou
                } else {
                    clarp_kernel::notify_events::Event::Reply
                };
                let directory = hub.queue_directory();
                let alert = crate::notify_settings::alerts_in(directory.as_deref(), event, &record);
                told["event"] = json!(event.id());
                told["alert"] = json!(alert);
                told["message_id"] = told["source_message_id"].clone();
                let order = crate::pusher::Order::observe(self.setup.clock.as_ref());
                order.event(&mut told);
                let (body_loc, extra) = crate::pusher::preview_keys(&record, &told);
                // A phone that is not listening is pushed to, when the rule says so. With a
                // sound when the agent still waits for an answer from the user.
                if told["push"] == true && alert {
                    alert_queued = true;
                    self.setup.pusher.turn_done(TurnDone {
                        order,
                        badge: told["badge"] == true,
                        unread: told["unread"] == true,
                        session: record.session.clone(),
                        persona: record.persona.clone(),
                        notification_id: id.clone(),
                        preview: crate::pusher::preview_of(
                            &record,
                            told["preview"].as_str().unwrap_or(""),
                        ),
                        needs_response,
                        event,
                        agent_id: record.agent_id.clone(),
                        message_id: told["message_id"].as_str().unwrap_or("").to_string(),
                        category: crate::pusher::REPLY_CATEGORY.to_string(),
                        body_loc,
                        extra,
                        ..TurnDone::default()
                    });
                }
                hub.publish(told, now);
            }
        }
        // A turn that failed, once the Host stopped trying: the user is told, once.
        if let Some(ended) = status.last.as_ref().filter(|_| turn_ended)
            && (before.is_some() || ended.ended_at_ms >= self.born_ms)
            && let Some(told) = {
                // The user's own message the turn was for, which a retry sends again.
                let message = actor.message_of(ended).ok().filter(|message| {
                    message.origin == clarp_kernel::turn::Origin::User && message.sender.is_none()
                });
                let model = actor.turn_model().unwrap_or_default();
                let turn = wire::FailedTurn {
                    model: &model,
                    message_id: message.as_ref().map_or("", |message| message.id.as_str()),
                    trace_id: message
                        .as_ref()
                        .and_then(|message| message.trace_id.as_deref())
                        .unwrap_or(""),
                };
                wire::failed_notification(&record, ended, &turn)
            }
        {
            let event = clarp_kernel::notify_events::Event::Failed;
            let directory = hub.queue_directory();
            let alert = crate::notify_settings::alerts_in(directory.as_deref(), event, &record);
            let mut told = told;
            told["alert"] = json!(alert);
            if alert {
                alert_queued = true;
                let mut push = crate::pusher::failed(&record, &told);
                push.order = crate::pusher::Order::observe(self.setup.clock.as_ref());
                push.order.event(&mut told);
                self.setup.pusher.turn_done(push);
            } else {
                // Switched off, or a muted agent's: the chat is marked unread, and no popup.
                // Apps from before this event pop up any `user-notification` whatever its
                // `alert` says, and know no `chat-unread`, which they leave alone.
                told["type"] = json!(crate::notify_settings::CHAT_UNREAD);
            }
            hub.publish(told, now);
        }
        if !alert_queued
            && (turn_ended
                || was_live.is_some_and(working_for_badge)
                    != status.live.as_ref().is_some_and(working_for_badge))
            && hub.queue_directory().is_some_and(|directory| {
                badge_chat(&record, &directory)
                    && directory.push.active().any(|row| {
                        row.platform == "ios"
                            && row.provider != "fcm"
                            && directory.can_receive(&row.principal)
                    })
            })
        {
            self.setup.pusher.refresh_badge();
        }
        // A job changed: the clients are told the job as it now stands, once for each change.
        for event in job_events {
            if let Some(job) = actor.jobs().get(&event.id) {
                let replacement = actor.jobs().provider_replacement(job);
                let mut told = wire::job_updated(&record, job, event.at);
                told["job"] = clarp_kernel::provider_tasks::projected_event(
                    &told["job"],
                    replacement,
                    event.at,
                );
                told["status"] = told["job"]["status"].clone();
                told["change_revision"] = json!(event.revision);
                let status = told["status"].as_str().unwrap_or_default().to_owned();
                hub.publish(told, now);
                // A job of the agent's own that ended is told the owner, where they want it:
                // once for each run and how it ended.
                if event.at >= self.born_ms
                    && let Some(mut done) = wire::job_notification(&record, job, event.at)
                {
                    let key = done["notification_id"].as_str().unwrap_or("").to_owned();
                    let event = clarp_kernel::notify_events::Event::JobDone;
                    let directory = hub.queue_directory();
                    if self.jobs_alerted.insert(key)
                        && crate::notify_settings::alerts_in(directory.as_deref(), event, &record)
                    {
                        let mut push = crate::pusher::job_done(&record, &done);
                        push.order = crate::pusher::Order::observe(self.setup.clock.as_ref());
                        push.order.event(&mut done);
                        self.setup.pusher.turn_done(push);
                        hub.publish(done, now);
                    }
                }
                if job.provider_owned() || job.metadata.get("tool_use_id").is_some() {
                    let key = (job.generation, status);
                    if self.jobs_told.get(&job.id) != Some(&key) {
                        self.jobs_told.insert(job.id.clone(), key);
                        hub.publish(json!({"type":"agent-roster","kind":"background-job"}), now);
                    }
                }
            }
        }
        self.told = Some(status);
        self.publish_view();
        if changed.status || changed.queue || stall_changed {
            hub.availability_moved(&record.agent_id);
        }
        if helper_moved {
            hub.publish(wire::roster("helper-state", &record.session), now);
        }
        if changed.conversation && !tell_read {
            let now = Instant::now();
            match self.transcript_sent {
                Some(sent) if now.duration_since(sent) < TRANSCRIPT_EVERY => {
                    self.transcript_due = Some(sent + TRANSCRIPT_EVERY);
                }
                _ => self.tell_transcript(),
            }
        }
    }

    fn tell_transcript(&mut self) {
        if self.setup.record.is_oracle_internal {
            return;
        }
        self.transcript_due = None;
        self.transcript_sent = Some(Instant::now());
        let now = self.now_ms();
        // The view the apps read: what its row in the snapshot says now.
        let view = self.view.borrow().clone();
        let mut event = wire::transcript_updated(&self.setup.record, &view.status);
        // What changed since the last word of it: the rows above the revision that one told,
        // in the same conversation. A connection that asked for rows is sent them in it.
        let conversation = event["conversation_id"].as_str().unwrap_or("").to_string();
        let head = view.status.head_revision;
        if let Some((told_in, told)) = &self.transcript_told
            && *told_in == conversation
            && *told > 0
            && head >= *told
        {
            event["rows_from"] = json!(told);
        }
        self.transcript_told = Some((conversation, head));
        if let Some(session) = self.helper_change_session.take() {
            event["backend_session_id"] = Value::String(session);
        }
        self.setup.hub.publish(event, now);
    }

    fn show_broken(&self, why: &str) {
        let mut view = (**self.view.borrow()).clone();
        view.broken = Some(why.to_string());
        view.stalled_since = None;
        // An agent that could not be opened is no longer read from its glance.
        view.glanced = false;
        self.glance.set(None);
        self.view.send_replace(Arc::new(view));
        self.setup
            .hub
            .availability_moved(&self.setup.record.agent_id);
    }
}

/// What a client is shown as an agent's state: which turn runs and what it does, or which
/// turn ended last, and a repair's note while it stands. A change in any of it is told.
fn told_state(status: &Status) -> ToldState {
    let live = status.live.as_ref();
    // What it does within its state: the tool it runs, or that it writes its answer now.
    // An agent that goes from thinking to answering is thinking still by its state, and
    // the apps are told all the same, as the Python Host tells them.
    let doing = match live.map(|live| &live.activity) {
        // It waits for an account: when it is taken up the apps are told that it works again.
        // And when what it waits for is said in other words: one that serves its model.
        _ if live.is_some_and(|live| live.waits_for_its_model.is_some()) => {
            "an account for its model".to_string()
        }
        _ if live.is_some_and(waits_for_an_account) => "an account".to_string(),
        // It waits for the network, or the network was found there and the turn reconnects:
        // the apps are told each as the check finds it.
        _ if live.is_some_and(|live| live.waits_for_the_network) => "the network".to_string(),
        _ if live.is_some_and(|live| live.network_retry_at_ms.is_some()) => {
            "a reconnect".to_string()
        }
        Some(Activity::Tool { name }) => name.clone(),
        Some(Activity::Responding) => wire::RESPONDING.to_string(),
        // Each try of a provider that would not answer changes the line the apps show.
        Some(Activity::Retrying(retry)) => retry.headline(),
        _ => String::new(),
    };
    (
        live.map(|live| live.turn),
        wire::state_name(&wire::state_kind(status)),
        doing,
        status.last.as_ref().map(|last| last.id),
        status.label.clone(),
        // An attempt of the live turn failed and the turn is tried again: the apps are told
        // that it reconnects. They are not told when the next attempt begins.
        live.map_or(0, |live| live.failed_attempts),
        // A repair: the same state, told again with who repaired it and why.
        status.note.as_ref().map(|note| note.at_ms),
    )
}

/// What [`told_state`] compares: a change in any of it is told.
type ToldState = (
    Option<TurnId>,
    String,
    String,
    Option<TurnId>,
    String,
    u32,
    Option<i64>,
);

/// Whether a live turn waits for an account: between two attempts, or before its first.
fn waits_for_an_account(live: &clarp_actor::LiveStatus) -> bool {
    let parked = live.parked.as_ref();
    live.held_for_an_account || parked.is_some_and(|parked| parked.wait.is_for_an_account())
}

/// Account waits, network waits and questions to the user leave an otherwise live chat
/// eligible.
fn working_for_badge(live: &clarp_actor::LiveStatus) -> bool {
    live.activity != Activity::Waiting && !waits_for_an_account(live) && !live.waits_for_the_network
}

/// Helpers belong to their root chat, so an archived ancestor rules out the helper too.
fn badge_chat(record: &AgentRecord, directory: &crate::fleet::Directory) -> bool {
    let mut current = record;
    for _ in 0..=directory.members.len() {
        if current.is_janitor || current.archived_at_ms.is_some() {
            return false;
        }
        let Some(parent) = current
            .parent_agent_id
            .as_deref()
            .and_then(|id| directory.by_id(id))
        else {
            return true;
        };
        current = &parent.record;
    }
    false
}

/// Passes what the thread of one attempt of a turn says on to the agent's thread.
fn tell(tx: &mpsc::Sender<Ask>, turn: TurnId, attempt: u32, told: Told) {
    let ask = match told {
        Told::SpoolChanged => Ask::SpoolChanged,
        Told::Gone => Ask::ShimGone { turn, attempt },
        Told::Failed(reason) => Ask::LaunchFailed {
            turn,
            attempt,
            reason,
            opening_tries: None,
        },
        Told::OpeningGaveUp { tries, reason } => Ask::LaunchFailed {
            turn,
            attempt,
            reason,
            opening_tries: Some(tries),
        },
    };
    let _ = tx.send(ask);
}

/// The answer that is owed to whoever asked for a command, to be given once what follows
/// from the command is done and published: what they read next is what they were told.
type Owed = Box<dyn FnOnce() + Send>;

/// Nobody asked: nothing is owed.
fn nobody() -> Owed {
    Box::new(|| {})
}

/// The result of a command, for the thread to go on with what follows from it, and the
/// answer that is owed for it. A command that failed is answered at once.
/// Whom a turn that begins works for, as its working state says it: the agents when another
/// agent's message began it and this agent can leave a note (its profile says so), with that
/// agent named when it is one of this Host; the user otherwise. A mark that cannot be read is
/// the user's: nothing is hidden by a fault.
fn working_with(actor: &Actor, live: &clarp_actor::LiveStatus, hub: &Hub) -> wire::WorkingWith {
    if !actor.profile().hides_coordination {
        return wire::WorkingWith::User;
    }
    let Ok(Some(sender)) = actor.mark(live.turn.0) else {
        return wire::WorkingWith::User;
    };
    if sender.is_empty() {
        return wire::WorkingWith::Agents { sender: None };
    }
    let known = hub.queue_directory().and_then(|directory| {
        directory
            .named(&sender)
            .map(|member| member.record.persona.clone())
    });
    wire::WorkingWith::Agents {
        sender: known.map(|name| (sender, name)),
    }
}

fn tell_work(
    hub: &Hub,
    actor: &Actor,
    record: &AgentRecord,
    status: &Status,
    backend: &str,
    (ended, stalled_since): (Option<&TurnEnd>, Option<i64>),
    now: i64,
) {
    let mut state = wire::state(record, status, backend, ended);
    let mut activity = wire::activity(record, status);
    wire::mark_stall(&mut activity, stalled_since);
    if let Some(live) = &status.live
        && matches!(
            state["kind"].as_str(),
            Some("thinking" | "tool" | "compacting")
        )
    {
        let who = working_with(actor, live, hub);
        // State-watcher events identify the audience through the trace on that event.
        // A reconnect has no trace, but a hidden turn still needs its activity veiled.
        if state["detail"]["trace_id"]
            .as_str()
            .is_some_and(|trace| !trace.is_empty())
        {
            who.tell(&mut state);
        }
        if hub
            .queue_directory()
            .is_none_or(|directory| crate::hidden_coordination::hides(&directory, &record.agent_id))
            && let Some(headline) = who.headline()
        {
            clarp_kernel::hidden_coordination::veil_detail(&mut state["detail"], &headline);
            clarp_kernel::hidden_coordination::veil_activity(&mut activity, &headline);
        }
    }
    hub.publish(state, now);
    hub.publish(activity, now);
}

fn launch_permitted(tx: &mpsc::Sender<Ask>, turn: TurnId, attempt: u32) -> bool {
    let (answer, permit) = mpsc::sync_channel(1);
    tx.send(Ask::LaunchPermit {
        turn,
        attempt,
        answer,
    })
    .is_ok()
        && permit.recv().unwrap_or(false)
}

fn answered<T: Send + 'static>(
    result: Result<(T, Outputs), ActorError>,
    answer: Answer<T>,
) -> Result<(Outputs, Owed), ActorError> {
    match result {
        Ok((value, out)) => {
            let owed: Owed = Box::new(move || {
                let _ = answer.send(Ok(value));
            });
            Ok((out, owed))
        }
        Err(error) => {
            let _ = answer.send(Err(unavailable(&error)));
            Err(error)
        }
    }
}

/// Answers a question that changes nothing.
fn read<T>(result: Result<T, ActorError>, answer: Answer<T>) -> Result<(), ActorError> {
    match result {
        Ok(value) => {
            let _ = answer.send(Ok(value));
            Ok(())
        }
        Err(error) => {
            let _ = answer.send(Err(unavailable(&error)));
            Err(error)
        }
    }
}

/// While an agent cannot be opened, whoever asks is told why instead of being left waiting.
/// Returns false when the agent was closed meanwhile.
fn refuse_for(
    rx: &mpsc::Receiver<Ask>,
    wait: Duration,
    why: &str,
    amended: &mut dyn FnMut(AgentRecord),
) -> bool {
    let until = Instant::now() + wait;
    loop {
        let refusal = || Unavailable::new(format!("the agent cannot be opened: {why}"));
        match rx.recv_timeout(until.saturating_duration_since(Instant::now())) {
            Ok(Ask::SetMove { answer, .. }) => drop(answer.send(Err(refusal()))),
            Ok(Ask::LaunchPermit { answer, .. }) => drop(answer.send(false)),
            Ok(Ask::Send { answer, .. }) => drop(answer.send(Err(refusal()))),
            Ok(Ask::LeaveNote { answer, .. }) => drop(answer.send(Err(refusal()))),
            Ok(Ask::Stop { answer, .. }) => drop(answer.send(Err(refusal()))),
            Ok(Ask::Repair { answer, .. }) => drop(answer.send(Err(refusal()))),
            Ok(Ask::Resume { answer, .. }) => drop(answer.send(Err(refusal()))),
            Ok(Ask::StartAgain { answer }) => drop(answer.send(Err(refusal()))),
            Ok(Ask::RotateSession { answer, .. }) => drop(answer.send(Err(refusal()))),
            Ok(Ask::Queue { answer }) => drop(answer.send(Err(refusal()))),
            Ok(Ask::Experience { answer, .. }) => drop(answer.send(Err(refusal()))),
            Ok(Ask::OpeningRow { answer, .. }) => drop(answer.send(Err(refusal()))),
            Ok(Ask::Fate { answer, .. }) => drop(answer.send(Err(refusal()))),
            Ok(Ask::UnrunRequest { answer, .. }) => drop(answer.send(Err(refusal()))),
            Ok(Ask::Standing { answer, .. }) => drop(answer.send(Err(refusal()))),
            Ok(Ask::RunningTrace { answer, .. }) => drop(answer.send(Err(refusal()))),
            Ok(Ask::Shown { answer }) => drop(answer.send(Err(refusal()))),
            Ok(Ask::SaidSoFar { answer, .. }) => drop(answer.send(Err(refusal()))),
            Ok(Ask::Import { answer, .. } | Ask::TakeUp { answer, .. }) => {
                drop(answer.send(Err(refusal())));
            }
            Ok(Ask::ChangeTool { answer, .. }) => drop(answer.send(Err(refusal()))),
            Ok(Ask::TransitHold { answer, .. }) => drop(answer.send(Err(refusal()))),
            Ok(Ask::Withdraw { answer, .. }) => drop(answer.send(Err(refusal()))),
            Ok(Ask::SendNow { answer, .. }) => drop(answer.send(Err(refusal()))),
            Ok(Ask::TakeOver { answer, .. }) => drop(answer.send(Err(refusal()))),
            Ok(Ask::Steer { answer, .. }) => drop(answer.send(Err(refusal()))),
            Ok(Ask::Reword { answer, .. }) => drop(answer.send(Err(refusal()))),
            Ok(Ask::Note { answer, .. }) => drop(answer.send(Err(refusal()))),
            Ok(Ask::Tail { answer, .. } | Ask::After { answer, .. }) => {
                drop(answer.send(Err(refusal())));
            }
            Ok(Ask::Before { answer, .. }) => drop(answer.send(Err(refusal()))),
            Ok(Ask::Label { answer, .. }) => drop(answer.send(Err(refusal()))),
            Ok(Ask::RetireLabel { answer, .. }) => drop(answer.send(Err(refusal()))),
            Ok(Ask::Job { answer, .. }) => drop(answer.send(Err(refusal()))),
            Ok(Ask::Publish { answer, .. }) => drop(answer.send(Err(refusal()))),
            Ok(Ask::TakePlans { answer, .. }) => drop(answer.send(Err(refusal()))),
            Ok(Ask::TakeLibrary { answer, .. }) => drop(answer.send(Err(refusal()))),
            Ok(Ask::Hold { answer, .. }) => drop(answer.send(Err(refusal()))),
            Ok(Ask::TerminalFacts { answer }) => drop(answer.send(Err(refusal()))),
            Ok(Ask::OpenTerminal { answer }) => drop(answer.send(Err(refusal()))),
            Ok(Ask::JobRecord { answer, .. }) => drop(answer.send(Err(refusal()))),
            Ok(Ask::JobTimeline { answer, .. }) => drop(answer.send(Err(refusal()))),
            Ok(Ask::Bookkeeping { answer, .. }) => drop(answer.send(Err(refusal()))),
            Ok(Ask::Delegation { answer, .. }) => drop(answer.send(Err(refusal()))),
            Ok(Ask::KeeperEvents { answer, .. }) => drop(answer.send(Err(refusal()))),
            Ok(Ask::GoalEvents { answer, .. }) => drop(answer.send(Err(refusal()))),
            Ok(Ask::GoalList { answer, .. }) => drop(answer.send(Err(refusal()))),
            Ok(Ask::GoalShowForClient { answer, .. }) => drop(answer.send(Err(refusal()))),
            Ok(Ask::GoalGet { answer, .. }) => drop(answer.send(Err(refusal()))),
            Ok(Ask::GoalReadDocument { answer, .. }) => drop(answer.send(Err(refusal()))),
            Ok(Ask::Row { answer, .. }) => drop(answer.send(Err(refusal()))),
            Ok(Ask::Delivery { answer, .. }) => drop(answer.send(Err(refusal()))),
            Ok(Ask::RevisionAt { answer, .. }) => drop(answer.send(Err(refusal()))),
            Ok(Ask::Goal { answer, .. }) => drop(answer.send(Err(refusal()))),
            Ok(Ask::NativeGoal { answer, .. }) => drop(answer.send(Err(refusal()))),
            Ok(Ask::NativeGoalReply {
                answer: Some(answer),
                ..
            }) => drop(answer.send(Err(refusal()))),
            Ok(
                Ask::NativeGoalReply { answer: None, .. }
                | Ask::NativeGoalSeen(_)
                | Ask::NativeGoalWatchLost
                | Ask::NativeGoalReconciled(_)
                | Ask::NativeGoalRetired { .. }
                // Its answer is dropped: the launch that asked takes that as a no.
                | Ask::ClaudeLane(_)
                | Ask::CodexLaneFull(_)
                // An agent that is gone runs no attempt.
                | Ask::MuseMissed(_)
                | Ask::MuseTake
                | Ask::MuseTaken
                | Ask::OpenCodeOwnServer(_),
            ) => {}
            Ok(Ask::Artifact { answer, .. }) => drop(answer.send(Err(refusal()))),
            Ok(Ask::ClaimLine { answer }) => drop(answer.send(Err(refusal()))),
            Ok(
                Ask::LineBegun { answer, .. }
                | Ask::LineEnded { answer, .. }
                | Ask::LineAnnounced { answer, .. },
            ) => drop(answer.send(Err(refusal()))),
            Ok(
                Ask::SpoolChanged
                | Ask::MirrorPlayback(_)
                | Ask::TakeoverHeld { .. }
                | Ask::TransitCheckpointHeld { .. }
                | Ask::ShimGone { .. }
                | Ask::LaunchFailed { .. }
                | Ask::LoginChanged
                | Ask::NetworkChecked { .. }
                | Ask::HelperRead { .. }
                | Ask::VisitProvider(_)
                | Ask::ExpireProviderLinks(_)
                | Ask::RefreshTelling
                | Ask::HistoricalRead { .. }
                | Ask::Terminal { .. }
                | Ask::AccountStop
                | Ask::AccountBack
                | Ask::AccountEnd
                | Ask::AccountHeld
                | Ask::Explained { .. },
            ) => {}
            // Who the agent is can be changed while it cannot be opened.
            Ok(Ask::Amended { record, taken }) => {
                amended(*record);
                let _ = taken.send(());
            }
            Ok(Ask::Close(closed)) => {
                drop(closed);
                return false;
            }
            Err(RecvTimeoutError::Disconnected) => return false,
            Err(RecvTimeoutError::Timeout) => return true,
        }
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod mailbox_tests {
    use super::*;

    /// Issue 935: a read asked of an agent that is still being opened, before its glance is
    /// read, waits for the glance and is answered from it while the agent's opening is still
    /// held: nothing of it goes to the agent's own thread, which is busy opening. A read once
    /// there is no glance to have goes to that thread, as before.
    #[tokio::test]
    async fn a_read_asked_before_the_glance_is_answered_from_it_while_the_opening_is_held() {
        use clarp_ports::log::LogEngine as _;
        let (mut handle, rx) = agent_mailbox();
        let opening = View {
            broken: Some(OPENING.to_string()),
            ..(**handle.view.borrow()).clone()
        };
        let (view_tx, view) = watch::channel(Arc::new(opening.clone()));
        handle.view = view;
        let asked = {
            let handle = handle.clone();
            tokio::spawn(async move { handle.tail(10, Which::All).await })
        };
        tokio::task::yield_now().await;
        assert!(!asked.is_finished(), "a read waits for the glance");
        assert!(
            rx.try_recv().is_err(),
            "and not in the opening agent's mailbox"
        );

        // What its log committed: one row.
        let root = std::env::temp_dir().join(format!("clarp-glance-read-{}", std::process::id()));
        let profile = clarp_actor::Profile {
            agent_id: "a1".to_string(),
            session: "maximus".to_string(),
            conversation_id: "conv-1".to_string(),
            dir: root.join("agents/a1"),
            run_dir: root.join("run"),
            cwd: root.join("work"),
            model: None,
            effort: None,
            told: None,
            tool_env: Vec::new(),
            stop_grace_ms: 3_000,
            keep_spools: false,
            accounts: clarp_kernel::recovery::Accounts::None,
            epoch: "epoch-test".to_string(),
            hides_coordination: false,
        };
        let engine = clarp_store_mem::MemEngine::new();
        let codecs = clarp_codec::standard_set("zstd").unwrap();
        let backend: Arc<dyn clarp_backend::Backend> =
            Arc::new(clarp_backend::scripted::Scripted::echo());
        let log = engine.open(&profile.dir, codecs.clone()).unwrap();
        let (mut writer, _) = Actor::open(profile.clone(), backend.clone(), log, 1_000).unwrap();
        assert!(
            writer
                .note("n-committed", "committed before the restart", 1_001)
                .unwrap()
                .0
        );
        let committed = writer.tail(10).unwrap();
        let read = engine.read_committed(&profile.dir, codecs).unwrap();
        let glance = Actor::glance(
            profile,
            backend,
            read,
            1_002,
            &mut clarp_actor::Phases::default(),
        )
        .unwrap();
        let clock: Arc<dyn Clock + Send + Sync> = Arc::new(clarp_ports::clock::SystemClock);

        // The glance is read, and its view says so; the opening is still held.
        handle.glance.set(Some(Arc::new(Glance {
            actor: Mutex::new(glance),
            clock,
        })));
        view_tx.send_replace(Arc::new(View {
            glanced: true,
            ..opening
        }));
        let page = asked.await.unwrap().unwrap();
        assert_eq!(page.entries.len(), committed.entries.len());
        assert_eq!(page.latest_revision, committed.latest_revision);
        assert_eq!(
            page.entries.last().map(|row| row.entry.id().to_string()),
            Some("n-committed".to_string())
        );
        assert!(
            rx.try_recv().is_err(),
            "the opening agent's mailbox was never asked"
        );

        // A worker that goes without deciding its glance (its thread could not be started)
        // leaves no read waiting: the read goes to the mailbox, which says the agent is closed.
        let (mut gone, closed) = agent_mailbox();
        gone.view = watch::channel(Arc::new(View {
            glanced: false,
            ..(**handle.view.borrow()).clone()
        }))
        .1;
        let producer = GlanceProducer(gone.glance.clone());
        let read = {
            let gone = gone.clone();
            tokio::spawn(async move { gone.tail(10, Which::All).await })
        };
        tokio::task::yield_now().await;
        assert!(!read.is_finished(), "a read waits for the glance");
        drop(closed);
        drop(producer);
        let refused = tokio::time::timeout(Duration::from_secs(5), read).await;
        assert!(
            matches!(refused, Ok(Ok(Err(_)))),
            "the read is answered that the agent is closed"
        );

        // Where there is no glance to have, the agent's own thread answers, once it is open.
        handle.glance.set(None);
        let asked = {
            let handle = handle.clone();
            tokio::spawn(async move { handle.tail(10, Which::All).await })
        };
        let waiting = tokio::task::spawn_blocking(move || rx.recv().ok().map(|ask| ask.kind()));
        assert_eq!(waiting.await.unwrap(), Some("Tail"));
        asked.abort();
        let _ = std::fs::remove_dir_all(root);
    }

    fn agent_mailbox() -> (AgentHandle, mpsc::Receiver<Ask>) {
        let (tx, rx) = mpsc::channel();
        let (_, view) = watch::channel(Arc::new(View {
            team_activity_ms: 0,
            last_real_message_ms: 0,
            native_goal: None,
            latest_turn_start: 0,
            latest_turn_activity: None,
            stalled_since: None,
            status: never_ran(),
            newest: None,
            visible_previews: Default::default(),
            working: None,
            can_leave_note: false,
            ended: None,
            finished: None,
            backend: "scripted",
            jobs: Vec::new(),
            provider_mirrors: BTreeMap::new(),
            provider_bindings: Vec::new(),
            books: Arc::default(),
            speech: Arc::default(),
            broken: None,
            owner_waits: Default::default(),
            glanced: false,
        }));
        (
            AgentHandle {
                slot: Arc::new(Mutex::new(ChannelState::Running(tx))),
                view,
                close: Arc::default(),
                alive: Arc::default(),
                glance: Arc::default(),
                route: Arc::default(),
                log_maintenance: Arc::default(),
            },
            rx,
        )
    }

    #[test]
    fn compact_if_dormant_skips_running_agent_without_invoking_closure() {
        let (agent, _rx) = agent_mailbox();
        assert!(!agent.is_dormant());
        let ran = agent.compact_if_dormant(|_, _| true);
        assert!(ran.is_none());
    }

    #[test]
    fn a_later_close_waits_for_the_first_reply_without_sending_another_request() {
        let (agent, rx) = agent_mailbox();
        assert!(!agent.close(Duration::ZERO));
        let Ask::Close(reply) = rx.try_recv().unwrap() else {
            panic!("expected a close request");
        };
        let again = agent.clone();
        assert!(!again.close(Duration::ZERO));
        assert!(matches!(rx.try_recv(), Err(mpsc::TryRecvError::Empty)));
        drop(reply);
        assert!(again.close(Duration::ZERO));
        assert!(matches!(rx.try_recv(), Err(mpsc::TryRecvError::Empty)));
    }

    #[test]
    fn admission_is_fenced_during_a_tombstone_write_and_restored_if_it_fails() {
        let (agent, rx) = agent_mailbox();
        let original = agent.clone();
        let answer = agent.keep_removal(|| {
            assert!(matches!(original.enqueue(Ask::LoginChanged), Err(Unavailable(why, _)) if why == REMOVING));
            Err(Unavailable::new("storage failed".into()))
        });
        assert!(matches!(answer, Err(Unavailable(why, _)) if why == "storage failed"));
        original.enqueue(Ask::LoginChanged).unwrap();
        assert!(matches!(rx.try_recv(), Ok(Ask::LoginChanged)));
        assert!(matches!(rx.try_recv(), Err(mpsc::TryRecvError::Empty)));
    }

    #[test]
    fn a_ready_deadline_gets_a_turn_under_continuous_mail() {
        let (tx, rx) = mpsc::channel();
        let now = Instant::now();
        let mut mailbox = Mailbox::default();
        tx.send(0).unwrap();
        for batch in 0..2 {
            for n in 0..32 {
                let expected = batch * 32 + n;
                tx.send(expected + 1).unwrap();
                assert_eq!(mailbox.next(&rx, Some(now), now), Ok(expected));
            }
            // Mail is still waiting. The timeout branch runs due work before
            // the 33rd message, then gives the mailbox its turn again.
            assert_eq!(
                mailbox.next(&rx, Some(now), now),
                Err(RecvTimeoutError::Timeout)
            );
        }
        for _ in 0..33 {
            tx.send(64).unwrap();
            assert_eq!(mailbox.next(&rx, None, now), Ok(64));
        }
        assert_eq!(
            mailbox.next(&rx, Some(now + Duration::from_secs(1)), now),
            Ok(64)
        );
        drop(tx);
        assert_eq!(
            mailbox.next(&rx, None, now),
            Err(RecvTimeoutError::Disconnected)
        );
    }

    #[test]
    fn drain_matching_coalesces_duplicates_without_reordering_other_mail() {
        let (tx, rx) = mpsc::channel();
        let now = Instant::now();
        let mut mailbox = Mailbox::default();
        for item in ["spool", "spool", "get-log", "spool", "send", "spool"] {
            tx.send(item).unwrap();
        }
        assert_eq!(mailbox.next(&rx, None, now), Ok("spool"));
        mailbox.drain_matching(&rx, |item| *item == "spool");
        assert!(!mailbox.is_empty());
        assert_eq!(mailbox.next(&rx, None, now), Ok("get-log"));
        assert_eq!(mailbox.next(&rx, None, now), Ok("send"));
        assert!(mailbox.is_empty());
    }

    #[test]
    fn should_keep_dormant_books_requires_recent_heavy_unpaused_active_agent() {
        let now_ms = 1_800_000_000_000_i64;
        let recent = Some(now_ms - HEAVY_RECENT_MS);
        let stale = Some(now_ms - HEAVY_RECENT_MS - 1);

        assert!(should_keep_dormant_books(
            false,
            false,
            false,
            HEAVY_AGENT_SEQ,
            recent,
            now_ms
        ));
        assert!(
            !should_keep_dormant_books(false, false, false, HEAVY_AGENT_SEQ, stale, now_ms),
            "stale heavy agents (>12h) must drop BooksSnapshot on idle retirement"
        );
        assert!(!should_keep_dormant_books(
            false,
            false,
            false,
            HEAVY_AGENT_SEQ,
            None,
            now_ms
        ));
        assert!(!should_keep_dormant_books(
            false,
            false,
            false,
            HEAVY_AGENT_SEQ - 1,
            recent,
            now_ms
        ));
        assert!(!should_keep_dormant_books(
            false,
            false,
            true,
            HEAVY_AGENT_SEQ,
            recent,
            now_ms
        ));
        assert!(!should_keep_dormant_books(
            false,
            true,
            false,
            HEAVY_AGENT_SEQ,
            recent,
            now_ms
        ));
        assert!(!should_keep_dormant_books(
            true,
            false,
            false,
            HEAVY_AGENT_SEQ,
            recent,
            now_ms
        ));
    }

    #[test]
    fn ask_resets_idle_retire_skips_background_and_read_only_probes() {
        let (queue_tx, _) = oneshot::channel();
        let (exp_tx, _) = oneshot::channel();
        let (tail_tx, _) = oneshot::channel();
        let (row_tx, _) = oneshot::channel();
        let (label_tx, _) = oneshot::channel();
        let (resume_tx, _) = oneshot::channel();
        let (deleg_tx, _) = mpsc::channel();

        assert!(!Ask::VisitProvider("native-1".into()).resets_idle_retire());
        assert!(!Ask::ExpireProviderLinks("native-1".into()).resets_idle_retire());
        assert!(!Ask::RefreshTelling.resets_idle_retire());
        assert!(!Ask::LoginChanged.resets_idle_retire());
        assert!(!Ask::AccountBack.resets_idle_retire());
        assert!(!Ask::Queue { answer: queue_tx }.resets_idle_retire());
        assert!(
            !Ask::Experience {
                since: 0,
                now: 1,
                answer: exp_tx,
            }
            .resets_idle_retire()
        );
        assert!(
            !Ask::Tail {
                limit: 10,
                which: Which::All,
                answer: tail_tx,
            }
            .resets_idle_retire()
        );
        assert!(
            !Ask::Row {
                id: "row-1".into(),
                answer: row_tx,
            }
            .resets_idle_retire()
        );
        assert!(
            !Ask::Delegation {
                command: DelegationCommand::Inspect(None),
                answer: deleg_tx,
            }
            .resets_idle_retire()
        );

        assert!(Ask::SpoolChanged.resets_idle_retire());
        assert!(
            Ask::Label {
                text: "working".into(),
                answer: label_tx,
            }
            .resets_idle_retire()
        );
        assert!(
            Ask::Resume {
                by: "user".into(),
                answer: resume_tx,
            }
            .resets_idle_retire()
        );
    }

    #[test]
    fn non_waking_helpers_read_cached_view_and_books() {
        let (agent, _rx) = agent_mailbox();
        assert!(agent.books_if_loaded().is_some());
        let (backend, dormant) =
            agent.peek_dormant_or_running(|view, dormant| (view.backend, dormant));
        assert_eq!(backend, "scripted");
        assert!(!dormant);
    }
}
