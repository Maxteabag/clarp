//! One agent's actor, without the thread it runs on.
//!
//! An [`Actor`] is everything one agent does. It owns the agent's log and is the only thing that
//! writes it. It is asked things (a message, a stop, "your turn's spool has grown"), writes what
//! happened to the log, and answers with what the world must now do: [`Action`]s. It starts no
//! process, opens no socket and waits for nothing, so the same actor runs under a thread in the
//! server and under a simulator that crashes it between any two steps.
//!
//! How a turn runs:
//!
//! 1. A message is accepted: the message and its turn are one write to the log.
//! 2. When the turn starts, the actor writes the message where a shim will read it and answers
//!    with [`Action::Launch`]. The shim makes the turn's spool, starts the tool and records what
//!    it prints.
//! 3. Whenever the spool has grown, the actor reads on from where it was, lets the backend say
//!    what the new lines mean, and writes that to the log together with the position it has
//!    reached. Meaning and position are one write, so nothing in a spool is taken twice and
//!    nothing is skipped.
//! 4. The spool's last record says how the tool went. That ends the turn, and the next waiting
//!    message starts.
//!
//! A server that restarts opens the actor again. A turn that was live is rejoined: the spool is
//! read from its beginning up to the position in the log, only to be where the old server was,
//! and from there on as usual. The tool never noticed.
//!
//! An error from an actor means its log or its files could not be read or written. The actor is
//! then in no known state: drop it and open it again. That is the same path as a restart.

use std::collections::{HashMap, HashSet};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use clarp_backend::{Backend, Interpreter, LiveReply, Signal, Steers, TurnSpec};
use clarp_kernel::agent::{AgentEvent, Command, Effect, Note, Refusal, Rest};
use clarp_kernel::artifacts::{Artifact, ArtifactBook, ArtifactRecord};
use clarp_kernel::control::Control;
use clarp_kernel::conversation::{
    Commentary, CostSoFar, Entry, Imported, LimitsSaid, Message, Note as AgentNote, Notice, Reply,
    ToolCall, ToolStatus, Total, TurnEnd,
};
use clarp_kernel::failures;
pub mod bookkeeping;
use clarp_kernel::launch_refused;
pub mod delegation;
pub mod fork;
mod goal_ledger;
mod lingering;
pub mod native_goal;
mod native_goal_reservation;
mod orphan;
mod outside;
pub mod phases;
use clarp_kernel::compaction::{self, Boundary, LastCompaction};
use clarp_kernel::goals::ledger::{self, Author, Event as LedgerEvent};
use clarp_kernel::goals::{Change as GoalChange, GoalBook, GoalRecord, GoalReplay};
use clarp_kernel::jobs::{JobBook, JobChange, JobCommand, JobRecord, JobRefusal};
use clarp_kernel::journal::{
    Batch, Incoming, JournalError, Recorder, RecorderState, Reworded, kind, trace_key,
};
use clarp_kernel::live::{self, Hub};
use clarp_kernel::media::{Asset, MediaBook};
use clarp_kernel::recovery;
use clarp_kernel::spoken::{KEPT_FOR_MS, Line as Spoken, LineState, Said, SpeechBook, lines_of};
use clarp_kernel::told::{self, Told};
use clarp_kernel::turn::{
    Activity, Admission, COMPACTION, Origin, Outcome, Parked, RunOutcome, Settled, TRANSIT_SUMMARY,
    Turn, TurnId, Wait, silent_when_failed,
};
use clarp_kernel::turn_identity::Standing;
use clarp_ports::log::{AgentLog, Item, Kinds, LogError, NewItem, Seq};
use clarp_spool::{Entry as Line, Record, ShimEvent, SpoolReader};
pub use goal_ledger::{page as read_goal_events, retire as retire_goal_ledger};
pub use phases::Phases;
use said::{Shown, Unfollowed, unfollowed, unfollowed_at_start};

pub mod conversation;
pub mod deliveries;
pub mod helper_cells;
pub mod log_compaction;
pub mod provider_jobs;
mod said;
mod steering;
pub mod takeover;
pub mod teams;
mod together;

use conversation::{Draft, Page, REVISION_STEP, Versioned, Which};
use lingering::EndsAt;

/// How many lines of a spool are read, understood and written to the log at a time.
const WINDOW: usize = 2_000;
/// Bounded page size for replaying large-payload `GOAL` records (single records can exceed
/// 100 KB), preventing multi-hundred-MB transient heap spikes across concurrent boot openers.
const GOAL_REPLAY_WINDOW: usize = 64;
/// Bounded page size for replaying `ARTIFACT` records (HTML/JSON payloads).
const ARTIFACT_REPLAY_WINDOW: usize = 64;
/// Bounded page size for replaying `PROVIDER_JOBS`, `JOB`, `MEDIA`, and `LINE` books.
const BOOK_REPLAY_WINDOW: usize = 128;
/// How many messages of a conversation are read at a time by what looks back through them.
const MESSAGES_AT_A_TIME: usize = 32;

/// What an actor is told about its agent. It does not change while the actor lives.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Profile {
    pub agent_id: String,
    /// The agent's session name: what its tools know it by.
    pub session: String,
    /// The name of the agent's conversation. A tool that can be told starts its own session
    /// under this name, so the conversation is called the same from its first message on.
    pub conversation_id: String,
    /// The agent's own directory. Its turns' spools are in `spool/` under it.
    pub dir: PathBuf,
    /// Where the shims' sockets are. A socket's path has to be short, so not under `dir`.
    pub run_dir: PathBuf,
    /// Where the agent's tool works.
    pub cwd: PathBuf,
    pub model: Option<String>,
    pub effort: Option<String>,
    /// What the agent's tool is told beside the user's words: who the agent is, and how
    /// its spoken answers sound. `None`: nothing. This is the one part of a profile that
    /// follows the agent as it is changed ([`Actor::retell`]).
    pub told: Option<Told>,
    /// How long a tool gets to end by itself when it is told to stop.
    /// What every turn's tool is told on top of what its backend sets: where the agent's own
    /// tools find the Host.
    pub tool_env: Vec<(String, String)>,
    pub stop_grace_ms: u64,
    /// Keep a turn's spool when the turn is over and in the log.
    pub keep_spools: bool,
    /// Whether a turn whose account is out waits for one (`recovery::Accounts`).
    pub accounts: recovery::Accounts,
    /// The name of this run of the Host, for those who watch a turn as it runs: a client that
    /// is told another name knows the Host started again and asks for everything anew.
    pub epoch: String,
    /// Whether the agent's turns that answer another agent are shown as such: only an agent
    /// that can leave a note for its user (`coordination::can_leave_note`), as the Host
    /// decides it; [`Actor::hide_coordination`] changes it.
    pub hides_coordination: bool,
}

impl Profile {
    pub fn spool_path(&self, turn: TurnId) -> PathBuf {
        self.spool_path_of(turn, 1)
    }

    /// The message of a turn, where its shim reads it.
    pub fn stdin_path(&self, turn: TurnId) -> PathBuf {
        self.stdin_path_of(turn, 1)
    }

    pub fn socket_path(&self, turn: TurnId) -> PathBuf {
        self.socket_path_of(turn, 1)
    }

    /// What one attempt of a turn writes: every attempt is a tool process of its own, with a
    /// shim, a spool and a socket of its own.
    pub fn spool_path_of(&self, turn: TurnId, attempt: u32) -> PathBuf {
        self.dir
            .join("spool")
            .join(format!("{}.jsonl", attempt_name(turn, attempt)))
    }

    pub fn stdin_path_of(&self, turn: TurnId, attempt: u32) -> PathBuf {
        self.dir
            .join("spool")
            .join(format!("{}.stdin", attempt_name(turn, attempt)))
    }

    pub fn socket_path_of(&self, turn: TurnId, attempt: u32) -> PathBuf {
        self.run_dir.join(format!(
            "{}-{}.sock",
            self.agent_id,
            attempt_name(turn, attempt)
        ))
    }
}

/// The name an attempt's files go by: the turn's number, and from the second attempt on the
/// attempt's too. A turn's first attempt keeps the name a turn always had.
fn attempt_name(turn: TurnId, attempt: u32) -> String {
    if attempt <= 1 {
        turn.0.to_string()
    } else {
        format!("{}.{attempt}", turn.0)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OpeningOrder {
    pub id: String,
    pub trace: String,
    pub previous_unsent: bool,
}

fn opening_message(message: &Message) -> bool {
    message.unminted
        && message.client_id().starts_with("call-open:")
        && matches!(&message.origin, Origin::Trigger { name } if name == "automation")
        && message
            .trace_id
            .as_deref()
            .is_some_and(|t| t.starts_with(clarp_kernel::calls::OPENING_TRACE))
}

/// The model and effort defaults available at the moment an attempt is built.
#[derive(Default)]
pub struct LaunchPreferences {
    pub model: Option<String>,
    pub effort: Option<String>,
}

pub type LaunchDefaults = Box<dyn Fn(&str) -> LaunchPreferences + Send + Sync>;

/// Everything a shim needs to take a turn.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ShimOrder {
    pub before_stop: Option<(&'static str, u64)>,
    /// An initiative admitted by the Host. A user can reuse a name but cannot
    /// manufacture this provenance; the gate never intercepts a foreign turn.
    pub opening: Option<Box<OpeningOrder>>,
    pub turn: TurnId,
    /// Which attempt of the turn the shim runs, from 1.
    pub attempt: u32,
    pub spool: PathBuf,
    pub socket: PathBuf,
    pub stdin_file: PathBuf,
    pub prompt_as_file: bool,
    /// The tool's standard input stays open after its first message, until its first result:
    /// the user's messages can reach the running turn (`Backend::steers`).
    pub streams_input: bool,
    pub named_session: Option<String>,
    pub model: Option<String>,
    pub effort: Option<String>,
    pub cwd: PathBuf,
    pub program: String,
    pub args: Vec<String>,
    /// Set on top of the environment the tool inherits.
    pub env: Vec<(String, String)>,
}

/// How a follow-up reaches the running turn.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Steering {
    /// A line for the tool's standard input (Claude Code).
    Stdin(String),
    /// Words for a Codex lane's running turn, under the id its reading is told by.
    Words { id: String, text: String },
}

/// What the world must do for an actor.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Action {
    /// Start a shim for this turn, and then follow it. If the shim cannot be started, say
    /// [`Actor::launch_failed`]. Starting a shim for a turn that already has one is harmless:
    /// the second finds the spool there and leaves.
    Launch(Box<ShimOrder>),
    /// Follow the shim that has this turn: say [`Actor::spool_changed`] whenever it hints that
    /// its spool has grown, and [`Actor::shim_gone`] when nothing answers at its socket any more.
    Follow {
        turn: TurnId,
        attempt: u32,
        socket: PathBuf,
    },
    /// Follow the shim of a turn that is over for the user and whose process ran on while the
    /// Host was away, as [`Action::Follow`] says, until it is gone. Nothing of the turn runs
    /// for an account any more.
    FollowExit {
        turn: TurnId,
        attempt: u32,
        socket: PathBuf,
    },
    /// Ask the shim that has this turn to end its tool.
    Stop {
        turn: TurnId,
        socket: PathBuf,
        grace_ms: u64,
    },
    /// Give this accepted follow-up to the turn's shim once.
    Steer { socket: PathBuf, input: Steering },
    /// Start a shim for a turn of the agent's conversation fork ([`fork`]), and then follow
    /// it as [`Action::Launch`] says. Its tool is the agent's own, under the fork's session.
    Fork(Box<ShimOrder>),
    /// Follow the shim of a turn of the fork that ran on while the Host was away.
    ForkFollow {
        turn: TurnId,
        attempt: u32,
        socket: PathBuf,
    },
    /// Check whether this machine reaches the provider of the agent's tool, for this turn
    /// that waits for the network after this many attempts, and say what was found, with
    /// both: [`Actor::network_checked`]. The check is the Host's, never the turn's tool's.
    CheckNetwork { turn: TurnId, attempts: u32 },
}

/// What is different after a call, for whoever tells the clients.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Changed {
    /// There is something newer in the conversation.
    pub conversation: bool,
    /// What the agent is doing changed.
    pub status: bool,
    /// What waits in the mailbox changed, or whether it is held.
    pub queue: bool,
    /// The Stop released waiting messages while the mailbox was paused.
    pub stop_released_waiting: bool,
    /// One of the agent's background jobs changed.
    pub jobs: bool,
    /// One of the agent's goals or plans changed.
    pub goals: bool,
    /// Something the agent made for its user, or asks its user, changed.
    pub artifacts: bool,
    /// The agent published a file.
    pub media: bool,
    /// A line the agent says aloud was written, or what became of one.
    pub speech: bool,
}

/// An automated note to leave behind a turn whose process ended unexpectedly without answering
/// (a restart or OOM kill, issue #863), with the cut turn's coordination mark.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CutShort {
    pub note: Message,
    pub coordination: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Outputs {
    pub actions: Vec<Action>,
    pub changed: Changed,
    /// Follow-ups whose replay echo removed them from the queue.
    pub joined_reads: Vec<JoinedRead>,
    /// The agent's tool named a new conversation in place of one it had let go of, and the
    /// Host carried the conversation over: from which name to which. What is bound to the
    /// agent's conversation with its tool (its goals) follows.
    pub carried: Vec<(String, String)>,
    /// What the agent was doing at each point where the turn that holds it moved on to
    /// something else while its tool's output was read (it began to use a tool, to answer), in
    /// order, as its status stood then. Whoever tells clients of the agent's state tells each
    /// of these before the state at the end: what an app is told of an agent's states then
    /// follows from what its tool printed, and not from how much of it one read happened to
    /// hold.
    pub passed: Vec<Status>,
    /// Lines of a spool that were not records. They were passed over; the operator should know.
    pub damaged_lines: usize,
    /// A turn cut short by a restart or external kill without answering leaves one automated
    /// note naming the turn's message and every message read into it (issue #863).
    pub cut_short: Option<CutShort>,
}

impl Outputs {
    /// Takes in what a later step decided, after what this one did: one whole to carry out
    /// and to tell of.
    pub fn absorb(&mut self, later: Outputs) {
        let Outputs {
            actions,
            changed,
            joined_reads,
            carried,
            passed,
            damaged_lines,
            cut_short,
        } = later;
        self.actions.extend(actions);
        self.changed.absorb(changed);
        self.joined_reads.extend(joined_reads);
        self.carried.extend(carried);
        self.passed.extend(passed);
        self.damaged_lines += damaged_lines;
        if cut_short.is_some() {
            self.cut_short = cut_short;
        }
    }
}

impl Changed {
    /// What changed in this step or in a later one.
    pub fn absorb(&mut self, later: Changed) {
        let Changed {
            conversation,
            status,
            queue,
            stop_released_waiting,
            jobs,
            goals,
            artifacts,
            media,
            speech,
        } = later;
        self.conversation |= conversation;
        self.status |= status;
        self.queue |= queue;
        self.stop_released_waiting |= stop_released_waiting;
        self.jobs |= jobs;
        self.goals |= goals;
        self.artifacts |= artifacts;
        self.media |= media;
        self.speech |= speech;
    }
}

/// A committed timeline entry for live delivery. Its payload comes from
/// the canonical job book at publication, as in the reference watcher.
pub struct JobEvent {
    pub id: String,
    pub at: i64,
    pub revision: u64,
}
/// The actor's log or files failed. Drop the actor and open it again.
#[derive(Debug)]
pub enum ActorError {
    Journal(JournalError),
    Io(String),
    /// Something in the log is not what the log says it is.
    Corrupt(String),
}

impl std::fmt::Display for ActorError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Journal(error) => write!(f, "{error}"),
            Self::Io(why) => write!(f, "{why}"),
            Self::Corrupt(why) => write!(f, "{why}"),
        }
    }
}

impl std::error::Error for ActorError {}

impl From<JournalError> for ActorError {
    fn from(error: JournalError) -> Self {
        Self::Journal(error)
    }
}

impl From<LogError> for ActorError {
    fn from(error: LogError) -> Self {
        Self::Journal(JournalError::Log(error))
    }
}

/// What became of a message.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Sent {
    pub message_seq: Seq,
    /// The turn it became. `None` for a message that had been sent before.
    pub turn: Option<TurnId>,
    /// It waits: behind a turn that is running, or because the mailbox is held.
    pub queued: bool,
    /// The agent already had this message. Nothing was done.
    pub duplicate: bool,
    /// Where the queue stands with this message taken.
    pub queue: QueueState,
    /// What the Host did with a send of the owner's that came while a turn ran and said what
    /// it does then (feature `send_while_busy`); the Host fills it in.
    pub while_busy: Option<clarp_kernel::while_busy::Done>,
}

/// A message of the owner's goes ahead of the agent's live turn
/// ([`Actor::owner_goes_first`]): the note to leave behind it, where one is left, and the
/// coordination mark of the turn it cuts, which the note carries: work the user did not see
/// is taken up again where the user does not see it either.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GoesFirst {
    pub note: Option<Message>,
    pub coordination: Option<String>,
}

pub use clarp_kernel::turn::MADE_WAY;

/// What became of the turn a message was sent for.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TurnFate {
    /// The agent has no message of the id.
    Unknown,
    /// The message waits in the queue: its turn has not begun.
    Waits,
    /// Its turn runs.
    Runs,
    /// Its turn is over: how it ended (`completed`, `failed` or `interrupted`), the row that
    /// closed it, and what it left: its answer, or the words it was told to have failed in
    /// (none for a turn that was stopped).
    Ended {
        status: String,
        closes: String,
        text: String,
        ended_at_ms: i64,
    },
    /// Its turn neither waits nor runs nor ended: the message was taken back before its
    /// turn began.
    Gone,
}

/// Where an agent's queue stands.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct QueueState {
    /// How many messages wait.
    pub waiting: usize,
    /// The waiting messages listed for the apps.
    pub listed: usize,
    /// The mailbox is held: what waits runs only after a resume.
    pub paused: bool,
    /// Grows with every change of the two above.
    pub revision: u64,
    /// A message of the owner's sent now would be read into the running turn, rather than
    /// wait until it is done (issue 867): as the live turn last said.
    pub steerable: bool,
}

/// How the id of the Host's row on a change of the agent's backend begins
/// ([`Notice::TRANSIT`]).
pub const TRANSIT_ROW: &str = "agent-transit-";

/// What became of a waiting message its user sent by hand.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ByHand {
    /// Its turn has begun.
    Sent,
    /// It does not wait: it ran, was taken back, or never was.
    NotWaiting,
    /// A turn of the agent runs: nothing is sent past it.
    AtWork,
}

/// What became of a waiting message its user had take over the running turn (issue 867).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TakenOver {
    /// The running turn was told to stop for it, and it runs next.
    Done,
    /// It does not wait: it ran, was taken back, never was, or is being read into the turn.
    NotWaiting,
    /// It is not the owner's own message.
    NotTheOwners,
    /// The running turn is not one a waiting message may cut.
    Uncuttable,
    /// No turn runs: there is nothing to take over.
    NoTurn,
}

/// What became of a waiting message its user had read into the running turn (issue 867).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Steered {
    /// It is given to the running turn's tool now, after the user's older waiting words.
    Done,
    /// It does not wait: it ran, was taken back, never was, or is being read in already.
    NotWaiting,
    /// It is not the owner's own message.
    NotTheOwners,
    /// The owner left it for later (`queue_if_busy`): it waits for a turn of its own.
    LeftForLater,
    /// The running turn cannot take it now: none runs, its tool takes no steered words, or
    /// not yet, or not any more. It waits on.
    NotSteerable,
}

/// How far a queue item has gone before its conversation row is written.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum QueueItemStatus {
    Queued,
    Claimed,
    Started,
}

impl QueueItemStatus {
    pub fn name(self) -> &'static str {
        match self {
            Self::Queued => "queued",
            Self::Claimed => "claimed",
            Self::Started => "started",
        }
    }
}

/// A message that waits its turn.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Waiting {
    pub turn: TurnId,
    /// The message's id in the conversation.
    pub message_id: String,
    /// The id it was sent under: what the queue names it by.
    pub client_id: String,
    /// The id an app is told it by: none for what the Host sent by itself.
    pub told_id: String,
    pub text: String,
    pub speak: bool,
    pub accepted_at_ms: i64,
    pub admission: Admission,
    pub status: QueueItemStatus,
    pub origin: Origin,
    pub sender_agent_id: Option<String>,
    /// The user's own message waits while a turn runs that cannot take it, and goes to the
    /// tool with the user's other waiting messages, as one turn, when that turn is over.
    pub read_together: bool,
}

impl Waiting {
    fn from_message(
        message: &Message,
        turn: TurnId,
        accepted_at_ms: i64,
        admission: Admission,
        status: QueueItemStatus,
    ) -> Self {
        Self {
            turn,
            client_id: message.client_id().to_string(),
            told_id: message.told_id().to_string(),
            message_id: message.id.clone(),
            text: message.text.clone(),
            speak: message.speak,
            accepted_at_ms,
            admission,
            status,
            origin: message.origin.clone(),
            sender_agent_id: message
                .sender
                .as_ref()
                .map(|sender| sender.agent_id.clone()),
            read_together: false,
        }
    }
}

/// The queue as it stood when Claude read this follow-up, even if the same batch read another.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct JoinedRead {
    pub turn: TurnId,
    /// The id of the message's row in the conversation.
    pub row: String,
    pub client_id: String,
    pub queue: QueueState,
    pub origin: Origin,
    pub sender_agent_id: Option<String>,
}

/// A row of the conversation an agent had on another Host, on its way in.
#[derive(Debug, Clone, PartialEq)]
pub struct ImportedRow {
    pub id: String,
    pub ts_ms: i64,
    /// The row as the other Host served it.
    pub row: serde_json::Value,
}

/// A tool call that runs, as much of it as is shown while it does.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LiveTool {
    /// The id of its row in the conversation.
    pub id: String,
    pub name: String,
    /// What kind of thing it does, and what it does it to: see [`clarp_kernel::tools`].
    pub category: &'static str,
    pub label: String,
    /// The same call as the event of a tool state sums it up.
    pub action: String,
    pub summary: String,
    pub file_path: String,
    pub started_at_ms: i64,
}

/// Follows the tool calls that run: one that starts joins them, one that ends leaves.
/// `calls` keeps each as it was told, for the turn that is cut off under it.
fn follow_tool(running: &mut Vec<LiveTool>, calls: &mut Vec<ToolCall>, call: &ToolCall) {
    running.retain(|tool| tool.id != call.id);
    calls.retain(|known| known.id != call.id);
    if call.status == ToolStatus::Running {
        calls.push(call.clone());
        let described = clarp_kernel::tools::describe(&call.name, &call.input);
        let summed = clarp_kernel::tools::summarize(&call.name, &call.input);
        running.push(LiveTool {
            id: call.id.clone(),
            name: call.name.clone(),
            category: described.category,
            label: described.label,
            action: summed.action,
            summary: summed.summary,
            file_path: summed.file_path,
            started_at_ms: call.started_at_ms,
        });
    }
}

/// The turn that holds the agent.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LiveStatus {
    pub turn: TurnId,
    /// The id of the message this turn answers, the id an app is told it by (none for what
    /// the Host sent by itself), and the trace it travels under.
    pub message_id: String,
    pub client_id: String,
    pub trace_id: Option<String>,
    /// Who asked for it.
    pub origin: Origin,
    /// It waited in the queue before it started, or was left for later and went through it.
    pub from_queue: bool,
    /// Its tool has not said anything yet.
    pub starting: bool,
    pub activity: Activity,
    pub started_at_ms: i64,
    /// When the turn last changed: its tool's last move, when it parked, or when its attempt
    /// began. It never goes back. A turn's `started_at_ms` is not when it last did something.
    pub moved_at_ms: i64,
    pub tool_count: u32,
    /// The tool calls that run now, the one that started last at the end.
    pub tools: Vec<LiveTool>,
    /// It was told to stop and has not gone yet.
    pub stopping: bool,
    /// It waits between two attempts: for what, since when, and on which failure.
    pub parked: Option<Parked>,
    /// Confirmed launch failures if the turn is waiting on a queued handoff retry.
    pub handoff_retry: Option<u32>,
    /// The launch of its attempt is held until an account serves it.
    pub held_for_an_account: bool,
    /// It waits for an account that serves its model, while the account now active serves
    /// other turns: the model it runs on (empty: the tool's own choice).
    pub waits_for_its_model: Option<String>,
    /// How many attempts of the turn have failed so far.
    pub failed_attempts: u32,
    /// It waits for the network, which a check found gone.
    pub waits_for_the_network: bool,
    /// It failed on its connection while the machine had a network, and is tried again at
    /// this time.
    pub network_retry_at_ms: Option<i64>,
}

/// What an agent is doing, for a snapshot.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Status {
    pub moved: Option<clarp_kernel::agent_moves::Mark>,
    pub live: Option<LiveStatus>,
    /// The last turn that held the agent and ended.
    pub last: Option<Settled>,
    pub interrupted_since_ms: Option<i64>,
    /// The turns that wait, in the order they will run.
    pub waiting: Vec<TurnId>,
    /// How many of the waiting turns have yet to put a row in the conversation.
    pub queue_depth: usize,
    /// How many waiting turns the apps list.
    pub listed_queue_depth: usize,
    pub paused: bool,
    pub queue_revision: u64,
    pub stop_generation: u64,
    pub head_revision: u64,
    /// The tool's own session, where the next turn continues.
    pub backend_session: Option<String>,
    /// What the agent says it is busy with beyond its turns. Empty: nothing.
    pub label: String,
    /// When it said so, while it says so.
    pub label_at_ms: Option<i64>,
    /// What the agent rests in since it last said so, until its next turn starts.
    pub resting: Option<Rest>,
    /// How many tokens the tool's conversation held when a turn last said so: the gauge an
    /// app shows. A turn that says nothing of it (a tool that died) leaves it as it was.
    pub context_tokens: Option<u64>,
    /// What the user's last compaction of the agent did. None until its first.
    pub last_compaction: Option<LastCompaction>,
    /// When a turn last ran to its end, and the model that answered last. A turn that
    /// failed or was stopped leaves both as they were.
    pub completed_at_ms: Option<i64>,
    pub answered_by: Option<String>,
    /// The agent came from another Host, where it had worked.
    pub arrived: bool,
    /// The note a repair left on the agent's state, while nothing about the state changed since.
    pub note: Option<Note>,
}

/// What changed in the agent's books together, to be written together: a goal,
/// artifacts as changes left them, and files the agent published.
#[derive(Debug, Clone, Copy, Default)]
pub struct Kept<'a> {
    pub author: Author<'a>,
    pub subgoal_event: Option<&'a LedgerEvent>,
    pub imported_events: Option<&'a [LedgerEvent]>,
    pub entry_source: Option<&'a str>,
    pub import_high: i64,
    pub applied_cursor: Option<(&'a str, i64)>,
    pub goal: Option<&'a GoalChange>,
    pub artifacts: &'a [Artifact],
    pub media: &'a [Asset],
}

/// Changes of the books on their way into the log: the items to append, and the records
/// they are, for the books to take once the items are written.
struct Written {
    items: Vec<NewItem>,
    goal: Option<GoalRecord>,
    artifacts: Vec<ArtifactRecord>,
    media: Vec<Asset>,
}

/// The turn that holds the agent, as the actor follows it.
fn note_output(latest: &mut Option<i64>, record: &Record) {
    if matches!(&record.entry, Line::Out(text) | Line::Err(text) if !text.is_empty())
        || matches!(&record.entry, Line::Shim(ShimEvent::Spawned { .. }))
    {
        *latest = Some(latest.map_or(record.t, |at| at.max(record.t)));
    }
}

struct LiveTurn {
    steering: steering::State,
    opening: bool,
    /// The model chosen for this attempt, including a pinned managed primary.
    launch_model: Option<String>,
    turn: TurnId,
    /// The message this turn answers, and the id its app gave it.
    message_id: String,
    client_id: String,
    trace_id: Option<String>,
    /// Who asked for it: what every row of the turn is filed under.
    origin: Origin,
    sender_agent_id: Option<String>,
    /// The last row this turn put into the conversation: the message itself until the turn
    /// says something. It is the row that is told how the turn ended.
    last_row: String,
    /// What the turn has said that the work after it decides on, and the plan it last told.
    said: Unfollowed,
    /// What the turn's replies mark for the ear is said aloud.
    speak: bool,
    /// The tool was told how to speak: at the turn's launch, or with a message read into it.
    told_speech: bool,
    /// What the tool has said of itself so far: its model, what the turn cost, and how
    /// full its conversation was at its newest answer.
    model: Option<String>,
    tokens: Option<(u64, u64)>,
    /// What the tool said its whole conversation has taken so far, where it says that and not
    /// the turn's share; and what the conversation had taken before the turn, where that is
    /// known: nothing for a conversation that begins with the turn.
    total: Option<(u64, u64)>,
    base: Option<(u64, u64)>,
    context: Option<u64>,
    /// What the tool last said of its account's windows, and when.
    limits: Option<(i64, serde_json::Value)>,
    /// The tool's newest record that it made the conversation shorter, in this turn: what the
    /// user's compaction did is said from it ([`clarp_kernel::compaction`]).
    compacted: Option<Boundary>,
    /// How full the conversation was when the turn began: the size before a compaction, where
    /// the tool's record says none.
    gauge: Option<u64>,
    /// The agent's tool.
    backend: &'static str,
    /// This attempt's tool said how it went, in a result of its own.
    concluded: bool,
    /// What the tool said its conversation has cost so far, and what it had cost before the
    /// turn, where that is known: nothing for a conversation that begins with the turn.
    per_turn_cost: Option<u64>,
    provider_usage: Vec<clarp_kernel::usage::ProviderUse>,
    cost: Option<u64>,
    cost_before: Option<u64>,
    interpreter: Box<dyn Interpreter>,
    /// How far the turn's spool has been read. Never behind the position in the log.
    offset: u64,
    /// The latest tool stdout/stderr, or the shim's confirmation that it started.
    last_output_ms: Option<i64>,
    /// The replies being written, oldest first.
    drafts: Vec<Draft>,
    /// The tool calls that run, oldest first.
    tools: Vec<LiveTool>,
    /// The same calls as they were told: what is written once more when the turn is
    /// interrupted and they never return.
    calls: Vec<ToolCall>,
    /// When each call that is a row by itself was first written. Written again (when it
    /// ends, or is cut off), it keeps that time: a row has one time, whoever reads it.
    first_written: HashMap<String, i64>,
    /// The spool has said how the tool went. Nothing more will come.
    over: bool,
    /// Which attempt of the turn this is, from 1: whose spool is read.
    attempt: u32,
    /// The attempt was stopped because the account its tool runs on was out
    /// ([`Actor::stop_for_an_account`]): however it ends short of completing, the turn
    /// waits for an account.
    for_account: bool,
    /// A signal from outside the Host reached the attempt's shim (its spool says so): the
    /// signal's name. Unless the Host was asked to stop the turn, it ends as ended from outside,
    /// whatever the tool said as it was ended (issue 829).
    outside: Option<String>,
    /// The shim recorded a Stop signal (`ShimEvent::Stopping`) for this attempt.
    stopped_by_shim: bool,
    /// The Unix signal that ended the attempt's tool process (`ShimEvent::Exited { signal }`),
    /// used to tell a forced kill after an unanswered Stop or an external kill (issue #889).
    exit_signal: Option<i32>,
    /// How many tools the attempt has begun, for what is shown of it beside a fork's turn.
    tool_count: u32,
    /// The calls of the attempt counted in `tool_count`, by id.
    counted: HashSet<String>,
    /// How many of them were first seen already done (a file change Codex tells only when it is
    /// over): no beginning of theirs was told, so the turn's count of its work missed them, and
    /// its end adds them (issue 801).
    came_done: u32,
    /// The turn is a call's (its opening, or a message spoken in a call): someone listens.
    in_call: bool,
    /// The attempt's tool said its account is out until then.
    out_until_ms: Option<i64>,
    /// The record being read is the tool's word that its answer is whole.
    answered: bool,
    /// The turn ended for the user before its process did, and how: its process lingers.
    ended_at: Option<lingering::EndsAt>,
    /// The `(persona, session)` pair this non-bare attempt carried, used to mark the
    /// backend session primed once the turn completes without compacting.
    primed_with: Option<(String, String)>,
}

impl LiveTurn {
    /// When the attempt's tool said its account has usage again, where that is a reset to
    /// wait for and to tell: not one that is over, nor one further than a week.
    fn reset_to_wait_for(&self, now_ms: i64) -> Option<i64> {
        self.out_until_ms
            .filter(|at| recovery::after_reset(Some(*at), now_ms).is_some())
    }

    fn open_rows(&self) -> conversation::OpenRows<'_> {
        conversation::OpenRows {
            drafts: &self.drafts,
            calls: &self.calls,
        }
    }

    fn facts(&self) -> Facts {
        Facts {
            trace_id: self.trace_id.clone(),
            // The model the tool said answered; where it says none, the one it was started
            // with.
            model: self.model.clone().or_else(|| self.launch_model.clone()),
            tokens: self.tokens,
            total: self.total,
            base: self.base,
            context: self.context,
            limits: self.limits.clone(),
            compacted: self.compacted,
            gauge: self.gauge,
            backend: self.backend,
            concluded: self.concluded,
            per_turn_cost: self.per_turn_cost,
            provider_usage: self.provider_usage.clone(),
            cost: self.cost,
            cost_before: self.cost_before,
            notes: 0,
            came_done: self.came_done,
            forced_stop: self.exit_signal == Some(9),
        }
    }
}

/// The accounts of the agent's tool, on a Host that runs the owner's selector itself
/// (`recovery::Accounts::Select`). Every agent of the tool shares them: what one turn's
/// failure means for the others is the pool's to say (`clarp_kernel::accounts`), and what
/// the pool wants done with this agent's turn comes back to the agent from outside
/// ([`Actor::stop_for_an_account`], [`Actor::login_changed`]).
pub trait Pooled: Send + Sync {
    fn login_changed_since_dispatch(&self, _turn: TurnId, _attempt: u32) -> bool {
        false
    }

    /// An attempt of the agent's turn failed on its account. Whether the turn waits for
    /// another account: where it does not, it ends on that failure. `plan`: the provider
    /// said that the account does not offer the turn's model. `resets_at_ms`: when the
    /// account has usage again, where the tool said so.
    fn failed(&self, turn: TurnId, plan: bool, resets_at_ms: Option<i64>, now_ms: i64) -> bool;
    /// Nothing of the agent's turn runs any more, as the pool had asked.
    fn stopped(&self, now_ms: i64);
    /// When the turn that waits shows that usage is there again, given when its tool said its
    /// account has usage again: the pool may know better, from the other seats it holds. By
    /// default the tool's word. What is shown only: how long the turn waits is the tool's.
    fn shown_reset(&self, resets_at_ms: Option<i64>, _now_ms: i64) -> Option<i64> {
        resets_at_ms
    }
}

/// How much longer than the pool lets a turn wait the turn's own wait lasts: the pool takes
/// a turn up or lets it go, and the wait's own end is only what is left when it does not.
const POOL_MARGIN_MS: i64 = 300_000;

/// What is written down as the failure of an attempt that was stopped because the account
/// its tool runs on was out for another turn.
const STOPPED_FOR_AN_ACCOUNT: &str =
    "usage limit reached: the account was out, and the turn was stopped to wait for another";

/// What this Host knows of the network for a turn that waits for it. None of it is in the log:
/// a Host that starts again checks the network anew.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct NetworkWatch {
    /// The turn, and how many attempts it had: the wait this is of.
    turn: TurnId,
    attempts: u32,
    /// A check of this wait found the network gone.
    gone: bool,
    next: NetworkStep,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum NetworkStep {
    /// The network is checked at this time.
    Check(i64),
    /// A check was asked for. Where no answer has come by this time, it is asked again.
    Asked(i64),
    /// The network is there: the turn is tried again at this time.
    Retry(i64),
}

impl NetworkStep {
    fn at(self) -> i64 {
        match self {
            Self::Check(at) | Self::Asked(at) | Self::Retry(at) => at,
        }
    }
}

pub struct Actor {
    launch_defaults: Option<LaunchDefaults>,
    teams: Option<Arc<dyn teams::Runtime>>,
    team_effect_through: Seq,
    profile: Profile,
    backend: Arc<dyn Backend>,
    recorder: Recorder,
    imported_anchors: conversation::ImportedAnchors,
    /// The walks of its newest turns' anchors, kept between reads ([`conversation::AnchorCache`]).
    anchor_cache: conversation::AnchorCache,
    live: Option<LiveTurn>,
    /// The pool of the tool's accounts, where this Host has one.
    pool: Option<Arc<dyn Pooled>>,
    /// The pool is to be told that nothing of the agent's turn runs any more, once what
    /// says so is in the log.
    stopped_for_pool: bool,
    /// A step of a spool reading ([`Actor::spool_step`]) wrote its window and stopped there,
    /// for it to be shown: what follows from that window is done by the next step, which the
    /// caller takes at once.
    step_owes: Option<Vec<Effect>>,
    /// The launch of the turn's attempt is held until an account serves it: those who watch
    /// are shown that the turn waits for one.
    held_for_an_account: bool,
    /// The turn waits for an account that serves its model, while the rest of the pool works.
    for_its_model: bool,
    /// What this Host found of the network for the turn that waits for it.
    network: Option<NetworkWatch>,
    /// The refusals of the live turn's launch so far (R121), counted as the Python Host counts
    /// them: in memory, so a Host that starts again counts from nothing, as that one does.
    refused: Option<(TurnId, launch_refused::Refusals)>,
    /// What the sender of the live turn is told when its launch, refused once too often, ends
    /// it: the next end of the turn says it.
    never_run: Option<String>,
    /// The agent's background jobs, as the log has them and as they were last heard from.
    jobs: JobBook,
    job_events: Vec<JobEvent>,
    provider_sessions: std::collections::BTreeMap<String, clarp_kernel::provider_tasks::Session>,
    /// The agent's goals and plans, as the log has them.
    goals: GoalBook,
    delegation: Option<delegation::Binding>,
    listener_heartbeat: Option<i64>,
    /// What the agent made for its user and what it asks its user, as the log has it.
    artifacts: ArtifactBook,
    /// The files the agent published, as the log has them.
    media: MediaBook,
    /// The lines the agent says aloud, as the log has them.
    speech: SpeechBook,
    /// The user sends whose delivery is shown: those that can still change, and those that
    /// changed since the Host started.
    deliveries: deliveries::Deliveries,
    /// How often something that is shown but not stored has changed since the last write to
    /// the log. It makes the revisions between two log items.
    unstored_changes: u64,
    /// The newest revision given to something that is shown and not stored.
    shown_revision: u64,
    /// What the turns before left for the agent's row: how full the tool's conversation was
    /// when a turn last said so, when a turn last ran to its end, and which model answered
    /// last ([`Status`]).
    remembered: Remembered,
    /// What those who watch the agent are shown of its turn while it runs: items that
    /// appear, grow and settle (`docs/live-items.md`). Nothing of it is kept; after a restart
    /// it is built again from the turn's own records.
    shown: Hub,
    /// The turn that is shown as running, and the name it is shown under: its trace.
    shown_turn: Option<(TurnId, String)>,
    /// The events of it that nobody has taken yet.
    shown_events: Vec<serde_json::Value>,
    /// Whether a message of the owner's sent now would be read into the running turn, as the
    /// live turn was last told ([`Actor::tell_steerable`]).
    steerable: bool,
    /// How many notes for the user the newest turn that left one has left: its number and the
    /// count, kept as they are written, for its end ([`TurnEnd::note_count`]).
    turn_notes: (u64, u32),
    /// The agent's conversation fork, where it has one ([`fork`]).
    fork: fork::Lane,
    /// The process of the turn that ended before it, while it runs: no turn is launched until
    /// it is gone.
    lingering: Option<lingering::Lingering>,
    /// What standing boilerplate the current backend session has already been told.
    primed: Option<PrimedSession>,
}

