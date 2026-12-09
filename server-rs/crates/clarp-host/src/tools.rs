//! The agents' own tools, as the Host answers them.
//!
//! An agent reaches its Host through tools that its skills call by name: `clarp-agent-bg`,
//! `clarp-goal` and the others. Here a tool is a name and a pipe. The program an agent runs
//! sends what it was called with (its arguments, where it stood, who started it) to the Host,
//! prints what the Host answers, and exits with the code the Host names. What the tool *does*
//! is decided in this module, in one place, so a tool and its Host cannot disagree.
//!
//! The command lines are the Python Host's, argument for argument and exit code for exit code:
//! the skills that call them were written against those.

use std::collections::{BTreeMap, HashMap, VecDeque};
use std::future::Future;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use clarp_kernel::jobs::{JobChange, JobCommand, JobRefusal, JobStatus, Worker, parse_handle};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::agent::Unavailable;
use crate::edge::App;
use crate::fleet::Member;
use crate::goaltool::{self, About};
use crate::{admin_tool, artifact_tool, ids, process};

/// What a tool was called with.
#[derive(Clone, Default, Deserialize)]
pub struct ToolCall {
    /// The name it was called by.
    pub tool: String,
    /// Its arguments, without its own name.
    #[serde(default)]
    pub argv: Vec<String>,
    #[serde(default)]
    pub bookkeeping_credential: String,
    /// The directory it was called in.
    #[serde(default)]
    pub cwd: String,
    /// What of its environment the Host may need to know.
    #[serde(default)]
    pub env: BTreeMap<String, String>,
    /// The process that called it.
    #[serde(default)]
    pub ppid: u32,
    /// When the tool was called, on the clock of the machine: the same for every time it
    /// asks again.
    #[serde(default)]
    pub started_ms: i64,
    /// The note identifier chosen once by a tell-user invocation.
    #[serde(default)]
    pub note_id: Option<String>,
    /// The invocation identifier chosen once by a write tool so retries on a slow or lost
    /// reply never execute the write twice (issue 884).
    #[serde(default)]
    pub call_id: Option<String>,
}

/// Deduplicates retried `/tools/run` write invocations by `call_id` (issue 884):
/// concurrent retries await the in-flight invocation, and later retries replay its final
/// [`ToolAnswer`] without running the tool a second time. Polling replies (`again_ms`) are
/// never cached.
#[derive(Default)]
pub struct CallLedger {
    inner: Mutex<CallLedgerState>,
}

#[derive(Default)]
struct CallLedgerState {
    entries: HashMap<String, CallLedgerEntry>,
    order: VecDeque<(String, Instant)>,
}

enum CallLedgerEntry {
    InFlight(tokio::sync::watch::Receiver<Option<ToolAnswer>>),
    Done { answer: ToolAnswer, at: Instant },
}

const CALL_LEDGER_MAX: usize = 4096;
const CALL_LEDGER_TTL: Duration = Duration::from_secs(15 * 60);

fn valid_call_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 128
        && id
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-' || byte == b'_')
}

struct InFlightGuard<'a> {
    ledger: &'a CallLedger,
    key: Option<String>,
}

impl Drop for InFlightGuard<'_> {
    fn drop(&mut self) {
        if let Some(key) = self.key.take() {
            let mut state = self
                .ledger
                .inner
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if matches!(state.entries.get(&key), Some(CallLedgerEntry::InFlight(_))) {
                state.entries.remove(&key);
            }
        }
    }
}

impl CallLedgerState {
    fn prune(&mut self, now: Instant) {
        while let Some((_, at)) = self.order.front() {
            let expired = now.saturating_duration_since(*at) >= CALL_LEDGER_TTL;
            let over_cap = self.entries.len() > CALL_LEDGER_MAX;
            if !expired && !over_cap {
                break;
            }
            let Some((old_key, old_at)) = self.order.pop_front() else {
                break;
            };
            let remove = matches!(
                self.entries.get(&old_key),
                Some(CallLedgerEntry::Done { at, .. }) if *at == old_at
            );
            if remove {
                self.entries.remove(&old_key);
            }
        }
    }
}

