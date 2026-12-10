use serde::{Deserialize, Serialize};
use serde_json::Value;

/// How long a job may be silent before it counts as lost, unless it says otherwise.
pub const DEFAULT_HEARTBEAT_TIMEOUT_MS: i64 = 600_000;
pub(super) const MIN_HEARTBEAT_TIMEOUT_MS: i64 = 30_000;
pub(super) const MAX_HEARTBEAT_TIMEOUT_MS: i64 = 24 * 60 * 60 * 1_000;
/// The longest progress line that is kept.
pub const PROGRESS_MAX: usize = 500;
pub(super) const KIND_MAX: usize = 40;
pub(super) const TITLE_MAX: usize = 120;
pub(super) const TEXT_MAX: usize = 1_000;
pub(super) const PATH_MAX: usize = 4_096;
/// An id of this form belongs to what a tool reports of its own tasks, never to a worker.
pub(super) const RESERVED_PREFIX: &str = "claude-task:";

/// Reasons a job ended that say nobody heard from it any more, not that its work failed.
pub const LOST_REASONS: [&str; 3] = ["heartbeat_expired", "worker_vanished", "heartbeat_lost"];

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum JobStatus {
    Queued,
    Running,
    Succeeded,
    Failed,
    Cancelled,
}

impl JobStatus {
    pub fn is_active(self) -> bool {
        matches!(self, Self::Queued | Self::Running)
    }

    pub fn is_terminal(self) -> bool {
        !self.is_active()
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Queued => "queued",
            Self::Running => "running",
            Self::Succeeded => "succeeded",
            Self::Failed => "failed",
            Self::Cancelled => "cancelled",
        }
    }
}

/// The process that speaks for a run. A pid of 0 and an empty token mean nobody is named:
/// then anyone who knows the generation may report.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct Worker {
    #[serde(default)]
    pub pid: u32,
    /// What tells this process from a later one with the same pid: when it started.
    #[serde(default)]
    pub start_token: String,
}

impl Worker {
    pub fn none() -> Self {
        Self::default()
    }
}

/// A job as it stands.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Job {
    pub id: String,
    pub kind: String,
    pub title: String,
    #[serde(default)]
    pub detail: String,
    pub status: JobStatus,
    /// Which run of this id this is, counted from 1.
    pub generation: u64,
    /// The number of its newest change. Numbers grow across the whole Host.
    pub revision: u64,
    pub started_at_ms: i64,
    pub updated_at_ms: i64,
    /// When it was last heard from. Kept in memory between changes: see [`JobBook::beat`].
    #[serde(default)]
    pub heartbeat_at_ms: Option<i64>,
    pub heartbeat_timeout_ms: i64,
    /// What the last sign of life was: a registration, a start, a heartbeat.
    #[serde(default)]
    pub heartbeat_source: String,
    #[serde(default)]
    pub worker: Worker,
    #[serde(default)]
    pub terminal_at_ms: Option<i64>,
    #[serde(default)]
    pub terminal_reason: String,
    #[serde(default)]
    pub cancelled_at_ms: Option<i64>,
    #[serde(default)]
    pub progress_text: String,
    #[serde(default)]
    pub progress_at_ms: Option<i64>,
    #[serde(default)]
    pub log_path: String,
    #[serde(default)]
    pub worker_cwd: String,
    /// The trace of the owner's turn that registered this run, when it was registered in one.
    #[serde(default)]
    pub started_trace_id: String,
    #[serde(default)]
    pub metadata: Value,
}

impl Job {
    pub fn provider_owned(&self) -> bool {
        self.heartbeat_source == "provider_event"
    }
    /// The name a worker is given for its run: what it reports under.
    pub fn handle(&self) -> String {
        format!("bg1:{}:{}", self.generation, self.id)
    }

    /// Nobody heard from it any more: it was ended for that, which says nothing of its work.
    pub fn lost(&self) -> bool {
        LOST_REASONS.contains(&self.terminal_reason.as_str())
    }

    /// What became of the work, as far as anyone knows: `pending` while it runs, `unknown`
    /// when its worker was lost, else the status it ended with.
    pub fn outcome_state(&self) -> &'static str {
        if self.lost()
            || self.provider_owned()
                && matches!(
                    self.metadata["provider_state"].as_str(),
                    Some("stopped" | "unknown")
                )
        {
            "unknown"
        } else if self.status.is_active() {
            "pending"
        } else {
            self.status.as_str()
        }
    }

    /// The newer of its heartbeat and its progress line.
    pub fn last_sign_ms(&self) -> i64 {
        self.heartbeat_at_ms
            .unwrap_or(self.updated_at_ms)
            .max(self.progress_at_ms.unwrap_or(0))
    }
}

/// Reads a handle: the job's id and the run it names. A bare id names the first run.
pub fn parse_handle(raw: &str) -> (String, u64) {
    if let Some(rest) = raw.strip_prefix("bg1:")
        && let Some((generation, id)) = rest.split_once(':')
        && !id.is_empty()
        && !generation.is_empty()
        && generation.bytes().all(|b| b.is_ascii_digit())
        && let Ok(generation) = generation.parse()
    {
        return (id.to_string(), generation);
    }
    (raw.to_string(), 1)
}