/// What standing boilerplate the current backend session has already received.
///
/// The Host emits static Clarp `guidance` and the `whose` identity line on turn 1 of a
/// backend session (and after reset, compaction, adopt/restore, or backend switch) rather
/// than repeating them on every turn. When `persona` or `session` changes in the same
/// backend session, `whose` is re-emitted once.
#[derive(Debug, Clone, PartialEq, Eq)]
struct PrimedSession {
    backend_session: String,
    persona: String,
    session: String,
}

/// Which message a trace is of: its id, sender and origin.
fn trace_owner_of(message: &Message) -> TraceOwner {
    TraceOwner {
        id: message.id.clone(),
        sender: message
            .sender
            .as_ref()
            .map(|sender| sender.agent_id.clone())
            .unwrap_or_default(),
        origin: message.origin.name().to_string(),
    }
}

/// How many notes a turn has left, as `turn_notes` keeps them.
fn notes_of(kept: (u64, u32), turn: TurnId) -> u32 {
    if kept.0 == turn.0 { kept.1 } else { 0 }
}

/// How a send stands, as the Host decided at the send: whether it is another agent addressing
/// this one, and whether its caller named its trace.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Marks {
    /// Another agent's message: its id, empty for an agent of a peer Host. `None`: the user's.
    pub coordination: Option<String>,
    /// The caller named the trace (else the Host minted it): a trace another message of this
    /// agent has is refused.
    pub trace_named: bool,
    /// The verified decision answer or front-desk relay carries the user's word.
    pub user_word: bool,
    /// The user asked for the running turn to finish before this message is read.
    pub wait_for_turn: bool,
}

/// A send refused: the trace it names belongs to another message of the agent.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TraceTaken;

/// The words a send is refused with whose trace another message has (409), as the Python Host
/// says them.
pub const TRACE_TAKEN: &str = "trace_id already belongs to another message; send without \
                               trace_id (the Host names one) or with a new one";

/// Which message a trace belongs to, as [`kind::TRACE`] keeps it.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
struct TraceOwner {
    id: String,
    #[serde(default)]
    sender: String,
    origin: String,
}

/// What became of a note.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Noted {
    /// Written now, as the row with this id, in the turn's trace.
    Written { id: String, trace_id: String },
    /// The agent had it already, with the same words: nothing is written or told again.
    Again { id: String, trace_id: String },
    /// The agent has a note under this id with other words.
    OtherWords,
    /// The turn does not run (any more).
    NotRunning,
}

/// What a turn that waits for an account says of itself to those who watch.
const ACCOUNT_WAIT: &str = "Waiting for an account with available usage";

/// The name a turn is shown under: the trace its message was sent under, or one made of the
/// message's own name where it has none.
fn shown_name(trace_id: Option<&str>, message_id: &str) -> String {
    match trace_id {
        Some(trace) if !trace.is_empty() => trace.to_string(),
        _ => format!("turn-{}", turn_name(message_id)),
    }
}

/// What an agent's row goes on showing whatever became of the turns after.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
struct Remembered {
    context_tokens: Option<u64>,
    completed_at_ms: Option<i64>,
    answered_by: Option<String>,
}

impl Remembered {
    /// Takes what a turn's end says, where it says something. How full the conversation
    /// is: what the tool said of that at its last answer. A tool that says no such thing
    /// has no gauge, as on the Python Host: Codex keeps its conversation within bounds by
    /// itself, and what its turn took in says nothing of how full it is.
    fn take(&mut self, end: &TurnEnd) {
        if let Some(tokens) = end.context_tokens {
            self.context_tokens = Some(tokens);
        }
        if end.status == "completed" {
            self.completed_at_ms = Some(end.ended_at_ms);
            if let Some(model) = &end.model {
                self.answered_by = Some(model.clone());
            }
        }
    }

    /// Whether an older turn's end could still add something.
    fn is_whole(&self) -> bool {
        self.context_tokens.is_some()
            && self.completed_at_ms.is_some()
            && self.answered_by.is_some()
    }
}

/// How many turns back the log is asked what the agent's row keeps, when the agent is
/// opened. What no turn has said for so many turns in a row, the next turn says.
const CONTEXT_LOOKBACK: usize = 20;

/// Replayed journal and book state captured during [`Actor::glance_with_snapshot`] so
/// [`Actor::open_from_snapshot`] can skip a second full replay when the log tail has not moved.
#[derive(Clone)]
pub struct BooksSnapshot {
    recorder: RecorderState,
    jobs: JobBook,
    provider_sessions: std::collections::BTreeMap<String, clarp_kernel::provider_tasks::Session>,
    goals: GoalBook,
    older_imports: std::collections::BTreeMap<String, i64>,
    artifacts: ArtifactBook,
    media: MediaBook,
    speech: SpeechBook,
    delegation: Option<delegation::Binding>,
    primed: Option<PrimedSession>,
}

impl BooksSnapshot {
    /// The log tail position this snapshot was built from.
    pub fn last_seq(&self) -> Seq {
        self.recorder.last_seq()
    }

    /// The captured goal book state for off-lock compaction during dormant retirement.
    pub fn goals(&self) -> &GoalBook {
        &self.goals
    }
}

/// Lightweight conversation metadata persisted alongside an idle agent's boot view so
/// read-only `/log` requests can read committed SQLite rows directly without waking the
/// agent's OS thread or replaying its journal and books.
#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct DormantLogMeta {
    pub floor: Seq,
    pub has_fork: bool,
    pub helper_chat_marked: bool,
    pub turn_sessions: std::collections::BTreeMap<u64, Option<String>>,
}

impl DormantLogMeta {
    pub fn turn_session(&self, turn: u64) -> Option<&str> {
        self.turn_sessions
            .range(..=turn)
            .next_back()
            .and_then(|(_, session)| session.as_deref())
    }
}

fn dormant_with_sessions(
    log: &dyn AgentLog,
    meta: &DormantLogMeta,
    mut page: Page,
) -> Result<Page, ActorError> {
    let mut forked: HashMap<u64, Option<String>> = HashMap::new();
    for row in &mut page.entries {
        if let Entry::Reply(reply) = &row.entry
            && let Some(session) = &reply.backend_session
        {
            row.session = Some(session.clone());
            continue;
        }
        let Some(turn) = row.turn_number else {
            continue;
        };
        if let std::collections::hash_map::Entry::Vacant(slot) = forked.entry(turn) {
            let session = if meta.has_fork {
                log.find(&fork::turn_key(turn))?
            } else {
                None
            };
            let session =
                session.and_then(|item| serde_json::from_slice::<String>(&item.body).ok());
            slot.insert(session);
        }
        row.session = match &forked[&turn] {
            Some(session) => Some(session.clone()),
            None => meta.turn_session(turn).map(str::to_owned),
        };
    }
    Ok(page)
}

/// Reads the newest `limit` conversation items directly from a committed read-only log of a
/// dormant idle agent without instantiating an [`Actor`] or replaying books.
pub fn dormant_tail(
    log: &dyn AgentLog,
    meta: &DormantLogMeta,
    head_revision: u64,
    limit: usize,
    which: Which,
) -> Result<Page, ActorError> {
    let imported = conversation::ImportedAnchors::default();
    let anchors = conversation::AnchorCache::default();
    let span = conversation::Span {
        floor: meta.floor,
        head_revision,
        imported_anchors: Some(&imported),
        anchor_cache: Some(&anchors),
    };
    let page = conversation::tail(log, &[], span, limit, which)?;
    dormant_with_sessions(log, meta, page)
}

/// Reads up to `limit` conversation items newer than `revision` directly from a committed
/// read-only log of a dormant idle agent without waking the actor.
pub fn dormant_after(
    log: &dyn AgentLog,
    meta: &DormantLogMeta,
    head_revision: u64,
    revision: u64,
    limit: usize,
    which: Which,
) -> Result<Page, ActorError> {
    let imported = conversation::ImportedAnchors::default();
    let anchors = conversation::AnchorCache::default();
    let span = conversation::Span {
        floor: meta.floor,
        head_revision,
        imported_anchors: Some(&imported),
        anchor_cache: Some(&anchors),
    };
    let page = conversation::after(log, revision, &[], span, limit, which)?;
    dormant_with_sessions(log, meta, page)
}

/// Reads up to `limit` conversation items older than `id` directly from a committed read-only
/// log of a dormant idle agent without waking the actor.
pub fn dormant_before(
    log: &dyn AgentLog,
    meta: &DormantLogMeta,
    head_revision: u64,
    id: &str,
    limit: usize,
    which: Which,
) -> Result<Option<Page>, ActorError> {
    let Some(item) = log.find(id)? else {
        return Ok(None);
    };
    let imported = conversation::ImportedAnchors::default();
    let anchors = conversation::AnchorCache::default();
    let span = conversation::Span {
        floor: meta.floor,
        head_revision,
        imported_anchors: Some(&imported),
        anchor_cache: Some(&anchors),
    };
    let page = conversation::older(log, item.seq, &[], span, limit, which)?;
    dormant_with_sessions(log, meta, page).map(Some)
}

/// Computes `GET /log` delivery fields for a dormant idle agent with no live or queued turns
/// (whose delivery table is empty at the agent's `stop_generation`) without waking the actor.
pub fn dormant_delivery(
    agent_id: &str,
    stop_generation: u64,
    turns: &mut [serde_json::Value],
    query: &clarp_kernel::delivery::Query,
    scope: &clarp_kernel::delivery::Scope,
) -> serde_json::Map<String, serde_json::Value> {
    let empty = deliveries::Deliveries::default();
    let feed = empty.feed(agent_id, stop_generation);
    clarp_kernel::delivery::answer(&feed, scope, turns, query, |_| None)
}

/// Cursor over one log kind's ascending `seq` stream for indexed multi-kind book replay.
struct BookKindCursor {
    kind: u16,
    after: Seq,
    page: std::vec::IntoIter<Item>,
    head: Option<Item>,
    done: bool,
}

impl BookKindCursor {
    fn open(log: &dyn AgentLog, kind: u16) -> Result<Self, ActorError> {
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

    fn advance(&mut self, log: &dyn AgentLog) -> Result<(), ActorError> {
        if let Some(item) = self.page.next() {
            self.head = Some(item);
            return Ok(());
        }
        if self.done {
            self.head = None;
            return Ok(());
        }
        let fetched = log.read_after(self.after, Kinds::only(self.kind), BOOK_REPLAY_WINDOW)?;
        if let Some(last) = fetched.last() {
            self.after = last.seq;
            self.done = fetched.len() < BOOK_REPLAY_WINDOW;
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

    fn take(&mut self, log: &dyn AgentLog) -> Result<Option<Item>, ActorError> {
        let item = self.head.take();
        if item.is_some() {
            self.advance(log)?;
        }
        Ok(item)
    }
}

/// Hands over every record of one kind that the log has, oldest first. Items of the same
/// range that a newer build wrote in a kind of its own are passed over.
fn records<R: serde::de::DeserializeOwned>(
    log: &dyn AgentLog,
    kinds: Kinds,
    kind: u16,
    mut take: impl FnMut(R),
) -> Result<(), ActorError> {
    let mut after = 0;
    loop {
        let page = log.read_after(after, kinds, BOOK_REPLAY_WINDOW)?;
        let Some(last) = page.last() else {
            return Ok(());
        };
        let done = page.len() < BOOK_REPLAY_WINDOW;
        after = last.seq;
        for item in page.iter().filter(|item| item.kind == kind) {
            let record = serde_json::from_slice(&item.body).map_err(|error| {
                ActorError::Corrupt(format!(
                    "log item {} is not the record its kind {kind} says: {error}",
                    item.seq
                ))
            })?;
            take(record);
        }
        if done {
            return Ok(());
        }
    }
}

/// A record of one of the agent's books, as an item of its log.
fn record_item<R: serde::Serialize>(
    kind: u16,
    key: String,
    record: &R,
    now_ms: i64,
) -> Result<NewItem, ActorError> {
    let body = serde_json::to_vec(record).map_err(|error| {
        ActorError::Corrupt(format!(
            "a record of kind {kind} could not be written: {error}"
        ))
    })?;
    Ok(NewItem::new(kind, now_ms, body).keyed(key))
}

/// The process can write while it is being retired. Keep the shim's lifecycle records
/// so its exit settles the turn, along with output recorded before the Stop. A lane's
/// confirmed reading is the one other record that still counts ([`steering::State::confirmed_read`]).
fn after_stop(record: &Record, stopped_at: Option<i64>) -> bool {
    !matches!(record.entry, Line::Shim(_)) && stopped_at.is_some_and(|at| record.t >= at)
}

fn io_error(what: &Path, error: std::io::Error) -> ActorError {
    ActorError::Io(format!("{}: {error}", what.display()))
}

/// Writes a file so that it is there whole or not at all.
/// Used for ephemeral turn stdin files whose prompt is already durably committed in `log.db`,
/// so atomic rename publishes the complete file without an extra synchronous disk fsync per send.
fn write_whole(path: &Path, bytes: &[u8]) -> Result<(), ActorError> {
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir).map_err(|error| io_error(dir, error))?;
    }
    let partial = path.with_extension("partial");
    let mut file = std::fs::File::create(&partial).map_err(|error| io_error(&partial, error))?;
    file.write_all(bytes)
        .map_err(|error| io_error(&partial, error))?;
    drop(file);
    std::fs::rename(&partial, path).map_err(|error| io_error(path, error))
}

/// What the Host says in a conversation when a turn did not finish, so that whoever reads it
/// knows why there is no answer. A turn that was stopped on purpose needs no telling.
fn ending_notice(
    turn: TurnId,
    name: &str,
    code: &str,
    reason: &str,
    trace_id: Option<String>,
) -> Entry {
    Entry::Notice(Notice {
        id: format!("n-{name}-{code}"),
        turn: Some(turn.0),
        code: code.to_string(),
        text: clarp_kernel::conversation::interrupted_sentence(reason),
        trace_id,
        kind: None,
    })
}

/// What a turn that failed leaves in the conversation.
struct Failure<'a> {
    turn: TurnId,
    /// The message the turn answered: the row goes under it, and is named after it.
    message_id: &'a str,
    origin: &'a Origin,
    /// What kind of failure it was (`failures`), and the tool's words for it.
    kind: &'a str,
    reason: &'a str,
    model: &'a str,
    trace_id: Option<String>,
    /// When the account has usage again, where the tool said so: the row says when.
    resets: Option<failures::Resets>,
}

/// The row that says, under the message that caused it, why its turn failed: the sentence for
/// that kind of failure, and below it the provider's own words (`failures::told`). `None` for a
/// turn nobody was waiting for, and for one that was ended on purpose: the agent's state says
/// it, the conversation does not.
///
/// Whether the row closes the turn is the Python Host's rule, as both recordings of run
/// 43741530173 show it: a turn that put something into the conversation is closed by this
/// row, below what it said; a turn that said nothing is closed by its message, and this row
/// stands below the turn's end ([`closed_by_marker`]).
/// What a refused launch is called, as one refusal is told from another (R121): the launcher
/// could not start the shim, or the shim could not start the tool. Neither gave the tool
/// anything.
const NO_SHIM: &str = "LaunchFailed";
const NO_TOOL: &str = "SpawnFailed";

/// What follows a launch of the live turn that was refused before its tool was given anything.
enum AfterRefusal {
    /// The turn waits, and is tried again then.
    Wait { until_ms: i64 },
    /// The turn ends failed, and its sender is told so in these words.
    End { notice: String },
}

/// The Python Host's rule for a launch it refused before anything was sent (R121,
/// `recovery_backoff`): a send's own try (the first attempt of a turn that started when it was
/// sent) is tried again a second later; every refusal from there on is counted, and the turn
/// waits as [`launch_refused::Refusals`] says, or ends at the eighth of one refusal. `refused`
/// is the live turn's count, begun anew for another turn. R193 counts queued handoff failures
/// from the journal, including the one about to be recorded.
fn after_refusal(
    refused: &mut Option<(TurnId, launch_refused::Refusals)>,
    agent: &clarp_kernel::agent::Agent,
    turn: TurnId,
    kind: &str,
    reason: &str,
    now_ms: i64,
) -> AfterRefusal {
    if let Some(failures) = agent.handoff_launch_failures() {
        let failures = failures.saturating_add(1);
        return match launch_refused::after_handoff_failure(failures) {
            launch_refused::Next::Wait { ms } => AfterRefusal::Wait {
                until_ms: now_ms.saturating_add(ms),
            },
            launch_refused::Next::End => AfterRefusal::End {
                notice: handoff_notice(failures, reason, kind),
            },
        };
    }
    let own = matches!(agent.live(), Some(Turn::Starting(start))
        if start.id == turn && start.attempt == 1 && start.started_at_ms == start.accepted_at_ms);
    if own || refused.as_ref().is_none_or(|(counted, _)| *counted != turn) {
        *refused = Some((turn, launch_refused::Refusals::default()));
    }
    if own {
        return AfterRefusal::Wait {
            until_ms: now_ms.saturating_add(launch_refused::FIRST_WAIT_MS),
        };
    }
    let refusals = &mut refused
        .get_or_insert_with(|| (turn, launch_refused::Refusals::default()))
        .1;
    match refusals.failed(kind, reason) {
        launch_refused::Next::Wait { ms } => AfterRefusal::Wait {
            until_ms: now_ms.saturating_add(ms),
        },
        launch_refused::Next::End => AfterRefusal::End {
            notice: launch_refused::notice(refusals.failures, &refusals.error),
        },
    }
}

fn handoff_notice(failures: u32, reason: &str, fallback: &str) -> String {
    let reason = if reason.is_empty() { fallback } else { reason };
    let brief = reason.chars().take(200).collect::<String>();
    launch_refused::notice(failures, &brief)
}

/// The row that tells the sender a message was never run (R121): where the turn's failure is
/// told, in the Python Host's words.
fn never_run(turn: TurnId, message_id: &str, text: String, trace_id: Option<String>) -> Entry {
    Entry::Notice(Notice {
        id: format!("marker-{message_id}"),
        turn: Some(turn.0),
        code: Notice::TURN_FAILED.to_string(),
        text,
        trace_id,
        kind: None,
    })
}

fn failure_marker(failed: Failure<'_>) -> Option<Entry> {
    if failed.kind == failures::INTERRUPTED || silent_when_failed(failed.origin.name()) {
        return None;
    }
    let told = failures::told(
        failed.kind,
        failed.reason,
        failed.model,
        failures::Known {
            resets: failed.resets,
            ..failures::Known::default()
        },
    );
    Some(Entry::Notice(Notice {
        id: format!("marker-{}", failed.message_id),
        turn: Some(failed.turn.0),
        code: Notice::TURN_FAILED.to_string(),
        text: told.row,
        trace_id: failed.trace_id,
        kind: (!failed.kind.is_empty()).then(|| failed.kind.to_owned()),
    }))
}

/// When the account a turn waits on has usage again, and when its wait began: what the time
/// is told against.
fn resets_of(parked: &Parked) -> Option<failures::Resets> {
    parked.wait.resets_at_ms().map(|at_ms| failures::Resets {
        at_ms,
        said_at_ms: parked.since_ms,
    })
}

/// Whether the row that says why a turn failed closes the turn: it does when the turn put
/// something into the conversation before it failed, and `last_row` is no longer its message.
fn closed_by_marker(last_row: &str, message_id: &str) -> bool {
    last_row != message_id
}

/// The name of one attempt of a turn: the turn's own for its first, and from the second on
/// the attempt's number with it, so that what two attempts write is never under one name.
fn attempt_of(name: &str, attempt: u32) -> String {
    if attempt <= 1 {
        name.to_string()
    } else {
        format!("{name}.{attempt}")
    }
}

/// A name for a turn that no other turn has, on this Host or on one the agent may move to: the
/// id of the message it answers, without the mark that says it is a message. A turn's number
/// is not such a name, because an agent that moves starts counting again.
fn turn_name(message_id: &str) -> &str {
    message_id.strip_prefix("u-").unwrap_or(message_id)
}

/// The log item for a piece of a conversation.
fn written(piece: &Entry, ts_ms: i64) -> Result<NewItem, ActorError> {
    piece.to_item(ts_ms).map_err(|error| {
        ActorError::Corrupt(format!("a piece of a turn could not be written: {error}"))
    })
}

/// What is known of a turn besides how it went: told with its end.
#[derive(Debug, Clone, Default)]
struct Facts {
    trace_id: Option<String>,
    model: Option<String>,
    tokens: Option<(u64, u64)>,
    total: Option<(u64, u64)>,
    base: Option<(u64, u64)>,
    context: Option<u64>,
    limits: Option<(i64, serde_json::Value)>,
    compacted: Option<Boundary>,
    gauge: Option<u64>,
    backend: &'static str,
    concluded: bool,
    per_turn_cost: Option<u64>,
    provider_usage: Vec<clarp_kernel::usage::ProviderUse>,
    cost: Option<u64>,
    cost_before: Option<u64>,
    /// How many notes the turn left for its user.
    notes: u32,
    /// How many of its calls came already done, and are counted only here ([`LiveTurn`]).
    came_done: u32,
    /// The tool process had to be killed with SIGKILL after an unanswered Stop (issue #889).
    forced_stop: bool,
}

/// What the user's compaction whose turn ended in this batch did, in the same write: from the
/// tool's record of it in that turn, else from how the turn ended. Nothing for any other turn.
fn compaction_said(batch: &mut Batch<'_>, turn: TurnId, facts: &Facts) {
    let Some(owed) = batch
        .agent()
        .compaction_owed()
        .filter(|owed| owed.id == turn)
        .cloned()
    else {
        return;
    };
    let model = facts.model.as_deref().unwrap_or_default();
    let said = LastCompaction {
        decided: compaction::decide(
            &owed.outcome,
            facts.compacted,
            facts.gauge,
            model,
            facts.concluded,
        ),
        backend: facts.backend.to_string(),
        at: owed.ended_at_ms,
    };
    let command = Command::RecordCompaction { turn, said };
    // Owed by this very batch: the agent takes it.
    let _ = batch.command(command, owed.ended_at_ms);
}

/// Uniform Unix signal name for turns ended by a signal from outside (issue #889).
fn signal_name(signal: i32) -> String {
    match signal {
        2 => "SIGINT".to_owned(),
        6 => "SIGABRT".to_owned(),
        9 => "SIGKILL".to_owned(),
        11 => "SIGSEGV".to_owned(),
        15 => "SIGTERM".to_owned(),
        other => format!("signal {other}"),
    }
}

/// How the turn that has just ended in this batch ended, for the row that closed it. What the
/// user's compaction did, when the turn was one, is written with it.
fn closing(batch: &mut Batch<'_>, turn: TurnId, closes: &str, facts: Facts) -> Option<Entry> {
    compaction_said(batch, turn, &facts);
    let ended = batch.agent().last().filter(|last| last.id == turn)?;
    let mut end = TurnEnd::of(ended, closes)?;
    // A failure is told with the model the turn ran on, which the settled turn does not hold.
    if matches!(ended.outcome, clarp_kernel::turn::Outcome::Failed { .. }) {
        let model = facts.model.as_deref().unwrap_or_default();
        end.reason = clarp_kernel::conversation::end_reason(&ended.outcome, model);
    }
    // A Stop that the tool did not answer in time and had to be force-ended says so the same
    // way on every backend (issue #889).
    if matches!(ended.outcome, clarp_kernel::turn::Outcome::Stopped { .. })
        && facts.forced_stop
        && let Some(reason) = end.reason.as_deref()
    {
        end.reason = Some(if let Some(prefix) = reason.strip_suffix('.') {
            format!("{prefix} (it did not answer, so it was ended).")
        } else {
            format!("{reason} (it did not answer, so it was ended).")
        });
    }
    end.note_count = facts.notes;
    // Every call the turn made is counted, as those who watched it were shown them: one that
    // came already done was never told as the turn's activity (issue 801).
    end.tool_count = end.tool_count.saturating_add(facts.came_done);
    end.trace_id = facts.trace_id;
    end.model = facts.model;
    end.tokens_in = facts.tokens.map(|(tokens_in, _)| tokens_in);
    end.tokens_out = facts.tokens.map(|(_, tokens_out)| tokens_out);
    // A tool that told its conversation's running total: the turn's share is what the total
    // grew by. Where what it stood at before is not known, the share is not either, and the
    // total is kept for the turn after.
    if let Some((tokens_in, tokens_out)) = facts.total {
        let share = clarp_kernel::usage::share(facts.base, (tokens_in, tokens_out));
        end.tokens_in = share.map(|(took_in, _)| took_in);
        end.tokens_out = share.map(|(_, took_out)| took_out);
        end.total = batch.agent().backend_session().map(|session| Total {
            session: session.to_string(),
            tokens_in,
            tokens_out,
        });
    }
    end.context_tokens = facts.context;
    end.limits = facts.limits.map(|(at_ms, said)| LimitsSaid { at_ms, said });
    // What the tool tells of cost is what its whole conversation has cost so far: the turn's
    // share is what that grew by. Where what it stood at before is not known (a session that
    // was taken up, or one from before totals were kept), or the total fell, the share is not
    // known either, and the total is kept for the turn after.
    end.cost_micros = facts.per_turn_cost;
    end.provider_usage = facts.provider_usage;
    if let Some(so_far) = facts.cost {
        end.cost_micros = clarp_kernel::usage::rise(facts.cost_before, so_far);
        end.cost_so_far = batch.agent().backend_session().map(|session| CostSoFar {
            session: session.to_string(),
            micros: so_far,
        });
    }
    Some(Entry::TurnEnd(end))
}

/// Writes that tool work followed these replies: what they said was said along the way.
fn follow(
    batch: &mut Batch<'_>,
    said: Vec<String>,
    turn: TurnId,
    ts_ms: i64,
) -> Result<(), ActorError> {
    for reply in said {
        let part = Entry::Commentary(Commentary::of(&reply, turn.0));
        batch.item(written(&part, ts_ms)?);
    }
    Ok(())
}

/// A turn that was interrupted cut its tools off: a use that had not returned never will.
/// Each is written once more, as interrupted, so that the row it is shown on says so and
/// whoever follows the conversation is given that row again. A turn that ended any other
/// way leaves its tools' uses as they are.
fn cut_off(
    batch: &mut Batch<'_>,
    calls: &mut Vec<ToolCall>,
    first_written: &HashMap<String, i64>,
    end: &Entry,
    ts_ms: i64,
) -> Result<(), ActorError> {
    if !matches!(end, Entry::TurnEnd(end) if end.status == "interrupted") {
        return Ok(());
    }
    for mut call in calls.drain(..) {
        call.status = ToolStatus::Interrupted;
        call.ended_at_ms = Some(ts_ms);
        // A call that is a row by itself keeps the time of its first writing.
        let at = match call.reply {
            None => first_written.get(&call.id).copied().unwrap_or(ts_ms),
            Some(_) => ts_ms,
        };
        batch.item(written(&Entry::Tool(call), at)?);
    }
    Ok(())
}

/// What the conversation keeps of what an agent said in a turn that began this way. An
/// answer to a heartbeat that says no more than that nothing is to be done is kept as one
/// line that says so, and so is that word alone in any other turn
/// ([`clarp_kernel::heartbeat::kept`]).
/// The words a reply keeps, and whether it is a leader's tick that found nothing to do: such a
/// tick says so in words of the Host's.
fn kept_words(text: String, origin: &Origin) -> (String, bool) {
    let (text, idle) = if origin.name() == clarp_kernel::teams::runtime::LEADER_TICK {
        match clarp_kernel::teams::runtime::leader_reply(&text) {
            Some(text) => (text, false),
            None => (clarp_kernel::teams::runtime::NOTHING_TO_DO.into(), true),
        }
    } else {
        (text, false)
    };
    (kept(text, origin), idle)
}

fn kept(text: String, origin: &Origin) -> String {
    if !text.contains(clarp_kernel::heartbeat::OK) {
        return text;
    }
    clarp_kernel::heartbeat::kept(&text, origin.name() == "heartbeat").0
}

fn show(drafts: &mut Vec<Draft>, turn: TurnId, origin: &Origin, live: LiveReply, ts_ms: i64) {
    let text = kept(live.text, origin);
    // An answer that is no answer is not shown while it is written.
    if text.is_empty()
        || text == clarp_kernel::heartbeat::NOTHING_TO_DO
        || (origin.name() == clarp_kernel::teams::runtime::LEADER_TICK
            && clarp_kernel::teams::runtime::leader_reply(&text).is_none())
    {
        drafts.retain(|draft| draft.id != live.id);
        return;
    }
    match drafts.iter_mut().find(|draft| draft.id == live.id) {
        Some(draft) => draft.text = text,
        None => drafts.push(Draft {
            id: live.id,
            turn: turn.0,
            text,
            revision: 0,
            ts_ms,
            origin: origin.clone(),
        }),
    }
}

impl Actor {
    /// Opens an agent from its log. A turn that was live is rejoined, or started if no shim ever
    /// took it; the actions say which.
    pub fn open(
        profile: Profile,
        backend: Arc<dyn Backend>,
        log: Box<dyn AgentLog>,
        now_ms: i64,
    ) -> Result<(Self, Outputs), ActorError> {
        Self::open_with_teams(profile, backend, log, now_ms, None, None, false)
    }

    pub fn open_with_teams(
        profile: Profile,
        backend: Arc<dyn Backend>,
        log: Box<dyn AgentLog>,
        now_ms: i64,
        teams: Option<Arc<dyn teams::Runtime>>,
        launch_defaults: Option<LaunchDefaults>,
        transit_held: bool,
    ) -> Result<(Self, Outputs), ActorError> {
        let (actor, older_imports) = Self::read_books(
            profile,
            backend,
            log,
            now_ms,
            teams,
            launch_defaults,
            &mut Phases::off(),
        )?;
        actor.finish_open(older_imports, now_ms, transit_held)
    }

    /// Opens an agent reusing a [`BooksSnapshot`] captured by [`Actor::glance_with_snapshot`]
    /// when the caller has verified that `log.last_seq()` still equals `snapshot.last_seq()`.
    #[allow(clippy::too_many_arguments)]
    pub fn open_from_snapshot(
        mut snapshot: BooksSnapshot,
        profile: Profile,
        backend: Arc<dyn Backend>,
        log: Box<dyn AgentLog>,
        now_ms: i64,
        teams: Option<Arc<dyn teams::Runtime>>,
        launch_defaults: Option<LaunchDefaults>,
        transit_held: bool,
    ) -> Result<(Self, Outputs), ActorError> {
        snapshot.jobs.heard_at(now_ms);
        snapshot.speech.forget_before(now_ms - KEPT_FOR_MS);
        let recorder = Recorder::from_state(log, snapshot.recorder);
        let mut actor = Self::from_books(
            profile,
            backend,
            recorder,
            teams,
            launch_defaults,
            snapshot.jobs,
            snapshot.provider_sessions,
            snapshot.goals,
            snapshot.artifacts,
            snapshot.media,
            snapshot.speech,
            snapshot.delegation,
        );
        actor.primed = snapshot.primed;
        actor.finish_open(snapshot.older_imports, now_ms, transit_held)
    }

    /// Snapshots the actor's live journal and book state so a retiring idle worker can wake
    /// via [`Actor::open_from_snapshot`] without replaying its log when `last_seq()` matches.
    pub fn snapshot_books(&self) -> BooksSnapshot {
        BooksSnapshot {
            recorder: self.recorder.snapshot_state(),
            jobs: self.jobs.clone(),
            provider_sessions: self.provider_sessions.clone(),
            goals: self.goals.clone(),
            older_imports: std::collections::BTreeMap::new(),
            artifacts: self.artifacts.clone(),
            media: self.media.clone(),
            speech: self.speech.clone(),
            delegation: self.delegation.clone(),
            primed: self.primed.clone(),
        }
    }

    /// Captures the minimal read-only metadata needed to serve `/log` directly from a committed
    /// SQLite snapshot while this agent is parked in dormant state.
    pub fn dormant_log_meta(&self) -> DormantLogMeta {
        DormantLogMeta {
            floor: self.recorder.floor(),
            has_fork: self.fork.has_record(),
            helper_chat_marked: self.helper_chat_marked(),
            turn_sessions: self.recorder.turn_session_runs().clone(),
        }
    }

    /// Reclaims any deferred read-only file descriptors held in SQLite's pending-close queue
    /// after an overlapping glance connection closed.
    pub fn reclaim_pending_fds(&mut self) -> Result<(), ActorError> {
        self.recorder.log_mut().reclaim_pending_fds()?;
        Ok(())
    }

    /// Removes obsolete historical `SPOOL_CURSOR` rows and superseded empty-records
    /// `PROVIDER_JOBS` cursor checkpoints when no turn is live, preserving the newest 8 spool
    /// cursors, every provider job row with records, the newest provider cursor per native
    /// session, and leaving `last_seq()` unchanged. Bounded per call so even a large backlog
    /// drains smoothly across idle retirements without stalling I/O.
    pub fn prune_obsolete_cursors(&mut self) -> Result<usize, ActorError> {
        const MAX_PROVIDER_PRUNE_PER_PASS: usize = 50_000;
        if self.recorder.agent().live().is_some() {
            return Ok(0);
        }
        let mut removed = self.recorder.log_mut().prune_kind(kind::SPOOL_CURSOR, 8)?;
        let probe = self
            .recorder
            .log()
            .read_after(0, Kinds::only(kind::PROVIDER_JOBS), 65)?;
        if probe.len() > 64 {
            #[derive(serde::Deserialize)]
            struct ProviderCursorHeader {
                native: String,
                #[serde(default)]
                records: Vec<serde::de::IgnoredAny>,
            }
            let mut latest_empty: std::collections::HashMap<String, Seq> =
                std::collections::HashMap::new();
            let mut obsolete: Vec<Seq> = Vec::new();
            let mut after = 0;
            loop {
                let page = self.recorder.log().read_after(
                    after,
                    Kinds::only(kind::PROVIDER_JOBS),
                    BOOK_REPLAY_WINDOW,
                )?;
                let Some(last) = page.last() else { break };
                let done = page.len() < BOOK_REPLAY_WINDOW;
                after = last.seq;
                for item in page {
                    let Ok(header) = serde_json::from_slice::<ProviderCursorHeader>(&item.body)
                    else {
                        continue;
                    };
                    if header.records.is_empty() {
                        if let Some(prev) = latest_empty.insert(header.native, item.seq) {
                            obsolete.push(prev);
                        }
                    } else if let Some(prev) = latest_empty.remove(&header.native) {
                        obsolete.push(prev);
                    }
                    if obsolete.len() >= MAX_PROVIDER_PRUNE_PER_PASS {
                        break;
                    }
                }
                if done || obsolete.len() >= MAX_PROVIDER_PRUNE_PER_PASS {
                    break;
                }
            }
            if !obsolete.is_empty() {
                removed += self.recorder.log_mut().prune_seqs(&obsolete)?;
            }
        }
        Ok(removed)
    }

    fn finish_open(
        mut self,
        older_imports: std::collections::BTreeMap<String, i64>,
        now_ms: i64,
        transit_held: bool,
    ) -> Result<(Self, Outputs), ActorError> {
        let actor = &mut self;
        // A recovered spool can finish a turn while opening. Fence its next
        // launch before reading that spool, not after the agent is open.
        actor.recorder.hold_for_transit(transit_held);
        actor.open_team_effects()?;
        actor.open_goal_ledger(now_ms)?;
        actor.recover_imported_accounts(older_imports, now_ms)?;
        // The goals' check-ins that the apps were shown as the user's words are sent again,
        // once, so that the apps show them as the Host's own (`conversation::resend`).
        let resent =
            conversation::resend::goal_wakes(actor.recorder.log(), actor.recorder.floor(), now_ms)?;
        if !resent.is_empty() {
            let mut batch = actor.recorder.batch();
            for item in resent {
                batch.item(item);
            }
            batch.commit()?;
        }
        actor.read_held()?;
        // A line an engine was speaking when the Host went: begun a moment ago, it waits
        // again; begun long ago, it is over. And one that waited for a Host that was away
        // too long is not spoken any more.
        let cut_off = actor.speech.after_a_restart(now_ms);
        actor.write_lines(&cut_off, now_ms)?;
        let mut out = Outputs::default();
        out.changed.speech = actor.speech.next().is_some();
        actor.read_turn_notes()?;
        // The process of the turn that ended last may still run: no turn is launched before
        // it is gone, the fork's held turn and the live turn included.
        actor.take_up_lingering(&mut out, now_ms);
        // The fork is taken up before the agent's own turn is rejoined: a turn of the user's
        // that was held for the fork's turn (never launched) is held again, not started
        // beside it.
        actor.fork_take_up(&mut out, now_ms)?;
        if let Some(mut recovered) = actor.recover_takeover(now_ms)? {
            recovered.changed.speech |= out.changed.speech;
            recovered.actions.splice(0..0, out.actions);
            actor.fork_restore(&mut recovered, now_ms)?;
            return Ok((self, recovered));
        }
        let live = match actor.recorder.agent().live() {
            Some(Turn::Starting(turn)) => Some((turn.id, turn.message_seq, turn.attempt, true)),
            Some(Turn::Running(turn)) => Some((turn.id, turn.message_seq, turn.attempt, false)),
            _ => None,
        };
        if let Some((turn, message_seq, attempt, starting)) = live {
            actor.rejoin(turn, message_seq, attempt, starting, &mut out, now_ms)?;
        }
        // A turn that waited for its next attempt still waits: no tool ran for it meanwhile.
        actor.hold_parked()?;
        // A compaction whose turn ended and whose outcome an actor before this one did not
        // write: it is said now, from how the turn ended.
        actor.say_owed_compaction()?;
        if let Some(settled) = actor.settle_moved_wait(now_ms)? {
            out.actions.extend(settled.actions);
            out.changed.status |= settled.changed.status;
            out.changed.queue |= settled.changed.queue;
            out.changed.conversation |= settled.changed.conversation;
        }
        // What the fork had waiting goes on, now that the agent's own turn is where it was.
        actor.fork_restore(&mut out, now_ms)?;
        Ok((self, out))
    }

