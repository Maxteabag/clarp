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


mod books;
mod commands;
mod open;
mod pump;
mod queries;
mod retries;
mod session_ops;
mod shown;
mod turn_failures;
mod turn_run;
mod types;

pub use open::{
    BooksSnapshot, DormantLogMeta, dormant_after, dormant_before, dormant_delivery, dormant_tail,
};
pub(crate) use queries::explain_into;
pub use types::{
    Action, ActorError, ByHand, Changed, CutShort, GoesFirst, ImportedRow, JobEvent, JoinedRead,
    Kept, LaunchDefaults, LaunchPreferences, LiveStatus, LiveTool, MADE_WAY, Marks, Noted,
    OpeningOrder, Outputs, Pooled, Profile, QueueItemStatus, QueueState, Sent, ShimOrder, Status,
    Steered, Steering, Stepped, TRACE_TAKEN, TRANSIT_ROW, TakenOver, TraceTaken, TurnFate, Waiting,
};

use turn_failures::{
    AfterRefusal, Facts, Failure, NO_TOOL, after_refusal, attempt_of, closed_by_marker,
    closing, compaction_said, cut_off, ending_notice, failure_marker, follow, handoff_notice, kept,
    kept_words, never_run, resets_of, show, signal_name, turn_name, written,
};
use open::{after_stop, io_error, record_item, records, write_whole};
use queries::{message_at, read_message_at};
use types::{
    Reading, TraceOwner, follow_tool, held, notes_of, opening_message, shown_name, told_activity,
    trace_owner_of,
};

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

/// What a turn that waits for an account says of itself to those who watch.
const ACCOUNT_WAIT: &str = "Waiting for an account with available usage";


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

