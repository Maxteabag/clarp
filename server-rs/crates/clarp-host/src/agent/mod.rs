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

// The sections of the agent's thread, each in its own file; what they offer the rest of the
// Host is still reached at `crate::agent::...`, with the visibility it has in its file.
mod asks;
mod boot_view;
mod checks;
mod handle;
mod lifecycle;
mod mailbox;
#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod mailbox_tests;
mod replies;
mod services;
mod turns;
mod unopened;
mod view;

use boot_view::*;
pub(crate) use handle::*;
use mailbox::*;
use replies::*;
pub use unopened::*;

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
