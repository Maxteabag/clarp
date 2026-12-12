//! An agent moves to another backend and keeps its conversation: feature
//! `agent_backend_transit`, contract 158 (issue 720).
//!
//! `POST /agent-transit` starts a change and answers `202 {transit_id}`; the change goes on in
//! the Host, telling how it goes with the event `agent-transit` (`reading`, `translating`,
//! `registering`, `switching`, then `done` or `failed`), and `GET /agent-transit` answers its
//! latest state to an app that reconnects. While it runs, the agent's roster row carries it
//! (`transit`).
//!
//! The agent's conversation is the Host's own record of it: what the user said and what the
//! agent answered, turn by turn. That record is written as a session of the new tool, in the
//! tool's own format, where the Host's turns find it ([`clarp_backend::transit`]); the agent's
//! log says, in one write, that the agent goes on with that tool and that session, with the
//! one row every app shows of it; and its record in the fleet takes the new tool, model and
//! effort. The conversation's name (`conversation_id`), its persona, voice, goals, jobs and
//! history stay as they are: an app keeps what it cached.
//!
//! Antigravity gets no session (the Host never opens its database): its next turn begins one
//! that opens with the Host's record of the conversation ([`clarp_kernel::told::carried`]).
//!
//! Nothing changes while a turn runs or messages wait. A session that was written and then
//! not used is taken back. The log's write is the change: a Host that stops before its fleet
//! record follows still runs the agent on the new tool when it opens it again
//! (`agent::Worker::open`). What the Host knows of changes is kept in memory: a Host started
//! again has forgotten the finished ones.

use std::sync::{Arc, LazyLock, Mutex, PoisonError};
use std::time::Duration;

use axum::http::StatusCode;
use clarp_backend::transit;
use clarp_kernel::roster as rules;
pub use clarp_transit::{Changed, KEPT, Refused, TARGETS, TransitBook, TransitRecord};
use serde_json::{Value, json};

use crate::edge::{self, ApiError, App};
use crate::fleet::Amend;
use crate::hub::Hub;
use crate::roster::{Fields, Refusal};

mod carry;
mod port;
mod runner;
#[cfg(test)]
mod tests;

pub use carry::budget_of;
pub(crate) use carry::carry;
pub use port::routes;
#[cfg(test)]
pub(crate) use port::{TransitPort, routes_for};
pub(crate) use runner::summarize_for_session_compaction;
use runner::{Goal, Shown, fail, run};

/// Tells how a change goes: a phase, as it is reached.
#[derive(Clone)]
pub struct Progress(Arc<dyn Fn(&'static str) + Send + Sync>);

impl Progress {
    pub fn tell(&self, phase: &'static str) {
        (self.0)(phase);
    }
}

impl std::fmt::Debug for Progress {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Progress")
    }
}

/// What the agent's own thread is asked to do: go on with this tool.
#[derive(Debug, Clone)]
pub struct Change {
    pub from: String,
    pub backend: String,
    pub model: String,
    pub effort: String,
    pub preserve_selection: bool,
    /// The version of the new tool, as it says it, when the Host knows it.
    pub tool_version: Option<String>,
    /// The tool and the model as a person reads them, for the row the change leaves.
    pub shown_as: (String, String),
    /// The tool the agent moves from, as a person reads it.
    pub shown_from: String,
    /// How many signs of the conversation the new tool is given at most ([`budget_of`]).
    pub budget: usize,
    /// What stands for the older part of the conversation where it does not all fit.
    pub summary: Option<transit::Summary>,
    /// The new tool keeps its conversations where the old one did ([`clarp_backend::same_store`]):
    /// the agent goes on in the same conversation, and nothing is carried.
    pub same_store: bool,
    pub progress: Progress,
}

// ---- what the Host knows of changes ---------------------------------------------------------

static BOOK: LazyLock<Mutex<TransitBook>> = LazyLock::new(|| Mutex::new(TransitBook::new()));

fn book() -> std::sync::MutexGuard<'static, TransitBook> {
    BOOK.lock().unwrap_or_else(PoisonError::into_inner)
}

/// The change of this agent that runs now, as its roster row carries it, or null.
pub fn has_running() -> bool {
    book().has_running()
}

pub fn running_of(agent_id: &str) -> Value {
    book().running_of(agent_id)
}

/// Only an actual backend switch fences the mailbox.
pub(crate) fn holds_mailbox(agent_id: &str) -> bool {
    book().holds_mailbox(agent_id)
}

/// A change's state, as `GET /agent-transit` answers it.
pub(crate) fn state_of(id: &str) -> Option<Value> {
    book().state_of(id)
}