    /// The agent as its log says it is at this moment, read and never written (issue 935): what
    /// a Host shows of an agent while its own thread still opens it. The same reads as
    /// [`Actor::open`]: its books, what its sends' delivery holds, and its live turn taken up
    /// from its spool as far as the log says it was read. None of the opening's repairs is made
    /// (a goal ledger installed, a resend, a line cut off, a turn rejoined or ended, a takeover
    /// recovered), no action is asked for, and no reply that was shown and not stored is
    /// answered: what it reads is what was committed. A log that cannot be written refuses any
    /// write that would slip through, and the glance is then not had. Each of its steps is
    /// timed in `phases`; one that fails is left under way there, as the step it stopped in.
    pub fn glance(
        profile: Profile,
        backend: Arc<dyn Backend>,
        log: Box<dyn AgentLog>,
        now_ms: i64,
        phases: &mut Phases,
    ) -> Result<Self, ActorError> {
        Self::glance_with_snapshot(profile, backend, log, now_ms, phases).map(|(actor, _)| actor)
    }

    /// Like [`Actor::glance`], also returning a [`BooksSnapshot`] of the replayed journal and
    /// books so a subsequent [`Actor::open_from_snapshot`] can avoid a redundant second replay.
    pub fn glance_with_snapshot(
        profile: Profile,
        backend: Arc<dyn Backend>,
        log: Box<dyn AgentLog>,
        now_ms: i64,
        phases: &mut Phases,
    ) -> Result<(Self, BooksSnapshot), ActorError> {
        let (mut actor, older_imports) =
            Self::read_books(profile, backend, log, now_ms, None, None, phases)?;
        let snapshot = BooksSnapshot {
            recorder: actor.recorder.snapshot_state(),
            jobs: actor.jobs.clone(),
            provider_sessions: actor.provider_sessions.clone(),
            goals: actor.goals.clone(),
            older_imports,
            artifacts: actor.artifacts.clone(),
            media: actor.media.clone(),
            speech: actor.speech.clone(),
            delegation: actor.delegation.clone(),
            primed: None,
        };
        phases.begin("held");
        actor.read_held()?;
        phases.begin("notes");
        actor.read_turn_notes()?;
        let live = match actor.recorder.agent().live() {
            Some(Turn::Starting(turn)) => Some((turn.id, turn.message_seq, turn.attempt)),
            Some(Turn::Running(turn)) => Some((turn.id, turn.message_seq, turn.attempt)),
            _ => None,
        };
        phases.begin("spool");
        if let Some((turn, message_seq, attempt)) = live
            && SpoolReader::new(actor.profile.spool_path_of(turn, attempt)).exists()
        {
            actor.take_up_spool(turn, message_seq, attempt, now_ms, true)?;
        }
        phases.begin("parked");
        actor.hold_parked()?;
        phases.end();
        Ok((actor, snapshot))
    }

    /// What the agent's log holds of it, read: its journal and its books. Nothing is written.
    /// Also the goals imported before bookkeeping whose accounts are still to be cached.
    fn read_books(
        profile: Profile,
        backend: Arc<dyn Backend>,
        log: Box<dyn AgentLog>,
        now_ms: i64,
        teams: Option<Arc<dyn teams::Runtime>>,
        launch_defaults: Option<LaunchDefaults>,
        phases: &mut Phases,
    ) -> Result<(Self, std::collections::BTreeMap<String, i64>), ActorError> {
        phases.begin("recorder");
        let recorder = Recorder::open(log)?;
        if recorder.last_seq() == 0 {
            phases.end();
            let actor = Self::from_books(
                profile,
                backend,
                recorder,
                teams,
                launch_defaults,
                JobBook::new(),
                std::collections::BTreeMap::new(),
                GoalBook::new(),
                ArtifactBook::new(),
                MediaBook::new(),
                SpeechBook::new(),
                None,
            );
            return Ok((actor, std::collections::BTreeMap::new()));
        }
        phases.begin("jobs");
        let mut jobs = JobBook::new();
        let mut provider_sessions = std::collections::BTreeMap::new();
        // Scan PROVIDER_JOBS newest-first so superseded session cursor snapshots are skipped
        // without allocating, collecting only the sparse entries that carry JobRecords.
        let mut provider_batches: Vec<(Seq, Vec<JobRecord>)> = Vec::new();
        let mut pjob_before = Seq::MAX;
        loop {
            let page = recorder.log().read_before(
                pjob_before,
                Kinds::only(kind::PROVIDER_JOBS),
                BOOK_REPLAY_WINDOW,
            )?;
            let Some(oldest) = page.first() else {
                break;
            };
            let done = page.len() < BOOK_REPLAY_WINDOW;
            pjob_before = oldest.seq;
            for item in page.into_iter().rev() {
                let records = clarp_kernel::provider_tasks::replay_entry_newest_first(
                    &item.body,
                    &mut provider_sessions,
                )
                .map_err(|e| {
                    ActorError::Corrupt(format!("invalid job record at {}: {e}", item.seq))
                })?;
                if !records.is_empty() {
                    provider_batches.push((item.seq, records));
                }
            }
            if done {
                break;
            }
        }
        provider_batches.reverse();
        let mut provider_iter = provider_batches.into_iter().peekable();
        // Merge chronological kind::JOB items with the non-empty provider job record batches.
        let mut job_cursor = BookKindCursor::open(recorder.log(), kind::JOB)?;
        loop {
            match (
                job_cursor.peek_seq(),
                provider_iter.peek().map(|(seq, _)| *seq),
            ) {
                (Some(j_seq), Some(p_seq)) if p_seq < j_seq => {
                    if let Some((_, records)) = provider_iter.next() {
                        for record in records {
                            jobs.apply_owned(record);
                        }
                    }
                }
                (Some(_), _) => {
                    let Some(item) = job_cursor.take(recorder.log())? else {
                        break;
                    };
                    let record: JobRecord = serde_json::from_slice(&item.body).map_err(|e| {
                        ActorError::Corrupt(format!("invalid job record at {}: {e}", item.seq))
                    })?;
                    jobs.apply_owned(record);
                }
                (None, Some(_)) => {
                    if let Some((_, records)) = provider_iter.next() {
                        for record in records {
                            jobs.apply_owned(record);
                        }
                    }
                }
                (None, None) => break,
            }
        }
        // What the Host did not hear while it was away says nothing about the workers.
        jobs.heard_at(now_ms);
        phases.begin("goals");
        let mut goal_replay = GoalReplay::new();
        let mut goal_before = Seq::MAX;
        loop {
            let page = recorder.log().read_before(
                goal_before,
                Kinds::only(kind::GOAL),
                GOAL_REPLAY_WINDOW,
            )?;
            let Some(oldest) = page.first() else {
                break;
            };
            let done = page.len() < GOAL_REPLAY_WINDOW;
            goal_before = oldest.seq;
            for item in page.into_iter().rev() {
                let hint = item.key.as_deref().and_then(|k| k.strip_prefix("g-"));
                goal_replay
                    .feed_newest_first(item.seq, hint, &item.body)
                    .map_err(|error| {
                        ActorError::Corrupt(format!(
                            "log item {} is not the record its kind {} says: {error}",
                            item.seq,
                            kind::GOAL
                        ))
                    })?;
            }
            if done {
                break;
            }
        }
        let (mut goals, older_imports) = goal_replay.finish();
        goals.shrink_to_fit();
        phases.begin("artifacts");
        // ArtifactBook::apply_owned is pure last-write-wins per artifact_id: scan newest-first
        // and skip superseded revisions by key inside the store before blob decompression or JSON
        // parsing.
        let mut artifacts = ArtifactBook::new();
        let mut seen_artifact_keys: HashSet<String> = HashSet::new();
        let mut art_before = Seq::MAX;
        loop {
            let (page, scanned, oldest) = recorder.log().read_before_filtered(
                art_before,
                kind::ARTIFACT,
                ARTIFACT_REPLAY_WINDOW,
                &mut |key| match key {
                    Some(k) => {
                        if seen_artifact_keys.contains(k) {
                            false
                        } else {
                            seen_artifact_keys.insert(k.to_owned());
                            true
                        }
                    }
                    None => true,
                },
            )?;
            let Some(oldest_seq) = oldest else {
                break;
            };
            let done = scanned < ARTIFACT_REPLAY_WINDOW;
            art_before = oldest_seq;
            for item in page {
                let record: ArtifactRecord =
                    serde_json::from_slice(&item.body).map_err(|error| {
                        ActorError::Corrupt(format!(
                            "log item {} is not the record its kind {} says: {error}",
                            item.seq,
                            kind::ARTIFACT
                        ))
                    })?;
                if artifacts.any(&record.artifact.artifact_id).is_none() {
                    artifacts.apply_owned(record);
                }
            }
            if done {
                break;
            }
        }
        phases.begin("media");
        let mut media = MediaBook::new();
        records(
            recorder.log(),
            Kinds::only(kind::MEDIA),
            kind::MEDIA,
            |asset: Asset| {
                media.apply_owned(asset);
            },
        )?;
        media.shrink_to_fit();
        phases.begin("speech");
        let mut speech = SpeechBook::new();
        let mut speech_index = std::collections::HashMap::new();
        records(
            recorder.log(),
            Kinds::only(kind::LINE),
            kind::LINE,
            |line: Spoken| {
                speech.apply_replay(&mut speech_index, line);
            },
        )?;
        drop(speech_index);
        // What was over long ago is in the log and nowhere else.
        speech.forget_before(now_ms - KEPT_FOR_MS);
        phases.begin("delegation");
        let delegation = delegation::active(recorder.log())?;
        phases.end();
        let actor = Self::from_books(
            profile,
            backend,
            recorder,
            teams,
            launch_defaults,
            jobs,
            provider_sessions,
            goals,
            artifacts,
            media,
            speech,
            delegation,
        );
        Ok((actor, older_imports))
    }

    #[allow(clippy::too_many_arguments)]
    fn from_books(
        profile: Profile,
        backend: Arc<dyn Backend>,
        recorder: Recorder,
        teams: Option<Arc<dyn teams::Runtime>>,
        launch_defaults: Option<LaunchDefaults>,
        jobs: JobBook,
        provider_sessions: std::collections::BTreeMap<
            String,
            clarp_kernel::provider_tasks::Session,
        >,
        goals: GoalBook,
        artifacts: ArtifactBook,
        media: MediaBook,
        speech: SpeechBook,
        delegation: Option<delegation::Binding>,
    ) -> Self {
        // Those who watch a turn are shown its answers only once they are decided: what was
        // shown as an answer never turns into narration (issue 771).
        let shown = Hub::new(&profile.epoch, &profile.agent_id, &profile.session).growing();
        Self {
            launch_defaults,
            teams,
            team_effect_through: 0,
            delegation,
            listener_heartbeat: None,
            pool: None,
            stopped_for_pool: false,
            step_owes: None,
            held_for_an_account: false,
            for_its_model: false,
            network: None,
            refused: None,
            never_run: None,
            shown,
            shown_turn: None,
            shown_events: Vec::new(),
            steerable: false,
            profile,
            backend,
            recorder,
            imported_anchors: conversation::ImportedAnchors::default(),
            anchor_cache: conversation::AnchorCache::default(),
            jobs,
            provider_sessions,
            job_events: Vec::new(),
            goals,
            artifacts,
            media,
            speech,
            deliveries: deliveries::Deliveries::default(),
            live: None,
            unstored_changes: 0,
            shown_revision: 0,
            remembered: Remembered::default(),
            turn_notes: (0, 0),
            fork: fork::Lane::default(),
            lingering: None,
            primed: None,
        }
    }

    /// What the agent's state holds that its log says only in other words: what its last
    /// turns' ends say for its row, and the sends whose turn is not over, each one's names read
    /// from its message, once (a queue's length of reads).
    fn read_held(&mut self) -> Result<(), ActorError> {
        self.remembered = self.remembered_in_log()?;
        let held: Vec<_> = self
            .recorder
            .agent()
            .deliveries()
            .sends()
            .cloned()
            .collect();
        for send in held {
            let names = self.send_names(send.message_seq)?;
            self.deliveries.changed(send, names);
        }
        Ok(())
    }

    /// The notes the live turn has left so far, for its end: read from its own items, never
    /// from the conversation before it.
    fn read_turn_notes(&mut self) -> Result<(), ActorError> {
        let noting = match self.recorder.agent().live() {
            Some(Turn::Starting(turn)) => Some((turn.id, turn.message_seq)),
            Some(Turn::Running(turn)) => Some((turn.id, turn.message_seq)),
            Some(Turn::Parked(turn)) => Some((turn.id, turn.message_seq)),
            _ => None,
        };
        if let Some((turn, message_seq)) = noting {
            self.turn_notes = (turn.0, self.notes_since(turn, message_seq)?);
        }
        Ok(())
    }

    /// A turn that waited for its next attempt still waits: no tool ran for it meanwhile. It is
    /// held as live, from its message; nothing is written.
    fn hold_parked(&mut self) -> Result<(), ActorError> {
        let actor = self;
        if let Some(Turn::Parked(parked)) = actor.recorder.agent().live() {
            let (turn, message_seq, attempt) = (parked.id, parked.message_seq, parked.attempts);
            let message = actor.message_at(message_seq)?;
            let in_call = opening_message(&message) || message.in_call();
            let latest = actor
                .recorder
                .agent()
                .gathered(turn)
                .last()
                .map(|one| actor.message_at(one.message_seq))
                .transpose()?;
            actor.live = Some(LiveTurn {
                steering: steering::State::default(),
                opening: opening_message(&message),
                launch_model: actor.launch_preferences(&message).model,
                turn,
                last_row: message.id.clone(),
                // The attempt that comes reads from the log what the turn has said.
                said: Unfollowed::default(),
                speak: message.speak,
                told_speech: message.speak,
                interpreter: actor
                    .backend
                    .interpreter(turn.0, &attempt_of(turn_name(&message.id), attempt)),
                client_id: message.told_id().to_string(),
                trace_id: together::reply_trace(&message, latest.as_ref()),
                message_id: message.id,
                origin: message.origin,
                sender_agent_id: message.sender.map(|sender| sender.agent_id),
                model: None,
                tokens: None,
                total: None,
                base: actor.total_before(turn)?,
                context: None,
                limits: None,
                compacted: None,
                gauge: actor.remembered.context_tokens,
                backend: actor.backend.id(),
                concluded: false,
                per_turn_cost: None,
                provider_usage: Vec::new(),
                cost: None,
                cost_before: actor.cost_before(turn)?,
                offset: 0,
                last_output_ms: None,
                drafts: Vec::new(),
                tools: Vec::new(),
                calls: Vec::new(),
                first_written: HashMap::new(),
                over: true,
                attempt,
                for_account: false,
                outside: None,
                stopped_by_shim: false,
                exit_signal: None,
                tool_count: 0,
                counted: HashSet::new(),
                came_done: 0,
                in_call,
                out_until_ms: None,
                answered: false,
                ended_at: None,
                primed_with: None,
            });
        }
        Ok(())
    }

    /// What those who watch the agent are to be sent now: the events of its turn that nobody
    /// has taken yet, each a `live` event as `docs/live-items.md` has it.
    pub fn take_shown(&mut self, now_ms: i64) -> Vec<serde_json::Value> {
        self.show_turn(now_ms);
        self.fork_show(now_ms);
        self.shown_taken()
    }

    /// When growth that is held back for a moment is to be sent at the latest: say
    /// [`Actor::shown_due`] then.
    pub fn shown_due_ms(&self) -> Option<i64> {
        match (self.shown.due_ms(), self.fork_due_ms()) {
            (Some(own), Some(fork)) => Some(own.min(fork)),
            (own, fork) => own.or(fork),
        }
    }

    /// The moment [`Actor::shown_due_ms`] named has come.
    pub fn shown_due(&mut self, now_ms: i64) {
        let events = self.shown.fire(now_ms);
        self.shown_events.extend(events);
        self.fork_due(now_ms);
    }

    /// Puts fields on an item of what is shown: the explanation of a tool's use on its row.
    /// An item that is shown no longer is left alone.
    pub fn shown_patch(&mut self, item: &str, fields: &serde_json::Value, now_ms: i64) {
        if self.fork_patch(item, fields, now_ms) {
            return;
        }
        let events = self.shown.patch(item, fields, None, now_ms);
        self.shown_events.extend(events);
    }

    /// Everything that is shown of the agent's turn, as `GET /live` answers it. An agent
    /// that has run no turn since the Host started shows an idle, empty view.
    pub fn shown_whole(&mut self, now_ms: i64) -> serde_json::Value {
        self.show_turn(now_ms);
        self.fork_show(now_ms);
        // While the agent's conversation fork answers, the user is shown the fork's turn,
        // with the agent's own beside it (`main_turn`).
        if let Some(whole) = self.fork_whole(now_ms) {
            return whole;
        }
        match self.shown.snapshot(now_ms) {
            Some((snapshot, events)) => {
                self.shown_events.extend(events);
                snapshot
            }
            None => {
                // An agent that was never written to has no conversation yet, here as in
                // its conversation's own answer.
                let written =
                    self.head_revision() > 0 || self.recorder.agent().backend_session().is_some();
                let conversation = match written {
                    true => self.profile.conversation_id.as_str(),
                    false => "",
                };
                live::empty_snapshot(
                    (conversation, &self.profile.session),
                    (&self.profile.agent_id, &self.profile.epoch),
                    now_ms,
                )
            }
        }
    }

    /// The status line of the agent's turn. `None` for an agent that has run no turn since
    /// the Host started.
    pub fn shown_activity(&self) -> Option<&serde_json::Value> {
        self.shown.activity()
    }

    /// The conversation a turn is shown as part of.
    fn shown_conversation(&self) -> String {
        if self.profile.conversation_id.is_empty() {
            format!("pending:{}", self.profile.agent_id)
        } else {
            self.profile.conversation_id.clone()
        }
    }

    /// The rows of the messages read into a running turn (issue 808). A native goal's turn
    /// has no message of its own and reads none: its walk would read the log back to its start.
    fn read_rows(&self, turn: TurnId, origin: &Origin) -> Vec<(String, &'static str)> {
        if *origin == Origin::NativeGoal {
            return Vec::new();
        }
        conversation::read_rows_of(self.recorder.log(), &self.anchor_cache, turn.0)
            .unwrap_or_default()
            .into_iter()
            .map(|(row, at)| (row, at.name()))
            .collect()
    }

    /// How many tool calls the conversation kept of a turn that ended: what its end says.
    fn kept_tools(&self, turn: TurnId) -> Option<u64> {
        let stored = self
            .recorder
            .log()
            .find(&format!("t-{}", turn.0))
            .ok()
            .flatten()?;
        match Entry::from_item(&stored).ok().flatten()? {
            Entry::TurnEnd(end) => Some(u64::from(end.tool_count)),
            _ => None,
        }
    }

    /// How a turn that no longer holds the agent ended, in the words of those who watch:
    /// `completed`, `failed` with what went wrong, or `interrupted`.
    fn ended_as(&self, turn: TurnId) -> (&'static str, Option<serde_json::Value>) {
        let last = self.recorder.agent().last();
        let Some(settled) = last.filter(|settled| settled.id == turn) else {
            return ("interrupted", None);
        };
        match &settled.outcome {
            Outcome::Completed => ("completed", None),
            Outcome::Replaced { .. } => ("replaced", None),
            Outcome::Failed { reason, kind } => {
                let kind = match kind.as_str() {
                    "" => failures::classify_error(reason),
                    kind => kind,
                };
                let model = self.turn_model().unwrap_or_default();
                let told = failures::told(kind, reason, &model, failures::Known::default());
                let mut error = serde_json::json!({
                    "reason": kind,
                    "message": clarp_kernel::python::first(&told.message, 300),
                    "detail": clarp_kernel::python::first(&told.provider_message, 500),
                });
                // The same failure as every app draws it (feature `turn_error_explained`): the
                // fields above stay for the apps that read only them.
                // Only the user's own message can be sent again (`POST /turn-retry`).
                let message_id = self
                    .message_at(settled.message_seq)
                    .ok()
                    .filter(|message| message.origin == Origin::User && message.sender.is_none())
                    .map(|message| message.id)
                    .unwrap_or_default();
                explain_into(
                    &mut error,
                    &clarp_kernel::turn_error::Failure {
                        kind,
                        said: reason,
                        backend: self.backend.id(),
                        model: &model,
                        message_id: &message_id,
                        trace_id: self
                            .shown_turn
                            .as_ref()
                            .map_or("", |(_, name)| name.as_str()),
                        resets_at_ms: None,
                        at_ms: settled.ended_at_ms,
                        // The tool's own words, not a row that tells them.
                        row: false,
                    },
                );
                ("failed", Some(error))
            }
            Outcome::Stopped { .. } | Outcome::Interrupted { .. } | Outcome::Withdrawn { .. } => {
                ("interrupted", None)
            }
        }
    }

    /// When those who watch are told a turn began: when it started, or when its message's row
    /// stands where that is later. A row is later than the row above it in the conversation
    /// (issue 798), so a message that waited for its turn can stand a millisecond after the
    /// turn's start; a client that places the turn's working line by time puts it below that
    /// message.
    fn shown_start(&self, started_at_ms: i64, message_id: &str) -> i64 {
        self.recorder
            .log()
            .find(message_id)
            .ok()
            .flatten()
            .filter(|row| row.kind == kind::MESSAGE)
            .map_or(started_at_ms, |row| row.ts_ms.max(started_at_ms))
    }

    /// Brings what is shown of the turn in step with what the log says of it: a turn that
    /// holds the agent is begun for those who watch, one that holds it no longer is ended as
    /// it ended, and a turn that waits for an account says so.
    fn show_turn(&mut self, now_ms: i64) {
        let held = match self.recorder.agent().live() {
            Some(Turn::Starting(turn)) => Some((turn.id, turn.started_at_ms)),
            Some(Turn::Running(turn)) => Some((turn.id, turn.started_at_ms)),
            Some(Turn::Parked(turn)) => Some((turn.id, turn.started_at_ms)),
            _ => None,
        };
        let shown = self.shown_turn.as_ref().map(|(turn, _)| *turn);
        if shown != held.map(|(turn, _)| turn) {
            if let Some(turn) = shown {
                let (status, error) = self.ended_as(turn);
                let kept = self.kept_tools(turn);
                let events = self
                    .shown
                    .end_turn_kept(status, error.as_ref(), kept, now_ms);
                self.shown_events.extend(events);
                self.shown_turn = None;
            }
            let followed = self.live.as_ref();
            if let Some((turn, started_at_ms)) = held
                && let Some(live) = followed.filter(|live| live.turn == turn)
            {
                let name = shown_name(live.trace_id.as_deref(), &live.message_id);
                let conversation = self.shown_conversation();
                // A mark that cannot be read shows the turn to the user: never hidden by a fault.
                let audience = self
                    .audience_of(turn)
                    .unwrap_or(clarp_kernel::coordination::USER);
                let started_at_ms = self.shown_start(started_at_ms, &live.message_id);
                let events = self.shown.begin_turn(
                    &self.profile.session,
                    &conversation,
                    &name,
                    Some(started_at_ms),
                    audience,
                    now_ms,
                );
                self.shown_events.extend(events);
                // What the turn read before it was shown: read with its own message at its
                // start, or steered in already.
                let read = self.read_rows(turn, &live.origin);
                let events = self.shown.read_rows_at(&read, now_ms);
                self.shown_events.extend(events);
                self.shown_turn = Some((turn, name));
            }
        }
        if self.shown_turn.is_some() {
            // A turn whose network is gone waits as one that waits for an account does, and
            // says what it waits for.
            let offline = self.network_gone();
            let waits = offline
                || self.held_for_an_account
                || matches!(
                    self.recorder.agent().live(),
                    Some(Turn::Parked(parked)) if matches!(parked.wait, Wait::Account { .. })
                );
            // One that waits for its model says so, as its state does.
            let plan = self.parked_for_its_plan().then(|| {
                let model = self.turn_model().unwrap_or_default();
                let model = Some(model.as_str()).filter(|model| !model.is_empty());
                failures::account_wait_message(self.backend.id(), model)
            });
            // One that waits for a reset it was told says when.
            let resets = match self.recorder.agent().live() {
                Some(Turn::Parked(parked)) => resets_of(parked),
                _ => None,
            };
            let said = if offline {
                failures::NETWORK_WAIT.to_string()
            } else {
                failures::with_reset(plan.as_deref().unwrap_or(ACCOUNT_WAIT), resets)
            };
            let events = self
                .shown
                .account_recovery(waits.then_some(said.as_str()), now_ms);
            self.shown_events.extend(events);
            // The tool asks a provider again that would not answer: the status line says so.
            let retry = match self.recorder.agent().live() {
                Some(Turn::Running(turn)) => match &turn.activity {
                    Activity::Retrying(retry) => Some(retry.headline()),
                    _ => None,
                },
                _ => None,
            };
            let events = self.shown.provider_retry(retry.as_deref(), now_ms);
            self.shown_events.extend(events);
        }
    }

    pub fn profile(&self) -> &Profile {
        &self.profile
    }

    pub fn turn_model(&self) -> Option<String> {
        self.live.as_ref().map_or_else(
            || self.profile.model.clone(),
            |live| live.launch_model.clone(),
        )
    }

    fn launch_preferences(&self, message: &Message) -> LaunchPreferences {
        let model = message
            .managed_model
            .as_ref()
            .or(self.profile.model.as_ref());
        let effort = self.profile.effort.as_ref();
        // A managed primary is already pinned and takes the agent's own effort.
        let defaults = if message.managed_model.is_none() && (model.is_none() || effort.is_none()) {
            self.launch_defaults
                .as_ref()
                .map_or_else(LaunchPreferences::default, |read| read(self.backend.id()))
        } else {
            LaunchPreferences::default()
        };
        let effort = effort
            .cloned()
            .or(defaults.effort)
            .map(|effort| clarp_kernel::python::strip(&effort).to_lowercase())
            .filter(|effort| self.backend.efforts().contains(&effort.as_str()));
        LaunchPreferences {
            model: model.cloned().or(defaults.model),
            effort,
        }
    }

    /// Sets which model the agent's next turn runs with, and how much effort. A turn that
    /// runs keeps what it was started with. `None` is the tool's own choice.
    pub fn retune(&mut self, model: Option<String>, effort: Option<String>) {
        self.profile.model = model;
        self.profile.effort = effort;
    }

    /// Sets what the agent's tool is told from its next turn on: who the agent is now, and
    /// how its spoken answers sound. A turn that runs was told when it started.
    pub fn retell(&mut self, told: Option<Told>) {
        self.profile.told = told;
    }

    fn text_turn_ack(&self, message: &Message) -> bool {
        message.text_chat
            && message.origin == Origin::User
            && !message.in_call()
            && self.teams.as_ref().is_some_and(|host| host.text_turn_ack())
    }

    /// Sets whether the agent's turns that answer another agent are shown as such: only an
    /// agent that can leave a note for its user is (`coordination::can_leave_note`), which
    /// the Host decides. A turn begun before is shown as it was begun.
    pub fn hide_coordination(&mut self, hides: bool) {
        self.profile.hides_coordination = hides;
    }

