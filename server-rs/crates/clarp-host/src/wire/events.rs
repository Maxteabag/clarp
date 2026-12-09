//! Agent state, activity, queue, delivery, and roster wire event builders.

use clarp_actor::{LiveStatus, Status, Waiting};
use clarp_kernel::control;
use clarp_kernel::conversation::TurnEnd;
use clarp_kernel::coordination;
use clarp_kernel::failures;
use clarp_kernel::jobs::Job;
use clarp_kernel::launch_refused;
use clarp_kernel::recovery;
use clarp_kernel::turn::{Activity, Origin, Outcome, Settled, Wait};
use clarp_protocol::events::AgentStateKind;
use serde_json::{Map, Value, json};

use crate::fleet::{AgentRecord, Directory};

use super::messages::automated_prompt;
use super::{conversation_id, iso, session_name, state_kind, state_name, state_stamp};

// ---- events ---------------------------------------------------------------------------------

/// The Host says which version it is: a client that sees another one reloads.
pub fn server_version(version: &str, now_ms: i64) -> Value {
    json!({ "type": "server-version", "version": version, "ts": now_ms })
}

/// The conversation changed. A wake-up, not the data: with the conversation and its head
/// revision as the agent's snapshot row has them now (`head_revision`, `conversation_id`,
/// feature `roster_fields`, issue 809), so an app that holds that revision of that
/// conversation reads nothing. Both are numbers and an id, which the snapshot gives a reader
/// who may not read the agent too.
pub fn transcript_updated(record: &AgentRecord, status: &Status) -> Value {
    json!({
        "type": "transcript-updated", "agent_id": record.agent_id, "session": record.session,
        "head_revision": status.head_revision,
        "conversation_id": conversation_id(record, status),
    })
}

/// A message was handed to the agent and its turn began: the answer to a send, for every
/// client that did not send it.
pub fn dispatched(
    record: &AgentRecord,
    live: &LiveStatus,
    waiting: usize,
    with: &WorkingWith,
) -> Value {
    let mut told = json!({
        "type": "agent-state",
        "agent_id": record.agent_id,
        "session": record.session,
        "kind": "thinking",
        "client_msg_id": live.client_id,
        "trace_id": live.trace_id.clone().unwrap_or_default(),
        "queue_started": live.from_queue,
        "queue_remaining": waiting,
        "audience": coordination::USER,
    });
    with.tell(&mut told);
    if with.audience() == coordination::AGENTS {
        // A live dispatch names the prompt's place before the client reads the log row.
        told["view"] = json!(clarp_kernel::chat_view::View::Session);
        told["origin"] = json!(live.origin.name());
    }
    told
}

/// Whom a turn that begins works for, as its working state says it (the Python Host's
/// `turn_handoff._working_with`).
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum WorkingWith {
    /// The user: the user's turn, or any turn of an agent that cannot leave a note.
    #[default]
    User,
    /// Another agent, whose message began the turn: its id and name when it is an agent of
    /// this Host, none for an agent of a peer Host.
    Agents { sender: Option<(String, String)> },
}

impl WorkingWith {
    pub(crate) fn audience(&self) -> &'static str {
        match self {
            Self::User => coordination::USER,
            Self::Agents { .. } => coordination::AGENTS,
        }
    }

    pub(crate) fn sender(&self) -> Option<(&str, &str)> {
        match self {
            Self::Agents {
                sender: Some((id, name)),
            } => Some((id, name)),
            _ => None,
        }
    }

    pub(crate) fn headline(&self) -> Option<String> {
        matches!(self, Self::Agents { .. }).then(|| {
            clarp_kernel::hidden_coordination::working_headline(self.sender().map(|(_, name)| name))
        })
    }

    pub(crate) fn tell(&self, event: &mut Value) {
        event["audience"] = json!(self.audience());
        if let Some((id, name)) = self.sender() {
            event["sender_agent_id"] = json!(id);
            event["sender_name"] = json!(name);
        }
    }
}

/// What a turn that waits a moment for its next attempt shows.
pub(super) const RECONNECTING: &str = "Reconnecting… Your message is saved.";

/// What a turn shows that waits because its provider turned an attempt away for a moment.
const PROVIDER_BUSY: &str = "The provider is busy. Trying again… Your message is saved.";

