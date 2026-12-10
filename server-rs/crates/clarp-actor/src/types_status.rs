//! Public and internal data types shared across [`Actor`](super::Actor) modules.

use super::*;

/// What an actor is told about its agent. It does not change while the actor lives.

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
    pub(crate) fn from_message(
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
pub(crate) fn follow_tool(running: &mut Vec<LiveTool>, calls: &mut Vec<ToolCall>, call: &ToolCall) {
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
pub(crate) fn trace_owner_of(message: &Message) -> TraceOwner {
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
pub(crate) fn notes_of(kept: (u64, u32), turn: TurnId) -> u32 {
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
pub(crate) struct TraceOwner {
    pub(crate) id: String,
    #[serde(default)]
    pub(crate) sender: String,
    pub(crate) origin: String,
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
pub(crate) fn shown_name(trace_id: Option<&str>, message_id: &str) -> String {
    match trace_id {
        Some(trace) if !trace.is_empty() => trace.to_string(),
        _ => format!("turn-{}", turn_name(message_id)),
    }
}


/// How long one stage of a request may hold the agent's thread before the journal says which
/// stage it was (issue 848), as the Host's own guards of a whole request say it.
pub(crate) const SLOW_STAGE: std::time::Duration = std::time::Duration::from_secs(2);

/// Tells the journal that a stage of reading the agent's spool, begun then, held its thread
/// long. Says nothing of one that did not.
pub(crate) fn held(session: &str, what: &str, began: std::time::Instant) {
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
pub(crate) enum Reading {
    /// To its end.
    All,
    /// One window of it.
    Window,
}

/// What an app is told the turn that holds the agent is doing: a turn that has not started
/// yet, or waits between two attempts, is told as thinking.
pub(crate) fn told_activity(agent: &clarp_kernel::agent::Agent) -> Option<Activity> {
    match agent.live() {
        Some(Turn::Running(turn)) => Some(turn.activity.clone()),
        Some(_) => Some(Activity::Thinking),
        None => None,
    }
}