impl CallLedger {
    /// Runs `run` at most once per `(scope, call_id)` while the entry is in-flight or within
    /// [`CALL_LEDGER_TTL`]. Calls without a valid `call_id` always execute directly.
    pub async fn run_idempotent<F, Fut>(
        &self,
        scope: &str,
        call_id: Option<&str>,
        run: F,
    ) -> ToolAnswer
    where
        F: FnOnce() -> Fut,
        Fut: Future<Output = ToolAnswer>,
    {
        let Some(call_id) = call_id.filter(|id| valid_call_id(id)) else {
            return run().await;
        };
        let key = format!("{scope}:{call_id}");
        loop {
            enum Action {
                Replay(ToolAnswer),
                Wait(tokio::sync::watch::Receiver<Option<ToolAnswer>>),
                Run(tokio::sync::watch::Sender<Option<ToolAnswer>>),
            }
            let action = {
                let mut state = self
                    .inner
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                state.prune(Instant::now());
                match state.entries.get(&key) {
                    Some(CallLedgerEntry::Done { answer, .. }) => Action::Replay(answer.clone()),
                    Some(CallLedgerEntry::InFlight(rx)) => Action::Wait(rx.clone()),
                    None => {
                        let (tx, rx) = tokio::sync::watch::channel(None);
                        state
                            .entries
                            .insert(key.clone(), CallLedgerEntry::InFlight(rx));
                        Action::Run(tx)
                    }
                }
            };
            match action {
                Action::Replay(answer) => return answer,
                Action::Wait(mut rx) => {
                    if rx.wait_for(Option::is_some).await.is_ok()
                        && let Some(answer) = rx.borrow().clone()
                    {
                        return answer;
                    }
                    // Original invocation dropped before completing; retry claiming the key.
                }
                Action::Run(tx) => {
                    let mut guard = InFlightGuard {
                        ledger: self,
                        key: Some(key.clone()),
                    };
                    let answer = run().await;
                    let _ = guard.key.take();
                    {
                        let mut state = self
                            .inner
                            .lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner);
                        if answer.again_ms.is_none() {
                            let now = Instant::now();
                            state.entries.insert(
                                key.clone(),
                                CallLedgerEntry::Done {
                                    answer: answer.clone(),
                                    at: now,
                                },
                            );
                            state.order.push_back((key, now));
                            state.prune(now);
                        } else {
                            state.entries.remove(&key);
                        }
                    }
                    let _ = tx.send(Some(answer.clone()));
                    return answer;
                }
            }
        }
    }
}

/// What the tool prints, and the code it exits with.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize)]
pub struct ToolAnswer {
    pub exit: i32,
    pub stdout: String,
    pub stderr: String,
    /// The tool is to ask again after so long, with what it was called with: what it waits
    /// for has not happened yet. Nothing is printed and nothing is exited with meanwhile.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub again_ms: Option<u64>,
}

impl ToolAnswer {
    pub(crate) fn code(exit: i32) -> Self {
        Self {
            exit,
            ..Self::default()
        }
    }

    /// Tells the tool to ask again in a while.
    pub(crate) fn again(after_ms: u64) -> Self {
        Self {
            again_ms: Some(after_ms),
            ..Self::default()
        }
    }

    /// Exits with a line on standard error.
    pub(crate) fn said(exit: i32, line: impl AsRef<str>) -> Self {
        Self {
            exit,
            stdout: String::new(),
            stderr: format!("{}\n", line.as_ref()),
            again_ms: None,
        }
    }

    /// Exits with a line on standard output.
    pub(crate) fn printed(exit: i32, line: impl AsRef<str>) -> Self {
        Self {
            exit,
            stdout: format!("{}\n", line.as_ref()),
            stderr: String::new(),
            again_ms: None,
        }
    }
}

/// The exit code of a tool this Host does not have: "service unavailable".
pub const NOT_HERE: i32 = 69;

/// The exit code of a tool a conversation fork may not use (`EX_NOPERM`).
pub const NOT_IN_A_FORK: i32 = 77;