/// What a turn that waits for its next attempt says of it: the provider's moment, or a line.
pub(super) fn retry_said(live: &LiveStatus) -> &'static str {
    match live.parked.as_ref() {
        Some(parked) if parked.kind == failures::TRANSIENT => PROVIDER_BUSY,
        _ => RECONNECTING,
    }
}

/// The attempt a live turn waits a moment for, how long it waits, and of how many tries:
/// when it waits for one. A turn whose launch was refused before its tool was given anything
/// has the tries of R121 (its own, and eight of one refusal) or R193 (ten queued handoff
/// failures). A failure that passes has its own retry limit.
pub(super) fn reconnecting(live: &LiveStatus) -> Option<(u32, i64, u32)> {
    let parked = live.parked.as_ref()?;
    let of = if live.handoff_retry.is_some() {
        launch_refused::HANDOFF_GIVE_UP
    } else if parked.kind == failures::NOT_STARTED {
        launch_refused::PARK_AFTER + 1
    } else {
        recovery::MAX_ATTEMPTS
    };
    // Waits for an account are no tries against a bad line, nor attempts after the network
    // came back.
    let tries = parked
        .attempts
        .saturating_sub(parked.account.count)
        .saturating_sub(parked.offline);
    match parked.wait {
        Wait::Retry { until_ms, .. } => Some((
            live.handoff_retry
                .map_or(tries + 1, |failures| failures + 1),
            until_ms - parked.since_ms,
            of,
        )),
        Wait::Account { .. } => None,
        // One whose network is gone waits for it, and says so; one whose network is not
        // checked yet is as busy as before. One whose network is there reconnects.
        Wait::Network { .. } if live.waits_for_the_network => None,
        Wait::Network { .. } => live.network_retry_at_ms.map(|at_ms| {
            // A timeout keeps its three attempts; a connection has a minute's.
            let of = if parked.kind == failures::TIMEOUT {
                recovery::MAX_ATTEMPTS
            } else {
                recovery::LINE_RETRIES + 1
            };
            (tries + 1, at_ms - parked.since_ms, of)
        }),
    }
}

/// What a live turn that waits for the network says it waits for: when it waits for it, and
/// a check found it gone.
fn waiting_for_network(live: &LiveStatus) -> Option<String> {
    live.waits_for_the_network
        .then(|| failures::NETWORK_WAIT.to_string())
}

/// What a live turn that waits for an account, or for the network, says it waits for: when
/// it waits for one. The apps show both alike: the turn keeps its place, and makes no
/// progress until what it waits for is there. No turn waits for the machine's pressure (the
/// owner, 25 Nov 2026).
pub(super) fn waiting_for(live: &LiveStatus, backend: &str) -> Option<String> {
    waiting_for_network(live).or_else(|| waiting_for_account(live, backend))
}

/// What a `limited` turn waits for, as a word an app can key on rather than read the words
/// (`waits_for`): `"network"` (this machine's network is gone) or `"quota"` (an account with
/// usage left, or one that serves its model). The words say the same for a person; only a quota
/// wait is a usage limit. Absent where the turn is not limited, and on Hosts from before issue
/// 834: such an app treats `limited` as before. Hosts of contracts 188 to 193 also said
/// `"machine"`, for a start held for the machine's pressure; none is held for it from 194.
pub(crate) fn waits_for(live: &LiveStatus, backend: &str) -> Option<&'static str> {
    if waiting_for_network(live).is_some() {
        Some("network")
    } else {
        waiting_for_account(live, backend).map(|_| "quota")
    }
}

/// What a live turn that waits for an account says it waits for: when it waits for one.
fn waiting_for_account(live: &LiveStatus, backend: &str) -> Option<String> {
    let parked = live.parked.as_ref();
    let waits = parked.is_some_and(|parked| parked.wait.is_for_an_account());
    // A turn that could not begin because the account is out waits for one just the same.
    // One that waits for its model while other turns work says which (or "this model",
    // where it runs on the tool's own choice): the Python Host's two wordings.
    let model = match &live.waits_for_its_model {
        None => Some(""),
        Some(model) if model.is_empty() => None,
        Some(model) => Some(model.as_str()),
    };
    // One that waits for a reset its tool said says when.
    let resets = parked.and_then(|parked| {
        let at_ms = parked.wait.resets_at_ms()?;
        Some(failures::Resets {
            at_ms,
            said_at_ms: parked.since_ms,
        })
    });
    (waits || live.held_for_an_account)
        .then(|| failures::with_reset(&failures::account_wait_message(backend, model), resets))
}