    /// Whom a turn is for, as those who watch it run are told: `agents` for a turn that
    /// answers another agent of an agent that can leave a note, else `user`. One look by key.
    fn audience_of(&self, turn: TurnId) -> Result<&'static str, ActorError> {
        if !self.profile.hides_coordination {
            return Ok(clarp_kernel::coordination::USER);
        }
        Ok(match self.mark(turn.0)? {
            Some(_) => clarp_kernel::coordination::AGENTS,
            None => clarp_kernel::coordination::USER,
        })
    }

    /// The name of the backend that runs this agent's turns.
    pub fn backend_id(&self) -> &'static str {
        self.backend.id()
    }

    /// The newest revision of the conversation: that of its newest change, stored or shown.
    /// What the log holds besides the conversation does not move it.
    pub fn last_seq(&self) -> Seq {
        self.recorder.last_seq()
    }

    pub fn head_revision(&self) -> u64 {
        (self.recorder.conversation_seq() * REVISION_STEP).max(self.shown_revision)
    }

    /// Where the conversation begins, as it is read, and how far it has got.
    fn span(&self) -> conversation::Span<'_> {
        conversation::Span {
            floor: self.recorder.floor(),
            head_revision: self.head_revision(),
            imported_anchors: Some(&self.imported_anchors),
            anchor_cache: Some(&self.anchor_cache),
        }
    }

    /// The revision the conversation, as it is read, begins after: 0 for an agent that was
    /// never started again. A reader that holds an older revision holds a conversation
    /// that has ended.
    pub fn begins_after(&self) -> u64 {
        self.recorder.floor() * REVISION_STEP
    }

    pub fn latest_turn_start(&self) -> i64 {
        self.recorder.agent().latest_turn_start()
    }

    pub fn latest_turn_activity(&self) -> Option<i64> {
        self.recorder.agent().latest_turn_activity()
    }

    pub fn moved(&self) -> Option<&clarp_kernel::agent_moves::Mark> {
        self.recorder.agent().moved()
    }

    pub fn require_here(&self) -> Result<(), ActorError> {
        self.recorder
            .agent()
            .require_here()
            .map_err(|why| JournalError::Refused(why).into())
    }

    pub fn set_move(
        &mut self,
        to: Option<clarp_kernel::agent_moves::Target>,
        unsent: Option<TurnId>,
        now_ms: i64,
    ) -> Result<(clarp_kernel::agent_moves::Receipt, Outputs), ActorError> {
        let previous = self.moved().cloned();
        let setting = to.is_some();
        let mut batch = self.recorder.batch();
        batch
            .command(Command::SetMoved { to }, now_ms)
            .map_err(JournalError::Refused)?;
        let changed = batch.agent().moved() != previous.as_ref();
        let held = if changed
            && setting
            && let Some(turn) = unsent
        {
            match batch.command(Command::HoldUnsentForMove { turn }, now_ms) {
                Ok(()) => {
                    // In the same batch, as at a retry: where the next attempt begins.
                    batch.cursor(turn, 0, now_ms);
                    true
                }
                Err(Refusal::UnsentNotProven(_)) => {
                    batch
                        .command(
                            Command::TurnEnded {
                                turn,
                                outcome: RunOutcome::Interrupted {
                                    reason: clarp_kernel::agent_moves::MOVED.into(),
                                },
                            },
                            now_ms,
                        )
                        .map_err(JournalError::Refused)?;
                    if let Some(live) = self.live.as_ref() {
                        // What every other end of a moved turn says under it (issue 729).
                        let notice = ending_notice(
                            turn,
                            turn_name(&live.message_id),
                            "turn-interrupted",
                            clarp_kernel::agent_moves::MOVED,
                            live.trace_id.clone(),
                        );
                        batch.item(written(&notice, now_ms)?);
                        if let Some(end) = closing(&mut batch, turn, notice.id(), live.facts()) {
                            batch.item(written(&end, now_ms)?);
                        }
                    }
                    true
                }
                Err(why) => return Err(JournalError::Refused(why).into()),
            }
        } else {
            false
        };
        let effects = batch.commit()?.effects;
        let mut out = Outputs {
            changed: Changed {
                queue: changed,
                status: changed,
                conversation: held,
                ..Changed::default()
            },
            ..Outputs::default()
        };
        if held {
            self.held_for_an_account = false;
            self.forget_live();
        }
        self.carry_out(effects, &mut out, now_ms)?;
        if let Some(waited) = self.settle_moved_wait(now_ms)? {
            out.changed.conversation |= waited.changed.conversation;
            out.changed.status |= waited.changed.status;
            out.changed.queue |= waited.changed.queue;
        }
        let moved = self.moved().cloned();
        Ok((clarp_kernel::agent_moves::Receipt { changed, moved }, out))
    }

    /// Whether a message from `origin` said to the agent now goes ahead of its live turn
    /// ([`clarp_kernel::agent::Agent::owner_goes_first`]), and if so what the agent is told
    /// after it: a note, behind the owner's message, to take the turn that made way up again.
    /// A routine wake (a heartbeat, a leader's tick, a watcher) comes again by
    /// itself and leaves none.
    pub fn owner_goes_first(&self, origin: &Origin) -> Result<Option<GoesFirst>, ActorError> {
        let agent = self.recorder.agent();
        let Some(live) = agent.live().filter(|_| agent.owner_goes_first(origin)) else {
            return Ok(None);
        };
        let cut = live.origin();
        if matches!(cut.name(), "heartbeat" | "leader_tick" | "watcher") {
            return Ok(Some(GoesFirst {
                note: None,
                coordination: None,
            }));
        }
        let message = self.message_at(live.message_seq())?;
        // Whom the cut turn answered: another agent, who learns nothing from a stopped turn
        // and is told not to send again, is answered once the work is done.
        let sender = match (cut, &message.sender) {
            (Origin::Agent { .. }, Some(sender)) => Some(
                [&sender.name, &sender.session, &sender.agent_id]
                    .into_iter()
                    .find(|name| !name.trim().is_empty())
                    .map_or("that agent", |name| name.as_str()),
            ),
            (Origin::Agent { .. }, None) => Some("that agent"),
            _ => None,
        };
        // `prompt --to` names a session: it stands beside the name the agent knows them by.
        let session = message
            .sender
            .as_ref()
            .map(|sender| sender.session.trim())
            .filter(|session| !session.is_empty() && Some(*session) != sender);
        let whom = match (sender, session) {
            (Some(name), Some(session)) => Some(format!("{name} ({session})")),
            (Some(name), None) => Some(name.to_owned()),
            (None, _) => None,
        };
        let what = match sender {
            Some("that agent") => "another agent's message".to_owned(),
            Some(name) => format!("the message from {name}"),
            None if clarp_kernel::turn::message_automation_kind(cut.name(), &message.id)
                == clarp_kernel::turn::GOAL_WAKE =>
            {
                "your goal's wake".to_owned()
            }
            None => format!("the {} message", cut.name()),
        };
        let answer = whom.map_or_else(String::new, |whom| {
            format!(
                " When it is done, answer {whom}: `clarp-admin reply` for a request, else \
                 `clarp-admin prompt`, since your cut turn told them nothing."
            )
        });
        let said = clarp_kernel::python::first(message.text.trim(), 600);
        let text = format!(
            "Your turn on {what} was cut short because the owner wrote to you, and the \
             owner's message went first. Take that work up again now: finish what you had \
             begun, or do it if you had not begun.{answer} It said: \u{ab}{said}\u{bb}"
        );
        let coordination = self.mark(live.id().0)?;
        Ok(Some(GoesFirst {
            coordination,
            note: Some(Message {
                id: format!("u-made-way-{}", live.id().0),
                text,
                origin: Origin::Trigger {
                    name: MADE_WAY.to_owned(),
                },
                unminted: true,
                ..Message::default()
            }),
        }))
    }

    pub fn launch_pending(&self, turn: TurnId, attempt: u32) -> bool {
        matches!(self.recorder.agent().live(),
            Some(Turn::Starting(state)) if state.id == turn && state.attempt == attempt)
    }

    pub fn refuse_moved_launch(
        &mut self,
        turn: TurnId,
        now_ms: i64,
    ) -> Result<Outputs, ActorError> {
        if matches!(self.recorder.agent().live(), Some(Turn::Starting(state)) if !state.ran_before)
        {
            self.hold_unsent_for_move(turn, now_ms)
        } else {
            self.ended_outside_the_spool(
                turn,
                Command::TurnEnded {
                    turn,
                    outcome: RunOutcome::Interrupted {
                        reason: clarp_kernel::agent_moves::MOVED.into(),
                    },
                },
                now_ms,
            )
        }
    }

    /// Keep the original queue entry when there is proof nothing reached the tool.
    pub fn hold_unsent_for_move(
        &mut self,
        turn: TurnId,
        now_ms: i64,
    ) -> Result<Outputs, ActorError> {
        self.hold_unsent(turn, Command::HoldUnsentForMove { turn }, now_ms)
    }

    fn hold_unsent(
        &mut self,
        turn: TurnId,
        command: Command,
        now_ms: i64,
    ) -> Result<Outputs, ActorError> {
        let mut batch = self.recorder.batch();
        batch
            .command(command, now_ms)
            .map_err(JournalError::Refused)?;
        // In the same batch, as at a retry: where the next attempt begins.
        batch.cursor(turn, 0, now_ms);
        batch.commit()?;
        self.held_for_an_account = false;
        self.forget_live();
        Ok(Outputs {
            changed: Changed {
                status: true,
                queue: true,
                ..Changed::default()
            },
            ..Outputs::default()
        })
    }

    /// Resolve a parked attempt without launching it. A retry whose first attempt may have
    /// reached the native session ends interrupted. A provably unsent turn goes back to the queue.
    pub fn settle_moved_wait(&mut self, now_ms: i64) -> Result<Option<Outputs>, ActorError> {
        if self.moved().is_none() {
            return Ok(None);
        }
        let Some(Turn::Parked(waiting)) = self.recorder.agent().live() else {
            return Ok(None);
        };
        let turn = waiting.id;
        if !waiting.ran {
            return self.hold_unsent_for_move(turn, now_ms).map(Some);
        }

        // A parked attempt has no process to end or spool to drain.
        let message = self.message_at(waiting.message_seq)?;
        let mut facts = self.live.as_ref().map(LiveTurn::facts).unwrap_or_default();
        facts.trace_id = message.trace_id;
        facts.notes = notes_of(self.turn_notes, turn);
        let notice = ending_notice(
            turn,
            turn_name(&message.id),
            "turn-interrupted",
            clarp_kernel::agent_moves::MOVED,
            facts.trace_id.clone(),
        );
        let mut batch = self.recorder.batch();
        batch
            .command(Command::InterruptMovedRetry { turn }, now_ms)
            .map_err(JournalError::Refused)?;
        batch.item(written(&notice, now_ms)?);
        if let Some(end) = closing(&mut batch, turn, notice.id(), facts) {
            batch.item(written(&end, now_ms)?);
        }
        let effects = batch.commit()?.effects;
        self.unstored_changes = 0;
        self.held_for_an_account = false;
        self.forget_live();
        let mut out = Outputs {
            changed: Changed {
                status: true,
                conversation: true,
                queue: true,
                ..Changed::default()
            },
            ..Outputs::default()
        };
        self.carry_out(effects, &mut out, now_ms)?;
        Ok(Some(out))
    }

    pub fn status(&self) -> Status {
        let agent = self.recorder.agent();
        let stopping = agent.stopping().is_some();
        let (message_id, client_id, trace_id, tools) = match &self.live {
            Some(live) => (
                live.message_id.clone(),
                live.client_id.clone(),
                live.trace_id.clone(),
                live.tools.clone(),
            ),
            None => (String::new(), String::new(), None, Vec::new()),
        };
        let from_queue = agent.live_from_queue();
        let live = match agent.live() {
            Some(Turn::Starting(turn)) => Some(LiveStatus {
                turn: turn.id,
                message_id,
                client_id,
                trace_id,
                origin: turn.origin.clone(),
                from_queue,
                starting: true,
                activity: Activity::Thinking,
                started_at_ms: turn.started_at_ms,
                moved_at_ms: turn.moved_at_ms,
                tool_count: turn.tool_count,
                tools,
                stopping,
                parked: None,
                handoff_retry: None,
                held_for_an_account: self.held_for_an_account,
                waits_for_its_model: self.model_waited_for(),
                failed_attempts: turn.attempt.saturating_sub(1),
                waits_for_the_network: false,
                network_retry_at_ms: None,
            }),
            Some(Turn::Running(turn)) => Some(LiveStatus {
                turn: turn.id,
                message_id,
                client_id,
                trace_id,
                origin: turn.origin.clone(),
                from_queue,
                starting: false,
                activity: turn.activity.clone(),
                started_at_ms: turn.started_at_ms,
                moved_at_ms: turn.moved_at_ms,
                tool_count: turn.tool_count,
                tools,
                stopping,
                parked: None,
                handoff_retry: None,
                held_for_an_account: false,
                waits_for_its_model: None,
                failed_attempts: turn.attempt.saturating_sub(1),
                waits_for_the_network: false,
                network_retry_at_ms: None,
            }),
            // Between two attempts no tool works: the turn is as busy as one that thinks.
            Some(Turn::Parked(turn)) => Some(LiveStatus {
                turn: turn.id,
                message_id,
                client_id,
                trace_id,
                origin: turn.origin.clone(),
                from_queue,
                starting: false,
                activity: Activity::Thinking,
                started_at_ms: turn.started_at_ms,
                // Waiting began when it parked: the time never goes back to its start.
                moved_at_ms: turn.since_ms,
                tool_count: turn.tool_count,
                tools: Vec::new(),
                stopping,
                parked: Some(turn.clone()),
                handoff_retry: agent
                    .handoff_launch_failures()
                    .filter(|_| self.refused_launch(turn)),
                held_for_an_account: false,
                waits_for_its_model: self.model_waited_for(),
                failed_attempts: turn.attempts,
                waits_for_the_network: self.network_gone(),
                network_retry_at_ms: self.network_of(turn).and_then(|watch| match watch.next {
                    NetworkStep::Retry(at) => Some(at),
                    _ => None,
                }),
            }),
            _ => None,
        };
        let (queue_depth, listed_queue_depth) = self.recorder.queue_depths();
        Status {
            moved: agent.moved().cloned(),
            live,
            last: agent.last().cloned(),
            interrupted_since_ms: agent.interrupted_since_ms(),
            waiting: agent.waiting().map(|queued| queued.id).collect(),
            queue_depth,
            listed_queue_depth,
            paused: agent.is_paused(),
            queue_revision: agent.queue_revision(),
            stop_generation: agent.stop_generation(),
            head_revision: self.head_revision(),
            backend_session: agent.backend_session().map(str::to_string),
            label: agent.label().to_string(),
            label_at_ms: agent.label_at(),
            resting: agent.resting(),
            context_tokens: self.remembered.context_tokens,
            last_compaction: agent.last_compaction().cloned(),
            completed_at_ms: self.remembered.completed_at_ms,
            answered_by: self.remembered.answered_by.clone(),
            arrived: agent.arrived(),
            note: agent.note().cloned(),
        }
    }

    /// What the last turns' ends in the log say for the agent's row: of each thing, the
    /// newest word.
    fn remembered_in_log(&self) -> Result<Remembered, ActorError> {
        let mut kept = Remembered::default();
        let Some(last) = self.recorder.agent().last() else {
            return Ok(kept);
        };
        // From the newest end back: an older one only fills what the newer ones left open.
        let floor = self.recorder.floor();
        // What a turn that ended before the agent changed its tool said of its conversation
        // was said of the tool it left.
        let changed_at = self.recorder.agent().changed_at_ms();
        for turn in (1..=last.id.0).rev().take(CONTEXT_LOOKBACK) {
            let stored = self.recorder.log().find(&format!("t-{turn}"))?;
            // A turn that ended before the agent was started again says when a turn last
            // ran to its end, and nothing of the conversation there is now.
            let earlier = stored.is_some_and(|stored| stored.seq <= floor);
            let mut before_the_change = false;
            if let Some(end) = self.turn_end(turn)? {
                let mut older = Remembered::default();
                older.take(&end);
                kept.completed_at_ms = kept.completed_at_ms.or(older.completed_at_ms);
                before_the_change = changed_at.is_some_and(|at| end.ended_at_ms <= at);
                if !earlier && !before_the_change {
                    kept.context_tokens = kept.context_tokens.or(older.context_tokens);
                    kept.answered_by = kept.answered_by.or(older.answered_by);
                }
            }
            if kept.is_whole() || ((earlier || before_the_change) && kept.completed_at_ms.is_some())
            {
                break;
            }
        }
        Ok(kept)
    }

    /// What the tool's conversation had taken before a turn, where the tool tells running
    /// totals: nothing where the conversation begins with the turn (the agent has no session
    /// of its tool yet), what was told at the end of the newest turn before it that told a
    /// total, where that was the same conversation, and otherwise not known: a session that
    /// was taken up, or one from before totals were kept. No further back than twenty turns.
    fn total_before(&self, turn: TurnId) -> Result<Option<(u64, u64)>, ActorError> {
        let Some(session) = self.recorder.agent().backend_session() else {
            return Ok(Some((0, 0)));
        };
        for earlier in (turn.0.saturating_sub(20).max(1)..turn.0).rev() {
            if let Some(total) = self.turn_end(earlier)?.and_then(|end| end.total) {
                let same = total.session == session;
                return Ok(same.then_some((total.tokens_in, total.tokens_out)));
            }
        }
        Ok(None)
    }

    /// What the tool's conversation had cost before a turn, where the tool tells what it has
    /// cost so far: nothing where the conversation begins with the turn (the agent has no
    /// session of its tool yet), what was told at the end of the newest turn before it that
    /// told it, where that was the same conversation, and otherwise not known. No further
    /// back than twenty turns.
    fn cost_before(&self, turn: TurnId) -> Result<Option<u64>, ActorError> {
        let Some(session) = self.recorder.agent().backend_session() else {
            return Ok(Some(0));
        };
        for earlier in (turn.0.saturating_sub(20).max(1)..turn.0).rev() {
            if let Some(told) = self.turn_end(earlier)?.and_then(|end| end.cost_so_far) {
                return Ok((told.session == session).then_some(told.micros));
            }
        }
        Ok(None)
    }

    /// How the last turn that held the agent ended, with what its tool said of itself.
    pub fn last_end(&self) -> Result<Option<TurnEnd>, ActorError> {
        match self.recorder.agent().last() {
            Some(last) => self.turn_end(last.id.0),
            None => Ok(None),
        }
    }

    /// How the turn that answered the message with this id ended, once it has.
    pub fn end_of(&self, message_id: &str) -> Result<Option<TurnEnd>, ActorError> {
        let message = self.recorder.log().find(message_id)?;
        match message.and_then(|message| message.turn) {
            Some(turn) => self.turn_end(turn),
            None => Ok(None),
        }
    }

    pub fn opening_row(&self, id: &str) -> Result<serde_json::Value, ActorError> {
        use serde_json::{Value, json};
        let (filed, _) = Message::filed(id);
        let Some(item) = self.recorder.log().find(&filed)? else {
            return Ok(Value::Null);
        };
        let Some(turn) = item.turn else {
            return Ok(Value::Null);
        };
        let raw: Value =
            serde_json::from_slice(&item.body).map_err(|e| ActorError::Corrupt(e.to_string()))?;
        let message = self.message_at(item.seq)?;
        let foreign = !message.unminted
            || !matches!(&message.origin,Origin::Trigger{name} if name=="automation");
        let status = match self.fate_of(&filed)? {
            TurnFate::Unknown => return Ok(Value::Null),
            TurnFate::Waits => "queued",
            // The Host can have selected the turn while its launch gate is
            // still waiting. Only an opening marked started owns that launch.
            TurnFate::Runs => "claimed",
            TurnFate::Ended { .. } => "ended",
            TurnFate::Gone => "withdrawn",
        };
        Ok(
            json!({"reservation":raw["_call_opening"],"status":status,"trace_id":message.trace_id,"foreign":foreign,"turn":turn,"claimed_at":Value::Null}),
        )
    }

    /// What became of the turn that answers the message with this id: for whoever handed
    /// the agent that message and follows what comes of it.
    pub fn fate_of(&self, message_id: &str) -> Result<TurnFate, ActorError> {
        let message = self.recorder.log().find(message_id)?;
        let Some(turn) = message.and_then(|message| message.turn) else {
            return Ok(TurnFate::Unknown);
        };
        if let Some(end) = self.turn_end(turn)? {
            // What it left: the answer, in the row that closed it; of a turn that did not
            // finish, the row under its message that says why, where there is one.
            let left = if end.status == "completed" {
                end.closes.clone()
            } else {
                format!("marker-{message_id}")
            };
            let left = self.recorder.log().find(&left)?;
            let text = match left.as_ref().map(Entry::from_item) {
                Some(Ok(Some(Entry::Reply(reply)))) => reply.text,
                Some(Ok(Some(Entry::Notice(notice)))) => notice.text,
                _ => String::new(),
            };
            return Ok(TurnFate::Ended {
                status: end.status,
                closes: end.closes,
                text,
                ended_at_ms: end.ended_at_ms,
            });
        }
        let agent = self.recorder.agent();
        if agent.live().is_some_and(|live| live.id().0 == turn) {
            return Ok(TurnFate::Runs);
        }
        let waits = agent.waiting().any(|queued| queued.id.0 == turn);
        Ok(if waits {
            TurnFate::Waits
        } else {
            TurnFate::Gone
        })
    }

    /// Non-delivery of a peer request, proved by a failed launch and the original sender.
    pub fn unrun_request(
        &self,
        message_id: &str,
        requester: &str,
    ) -> Result<Option<String>, ActorError> {
        let log = self.recorder.log();
        let Some(item) = log.find(message_id)? else {
            return Ok(None);
        };
        let Some(turn) = item.turn else {
            return Ok(None);
        };
        let Some(end) = self.turn_end(turn)? else {
            return Ok(None);
        };
        if end.status != "failed" || end.never_ran == Some(false) {
            return Ok(None);
        }
        let message = self.message_at(item.seq)?;
        if message
            .sender
            .is_none_or(|sender| sender.agent_id != requester)
        {
            return Ok(None);
        }
        let marker = log.find(&format!("marker-{message_id}"))?;
        let notice = marker
            .as_ref()
            .and_then(|item| match Entry::from_item(item) {
                Ok(Some(Entry::Notice(notice)))
                    if notice.turn == Some(turn)
                        && notice.text.starts_with(launch_refused::NEVER_RUN) =>
                {
                    Some(notice.text)
                }
                _ => None,
            });
        // Older ends have the refusal notice but no saved launch evidence. The
        // journal can tell whether any attempt had actually run before that refusal.
        let proved = match (end.never_ran, marker) {
            (Some(proved), _) => proved,
            (None, Some(marker)) if notice.is_some() => {
                self.recorder.never_ran_before(turn, marker.seq)?
            }
            _ => false,
        };
        if !proved {
            return Ok(None);
        }
        Ok(
            clarp_kernel::requests::unrun_reason(&end.status, false, notice.as_deref())
                .map(str::to_owned),
        )
    }

    /// Where one of the agent's turns stands, by its number: what tells whether a token given
    /// to that turn still names the agent. Two keyed reads, never a scan: the turn that runs,
    /// and the row that ended this one.
    pub fn standing_of(&self, turn: u64) -> Result<Standing, ActorError> {
        let live = self.recorder.agent().live().map(|live| live.id().0);
        if live == Some(turn) {
            return Ok(Standing::Live);
        }
        Ok(match self.turn_end(turn)? {
            Some(end) => Standing::Ended {
                at_ms: end.ended_at_ms,
            },
            None => Standing::Unknown,
        })
    }

    /// Whether the turn answers another agent: that agent's id, empty for a peer Host's.
    /// `None`: the user's turn. One look by key.
    pub fn mark(&self, turn: u64) -> Result<Option<String>, ActorError> {
        conversation::mark_of(self.recorder.log(), turn)
    }

    /// How many notes the turn left after its message, read from the notes alone.
    fn notes_since(&self, turn: TurnId, message_seq: Seq) -> Result<u32, ActorError> {
        let mut after = message_seq;
        let mut count = 0;
        loop {
            let items =
                self.recorder
                    .log()
                    .read_after(after, Kinds::only(kind::AGENT_NOTE), 256)?;
            let Some(last) = items.last() else {
                return Ok(count);
            };
            after = last.seq;
            let ours = items
                .iter()
                .filter(|item| item.turn == Some(turn.0))
                .count();
            count += u32::try_from(ours).unwrap_or(u32::MAX);
        }
    }

    /// The trace of this turn, as its rows carry it, when it is the agent's running turn now
    /// (starting, running, or between two attempts after a dropped connection, as the Python
    /// Host's release owner ruled at his merge of PR 470): `None` for a turn that does not run
    /// (one that ended, one that waits for an account, or another), and the empty text for a
    /// running turn whose message came without one.
    pub fn running_trace(&self, turn: u64) -> Result<Option<String>, ActorError> {
        let message_seq = match self.recorder.agent().live() {
            Some(Turn::Starting(live)) if live.id.0 == turn => live.message_seq,
            Some(Turn::Running(live)) if live.id.0 == turn => live.message_seq,
            // Between two attempts after one that passed (a dropped connection): the same turn
            // goes on in a moment. Not one that waits for an account: it makes no progress.
            Some(Turn::Parked(live)) if live.id.0 == turn && !live.wait.is_for_an_account() => {
                live.message_seq
            }
            // The turn of the agent's fork runs as well, beside the agent's own.
            _ => return Ok(self.fork_trace(turn)),
        };
        let message = self.message_at(message_seq)?;
        Ok(Some(message.trace_id.unwrap_or_default()))
    }

    /// What the agent last finished for one of those `asked_by` names (by the contract's
    /// word for who began a turn), when none of them wrote to it since: the message that
    /// began that turn and the row that closed it, which says how and when it ended.
    ///
    /// It is the turn that answers the newest message of one of them in the conversation,
    /// and only where that turn ran to its end with something said, no earlier than
    /// `since_ms`. A newer message of theirs that waits its turn, is being answered or was
    /// not answered to the end is what they wrote since, and then there is nothing. Nor is
    /// there anything of a conversation that ended when the agent was started again.
    pub fn last_finished_for(
        &self,
        asked_by: impl Fn(&str) -> bool,
        since_ms: i64,
    ) -> Result<Option<(Versioned, Versioned)>, ActorError> {
        // What one of them wrote and the agent has not come to yet, they wrote since.
        let mut waiting = self.recorder.agent().waiting();
        if waiting.any(|queued| asked_by(queued.origin.name())) {
            return Ok(None);
        }
        let log = self.recorder.log();
        // How the turn that answers a message ended, once it has.
        let ended = |item: &Item| match item.turn {
            Some(turn) => self.turn_end(turn),
            None => Ok(None),
        };
        let floor = self.recorder.floor();
        let mut before = Seq::MAX;
        loop {
            let page = log.read_before(before, Kinds::only(kind::MESSAGE), MESSAGES_AT_A_TIME)?;
            let Some(oldest) = page.first() else {
                return Ok(None);
            };
            before = oldest.seq;
            for item in page.iter().rev() {
                if item.seq <= floor {
                    return Ok(None);
                }
                let message: Message = serde_json::from_slice(&item.body).map_err(|error| {
                    ActorError::Corrupt(format!(
                        "the message at {} cannot be read: {error}",
                        item.seq
                    ))
                })?;
                if !asked_by(message.origin.name()) {
                    // A message enters a conversation when its turn starts, after the
                    // turn before it has ended: what stands before one that entered so
                    // long ago ended longer ago still, and need not be read.
                    if item.ts_ms < since_ms {
                        return Ok(None);
                    }
                    continue;
                }
                // A message taken into another turn's prompt is answered by that turn.
                let end = match ended(item)? {
                    Some(end) => Some(end),
                    None => match self.gathered_into(item)? {
                        Some(into) => self.turn_end(into)?,
                        None => None,
                    },
                };
                let Some(end) = end else {
                    return Ok(None);
                };
                if end.status != "completed" || end.ended_at_ms < since_ms {
                    return Ok(None);
                }
                let asked = conversation::one(log, &message.id)?;
                let answer = conversation::one(log, &end.closes)?;
                let said = |answer: &Versioned| matches!(answer.entry, Entry::Reply(_));
                return Ok(asked.zip(answer.filter(said)));
            }
        }
    }

    /// The turn a message's row was taken into with the message that turn began for: the
    /// reservation (`Join` with `together`) is written in the same append, a few events before
    /// its row (its read, and what the read did, stand between). None for every other row.
    fn gathered_into(&self, row: &Item) -> Result<Option<u64>, ActorError> {
        let Some(turn) = row.turn else {
            return Ok(None);
        };
        let receipts =
            self.recorder
                .log()
                .read_before(row.seq, Kinds::only(kind::AGENT_EVENT), 8)?;
        Ok(receipts.iter().find_map(|receipt| {
            match serde_json::from_slice::<AgentEvent>(&receipt.body) {
                Ok(AgentEvent::Joined { turn: joined, join })
                    if joined.0 == turn && join.together =>
                {
                    Some(join.into.0)
                }
                _ => None,
            }
        }))
    }

    fn turn_end(&self, turn: u64) -> Result<Option<TurnEnd>, ActorError> {
        let Some(stored) = self.recorder.log().find(&format!("t-{turn}"))? else {
            return Ok(None);
        };
        match Entry::from_item(&stored) {
            Ok(Some(Entry::TurnEnd(end))) => Ok(Some(end)),
            Ok(_) => Ok(None),
            Err(error) => Err(ActorError::Corrupt(format!(
                "the end of turn {turn} cannot be read: {error}"
            ))),
        }
    }

    /// Where the queue stands right now.
    pub fn queue_state(&self) -> QueueState {
        let agent = self.recorder.agent();
        let (waiting, listed) = self.recorder.queue_depths();
        QueueState {
            waiting,
            listed,
            paused: agent.is_paused(),
            revision: agent.queue_revision(),
            steerable: self.steerable && agent.live().is_some(),
        }
    }

    /// The messages that wait, in the order they will run.
    pub fn queue(&self) -> Result<Vec<Waiting>, ActorError> {
        self.recorder
            .unshown_waiting()
            .map(|queued| {
                self.queue_message(
                    queued.id,
                    queued.message_seq,
                    queued.accepted_at_ms,
                    queued.admission,
                )
            })
            .collect()
    }

    pub fn experience_window(
        &self,
        since: i64,
        now: i64,
    ) -> Result<clarp_kernel::experience::Window, ActorError> {
        Ok(self.recorder.experience_window(since, now)?)
    }

    /// The item a user can edit or withdraw while it is waiting.
    pub fn queue_item(&self, turn: TurnId) -> Result<Option<Waiting>, ActorError> {
        self.recorder
            .unshown_waiting()
            .find(|queued| queued.id == turn)
            .map(|queued| {
                self.queue_message(
                    queued.id,
                    queued.message_seq,
                    queued.accepted_at_ms,
                    queued.admission,
                )
            })
            .transpose()
    }

    fn queue_message(
        &self,
        turn: TurnId,
        message_seq: Seq,
        accepted_at_ms: i64,
        admission: Admission,
    ) -> Result<Waiting, ActorError> {
        let agent = self.recorder.agent();
        let status = if agent.joins().contains_key(&turn) {
            // The follow-up belongs to the running turn until its echo writes the row.
            QueueItemStatus::Started
        } else if agent
            .selected_takeover()
            .is_some_and(|selected| selected.into == turn)
        {
            QueueItemStatus::Claimed
        } else {
            QueueItemStatus::Queued
        };
        let message = self.message_at(message_seq)?;
        // What a turn that runs now does not take goes with the user's other waiting messages
        // once it is over (`together`). The queue hint is for ordinary messages. A call's
        // utterances are told as read together only once the start has checked the call boundary.
        let read_together = status == QueueItemStatus::Queued
            && agent.live().is_some()
            && agent
                .waiting()
                .find(|queued| queued.id == turn)
                .is_some_and(|queued| agent.goes_together(queued))
            && !message.in_call()
            && self.mark(turn.0)?.is_none();
        Ok(Waiting {
            read_together,
            ..Waiting::from_message(&message, turn, accepted_at_ms, admission, status)
        })
    }

    /// The sender stored on the message that opened the live turn.
    pub fn live_sender_agent_id(&self, turn: TurnId) -> Option<&str> {
        self.live
            .as_ref()
            .filter(|live| live.turn == turn)?
            .sender_agent_id
            .as_deref()
    }

    /// The message a turn that ended answered.
    pub fn message_of(&self, turn: &Settled) -> Result<Message, ActorError> {
        self.message_at(turn.message_seq)
    }

    /// Whether a turn that ended carried the user's word (a front desk's relay of it): known
    /// of the last turn that ended, and false of any other.
    pub fn carried_user_word(&self, turn: &Settled) -> bool {
        let agent = self.recorder.agent();
        agent.last().is_some_and(|last| last.id == turn.id) && agent.last_carried_user_word()
    }

    /// What changed of the user sends' delivery since this was last asked: the message ids a
    /// client is told may have changed (`delivery-updated`), each once. What can change no
    /// more and is older than a week is let go.
    pub fn take_deliveries(&mut self, now_ms: i64) -> Result<Vec<String>, ActorError> {
        let changed = self.recorder.take_deliveries();
        let mut told = Vec::new();
        for send in changed {
            let turn = send.turn;
            let names = if self.deliveries.message_id(turn).is_some() {
                None
            } else {
                self.send_names(send.message_seq)?
            };
            if self.deliveries.changed(send, names)
                && let Some(id) = self.deliveries.message_id(turn)
            {
                told.push(id);
            }
        }
        // Each launch of a shown send's tool is told, as the Python Host tells it after a spawn.
        for turn in self.recorder.take_launched() {
            if let Some(id) = self.deliveries.message_id(turn) {
                told.push(id);
            }
        }
        let ledger = self.recorder.agent().deliveries();
        self.deliveries
            .forget_before(now_ms - deliveries::KEPT_FOR_MS, |turn| ledger.holds(turn));
        Ok(told)
    }

    /// The delivery fields of a `GET /log` answer: the user rows of `turns` are given theirs,
    /// and the fields of the answer are returned. Nothing of the log is read.
    pub fn delivery(
        &self,
        turns: &mut [serde_json::Value],
        query: &clarp_kernel::delivery::Query,
        scope: &clarp_kernel::delivery::Scope,
    ) -> serde_json::Map<String, serde_json::Value> {
        let agent_id = &self.profile.agent_id;
        let generation = self.recorder.agent().user_stop_generation();
        let feed = self.deliveries.feed(agent_id, generation);
        clarp_kernel::delivery::answer(&feed, scope, turns, query, |trace| {
            self.deliveries.receipt(agent_id, trace)
        })
    }

    /// How many sends' delivery the actor holds.
    pub fn held_deliveries(&self) -> usize {
        self.deliveries.len()
    }

    /// The client's id and the trace of the message a send answers; nothing for a message no
    /// app named, or the opening of a call.
    fn send_names(&self, message_seq: Seq) -> Result<Option<(String, String)>, ActorError> {
        let message = self.message_at(message_seq)?;
        if opening_message(&message) {
            return Ok(None);
        }
        Ok(deliveries::names(
            message.told_id(),
            message.trace_id.as_deref(),
        ))
    }

    /// The message the log holds at this position.
    fn message_at(&self, message_seq: Seq) -> Result<Message, ActorError> {
        message_at(self.recorder.log(), message_seq)
    }

    fn drafts(&self) -> &[Draft] {
        self.live
            .as_ref()
            .map_or(&[], |live| live.drafts.as_slice())
    }
}

/// Adds to a live turn's `error` the failure as every app draws it (feature
/// `turn_error_explained`): its `reason`, `message` and `detail` stay for the apps that read
/// only them.
pub(crate) fn explain_into(
    error: &mut serde_json::Value,
    failure: &clarp_kernel::turn_error::Failure<'_>,
) {
    if let (Some(error), serde_json::Value::Object(more)) = (
        error.as_object_mut(),
        clarp_kernel::turn_error::explained(failure),
    ) {
        for (key, value) in more {
            if key != "detail" {
                error.insert(key, value);
            }
        }
    }
}

fn message_at(log: &dyn AgentLog, message_seq: Seq) -> Result<Message, ActorError> {
    read_message_at(log, message_seq)
}

fn read_message_at<T: serde::de::DeserializeOwned>(
    log: &dyn AgentLog,
    message_seq: Seq,
) -> Result<T, ActorError> {
    let stored = log
        .read_after(message_seq.saturating_sub(1), Kinds::ALL, 1)?
        .into_iter()
        .next()
        .filter(|item| {
            item.seq == message_seq
                && matches!(
                    item.kind,
                    kind::MESSAGE | kind::WAITING | kind::NATIVE_GOAL_ATTEMPT
                )
        })
        .ok_or_else(|| {
            ActorError::Corrupt(format!(
                "a turn answers the message at {message_seq}, and the log has none there"
            ))
        })?;
    serde_json::from_slice(&stored.body).map_err(|error| {
        ActorError::Corrupt(format!(
            "the message at {message_seq} cannot be read: {error}"
        ))
    })
}

impl Actor {
    /// The newest `limit` things of the conversation, as a chat opens.
    pub fn tail(&self, limit: usize) -> Result<Page, ActorError> {
        self.tail_of(limit, Which::All)
    }

    /// How a chat is read: as a helper's (`which` says so, from the agent's role now), or as one
    /// that was ever read as a helper's. The first read as a helper's marks the chat so, once
    /// and for good: the turns other agents gave it stay its conversation when its role changes,
    /// so a row that entered that view never leaves it.
    ///
    /// The read never fails for the mark: one that cannot be read or written now is read as
    /// absent, and written at a later read.
    pub fn chat_of(&mut self, which: Which, now_ms: i64) -> Which {
        if !matches!(which, Which::Chat { .. }) {
            return which;
        }
        let marked = self.helper_chat_marked();
        if which.is_helper_chat() && !marked {
            let mut batch = self.recorder.batch();
            batch.item(
                NewItem::new(kind::HELPER_CHAT, now_ms, Vec::new()).keyed(kind::HELPER_CHAT_KEY),
            );
            // A mark not written now is written at a later read: this one goes on without it.
            let _ = batch.commit();
        }
        which.of_helper(which.is_helper_chat() || marked)
    }

    /// How a chat is read, as [`Actor::chat_of`] reads it, without marking it: what a glance
    /// answers (issue 935). The mark is written by the actor's own first read.
    pub fn chat_read(&self, which: Which) -> Which {
        if !matches!(which, Which::Chat { .. }) {
            return which;
        }
        which.of_helper(which.is_helper_chat() || self.helper_chat_marked())
    }

    /// Whether the chat was once read as a helper's.
    fn helper_chat_marked(&self) -> bool {
        self.recorder
            .log()
            .find(kind::HELPER_CHAT_KEY)
            .ok()
            .flatten()
            .is_some_and(|item| item.kind == kind::HELPER_CHAT)
    }

    /// The newest `limit` things a reader asks for.
    pub fn tail_of(&self, limit: usize, which: Which) -> Result<Page, ActorError> {
        let page = conversation::tail(
            self.recorder.log(),
            self.drafts(),
            self.span(),
            limit,
            which,
        )?;
        self.with_sessions(page)
    }

    /// The newest `limit` things the agent's log has of any of its conversations, also of
    /// those that ended when it was started again. What a list of chats shows of an agent
    /// is the last thing that was said: an agent that was started again shows it until
    /// something is said in its new conversation.
    pub fn tail_of_any(&self, limit: usize, which: Which) -> Result<Page, ActorError> {
        let whole = conversation::Span {
            floor: 0,
            head_revision: self.head_revision(),
            imported_anchors: Some(&self.imported_anchors),
            anchor_cache: Some(&self.anchor_cache),
        };
        conversation::tail(self.recorder.log(), self.drafts(), whole, limit, which)
    }

    pub fn visible_previews(
        &self,
        candidate: impl Fn(&Entry) -> bool,
        limit: usize,
    ) -> Result<(Option<Versioned>, Option<Versioned>), ActorError> {
        conversation::visible_previews(self.recorder.log(), self.drafts(), candidate, limit)
    }

    /// Up to `limit` things that are newer than `revision`, as a client catches up.
    pub fn after(&self, revision: u64, limit: usize) -> Result<Page, ActorError> {
        self.after_of(revision, limit, Which::All)
    }

    /// The revision the conversation had at a time: what is newer than it is what was
    /// written after that time ([`conversation::revision_at`]).
    pub fn revision_at(&self, ts_ms: i64) -> Result<u64, ActorError> {
        conversation::revision_at(self.recorder.log(), self.span(), ts_ms)
    }

    /// What was said in the conversation before the message of this id, the oldest first,
    /// each with whether the user said it: as much of its end as a record that is carried
    /// into a new conversation can hold ([`told::restored`]), and no more is read.
    fn said_before(&self, own: &str) -> Result<Vec<(bool, String)>, ActorError> {
        const AT_A_TIME: usize = 200;
        let mut said: Vec<(bool, String)> = Vec::new(); // the newest first
        let mut held = 0;
        let mut page = Some(self.tail_of(AT_A_TIME, Which::All)?);
        while let Some(rows) = page.take() {
            for row in rows.entries.iter().rev() {
                let (by_user, text) = match &row.entry {
                    Entry::Message(message) if message.id != own => (true, message.text.clone()),
                    Entry::Reply(reply) => (false, reply.text.clone()),
                    Entry::Imported(brought) => {
                        let text = brought.row["text"].as_str().unwrap_or_default().to_string();
                        match brought.row["role"].as_str() {
                            Some("user") => (true, text),
                            Some("assistant") => (false, text),
                            _ => continue,
                        }
                    }
                    _ => continue,
                };
                held += text.chars().count().min(told::RESTORED_OF_ONE);
                said.push((by_user, text));
            }
            let oldest = rows.entries.first().map(|row| row.entry.id().to_string());
            if held < told::RESTORED_MOST
                && rows.has_more
                && let Some(oldest) = oldest
            {
                page = self.before_of(&oldest, AT_A_TIME, Which::All)?;
            }
        }
        said.reverse();
        Ok(said)
    }

    /// Up to `limit` things a reader asks for that are newer than `revision`.
    pub fn after_of(&self, revision: u64, limit: usize, which: Which) -> Result<Page, ActorError> {
        let page = conversation::after(
            self.recorder.log(),
            revision,
            self.drafts(),
            self.span(),
            limit,
            which,
        )?;
        self.with_sessions(page)
    }

    /// The agent's background jobs.
    pub fn jobs(&self) -> &JobBook {
        &self.jobs
    }

    /// Carries out what a worker, a person or the Host asks of a background job. `revision`
    /// is the number the change gets if it is one. The inner error is a command that makes
    /// no sense; a command that changes nothing is not an error.
    pub fn job(
        &mut self,
        command: JobCommand,
        now_ms: i64,
        mut revision: impl FnMut() -> u64,
    ) -> Result<(Result<JobChange, JobRefusal>, Outputs), ActorError> {
        let registered = matches!(command, JobCommand::Register { .. });
        let mut change = match self.jobs.decide(command, now_ms, revision()) {
            Ok(change) => change,
            Err(refusal) => return Ok((Err(refusal), Outputs::default())),
        };
        let mut out = Outputs::default();
        if let Some(record) = &mut change.record {
            let mut invalidated = Vec::new();
            if registered {
                let previous = self.jobs.get(&record.job.id).map(|j| &j.metadata);
                for metadata in std::iter::once(&record.job.metadata).chain(previous) {
                    let (Some("claude"), Some(native), Some(tool)) = (
                        metadata["provider"].as_str(),
                        metadata["native_session_id"].as_str(),
                        metadata["tool_use_id"].as_str(),
                    ) else {
                        continue;
                    };
                    let id =
                        clarp_kernel::provider_tasks::job_id(&self.profile.agent_id, native, tool);
                    if let Some(job) = self.jobs.get(&id).filter(|j| j.provider_owned()) {
                        let mut job = job.clone();
                        job.revision = record.job.revision;
                        record.job.revision = revision();
                        invalidated.push(JobRecord {
                            job,
                            at_ms: now_ms,
                            note: "Display projection changed; native task lifecycle unchanged"
                                .into(),
                            timeline: true,
                        });
                    }
                }
                change.job = Some(record.job.clone());
            }
            let mut batch = self.recorder.batch();
            for entry in invalidated.iter().chain(std::iter::once(&*record)) {
                batch.item(record_item(
                    kind::JOB,
                    format!("j-{}", entry.job.id),
                    entry,
                    now_ms,
                )?);
            }
            batch.commit()?;
            for entry in invalidated.iter().chain(std::iter::once(&*record)) {
                self.jobs.apply(entry);
                self.remember_job_event(entry);
            }
            out.changed.jobs = true;
        }
        if let Some(beat) = &change.beat {
            // Not written, but shown: how long ago a job was heard from is read off it.
            self.jobs.beat(beat);
            out.changed.jobs = true;
        }
        Ok((Ok(change), out))
    }

    fn remember_job_event(&mut self, record: &JobRecord) {
        if record.timeline || !record.job.provider_owned() {
            self.job_events.push(JobEvent {
                id: record.job.id.clone(),
                revision: record.job.revision,
                at: record.at_ms,
            });
        }
    }
    pub fn take_job_events(&mut self) -> Vec<JobEvent> {
        std::mem::take(&mut self.job_events)
    }

    /// The agent's goals and plans.
    pub fn goals(&self) -> &GoalBook {
        &self.goals
    }

    /// What the agent made for its user and what it asks its user.
    pub fn artifacts(&self) -> &ArtifactBook {
        &self.artifacts
    }

    /// The files the agent published.
    pub fn media(&self) -> &MediaBook {
        &self.media
    }

    /// The lines the agent says aloud.
    pub fn speech(&self) -> &SpeechBook {
        &self.speech
    }

    /// Writes lines as they stand now, and takes them into the book.
    fn write_lines(&mut self, lines: &[Spoken], now_ms: i64) -> Result<(), ActorError> {
        if lines.is_empty() {
            return Ok(());
        }
        let mut batch = self.recorder.batch();
        for line in lines {
            batch.item(record_item(kind::LINE, line.id.clone(), line, now_ms)?);
        }
        batch.commit()?;
        for line in lines {
            self.speech.apply(line);
        }
        Ok(())
    }

    /// An engine takes the line that is spoken next. `None`: nothing of this agent's is to
    /// be spoken now, because nothing waits or because a line of its is being spoken.
    pub fn claim_line(&mut self, now_ms: i64) -> Result<Option<Spoken>, ActorError> {
        self.speech.forget_before(now_ms - KEPT_FOR_MS);
        let taken = self
            .speech
            .next()
            .and_then(|line| line.claimed(now_ms).ok());
        if let Some(line) = &taken {
            self.write_lines(std::slice::from_ref(line), now_ms)?;
        }
        Ok(taken)
    }

    /// A spoken line answers the owner if its durable reply says so. This also
    /// reads lines kept before the current Host version, without reprojecting a chat.
    pub fn line_answers_owner(&self, line: &Spoken) -> bool {
        let Some(item) = self.recorder.log().find(&line.reply).ok().flatten() else {
            return false;
        };
        matches!(Entry::from_item(&item), Ok(Some(Entry::Reply(reply)))
            if reply.turn == line.turn && reply.origin.is_user_send())
    }

    /// The line an engine took has a clip: its number on this Host and its file, the
    /// engine and the voice that are asked first, and the number of the event the clip was
    /// announced with. `None`: the agent has no such line being spoken without a clip.
    pub fn line_begun(
        &mut self,
        id: &str,
        clip: (u64, &str),
        asked: (&str, &str),
        event_id: Option<u64>,
        now_ms: i64,
    ) -> Result<Option<Spoken>, ActorError> {
        let line = self.speech.get(id);
        let begun = line.and_then(|line| line.begun(clip, asked, event_id).ok());
        if let Some(line) = &begun {
            self.write_lines(std::slice::from_ref(line), now_ms)?;
        }
        Ok(begun)
    }

    /// The one who took a line is done with it: the clip it made of it is whole, or the
    /// line was not spoken, or not all of it, and why. `clip` is the clip it made, or none.
    /// `None`: the agent has no such line being spoken with that clip.
    pub fn line_ended(
        &mut self,
        id: &str,
        clip: Option<u64>,
        outcome: Result<Said<'_>, &str>,
        now_ms: i64,
    ) -> Result<Option<Spoken>, ActorError> {
        let line = self.speech.get(id);
        let ended = line.and_then(|line| line.ended(clip, outcome, now_ms).ok());
        if let Some(line) = &ended {
            self.write_lines(std::slice::from_ref(line), now_ms)?;
        }
        Ok(ended)
    }

    /// A clip that was held back is announced to the apps with the event of this number.
    /// Answers whether the agent has that clip.
    pub fn line_announced(
        &mut self,
        clip_id: u64,
        (event_id, across): (u64, bool),
        now_ms: i64,
    ) -> Result<bool, ActorError> {
        let Some(line) = self.speech.by_clip(clip_id) else {
            return Ok(false);
        };
        let announced = line.announced(event_id, across);
        self.write_lines(std::slice::from_ref(&announced), now_ms)?;
        Ok(true)
    }

    /// Copies playback receipts after the lines already waiting or being spoken.
    /// The caller projects only playback state over the actor's current lines.
    pub fn mirror_playback(
        &mut self,
        project: impl FnMut(&Spoken) -> Option<Spoken>,
        now_ms: i64,
    ) -> Result<bool, ActorError> {
        let lines = self.speech.lines();
        if lines
            .iter()
            .any(|line| matches!(line.state, LineState::Queued | LineState::Speaking))
        {
            return Ok(false);
        }
        let copied: Vec<_> = lines.iter().filter_map(project).collect();
        self.write_lines(&copied, now_ms)?;
        Ok(true)
    }

    /// The lines that still wait are taken back: nothing more of what was said is spoken.
    /// Answers how many there were.
    pub fn drop_lines(&mut self, now_ms: i64) -> Result<usize, ActorError> {
        let waiting = self.speech.waiting();
        let dropped: Vec<Spoken> = waiting
            .filter_map(|line| line.dropped(now_ms).ok())
            .collect();
        self.write_lines(&dropped, now_ms)?;
        Ok(dropped.len())
    }

    fn open_goal_ledger(&mut self, now: i64) -> Result<(), ActorError> {
        if self.recorder.log().find("ledger/installed")?.is_some() {
            return Ok(());
        }
        let plans: Vec<_> = self
            .goals
            .plans()
            .filter(|p| p.goal.is_some())
            .map(|p| p.plan_id.clone())
            .collect();
        for id in plans {
            // A tail and corrected summary are committed together. A crash
            // between plans resumes without relabelling any existing events.
            if goal_ledger::has_plan(self.recorder.log(), &id)? {
                continue;
            }
            let plan = self
                .goals
                .plan(&id)
                .ok_or_else(|| ActorError::Corrupt("missing legacy plan".into()))?;
            let events = ledger::legacy(plan);
            let mut change = GoalChange {
                plan: plan.clone(),
                documents: Vec::new(),
            };
            change.plan.event_count = events.len() as i64;
            change.plan.last_event_at = events.iter().map(|e| e.at).max();
            let mut items = Vec::new();
            let baseline =
                goal_ledger::stage(self.recorder.log(), &id, events, 0, 0, now, &mut items)?;
            let mut record = self.goals.record(&change, now);
            record.import_keeper_cursor(plan, None, baseline);
            items.push(record_item(kind::GOAL, format!("g-{id}"), &record, now)?);
            let mut batch = self.recorder.batch();
            for item in items {
                batch.item(item);
            }
            batch.commit()?;
            self.goals.apply(&record);
        }
        // Avoid adding any log item merely for opening a brand-new agent.
        if self.goals.plans().any(|p| p.goal.is_some()) {
            let mut batch = self.recorder.batch();
            batch.item(record_item(
                kind::GOAL_LEDGER,
                "ledger/installed".into(),
                &true,
                now,
            )?);
            batch.commit()?;
        }
        Ok(())
    }

