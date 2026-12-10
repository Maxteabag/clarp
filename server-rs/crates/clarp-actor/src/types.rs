//! Public and internal data types shared across [`Actor`](super::Actor) modules.

use super::*;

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
pub(super) fn attempt_name(turn: TurnId, attempt: u32) -> String {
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

pub(super) fn opening_message(message: &Message) -> bool {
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
#[path = "types_status.rs"]
mod status;
pub use status::*;
pub(crate) use status::{
    Reading, TraceOwner, follow_tool, held, notes_of, shown_name, told_activity, trace_owner_of,
};