/// What the user is told of a turn that failed: its kind, and the Python Host's words for it
/// (`failures::told`). A turn in a log from before the kind was kept is read now.
pub(super) fn failure(reason: &str, kind: &str, model: &str) -> (String, failures::Told) {
    let kind = if kind.is_empty() {
        failures::classify_error(reason)
    } else {
        kind
    };
    (
        kind.to_string(),
        failures::told(kind, reason, model, failures::Known::default()),
    )
}

/// What an ended turn's state says about how it ended. `backend` and `model` are the agent's;
/// `end` is the turn's own end, where it is known, which names its trace.
fn ending_detail(last: &Settled, backend: &str, model: &str, end: Option<&TurnEnd>) -> Value {
    // The trace of the turn that ended, and of no other (R92, the Python Host's PR 451).
    let trace = end
        .filter(|end| end.turn == last.id.0)
        .and_then(|end| end.trace_id.clone())
        .unwrap_or_default();
    match &last.outcome {
        Outcome::Stopped { .. } => {
            // Who stopped it and why, as the Stop said it; and the turn it took from the slot,
            // where one ran.
            let by = last.outcome.stopped_by().unwrap_or_default();
            let mut marked = control::marked(control::STOPPED, &by, "");
            let mut detail = Map::new();
            if let Some(source) = marked.remove("source") {
                detail.insert("source".to_string(), source);
            }
            detail.insert("message".to_string(), json!("Turn stopped"));
            detail.extend(marked);
            if !trace.is_empty() {
                detail.insert("trace_id".to_string(), json!(trace));
            }
            Value::Object(detail)
        }
        Outcome::Failed { reason, kind } => {
            ending_failure(last, backend, model, trace, kind, reason)
        }
        Outcome::Interrupted { reason } if reason == clarp_kernel::agent_moves::MOVED => {
            ending_failure(
                last,
                backend,
                model,
                trace,
                reason,
                clarp_kernel::agent_moves::CONTINUATION_ERROR,
            )
        }
        Outcome::Interrupted { reason } => json!({
            "message": reason,
            "source": "turn_failed",
        }),
        Outcome::Completed | Outcome::Withdrawn { .. } | Outcome::Replaced { .. } => json!({}),
    }
}

fn ending_failure(
    last: &Settled,
    backend: &str,
    model: &str,
    trace: String,
    kind: &str,
    reason: &str,
) -> Value {
    let (kind, told) = failure(reason, kind, model);
    json!({
        "trace_id": trace,
        "attempts": last.attempts.saturating_sub(last.account_waits).max(1),
        "dispatch": backend,
        "error": told.error,
        "message": told.message,
        "provider_message": told.provider_message,
        "reason": kind,
        "summary": told.summary,
    })
}

/// The name the Python Host's Claude runner goes by when it reports a finished turn. Everything
/// else calls the backend by its own name.
fn runner(backend: &str) -> &str {
    if backend == "claude" {
        "clarp"
    } else {
        backend
    }
}

/// The phase of a turn in which the agent writes its answer.
pub const RESPONDING: &str = "responding";