    pub fn goal_events(
        &self,
        plan: &str,
        after: i64,
        limit: usize,
    ) -> Result<(Vec<LedgerEvent>, bool), ActorError> {
        goal_ledger::page(self.recorder.log(), plan, after, limit)
    }

    pub fn next_goal_event_id(&self) -> Result<i64, ActorError> {
        goal_ledger::next_id(self.recorder.log())
    }

    pub fn validate_goal_import(
        &self,
        plans: &[(String, &[LedgerEvent])],
    ) -> Result<(), ActorError> {
        goal_ledger::check_import(self.recorder.log(), plans)
    }

    /// Writes what was decided on the agent's books, all of it in one append, and takes it.
    pub fn keep(&mut self, kept: &Kept<'_>, now_ms: i64) -> Result<Outputs, ActorError> {
        let mut written = self.written(kept, now_ms)?;
        let mut out = Outputs::default();
        let mut batch = self.recorder.batch();
        for item in std::mem::take(&mut written.items) {
            batch.item(item);
        }
        batch.commit()?;
        self.take_written(&written, &mut out);
        Ok(out)
    }

    /// What the log is to keep of changes to the books.
    fn written(&self, kept: &Kept<'_>, now_ms: i64) -> Result<Written, ActorError> {
        let mut goal = kept.goal.map(|change| self.goals.record(change, now_ms));
        let artifacts: Vec<ArtifactRecord> = kept
            .artifacts
            .iter()
            .map(|artifact| ArtifactBook::record(artifact, now_ms))
            .collect();
        let mut items = Vec::new();
        if let Some(change) = kept.goal {
            let plan = &change.plan;
            let (mut events, imported) = match kept.imported_events {
                Some(imports) => (imports.to_vec(), imports.len()),
                None if kept.subgoal_event.is_some() => {
                    (kept.subgoal_event.into_iter().cloned().collect(), 0)
                }
                None if matches!(kept.author, Author::Legacy) => (ledger::legacy(plan), 0),
                None => (
                    ledger::changes(self.goals.plan(&plan.plan_id), plan, kept.author)
                        .into_iter()
                        .map(|(_, e)| e)
                        .collect(),
                    0,
                ),
            };
            if let Some(source) = kept.entry_source {
                events.push(ledger::entry_marker(plan, source, &events, now_ms));
            }
            if let Some(record) = goal
                .as_mut()
                .filter(|_| kept.imported_events.is_some() || matches!(kept.author, Author::Legacy))
            {
                record.accounting = Some(
                    events
                        .iter()
                        .filter_map(clarp_kernel::goals::bookkeeping::accounting_row)
                        .collect(),
                );
                record.event_count = i64::try_from(events.len())
                    .map_err(|_| ActorError::Corrupt("too many imported goal events".into()))?;
                record.last_event_at = events.iter().map(|e| e.at).max();
                if events.is_empty() && plan.goal.is_some() {
                    // An explicitly empty incoming ledger must stay empty after a restart.
                    goal_ledger::mark_empty(&plan.plan_id, now_ms, &mut items)?;
                }
            }
            let last = goal_ledger::stage(
                self.recorder.log(),
                &plan.plan_id,
                events,
                imported,
                kept.import_high,
                now_ms,
                &mut items,
            )?;
            if let Some(record) = goal
                .as_mut()
                .filter(|_| matches!(kept.author, Author::Legacy) || kept.imported_events.is_some())
            {
                // For an entry into an existing owner the entry marker is new, even
                // when all the source history has already been seen by its keeper.
                let baseline = last - i64::from(kept.entry_source.is_some());
                record.import_keeper_cursor(plan, kept.imported_events, baseline);
            }
        }
        if let Some(record) = &goal {
            let key = format!("g-{}", record.plan_id);
            items.push(record_item(kind::GOAL, key, record, now_ms)?);
        }
        if let Some((delegation, requested)) = kept.applied_cursor {
            items.push(goal_ledger::cursor(
                self.recorder.log(),
                delegation,
                requested,
                now_ms,
                &items,
            )?);
        }
        for record in &artifacts {
            let key = format!("a-{}", record.artifact.artifact_id);
            items.push(record_item(kind::ARTIFACT, key, record, now_ms)?);
        }
        for asset in kept.media {
            let key = format!("m-{}", asset.asset_id);
            items.push(record_item(kind::MEDIA, key, asset, now_ms)?);
        }
        Ok(Written {
            items,
            goal,
            artifacts,
            media: kept.media.to_vec(),
        })
    }

    /// Takes into the books what is in the log now.
    fn take_written(&mut self, written: &Written, out: &mut Outputs) {
        if let Some(record) = &written.goal {
            self.goals.apply(record);
            out.changed.goals = true;
        }
        for record in &written.artifacts {
            self.artifacts.apply(record);
            out.changed.artifacts = true;
        }
        for asset in &written.media {
            self.media.apply(asset);
            out.changed.media = true;
        }
    }

    /// Counts every running job as heard from now: after the machine slept, what was not
    /// heard meanwhile says nothing about the workers.
    pub fn jobs_heard_at(&mut self, now_ms: i64) {
        self.jobs.heard_at(now_ms);
    }

    /// A job's timeline: the newest `limit` of its changes, oldest first.
    pub fn job_timeline(&self, id: &str, limit: usize) -> Result<Vec<JobRecord>, ActorError> {
        if limit == 0 {
            return Ok(Vec::new());
        }
        // Use the key index for direct `JOB` records and the single-kind index for
        // `PROVIDER_JOBS`, avoiding a full-table scan across `kind BETWEEN 300 AND 399`.
        let key = format!("j-{id}");
        let mut merged: Vec<(Seq, usize, JobRecord)> = Vec::new();
        for item in self
            .recorder
            .log()
            .with_key_prefix(&key, Kinds::only(kind::JOB))?
        {
            if item.kind != kind::JOB || item.key.as_deref() != Some(key.as_str()) {
                continue;
            }
            let record: JobRecord = serde_json::from_slice(&item.body).map_err(|error| {
                ActorError::Corrupt(format!(
                    "log item {} is not the job record its kind says: {error}",
                    item.seq
                ))
            })?;
            if record.timeline {
                merged.push((item.seq, 0, record));
            }
        }
        if merged.len() > limit {
            let excess = merged.len() - limit;
            merged.drain(..excess);
        }
        let mut provider_found = 0usize;
        let mut before = Seq::MAX;
        while provider_found < limit {
            let page = self.recorder.log().read_before(
                before,
                Kinds::only(kind::PROVIDER_JOBS),
                BOOK_REPLAY_WINDOW,
            )?;
            let Some(first) = page.first() else { break };
            let done = page.len() < BOOK_REPLAY_WINDOW;
            before = first.seq;
            for item in page.iter().rev() {
                let entry: clarp_kernel::provider_tasks::JournalEntry =
                    serde_json::from_slice(&item.body)
                        .map_err(|e| ActorError::Corrupt(e.to_string()))?;
                for (idx, record) in entry.records.into_iter().enumerate().rev() {
                    if record.timeline && record.job.id == id {
                        merged.push((item.seq, idx, record));
                        provider_found += 1;
                        if provider_found >= limit {
                            break;
                        }
                    }
                }
                if provider_found >= limit {
                    break;
                }
            }
            if done {
                break;
            }
        }
        merged.sort_by_key(|a| std::cmp::Reverse((a.0, a.1)));
        merged.truncate(limit);
        merged.reverse();
        Ok(merged.into_iter().map(|(_, _, record)| record).collect())
    }

    /// The stored row with this id, as it is now.
    pub fn row(&self, id: &str) -> Result<Option<Versioned>, ActorError> {
        conversation::one(self.recorder.log(), id)
    }

    /// The `limit` things before the one with this id, as a chat scrolls back. `None` when the
    /// conversation has no such thing.
    pub fn before(&self, id: &str, limit: usize) -> Result<Option<Page>, ActorError> {
        self.before_of(id, limit, Which::All)
    }

    /// The `limit` things a reader asks for before the one with this id.
    pub fn before_of(
        &self,
        id: &str,
        limit: usize,
        which: Which,
    ) -> Result<Option<Page>, ActorError> {
        let Some(item) = self.recorder.log().find(id)? else {
            return Ok(None);
        };
        let page = conversation::older(
            self.recorder.log(),
            item.seq,
            &[],
            self.span(),
            limit,
            which,
        )?;
        self.with_sessions(page).map(Some)
    }

    /// Takes a message for the agent. When this returns, the message is in the log.
    pub fn send(
        &mut self,
        message: &Message,
        admission: Admission,
        now_ms: i64,
    ) -> Result<(Sent, Outputs), ActorError> {
        self.take(
            message,
            admission,
            Vec::new(),
            None,
            &Marks::default(),
            now_ms,
        )
    }

    /// Takes a message for the agent as the Host decided it at the send: another agent's
    /// (its turn is marked so, in the same item as its acceptance) or the user's, and with a
    /// trace its caller named, which must be no other message's. A send again of the same
    /// message (the same id, sender and origin) is the same message.
    pub fn send_marked(
        &mut self,
        message: &Message,
        admission: Admission,
        reservation: Option<serde_json::Value>,
        marks: &Marks,
        now_ms: i64,
    ) -> Result<Result<(Sent, Outputs), TraceTaken>, ActorError> {
        let relay = marks.user_word && marks.coordination.is_some();
        let trace_named = marks.trace_named;
        let mut with = Vec::new();
        let mut revealed = None;
        if (trace_named || relay)
            && let Some(owner) = self.trace_owner(message.trace_id.as_deref())?
            && owner != trace_owner_of(message)
        {
            // Only a verified relay can add a new message to an earlier coordination
            // trace. The trace's first message remains its owner.
            let prior = if relay {
                self.relay_trace_owner(&owner)?
            } else {
                None
            };
            if let Some((turn, first)) = prior {
                if self.recorder.log().find(&message.id)?.is_none() {
                    with = conversation::loosen_from(self.recorder.log(), turn, first, now_ms)?;
                    revealed = (!with.is_empty()).then_some(turn);
                }
            } else if trace_named {
                return Ok(Err(TraceTaken));
            }
        }
        // Show this turn for good if it cannot leave a note at acceptance, even if
        // a later key or backend change allows notes from new turns.
        let marks = Marks {
            coordination: if self.profile.hides_coordination || marks.user_word {
                marks.coordination.clone()
            } else {
                None
            },
            trace_named: marks.trace_named,
            user_word: marks.user_word,
            wait_for_turn: marks.wait_for_turn,
        };
        let (sent, mut out) = self.take(message, admission, with, reservation, &marks, now_ms)?;
        if !sent.duplicate
            && let Some(turn) = revealed
        {
            out.changed.conversation = true;
            if self.recorder.agent().live().map(Turn::id) == Some(turn) {
                self.shown_events.extend(
                    self.shown
                        .set_turn_audience(clarp_kernel::coordination::USER, now_ms),
                );
            }
        }
        Ok(Ok((sent, out)))
    }

    fn relay_trace_owner(
        &self,
        owner: &TraceOwner,
    ) -> Result<Option<(TurnId, Option<Seq>)>, ActorError> {
        let log = self.recorder.log();
        let Some(row) = log.find(&owner.id)? else {
            return Ok(None);
        };
        let Some(turn) = row
            .turn
            .filter(|_| matches!(row.kind, kind::MESSAGE | kind::WAITING))
        else {
            return Ok(None);
        };
        let first = (row.kind == kind::MESSAGE).then_some(row.seq);
        Ok(conversation::original_mark(log, turn)?.map(|_| (TurnId(turn), first)))
    }

    /// Whether a send of this message with a trace its caller named would be refused for it
    /// ([`Actor::send_marked`]): the trace is another message's. Read only: what a Host checks
    /// of an agent it cannot write to yet (issue 935).
    pub fn named_trace_taken(&self, message: &Message) -> Result<bool, ActorError> {
        Ok(self
            .trace_owner(message.trace_id.as_deref())?
            .is_some_and(|owner| owner != trace_owner_of(message)))
    }

    /// Whether the log has this message (by its id) already.
    pub fn has_message(&self, id: &str) -> Result<bool, ActorError> {
        Ok(self.recorder.log().find(id)?.is_some())
    }

    /// The message a trace belongs to, by one look by key.
    fn trace_owner(&self, trace: Option<&str>) -> Result<Option<TraceOwner>, ActorError> {
        let Some(trace) = trace.filter(|trace| !trace.is_empty()) else {
            return Ok(None);
        };
        let Some(stored) = self.recorder.log().find(&trace_key(trace))? else {
            return Ok(None);
        };
        serde_json::from_slice(&stored.body)
            .map(Some)
            .map_err(|error| ActorError::Corrupt(format!("log item {}: {error}", stored.seq)))
    }

    /// File the Host's opening reservation in the same message as the
    /// assigned turn, so a crash cannot turn a matching client id into proof.
    pub fn send_for_opening(
        &mut self,
        message: &Message,
        admission: Admission,
        reservation: serde_json::Value,
        now_ms: i64,
    ) -> Result<(Sent, Outputs), ActorError> {
        self.take(
            message,
            admission,
            Vec::new(),
            Some(reservation),
            &Marks::default(),
            now_ms,
        )
    }

    /// Tells the agent something of the Host's own, and writes what belongs with it in the
    /// same append: a goal's record of the wake it is, a request's mark that its answer was
    /// told. So there is never a message without its record, nor a record of a message that
    /// was not sent.
    pub fn keep_with(
        &mut self,
        kept: &Kept<'_>,
        message: &Message,
        admission: Admission,
        marks: &Marks,
        now_ms: i64,
    ) -> Result<(Sent, Outputs), ActorError> {
        let mut written = self.written(kept, now_ms)?;
        let items = std::mem::take(&mut written.items);
        let (sent, mut out) = self.take(message, admission, items, None, marks, now_ms)?;
        if sent.duplicate {
            // The message is there already; what belongs with it has still to be written.
            return Ok((sent, self.keep(kept, now_ms)?));
        }
        self.take_written(&written, &mut out);
        Ok((sent, out))
    }

    /// Takes a message, and writes `with` with it.
    fn take(
        &mut self,
        message: &Message,
        admission: Admission,
        mut with: Vec<NewItem>,
        reservation: Option<serde_json::Value>,
        marks: &Marks,
        now_ms: i64,
    ) -> Result<(Sent, Outputs), ActorError> {
        self.require_here()?;
        // The first message of a trace owns it: a send that names it later is found by key.
        if let Some(trace) = message
            .trace_id
            .as_deref()
            .filter(|trace| !trace.is_empty())
            && self.recorder.log().find(&message.id)?.is_none()
            && self.trace_owner(Some(trace))?.is_none()
        {
            let owner = serde_json::to_vec(&trace_owner_of(message)).map_err(|error| {
                ActorError::Corrupt(format!("a trace could not be written: {error}"))
            })?;
            with.push(NewItem::new(kind::TRACE, now_ms, owner).keyed(trace_key(trace)));
        }
        let encoded = if reservation.is_some() || marks.wait_for_turn {
            serde_json::to_value(message).and_then(|mut row| {
                if let Some(reservation) = reservation {
                    row["_call_opening"] = reservation;
                }
                if marks.wait_for_turn {
                    row["_wait_for_turn"] = true.into();
                }
                serde_json::to_vec(&row)
            })
        } else {
            serde_json::to_vec(message)
        };
        let body = encoded.map_err(|error| {
            ActorError::Corrupt(format!("a message could not be written: {error}"))
        })?;
        let accepted = self.recorder.accept_message_with(
            Incoming {
                key: Some(message.id.clone()),
                body,
                origin: message.origin.clone(),
                admission,
                coordination: marks.coordination.clone(),
                user_word: marks.user_word,
            },
            with,
            now_ms,
        )?;
        let mut out = Outputs::default();
        if accepted.duplicate {
            let sent = Sent {
                message_seq: accepted.message_seq,
                turn: None,
                queued: false,
                duplicate: true,
                queue: self.queue_state(),
                while_busy: None,
            };
            return Ok((sent, out));
        }
        let started = accepted.effects.iter().any(
            |effect| matches!(effect, Effect::StartTurn { turn, .. } if Some(*turn) == accepted.turn),
        );
        self.unstored_changes = 0;
        out.changed = Changed {
            conversation: accepted.entered,
            status: !accepted.effects.is_empty(),
            queue: !started,
            ..Changed::default()
        };
        self.carry_out(accepted.effects, &mut out, now_ms)?;
        // A send of a user, an agent or the Oracle asks for the agent again: a turn that waits
        // because its launch was refused is tried at once, on a count begun anew (R121,
        // `clear_recovery_backoff`). It is still the agent's turn: the send waits behind it.
        let asks_again = matches!(message.origin.name(), "user" | "agent" | "oracle");
        let waits_on_refusal = matches!(self.recorder.agent().live(),
            Some(Turn::Parked(parked)) if self.r121_wait(parked));
        if asks_again && waits_on_refusal {
            self.refused = None;
            let again = self.retry(now_ms)?;
            out.actions.extend(again.actions);
            out.changed.status |= again.changed.status;
        }
        let sent = Sent {
            message_seq: accepted.message_seq,
            turn: accepted.turn,
            queued: !started,
            duplicate: false,
            queue: self.queue_state(),
            while_busy: None,
        };
        Ok((sent, out))
    }

    /// Takes over the conversation an agent had on another Host: its rows as that Host served
    /// them, and the tool's session to continue. Everything arrives in one write or not at all.
    /// Only an agent that has no history here can be taken over; the inner error says so.
    pub fn import(
        &mut self,
        from: &str,
        backend_session: Option<String>,
        rows: Vec<ImportedRow>,
        now_ms: i64,
    ) -> Result<(Result<usize, String>, Outputs), ActorError> {
        let adopt = Command::Adopt {
            from: from.to_string(),
            backend_session,
        };
        self.begin_with(adopt, rows, now_ms)
    }

    /// Begins with a session the agent's tool kept on this machine: what was said in it, as
    /// rows read from the tool's own transcript, and the session to continue. In one write or
    /// not at all, and only for an agent that has no history here.
    pub fn take_up(
        &mut self,
        session: &str,
        mut rows: Vec<ImportedRow>,
        now_ms: i64,
    ) -> Result<(Result<usize, String>, Outputs), ActorError> {
        for row in &mut rows {
            if row.row["role"] == "user"
                && let Some(text) = row.row["text"]
                    .as_str()
                    .and_then(clarp_kernel::teams::runtime::strip_prompt_context)
            {
                row.row["text"] = text.into();
            }
        }
        let take = Command::TakeUp {
            backend_session: session.to_string(),
        };
        self.begin_with(take, rows, now_ms)
    }

    /// Writes the rows an agent begins with and what says where they came from, together.
    fn begin_with(
        &mut self,
        how: Command,
        rows: Vec<ImportedRow>,
        now_ms: i64,
    ) -> Result<(Result<usize, String>, Outputs), ActorError> {
        if self.recorder.last_seq() != 0 {
            let refusal = "the agent already has a history on this Host".to_string();
            return Ok((Err(refusal), Outputs::default()));
        }
        let count = rows.len();
        // The adopted runtime starts here. Older launches in its existing
        // transcript cannot create new jobs for this agent.
        let binding = if self.backend_id() == "claude" {
            match &how {
                Command::TakeUp { backend_session }
                | Command::Adopt {
                    backend_session: Some(backend_session),
                    ..
                } => Some(clarp_kernel::provider_tasks::JournalEntry {
                    native: backend_session.clone(),
                    session: clarp_kernel::provider_tasks::Session {
                        revision: 1,
                        bound_at: now_ms,
                        cwd: self.profile.cwd.to_string_lossy().into_owned(),
                        ..Default::default()
                    },
                    records: Vec::new(),
                }),
                _ => None,
            }
        } else {
            None
        };
        let hold = matches!(&how, Command::Adopt { .. });
        let mut batch = self.recorder.batch();
        for row in rows {
            let ts_ms = row.ts_ms;
            let piece = Entry::Imported(Imported {
                id: row.id,
                row: row.row,
            });
            batch.item(written(&piece, ts_ms)?);
        }
        if let Err(refusal) = batch.command(how, now_ms) {
            return Ok((Err(refusal.to_string()), Outputs::default()));
        }
        if hold {
            // The conversation and its move hold become durable together.
            batch
                .command(
                    Command::Stop {
                        by: Control::by(clarp_kernel::agent::IMPORT),
                    },
                    now_ms,
                )
                .map_err(JournalError::Refused)?;
        }
        if let Some(entry) = &binding {
            batch.item(NewItem::new(
                kind::PROVIDER_JOBS,
                now_ms,
                serde_json::to_vec(entry).map_err(|e| ActorError::Corrupt(e.to_string()))?,
            ));
        }
        batch.commit()?;
        if let Some(entry) = binding {
            self.provider_sessions.insert(entry.native, entry.session);
        }
        self.primed = None;
        self.unstored_changes = 0;
        let out = Outputs {
            changed: Changed {
                conversation: true,
                status: true,
                queue: hold,
                ..Changed::default()
            },
            ..Outputs::default()
        };
        Ok((Ok(count), out))
    }

    /// The Host says something in the conversation that belongs to no turn, quietly: that the
    /// agent was asked into a call, put on hold, that the call ended. A notice is written
    /// once, under its id. Answers whether it was written now.
    pub fn note(
        &mut self,
        id: &str,
        text: &str,
        now_ms: i64,
    ) -> Result<(bool, Outputs), ActorError> {
        if id.is_empty() || text.trim().is_empty() || self.row(id)?.is_some() {
            return Ok((false, Outputs::default()));
        }
        // The Host's row on a change of the agent's backend is told as that.
        let code = if id.starts_with(TRANSIT_ROW) {
            Notice::TRANSIT
        } else {
            Notice::SYSTEM
        };
        let notice = Entry::Notice(Notice {
            id: id.to_string(),
            turn: None,
            code: code.to_string(),
            text: text.to_string(),
            trace_id: None,
            kind: None,
        });
        let mut batch = self.recorder.batch();
        batch.item(written(&notice, now_ms)?);
        batch.commit()?;
        let out = Outputs {
            changed: Changed {
                conversation: true,
                ..Changed::default()
            },
            ..Outputs::default()
        };
        Ok((true, out))
    }

    /// Leaves a note for the user from the turn `turn` of the agent, under the row id `id`
    /// (`note-<agent>-<note id>`): a row of the conversation in the turn's trace, always shown.
    /// Only while that turn runs ([`Actor::running_trace`]). A note the agent has under the id
    /// already is the same note when its words are the same, and refused otherwise. Nothing
    /// of the conversation is read but by key: the turn's state, and the id.
    pub fn leave_note(
        &mut self,
        turn: u64,
        id: &str,
        text: &str,
        now_ms: i64,
    ) -> Result<(Noted, Outputs), ActorError> {
        let Some(trace) = self.running_trace(turn)? else {
            return Ok((Noted::NotRunning, Outputs::default()));
        };
        if let Some(stored) = self.recorder.log().find(id)? {
            let again = match Entry::from_item(&stored)
                .map_err(|error| ActorError::Corrupt(format!("log item {}: {error}", stored.seq)))?
            {
                Some(Entry::Note(note)) if note.text == text => Noted::Again {
                    id: id.to_string(),
                    trace_id: note.trace_id.unwrap_or_default(),
                },
                _ => Noted::OtherWords,
            };
            return Ok((again, Outputs::default()));
        }
        let note = Entry::Note(AgentNote {
            id: id.to_string(),
            turn,
            text: text.to_string(),
            trace_id: Some(trace.clone()).filter(|trace| !trace.is_empty()),
        });
        let mut batch = self.recorder.batch();
        batch.item(written(&note, now_ms)?);
        batch.commit()?;
        self.unstored_changes = 0;
        self.turn_notes = (turn, notes_of(self.turn_notes, TurnId(turn)) + 1);
        // A turn for another agent that the user wrote into is the user's until a note answers
        // them: what it says after is the agents' again, shown neither in the conversation nor
        // while it is written (rule FU).
        if self.recorder.agent().live().map(Turn::id) == Some(TurnId(turn))
            && conversation::split_by_the_user(self.recorder.log(), turn)?
        {
            let events = self
                .shown
                .set_turn_audience(clarp_kernel::coordination::AGENTS, now_ms);
            self.shown_events.extend(events);
        }
        let out = Outputs {
            changed: Changed {
                conversation: true,
                ..Changed::default()
            },
            ..Outputs::default()
        };
        Ok((
            Noted::Written {
                id: id.to_string(),
                trace_id: trace,
            },
            out,
        ))
    }

    /// Ends the live turn and holds the mailbox, as this actor's claim and for no reason given.
    /// Returns how many turns were told to end.
    pub fn stop(&mut self, by: &str, now_ms: i64) -> Result<(u32, Outputs), ActorError> {
        self.stop_as(Control::by(by), now_ms)
    }

    /// A turn that nothing runs is looked for and given back, and a note of who and why is kept
    /// on the agent's state. Nothing is ended, and nothing that waits is held or let go.
    pub fn repair(&mut self, by: Control, now_ms: i64) -> Result<Outputs, ActorError> {
        self.recorder.handle(Command::Repair { by }, now_ms)?;
        Ok(Outputs {
            changed: Changed {
                status: true,
                ..Changed::default()
            },
            ..Outputs::default()
        })
    }

    /// Ends the live turn and holds the mailbox: who asks it, and why. Returns how many turns
    /// were told to end.
    pub fn stop_as(&mut self, by: Control, now_ms: i64) -> Result<(u32, Outputs), ActorError> {
        self.stop_with(by, false, now_ms)
    }

    /// The user's non-deferred Stop also gives its already waiting messages their turn.
    pub fn stop_and_start_waiting(
        &mut self,
        by: Control,
        now_ms: i64,
    ) -> Result<(u32, Outputs), ActorError> {
        self.stop_with(by, true, now_ms)
    }

    fn stop_with(
        &mut self,
        by: Control,
        start_waiting: bool,
        now_ms: i64,
    ) -> Result<(u32, Outputs), ActorError> {
        let silenced = by.is_the_users();
        let command = if start_waiting {
            Command::StopAndStartWaiting { by }
        } else {
            Command::Stop { by }
        };
        let conversation_before = self.recorder.conversation_seq();
        // A turn that waits between two attempts has no process to end: the Stop settles it
        // at once, and the end that a process's ending would have written is written here.
        let parked = match self.recorder.agent().live() {
            Some(Turn::Parked(parked)) => Some((parked.id, parked.message_seq)),
            _ => None,
        };
        let parked = match parked {
            Some((turn, message_seq)) => {
                let message = self.message_at(message_seq)?;
                let live = self.live.as_ref().filter(|live| live.turn == turn);
                let mut facts = live.map(LiveTurn::facts).unwrap_or_default();
                facts.trace_id = message.trace_id;
                facts.notes = notes_of(self.turn_notes, turn);
                let closes = live.map_or(message.id, |live| live.last_row.clone());
                Some((turn, closes, facts))
            }
            None => None,
        };
        let mut batch = self.recorder.batch();
        batch
            .command(command, now_ms)
            .map_err(JournalError::Refused)?;
        let mut settled_parked = false;
        if let Some((turn, closes, facts)) = parked
            && let Some(end) = closing(&mut batch, turn, &closes, facts)
        {
            batch.item(written(&end, now_ms)?);
            settled_parked = true;
        }
        let committed = batch.commit()?;
        if settled_parked {
            self.unstored_changes = 0;
            self.held_for_an_account = false;
            self.forget_live();
        }
        let stop_released_waiting = committed
            .events
            .iter()
            .any(|event| matches!(event, AgentEvent::StopReleasedWaiting { .. }));
        let effects = committed.effects;
        self.say_owed_compaction()?;
        let told = effects
            .iter()
            .filter(|effect| matches!(effect, Effect::StopTurn { .. }))
            .count();
        let mut out = Outputs {
            changed: Changed {
                conversation: self.recorder.conversation_seq() != conversation_before,
                status: true,
                queue: true,
                stop_released_waiting,
                ..Changed::default()
            },
            ..Outputs::default()
        };
        self.carry_out(effects, &mut out, now_ms)?;
        // A process whose turn is over for the user and still runs is ended too: the turn it
        // was stays as it ended.
        self.stop_lingering(&mut out, now_ms);
        // Only the user's own Stop means "be quiet": the rest of what the agent had to say is
        // not spoken. An agent that stops another orchestrates; what was about to be said is
        // still the user's to hear.
        if silenced {
            out.changed.speech = self.drop_lines(now_ms)? > 0;
        }
        Ok((u32::try_from(told).unwrap_or(u32::MAX), out))
    }

    /// Starts the agent again: its next turn begins a conversation with its tool, and its
    /// conversation, as it is read, begins anew: empty, but for what waits its turn and was
    /// said already. Answers `false`, with nothing changed, while a turn of the agent runs:
    /// whoever starts an agent again stops that turn first.
    pub fn start_again(&mut self, now_ms: i64) -> Result<(bool, Outputs), ActorError> {
        let Some(moved) = self.recorder.start_again(now_ms)? else {
            return Ok((false, Outputs::default()));
        };
        // Nothing of the conversation that ended is shown any more. What the agent last
        // said stays what a list of chats shows of it, until it says something new. How
        // full its tool's conversation was and which model answered in it were said of the
        // conversation that ended: the new one has no such word yet.
        self.shown_revision = 0;
        self.remembered.context_tokens = None;
        self.remembered.answered_by = None;
        let out = Outputs {
            changed: Changed {
                status: true,
                queue: moved > 0,
                ..Changed::default()
            },
            ..Outputs::default()
        };
        Ok((true, out))
    }

    /// Holds dispatch during a backend switch without changing the user's queue pause.
    pub fn hold_for_transit(&mut self, held: bool, now_ms: i64) -> Result<Outputs, ActorError> {
        self.recorder.hold_for_transit(held);
        if !held {
            return self.run_waiting(now_ms);
        }
        let mut out = Outputs::default();
        if let Some(Turn::Parked(waiting)) = self.recorder.agent().live()
            && waiting.wait.is_for_an_account()
            && !waiting.ran
            && self.recorder.agent().transit_resume().is_none()
        {
            let turn = waiting.id;
            out.absorb(self.hold_unsent(turn, Command::HoldUnsentForTransit { turn }, now_ms)?);
        }
        Ok(out)
    }

    pub fn run_waiting(&mut self, now_ms: i64) -> Result<Outputs, ActorError> {
        if self.transit_resume_pending() || self.recorder.agent().checkpointed_for_transit() {
            return self.retry(now_ms);
        }
        if self.recorder.agent().live().is_some()
            || self.recorder.agent().waiting().next().is_none()
        {
            return Ok(Outputs::default());
        }
        self.asked(Command::RunWaiting, now_ms).map(|(_, out)| out)
    }

    pub fn transit_holds_queue(&self) -> bool {
        self.recorder.transit_held()
    }

    pub fn transit_resume_pending(&self) -> bool {
        self.recorder.agent().transit_resume().is_some()
    }

    /// What stands in the way of changing the agent's tool: whether a turn runs, and how many
    /// messages wait. `None`: nothing.
    pub fn busy_for_change(&self) -> Option<(bool, usize)> {
        let agent = self.recorder.agent();
        let live = agent.live().is_some()
            && !(self.recorder.transit_held() && agent.parked_for_transit().is_some());
        let waiting = agent.waiting().count();
        (live || waiting > 0 && !self.recorder.transit_held()).then_some((live, waiting))
    }

    /// The tools the agent's log last changed it from and to, since it was last started again.
    pub fn changed_tool(&self) -> Option<(String, String)> {
        self.recorder
            .agent()
            .changed()
            .map(|(from, to)| (from.to_string(), to.to_string()))
    }

    pub fn changed_tool_selection(&self) -> Option<&clarp_kernel::agent::ToolSelection> {
        self.recorder.agent().changed_selection()
    }

    /// What was said in the agent's conversation (since it was last started again), the
    /// oldest first: the user's words and the agent's answers, each with when, and with each
    /// answer the tools it used and what they gave back as the Host kept it. Thinking is not
    /// in it. Of a long conversation the newest part is read, until `most` signs are held and
    /// one more.
    pub fn said_so_far(
        &self,
        most: usize,
    ) -> Result<Vec<clarp_backend::transit::Said>, ActorError> {
        self.said_until(most, None)
    }

    /// [`Self::said_so_far`], without the message of the id `except` (the one a turn is for).
    fn said_until(
        &self,
        most: usize,
        except: Option<&str>,
    ) -> Result<Vec<clarp_backend::transit::Said>, ActorError> {
        use clarp_backend::transit::{Role, Said as Carried, Used};
        const AT_A_TIME: usize = 200;
        let mut said: Vec<Carried> = Vec::new(); // the newest first
        let mut held = 0usize;
        let mut page = Some(self.tail_of(AT_A_TIME, Which::All)?);
        while let Some(rows) = page.take() {
            for row in rows.entries.iter().rev() {
                if row.live {
                    continue;
                }
                let used = |calls: &[ToolCall]| -> Vec<Used> {
                    calls
                        .iter()
                        .map(|call| Used::recorded(call, row.session.clone()))
                        .collect()
                };
                let one = match &row.entry {
                    // The user's compaction is the tool's own command, said to the tool that
                    // had the conversation: nothing that was said in it.
                    Entry::Message(message) if matches!(&message.origin, Origin::Trigger { name } if name == COMPACTION) =>
                    {
                        continue;
                    }
                    Entry::Message(message) if Some(message.id.as_str()) == except => continue,
                    // What an agent about to move was asked, and what it answered: carried at
                    // the head of its new session, where it does not fit whole.
                    Entry::Message(Message { origin, .. }) | Entry::Reply(Reply { origin, .. })
                        if matches!(origin, Origin::Trigger { name } if name == TRANSIT_SUMMARY) =>
                    {
                        continue;
                    }
                    Entry::Message(message) => {
                        Carried::new(Role::User, message.text.clone(), row.ts_ms)
                    }
                    Entry::Reply(reply) => {
                        let mut one = Carried::new(Role::Assistant, reply.text.clone(), row.ts_ms);
                        one.tools = used(&row.tools);
                        one
                    }
                    // A call that is a row by itself: an answer of no words.
                    Entry::Tool(call) if call.reply.is_none() => {
                        let mut one = Carried::new(Role::Assistant, "", row.ts_ms);
                        one.tools = used(std::slice::from_ref(call));
                        one
                    }
                    Entry::Imported(brought) => {
                        let text = brought.row["text"].as_str().unwrap_or_default().to_string();
                        match brought.row["role"].as_str() {
                            Some("user") => Carried::new(Role::User, text, row.ts_ms),
                            Some("assistant") => Carried::new(Role::Assistant, text, row.ts_ms),
                            _ => continue,
                        }
                    }
                    _ => continue,
                };
                if one.text.trim().is_empty() && one.tools.is_empty() {
                    continue;
                }
                held += one.size();
                said.push(one);
            }
            let oldest = rows.entries.first().map(|row| row.entry.id().to_string());
            if held <= most
                && rows.has_more
                && let Some(oldest) = oldest
            {
                page = self.before_of(&oldest, AT_A_TIME, Which::All)?;
            }
        }
        said.reverse();
        // An answer of no words belongs to the answer before it, when one came just before:
        // its calls are that answer's.
        let mut joined: Vec<Carried> = Vec::with_capacity(said.len());
        for one in said {
            match joined.last_mut() {
                Some(last)
                    if one.role == Role::Assistant
                        && last.role == Role::Assistant
                        && one.text.trim().is_empty() =>
                {
                    last.tools.extend(one.tools);
                }
                _ => joined.push(one),
            }
        }
        Ok(joined)
    }

    /// The agent goes on with another tool, `backend`: the session of it its conversation was
    /// written as, or none, when its next turn is to begin one with the Host's record of it.
    /// `notice` is what its conversation says of the change, quietly, in the same write.
    /// The inner error is the agent's refusal: a turn runs, or messages wait.
    pub fn change_tool(
        &mut self,
        backend: &str,
        selection: clarp_kernel::agent::ToolSelection,
        backend_session: Option<String>,
        opening: Option<String>,
        notice: &str,
        now_ms: i64,
    ) -> Result<(Result<(), String>, Outputs), ActorError> {
        let from = self.backend_id().to_string();
        // A Claude session begins here: older launches in it cannot make jobs for this agent.
        let binding = backend_session
            .as_ref()
            .filter(|_| backend == "claude")
            .map(|native| clarp_kernel::provider_tasks::JournalEntry {
                native: native.clone(),
                session: clarp_kernel::provider_tasks::Session {
                    revision: 1,
                    bound_at: now_ms,
                    cwd: self.profile.cwd.to_string_lossy().into_owned(),
                    ..Default::default()
                },
                records: Vec::new(),
            });
        let mut batch = self.recorder.batch();
        let change = Command::ChangeTool {
            from,
            backend: backend.to_string(),
            selection: Some(selection),
            backend_session,
            opening,
        };
        if let Err(refusal) = batch.command(change, now_ms) {
            return Ok((Err(refusal.to_string()), Outputs::default()));
        }
        if !notice.trim().is_empty() {
            let said = Entry::Notice(Notice {
                id: format!("{TRANSIT_ROW}{now_ms}"),
                turn: None,
                code: Notice::TRANSIT.to_string(),
                text: notice.to_string(),
                trace_id: None,
                kind: None,
            });
            batch.item(written(&said, now_ms)?);
        }
        if let Some(entry) = &binding {
            batch.item(NewItem::new(
                kind::PROVIDER_JOBS,
                now_ms,
                serde_json::to_vec(entry).map_err(|e| ActorError::Corrupt(e.to_string()))?,
            ));
        }
        batch.commit()?;
        if let Some(entry) = binding {
            self.provider_sessions.insert(entry.native, entry.session);
        }
        // Which model answered, and how full the conversation was, were said of the tool the
        // agent left: its row says nothing of either until the new tool's first answer.
        self.remembered.answered_by = None;
        self.remembered.context_tokens = None;
        self.primed = None;
        let out = Outputs {
            changed: Changed {
                conversation: !notice.trim().is_empty(),
                status: true,
                ..Changed::default()
            },
            ..Outputs::default()
        };
        Ok((Ok(()), out))
    }

    /// Reads the contact's non-conversation durable records (goals, goal ledger, artifacts, and
    /// published media) in original log order so rotating `log.db` for a new or restored session
    /// keeps contact state intact.
    pub fn preserved_contact_items(&self) -> Result<Vec<NewItem>, ActorError> {
        const PAGE: usize = 512;
        let mut collected: Vec<(Seq, NewItem)> = Vec::new();
        for kinds in [
            kind::GOALS,
            Kinds::only(kind::GOAL_LEDGER),
            kind::ARTIFACTS,
            kind::PUBLISHED,
        ] {
            let mut after = 0;
            loop {
                let batch = self.recorder.log().read_after(after, kinds, PAGE)?;
                let Some(last) = batch.last() else {
                    break;
                };
                after = last.seq;
                for item in batch {
                    let mut preserved = NewItem::new(item.kind, item.ts_ms, item.body);
                    if let Some(key) = item.key {
                        preserved = preserved.keyed(key);
                    }
                    collected.push((item.seq, preserved));
                }
            }
        }
        collected.sort_by_key(|(seq, _)| *seq);
        Ok(collected.into_iter().map(|(_, item)| item).collect())
    }