/// What an agent's conversation fork (issue 718) is refused: it answers its user and relays,
/// and leaves helpers, background jobs and new agents to the agent's own session. Its turn's
/// tools are started with [`clarp_actor::fork::FORK_ENV`].
fn fenced(call: &ToolCall) -> Option<ToolAnswer> {
    let in_a_fork = call
        .env
        .get(clarp_actor::fork::FORK_ENV)
        .is_some_and(|value| !value.trim().is_empty());
    if !in_a_fork {
        return None;
    }
    let argv: Vec<&str> = call.argv.iter().map(String::as_str).collect();
    let what = match (call.tool.as_str(), argv.as_slice()) {
        ("clarp-agent-bg", [_, "job-upsert" | "job-restart", ..]) => "register a background job",
        ("clarp-admin", ["agent", "create" | "fork", ..]) => "make or fork an agent",
        ("clarp-admin", ["agent", "archive", ..]) => "put an agent away",
        ("clarp-admin", ["persona" | "portrait", ..]) => "make a contact or change a picture",
        _ => return None,
    };
    Some(ToolAnswer::said(
        NOT_IN_A_FORK,
        format!(
            "{}: a conversation fork may not {what}. Nothing was done. Say what is needed in \
             your answer: the agent's own session is told before its next turn.",
            call.tool
        ),
    ))
}

/// Answers a tool.
pub async fn run(app: &App, call: &ToolCall, owner_token: bool) -> ToolAnswer {
    if let Some(refused) = fenced(call) {
        return refused;
    }
    // Whose words the caller may not read: an agent bound to a provider of its own is read by
    // its owner and the agents it lets in (`bound_privacy`). A turn that cannot be placed reads
    // as an agent that cannot say whose it is.
    let reader = crate::bound_privacy::reader_of_call(app, call, owner_token).await;
    let reader = reader.unwrap_or(crate::bound_privacy::Reader::Unknown);
    let withheld = crate::bound_privacy::Withheld::of(app, &reader);
    if let Some(withheld) = &withheld
        && let Some(refused) = crate::bound_privacy::tool_refused(app, call, withheld)
    {
        return refused;
    }
    let answer = answered(app, call, owner_token).await;
    match withheld {
        Some(withheld) => crate::bound_privacy::tool_blanked(answer, &withheld),
        None => answer,
    }
}

async fn answered(app: &App, call: &ToolCall, owner_token: bool) -> ToolAnswer {
    // A tool of an optional feature is answered by the feature that claims it, when the Host
    // was composed with it; otherwise it is a tool this Host does not have.
    if let Some(feature) = app.features.agent_tool(&call.tool) {
        return feature.run_agent_tool(app, call).await;
    }
    match call.tool.as_str() {
        "clarp-agent-bg" => agent_bg(app, call).await,
        "clarp-goal" | "clarp-agent-tasks" => goal(app, call).await,
        "clarp-agent-artifacts" => artifact_tool::run(app, call).await,
        "clarp-admin" => match admin_tool::stop_resume_help(&call.argv) {
            Some(answer) => answer,
            None => admin_tool::run(app, call, owner_token).await,
        },
        other => ToolAnswer::said(
            NOT_HERE,
            format!("{other}: not available on this Host yet (the Rust Host). Nothing was done."),
        ),
    }
}

/// `clarp-goal VERB ...`: an agent's goals and plans. The words are in [`goaltool`]; here the
/// agent is found whose goals they are about.
async fn goal(app: &App, call: &ToolCall) -> ToolAnswer {
    if call.argv.first().is_some_and(|s| s == "bookkeeping") {
        return crate::bookkeeping::run(app, call).await;
    }
    let ask = match goaltool::parse(&call.argv) {
        Ok(ask) => ask,
        Err(said) => return said,
    };
    if let goaltool::Ask::Ledger { plan_id, after } = &ask {
        return match crate::plans::ledger_page(app, plan_id, *after, 200).await {
            Ok(page) => ToolAnswer::printed(0, page.to_string()),
            Err(why) => ToolAnswer::said(1, why.message()),
        };
    }
    // The keeper's receipts of a goal are the Host's own, whoever owns the goal.
    if let goaltool::Ask::Receipts { plan_id, limit } = &ask {
        return crate::keeper::receipts_said(app, plan_id, *limit).await;
    }
    let member = match ask.about() {
        About::Session(session) => app.member(session),
        About::Plan(plan_id) => {
            let agent_id = goaltool::owner_of(plan_id);
            let directory = app.fleet.directory();
            let owns = |member: &&Arc<Member>| member.record.agent_id == agent_id;
            directory.members.iter().find(owns).cloned()
        }
        About::Nobody => None,
    };
    let Some(member) = member else {
        return goaltool::nobody(&ask, app.clock.now_ms());
    };
    let token = call
        .env
        .get(crate::turn_identity::TURN_ENV)
        .map(String::as_str);
    let caller = match crate::turn_identity::presented(app, token).await {
        Ok(Some(who)) => crate::agent::GoalCaller::Verified(who.record.agent_id.clone()),
        Ok(None) => crate::agent::GoalCaller::Default,
        Err(why) => return ToolAnswer::said(1, why.message()),
    };
    match member.agent.goal_as(ask, caller).await {
        // A plan is printed with how the Goal keeper stands to it, as an app reads it.
        Ok(said) => crate::keeper::told_in(app, said).await,
        Err(error) => ToolAnswer::said(
            1,
            format!("agent_tasks: the Host could not do it: {}", error.0),
        ),
    }
}