/// An agent's state, as the one that watches all states tells it. `ended` is how the last turn
/// ended, when it is known.
pub fn state(
    record: &AgentRecord,
    status: &Status,
    backend: &str,
    ended: Option<&TurnEnd>,
) -> Value {
    let kind = state_kind(status);
    let detail = match (&status.live, &status.last) {
        // A repair's note, while nothing about the state changed since: the same state, with who
        // repaired it and why.
        _ if status.note.is_some() => {
            let note = status
                .note
                .as_ref()
                .map(|note| control::marked(control::REPAIRED, &note.by, &note.released));
            Value::Object(note.unwrap_or_default())
        }
        // Between two attempts: the turn is as busy as before, and reconnects.
        (Some(live), _) if reconnecting(live).is_some() => {
            let (next, after_ms, of) = reconnecting(live).unwrap_or_default();
            json!({
                "action": "reconnecting",
                "after_ms": after_ms,
                "dispatch": backend,
                "of": of,
                "origin": live.origin.name(),
                "reconnect": next,
                "summary": retry_said(live),
            })
        }
        // It waits for an account, or for the network: it keeps its place, and says what it
        // waits for.
        (Some(live), _) if waiting_for(live, backend).is_some() => json!({
            "account_recovery": "waiting",
            "dispatch": backend,
            "message": waiting_for(live, backend).unwrap_or_default(),
            "origin": live.origin.name(),
            "trace_id": live.trace_id.clone().unwrap_or_default(),
            "waits_for": waits_for(live, backend),
        }),
        // It writes its answer: thinking still, by its state, and in the phase of answering.
        (Some(live), _) if live.activity == Activity::Responding => json!({
            "dispatch": backend,
            "origin": live.origin.name(),
            "phase": RESPONDING,
            "trace_id": live.trace_id.clone().unwrap_or_default(),
        }),
        (Some(live), _) => json!({
            "backend_session_id": session_name(record, status),
            "dispatch": backend,
            "origin": live.origin.name(),
            "source": "pwa",
            "trace_id": live.trace_id.clone().unwrap_or_default(),
        }),
        (None, Some(last)) if last.outcome == Outcome::Completed => {
            let mut detail = json!({
                "dispatch": runner(backend),
                "duration_ms": last.ended_at_ms - last.started_at_ms.unwrap_or(last.ended_at_ms),
                "origin": last.origin.name(),
            });
            let end = ended.filter(|end| end.turn == last.id.0);
            if let Some(end) = end {
                detail["trace_id"] = json!(end.trace_id.clone().unwrap_or_default());
                if let (Some(tokens_in), Some(tokens_out)) = (end.tokens_in, end.tokens_out) {
                    detail["tokens_in"] = json!(tokens_in);
                    detail["tokens_out"] = json!(tokens_out);
                }
            }
            // A tool that tells what its session has cost so far: what the turn cost is said
            // with its end, and said to be unknown where it is (contract 100).
            if clarp_kernel::usage::tells_a_total(backend) {
                let micros = end.and_then(|end| end.cost_micros);
                detail["cost_usd"] = json!(micros.map(|micros| micros as f64 / 1_000_000.0));
            }
            detail
        }
        (None, Some(last)) => {
            let mut detail = ending_detail(last, backend, &record.model, ended);
            // The Stop in the receipt's one sentence, as every app shows it (issue 811).
            if detail["source"] == control::STOPPED {
                detail["stop_text"] = json!(control::STOP_TEXT);
            }
            detail
        }
        (None, None) => json!({ "session": record.session }),
    };
    json!({
        "type": "agent-state",
        "agent_id": record.agent_id,
        "session": record.session,
        "persona": record.persona,
        "kind": state_name(&kind),
        "ts": state_stamp(record, status),
        "detail": detail,
        "status_text": status.label,
    })
}

/// What is told of an agent that was removed, after the roster's own word that it is gone:
/// that it stopped, and why. The Python Host tells the state of an agent it removes so.
pub fn removed(record: &AgentRecord, at_ms: i64) -> [Value; 2] {
    let state = json!({
        "type": "agent-state",
        "agent_id": record.agent_id,
        "session": record.session,
        "persona": record.persona,
        "kind": "stopped",
        "status_text": "",
        "ts": at_ms,
        "detail": { "reason": "deleted" },
    });
    let activity = json!({
        "type": "agent-activity",
        "agent_id": record.agent_id,
        "session": record.session,
        "persona": record.persona,
        "kind": "stopped",
        "phase": "stopped",
        "action": "stopped",
        "state": "interrupted",
        "status": "ok",
        "summary": "Stopped",
        "tool": "",
        "file_path": "",
        "call_id": null,
        "started_at_ms": null,
        "turn_started_ms": null,
        "ts": at_ms,
    });
    [state, activity]
}