    /// Seeds a freshly rotated session with compacted opening context (carried into the first turn
    /// on any backend, which starts a new native backend session) and an optional visible handoff
    /// notice row in the conversation.
    pub fn seed_compacted_context(
        &mut self,
        opening: &str,
        notice: Option<ImportedRow>,
        now_ms: i64,
    ) -> Result<Outputs, ActorError> {
        let backend = self.backend_id().to_string();
        let has_notice = notice.is_some();
        let mut batch = self.recorder.batch();
        if !opening.trim().is_empty() {
            let seed = Command::ChangeTool {
                from: backend.clone(),
                backend,
                selection: None,
                backend_session: None,
                opening: Some(opening.to_string()),
            };
            batch.command(seed, now_ms).map_err(JournalError::Refused)?;
        }
        if let Some(row) = notice {
            let ts_ms = row.ts_ms;
            let piece = Entry::Imported(Imported {
                id: row.id,
                row: row.row,
            });
            batch.item(written(&piece, ts_ms)?);
        }
        batch.commit()?;
        self.remembered.answered_by = None;
        self.remembered.context_tokens = None;
        self.primed = None;
        self.unstored_changes = 0;
        Ok(Outputs {
            changed: Changed {
                conversation: has_notice,
                status: true,
                ..Changed::default()
            },
            ..Outputs::default()
        })
    }

    /// Restores an archived session's rows into a freshly rotated log, binding `backend_session`
    /// when it is valid for the current backend or seeding `opening` carried context otherwise.
    pub fn restore_session(
        &mut self,
        rows: Vec<ImportedRow>,
        backend_session: Option<String>,
        opening: Option<String>,
        now_ms: i64,
    ) -> Result<Outputs, ActorError> {
        let has_rows = !rows.is_empty();
        let valid_session = backend_session.filter(|id| clarp_kernel::native_session_name(id));
        let binding = if self.backend_id() == "claude" {
            valid_session
                .as_ref()
                .map(|native| clarp_kernel::provider_tasks::JournalEntry {
                    native: native.clone(),
                    session: clarp_kernel::provider_tasks::Session {
                        revision: 1,
                        bound_at: now_ms,
                        cwd: self.profile.cwd.to_string_lossy().into_owned(),
                        ..Default::default()
                    },
                    records: Vec::new(),
                })
        } else {
            None
        };
        let backend = self.backend_id().to_string();
        let mut batch = self.recorder.batch();
        for row in rows {
            let ts_ms = row.ts_ms;
            let piece = Entry::Imported(Imported {
                id: row.id,
                row: row.row,
            });
            batch.item(written(&piece, ts_ms)?);
        }
        if let Some(session_id) = valid_session {
            batch
                .command(
                    Command::TakeUp {
                        backend_session: session_id,
                    },
                    now_ms,
                )
                .map_err(JournalError::Refused)?;
        } else if let Some(opening_text) = opening.filter(|text| !text.trim().is_empty()) {
            batch
                .command(
                    Command::ChangeTool {
                        from: backend.clone(),
                        backend,
                        selection: None,
                        backend_session: None,
                        opening: Some(opening_text),
                    },
                    now_ms,
                )
                .map_err(JournalError::Refused)?;
        }
        if let Some(entry) = &binding {
            batch.item(NewItem::new(
                kind::PROVIDER_JOBS,
                now_ms,
                serde_json::to_vec(entry).map_err(|e| ActorError::Corrupt(e.to_string()))?,
            ));
        }
        batch.commit()?;
        if let Some(entry) = binding {
            self.provider_sessions.insert(entry.native, entry.session);
        }
        self.remembered.answered_by = None;
        self.remembered.context_tokens = None;
        self.primed = None;
        self.unstored_changes = 0;
        Ok(Outputs {
            changed: Changed {
                conversation: has_rows,
                status: true,
                ..Changed::default()
            },
            ..Outputs::default()
        })
    }

    /// The agent says what it is busy with beyond its turns, or with an empty label, that it
    /// no longer is.
    pub fn label(&mut self, text: &str, now_ms: i64) -> Result<Outputs, ActorError> {
        let command = Command::Label {
            text: text.to_string(),
        };
        self.recorder.handle(command, now_ms)?;
        Ok(Outputs {
            changed: Changed {
                status: true,
                ..Changed::default()
            },
            ..Outputs::default()
        })
    }

    /// Takes back a label that outlived its time, if it is still the one set at `set_at_ms`.
    /// Returns whether it was taken back.
    pub fn retire_label(
        &mut self,
        set_at_ms: i64,
        now_ms: i64,
    ) -> Result<(bool, Outputs), ActorError> {
        let before = self.status().label_at_ms;
        self.recorder
            .handle(Command::RetireLabel { set_at_ms }, now_ms)?;
        let retired = before.is_some() && self.status().label_at_ms.is_none();
        let out = Outputs {
            changed: Changed {
                status: retired,
                ..Changed::default()
            },
            ..Outputs::default()
        };
        Ok((retired, out))
    }

    /// Lets a held mailbox run again. Returns whether it was held.
    pub fn resume(&mut self, by: &str, now_ms: i64) -> Result<(bool, Outputs), ActorError> {
        let command = Command::Resume { by: by.to_string() };
        self.asked(command, now_ms)
    }

    /// Takes a waiting message back. Returns whether it was waiting.
    pub fn withdraw(
        &mut self,
        turn: TurnId,
        by: &str,
        now_ms: i64,
    ) -> Result<(bool, Outputs), ActorError> {
        let command = Command::Withdraw {
            turn,
            by: by.to_string(),
        };
        self.asked(command, now_ms)
    }

    /// Changes the words of a message that waits outside the conversation. Its turn answers
    /// the new words; everything else about it stays: its id, its place, who sent it.
    /// `speak`, where it is given, replaces whether the message is answered aloud: the app
    /// says its current audio setting.
    pub fn reword(
        &mut self,
        turn: TurnId,
        text: &str,
        speak: Option<bool>,
        now_ms: i64,
    ) -> Result<(Reworded, Outputs), ActorError> {
        let unreadable = |error: serde_json::Error| JournalError::Encode(error.to_string());
        let anew = |kept: &[u8]| {
            let mut message: serde_json::Value =
                serde_json::from_slice(kept).map_err(unreadable)?;
            message["text"] = text.into();
            if let Some(speak) = speak {
                message["speak"] = speak.into();
            }
            serde_json::to_vec(&message).map_err(unreadable)
        };
        let reworded = self.recorder.reword(turn, anew, now_ms)?;
        let out = Outputs {
            changed: Changed {
                queue: reworded == Reworded::Done,
                ..Changed::default()
            },
            ..Outputs::default()
        };
        Ok((reworded, out))
    }

    /// Sends one waiting message now, whatever holds the mailbox: its user sends it by hand.
    /// The rest of what waits stays as it is, held where it was held.
    /// `speak`, where it is given, first replaces whether the message is answered aloud: the
    /// app says its current audio setting, which may differ from the one it was sent with.
    /// A message that cannot be changed any more (its row is in the conversation) keeps its
    /// own.
    pub fn send_now(
        &mut self,
        turn: TurnId,
        by: &str,
        speak: Option<bool>,
        now_ms: i64,
    ) -> Result<(ByHand, Outputs), ActorError> {
        let mut respoken = false;
        // What the message says already is not written again.
        let seq = self
            .recorder
            .agent()
            .waiting()
            .find(|waiting| waiting.id == turn);
        let seq = seq.map(|waiting| waiting.message_seq);
        let current = match seq {
            Some(seq) => Some(self.message_at(seq)?.speak),
            None => None,
        };
        let speak = speak.filter(|speak| current.is_some_and(|now| now != *speak));
        if let Some(speak) = speak {
            let unreadable = |error: serde_json::Error| JournalError::Encode(error.to_string());
            let anew = |kept: &[u8]| {
                let mut message: Message = serde_json::from_slice(kept).map_err(unreadable)?;
                message.speak = speak;
                serde_json::to_vec(&message).map_err(unreadable)
            };
            respoken = self.recorder.reword(turn, anew, now_ms)? == Reworded::Done;
        }
        let command = Command::SendNow {
            turn,
            by: by.to_string(),
        };
        let effects = match self.recorder.handle(command, now_ms) {
            Ok(effects) => effects,
            Err(JournalError::Refused(Refusal::AtWork)) => {
                // It waits on, as the app now says it is to be answered.
                let out = Outputs {
                    changed: Changed {
                        queue: respoken,
                        ..Changed::default()
                    },
                    ..Outputs::default()
                };
                return Ok((ByHand::AtWork, out));
            }
            Err(JournalError::Refused(_)) => return Ok((ByHand::NotWaiting, Outputs::default())),
            Err(error) => return Err(error.into()),
        };
        let mut out = Outputs {
            changed: Changed {
                conversation: false,
                status: !effects.is_empty(),
                queue: true,
                ..Changed::default()
            },
            ..Outputs::default()
        };
        self.carry_out(effects, &mut out, now_ms)?;
        Ok((ByHand::Sent, out))
    }

    /// The owner's waiting message takes over the running turn (issue 867): that turn ends as
    /// stopped for a newer message, as one said direct ends it (`owner_preempts`), and this one
    /// runs next. The queue is not held. Answered with the note to leave behind it where the
    /// cut turn was not a person's ([`Actor::owner_goes_first`]).
    pub fn take_over(
        &mut self,
        turn: TurnId,
        by: &str,
        now_ms: i64,
    ) -> Result<(TakenOver, Option<GoesFirst>, Outputs), ActorError> {
        let origin = self
            .recorder
            .agent()
            .waiting()
            .find(|waiting| waiting.id == turn)
            .map(|waiting| waiting.origin.clone());
        let goes = match &origin {
            Some(origin) => self.owner_goes_first(origin)?,
            None => None,
        };
        let command = Command::TakeOver {
            turn,
            by: by.to_string(),
        };
        let refused = |taken| Ok((taken, None, Outputs::default()));
        let effects = match self.recorder.handle(command, now_ms) {
            Ok(effects) => effects,
            Err(JournalError::Refused(Refusal::NotTheOwners(_))) => {
                return refused(TakenOver::NotTheOwners);
            }
            Err(JournalError::Refused(Refusal::Uncuttable)) => {
                return refused(TakenOver::Uncuttable);
            }
            Err(JournalError::Refused(Refusal::NoTurn)) => return refused(TakenOver::NoTurn),
            Err(JournalError::Refused(_)) => return refused(TakenOver::NotWaiting),
            Err(error) => return Err(error.into()),
        };
        let mut out = Outputs {
            changed: Changed {
                status: !effects.is_empty(),
                queue: true,
                ..Changed::default()
            },
            ..Outputs::default()
        };
        self.carry_out(effects, &mut out, now_ms)?;
        Ok((TakenOver::Done, goes, out))
    }

    /// Withdraws a queued answer and saves its reopened card in the same journal append.
    /// A refusal leaves both as they were.
    pub fn withdraw_with(
        &mut self,
        kept: &Kept<'_>,
        turn: TurnId,
        by: &str,
        now_ms: i64,
    ) -> Result<(bool, Outputs), ActorError> {
        let mut written = self.written(kept, now_ms)?;
        let mut batch = self.recorder.batch();
        let command = Command::Withdraw {
            turn,
            by: by.to_string(),
        };
        if batch.command(command, now_ms).is_err() {
            return Ok((false, Outputs::default()));
        }
        for item in std::mem::take(&mut written.items) {
            batch.item(item);
        }
        let effects = batch.commit()?.effects;
        let mut out = self.after_command(effects, now_ms)?;
        self.take_written(&written, &mut out);
        Ok((true, out))
    }

    /// A command a client asked for, which the agent may refuse. Returns whether it was done.
    fn asked(&mut self, command: Command, now_ms: i64) -> Result<(bool, Outputs), ActorError> {
        let effects = match self.recorder.handle(command, now_ms) {
            Ok(effects) => effects,
            Err(JournalError::Refused(_)) => return Ok((false, Outputs::default())),
            Err(error) => return Err(error.into()),
        };
        Ok((true, self.after_command(effects, now_ms)?))
    }

    fn after_command(&mut self, effects: Vec<Effect>, now_ms: i64) -> Result<Outputs, ActorError> {
        self.say_owed_compaction()?;
        let mut out = Outputs {
            changed: Changed {
                conversation: false,
                status: !effects.is_empty(),
                queue: true,
                ..Changed::default()
            },
            ..Outputs::default()
        };
        self.carry_out(effects, &mut out, now_ms)?;
        Ok(out)
    }

    /// Whether the actor follows this attempt of this turn. What is said of another attempt's
    /// shim is late news: that attempt is over, and its turn may be at its next one.
    fn follows(&self, turn: TurnId, attempt: u32) -> bool {
        self.live
            .as_ref()
            .is_some_and(|live| live.turn == turn && live.attempt == attempt)
    }

    /// The shim for this attempt of the turn could not be started.
    pub fn launch_failed(
        &mut self,
        turn: TurnId,
        attempt: u32,
        reason: &str,
        now_ms: i64,
    ) -> Result<Outputs, ActorError> {
        if self.fork_follows(turn, attempt) {
            return self.fork_gone(turn, attempt, reason, now_ms);
        }
        if !self.follows(turn, attempt) {
            return Ok(Outputs::default());
        }
        // Nothing was given to the tool: the turn is tried again, or ends with its sender told
        // (R121). An opening has a rule of its own, and a turn that is stopped ends. A turn
        // the Host refused for its provider, or whose agent's folder is gone, ends at once:
        // trying again would only be refused again until the agent is put right.
        let kind = failures::classify_error(reason);
        let starting = self.recorder.agent().stopping().is_none()
            && matches!(self.recorder.agent().live(), Some(Turn::Starting(start)) if start.id == turn)
            && self
                .live
                .as_ref()
                .is_some_and(|live| live.turn == turn && !live.opening);
        if starting && let Some(dir) = failures::missing_folder(reason) {
            self.never_run = Some(launch_refused::folder_missing_notice(dir));
        }
        let refusable =
            kind != failures::PROVIDER_MISMATCH && kind != failures::FOLDER_MISSING && starting;
        if refusable {
            let after = after_refusal(
                &mut self.refused,
                self.recorder.agent(),
                turn,
                NO_SHIM,
                reason,
                now_ms,
            );
            match after {
                AfterRefusal::Wait { until_ms } => {
                    let parked = Command::TurnParked {
                        turn,
                        wait: Wait::Retry {
                            until_ms,
                            resume: false,
                        },
                        kind: failures::NOT_STARTED.to_string(),
                        reason: reason.to_string(),
                    };
                    let mut out = Outputs::default();
                    let mut batch = self.recorder.batch();
                    if batch.command(parked, now_ms).is_ok() {
                        let effects = batch.commit()?.effects;
                        out.changed.status = true;
                        self.carry_out(effects, &mut out, now_ms)?;
                        return Ok(out);
                    }
                }
                AfterRefusal::End { notice } => self.never_run = Some(notice),
            }
        }
        let command = Command::StartFailed {
            turn,
            reason: reason.to_string(),
        };
        self.ended_outside_the_spool(turn, command, now_ms)
    }

    /// A call's opening whose shim could not be started in `tries` tries, each a growing pause
    /// apart (issue 769): the turn ends, and the caller is told why in the conversation the
    /// call shows. Nothing was given to the tool.
    pub fn opening_gave_up(
        &mut self,
        turn: TurnId,
        attempt: u32,
        tries: u32,
        reason: &str,
        now_ms: i64,
    ) -> Result<Outputs, ActorError> {
        if !self.follows(turn, attempt) {
            return Ok(Outputs::default());
        }
        if self
            .live
            .as_ref()
            .is_some_and(|live| live.turn == turn && live.opening)
        {
            self.never_run = Some(launch_refused::opening_notice(
                tries,
                reason,
                failures::missing_folder(reason),
            ));
        }
        let command = Command::StartFailed {
            turn,
            reason: reason.to_string(),
        };
        self.ended_outside_the_spool(turn, command, now_ms)
    }

    /// Nothing answers at the shim of this attempt of the turn any more.
    pub fn shim_gone(
        &mut self,
        turn: TurnId,
        attempt: u32,
        now_ms: i64,
    ) -> Result<Outputs, ActorError> {
        if self.fork_follows(turn, attempt) {
            let reason = "the fork's process is gone and did not say how it went";
            return self.fork_gone(turn, attempt, reason, now_ms);
        }
        let mut out = Outputs::default();
        if self.lingering_gone(turn, attempt, &mut out, now_ms)? {
            return Ok(out);
        }
        if !self.follows(turn, attempt) {
            return Ok(Outputs::default());
        }
        let command = Command::TurnEnded {
            turn,
            outcome: RunOutcome::Interrupted {
                reason: "the turn's process is gone and did not say how it went".to_string(),
            },
        };
        let mut out = self.ended_outside_the_spool(turn, command, now_ms)?;
        // Reading what the spool still held may have ended the turn at its end line: its
        // process is the one that is gone, and nothing waits for it any more.
        self.lingering_gone(turn, attempt, &mut out, now_ms)?;
        Ok(out)
    }

    /// Ends a turn on someone's word instead of the spool's. The spool is read first: if it does
    /// say how the turn went, that is what counts.
    fn ended_outside_the_spool(
        &mut self,
        turn: TurnId,
        command: Command,
        now_ms: i64,
    ) -> Result<Outputs, ActorError> {
        let mut out = Outputs::default();
        if self.live.as_ref().map(|live| live.turn) != Some(turn) {
            return Ok(out);
        }
        self.pump(&mut out, now_ms)?;
        if self.live.as_ref().map(|live| live.turn) != Some(turn) {
            return Ok(out);
        }
        // A turn between two attempts has no shim and no tool: what is said of the attempt
        // that is over is late news.
        if !self.recorder.agent().live().is_some_and(Turn::has_process) {
            return Ok(out);
        }
        if !steering::inactive_owner(self.recorder.agent())? {
            out.actions.push(Action::Follow {
                turn,
                attempt: self.attempt_of_live(turn),
                socket: self
                    .profile
                    .socket_path_of(turn, self.attempt_of_live(turn)),
            });
            return Ok(out);
        }
        // An attempt that was stopped for its account, and went without a word in its
        // spool: the turn waits for an account all the same, and the pool is told.
        if self.live.as_ref().is_some_and(|live| live.for_account)
            && self.recorder.agent().stopping().is_none()
        {
            let most = recovery::ACCOUNT_WAIT_MOST_MS + POOL_MARGIN_MS;
            let parked = Command::TurnParked {
                turn,
                wait: Wait::account(now_ms + most),
                kind: failures::USAGE_LIMIT.to_string(),
                reason: STOPPED_FOR_AN_ACCOUNT.to_string(),
            };
            let mut batch = self.recorder.batch();
            steering::recover_reads(
                &mut batch,
                self.backend.as_ref(),
                &self.profile.cwd,
                self.live
                    .as_ref()
                    .map(LiveTurn::open_rows)
                    .unwrap_or_default(),
                now_ms,
                &mut out,
            )?;
            if let Some(live) = self.live.as_mut() {
                live.steering.finish_read(&mut batch, now_ms)?;
            }
            if batch.command(parked, now_ms).is_ok() {
                let effects = batch.commit()?.effects;
                if let Some(live) = self.live.as_mut() {
                    live.for_account = false;
                    live.drafts.clear();
                    live.tools.clear();
                    live.calls.clear();
                }
                let events = self.shown.settle("interrupted", now_ms);
                self.shown_events.extend(events);
                out.changed.status = true;
                out.changed.conversation = true;
                self.carry_out(effects, &mut out, now_ms)?;
                if let Some(pool) = &self.pool {
                    pool.stopped(now_ms);
                }
                return Ok(out);
            }
        }
        // What the agent had written and nobody stored is kept: the user saw it.
        let unfinished = self.drafts().to_vec();
        let mut facts = self.live.as_ref().map(LiveTurn::facts).unwrap_or_default();
        facts.notes = notes_of(self.turn_notes, turn);
        let (message_id, origin) = self
            .live
            .as_ref()
            .map(|live| (live.message_id.clone(), live.origin.clone()))
            .unwrap_or_default();
        let name = turn_name(&message_id).to_string();
        let model = self.turn_model().unwrap_or_default();
        let mut closes = self
            .live
            .as_ref()
            .map(|live| live.last_row.clone())
            .unwrap_or_default();
        let (mut calls, first_written) = self
            .live
            .as_mut()
            .map(|live| {
                let first = std::mem::take(&mut live.first_written);
                (std::mem::take(&mut live.calls), first)
            })
            .unwrap_or_default();
        let was_stopping = self.recorder.agent().stopping().is_some();
        let was_stopped_by_shim = self.live.as_ref().is_some_and(|live| live.stopped_by_shim);
        let mut batch = self.recorder.batch();
        steering::recover_reads(
            &mut batch,
            self.backend.as_ref(),
            &self.profile.cwd,
            conversation::OpenRows {
                drafts: &unfinished,
                calls: &calls,
            },
            now_ms,
            &mut out,
        )?;
        let cut_seqs = Self::cut_short_seqs(batch.agent(), turn);
        if let Some(live) = self.live.as_mut() {
            live.steering.finish_read(&mut batch, now_ms)?;
        }
        for draft in unfinished {
            let piece = Entry::Reply(Reply {
                id: draft.id,
                turn: draft.turn,
                text: kept(draft.text, &draft.origin),
                trace_id: facts.trace_id.clone(),
                origin: draft.origin,
                ..Reply::default()
            });
            closes = piece.id().to_string();
            batch.item(written(&piece, now_ms)?);
        }
        // What is said of the end, and whether that row closes the turn.
        let told = match &command {
            _ if batch.agent().stopping().is_some() => None,
            Command::StartFailed { .. } if self.never_run.is_some() => {
                let text = self.never_run.take().unwrap_or_default();
                Some((
                    never_run(turn, &message_id, text, facts.trace_id.clone()),
                    false,
                ))
            }
            Command::StartFailed { reason, .. } => failure_marker(Failure {
                turn,
                message_id: &message_id,
                origin: &origin,
                kind: failures::NOT_STARTED,
                reason,
                model: &model,
                trace_id: facts.trace_id.clone(),
                resets: None,
            })
            .map(|marker| (marker, false)),
            Command::TurnEnded {
                outcome: RunOutcome::Interrupted { reason },
                ..
            } => {
                let trace = facts.trace_id.clone();
                let notice = ending_notice(turn, &name, "turn-interrupted", reason, trace);
                Some((notice, true))
            }
            _ => None,
        };
        if batch.command(command, now_ms).is_ok() {
            if let Some((notice, closing_row)) = &told {
                if *closing_row {
                    closes = notice.id().to_string();
                }
                batch.item(written(notice, now_ms)?);
            }
            if let Some(end) = closing(&mut batch, turn, &closes, facts) {
                cut_off(&mut batch, &mut calls, &first_written, &end, now_ms)?;
                batch.item(written(&end, now_ms)?);
            }
        }
        let effects = batch.commit()?.effects;
        self.unstored_changes = 0;
        self.never_run = None;
        self.forget_live();
        out.changed.status = true;
        out.changed.conversation = true;
        self.carry_out(effects, &mut out, now_ms)?;
        if let Some(note) =
            self.maybe_cut_short_note(turn, &origin, was_stopping, was_stopped_by_shim, &cut_seqs)?
        {
            out.cut_short = Some(note);
        }
        // The turn that started next may already have something in its spool.
        self.pump(&mut out, now_ms)?;
        Ok(out)
    }

    /// Collects the message sequences belonging to `turn` and every follow-up read into it
    /// (gathered messages, earlier parked attempts' read joins, and this attempt's read/settled
    /// joins), in order, before `TurnEnded` clears them (issue #863).
    fn cut_short_seqs(agent: &clarp_kernel::agent::Agent, turn: TurnId) -> Vec<u64> {
        let mut seqs = Vec::new();
        let mut push = |seq: u64| {
            if !seqs.contains(&seq) {
                seqs.push(seq);
            }
        };
        if let Some(live) = agent.live().filter(|live| live.id() == turn) {
            push(live.message_seq());
        }
        for one in agent.gathered(turn) {
            push(one.message_seq);
        }
        for &seq in agent.carried_joins() {
            push(seq);
        }
        for follow in agent.joins().values() {
            if follow.join.into == turn
                && matches!(
                    follow.stage,
                    clarp_kernel::steering::Stage::Read { .. }
                        | clarp_kernel::steering::Stage::Settled
                )
            {
                push(follow.message_seq);
            }
        }
        seqs
    }

    /// Builds ONE automated note to take up a turn cut short by a restart or external kill
    /// without answering (issue #863). Returns `None` when the user stopped the turn, when a
    /// newer user message already waits or ran, for a compaction/janitor/automated turn, or
    /// when the turn did not end interrupted.
    fn maybe_cut_short_note(
        &self,
        turn: TurnId,
        origin: &Origin,
        was_stopping: bool,
        was_stopped_by_shim: bool,
        seqs: &[u64],
    ) -> Result<Option<CutShort>, ActorError> {
        if was_stopping
            || was_stopped_by_shim
            || matches!(
                origin.name(),
                "heartbeat"
                    | "leader_tick"
                    | "watcher"
                    | "janitor"
                    | clarp_kernel::turn::COMPACTION
                    | clarp_kernel::turn::MADE_WAY
            )
        {
            return Ok(None);
        }
        let agent = self.recorder.agent();
        if agent.live().is_some() || agent.waiting().any(|w| w.origin.is_user_send()) {
            return Ok(None);
        }
        let interrupted = agent.last().is_some_and(|last| {
            last.id == turn
                && matches!(
                    &last.outcome,
                    Outcome::Interrupted { reason } if reason != clarp_kernel::agent_moves::MOVED
                )
        });
        if !interrupted || seqs.is_empty() {
            return Ok(None);
        }
        let mut texts = Vec::with_capacity(seqs.len());
        for &seq in seqs {
            if let Ok(message) = self.message_at(seq) {
                let trimmed = message.text.trim();
                if !trimmed.is_empty() {
                    texts.push(clarp_kernel::python::first(trimmed, 600).to_owned());
                }
            }
        }
        if texts.is_empty() {
            return Ok(None);
        }
        let text = if texts.len() == 1 {
            format!(
                "Your turn was cut short before it answered because its process ended \
                 unexpectedly. Take that work up again from where it stopped (check what you \
                 already did before repeating anything). The message said: \u{ab}{}\u{bb}",
                texts[0]
            )
        } else {
            let mut body = String::from(
                "Your turn was cut short before it answered because its process ended \
                 unexpectedly. Take these messages up again from where it stopped (check what \
                 you already did before repeating anything):",
            );
            body.push_str(&format!("\n- Original message: \u{ab}{}\u{bb}", texts[0]));
            for follow in &texts[1..] {
                body.push_str(&format!(
                    "\n- Message read into the turn: \u{ab}{follow}\u{bb}"
                ));
            }
            body
        };
        let coordination = self.mark(turn.0)?;
        Ok(Some(CutShort {
            coordination,
            note: Message {
                id: format!("u-cut-short-{}", turn.0),
                text,
                origin: Origin::Trigger {
                    name: MADE_WAY.to_owned(),
                },
                trace_id: Some(format!("cut-short-{}", turn.0)),
                unminted: true,
                ..Message::default()
            },
        }))
    }

    /// The silence of the running tool itself. An unlaunched, stopping or parked
    /// turn has no live tool on which to offer this remedy.
    pub fn running_silence_since(&self) -> Option<i64> {
        let Turn::Running(running) = self.recorder.agent().live()? else {
            return None;
        };
        let live = self
            .live
            .as_ref()
            .filter(|live| live.turn == running.id && !live.over)?;
        self.recorder
            .agent()
            .stopping()
            .is_none()
            .then(|| {
                live.last_output_ms
                    .filter(|at| *at > 0)
                    .unwrap_or(running.started_at_ms)
            })
            .filter(|at| *at > 0)
    }

    /// The live turn's spool may have grown.
    pub fn spool_changed(&mut self, now_ms: i64) -> Result<Outputs, ActorError> {
        let mut out = Outputs::default();
        self.pump(&mut out, now_ms)?;
        Ok(out)
    }

    /// The live turn's spool may have grown: a step of reading it. A step that reads writes
    /// one window of it to the log in one commit, the records up to where the turn moved on to
    /// something else, and stops there ([`Stepped::Wrote`]), for what it wrote to be shown at
    /// once; the next step does what follows from that window (the next turn it starts) and
    /// says whether the spool may hold more. A long reading so shows each window as soon as it
    /// is on disk, and a turn's answer before the turn after it starts (issue 831).
    pub fn spool_step(&mut self, now_ms: i64) -> Result<(Outputs, Stepped), ActorError> {
        let mut out = Outputs::default();
        if let Some(effects) = self.step_owes.take() {
            let began = std::time::Instant::now();
            self.carry_out(effects, &mut out, now_ms)?;
            self.after_main(&mut out, now_ms)?;
            held(&self.profile.session, "what follows a window", began);
            // A turn that is still followed, or the one the window started, may have more in its
            // spool. One that ended, or whose process is gone, has nothing more to be read:
            // what its process still prints after its end is read for it as it lingers.
            let more = self.live.as_ref().is_some_and(|live| !live.over);
            return Ok((out, if more { Stepped::More } else { Stepped::Done }));
        }
        let stepped = self.pump_as(&mut out, now_ms, Reading::Window)?;
        Ok((out, stepped))
    }

    fn carry_out(
        &mut self,
        effects: Vec<Effect>,
        out: &mut Outputs,
        now_ms: i64,
    ) -> Result<(), ActorError> {
        self.flush_teams()?;
        for effect in effects {
            match effect {
                Effect::StartTurn { turn, message_seq } => {
                    out.changed.status = true;
                    let attempt = match self.recorder.agent().live() {
                        Some(Turn::Starting(starting)) if starting.id == turn => starting.attempt,
                        _ => 1,
                    };
                    self.start(turn, message_seq, attempt, out, now_ms)?;
                }
                Effect::RetryTurn {
                    turn,
                    message_seq,
                    attempt,
                } => {
                    out.changed.status = true;
                    self.start(turn, message_seq, attempt, out, now_ms)?;
                }
                // A turn that waits for the agent's fork has no shim: it is gone at once.
                Effect::StopTurn { turn } if self.launch_deferred(turn) => {
                    let attempt = self.attempt_of_live(turn);
                    self.undefer_launch();
                    let gone = self.shim_gone(turn, attempt, now_ms)?;
                    out.actions.extend(gone.actions);
                    out.changed.status |= gone.changed.status;
                    out.changed.queue |= gone.changed.queue;
                    out.changed.conversation |= gone.changed.conversation;
                }
                Effect::StopTurn { turn } => out.actions.push(Action::Stop {
                    turn,
                    socket: self
                        .profile
                        .socket_path_of(turn, self.attempt_of_live(turn)),
                    grace_ms: self.profile.stop_grace_ms,
                }),
            }
        }
        Ok(())
    }

    /// Which attempt of this turn the actor follows: 1 when it follows none of it.
    fn attempt_of_live(&self, turn: TurnId) -> u32 {
        self.live
            .as_ref()
            .filter(|live| live.turn == turn)
            .map_or(1, |live| live.attempt)
    }