/// Moves a change to `phase` and tells the apps. A finished change no longer runs.
fn reach(hub: &Hub, now_ms: i64, id: &str, phase: &str, more: &[(&str, Value)]) {
    let Some((told, session)) = book().reach(id, phase, more) else {
        return;
    };
    hub.publish(told, now_ms);
    if clarp_transit::is_terminal_phase(phase) {
        hub.publish(
            json!({"type": "agent-roster", "kind": "agent-transit", "session": session}),
            now_ms,
        );
    }
}

// ---- what can be chosen ---------------------------------------------------------------------

/// A moment as the tools write it, in milliseconds.
fn ms_of(said: &Value) -> Option<i64> {
    said.as_str()?
        .parse::<jiff::Timestamp>()
        .ok()
        .map(jiff::Timestamp::as_millisecond)
}

/// Whether an agent can be moved to a tool now, and why not: what `GET /agent-model-options`
/// adds to the tool's row (`available`, `unavailable_reason`, `until_ms`,
/// `unavailable_detail`), and the model the tool runs when none is named (`default` on its
/// model). `row` is the tool's row in that answer.
fn judge(backend: &str, row: &mut Value, used_up: &crate::quota::UsedUp, default: Option<&str>) {
    let home = crate::config::home();
    let tool = clarp_backend::by_id(backend);
    let login_present = !tool
        .as_ref()
        .and_then(|tool| tool.login_file(&home))
        .is_some_and(|login| !login.is_file());
    let used = used_up.get(backend);
    let probe = clarp_transit::ProviderProbe {
        backend_exists: tool.is_some(),
        login_present,
        used_up: used.is_some(),
        used_up_until_ms: used.and_then(|entry| ms_of(&entry["resets_at"])),
    };
    clarp_transit::judge_provider_row(backend, row, &probe, default);
}

/// Adds to `GET /agent-model-options` what tells which tool an agent can be moved to.
pub(crate) async fn annotate(app: &App, told: &mut Value) {
    let (quota_rows, claude_default, codex_default) = tokio::join!(
        crate::quota::rows(app),
        crate::models::default_for(app, "claude"),
        crate::models::default_for(app, "codex"),
    );
    let used_up = quota_rows.used_up();
    annotate_with(
        app,
        told,
        &used_up,
        claude_default.as_deref(),
        codex_default.as_deref(),
    );
}

/// Adds to `GET /agent-model-options` what tells which tool an agent can be moved to, using
/// pre-fetched quota usage and default models so callers can run them concurrently with CLI
/// discovery probes.
pub(crate) fn annotate_with(
    app: &App,
    told: &mut Value,
    used_up: &crate::quota::UsedUp,
    claude_default: Option<&str>,
    codex_default: Option<&str>,
) {
    let owners = app.mouth.owners();
    let Some(providers) = told["providers"].as_object_mut() else {
        return;
    };
    for (tool, row) in providers {
        let configured = crate::telling::configured_model(&owners, tool);
        let default = configured.as_deref().or(match tool.as_str() {
            "claude" => claude_default,
            "codex" => codex_default,
            _ => None,
        });
        judge(tool, row, used_up, default);
    }
}

/// A tool as a person reads it.
fn backend_shown(row: &Value, backend: &str) -> String {
    let fallback = clarp_backend::catalogue::declared(backend)["shown"]["label"]
        .as_str()
        .map(str::to_string);
    clarp_transit::backend_shown(row, backend, fallback.as_deref())
}

// ---- the routes -----------------------------------------------------------------------------

fn told(status: StatusCode, body: Value) -> Refusal {
    Refusal::Told(status, body)
}

fn refused(status: StatusCode, error: &str) -> Refusal {
    told(status, json!({ "error": error }))
}

fn bad(why: &str) -> Refusal {
    Refusal::Plain(ApiError::new(StatusCode::BAD_REQUEST, why))
}

/// An optional text field: absent or null is `None`; anything but a text is refused.
fn optional(asked: &Fields, key: &str) -> Result<Option<String>, Refusal> {
    clarp_transit::optional_text_field(asked, key).map_err(|why| bad(&why))
}

/// Begins a change of an agent's backend as a request asks, and answers its id: what `POST
/// /agent-transit` and `clarp-admin agent transit` do.
pub(crate) async fn start(app: &App, asked: &Fields) -> Result<String, Refusal> {
    let session = edge::body_text(asked, "session")?;
    if session.is_empty() {
        return Err(bad("session required"));
    }
    let member = app
        .fleet
        .directory()
        .named(session)
        .cloned()
        .filter(|member| !member.record.is_janitor)
        .ok_or_else(|| Refusal::Plain(ApiError::new(StatusCode::NOT_FOUND, "no such agent")))?;
    start_for(app, member, asked).await
}