/// The same state is sent in snapshots and activity transitions, including a clear.
pub(crate) fn mark_stall(object: &mut Value, since: Option<i64>) {
    object["stalled_since"] = json!(since);
    object["stalled_action"] = json!(since.map(|_| "stop"));
}

/// What an agent is doing, as a line a client can show. The same object is the snapshot's
/// `activity` and, with its number, the `agent-activity` event.
pub fn activity(record: &AgentRecord, status: &Status) -> Value {
    let kind = state_kind(status);
    let running = status.live.as_ref();
    // The tool that runs, summed up: the one that started last, or what its name alone says.
    let followed = running.and_then(|live| live.tools.last());
    let by_name = match (followed, running.map(|live| &live.activity)) {
        (None, Some(Activity::Tool { name })) => {
            Some(clarp_kernel::tools::summarize(name, &Value::Null))
        }
        _ => None,
    };
    let tool_words = match (followed, &by_name) {
        (Some(tool), _) => Some((tool.action.as_str(), tool.summary.as_str())),
        (None, Some(summed)) => Some((summed.action.as_str(), summed.summary.as_str())),
        (None, None) => None,
    };
    let responding = matches!(
        running.map(|live| &live.activity),
        Some(Activity::Responding)
    );
    // The tool asks a provider again that would not answer: thinking, in words that say why.
    let retrying = match running.map(|live| &live.activity) {
        Some(Activity::Retrying(retry)) => Some(retry.headline()),
        _ => None,
    };
    let (action, phase, state, outcome, summary) = match (&kind, status.last.as_ref()) {
        (AgentStateKind::Thinking, _)
            if running.is_some_and(|live| reconnecting(live).is_some()) =>
        {
            (
                "reconnecting",
                "thinking",
                "thinking",
                "running",
                running.map_or(RECONNECTING, retry_said),
            )
        }
        (AgentStateKind::Thinking, _) if responding => (
            "responding",
            "responding",
            "responding",
            "running",
            "Responding",
        ),
        (AgentStateKind::Thinking, _) => (
            "thinking",
            "thinking",
            "thinking",
            "running",
            retrying.as_deref().unwrap_or("Thinking"),
        ),
        (AgentStateKind::Tool, _) => {
            let (action, summary) = tool_words.unwrap_or(("tool", "Using a tool"));
            (action, "tool", "tool", "running", summary)
        }
        (AgentStateKind::Compacting, _) => (
            "compacting",
            "compacting",
            "compacting",
            "running",
            "Compacting context",
        ),
        // It waits for a person: an approval, an answer.
        (AgentStateKind::Waiting, _) => (
            "needs attention",
            "waiting",
            "waiting",
            "error",
            "Needs attention",
        ),
        (AgentStateKind::Done, _) => ("done", "done", "idle", "ok", "Done"),
        (AgentStateKind::Interrupted, Some(last)) => match &last.outcome {
            Outcome::Stopped { .. } => (
                "needs attention",
                "interrupted",
                "interrupted",
                "error",
                "Turn stopped",
            ),
            _ => (
                "needs attention",
                "interrupted",
                "interrupted",
                "error",
                "Turn failed",
            ),
        },
        (AgentStateKind::Spawned, _) => ("started", "spawned", "idle", "ok", "Started"),
        _ => ("idle", "idle", "idle", "ok", "Idle"),
    };
    let tool = match running.map(|live| &live.activity) {
        Some(Activity::Tool { name }) => name.as_str(),
        _ => "",
    };
    // A turn that failed says why, and that the message is kept.
    let failed = match status.last.as_ref().map(|last| &last.outcome) {
        Some(Outcome::Failed {
            reason,
            kind: failure_kind,
        }) if kind == AgentStateKind::Interrupted => {
            Some(failure(reason, failure_kind, &record.model).1)
        }
        Some(Outcome::Interrupted { reason })
            if kind == AgentStateKind::Interrupted
                && reason == clarp_kernel::agent_moves::MOVED =>
        {
            Some(
                failure(
                    clarp_kernel::agent_moves::CONTINUATION_ERROR,
                    reason,
                    &record.model,
                )
                .1,
            )
        }
        _ => None,
    };
    let summary = failed
        .as_ref()
        .map_or(summary, |told| told.summary.as_str());
    // The same failure as the chat draws it, for a list that shows its sentence (feature
    // `turn_error_explained`). No message is named: a list sends nothing again.
    let explained = match status
        .last
        .as_ref()
        .map(|last| (&last.outcome, last.ended_at_ms))
    {
        Some((
            Outcome::Failed {
                reason,
                kind: failure_kind,
            },
            ended_at_ms,
        )) if kind == AgentStateKind::Interrupted => Some(clarp_kernel::turn_error::explained(
            &clarp_kernel::turn_error::Failure {
                kind: failure_kind,
                said: reason,
                backend: &record.backend,
                model: &record.model,
                at_ms: ended_at_ms,
                ..clarp_kernel::turn_error::Failure::default()
            },
        )),
        _ => None,
    };
    // A turn that waits for an account keeps its place and is not thinking: it makes no
    // progress until an account is there. The line says what it waits for.
    let waiting = running.and_then(|live| waiting_for(live, &record.backend));
    let (action, phase, state, summary) = match &waiting {
        Some(message) => (
            "waiting for account",
            "account_recovery",
            "limited",
            message.as_str(),
        ),
        None => (action, phase, state, summary),
    };
    let mut activity = json!({
        "type": "agent-activity",
        "agent_id": record.agent_id,
        "session": record.session,
        "persona": record.persona,
        "kind": state_name(&kind),
        "phase": phase,
        "action": action,
        "state": state,
        "status": outcome,
        "summary": summary,
        "tool": followed.map_or(tool, |tool| tool.name.as_str()),
        "file_path": followed.map_or("", |tool| tool.file_path.as_str()),
        "call_id": followed.map(|tool| &tool.id),
        "started_at_ms": followed.map(|tool| tool.started_at_ms),
        "turn_started_ms": running.map(|live| live.started_at_ms),
        "ts": state_stamp(record, status),
    });
    if let Some(error) = explained {
        activity["error"] = error;
    }
    // What a limited turn waits for, as a word an app keys on (`waits_for`).
    if let Some(kind) = waiting
        .as_ref()
        .and(running)
        .and_then(|live| waits_for(live, &record.backend))
    {
        activity["waits_for"] = json!(kind);
    }
    // Who stopped or repaired the agent and why, while that is its latest state.
    let marked = match (&status.note, status.last.as_ref()) {
        (Some(note), _) => Some(control::marked(control::REPAIRED, &note.by, &note.released)),
        (None, Some(last)) if running.is_none() => last
            .outcome
            .stopped_by()
            .map(|by| control::marked(control::STOPPED, &by, "")),
        _ => None,
    };
    if let Some(marked) = marked {
        for (key, value) in control::provenance(&marked) {
            activity[key] = value;
        }
    }
    // A Stop that is the agent's latest state is told in the receipt's one sentence too, so
    // that every app shows the same line, not only the one that pressed it (issue 811).
    if activity.get("stop_actor").is_some() {
        activity["stop_text"] = json!(control::STOP_TEXT);
    }
    activity
}