    /// Hands an attempt of a turn to a shim: the message goes to disk, and the world is asked
    /// to launch. A later attempt is given the same message; the tool is started on the
    /// session it named in an earlier one, when it named one.
    fn start(
        &mut self,
        turn: TurnId,
        message_seq: Seq,
        attempt: u32,
        out: &mut Outputs,
        now_ms: i64,
    ) -> Result<(), ActorError> {
        let message = self.message_at(message_seq)?;
        let origin_is_user = message.origin.is_user_send();
        let opening = if opening_message(&message) {
            // A missing tool leaves only the shim's optional session record and
            // SpawnFailed. A lost, damaged, or already invoked attempt has no
            // evidence that can release its launch.
            let previous_unsent = attempt > 1 && {
                let path = self.profile.spool_path_of(turn, attempt - 1);
                SpoolReader::new(path)
                    .read_window(0, u64::MAX, 3)
                    .is_ok_and(|read| {
                        read.damaged.is_empty()
                            && matches!(
                                read.records.as_slice(),
                                [clarp_spool::Record {
                                    entry: Line::Shim(ShimEvent::SpawnFailed { .. }),
                                    ..
                                }] | [
                                    clarp_spool::Record {
                                        entry: Line::Shim(ShimEvent::Session { .. }),
                                        ..
                                    },
                                    clarp_spool::Record {
                                        entry: Line::Shim(ShimEvent::SpawnFailed { .. }),
                                        ..
                                    }
                                ]
                            )
                    })
            };
            Some(Box::new(OpeningOrder {
                id: message.client_id().to_string(),
                trace: message.trace_id.clone().unwrap_or_default(),
                previous_unsent,
            }))
        } else {
            None
        };
        let client_id = message.told_id().to_string();
        // Whatever an attempt before it waited for, this one begins.
        self.for_its_model = false;
        // What the attempts before put into the conversation is still the turn's.
        let before = self.live.take().filter(|live| live.turn == turn);
        let takeover = self.recorder.agent().live_takeover().cloned();
        let (backend_session, new_session) = match &takeover {
            Some(start)
                if matches!(
                    start.input,
                    clarp_kernel::takeover::Input::ClaudeFresh { .. }
                ) =>
            {
                (None, start.session.clone())
            }
            Some(start) => (
                Some(start.session.clone()),
                self.profile.conversation_id.clone(),
            ),
            None => (
                self.recorder.agent().backend_session().map(str::to_string),
                self.profile.conversation_id.clone(),
            ),
        };
        // A tool that lets go of old conversations no longer has this one: named, it would
        // begin an empty one without a word. The turn begins a new one instead, which opens
        // with the Host's own record of the old.
        let lost = takeover.is_none()
            && backend_session
                .as_deref()
                .is_some_and(|session| !self.backend.keeps(session));
        // A session whose history the provider rejected fails the same way however often it
        // is asked (a tool result it calls empty, a call id too long), and one too long for
        // its model fits no better: the turn after such a failure begins a new session, which
        // opens with the Host's own record of the conversation (`docs/turn-errors.md`). A
        // tool that can shorten its own conversation is asked to (`compact_retry`) instead.
        // Only the turn's first attempt: the session it begins is the turn's from then on, and
        // a later attempt (after a wait, a busy provider, a restart) goes on in it. Never a
        // compaction, whose word means nothing in an empty session.
        let compacting = matches!(&message.origin, Origin::Trigger { name } if name == COMPACTION);
        let rejected = takeover.is_none()
            && attempt <= 1
            && before.is_none()
            && !matches!(self.recorder.agent().live(), Some(Turn::Starting(starting)) if starting.ran_before)
            && !compacting
            && backend_session.is_some()
            && self.recorder.agent().last().is_some_and(|last| {
                matches!(&last.outcome, Outcome::Failed { kind, .. }
                    if kind == failures::INVALID_REQUEST
                        || (kind == failures::PROMPT_TOO_LONG && self.backend.shortens_with().is_none()))
            });
        let lost = lost || rejected;
        let backend_session = backend_session.filter(|_| !lost);
        // An agent that changed its tool, whose new tool has no session of its conversation:
        // the turn begins one, which opens with the Host's record of it.
        let carried_from = self
            .recorder
            .agent()
            .carried_from()
            .filter(|_| takeover.is_none() && backend_session.is_none())
            .map(str::to_string);
        // A turn that waited for an account is taken up again: the tool, which has the turn
        // in its own session, is told so. One whose tool never got as far as a session is
        // given the message, as if for the first time.
        let recovering = match self.recorder.agent().live() {
            Some(Turn::Starting(starting)) if starting.recovering && backend_session.is_some() => {
                Some(starting.account.count > 1)
            }
            _ => None,
        };
        // Compaction takes the tool's own word alone. Native goal reservations are
        // bare too: the lane sends no prompt, so it cannot deliver a team brief.
        let bare = message.origin == Origin::NativeGoal
            || matches!(&message.origin, Origin::Trigger { name } if name == COMPACTION);
        let preferences = self.launch_preferences(&message);
        // A turn whose provider turned an attempt away after its work had begun goes on from
        // where it stands; one that has done nothing is given its message anew.
        let resuming = matches!(
            self.recorder.agent().live(),
            Some(Turn::Starting(starting)) if starting.resuming && backend_session.is_some()
        );
        // The user's messages that waited directly behind this one go to the tool with it, as
        // one turn. A later attempt is given the same ones again: the kernel keeps them.
        let gather = attempt <= 1
            && origin_is_user
            && takeover.is_none()
            && message.can_be_read_together()
            && !self.fork_runs()
            && !self.lingers()
            && self.mark(turn.0)?.is_none();
        let together = if bare || opening.is_some() {
            Vec::new()
        } else {
            self.together(turn, gather.then_some(&message), out, now_ms)?
        };
        // Each of the user's sends carries the app's audio setting when it was sent: the
        // newest of those read together says whether the turn is spoken.
        let speak = together.last().map_or(message.speak, |one| one.speak);
        let unheard = message.unheard || together.iter().any(|one| one.unheard);
        let reply_trace = together::reply_trace(&message, together.last());
        let resumed_by_transit = self.recorder.agent().resumed_by_transit(turn, attempt);
        // When recovering or resuming a turn after an account limit or retry, include any
        // follow-up messages that were steered/read into earlier attempts so they are never lost
        // from the recovery prompt (issue #1003).
        let carried_join_messages: Vec<Message> =
            if !bare && (recovering.is_some() || resuming || resumed_by_transit) {
                let mut loaded = Vec::new();
                for &seq in self.recorder.agent().carried_joins() {
                    if let Ok(joined) = self.message_at(seq)
                        && !joined.text.trim().is_empty()
                    {
                        loaded.push(joined);
                    }
                }
                loaded
            } else {
                Vec::new()
            };
        let text = if together.is_empty() && carried_join_messages.is_empty() {
            message.text.clone()
        } else {
            let texts: Vec<&str> = std::iter::once(message.text.as_str())
                .chain(together.iter().map(|one| one.text.as_str()))
                .chain(carried_join_messages.iter().map(|one| one.text.as_str()))
                .collect();
            told::together(&texts)
        };
        let prompt = match recovering.filter(|_| !bare) {
            _ if resumed_by_transit && !bare => recovery::transit_prompt(&text),
            Some(relapsed) => recovery::resume_prompt(self.backend.id(), &text, relapsed),
            None if resuming && !bare => recovery::continue_prompt(&text),
            None => text,
        };
        let prompt = if (lost || carried_from.is_some()) && !bare {
            let label = |id: &str| {
                clarp_backend::catalogue::declared(id)["shown"]["label"]
                    .as_str()
                    .map_or_else(|| id.to_string(), str::to_string)
            };
            let tool = label(self.backend.id());
            let opening = self.recorder.agent().carried_opening().map(str::to_string);
            match carried_from.as_deref().filter(|_| !lost) {
                // What was carried when the agent moved, made then.
                Some(_) if opening.is_some() => told::opened(opening.as_deref(), &prompt),
                // What moved with the agent is carried with the tools it used, as quoted
                // blocks: the new tool has no form of its own for another's calls.
                Some(from) => {
                    let mut said = self.said_until(told::CARRIED_MOST, Some(&message.id))?;
                    if from == "claude" {
                        let home = std::env::var_os("HOME")
                            .map_or_else(|| PathBuf::from("/"), PathBuf::from);
                        let projects =
                            clarp_backend::transit::tool_home("claude", &home).join("projects");
                        let cwd = self.profile.cwd.to_string_lossy();
                        clarp_backend::transit::whole_results(&mut said, &projects, &cwd);
                    }
                    let said: Vec<(bool, String)> = said
                        .iter()
                        .map(|one| {
                            let by_user = one.role == clarp_backend::transit::Role::User;
                            (by_user, clarp_backend::transit::with_quoted(one))
                        })
                        .collect();
                    let said: Vec<(bool, &str)> = said
                        .iter()
                        .map(|(by_user, text)| (*by_user, text.as_str()))
                        .collect();
                    told::carried(&tool, &label(from), &said, &prompt)
                }
                None => {
                    let said = self.said_before(&message.id)?;
                    let said: Vec<(bool, &str)> = said
                        .iter()
                        .map(|(by_user, text)| (*by_user, text.as_str()))
                        .collect();
                    told::restored(&tool, &said, &prompt)
                }
            }
        } else {
            prompt
        };
        // A user who began to speak before hearing the last reply: the tool is told so before
        // the words. The conversation keeps the words as they were said.
        let prompt = if unheard && !bare {
            told::unheard(&prompt)
        } else {
            prompt
        };
        let fork_note = self.fork_note(turn, bare || opening.is_some(), out, now_ms)?;
        let told = self.profile.told.as_ref().filter(|_| !bare);
        let mut brief = if let Some(teams) = &self.teams
            && !bare
        {
            teams.brief(
                &self.profile.agent_id,
                &self.profile.session,
                message.origin.name(),
            )
        } else {
            clarp_kernel::teams::runtime::Brief::default()
        };
        if self.profile.hides_coordination
            && told.is_some_and(|told| told.coordination_hidden)
            && let Ok(Some(agent_id)) = self.mark(turn.0)
        {
            let sender = message
                .sender
                .as_ref()
                .filter(|sender| sender.agent_id == agent_id)
                .map(|sender| {
                    if sender.name.is_empty() {
                        sender.session.as_str()
                    } else {
                        sender.name.as_str()
                    }
                });
            let reminder =
                clarp_kernel::hidden_coordination::reminder(&self.profile.session, sender);
            brief.append_protocol(&reminder);
        } else {
            brief.append_protocol(&brief.chat_view.reminder(&self.profile.session));
        }
        if self.teams.is_some() && !bare {
            let key = clarp_kernel::journal::team_transit::launch_key(turn, attempt);
            if !brief.ids.is_empty() || self.recorder.log().find(&key)?.is_some() {
                let mut batch = self.recorder.batch();
                batch.item(record_item(kind::TEAM_PROMPT, key, &brief.ids, 0)?);
                batch.commit()?;
            }
        }
        let prompt = brief.prompt(&prompt);
        // What the agent's fork said and did while this session was busy opens its next turn.
        let prompt = match fork_note {
            Some(note) => format!("{note}\n\n{prompt}"),
            None => prompt,
        };
        let named_session = self
            .backend
            .binds_at_spawn()
            .then(|| {
                backend_session
                    .clone()
                    .unwrap_or_else(|| new_session.clone())
            })
            .filter(|id| !id.is_empty());
        let fresh_context = takeover.is_some() || lost || carried_from.is_some();
        let (include_guidance, include_whose) = told.map_or((true, true), |told| {
            self.prompt_priming(backend_session.as_deref(), &told.persona, fresh_context)
        });
        let primed_with = told.map(|told| (told.persona.clone(), self.profile.session.clone()));
        let mut launch = self.backend.launch(&TurnSpec {
            agent_id: self.profile.agent_id.clone(),
            session: self.profile.session.clone(),
            turn: turn.0,
            attempt,
            trace_id: message.trace_id.clone(),
            takeover: takeover.map(|start| start.input),
            cwd: self.profile.cwd.clone(),
            prompt,
            // The first turn starts the tool's session under the conversation's own name.
            new_session: Some(new_session)
                .filter(|name| backend_session.is_none() && !name.is_empty()),
            backend_session,
            model: preferences.model.clone(),
            effort: preferences.effort.clone(),
            identity: told.and_then(|told| told.identity.clone()),
            // How to speak is told to a turn whose answer is read aloud, and to no other.
            told: told.map(|told| told::Turn {
                persona: told.persona.clone(),
                spoken: speak.then_some(told.sound),
                call: message.call.clone(),
                text_ack: opening.is_none()
                    && !resuming
                    && recovering.is_none()
                    && !resumed_by_transit
                    && together.iter().all(|message| message.text_chat)
                    && self.text_turn_ack(&message),
                intention: None,
                include_guidance,
                include_whose,
            }),
        });
        // A goal lane sends no prompt and an opening of a call is answered by itself: neither
        // takes the user's messages while it runs.
        let streams_input = self.backend.steers() == Steers::Stdin && !bare && opening.is_none();
        if streams_input && self.backend.id() == "claude" {
            launch
                .args
                .push(clarp_kernel::steering::REPLAY_USER_MESSAGES.to_owned());
        }
        // The turn in which an agent about to move summarizes its conversation only reads:
        // as for a fork, the Host's own tools refuse it helpers, jobs and new agents, and
        // Claude Code refuses it file edits.
        if matches!(&message.origin, Origin::Trigger { name } if name == TRANSIT_SUMMARY) {
            if self.backend.id() == "claude" {
                launch
                    .args
                    .extend(["--settings".to_owned(), fork::edit_guard().to_string()]);
            }
            launch.env.push((fork::FORK_ENV.to_owned(), "1".to_owned()));
        }
        let stdin_file = self.profile.stdin_path_of(turn, attempt);
        write_whole(&stdin_file, &launch.stdin)?;
        let interpreter = self
            .backend
            .interpreter(turn.0, &attempt_of(turn_name(&message.id), attempt));
        // What the tool's conversation had taken before the turn is what it had taken before
        // the turn's first attempt.
        let base = match &before {
            Some(before) => before.base,
            None => self.total_before(turn)?,
        };
        let cost_before = match &before {
            Some(before) => before.cost_before,
            None => self.cost_before(turn)?,
        };
        // What the tool said of its account in an attempt before this one stands until it
        // says it anew.
        let limits = before.as_ref().and_then(|before| before.limits.clone());
        let (compacted, gauge) = before.as_ref().map_or_else(
            || (None, self.remembered.context_tokens),
            |before| (before.compacted, before.gauge),
        );
        let (last_row, model, tokens, total, context) = match before {
            Some(before) => (
                before.last_row,
                before.model,
                before.tokens,
                before.total,
                before.context,
            ),
            None => (message.id.clone(), None, None, None, None),
        };
        let in_call = opening.is_some() || message.in_call();
        let said = Unfollowed::from_log(unfollowed(self.recorder.log(), turn)?);
        self.live = Some(LiveTurn {
            steering: steering::State::for_prompt(
                self.backend.steers(),
                (self.backend.steers() == Steers::Stdin).then(|| {
                    clarp_kernel::takeover::attempt_prompt_uuid(
                        &self.profile.agent_id,
                        turn.0,
                        message.trace_id.as_deref(),
                        attempt,
                    )
                }),
            ),
            opening: opening.is_some(),
            launch_model: preferences.model.clone(),
            turn,
            last_row,
            said,
            speak,
            told_speech: speak,
            client_id,
            message_id: message.id,
            trace_id: reply_trace,
            origin: message.origin,
            sender_agent_id: message.sender.map(|sender| sender.agent_id),
            model,
            tokens,
            total,
            base,
            context,
            limits,
            compacted,
            gauge,
            backend: self.backend.id(),
            // A new attempt has not said how it went yet.
            concluded: false,
            // What the conversation has cost so far is said again by the next attempt, with
            // what this one cost in it.
            per_turn_cost: None,
            provider_usage: Vec::new(),
            cost: None,
            cost_before,
            interpreter,
            offset: 0,
            last_output_ms: None,
            drafts: Vec::new(),
            tools: Vec::new(),
            calls: Vec::new(),
            first_written: HashMap::new(),
            over: false,
            attempt,
            for_account: false,
            outside: None,
            stopped_by_shim: false,
            exit_signal: None,
            tool_count: 0,
            counted: HashSet::new(),
            came_done: 0,
            in_call,
            out_until_ms: None,
            answered: false,
            ended_at: None,
            primed_with,
        });
        // Never two sessions answer the user at once: a turn of the user's waits while the
        // agent's fork answers, and begins once the fork's turn is over, told what it said.
        // Never two processes work in one conversation: any turn waits while the process of
        // the turn before it, over for the user, is not gone yet.
        let defer = (attempt <= 1 && origin_is_user && self.fork_runs()) || self.lingers();
        if defer {
            self.defer_launch(turn, message_seq, attempt);
            return Ok(());
        }
        out.actions.push(Action::Launch(Box::new(ShimOrder {
            opening,
            turn,
            attempt,
            spool: self.profile.spool_path_of(turn, attempt),
            socket: self.profile.socket_path_of(turn, attempt),
            stdin_file,
            prompt_as_file: launch.prompt_as_file,
            streams_input,
            named_session,
            model: preferences.model,
            effort: preferences.effort,
            cwd: self.profile.cwd.clone(),
            before_stop: launch.before_stop,
            program: launch.program,
            args: launch.args,
            env: launch
                .env
                .into_iter()
                .chain(self.profile.tool_env.iter().cloned())
                .collect(),
        })));
        Ok(())
    }

    /// Takes up a turn that was live when the actor was last closed.
    fn rejoin(
        &mut self,
        turn: TurnId,
        message_seq: Seq,
        attempt: u32,
        starting: bool,
        out: &mut Outputs,
        now_ms: i64,
    ) -> Result<(), ActorError> {
        let spool = self.profile.spool_path_of(turn, attempt);
        let reader = SpoolReader::new(&spool);
        if !reader.exists() {
            if !steering::inactive_owner(self.recorder.agent())? {
                return Err(ActorError::Io(
                    "streaming shim still owns input but its spool is missing".into(),
                ));
            }
            if self.moved().is_some()
                && starting
                && matches!(self.recorder.agent().live(), Some(Turn::Starting(state)) if !state.ran_before)
            {
                let held = self.hold_unsent_for_move(turn, now_ms)?;
                out.changed.status |= held.changed.status;
                out.changed.queue |= held.changed.queue;
                return Ok(());
            }
            if starting && self.moved().is_none() && !self.recorder.agent().import_held() {
                // The attempt was decided and no shim ever took it. Nothing ran: start it now.
                return self.start(turn, message_seq, attempt, out, now_ms);
            }
            let command = Command::TurnEnded {
                turn,
                outcome: RunOutcome::Interrupted {
                    reason: if self.moved().is_some() {
                        clarp_kernel::agent_moves::MOVED.to_string()
                    } else {
                        "the record of the turn's tool is gone".to_string()
                    },
                },
            };
            let message = self.message_at(message_seq)?;
            let facts = Facts {
                trace_id: message.trace_id,
                gauge: self.remembered.context_tokens,
                backend: self.backend.id(),
                notes: notes_of(self.turn_notes, turn),
                ..Facts::default()
            };
            let mut batch = self.recorder.batch();
            steering::recover_reads(
                &mut batch,
                self.backend.as_ref(),
                &self.profile.cwd,
                conversation::OpenRows::default(),
                now_ms,
                out,
            )?;
            steering::State::default().finish_read(&mut batch, now_ms)?;
            if batch.command(command, now_ms).is_ok()
                && let Some(end) = closing(&mut batch, turn, &message.id, facts)
            {
                batch.item(written(&end, now_ms)?);
            }
            let effects = batch.commit()?.effects;
            out.changed.status = true;
            out.changed.conversation = true;
            return self.carry_out(effects, out, now_ms);
        }
        let input_skipped = self.take_up_spool(turn, message_seq, attempt, now_ms, false)?;
        out.changed.conversation = true;
        out.actions.push(Action::Follow {
            turn,
            attempt,
            socket: self.profile.socket_path_of(turn, attempt),
        });
        if input_skipped || self.recorder.agent().stopping().is_some() {
            // The stop was decided; whether the shim ever heard it is not known. Telling it
            // twice does no harm.
            out.actions.push(Action::Stop {
                turn,
                socket: self.profile.socket_path_of(turn, attempt),
                grace_ms: self.profile.stop_grace_ms,
            });
        }
        // What the tool wrote while nobody was reading.
        self.pump(out, now_ms)
    }

    /// Takes up the live turn whose shim wrote this spool: reads it up to the position in the
    /// log, only to be where the actor before this one was (what those lines meant is in the log
    /// already), and holds the turn as live. Answers whether the tool skipped input. A glance
    /// ([`Actor::glance`], issue 935) reads the same and writes nothing: it makes no revision of
    /// its own and shows no reply that is not stored, so nothing it answers is above what was
    /// committed.
    fn take_up_spool(
        &mut self,
        turn: TurnId,
        message_seq: Seq,
        attempt: u32,
        now_ms: i64,
        glancing: bool,
    ) -> Result<bool, ActorError> {
        let spool = self.profile.spool_path_of(turn, attempt);
        let reader = SpoolReader::new(&spool);
        // A shim took this turn. Read its spool up to the position in the log, only to be where
        // the actor before this one was: what those lines meant is in the log already.
        let until = self.recorder.spool_offset(turn);
        let message = self.message_at(message_seq)?;
        let mut last_row = message.id.clone();
        let mut per_turn_cost = None;
        let mut provider_usage = Vec::new();
        let (mut model, mut tokens, mut context, mut cost) = (None, None, None, None);
        let (mut total, mut limits) = (None, None);
        let mut compacted = None;
        let mut concluded = false;
        let mut interpreter = self
            .backend
            .interpreter(turn.0, &attempt_of(turn_name(&message.id), attempt));
        let mut drafts = Vec::new();
        let mut tools = Vec::new();
        let mut calls = Vec::new();
        let mut first_written = HashMap::new();
        let mut signals = Vec::new();
        // Attach to the UUID actually sent to this process, including attempts
        // launched by an older Host before each retry had its own name. Its first line names
        // it: Claude's message, or the order of agy-acp's driver.
        let uuid = if self.backend.steers() == Steers::Stdin {
            std::fs::read(self.profile.stdin_path_of(turn, attempt))
                .ok()
                .and_then(|bytes| serde_json::from_slice::<serde_json::Value>(&bytes).ok())
                .and_then(|line| {
                    line["uuid"]
                        .as_str()
                        .filter(|id| !id.is_empty())
                        .map(str::to_owned)
                })
        } else {
            None
        };
        let mut steering = steering::State::for_prompt(self.backend.steers(), uuid);
        steering.mixed = conversation::mixed(self.recorder.log(), turn.0)?;
        // What the turn said is followed by the rules the live turn followed it by, from what
        // it was given at the attempt's start: a plan already told is not new after the
        // restart, and an answer a message read into the turn closed stays closed, also for
        // those who watch.
        let mut said = Unfollowed::from_log(unfollowed_at_start(
            self.recorder.log(),
            turn,
            attempt,
            message_seq,
        )?);
        // What promoting answers sends while the replay runs is for nobody, as what it shows.
        let mut unsent = Vec::new();
        let mut offset = 0;
        let mut last_output_ms = None;
        // Those who watch are shown the turn as it stands: its items are made again from the
        // same records, with the times the records have. What that sends is for nobody: no
        // client of this run of the Host has seen any of it.
        let name = shown_name(message.trace_id.as_deref(), &message.id);
        let began = match self.recorder.agent().live() {
            Some(Turn::Starting(held)) => held.started_at_ms,
            Some(Turn::Running(held)) => held.started_at_ms,
            _ => now_ms,
        };
        let began = self.shown_start(began, &message.id);
        let conversation = self.shown_conversation();
        let session = self.profile.session.clone();
        let audience = self.audience_of(turn)?;
        let _ = self
            .shown
            .begin_turn(&session, &conversation, &name, Some(began), audience, began);
        self.shown_turn = Some((turn, name.clone()));
        let stopped_at = self.recorder.agent().stopping_since_ms();
        let mut counted_calls: HashSet<String> = HashSet::new();
        let mut came_done: u32 = 0;
        let mut outside = None;
        let mut stopped_by_shim = false;
        let mut exit_signal = None;
        while offset < until {
            let read = reader
                .read_window(offset, until, WINDOW)
                .map_err(|error| io_error(&spool, error))?;
            if read.next_offset == offset {
                break; // the spool is shorter than the log says: go on from what is there
            }
            for record in &read.records {
                match &record.entry {
                    Line::Shim(ShimEvent::Signalled { signal }) => {
                        outside.get_or_insert_with(|| signal.clone());
                    }
                    Line::Shim(ShimEvent::Stopping { .. }) => stopped_by_shim = true,
                    Line::Shim(ShimEvent::Exited { signal, .. }) => exit_signal = *signal,
                    _ => {}
                }
                // A confirmed reading after the Stop is followed as the live turn followed it:
                // `replay` counts it only where the agent holds its read (issue 933).
                let late = after_stop(record, stopped_at);
                let late_read = late && steering.confirmed_read(&record.entry).is_some();
                if late && !late_read {
                    continue;
                }
                if !late_read {
                    note_output(&mut last_output_ms, record);
                }
                let evidence = steering.record(&record.entry);
                if !late_read {
                    interpreter.on_record(record, &mut signals);
                }
                for signal in signals.drain(..) {
                    match signal {
                        Signal::Live(live) => {
                            show(&mut drafts, turn, &message.origin, live, record.t);
                        }
                        Signal::Reply(reply) => {
                            drafts.retain(|draft| draft.id != reply.id);
                            let origin = steering
                                .separate
                                .as_ref()
                                .map_or_else(|| message.origin.clone(), |one| one.reply_origin());
                            let (text, _) = kept_words(reply.text, &origin);
                            // What its tools made said along the way is in the log already.
                            let _ = said.reply(
                                &reply.id,
                                !text.trim().is_empty(),
                                !reply.tools.is_empty(),
                                Some(Shown {
                                    hub: &mut self.shown,
                                    now: record.t,
                                    events: &mut unsent,
                                }),
                            );
                            if let Some(separate) = steering.separate.as_mut() {
                                separate.closes = reply.id;
                            } else {
                                last_row = reply.id;
                            }
                        }
                        Signal::Tool(call) => {
                            // Counted as the turn first counted it ([`LiveTurn::came_done`]).
                            if counted_calls.insert(call.id.clone())
                                && call.status != ToolStatus::Running
                            {
                                came_done = came_done.saturating_add(1);
                            }
                            let known = tools.iter().any(|tool: &LiveTool| tool.id == call.id);
                            if call.reply.is_none()
                                && (call.status == ToolStatus::Running || !known)
                            {
                                let _ = said.work();
                            }
                            follow_tool(&mut tools, &mut calls, &call);
                            // A use that is a part of a reply is no row: that reply is. A row
                            // was first written at the time of the record that first told it.
                            if call.reply.is_none() {
                                first_written.entry(call.id.clone()).or_insert(record.t);
                                last_row = call.id;
                            }
                        }
                        Signal::Notice(notice) => last_row = notice.id,
                        Signal::Model(named) => model = Some(named),
                        Signal::Usage {
                            tokens_in,
                            tokens_out,
                        } => tokens = Some((tokens_in, tokens_out)),
                        Signal::Total {
                            tokens_in,
                            tokens_out,
                        } => total = Some((tokens_in, tokens_out)),
                        Signal::Context { tokens: held } => context = Some(held),
                        Signal::Compacted(record) => {
                            compacted = compaction::newest(compacted, Some(record));
                        }
                        Signal::Concluded => concluded = true,
                        Signal::Limits(said) => limits = Some((record.t, said)),
                        Signal::TurnCost { micros } => per_turn_cost = Some(micros),
                        Signal::ProviderUsage(used) => provider_usage = used,
                        Signal::Cost { micros } => cost = Some(micros),
                        Signal::Glimpse(glimpse) => {
                            if let clarp_kernel::live::Glimpse::Plan { steps, .. } = &glimpse {
                                let _ = said.plan(steps);
                            }
                            let _ = self.shown.show(&glimpse, Some(&name), record.t);
                        }
                        _ => {}
                    }
                }
                if let Some(event) = evidence {
                    let facts = Facts {
                        trace_id: message.trace_id.clone(),
                        model: model.clone(),
                        tokens,
                        total,
                        context,
                        limits: limits.clone(),
                        per_turn_cost,
                        provider_usage: provider_usage.clone(),
                        cost,
                        ..Facts::default()
                    };
                    let separate_before = steering.separate.is_some();
                    let read = steering.replay(
                        &event,
                        self.recorder.agent(),
                        self.recorder.log(),
                        facts,
                        &last_row,
                    )?;
                    if read {
                        let own_turn = !separate_before && steering.separate.is_some();
                        let shown = Shown {
                            hub: &mut self.shown,
                            now: record.t,
                            events: &mut unsent,
                        };
                        said.read(own_turn, shown);
                    }
                }
            }
            offset = read.next_offset;
        }
        // What the turn read, those who watch it are told again: its working line goes below it.
        let read = self.read_rows(turn, &message.origin);
        let _ = self.shown.read_rows_at(&read, now_ms);
        self.unstored_changes = 0;
        if glancing {
            // What was shown and not stored is not what was committed: a glance answers none of
            // it, and gives nothing a revision.
            drafts.clear();
        } else {
            // One write to the log, so that every revision from here on is above every revision
            // the actor before this one gave to something it showed and did not store.
            let mut batch = self.recorder.batch();
            batch.cursor(turn, offset, now_ms);
            batch.commit()?;
            let base = self.recorder.last_seq() * REVISION_STEP;
            for draft in &mut drafts {
                self.unstored_changes += 1;
                draft.revision = base + self.unstored_changes.min(REVISION_STEP - 1);
                self.shown_revision = draft.revision;
            }
        }
        // As when the turn ran. It began as the newest of the user's messages read together
        // into its prompt said (they have no echo of their own to replay); then the newest of
        // the user's messages read into it decides, and another sender's can only ask for
        // speech. A call's turn is never turned off by a message read into it.
        let in_call = opening_message(&message) || message.in_call();
        let latest = self
            .recorder
            .agent()
            .gathered(turn)
            .last()
            .map(|one| self.message_at(one.message_seq))
            .transpose()?;
        let launched = latest.as_ref().map_or(message.speak, |one| one.speak);
        let speak = if in_call {
            launched || steering.joined_told
        } else {
            steering.joined_speech.unwrap_or(launched) || steering.joined_asked
        };
        // The tool was told how to speak at its launch, or with a message read into it that
        // asked.
        let told_speech = launched || steering.joined_told;
        let input_skipped = steering.input_skipped;
        self.live = Some(LiveTurn {
            steering,
            opening: opening_message(&message),
            launch_model: message
                .managed_model
                .clone()
                .or_else(|| self.profile.model.clone())
                .or_else(|| model.clone())
                .or_else(|| self.launch_preferences(&message).model),
            turn,
            client_id: message.told_id().to_string(),
            trace_id: together::reply_trace(&message, latest.as_ref()),
            message_id: message.id,
            origin: message.origin,
            sender_agent_id: message.sender.map(|sender| sender.agent_id),
            last_row,
            said,
            speak,
            told_speech,
            model,
            tokens,
            total,
            base: self.total_before(turn)?,
            context,
            limits,
            compacted,
            gauge: self.remembered.context_tokens,
            backend: self.backend.id(),
            concluded,
            per_turn_cost,
            provider_usage,
            cost,
            cost_before: self.cost_before(turn)?,
            interpreter,
            offset,
            last_output_ms,
            drafts,
            tools,
            calls,
            first_written,
            over: false,
            attempt,
            for_account: false,
            outside,
            stopped_by_shim,
            exit_signal,
            tool_count: 0,
            counted: counted_calls,
            came_done,
            in_call,
            out_until_ms: None,
            answered: false,
            ended_at: None,
            primed_with: None,
        });
        Ok(input_skipped)
    }

    /// What the user's compaction did, where its turn ended in a write that did not say it: a
    /// Stop of a turn that waited for its next attempt, one taken back before it began, one
    /// whose actor went before it could say it. From what the live turn saw, where it was that
    /// turn; else from how it ended.
    fn say_owed_compaction(&mut self) -> Result<(), ActorError> {
        let Some(turn) = self.recorder.agent().compaction_owed().map(|owed| owed.id) else {
            return Ok(());
        };
        let facts = match self.live.as_ref().filter(|live| live.turn == turn) {
            Some(live) => live.facts(),
            None => Facts {
                gauge: self.remembered.context_tokens,
                backend: self.backend.id(),
                ..Facts::default()
            },
        };
        let mut batch = self.recorder.batch();
        compaction_said(&mut batch, turn, &facts);
        batch.commit()?;
        Ok(())
    }

    /// Whether the next turn needs standing Clarp `guidance` and/or the `whose` identity line.
    fn prompt_priming(
        &self,
        backend_session: Option<&str>,
        persona: &str,
        fresh_context: bool,
    ) -> (bool, bool) {
        if fresh_context {
            return (true, true);
        }
        let Some(session_id) = backend_session.filter(|id| !id.is_empty()) else {
            return (true, true);
        };
        let Some(primed) = &self.primed else {
            return (true, true);
        };
        if primed.backend_session != session_id {
            return (true, true);
        }
        let whose_changed = primed.persona != persona || primed.session != self.profile.session;
        (false, whose_changed)
    }

    /// Updates session prompt-priming state after a live turn finishes.
    fn settle_prompt_priming(&mut self, live: &LiveTurn) {
        if live.origin.name() == COMPACTION || live.compacted.is_some() {
            self.primed = None;
            return;
        }
        let Some((persona, session)) = &live.primed_with else {
            return;
        };
        let completed = self
            .recorder
            .agent()
            .last()
            .filter(|last| last.id == live.turn)
            .is_some_and(|last| matches!(last.outcome, Outcome::Completed));
        if !completed {
            return;
        }
        if let Some(backend_session) = self
            .recorder
            .agent()
            .backend_session()
            .filter(|id| !id.is_empty())
        {
            self.primed = Some(PrimedSession {
                backend_session: backend_session.to_owned(),
                persona: persona.clone(),
                session: session.clone(),
            });
        }
    }

    /// The live turn is over, in the log: its files have done their work.
    fn forget_live(&mut self) {
        self.for_its_model = false;
        if let Some(live) = self.live.take() {
            self.settle_prompt_priming(&live);
            // What the turn's end says is kept for the agent's row.
            if let Ok(Some(end)) = self.turn_end(live.turn.0) {
                self.remembered.take(&end);
            }
            self.forget_attempts(live.turn, live.attempt);
        }
    }

    /// When the turn that waits for its next attempt is to be tried again. `None`: no turn
    /// waits for that.
    pub fn retry_at(&self) -> Option<i64> {
        if self.moved().is_some()
            || self.recorder.agent().import_held()
            || (self.recorder.transit_held() && self.recorder.agent().checkpointed_for_transit())
        {
            return None;
        }
        match self.recorder.agent().live() {
            // A turn whose launch was refused, and whose count a Host that started since has
            // not: the Python Host's queue tries it at once when it starts (R121).
            Some(Turn::Parked(parked)) if self.refusal_uncounted(parked) => Some(parked.since_ms),
            // A turn that waits for the network: when it is checked next, or tried again.
            Some(Turn::Parked(parked)) if parked.wait.is_for_the_network() => {
                self.network_of(parked).map(|watch| watch.next.at())
            }
            Some(Turn::Parked(parked)) => Some(parked.wait.until_ms()),
            _ => None,
        }
    }

    /// Whether the turn waits on a refusal of its launch (R121) that this Host has not counted.
    fn refusal_uncounted(&self, parked: &Parked) -> bool {
        self.r121_wait(parked)
            && self
                .refused
                .as_ref()
                .is_none_or(|(counted, _)| *counted != parked.id)
    }

    /// Only R121 waits can be restarted early. A queued handoff keeps its recorded deadline.
    fn r121_wait(&self, parked: &Parked) -> bool {
        self.refused_launch(parked) && self.recorder.agent().handoff_launch_failures().is_none()
    }

    /// Whether the turn waits on a pre-spawn failure outside the call-opening policy.
    fn refused_launch(&self, parked: &Parked) -> bool {
        parked.kind == failures::NOT_STARTED
            && matches!(parked.wait, Wait::Retry { .. })
            && self
                .live
                .as_ref()
                .is_some_and(|live| live.turn == parked.id && !live.opening)
    }

    /// Starts the next attempt of a turn whose wait is over. Nothing happens before then. A
    /// turn that waits for the network has it checked first ([`Action::CheckNetwork`]).
    pub fn retry_due(&mut self, now_ms: i64) -> Result<Outputs, ActorError> {
        if self.retry_at().is_none_or(|at| at > now_ms) {
            return Ok(Outputs::default());
        }
        let (watch, until_ms) = match self.recorder.agent().live() {
            Some(Turn::Parked(parked)) => (self.network_of(parked), parked.wait.until_ms()),
            _ => (None, 0),
        };
        // The latest a wait for the network lasts when no check of it answers: a check that
        // never came back (its thread hung or died) does not keep the turn waiting for ever.
        let unanswered_until = until_ms.saturating_add(recovery::NETWORK_ANSWER_MS);
        match watch {
            Some(
                watch @ NetworkWatch {
                    next: NetworkStep::Retry(_),
                    ..
                },
            ) => self.retry_as(now_ms, watch.gone),
            Some(
                watch @ NetworkWatch {
                    next: NetworkStep::Asked(_),
                    ..
                },
            ) if now_ms >= unanswered_until => {
                let turn = watch.turn;
                self.give_up_waiting(turn, Command::NetworkGone { turn }, now_ms)
            }
            Some(watch) => {
                // A check asked for after that (a Host that started again late) is given its
                // whole time to answer.
                let answer_by = now_ms + recovery::NETWORK_ANSWER_MS;
                let answer_by = if now_ms < unanswered_until {
                    answer_by.min(unanswered_until)
                } else {
                    answer_by
                };
                self.network = Some(NetworkWatch {
                    next: NetworkStep::Asked(answer_by),
                    ..watch
                });
                Ok(Outputs {
                    actions: vec![Action::CheckNetwork {
                        turn: watch.turn,
                        attempts: watch.attempts,
                    }],
                    ..Outputs::default()
                })
            }
            None => self.retry(now_ms),
        }
    }

    /// What this Host knows of the network for a turn that waits for it: `None` for a turn
    /// that waits for something else. A wait nothing is known of yet is checked at once.
    fn network_of(&self, parked: &Parked) -> Option<NetworkWatch> {
        if !parked.wait.is_for_the_network() {
            return None;
        }
        let known = self
            .network
            .filter(|watch| watch.turn == parked.id && watch.attempts == parked.attempts);
        Some(known.unwrap_or(NetworkWatch {
            turn: parked.id,
            attempts: parked.attempts,
            gone: false,
            next: NetworkStep::Check(parked.since_ms),
        }))
    }

    /// Whether the turn waits for the network, and a check found it gone.
    pub fn network_gone(&self) -> bool {
        match self.recorder.agent().live() {
            Some(Turn::Parked(parked)) => self.network_of(parked).is_some_and(|watch| watch.gone),
            _ => false,
        }
    }

    /// What the Host found when it checked the network for this turn, which waits for it
    /// after this many attempts ([`Action::CheckNetwork`]): `up`, the machine reaches the
    /// provider of the agent's tool. Where it does, the turn is tried again
    /// (`recovery::after_network_check`); where it does not, it waits on and says that it
    /// waits for the network, until the wait is over and the turn ends. An answer that comes
    /// late, that is of another wait of the turn, or that nobody asked for, changes nothing.
    pub fn network_checked(
        &mut self,
        turn: TurnId,
        attempts: u32,
        up: bool,
        now_ms: i64,
    ) -> Result<Outputs, ActorError> {
        let mut out = Outputs::default();
        let Some(Turn::Parked(parked)) = self.recorder.agent().live() else {
            return Ok(out);
        };
        let Wait::Network { until_ms, resume } = parked.wait else {
            return Ok(out);
        };
        let failed_at = parked.since_ms;
        let Some(watch) = self.network_of(parked).filter(|watch| {
            watch.turn == turn
                && watch.attempts == attempts
                && matches!(watch.next, NetworkStep::Asked(_))
        }) else {
            return Ok(out);
        };
        let next = recovery::after_network_check(recovery::Checked {
            up,
            timed_out: parked.kind == failures::TIMEOUT,
            was_gone: watch.gone,
            attempt: parked.attempts,
            account_waits: parked.account.count,
            offline: parked.offline,
            until_ms,
            resume,
            now_ms,
        });
        match next {
            recovery::Next::Retry { after_ms, .. } if after_ms <= 0 => {
                self.retry_as(now_ms, watch.gone)
            }
            // Counted from the failure, as any wait between two attempts is.
            recovery::Next::Retry { after_ms, .. } => {
                self.network = Some(NetworkWatch {
                    next: NetworkStep::Retry((failed_at + after_ms).max(now_ms)),
                    ..watch
                });
                out.changed.status = true;
                Ok(out)
            }
            recovery::Next::Offline { check_at_ms } => {
                self.network = Some(NetworkWatch {
                    gone: true,
                    next: NetworkStep::Check(check_at_ms),
                    ..watch
                });
                // What it waits for is shown as soon as it is known.
                if !watch.gone {
                    self.show_turn(now_ms);
                    out.changed.status = true;
                }
                Ok(out)
            }
            recovery::Next::NetworkGone => {
                self.give_up_waiting(turn, Command::NetworkGone { turn }, now_ms)
            }
            _ => self.give_up_waiting(turn, Command::WaitOver { turn }, now_ms),
        }
    }

    /// The turn that waits ends on the failure it waited on, the way `command` says.
    fn give_up_waiting(
        &mut self,
        turn: TurnId,
        command: Command,
        now_ms: i64,
    ) -> Result<Outputs, ActorError> {
        let Some(Turn::Parked(parked)) = self.recorder.agent().live() else {
            return Ok(Outputs::default());
        };
        let kind = parked.kind.clone();
        let reason = match command {
            Command::NetworkGone { .. } => failures::network_gone(&parked.reason),
            _ => parked.reason.clone(),
        };
        let model = self.turn_model().unwrap_or_default();
        let Some(live) = self.live.as_ref().filter(|live| live.turn == turn) else {
            return Ok(Outputs::default());
        };
        let told = failure_marker(Failure {
            turn,
            message_id: &live.message_id,
            origin: &live.origin,
            kind: &kind,
            reason: &reason,
            model: &model,
            trace_id: live.trace_id.clone(),
            resets: None,
        });
        self.finish_waiting_as(turn, told, command, now_ms)
    }

    /// Gives the actor the pool of its tool's accounts.
    pub fn pooled(&mut self, pool: Arc<dyn Pooled>) {
        self.pool = Some(pool);
    }

    /// The turn waits for an account that serves its model, while the account now active
    /// serves the other turns of the tool: said so until its next attempt begins.
    pub fn held_for_its_model(&mut self) {
        self.for_its_model = true;
    }

    fn model_waited_for(&self) -> Option<String> {
        (self.for_its_model || self.parked_for_its_plan())
            .then(|| self.turn_model().unwrap_or_default())
    }

    /// The turn waits for an account because the provider said the active one's plan does not
    /// offer its model: it waits for that model, not for usage.
    pub fn parked_for_its_plan(&self) -> bool {
        matches!(
            self.recorder.agent().live(),
            Some(Turn::Parked(parked))
                if parked.wait.is_for_an_account() && parked.kind == failures::ACCOUNT_PLAN
        )
    }

    /// The turn that waits for an account, and since when it has, where one does.
    pub fn waits_for_an_account(&self) -> Option<(TurnId, i64)> {
        let live = self.recorder.agent().live()?;
        match live {
            Turn::Parked(parked) if parked.wait.is_for_an_account() => {
                Some((parked.id, live.account_waits().since_ms?))
            }
            _ => None,
        }
    }

    /// When the account the turn that waits for one ran out on has usage again, where its
    /// tool said so.
    pub fn waits_until_reset(&self) -> Option<i64> {
        match self.recorder.agent().live() {
            Some(Turn::Parked(parked)) => parked.wait.resets_at_ms(),
            _ => None,
        }
    }

    /// The launch of the turn's attempt is held until an account serves it, or is no
    /// longer: those who watch the turn are shown that it waits for an account.
    pub fn held_for_an_account(&mut self, held: bool, now_ms: i64) {
        self.held_for_an_account = held;
        if !held {
            // Whatever it waited for, it begins now.
            self.for_its_model = false;
        }
        self.show_turn(now_ms);
    }

    /// The account the agent's tool runs on is out, and the owner's selector is about to
    /// put another in place: nothing of the tool may run while it does. A turn that runs is
    /// stopped, and waits for an account like a turn that failed on its own; the pool is
    /// told when nothing of it runs any more. A turn that waits already, or no turn at all,
    /// has nothing to stop: the pool is told so at once.
    pub fn stop_for_an_account(&mut self, now_ms: i64) -> Result<Outputs, ActorError> {
        let mut out = Outputs::default();
        let runs = match self.recorder.agent().live() {
            Some(Turn::Starting(turn)) => Some(turn.id),
            Some(Turn::Running(turn)) => Some(turn.id),
            _ => None,
        };
        let live = self.live.as_mut().filter(|live| !live.over);
        match (runs, live) {
            (Some(turn), Some(live)) if live.turn == turn => {
                live.for_account = true;
                out.actions.push(Action::Stop {
                    turn,
                    socket: self.profile.socket_path_of(turn, live.attempt),
                    grace_ms: self.profile.stop_grace_ms,
                });
            }
            _ => {
                if let Some(pool) = &self.pool {
                    pool.stopped(now_ms);
                }
            }
        }
        Ok(out)
    }

    /// The turn that waits for an account ends on the failure it waits on, with what the
    /// provider said: its plan does not offer the turn's model, and the owner's selector
    /// found no account whose plan does. A turn that waits for anything else waits on.
    pub fn end_waiting(&mut self, now_ms: i64) -> Result<Outputs, ActorError> {
        let waits = match self.recorder.agent().live() {
            Some(Turn::Parked(parked)) if parked.wait.is_for_an_account() => Some((
                parked.id,
                parked.kind.clone(),
                parked.reason.clone(),
                resets_of(parked),
            )),
            _ => None,
        };
        let Some((turn, kind, reason, resets)) = waits else {
            return Ok(Outputs::default());
        };
        let model = self.turn_model().unwrap_or_default();
        let Some(live) = self.live.as_ref().filter(|live| live.turn == turn) else {
            return Ok(Outputs::default());
        };
        // What is said of the end, as of an attempt that failed and is not tried again.
        let told = failure_marker(Failure {
            turn,
            message_id: &live.message_id,
            origin: &live.origin,
            kind: &kind,
            reason: &reason,
            model: &model,
            trace_id: live.trace_id.clone(),
            resets,
        });
        self.finish_waiting(turn, told, now_ms)
    }

