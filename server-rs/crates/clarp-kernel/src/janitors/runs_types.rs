use super::*;

/// run may be out before it is given up.
pub const OFFERED_AGAIN_AFTER_MS: i64 = 30_000;
pub const GIVEN_UP_AFTER_MS: i64 = 2 * 60 * 60 * 1000;
/// How many runs of a janitor are shown at most, how many when nothing says, and how many
/// that are over are kept.
pub const RUNS_MOST: usize = 100;
pub const RUNS_SHOWN: i64 = 30;
/// How much of why a run failed is kept, in signs.
pub(in crate::janitors) const ERROR_MOST: usize = 500;

pub(in crate::janitors) const QUEUED: &str = "queued";
pub(in crate::janitors) const RUNNING: &str = "running";
pub(in crate::janitors) const COMPLETED: &str = "completed";
pub(in crate::janitors) const FAILED: &str = "failed";
pub(in crate::janitors) const CANCELLED: &str = "cancelled";
pub(in crate::janitors) const ERROR: &str = "error";
/// The job whose runs these are, and the trigger that starts them.
pub const SCHEDULED_TASK: &str = "scheduled-prompt";

pub(in crate::janitors) const NO_RUN: &str = "Maintenance run not found";
pub(in crate::janitors) const RUN_OVER: &str = "This maintenance run is no longer active";
pub(in crate::janitors) const CUT_OFF: &str = "This maintenance run was paused or superseded";
pub(in crate::janitors) const OTHER_MODEL: &str = "This maintenance run's model policy changed";
pub(in crate::janitors) const OTHER_OPTIONS: &str = "This maintenance run's options were superseded";
pub(in crate::janitors) const RUN_MISSING: &str = "The admitted run is missing; configuration requires review";
pub(in crate::janitors) const GIVEN_UP: &str = "Run expired without a terminal";
pub(in crate::janitors) const TASK_FAILED: &str = "The scheduled task failed";
pub(in crate::janitors) const NO_RECEIPTS: &str = "Maintenance ended without all review receipts";

/// One run of a janitor.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Run {
    pub run_id: String,
    pub agent_id: String,
    pub session: String,
    pub attachment_id: String,
    pub generation: u64,
    /// The id its turn has: the run's own.
    pub trace_id: String,
    /// `queued`, `running`, `completed`, `failed` or `cancelled`.
    pub status: String,
    /// Nothing while it is out; then `completed`, `error` or `cancelled`.
    pub outcome: String,
    /// The job as it was when the run was made.
    pub configuration: Map<String, Value>,
    pub created_at: i64,
    pub started_at: Option<i64>,
    pub finished_at: Option<i64>,
    pub error: String,
    /// What the run said of itself: `worked`, `idle` or `failed`, and one line.
    pub activity: String,
    pub activity_summary: String,
    /// For a run that answers one request: when the claim to call a model for it was taken,
    /// when that claim was over, and what came of the request, kept once.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub claimed_at: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub claim_finished_at: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub demand_result: Option<Value>,
}

impl Run {
    /// Whether the run is out: made, and not over.
    pub fn out(&self) -> bool {
        self.status == QUEUED || self.status == RUNNING
    }

    /// Cuts the run off, if it is out: the configuration it was made for is no more.
    pub(in crate::janitors) fn cut_off(&mut self, now_ms: i64) {
        if self.out() {
            self.status = CANCELLED.to_string();
            self.outcome = CANCELLED.to_string();
            self.finished_at = Some(now_ms);
        }
    }

    /// The run as an app reads it.
    pub fn shown(&self) -> Value {
        json!({
            "run_id": self.run_id, "agent_id": self.agent_id, "session": self.session,
            "attachment_id": self.attachment_id, "generation": self.generation,
            "trace_id": self.trace_id, "status": self.status, "outcome": self.outcome,
            "created_at": self.created_at, "started_at": self.started_at,
            "finished_at": self.finished_at, "error": self.error, "activity": self.activity,
            "activity_summary": self.activity_summary, "queue_id": self.run_id,
            "client_msg_id": self.run_id, "candidates": [],
            "configuration": self.configuration, "demand_result": self.demand_result,
            "results": [],
        })
    }
}

/// One time a schedule came due, from the run made for it until that run is over.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Occurrence {
    /// When it was due, not when a look noticed.
    pub at: i64,
    pub runs: i64,
    pub activities: Vec<String>,
    pub summary: String,
}

/// What the runner keeps of one trigger between two looks.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Progress {
    /// The generation of the configuration this was kept for. Another: all of it is void.
    pub generation: u64,
    pub pending: Map<String, Value>,
    /// When the task runs next. Nothing: its schedule names no time within a year.
    pub next_run_at: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub active_run_id: Option<String>,
    /// Whether the Host's queue took the turn of the run that is out.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub delivery_accepted: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub next_delivery_at: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_admitted_at: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_delivery_error: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_error: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub occurrence: Option<Occurrence>,
    /// How long the task waits now.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub adaptive: Option<State>,
    /// How far apart two runs of the schedule are, as it was measured once.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cron_base_seconds: Option<i64>,
}