async fn start_for(
    app: &App,
    member: Arc<crate::fleet::Member>,
    asked: &Fields,
) -> Result<String, Refusal> {
    let before = member.record.clone();
    let request = optional(asked, "request_id")?
        .filter(|id| !id.is_empty())
        .map(|id| (before.agent_id.clone(), id));
    if let Some((agent_id, request_id)) = &request
        && let Some(id) = book().find_request(agent_id, request_id)
    {
        return Ok(id.to_string());
    }
    let backend = optional(asked, "backend")?
        .unwrap_or_default()
        .to_ascii_lowercase();
    let backend = clarp_backend::canonical_id(&backend).to_owned();
    // An agent bound to a provider of its own stays on it: moving it to another tool would
    // carry its conversation, and the summary of it, to other services. Its models are its
    // provider's deployments, which no catalogue lists.
    let bound = before.bound();
    if bound && backend != before.backend {
        let message =
            clarp_transit::bound_provider_conflict_message(before.agy_bound(), before.codex_bound());
        return Err(told(
            StatusCode::CONFLICT,
            json!({
                "error": "own_provider",
                "message": message,
            }),
        ));
    }
    let routing = crate::config::EffectiveGateway::for_app(app);
    let requested = optional(asked, "model")?.unwrap_or_default();
    let model = routing
        .selection(&backend, &requested)
        .map_err(|code| refused(StatusCode::BAD_REQUEST, code))?
        .to_owned();
    let mut catalogue = if routing.profiles_only() {
        json!({"providers":{}})
    } else {
        let mut catalogue = app.models.told(app.clock.now_ms()).await;
        annotate(app, &mut catalogue).await;
        catalogue
    };
    if routing.enabled {
        catalogue["providers"][clarp_backend::gateway::ID] =
            routing.provider_row(&crate::wire::to_the_second(app.clock.now_ms()));
    }
    let Some(row) = catalogue["providers"].get(&backend).cloned() else {
        return Err(refused(StatusCode::BAD_REQUEST, "unknown_backend"));
    };
    // The machine's own Codex account says nothing of whether a provider of its own answers.
    if !bound && row["available"] != true {
        return Err(told(
            StatusCode::BAD_REQUEST,
            clarp_transit::backend_unavailable_body(&row),
        ));
    }
    let offered: Vec<&str> = row["models"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|model| model["id"].as_str())
        .collect();
    if !bound
        && !model.is_empty()
        && !offered.is_empty()
        && !crate::models::model_is_offered(&backend, &model, &offered)
    {
        return Err(refused(StatusCode::BAD_REQUEST, "unknown_model"));
    }
    let valid = routing.efforts(&backend, &model);
    let effort = match optional(asked, "effort")? {
        Some(said) if said.is_empty() => String::new(),
        Some(said) => match rules::effort(&said, valid) {
            Some(effort) => effort,
            None => {
                return Err(told(
                    StatusCode::BAD_REQUEST,
                    json!({"error": "invalid effort for backend", "valid_efforts": valid}),
                ));
            }
        },
        None if valid.contains(&before.effort.as_str()) => before.effort.clone(),
        None => String::new(),
    };
    let same_backend = backend == before.backend;
    if same_backend && model == before.model && effort == before.effort {
        return Err(refused(StatusCode::BAD_REQUEST, "same_backend_and_model"));
    }
    let view = member.agent.view();
    let status = &view.status;
    if same_backend {
        if status.live.is_some() {
            return Err(refused(StatusCode::CONFLICT, "turn_running"));
        }
        if status.queue_depth > 0 || !status.waiting.is_empty() {
            return Err(refused(StatusCode::CONFLICT, "messages_waiting"));
        }
    }
    let old_row = catalogue["providers"]
        .get(&before.backend)
        .unwrap_or(&Value::Null);
    let shown = Shown {
        backend: backend_shown(&row, &backend),
        model: clarp_transit::model_shown(&row, &model),
        old_backend: backend_shown(old_row, &before.backend),
        old_model: clarp_transit::model_shown(old_row, &before.model),
    };
    let goal = Goal {
        id: crate::ids::uuid(),
        backend,
        model,
        effort,
        preserve_selection: false,
        tool_version: row["cli_version"]
            .as_str()
            .and_then(clarp_transit::version_in),
        shown,
    };
    begin(app, member, goal, request).await
}

