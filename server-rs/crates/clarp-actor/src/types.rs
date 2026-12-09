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
    pub(super) fn from_message(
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
pub(super) fn follow_tool(running: &mut Vec<LiveTool>, calls: &mut Vec<ToolCall>, call: &ToolCall) {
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


/// Which message a trace is of: its id, sender and origin.
pub(super) fn trace_owner_of(message: &Message) -> TraceOwner {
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
pub(super) fn notes_of(kept: (u64, u32), turn: TurnId) -> u32 {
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
pub(super) struct TraceOwner {
    pub(super) id: String,
    #[serde(default)]
    pub(super) sender: String,
    pub(super) origin: String,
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

/// The name a turn is shown under: the trace its message was sent under, or one made of the
/// message's own name where it has none.
pub(super) fn shown_name(trace_id: Option<&str>, message_id: &str) -> String {
    match trace_id {
        Some(trace) if !trace.is_empty() => trace.to_string(),
        _ => format!("turn-{}", turn_name(message_id)),
    }
}


/// How long one stage of a request may hold the agent's thread before the journal says which
/// stage it was (issue 848), as the Host's own guards of a whole request say it.
pub(super) const SLOW_STAGE: std::time::Duration = std::time::Duration::from_secs(2);

/// Tells the journal that a stage of reading the agent's spool, begun then, held its thread
/// long. Says nothing of one that did not.
pub(super) fn held(session: &str, what: &str, began: std::time::Instant) {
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
pub(super) enum Reading {
    /// To its end.
    All,
    /// One window of it.
    Window,
}

/// What an app is told the turn that holds the agent is doing: a turn that has not started
/// yet, or waits between two attempts, is told as thinking.
pub(super) fn told_activity(agent: &clarp_kernel::agent::Agent) -> Option<Activity> {
    match agent.live() {
        Some(Turn::Running(turn)) => Some(turn.activity.clone()),
        Some(_) => Some(Activity::Thinking),
        None => None,
    }
}