/// How the turn of a run ended.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Ended {
    pub failed: bool,
    /// Why it failed, in the turn's own words. May be nothing.
    pub why: String,
}

/// What the Host's queue answered when it was handed a run.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Delivery {
    Taken,
    NotTaken,
    /// The queue broke: the name of what broke.
    Broke(String),
}

/// A run to hand to the Host's queue: a message to the janitor's own conversation, under
/// the run's id.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Handed {
    pub run_id: String,
    pub session: String,
    pub prompt: String,
}

/// The id of the run of one time a schedule came due: the same for the same trigger,
/// generation and time, so that a look that is repeated makes no second run.
pub fn run_id(attachment_id: &str, generation: u64, due_ms: i64) -> String {
    let name = python::compact_ascii(&json!(attachment_id));
    let named = format!("[{name}, {generation}, \"scheduled\", {due_ms}]");
    let digest = Sha256::digest(named.as_bytes());
    let hex: String = digest.iter().map(|byte| format!("{byte:02x}")).collect();
    format!("janitor-{}", &hex[..32])
}

/// What the janitor is told when a run of its scheduled task begins: the owner's
/// instructions, and how the run is closed.
pub fn prompt(run: &Run) -> String {
    let options = run.configuration.get("options");
    let instructions = options.and_then(|options| options["instructions"].as_str());
    let instructions = python::strip(instructions.unwrap_or_default());
    let id = &run.run_id;
    format!(
        "Scheduled Janitor task. Registered run: {id}. Carry out the instructions below, \
         which the owner configured as this Janitor's job. You are a quiet maintenance \
         agent: your replies are kept in your own chat and never notify the owner. Do not \
         create schedules.\n\n{instructions}\n\nFinish by closing the run: clarp-admin \
         janitor outcome {id} --status STATUS --summary SUMMARY, where STATUS is worked (you \
         found and did something), idle (there was nothing to do) or failed (you could not \
         complete it), and SUMMARY is one line. Then give a concise run summary."
    )
}

/// A text with what is plainly a secret taken out: a private key, an API key, the token of
/// an `Authorization` header. What a failed turn said goes through this before it is kept.
pub fn redact(text: &str) -> String {
    static PRIVATE_KEY: LazyLock<Option<Regex>> = LazyLock::new(|| {
        let key = r"(?s)-----BEGIN (?:[A-Z0-9]+ )*PRIVATE KEY-----.*?(?:-----END (?:[A-Z0-9]+ )*PRIVATE KEY-----|\z)";
        Regex::new(key).ok()
    });
    // `sk-` and what follows it, where no letter or digit stands before.
    static API_KEY: LazyLock<Option<Regex>> =
        LazyLock::new(|| Regex::new(r"(^|[^A-Za-z0-9])sk-[A-Za-z0-9_-]+").ok());
    static BEARER: LazyLock<Option<Regex>> = LazyLock::new(|| {
        let blank = r"[\s\x1c-\x1f]";
        let header = format!(
            r#"(?i)(\bAuthorization["']?{blank}*[:=]{blank}*["']?Bearer{blank}+)([^\s\x1c-\x1f,;"'<>]+)"#
        );
        Regex::new(&header).ok()
    });
    let (Some(private_key), Some(api_key), Some(bearer)) = (&*PRIVATE_KEY, &*API_KEY, &*BEARER)
    else {
        return String::new();
    };
    let text = private_key.replace_all(text, "[REDACTED PRIVATE KEY]");
    let text = api_key.replace_all(&text, "${1}[REDACTED API KEY]");
    let told = "[REDACTED TOKEN]";
    let text = bearer.replace_all(&text, |found: &Captures<'_>| {
        // A token that was taken out before is left as it stands.
        let after = &text[found.get(2).map_or(0, |token| token.start())..];
        let taken_out = after
            .get(..told.len())
            .is_some_and(|start| start.eq_ignore_ascii_case(told));
        if taken_out {
            found[0].to_string()
        } else {
            format!("{}{told}", &found[1])
        }
    });
    text.into_owned()
}

/// A text on one line: every stretch of blanks one space, none at its ends.
pub(in crate::janitors) fn one_line(text: &str) -> String {
    let words: Vec<&str> = text
        .split(python::blank)
        .filter(|word| !word.is_empty())
        .collect();
    words.join(" ")
}

/// What a run says of itself, as it is kept: one of the three words, and one line of at most
/// three hundred signs. Otherwise why not, in the Python Host's words.
pub(in crate::janitors) fn activity_values(activity: &str, summary: &str) -> Result<(String, String), Refused> {
    let invalid = |why: String| Refused::new(400, "invalid_activity", why);
    if !adaptive::known(activity) {
        return Err(invalid(
            "Activity must be worked, idle or failed".to_string(),
        ));
    }
    let summary = one_line(summary);
    let most = adaptive::SUMMARY_MOST;
    if summary.chars().count() > most {
        let why = format!("The summary is one line of at most {most} characters");
        return Err(invalid(why));
    }
    Ok((activity.to_string(), summary))
}