const BG_USAGE: &str = "usage: agent_bg.py <session> on|off [label] | \
job-upsert|job-restart|job-start|job-heartbeat|job-finish|\
job-fail|job-active|job-cancelled|job-cancel|job-progress|job-log ...";

/// The environment variable a detached worker names itself with.
const WORKER_PID_ENV: &str = "CLARP_BACKGROUND_WORKER_PID";

/// The process that speaks for the jobs this call registers or reports on.
///
/// A worker that names itself is taken at its word. Without that, only the one detached
/// workflow that was adopted this way counts as a worker by being the caller: the message
/// watch. Anything else reports without a name, and is held to its job's generation alone.
fn worker_of(call: &ToolCall) -> Worker {
    let explicit = call
        .env
        .get(WORKER_PID_ENV)
        .map(|value| value.trim())
        .filter(|value| !value.is_empty() && value.bytes().all(|b| b.is_ascii_digit()))
        .and_then(|value| value.parse::<u32>().ok());
    let pid = explicit.unwrap_or(call.ppid);
    if explicit.is_none() && !process::command_line(pid).contains("watch_messages.py") {
        return Worker::none();
    }
    Worker {
        pid,
        start_token: process::start_token(pid),
    }
}

/// The longest status label, and the most words it has: it sits in a header.
const LABEL_MAX_CHARS: usize = 20;
const LABEL_MAX_WORDS: usize = 3;

/// A status label that fits a header, and whether it had to be cut for that.
fn shorten_label(label: &str) -> (String, bool) {
    let words: Vec<&str> = label.split_whitespace().collect();
    let original = words.join(" ");
    let fits = |text: &str| text.chars().count() <= LABEL_MAX_CHARS;
    if words.is_empty() {
        return (String::new(), false);
    }
    if fits(&original) && words.len() <= LABEL_MAX_WORDS {
        return (original, false);
    }
    for count in (1..=words.len().min(LABEL_MAX_WORDS)).rev() {
        let candidate = words[..count].join(" ");
        if fits(&candidate) {
            return (candidate, true);
        }
    }
    let cut: String = words[0].chars().take(LABEL_MAX_CHARS).collect();
    (cut.trim_end().to_string(), true)
}

/// A text as the Python tools show it inside a message.
fn quoted(text: &str) -> String {
    format!("'{text}'")
}

fn could_not(error: &Unavailable) -> ToolAnswer {
    ToolAnswer::said(
        1,
        format!("agent_bg: the Host could not do it: {}", error.0),
    )
}

/// The agent a job belongs to: the one that registered it, or, for a job nobody registered
/// here, the one the tool was called for.
async fn owner_of(app: &App, job_id: &str, session: &str) -> Option<Arc<Member>> {
    if let Ok(Some(agent_id)) = app.fleet.job_owner(job_id.to_string()).await {
        return app.fleet.directory().anyone(&agent_id).cloned();
    }
    // The one the tool was called for: an agent, or a janitor in a turn of its own.
    app.anyone(session)
}

/// Asks the job's owner to carry out a command. `None` when there is no agent to ask.
async fn ask(
    app: &App,
    job_id: &str,
    session: &str,
    command: JobCommand,
) -> Option<Result<Result<JobChange, JobRefusal>, Unavailable>> {
    let member = owner_of(app, job_id, session).await?;
    Some(member.agent.job(command).await)
}