/// That a user send's delivery may have changed (`delivery-updated`): its identity, and no
/// state; a client reads the state from `GET /log`.
pub fn delivery_updated(record: &AgentRecord, message_id: &str) -> Value {
    json!({
        "type": clarp_kernel::delivery::HINT,
        "session": record.session,
        "agent_id": record.agent_id,
        "message_id": message_id,
    })
}

/// A waiting item's sender name comes from the current roster, by agent id only.
pub(crate) fn queue_sender_name<'a>(
    sender_agent_id: Option<&str>,
    directory: Option<&'a Directory>,
) -> Option<&'a str> {
    let id = sender_agent_id?;
    let name = directory?.by_id(id)?.record.persona.as_str();
    (!name.is_empty()).then_some(name)
}

pub(super) fn queue_provenance(
    origin: &Origin,
    sender_agent_id: Option<&str>,
    sender_name: Option<&str>,
) -> [(String, Value); 2] {
    let origin = origin.name();
    let origin = if origin.is_empty() { "user" } else { origin };
    let sender = sender_agent_id
        .filter(|id| !id.is_empty())
        .map(|id| json!({"agent_id": id, "name": sender_name}));
    [
        ("origin".into(), json!(origin)),
        ("sender".into(), json!(sender)),
    ]
}

/// Whether a waiting message is a goal's wake: the Host's own, a message of origin
/// `automation` under a wake's id, and never a person's message whatever id it was sent under.
pub fn is_goal_wake(message: &Waiting) -> bool {
    clarp_kernel::turn::message_automation_kind(message.origin.name(), &message.message_id)
        == clarp_kernel::turn::GOAL_WAKE
}