    fn finish_waiting(
        &mut self,
        turn: TurnId,
        told: Option<Entry>,
        now_ms: i64,
    ) -> Result<Outputs, ActorError> {
        self.finish_waiting_as(turn, told, Command::WaitOver { turn }, now_ms)
    }

    /// The turn that waits ends the way `command` says, with `told` under it.
    fn finish_waiting_as(
        &mut self,
        turn: TurnId,
        told: Option<Entry>,
        command: Command,
        now_ms: i64,
    ) -> Result<Outputs, ActorError> {
        let mut out = Outputs::default();
        let Some(live) = self.live.as_mut().filter(|live| live.turn == turn) else {
            return Ok(out);
        };
        let mut batch = self.recorder.batch();
        if batch.command(command, now_ms).is_err() {
            return Ok(out);
        }
        self.network = None;
        if let Some(notice) = told {
            if closed_by_marker(&live.last_row, &live.message_id) {
                live.last_row = notice.id().to_string();
            }
            batch.item(written(&notice, now_ms)?);
        }
        if let Some(end) = closing(
            &mut batch,
            turn,
            &live.last_row,
            Facts {
                notes: notes_of(self.turn_notes, turn),
                ..live.facts()
            },
        ) {
            cut_off(
                &mut batch,
                &mut live.calls,
                &live.first_written,
                &end,
                now_ms,
            )?;
            batch.item(written(&end, now_ms)?);
        }
        let effects = batch.commit()?.effects;
        self.unstored_changes = 0;
        out.changed.conversation = true;
        out.changed.status = true;
        out.changed.queue = true;
        self.forget_live();
        self.carry_out(effects, &mut out, now_ms)?;
        Ok(out)
    }

    /// The login of the agent's tool has changed: a turn that waits for an account is tried
    /// on the one that is there now. A turn that waits for anything else goes on waiting.
    pub fn login_changed(&mut self, now_ms: i64) -> Result<Outputs, ActorError> {
        match self.recorder.agent().live() {
            Some(Turn::Parked(parked)) if parked.wait.is_for_an_account() => self.retry(now_ms),
            _ => Ok(Outputs::default()),
        }
    }

    /// Starts the next attempt of the turn that waits for one.
    fn retry(&mut self, now_ms: i64) -> Result<Outputs, ActorError> {
        self.retry_as(now_ms, false)
    }

    /// Starts the next attempt of the turn that waits for one. `network_back`: it waited for
    /// the network, which was gone and is back.
    fn retry_as(&mut self, now_ms: i64, network_back: bool) -> Result<Outputs, ActorError> {
        if let Some(out) = self.settle_moved_wait(now_ms)? {
            return Ok(out);
        }
        let mut out = Outputs::default();
        if self.recorder.agent().import_held()
            || (self.recorder.transit_held() && self.recorder.agent().checkpointed_for_transit())
        {
            return Ok(out);
        }
        let Some(Turn::Parked(parked)) = self.recorder.agent().live() else {
            return Ok(out);
        };
        let turn = parked.id;
        // An older Host could already have parked this handoff ten or more times under
        // R121's alternating-refusal limit. Finish it on recovery without another launch.
        if let Some(failures) = self.recorder.agent().handoff_launch_failures()
            && failures >= launch_refused::HANDOFF_GIVE_UP
            && self.refused_launch(parked)
            && let Some(live) = self.live.as_ref()
        {
            let text = handoff_notice(failures, &parked.reason, failures::NOT_STARTED);
            let told = never_run(turn, &live.message_id, text, live.trace_id.clone());
            return self.finish_waiting(turn, Some(told), now_ms);
        }
        let mut batch = self.recorder.batch();
        let command = if network_back {
            Command::NetworkBack { turn }
        } else {
            Command::TurnRetried { turn }
        };
        if batch.command(command, now_ms).is_err() {
            return Ok(out);
        }
        self.network = None;
        // The next attempt has a spool of its own, read from its beginning. The cursor goes in
        // the same batch as the retry, always: it marks in the log where the attempt began, and
        // the replay after a restart seeds the attempt from what the log held before it
        // (`said::unfollowed_at_start`, which asserts it).
        batch.cursor(turn, 0, now_ms);
        let effects = batch.commit()?.effects;
        out.changed.status = true;
        self.carry_out(effects, &mut out, now_ms)?;
        Ok(out)
    }

    /// Reads on in the spools of the agent's turn and of its fork's, the fork's first: a
    /// fork that has begun to answer has read its message before the agent's own turn,
    /// ending, could give the message back.
    fn pump(&mut self, out: &mut Outputs, now_ms: i64) -> Result<(), ActorError> {
        self.pump_as(out, now_ms, Reading::All).map(|_| ())
    }

    /// [`Actor::pump`], reading the live turn's spool as far as `reading` says.
    fn pump_as(
        &mut self,
        out: &mut Outputs,
        now_ms: i64,
        reading: Reading,
    ) -> Result<Stepped, ActorError> {
        // What a step left to do is done before anything else is read.
        if let Some(effects) = self.step_owes.take() {
            self.carry_out(effects, out, now_ms)?;
        }
        self.pump_lingering(out, now_ms)?;
        self.pump_fork(out, now_ms)?;
        let stepped = self.pump_main(out, now_ms, reading)?;
        if stepped == Stepped::Wrote {
            return Ok(stepped);
        }
        self.after_main(out, now_ms)?;
        Ok(stepped)
    }

    /// What follows a reading of the live turn's spool.
    fn after_main(&mut self, out: &mut Outputs, now_ms: i64) -> Result<(), ActorError> {
        // A turn that ended before its process may have its exit in what was read already.
        self.pump_lingering(out, now_ms)?;
        self.fork_reconcile(out, now_ms)?;
        self.resume_deferred(out, now_ms)
    }

    /// Reads what is new in the live turn's spool and writes what it means to the log, one
    /// commit for each window: the records up to where the turn moved on to something else,
    /// or [`WINDOW`] of them. Reading one window, it stops once that window is written.
    fn pump_main(
        &mut self,
        out: &mut Outputs,
        now_ms: i64,
        reading: Reading,
    ) -> Result<Stepped, ActorError> {
        loop {
            // The turn is shown from before its first record is read, and its end after its
            // last one was.
            self.show_turn(now_ms);
            let Some(live) = self.live.as_ref().filter(|live| !live.over) else {
                return Ok(Stepped::Done);
            };
            let turn = live.turn;
            let spool = self.profile.spool_path_of(turn, live.attempt);
            let began = std::time::Instant::now();
            let read = SpoolReader::new(&spool)
                .read_window(live.offset, u64::MAX, WINDOW)
                .map_err(|error| io_error(&spool, error))?;
            held(&self.profile.session, "a window's read", began);
            let began = std::time::Instant::now();
            if read.records.is_empty() && read.damaged.is_empty() {
                return Ok(Stepped::Done);
            }
            out.damaged_lines += read.damaged.len();
            if read.records.iter().any(|record| record.is_final())
                && self.recover_transit_checkpoint(now_ms)?
            {
                out.changed.status = true;
                return Ok(Stepped::Done);
            }
            // Once the terminal record is in this read, a takeover marker cannot arrive
            // between the recovery check and ordinary settlement.
            if read.records.iter().any(|record| record.is_final())
                && let Some(recovered) = self.recover_takeover(now_ms)?
            {
                out.actions.extend(recovered.actions);
                out.changed.conversation = true;
                out.changed.status = true;
                out.changed.queue = true;
                return Ok(Stepped::Done);
            }
            let Some(live) = self.live.as_mut() else {
                return Ok(Stepped::Done);
            };

            let model = live.launch_model.clone().unwrap_or_default();
            let accounts = self.profile.accounts;
            let already_refused = self.recorder.agent().refused_live_binding();
            let mut batch = self.recorder.batch();
            let mut signals = Vec::new();
            let mut shown: Vec<String> = Vec::new();
            let mut aloud: Vec<Spoken> = Vec::new();
            // Where this reading stops before the end of what was read: after the record in
            // which the turn moved on to something else.
            let mut stopped_at: Option<u64> = None;
            let mut cut_short_candidate: Option<(Origin, bool, bool, Vec<u64>)> = None;
            let mut revealed_at = None;
            // Where this reading stops because the turn ended before its process
            // ([`lingering`]): the rest is that process's.
            let mut ended_until: Option<u64> = None;
            for (place, record) in read.records.iter().enumerate() {
                let t = record.t;
                let late = after_stop(record, batch.agent().stopping_since_ms());
                // What a stopped tool prints is not taken, but for its own end of the turn: it
                // settles what was being written when the Stop came, as the exit would, and the
                // turn ends for the user there. What it says of the messages it read does not
                // count: they end with the stopped turn.
                let stop_end = late
                    && matches!(&record.entry, Line::Out(line) if self.backend.ends_turn(line))
                    && lingering::ends_at_answer(live, batch.agent(), EndsAt::Stop);
                // But for words a lane found its tool read, by the tool's own record, while the
                // stopped attempt still holds them unread: they were read before the turn ended,
                // and are not given back to run again (issue 933). The reading is no output.
                let late_read = late
                    && !stop_end
                    && live
                        .steering
                        .confirmed_read_into(&record.entry, batch.agent(), turn);
                if late && !stop_end && !late_read {
                    continue;
                }
                if !late_read {
                    note_output(&mut live.last_output_ms, record);
                }
                let input_skipped = live.steering.input_skipped;
                let evidence = if stop_end {
                    None
                } else {
                    live.steering.record(&record.entry)
                };
                if !input_skipped && live.steering.input_skipped {
                    out.actions.push(Action::Stop {
                        turn,
                        socket: self.profile.socket_path_of(turn, live.attempt),
                        grace_ms: self.profile.stop_grace_ms,
                    });
                }
                let doing = told_activity(batch.agent());
                // What the shim says about the process means the same for every backend. A
                // command the agent refuses is about a turn that is no longer live: late news.
                match &record.entry {
                    Line::Shim(ShimEvent::Spawned { .. }) => {
                        // A launch that went through ends the count of its refusals.
                        self.refused = None;
                        let _ = batch.command(Command::TurnStarted { turn }, t);
                        // The note of the agent's fork this turn was given is told now.
                        if let Some(told) = self.fork.ran(turn, t)? {
                            batch.item(told);
                        }
                    }
                    Line::Shim(ShimEvent::SpawnFailed { error }) => {
                        let reason = error.clone();
                        let stopping = batch.agent().stopping().is_some();
                        // Nothing was given to the tool: a call's opening is tried again a
                        // few times with growing pauses, and then its caller is told why
                        // (issue 769); any other turn as the Python Host tries a launch it
                        // refused before anything was sent, or ended with its sender told
                        // (R121).
                        let mut said = None;
                        // The agent's folder went between the Host's look and the launch:
                        // the turn ends at once, as it would have before the launch. An
                        // opening keeps its own rule: the folder may be back by its next try.
                        let missing = failures::missing_folder(&reason);
                        let folder = missing
                            .filter(|_| !live.opening)
                            .map(launch_refused::folder_missing_notice);
                        if !stopping && folder.is_some() {
                            said = folder;
                        } else if !stopping {
                            let after = if live.opening {
                                match launch_refused::after_opening_refused(live.attempt) {
                                    launch_refused::Next::Wait { ms } => AfterRefusal::Wait {
                                        until_ms: t.saturating_add(ms),
                                    },
                                    launch_refused::Next::End => AfterRefusal::End {
                                        notice: launch_refused::opening_notice(
                                            live.attempt,
                                            &reason,
                                            missing,
                                        ),
                                    },
                                }
                            } else {
                                after_refusal(
                                    &mut self.refused,
                                    batch.agent(),
                                    turn,
                                    NO_TOOL,
                                    &reason,
                                    t,
                                )
                            };
                            match after {
                                AfterRefusal::Wait { until_ms } => {
                                    let park = Command::TurnParked {
                                        turn,
                                        wait: Wait::Retry {
                                            until_ms,
                                            resume: false,
                                        },
                                        kind: failures::NOT_STARTED.into(),
                                        reason: reason.clone(),
                                    };
                                    if batch.command(park, t).is_ok() {
                                        live.over = true;
                                        continue;
                                    }
                                }
                                AfterRefusal::End { notice } => said = Some(notice),
                            }
                        }
                        let failed = batch
                            .command(Command::StartFailed { turn, reason }, t)
                            .is_ok();
                        if failed && let Some(notice) = said {
                            let told =
                                never_run(turn, &live.message_id, notice, live.trace_id.clone());
                            batch.item(written(&told, t)?);
                        } else if failed
                            && !stopping
                            && let Some(marker) = failure_marker(Failure {
                                turn,
                                message_id: &live.message_id,
                                origin: &live.origin,
                                kind: failures::NOT_STARTED,
                                reason: error,
                                model: &model,
                                trace_id: live.trace_id.clone(),
                                resets: None,
                            })
                        {
                            batch.item(written(&marker, t)?);
                        }
                        if failed
                            && let Some(end) = closing(
                                &mut batch,
                                turn,
                                &live.last_row,
                                Facts {
                                    notes: notes_of(self.turn_notes, turn),
                                    ..live.facts()
                                },
                            )
                        {
                            batch.item(written(&end, t)?);
                        }
                        live.over = true;
                    }
                    Line::Shim(ShimEvent::Stopping { .. }) => live.stopped_by_shim = true,
                    Line::Shim(ShimEvent::Exited { signal, .. }) => {
                        live.over = true;
                        live.exit_signal = *signal;
                    }
                    Line::Shim(ShimEvent::Signalled { signal }) => {
                        live.outside.get_or_insert_with(|| signal.clone());
                    }
                    _ => {}
                }
                if !late_read {
                    live.interpreter.on_record(record, &mut signals);
                }
                for signal in signals.drain(..) {
                    let piece = match signal {
                        Signal::Bound { backend_session } => {
                            // Another conversation than the agent had, of a tool that has
                            // that one no more: the Host carried the conversation over.
                            let had = batch.agent().backend_session().map(str::to_string);
                            let command = Command::TurnBound {
                                turn,
                                backend_session,
                            };
                            if batch.command(command, t).is_ok()
                                && let Some(bound) = batch.agent().backend_session()
                                && let Some(had) =
                                    had.filter(|had| had != bound && !self.backend.keeps(had))
                            {
                                out.carried.push((had, bound.to_owned()));
                            }
                            continue;
                        }
                        Signal::Moved(activity) => {
                            let _ = batch.command(Command::TurnMoved { turn, activity }, t);
                            continue;
                        }
                        // The tool must not go on: its shim is told to end it. The turn ends
                        // when the process is gone, as the interpreter then says.
                        Signal::Halt => {
                            out.actions.push(Action::Stop {
                                turn,
                                socket: self.profile.socket_path_of(turn, live.attempt),
                                grace_ms: self.profile.stop_grace_ms,
                            });
                            continue;
                        }
                        Signal::Ended(outcome) => {
                            let outcome = if live.steering.input_skipped {
                                RunOutcome::Failed {
                                    reason:
                                        "Claude completed the input command without starting it"
                                            .into(),
                                }
                            } else {
                                outcome
                            };
                            // Ended from outside the Host, which was not asked to stop it: not
                            // the tool's failure, whatever it wrote as it went (issue 829).
                            let stopping = batch.agent().stopping().is_some();
                            let outcome =
                                outside::settled(outcome, live.outside.as_deref(), stopping);
                            // A tool process killed directly from outside (OOM / kill -9 / kill)
                            // without a Stop says so the same way on every backend (issue #889).
                            let outcome = if !stopping
                                && !live.stopped_by_shim
                                && live.outside.is_none()
                                && let Some(sig) = live.exit_signal
                                && matches!(outcome, RunOutcome::Interrupted { .. })
                            {
                                RunOutcome::Interrupted {
                                    reason: format!(
                                        "The turn's process was ended from outside ({}).",
                                        signal_name(sig)
                                    ),
                                }
                            } else {
                                outcome
                            };
                            if steering::recover_reads(
                                &mut batch,
                                self.backend.as_ref(),
                                &self.profile.cwd,
                                live.open_rows(),
                                t,
                                out,
                            )? {
                                revealed_at = Some(t);
                            }
                            live.steering.finish_read(&mut batch, t)?;
                            let (outcome, parent_facts) = match live.steering.parent() {
                                Some((outcome, facts, closes)) => {
                                    live.last_row.clone_from(closes);
                                    (outcome.clone(), Some(facts.clone()))
                                }
                                None => (outcome, None),
                            };
                            // An attempt that was stopped for its account did not fail: the
                            // turn waits for an account, and the pool is told that nothing
                            // of it runs. One that completed all the same is the turn's end.
                            if live.for_account
                                && outcome != RunOutcome::Completed
                                && batch.agent().stopping().is_none()
                            {
                                let most = recovery::ACCOUNT_WAIT_MOST_MS + POOL_MARGIN_MS;
                                let parked = Command::TurnParked {
                                    turn,
                                    wait: Wait::account(t + most),
                                    kind: failures::USAGE_LIMIT.to_string(),
                                    reason: STOPPED_FOR_AN_ACCOUNT.to_string(),
                                };
                                if batch.command(parked, t).is_ok() {
                                    live.for_account = false;
                                    live.drafts.clear();
                                    live.tools.clear();
                                    live.calls.clear();
                                    let events = self.shown.settle("interrupted", t);
                                    self.shown_events.extend(events);
                                    self.stopped_for_pool = true;
                                    continue;
                                }
                            }
                            // An attempt that failed on something that passes is not the
                            // turn's end: the turn waits, and is tried again.
                            if let RunOutcome::Failed { reason } = &outcome
                                && batch.agent().stopping().is_none()
                            {
                                let kind = failures::classify_error(reason);
                                let waits = batch.agent().live().map(Turn::account_waits);
                                let waits = waits.unwrap_or_default();
                                let offline = batch.agent().live().map_or(0, Turn::offline);
                                // When the account has usage again, where the tool said so
                                // with a usage limit.
                                let resets_at_ms = live
                                    .reset_to_wait_for(t)
                                    .filter(|_| kind == failures::USAGE_LIMIT);
                                // Its last row is still its message only while no attempt
                                // has said or begun anything; and the turn's own record
                                // counts the tools of every attempt, across a restart too.
                                let tools_before = match batch.agent().live() {
                                    Some(Turn::Running(running)) => running.tool_count,
                                    _ => 0,
                                };
                                let nothing_done =
                                    !closed_by_marker(&live.last_row, &live.message_id)
                                        && live.tool_count == 0
                                        && tools_before == 0
                                        && live.said.is_empty()
                                        && live.steering.separate.is_none();
                                let wait = match recovery::after_failed_attempt(
                                    recovery::Failed {
                                        kind,
                                        attempt: live.attempt,
                                        account_waits: waits.count,
                                        offline,
                                        account_wait_since_ms: waits.since_ms,
                                        nothing_done,
                                        busy: failures::provider_busy(reason),
                                        in_call: live.in_call,
                                        resets_at_ms,
                                        now_ms: t,
                                    },
                                    accounts,
                                ) {
                                    recovery::Next::Retry { after_ms, resume } => {
                                        Some(Wait::Retry {
                                            until_ms: t + after_ms,
                                            resume,
                                        })
                                    }
                                    recovery::Next::Account { until_ms } => Some(Wait::Account {
                                        until_ms,
                                        resets_at_ms,
                                    }),
                                    // The Host checks the network at once: the turn's wait
                                    // is new, and nothing is known of it yet.
                                    recovery::Next::Network { until_ms, resume } => {
                                        Some(Wait::Network { until_ms, resume })
                                    }
                                    recovery::Next::Pool { .. }
                                        if kind == failures::USAGE_LIMIT
                                            && self.pool.as_ref().is_some_and(|pool| {
                                                pool.login_changed_since_dispatch(
                                                    turn,
                                                    live.attempt,
                                                )
                                            }) =>
                                    {
                                        // This attempt crossed a login change. Try its turn on
                                        // the current login before stopping the rest of the pool.
                                        Some(Wait::Retry {
                                            until_ms: t,
                                            resume: !nothing_done,
                                        })
                                    }
                                    recovery::Next::Pool { plan } => {
                                        let pool = self.pool.as_ref();
                                        let waits = pool.is_some_and(|pool| {
                                            pool.failed(turn, plan, resets_at_ms, t)
                                        });
                                        let until_ms = recovery::pool_wait_until(resets_at_ms, t)
                                            + POOL_MARGIN_MS;
                                        // The reset the wait shows is the pool's: none while
                                        // another seat would take the turn, and the first
                                        // seat's that regains room where none would.
                                        let shown = pool.map_or(resets_at_ms, |pool| {
                                            pool.shown_reset(resets_at_ms, t)
                                        });
                                        waits.then_some(Wait::Account {
                                            until_ms,
                                            resets_at_ms: shown,
                                        })
                                    }
                                    recovery::Next::Fail
                                    | recovery::Next::Offline { .. }
                                    | recovery::Next::NetworkGone => None,
                                };
                                if let Some(wait) = wait {
                                    let parked = Command::TurnParked {
                                        turn,
                                        wait,
                                        kind: kind.to_string(),
                                        reason: reason.clone(),
                                    };
                                    if batch.command(parked, t).is_ok() {
                                        // What the attempt was writing when it failed is
                                        // not said: the next one says it.
                                        live.drafts.clear();
                                        live.tools.clear();
                                        live.calls.clear();
                                        // Nor does anything of it still run for those who
                                        // watch.
                                        let events = self.shown.settle("interrupted", t);
                                        self.shown_events.extend(events);
                                        continue;
                                    }
                                }
                            }
                            // What is said of the end, and whether that row closes the turn.
                            let told = match &outcome {
                                // It went because it was told to: nothing to explain.
                                _ if batch.agent().stopping().is_some() => None,
                                RunOutcome::Failed { reason } => failure_marker(Failure {
                                    turn,
                                    message_id: &live.message_id,
                                    origin: &live.origin,
                                    kind: failures::classify_error(reason),
                                    reason,
                                    model: &model,
                                    trace_id: live.trace_id.clone(),
                                    resets: live.reset_to_wait_for(t).map(|at_ms| {
                                        failures::Resets {
                                            at_ms,
                                            said_at_ms: t,
                                        }
                                    }),
                                })
                                .map(|marker| {
                                    let closes = closed_by_marker(&live.last_row, &live.message_id);
                                    (marker, closes)
                                }),
                                RunOutcome::Interrupted { reason } => {
                                    let name = turn_name(&live.message_id);
                                    let trace = live.trace_id.clone();
                                    let code = "turn-interrupted";
                                    Some((ending_notice(turn, name, code, reason, trace), true))
                                }
                                RunOutcome::Completed | RunOutcome::Stopped { .. } => None,
                            };
                            if matches!(outcome, RunOutcome::Interrupted { .. }) {
                                cut_short_candidate = Some((
                                    live.origin.clone(),
                                    stopping,
                                    live.stopped_by_shim,
                                    Self::cut_short_seqs(batch.agent(), turn),
                                ));
                            }
                            let ended = batch
                                .command(Command::TurnEnded { turn, outcome }, t)
                                .is_ok();
                            if let (true, Some((notice, closing_row))) = (ended, told) {
                                if closing_row {
                                    live.last_row = notice.id().to_string();
                                }
                                batch.item(written(&notice, t)?);
                            }
                            if ended
                                && let Some(end) = closing(
                                    &mut batch,
                                    turn,
                                    &live.last_row,
                                    Facts {
                                        notes: notes_of(self.turn_notes, turn),
                                        ..parent_facts.unwrap_or_else(|| live.facts())
                                    },
                                )
                            {
                                cut_off(&mut batch, &mut live.calls, &live.first_written, &end, t)?;
                                batch.item(written(&end, t)?);
                            }
                            continue;
                        }
                        Signal::Live(reply) => {
                            if !shown.contains(&reply.id) {
                                shown.push(reply.id.clone());
                            }
                            show(&mut live.drafts, turn, &live.origin, reply, t);
                            continue;
                        }
                        Signal::Glimpse(glimpse) => {
                            // A plan the tool changes is work: what was said before it was said
                            // along the way.
                            if let clarp_kernel::live::Glimpse::Plan { steps, .. } = &glimpse
                                && let Some(followed) = live.said.plan(steps)
                            {
                                follow(&mut batch, followed, turn, t)?;
                            }
                            // Of the turn that is shown, and of no other: what a turn that
                            // is over still says is not given to the one after it.
                            if let Some((_, name)) =
                                self.shown_turn.as_ref().filter(|(held, _)| *held == turn)
                            {
                                let events = self.shown.show(&glimpse, Some(name), t);
                                self.shown_events.extend(events);
                            }
                            continue;
                        }
                        Signal::Model(named) => {
                            live.model = Some(named);
                            continue;
                        }
                        Signal::Usage {
                            tokens_in,
                            tokens_out,
                        } => {
                            live.tokens = Some((tokens_in, tokens_out));
                            continue;
                        }
                        Signal::Total {
                            tokens_in,
                            tokens_out,
                        } => {
                            live.total = Some((tokens_in, tokens_out));
                            continue;
                        }
                        Signal::Context { tokens } => {
                            live.context = Some(tokens);
                            continue;
                        }
                        Signal::Compacted(record) => {
                            live.compacted = compaction::newest(live.compacted, Some(record));
                            continue;
                        }
                        Signal::Concluded => {
                            live.concluded = true;
                            continue;
                        }
                        Signal::Answered => {
                            live.answered = true;
                            continue;
                        }
                        Signal::Limits(said) => {
                            live.limits = Some((t, said));
                            continue;
                        }
                        Signal::OutUntil { at_ms } => {
                            live.out_until_ms = Some(at_ms);
                            continue;
                        }
                        Signal::ProviderUsage(used) => {
                            live.provider_usage = used;
                            continue;
                        }
                        Signal::TurnCost { micros } => {
                            live.per_turn_cost = Some(micros);
                            continue;
                        }
                        Signal::Cost { micros } => {
                            live.cost = Some(micros);
                            continue;
                        }
                        Signal::Reply(mut reply) => {
                            // The finished reply takes the place of the one being written.
                            live.drafts.retain(|draft| draft.id != reply.id);
                            reply.trace_id = live.trace_id.clone();
                            reply.origin = live.origin.clone();
                            // Whose words these are: the agent's own session with its tool.
                            reply.backend_session =
                                batch.agent().backend_session().map(str::to_owned);
                            let speak = if let Some(separate) = &live.steering.separate {
                                reply.turn = separate.turn.0;
                                reply.trace_id.clone_from(&separate.message.trace_id);
                                reply.origin = separate.reply_origin();
                                separate.message.speak
                            } else {
                                live.speak
                            };
                            let has_teams = self.teams.is_some();
                            let (text, idle) =
                                kept_words(std::mem::take(&mut reply.text), &reply.origin);
                            reply.text = text;
                            if idle && has_teams {
                                teams::record_noop(&mut batch, &reply.id, t)?;
                            }
                            if has_teams {
                                teams::capture(&mut batch, &reply, t)?;
                            }
                            let followed = live.said.reply(
                                &reply.id,
                                !reply.text.trim().is_empty(),
                                !reply.tools.is_empty(),
                                Some(Shown {
                                    hub: &mut self.shown,
                                    now: t,
                                    events: &mut self.shown_events,
                                }),
                            );
                            follow(&mut batch, followed, turn, t)?;
                            // What the reply marks for the ear waits to be spoken from the
                            // moment the reply is in the conversation.
                            if speak {
                                let trace = reply.trace_id.as_deref();
                                for line in lines_of(&reply.id, reply.turn, &reply.text, trace, t) {
                                    batch.item(record_item(kind::LINE, line.id.clone(), &line, t)?);
                                    aloud.push(line);
                                }
                            }
                            Entry::Reply(reply)
                        }
                        Signal::Tool(mut call) => {
                            call.origin = live.origin.clone();
                            call.trace_id = live.trace_id.clone();
                            if let Some(separate) = &live.steering.separate {
                                call.turn = separate.turn.0;
                                call.trace_id.clone_from(&separate.message.trace_id);
                                call.origin = separate.reply_origin();
                            }
                            // A call no message carries is a row, and work, when it begins.
                            let known = live.tools.iter().any(|tool| tool.id == call.id);
                            if call.reply.is_none()
                                && (call.status == ToolStatus::Running || !known)
                            {
                                follow(&mut batch, live.said.work(), turn, t)?;
                            }
                            // Every call is counted once, when it is first seen, also one that
                            // comes already done (a file change): as those who watch the turn
                            // are shown it (issue 801).
                            if live.counted.insert(call.id.clone()) {
                                live.tool_count = live.tool_count.saturating_add(1);
                                if call.status != ToolStatus::Running {
                                    live.came_done = live.came_done.saturating_add(1);
                                }
                            }
                            follow_tool(&mut live.tools, &mut live.calls, &call);
                            Entry::Tool(call)
                        }
                        Signal::Notice(notice) => Entry::Notice(notice),
                    };
                    // A part of a row is no row: the row it is a part of stays the last.
                    if piece.part_of().is_none() {
                        if let Some(separate) = live.steering.separate.as_mut() {
                            separate.closes = piece.id().to_string();
                        } else {
                            live.last_row = piece.id().to_string();
                        }
                    }
                    // A call that is a row by itself and is written again keeps the time of
                    // its first writing.
                    let at = match &piece {
                        Entry::Tool(call) if call.reply.is_none() => {
                            *live.first_written.entry(call.id.clone()).or_insert(t)
                        }
                        _ => t,
                    };
                    batch.item(written(&piece, at)?);
                }
                if let Some(event) = evidence {
                    let facts = live.facts();
                    let rows = conversation::OpenRows {
                        drafts: &live.drafts,
                        calls: &live.calls,
                    };
                    let read_before = out.joined_reads.len();
                    let separate_before = live.steering.separate.is_some();
                    if let Some(sharing) = live.steering.observe(
                        &event,
                        &mut batch,
                        facts,
                        (&live.last_row, rows),
                        t,
                        out,
                    )? {
                        // The user's own message carries the app's audio setting now: it
                        // turns the turn's speech on or off. Another sender's can only
                        // ask for it.
                        // A call's turn is speech by nature: a message read into it may only
                        // ask for speech, never turn it off.
                        if sharing.user && !live.in_call {
                            live.speak = sharing.speak;
                        } else {
                            live.speak |= sharing.speak;
                        }
                        if sharing.revealed {
                            revealed_at = Some(t);
                        }
                        out.changed.status = true;
                    }
                    // A message read into the turn closes what the turn said before it.
                    if out.joined_reads.len() > read_before {
                        let own_turn = !separate_before && live.steering.separate.is_some();
                        let shown = Shown {
                            hub: &mut self.shown,
                            now: t,
                            events: &mut self.shown_events,
                        };
                        live.said.read(own_turn, shown);
                        // Those who watch the turn are told what it read: its working line goes
                        // below the newest of them (issue 808).
                        let read: Vec<String> = out.joined_reads[read_before..]
                            .iter()
                            .map(|read| read.row.clone())
                            .collect();
                        let events = self.shown.read_rows(&read, t);
                        self.shown_events.extend(events);
                    }
                }
                // The turn ends for the user at its tool's own end line, while the process goes
                // on a moment longer: where the tool said its answer is whole and nothing else
                // of the turn is owed, or where it was stopped.
                let answered = std::mem::take(&mut live.answered);
                let ends_at = if stop_end {
                    Some(EndsAt::Stop)
                } else if answered && lingering::ends_at_answer(live, batch.agent(), EndsAt::Answer)
                {
                    Some(EndsAt::Answer)
                } else {
                    None
                };
                if let Some(at) = ends_at {
                    live.steering.finish_read(&mut batch, t)?;
                    // A stopped turn is told stopped, whatever the tool said.
                    let outcome = match at {
                        EndsAt::Answer => RunOutcome::Completed,
                        EndsAt::Stop => RunOutcome::Interrupted {
                            reason: "the turn was stopped".to_string(),
                        },
                    };
                    if batch
                        .command(Command::TurnEnded { turn, outcome }, t)
                        .is_ok()
                    {
                        if let Some(end) = closing(
                            &mut batch,
                            turn,
                            &live.last_row,
                            Facts {
                                notes: notes_of(self.turn_notes, turn),
                                ..live.facts()
                            },
                        ) {
                            cut_off(&mut batch, &mut live.calls, &live.first_written, &end, t)?;
                            batch.item(written(&end, t)?);
                        }
                        live.ended_at = Some(at);
                        ended_until =
                            Some(read.ends.get(place).copied().unwrap_or(read.next_offset));
                        break;
                    }
                }
                // The turn moved on to something else: what was read up to here is written
                // down by itself, and how the agent stood is noted, before what came after.
                if !live.over && told_activity(batch.agent()) != doing {
                    stopped_at = Some(read.ends.get(place).copied().unwrap_or(read.next_offset));
                    break;
                }
            }
            let read_until = stopped_at.or(ended_until).unwrap_or(read.next_offset);
            if live.over
                && batch
                    .agent()
                    .live()
                    .is_some_and(|held| held.id() == turn && held.has_process())
            {
                // The process is gone and its backend did not say how the turn went.
                let reason = "the tool ended and nothing said how";
                if steering::recover_reads(
                    &mut batch,
                    self.backend.as_ref(),
                    &self.profile.cwd,
                    live.open_rows(),
                    now_ms,
                    out,
                )? {
                    revealed_at = Some(now_ms);
                }
                live.steering.finish_read(&mut batch, now_ms)?;
                let stopping = batch.agent().stopping().is_some();
                cut_short_candidate = Some((
                    live.origin.clone(),
                    stopping,
                    live.stopped_by_shim,
                    Self::cut_short_seqs(batch.agent(), turn),
                ));
                let outcome = RunOutcome::Interrupted {
                    reason: reason.to_string(),
                };
                let ended = batch
                    .command(Command::TurnEnded { turn, outcome }, now_ms)
                    .is_ok();
                if ended && !stopping {
                    let notice = ending_notice(
                        turn,
                        turn_name(&live.message_id),
                        "turn-interrupted",
                        reason,
                        live.trace_id.clone(),
                    );
                    live.last_row = notice.id().to_string();
                    batch.item(written(&notice, now_ms)?);
                }
                if ended
                    && let Some(end) = closing(
                        &mut batch,
                        turn,
                        &live.last_row,
                        Facts {
                            notes: notes_of(self.turn_notes, turn),
                            ..live.facts()
                        },
                    )
                {
                    cut_off(
                        &mut batch,
                        &mut live.calls,
                        &live.first_written,
                        &end,
                        now_ms,
                    )?;
                    batch.item(written(&end, now_ms)?);
                }
            }
            let wrote = !batch.is_empty();
            if wrote {
                batch.cursor(turn, read_until, now_ms);
            }
            held(&self.profile.session, "a window's records", began);
            let began = std::time::Instant::now();
            let committed = batch.commit()?;
            held(&self.profile.session, "a window's commit", began);
            if let Some(at) = revealed_at {
                let events = self
                    .shown
                    .set_turn_audience(clarp_kernel::coordination::USER, at);
                self.shown_events.extend(events);
            }
            if !already_refused && self.recorder.agent().refused_live_binding() {
                clarp_backend::past::report_refused_session(self.backend.id());
            }
            live.offset = read_until;
            for line in &aloud {
                self.speech.apply(line);
                out.changed.speech = true;
            }
            if wrote {
                self.unstored_changes = 0;
                out.changed.conversation = true;
                out.changed.status |= !committed.events.is_empty();
            }
            let base = self.recorder.last_seq() * REVISION_STEP;
            for draft in &mut live.drafts {
                if shown.contains(&draft.id) {
                    self.unstored_changes += 1;
                    draft.revision = base + self.unstored_changes.min(REVISION_STEP - 1);
                    self.shown_revision = draft.revision;
                    out.changed.conversation = true;
                }
            }
            let over = live.over;
            let lingers = live.ended_at.is_some();
            self.say_owed_compaction()?;
            // The turn is over when its attempt is and it does not wait for another. One that
            // ended before its process is followed to its exit.
            if lingers {
                self.linger(now_ms);
            } else if over && self.recorder.agent().live().map(Turn::id) != Some(turn) {
                self.forget_live();
            }
            if let Some((origin, was_stopping, was_stopped_by_shim, seqs)) = cut_short_candidate
                && let Some(note) = self.maybe_cut_short_note(
                    turn,
                    &origin,
                    was_stopping,
                    was_stopped_by_shim,
                    &seqs,
                )?
            {
                out.cut_short = Some(note);
            }
            // Reading one window, what follows from it waits for the next step: what the window
            // wrote is shown first.
            if reading == Reading::Window {
                self.step_owes = Some(committed.effects);
            } else {
                self.carry_out(committed.effects, out, now_ms)?;
            }
            // That nothing of the turn runs any more is in the log: the pool is told.
            if std::mem::take(&mut self.stopped_for_pool)
                && let Some(pool) = &self.pool
            {
                pool.stopped(now_ms);
            }
            if let Some(until) = stopped_at {
                // What could not be read after that point is found again by the next reading.
                let again = read.damaged.iter().filter(|line| line.offset >= until);
                out.damaged_lines = out.damaged_lines.saturating_sub(again.count());
                out.passed.push(self.status());
            }
            // One window is in the log: a step ends here, for what it wrote to be shown before
            // anything follows from it.
            if reading == Reading::Window {
                return Ok(Stepped::Wrote);
            }
        }
    }
}

/// How long one stage of a request may hold the agent's thread before the journal says which
/// stage it was (issue 848), as the Host's own guards of a whole request say it.
const SLOW_STAGE: std::time::Duration = std::time::Duration::from_secs(2);

/// Tells the journal that a stage of reading the agent's spool, begun then, held its thread
/// long. Says nothing of one that did not.
fn held(session: &str, what: &str, began: std::time::Instant) {
    let held = began.elapsed();
    if held >= SLOW_STAGE {
        eprintln!(
            "clarp-host: the thread of agent {session} was held {} ms by {what}",
            held.as_millis()
        );
    }
}

/// Where a step of a spool reading ([`Actor::spool_step`]) left it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Stepped {
    /// It wrote one window to the log and stopped there. What the turn's live view shows of it
    /// can be sent now ([`Actor::take_shown`]). Take the next step at once, before anything
    /// else is asked of the actor: that step does what follows from the window. Until then the
    /// agent's [`Actor::status`] may name a next turn the actor has not taken up: tell it, with
    /// these outputs, after that step.
    Wrote,
    /// The spool may hold more: another step reads on. Something else may be asked first.
    More,
    /// Nothing more was there to read.
    Done,
}

/// How far [`Actor::pump`] reads the live turn's spool.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Reading {
    /// To its end.
    All,
    /// One window of it.
    Window,
}

/// What an app is told the turn that holds the agent is doing: a turn that has not started
/// yet, or waits between two attempts, is told as thinking.
fn told_activity(agent: &clarp_kernel::agent::Agent) -> Option<Activity> {
    match agent.live() {
        Some(Turn::Running(turn)) => Some(turn.activity.clone()),
        Some(_) => Some(Activity::Thinking),
        None => None,
    }
}