/// `clarp-agent-bg SESSION VERB ...`: an agent's background jobs, and its own status label.
async fn agent_bg(app: &App, call: &ToolCall) -> ToolAnswer {
    let argv: Vec<&str> = call.argv.iter().map(String::as_str).collect();
    let (Some(&session), Some(&verb)) = (argv.first(), argv.get(1)) else {
        return ToolAnswer::said(2, BG_USAGE);
    };
    // The verbs that name a run by its handle.
    let run = argv.get(2).map(|handle| parse_handle(handle));
    let handle = argv.get(2).copied().unwrap_or("");
    match (verb, run) {
        ("job-upsert" | "job-restart", _) => {
            if argv.len() < 5 {
                return ToolAnswer::said(
                    2,
                    format!("usage: agent_bg.py <session> {verb} <job-id> <kind> <title> [detail]"),
                );
            }
            if argv[2].trim().starts_with("claude-task:") {
                return ToolAnswer::said(1, clarp_kernel::jobs::JobRefusal::ReservedId.to_string());
            }
            let Some(member) = app.anyone(session) else {
                return ToolAnswer::said(1, format!("agent_bg: unknown session: {session}"));
            };
            let id = match argv[2].trim() {
                "" => ids::hex(16),
                id => id.to_string(),
            };
            // A registration waits for two threads in turn, the fleet's and the agent's: the
            // journal says which it waited for when it took long (issue 775).
            let began = std::time::Instant::now();
            let claimed = app
                .fleet
                .claim_job(id.clone(), member.record.agent_id.clone())
                .await;
            let fleet_took = began.elapsed();
            match claimed {
                Err(error) => return could_not(&error),
                Ok(Err(owner)) => {
                    let what = match owner {
                        crate::fleet::JobOwner::Computer => "owner",
                        crate::fleet::JobOwner::Agent(_) => "agent",
                    };
                    return ToolAnswer::said(
                        1,
                        format!("agent_bg: job id already belongs to another {what}: {id}"),
                    );
                }
                Ok(Ok(())) => {}
            }
            // The run belongs to the owner's turn that registered it, when it was one.
            let started_trace_id = member
                .agent
                .view()
                .status
                .live
                .as_ref()
                .and_then(|live| live.trace_id.clone())
                .unwrap_or_default();
            let command = JobCommand::Register {
                queued: false,
                id,
                kind: argv[3].to_string(),
                title: argv[4].to_string(),
                detail: argv.get(5).copied().unwrap_or("").to_string(),
                worker: worker_of(call),
                restart_cancelled: verb == "job-restart",
                started_trace_id,
                heartbeat_timeout_ms: None,
                metadata: Value::Null,
            };
            let origin = call
                .env
                .get("CLARP_BACKGROUND_ORIGIN")
                .and_then(|raw| clarp_kernel::provider_tasks::RegistrationOrigin::parse(raw));
            let registered = member.agent.job_with_origin(command, origin).await;
            let took = began.elapsed();
            if took >= crate::held::SLOW {
                eprintln!(
                    "clarp-host: a background job's registration for {session} took {} ms: {} ms \
                     for the fleet's thread, {} ms for the agent's",
                    took.as_millis(),
                    fleet_took.as_millis(),
                    took.saturating_sub(fleet_took).as_millis()
                );
            }
            match registered {
                Err(error) => could_not(&error),
                Ok(Err(refusal)) => ToolAnswer::said(1, format!("agent_bg: {refusal}")),
                Ok(Ok(change)) => match change.job {
                    Some(job) => {
                        ToolAnswer::printed(i32::from(!job.status.is_active()), job.handle())
                    }
                    None => ToolAnswer::code(1),
                },
            }
        }
        ("job-start", Some((id, generation))) => {
            let command = JobCommand::Start {
                id: id.clone(),
                generation: Some(generation),
                worker: Worker::none(),
            };
            let running = matches!(
                ask(app, &id, session, command).await,
                Some(Ok(Ok(JobChange { job: Some(job), .. }))) if job.status == JobStatus::Running
            );
            ToolAnswer::code(i32::from(!running))
        }
        ("job-heartbeat", Some((id, generation))) => {
            let command = JobCommand::Heartbeat {
                id: id.clone(),
                generation: Some(generation),
                worker: worker_of(call),
                source: "worker_heartbeat".to_string(),
            };
            let active = matches!(
                ask(app, &id, session, command).await,
                Some(Ok(Ok(JobChange { job: Some(job), .. }))) if job.status.is_active()
            );
            ToolAnswer::code(i32::from(!active))
        }
        ("job-finish" | "job-fail", Some((id, generation))) => {
            let failed = (verb == "job-fail")
                .then(|| argv.get(3).copied().unwrap_or("worker_failed").to_string());
            let command = JobCommand::Finish {
                id: id.clone(),
                generation,
                worker: worker_of(call),
                failed,
            };
            let taken = matches!(
                ask(app, &id, session, command).await,
                Some(Ok(Ok(JobChange { job: Some(_), .. })))
            );
            ToolAnswer::code(i32::from(!taken))
        }
        ("job-active", Some((id, generation))) => {
            // 0: it runs, and this is its run. 1: it is over, or this run no longer speaks
            // for it. 2: not known, and whoever asks must wait rather than act.
            let worker = worker_of(call);
            let command = JobCommand::Heartbeat {
                id: id.clone(),
                generation: Some(generation),
                worker: worker.clone(),
                source: "worker_heartbeat".to_string(),
            };
            let unknown = || ToolAnswer::said(2, "agent_bg: job state unknown; delivery must wait");
            let Some(member) = owner_of(app, &id, session).await else {
                return unknown();
            };
            match member.agent.job(command).await {
                Ok(Ok(JobChange { job: Some(job), .. })) => ToolAnswer::code(i32::from(
                    job.status.is_terminal() || job.generation != generation,
                )),
                Ok(Ok(_)) => {
                    // Refused: by the fence, or because there is no such job. Only the fence
                    // is an answer.
                    let fenced = member.agent.view().jobs.iter().any(|job| {
                        job.id == id
                            && (job.generation != generation
                                || job.status.is_terminal()
                                || (job.worker.pid != 0 && job.worker.pid != worker.pid)
                                || (!job.worker.start_token.is_empty()
                                    && job.worker.start_token != worker.start_token))
                    });
                    if fenced {
                        ToolAnswer::code(1)
                    } else {
                        unknown()
                    }
                }
                Ok(Err(_)) | Err(_) => {
                    ToolAnswer::said(2, "agent_bg: job state unavailable: the Host could not say")
                }
            }
        }
        ("job-cancelled", Some((id, generation))) => {
            let cancelled = owner_of(app, &id, session).await.is_some_and(|member| {
                member.agent.view().jobs.iter().any(|job| {
                    job.id == id
                        && job.generation == generation
                        && job.status == JobStatus::Cancelled
                })
            });
            ToolAnswer::code(i32::from(!cancelled))
        }
        ("job-cancel", Some((id, generation))) => {
            // The owner closes its own job, whether or not the worker that registered it is
            // still there to be asked.
            let nothing = |what: &str| {
                ToolAnswer::said(
                    1,
                    format!(
                        "agent_bg: {what} mismatch for {}; nothing cancelled",
                        quoted(handle)
                    ),
                )
            };
            let none = || {
                ToolAnswer::said(
                    1,
                    format!(
                        "agent_bg: {} has no cancellable job {}",
                        quoted(session),
                        quoted(handle)
                    ),
                )
            };
            let Some(member) = app.anyone(session) else {
                return none();
            };
            match app.fleet.job_owner(id.clone()).await {
                Ok(Some(agent_id)) if agent_id != member.record.agent_id => {
                    return nothing("session");
                }
                Ok(_) => {}
                Err(error) => return could_not(&error),
            }
            let command = JobCommand::Cancel {
                id,
                expected_generation: Some(generation),
                reason: "owner_cancelled".to_string(),
            };
            match member.agent.job(command).await {
                Err(error) => could_not(&error),
                Ok(Ok(change)) if change.generation_mismatch => nothing("generation"),
                Ok(Ok(JobChange { job: Some(job), .. })) if job.status == JobStatus::Cancelled => {
                    ToolAnswer::code(0)
                }
                Ok(_) => none(),
            }
        }
        ("job-progress", Some((id, generation))) => {
            let Some(text) = argv.get(3) else {
                return ToolAnswer::said(2, BG_USAGE);
            };
            let Some(member) = app.anyone(session) else {
                return ToolAnswer::code(1);
            };
            let command = JobCommand::Progress {
                id,
                generation,
                text: (*text).to_string(),
            };
            let taken = matches!(
                member.agent.job(command).await,
                Ok(Ok(JobChange { job: Some(_), .. }))
            );
            ToolAnswer::code(i32::from(!taken))
        }
        ("job-log", Some((id, generation))) => {
            let Some(path) = argv.get(3) else {
                return ToolAnswer::said(2, BG_USAGE);
            };
            let Some(member) = app.anyone(session) else {
                return ToolAnswer::code(1);
            };
            let command = JobCommand::SetLog {
                id,
                generation,
                path: (*path).to_string(),
                worker_cwd: call.cwd.clone(),
            };
            match member.agent.job(command).await {
                Ok(Err(refusal)) => ToolAnswer::said(2, format!("agent_bg: {refusal}")),
                Ok(Ok(JobChange { job: Some(_), .. })) => ToolAnswer::code(0),
                _ => ToolAnswer::code(1),
            }
        }
        ("on" | "off", _) => {
            // The agent's own word for what it left running: shown with it while it rests,
            // and through its turns, until it takes the word back.
            let Some(member) = app.anyone(session) else {
                return ToolAnswer::said(
                    1,
                    format!("agent_bg: no agent for session {}", quoted(session)),
                );
            };
            let (label, shortened) = if verb == "on" {
                shorten_label(argv.get(2).copied().unwrap_or(""))
            } else {
                (String::new(), false)
            };
            if let Err(error) = member.agent.label(label.clone()).await {
                return could_not(&error);
            }
            if verb == "on" {
                // A worker that says it is at work is alive: the jobs it registered hear it.
                let worker = worker_of(call);
                if worker.pid != 0 && !worker.start_token.is_empty() {
                    let jobs = member.agent.view().jobs.clone();
                    for job in jobs.iter().filter(|job| {
                        job.status.is_active()
                            && job.worker.pid == worker.pid
                            && job.worker.start_token == worker.start_token
                    }) {
                        let command = JobCommand::Heartbeat {
                            id: job.id.clone(),
                            generation: None,
                            worker: worker.clone(),
                            source: "worker_status".to_string(),
                        };
                        let _ = member.agent.job(command).await;
                    }
                }
            }
            if shortened {
                ToolAnswer::said(
                    0,
                    format!("agent_bg: shortened status to {}", quoted(&label)),
                )
            } else {
                ToolAnswer::code(0)
            }
        }
        _ => ToolAnswer::said(2, BG_USAGE),
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;

    #[test]
    fn a_status_label_is_a_few_words_that_fit_a_header() {
        assert_eq!(shorten_label("Building"), ("Building".to_string(), false));
        assert_eq!(
            shorten_label("  Awaiting   Domi "),
            ("Awaiting Domi".to_string(), false)
        );
        assert_eq!(shorten_label(""), (String::new(), false));
        assert_eq!(
            shorten_label("Running the whole test suite again"),
            ("Running the whole".to_string(), true),
            "three words at most"
        );
        assert_eq!(
            shorten_label("Reconciling conformance differences"),
            ("Reconciling".to_string(), true),
            "and twenty characters"
        );
        assert_eq!(
            shorten_label("Supercalifragilisticexpialidocious"),
            ("Supercalifragilistic".to_string(), true)
        );
    }

    #[test]
    fn a_conversation_fork_may_not_start_jobs_or_agents() {
        let call = |tool: &str, argv: &[&str], fork: bool| ToolCall {
            tool: tool.to_string(),
            argv: argv.iter().map(|arg| (*arg).to_string()).collect(),
            env: fork
                .then(|| (clarp_actor::fork::FORK_ENV.to_string(), "1".to_string()))
                .into_iter()
                .collect(),
            ..ToolCall::default()
        };
        let refused = |tool: &str, argv: &[&str]| fenced(&call(tool, argv, true));
        for (tool, argv) in [
            (
                "clarp-agent-bg",
                &["hazel", "job-upsert", "j1", "build", "Build"][..],
            ),
            (
                "clarp-agent-bg",
                &["hazel", "job-restart", "j1", "build", "Build"][..],
            ),
            ("clarp-admin", &["agent", "create", "--name", "x"][..]),
            ("clarp-admin", &["agent", "fork", "--task", "x"][..]),
        ] {
            let exit = refused(tool, argv).map(|answer| answer.exit);
            assert_eq!(
                exit,
                Some(NOT_IN_A_FORK),
                "{tool} {argv:?} is refused in a fork"
            );
            assert!(
                fenced(&call(tool, argv, false)).is_none(),
                "outside a fork: as ever"
            );
        }
        for (tool, argv) in [
            ("clarp-admin", &["prompt", "--to", "x", "--text", "y"][..]),
            ("clarp-admin", &["tell-user", "--text", "y"][..]),
            ("clarp-agent-bg", &["hazel", "list"][..]),
        ] {
            assert!(
                refused(tool, argv).is_none(),
                "{tool} {argv:?} is the fork's to use"
            );
        }
    }

    #[tokio::test]
    async fn call_ledger_replays_completed_and_coalesces_inflight_writes() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        let ledger = Arc::new(CallLedger::default());
        let runs = Arc::new(AtomicUsize::new(0));
        let (started_tx, started_rx) = tokio::sync::oneshot::channel();
        let (release_tx, release_rx) = tokio::sync::oneshot::channel();

        let first = {
            let ledger = ledger.clone();
            let runs = runs.clone();
            tokio::spawn(async move {
                ledger
                    .run_idempotent("admin:clarp-admin", Some("call-abc123"), || async move {
                        let n = runs.fetch_add(1, Ordering::SeqCst) + 1;
                        let _ = started_tx.send(());
                        let _ = release_rx.await;
                        ToolAnswer::printed(0, format!("ok-{n}"))
                    })
                    .await
            })
        };
        started_rx.await.unwrap();

        // A concurrent retry with the same call_id awaits the first run without executing again.
        let second = {
            let ledger = ledger.clone();
            let runs = runs.clone();
            tokio::spawn(async move {
                ledger
                    .run_idempotent("admin:clarp-admin", Some("call-abc123"), || async move {
                        runs.fetch_add(1, Ordering::SeqCst);
                        ToolAnswer::printed(0, "should-not-run")
                    })
                    .await
            })
        };
        tokio::task::yield_now().await;
        let _ = release_tx.send(());
        let a1 = first.await.unwrap();
        let a2 = second.await.unwrap();
        assert_eq!(a1, ToolAnswer::printed(0, "ok-1"));
        assert_eq!(a2, a1);
        assert_eq!(runs.load(Ordering::SeqCst), 1);

        // A late retry after completion replays the exact answer without re-running.
        let a3 = ledger
            .run_idempotent("admin:clarp-admin", Some("call-abc123"), || async {
                runs.fetch_add(1, Ordering::SeqCst);
                ToolAnswer::printed(0, "should-not-run-either")
            })
            .await;
        assert_eq!(a3, a1);
        assert_eq!(runs.load(Ordering::SeqCst), 1);

        // Another scope or malformed id is isolated / not cached.
        let other_scope = ledger
            .run_idempotent("device-2:clarp-admin", Some("call-abc123"), || async {
                let n = runs.fetch_add(1, Ordering::SeqCst) + 1;
                ToolAnswer::printed(0, format!("ok-{n}"))
            })
            .await;
        assert_eq!(other_scope, ToolAnswer::printed(0, "ok-2"));
        assert_eq!(runs.load(Ordering::SeqCst), 2);

        // Polling replies (`again_ms`) are never cached.
        let poll1 = ledger
            .run_idempotent("admin:clarp-admin", Some("call-poll"), || async {
                runs.fetch_add(1, Ordering::SeqCst);
                ToolAnswer::again(250)
            })
            .await;
        assert_eq!(poll1.again_ms, Some(250));
        let poll2 = ledger
            .run_idempotent("admin:clarp-admin", Some("call-poll"), || async {
                runs.fetch_add(1, Ordering::SeqCst);
                ToolAnswer::printed(0, "settled")
            })
            .await;
        assert_eq!(poll2, ToolAnswer::printed(0, "settled"));
        assert_eq!(runs.load(Ordering::SeqCst), 4);
    }
}