/// One item from `GET /turn-queue`, including the original fields for older clients.
pub fn queue_item(message: &Waiting, directory: &Directory) -> Value {
    let kind = if message.admission.left_for_later() {
        "later"
    } else {
        "waiting"
    };
    // A goal's wake waits as the Host's own business, not as the long prompt it is.
    let text = automated_prompt(clarp_kernel::turn::GOAL_WAKE)
        .filter(|_| is_goal_wake(message))
        .map_or_else(|| message.text.clone(), str::to_string);
    let mut item = Map::from_iter([
        ("client_msg_id".into(), json!(message.told_id)),
        ("text".into(), json!(text)),
        ("sent_at".into(), json!(iso(message.accepted_at_ms))),
        ("kind".into(), json!(kind)),
        ("status".into(), json!(message.status.name())),
    ]);
    item.insert("id".into(), json!(message.client_id));
    item.insert("enqueued_at".into(), json!(message.accepted_at_ms));
    item.insert("synthesize_audio".into(), json!(message.speak));
    item.insert("read_together".into(), json!(message.read_together));
    item.extend(queue_provenance(
        &message.origin,
        message.sender_agent_id.as_deref(),
        queue_sender_name(message.sender_agent_id.as_deref(), Some(directory)),
    ));
    Value::Object(item)
}

#[derive(Clone, Copy)]
pub struct QueueIdentity<'a> {
    pub client_id: &'a str,
    pub origin: &'a Origin,
    pub sender_agent_id: Option<&'a str>,
    pub sender_name: Option<&'a str>,
}