async fn begin(
    app: &App,
    member: Arc<crate::fleet::Member>,
    goal: Goal,
    request: Option<(String, String)>,
) -> Result<String, Refusal> {
    let before = member.record.clone();
    let same_backend = before.backend == goal.backend;
    let id = goal.id.clone();
    let now = app.clock.now_ms();
    let state = TransitRecord {
        agent_id: before.agent_id.clone(),
        session: before.session.clone(),
        transit_id: id.clone(),
        backend: goal.backend.clone(),
        model: goal.model.clone(),
        phase: clarp_transit::initial_phase(same_backend).to_string(),
        error: None,
        previous_backend: before.backend.clone(),
        previous_model: before.model.clone(),
        carried: None,
    }
    .to_state_value();
    {
        let mut book = book();
        if book.is_running(&before.agent_id) {
            return Err(refused(StatusCode::CONFLICT, "transit_running"));
        }
        book.begin(request, state.clone());
    }
    let mut first = state;
    first["type"] = json!("agent-transit");
    app.hub.publish(first, now);
    app.hub.publish(
        json!({"type": "agent-roster", "kind": "agent-transit", "session": before.session}),
        now,
    );
    let app = app.clone();
    let (prepared, ready) = tokio::sync::oneshot::channel();
    tokio::spawn(async move {
        if !same_backend && let Err(why) = member.agent.hold_for_transit(true).await {
            fail(&app, &member, &goal, "reading", why.0).await;
            return;
        }
        let _ = prepared.send(());
        run(&app, &member, &before, goal).await;
    });
    let _ = ready.await;
    Ok(id)
}

/// Drain standalone Antigravity attempts on their original shim, then change the
/// transport through Transit. The opening actor fences fresh work before replay.
pub fn retire_legacy_agy(app: &App) {
    let directory = app.fleet.directory();
    for member in directory.members.iter().chain(&directory.janitors) {
        if member.record.backend != clarp_backend::LEGACY_AGY {
            continue;
        }
        if !clarp_backend::same_store(clarp_backend::LEGACY_AGY, clarp_backend::agy_acp::ID) {
            eprintln!(
                "clarp-host: {} needs a Transit across Antigravity profiles",
                member.record.session
            );
            continue;
        }
        let (app, member) = (app.clone(), member.clone());
        tokio::spawn(async move {
            let session = member.record.session.clone();
            if let Err(why) = retire_legacy_agent(&app, member).await {
                eprintln!("clarp-host: cannot move {session} to Antigravity ACP: {why}");
            }
        });
    }
}

async fn retire_legacy_agent(app: &App, member: Arc<crate::fleet::Member>) -> Result<(), String> {
    // The request waits for the actor to open. It can already have recovered
    // a journaled switch which the fleet never heard before a restart.
    member
        .agent
        .hold_for_transit(true)
        .await
        .map_err(|why| why.0)?;
    if member.agent.view().backend == clarp_backend::agy_acp::ID {
        let amended = app
            .fleet
            .amend_any(member.record.agent_id.clone(), Amend::RetiredAgy)
            .await;
        member
            .agent
            .hold_for_transit(false)
            .await
            .map_err(|why| why.0)?;
        amended
            .map_err(|why| why.0)?
            .map_err(|why| format!("{why:?}"))?;
        return Ok(());
    }
    // This transfer keeps the native conversation and the saved selection.
    // Discovery can be cold or unavailable, so it cannot fence retirement.
    // ACP validates the model on the first ordinary launch after the transfer.
    let record = &member.record;
    let model = crate::fleet::non_empty(&record.model).unwrap_or_else(|| "default".into());
    let goal = Goal {
        id: crate::ids::uuid(),
        backend: clarp_backend::agy_acp::ID.to_string(),
        model: record.model.clone(),
        effort: record.effort.clone(),
        preserve_selection: true,
        tool_version: None,
        shown: Shown {
            backend: "Antigravity (ACP)".to_string(),
            old_backend: "Antigravity".to_string(),
            old_model: model.clone(),
            model,
        },
    };
    begin(app, member, goal, None)
        .await
        .map_err(|why| why.answered().1.to_string())?;
    Ok(())
}


/// Begins a change and waits until it is done or failed: what `clarp-admin agent transit`
/// prints. Answers the change's last state.
pub(crate) async fn start_and_wait(app: &App, asked: &Fields) -> Result<Value, Refusal> {
    let id = start(app, asked).await?;
    for _ in 0..(10 * 60 * 5) {
        if let Some(state) = state_of(&id)
            && state["phase"]
                .as_str()
                .is_some_and(clarp_transit::is_terminal_phase)
        {
            return Ok(state);
        }
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
    Ok(state_of(&id).unwrap_or_else(|| json!({ "transit_id": id })))
}