/// What is written to the log for a change of a job: the job as it is after the change.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct JobRecord {
    pub job: Job,
    pub at_ms: i64,
    /// What the job's timeline says of this change. Empty for a plain change of state.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub note: String,
    /// Whether the change is an entry of the timeline at all. Naming the log file is not.
    #[serde(default = "yes", skip_serializing_if = "is_yes")]
    pub timeline: bool,
}

fn yes() -> bool {
    true
}

fn is_yes(value: &bool) -> bool {
    *value
}

/// A sign of life that is not written down: see [`JobBook::beat`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Beat {
    pub id: String,
    pub at_ms: i64,
    pub source: String,
    pub worker: Worker,
}

/// What a worker or a person asks of a job.
#[derive(Debug, Clone, PartialEq)]
pub enum JobCommand {
    /// A worker registers a run, or says again that it has it.
    Register {
        /// Register before a worker has adopted this generation.
        queued: bool,
        id: String,
        kind: String,
        title: String,
        detail: String,
        worker: Worker,
        /// A job that was cancelled starts again only when this is said.
        restart_cancelled: bool,
        started_trace_id: String,
        heartbeat_timeout_ms: Option<i64>,
        metadata: Value,
    },
    /// The worker has started the work.
    Start {
        id: String,
        generation: Option<u64>,
        worker: Worker,
    },
    /// The worker is alive.
    Heartbeat {
        id: String,
        generation: Option<u64>,
        worker: Worker,
        source: String,
    },
    /// The worker is done. `failed` is why, when the work did not succeed.
    Finish {
        id: String,
        generation: u64,
        worker: Worker,
        failed: Option<String>,
    },
    /// Someone ends the job. With a generation, only that run.
    Cancel {
        id: String,
        expected_generation: Option<u64>,
        reason: String,
    },
    /// The worker says how far it is.
    Progress {
        id: String,
        generation: u64,
        text: String,
    },
    /// The worker names the file it writes its log to.
    SetLog {
        id: String,
        generation: u64,
        path: String,
        worker_cwd: String,
    },
    /// The Host writes a remark into the timeline of a job that runs.
    Note { id: String, note: String },
    /// The Host ends a job nobody is running any more.
    Lose {
        id: String,
        reason: String,
        note: String,
    },
}

impl JobCommand {
    pub fn id(&self) -> &str {
        match self {
            JobCommand::Register { id, .. }
            | JobCommand::Start { id, .. }
            | JobCommand::Heartbeat { id, .. }
            | JobCommand::Finish { id, .. }
            | JobCommand::Cancel { id, .. }
            | JobCommand::Progress { id, .. }
            | JobCommand::SetLog { id, .. }
            | JobCommand::Note { id, .. }
            | JobCommand::Lose { id, .. } => id.as_str(),
        }
    }
}

/// Why a command was not carried out at all.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum JobRefusal {
    /// The id is of a form kept for something else.
    ReservedId,
    /// A log file is named by its whole path.
    LogPathNotAbsolute(String),
}

impl std::fmt::Display for JobRefusal {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::ReservedId => write!(
                f,
                "provider task identity is reserved for native observation"
            ),
            Self::LogPathNotAbsolute(path) => write!(f, "log path must be absolute: {path:?}"),
        }
    }
}

impl std::error::Error for JobRefusal {}

/// What a command did.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct JobChange {
    /// What to write. `None`: nothing about the job changed that is kept.
    pub record: Option<JobRecord>,
    /// A sign of life to note in memory.
    pub beat: Option<Beat>,
    /// The job as the command leaves it. `None`: there is no such job, or the command came
    /// from a run or a process that does not speak for it.
    pub job: Option<Job>,
    /// A cancel that named another run than the one there is.
    pub generation_mismatch: bool,
}

/// The first `max` characters of a text.
pub(super) fn clip(text: &str, max: usize) -> String {
    text.chars().take(max).collect()
}

/// What the Host writes into a job's timeline when it has been silent for a while.
pub const STALE_NOTE: &str = "reconcile: heartbeat stale";
/// And when it gives the job up.
pub const LOST_NOTE: &str = "reconcile: heartbeat lost";


/// What becomes of a running job nobody can be asked after, by how long it has been silent.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Verdict {
    /// It goes on.
    Keep,
    /// It is remarked on its timeline once, and not ended yet.
    Stale,
    /// It ends as lost (`heartbeat_lost`).
    Lost,
}

/// The Python Host's `job_heartbeat` (`policies/stale_work.py`): a job whose worker is
/// verified alive is never touched here; one silent past `stale_ms` is stale, and past
/// `stale_ms` and `grace_ms` lost. A `stale_ms` of nothing turns the rule off.
pub fn heartbeat_verdict(age_ms: i64, verified: bool, stale_ms: i64, grace_ms: i64) -> Verdict {
    if verified || stale_ms <= 0 {
        return Verdict::Keep;
    }
    if age_ms > stale_ms + grace_ms.max(0) {
        return Verdict::Lost;
    }
    if age_ms > stale_ms {
        return Verdict::Stale;
    }
    Verdict::Keep
}