#[derive(Clone, Copy)]
pub enum QueueUpdate<'a> {
    Mailbox,
    Joined(QueueIdentity<'a>),
    Started(QueueIdentity<'a>),
    Edited {
        item: &'a Waiting,
        text: &'a str,
        sender_name: Option<&'a str>,
    },
    Deleted {
        item: &'a Waiting,
        sender_name: Option<&'a str>,
    },
}

/// The queue changed, with the item that changed when there is one.
pub fn queue_updated(record: &AgentRecord, status: &Status, update: QueueUpdate<'_>) -> Value {
    let mut event = json!({
        "type": "queue-updated",
        "agent_id": record.agent_id,
        "session": record.session,
        "queue_depth": status.listed_queue_depth,
        "queue_paused": status.paused,
        "queue_started": matches!(update, QueueUpdate::Started(_)),
        "queue_revision": status.queue_revision,
    });
    match update {
        QueueUpdate::Joined(item) | QueueUpdate::Started(item) => {
            event["client_msg_id"] = json!(item.client_id);
            for (key, value) in
                queue_provenance(item.origin, item.sender_agent_id, item.sender_name)
            {
                event[key] = value;
            }
        }
        QueueUpdate::Edited {
            item,
            text,
            sender_name,
        } => {
            event["queue_change"] = json!("edited");
            event["text"] = json!(text);
            tell_queue_item(&mut event, item, sender_name);
        }
        QueueUpdate::Deleted { item, sender_name } => {
            event["queue_change"] = json!("deleted");
            tell_queue_item(&mut event, item, sender_name);
        }
        QueueUpdate::Mailbox => {}
    }
    event
}

/// A message joined the queue: as [`queue_updated`] tells it, and whether it is read together
/// with the user's other waiting messages once the turn that runs is over (contract 169).
pub fn queue_joined(
    record: &AgentRecord,
    status: &Status,
    item: QueueIdentity<'_>,
    read_together: bool,
) -> Value {
    let mut event = queue_updated(record, status, QueueUpdate::Joined(item));
    event["read_together"] = json!(read_together);
    event
}

fn tell_queue_item(event: &mut Value, item: &Waiting, sender_name: Option<&str>) {
    if !item.told_id.is_empty() {
        event["client_msg_id"] = json!(item.told_id);
    }
    for (key, value) in queue_provenance(&item.origin, item.sender_agent_id.as_deref(), sender_name)
    {
        event[key] = value;
    }
}


pub fn roster(kind: &str, session: &str) -> Value {
    json!({ "type": "agent-roster", "kind": kind, "session": session })
}

/// An agent was put away or taken back (`archive-changed`): whether it is away now, and who
/// put it away while it is (`archived_by`, absent once it is taken back).
pub fn roster_archived(record: &AgentRecord) -> Value {
    let mut told = roster("archive-changed", &record.session);
    told["archived"] = json!(record.archived_at_ms.is_some());
    if let Some(by) = &record.archived_by {
        told["archived_by"] = json!(by);
    }
    told
}

/// A chat's snooze deadline was set or cleared (`snooze-changed`, feature `chat_snooze`).
pub fn roster_snoozed(record: &AgentRecord) -> Value {
    let mut told = roster("snooze-changed", &record.session);
    told["agent_id"] = json!(record.agent_id);
    told["snoozed_until"] = json!(record.snoozed_until);
    told["fields"] = json!({ "snoozed_until": record.snoozed_until });
    told
}

/// The helper a job only mirrors, when it does. `clarp-sub-agent --clarp-agent` registers a
/// job of kind `sub-agent` that names the helper's session: the helper itself is the
/// sub-agent, and the job that watches it is not a second one. `helper_sessions` are the
/// sessions of the helpers the job's owner made.
pub fn mirrored_helper<'a>(job: &Job, helper_sessions: &[&'a str]) -> Option<&'a str> {
    if job.kind != "sub-agent" {
        return None;
    }
    let named = [
        job.metadata["helper_session"].as_str().unwrap_or(""),
        job.detail.as_str(),
    ];
    named
        .iter()
        .map(|name| name.trim())
        .filter(|name| !name.is_empty())
        .find_map(|name| {
            helper_sessions
                .iter()
                .copied()
                .find(|session| *session == name)
        })
}

/// An agent was made: the apps read the list again.
pub fn roster_created(record: &AgentRecord) -> Value {
    json!({
        "type": "agent-roster",
        "kind": "created",
        "session": record.session,
        "persona": record.persona,
        "voice_id": record.voice_id,
        "backend": record.backend,
    })
}

/// An agent was made from a copy of a session its tool kept.
pub fn roster_forked(record: &AgentRecord) -> Value {
    let mut made = roster_created(record);
    made["kind"] = json!("forked");
    made
}

/// An agent was started again in place: the apps read the list again, and drop what they
/// kept of its conversation.
pub fn roster_started_again(record: &AgentRecord) -> Value {
    json!({
        "type": "agent-roster",
        "kind": "relaunched",
        "session": record.session,
        "persona": record.persona,
        "voice_id": record.voice_id,
        "backend": record.backend,
    })
}

/// An agent has another name: the apps read the list again.
pub fn roster_renamed(session: &str, name: &str) -> Value {
    json!({ "type": "agent-roster", "kind": "agent-renamed", "session": session, "name": name })
}

/// An agent was given a contact (`POST /agent-assign`): its name as a person reads it, its
/// voice and its way of speaking are the contact's now.
pub fn roster_contact_assigned(session: &str, name: &str) -> Value {
    json!({ "type": "agent-roster", "kind": "contact-assigned", "session": session, "name": name })
}

/// A contact was given its picture, or the making of it ended either way: the apps read the
/// list again, and the contact's name says which (`background_job_watcher`).
pub fn roster_persona_updated(persona: &str) -> Value {
    json!({ "type": "agent-roster", "kind": "persona-updated", "persona": persona })
}

/// The personas changed (`persona-created`, `persona-updated`, `persona-deleted`): the apps
/// read the list again.
pub fn roster_personas(kind: &str) -> Value {
    json!({ "type": "agent-roster", "kind": kind })
}

pub fn focus(record: &AgentRecord) -> Value {
    json!({ "type": "agent-focus", "session": record.session, "agent_id": record.agent_id })
}
