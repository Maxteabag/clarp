//! From what the Host knows to what the contract says: the actor's types in the apps' words.
//!
//! The shapes here are the Python Host's, field for field, as the conformance run recorded them
//! (`server-rs/conformance/golden`). Where the Python Host sends a field with an empty value, so
//! does this Host: an app's decoder may count on the field being there. A field this Host has
//! nothing to say about is sent as the Python Host sends it when it has nothing to say.

use clarp_actor::conversation::{Page, Versioned};
use clarp_actor::{LiveStatus, LiveTool, Status, Waiting};
use clarp_kernel::agent::Rest;
use clarp_kernel::control;
use clarp_kernel::conversation::{Entry, Notice, ToolCall, ToolStatus, TurnEnd};
use clarp_kernel::coordination;
use clarp_kernel::failures;
use clarp_kernel::jobs::{Job, JobRecord};
use clarp_kernel::launch_refused;
use clarp_kernel::notify;
use clarp_kernel::notify_events;
use clarp_kernel::recovery;
use clarp_kernel::spoken::Line;
use clarp_kernel::tools;
use clarp_kernel::turn::{Activity, Origin, Outcome, Settled, Wait};
use clarp_protocol::events::AgentStateKind;
use clarp_speech::list_line::{self, Part};
use clarp_speech::markup;
use serde::Serialize;
use serde_json::{Map, Value, json};

use crate::fleet::{AgentRecord, Directory};

/// A time as the contract writes it: `2026-09-02T05:41:00.123Z`.
pub fn iso(ms: i64) -> String {
    let days = ms.div_euclid(86_400_000);
    let in_day = ms.rem_euclid(86_400_000);
    // Days since 1970 to a date of the civil calendar (Howard Hinnant's algorithm).
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let day_of_era = z.rem_euclid(146_097);
    let year_of_era =
        (day_of_era - day_of_era / 1_460 + day_of_era / 36_524 - day_of_era / 146_096) / 365;
    let day_of_year = day_of_era - (365 * year_of_era + year_of_era / 4 - year_of_era / 100);
    let month_index = (5 * day_of_year + 2) / 153;
    let day = day_of_year - (153 * month_index + 2) / 5 + 1;
    let month = if month_index < 10 {
        month_index + 3
    } else {
        month_index - 9
    };
    let year = year_of_era + era * 400 + i64::from(month <= 2);
    format!(
        "{year:04}-{month:02}-{day:02}T{:02}:{:02}:{:02}.{:03}Z",
        in_day / 3_600_000,
        in_day / 60_000 % 60,
        in_day / 1_000 % 60,
        in_day % 1_000
    )
}

/// The moment a time of the contract's form names, in milliseconds. `None` for anything else.
pub fn from_iso(text: &str) -> Option<i64> {
    let (date, time) = text.trim().split_once(['T', ' '])?;
    let mut date = date.splitn(3, '-').map(|part| part.parse::<i64>().ok());
    let (year, month, day) = (date.next()??, date.next()??, date.next()??);
    let time = time.trim_end_matches('Z');
    let time = time.split(['+']).next().unwrap_or(time);
    let (clock, fraction) = time.split_once('.').unwrap_or((time, "0"));
    let mut clock = clock.splitn(3, ':').map(|part| part.parse::<i64>().ok());
    let (hour, minute, second) = (
        clock.next()??,
        clock.next()??,
        clock.next().flatten().unwrap_or(0),
    );
    let millis: i64 = format!("{fraction:0<3}").get(..3)?.parse().ok()?;
    if !(1..=12).contains(&month) || !(1..=31).contains(&day) {
        return None;
    }
    // A date of the civil calendar to days since 1970 (Howard Hinnant's algorithm).
    let year = if month <= 2 { year - 1 } else { year };
    let era = year.div_euclid(400);
    let year_of_era = year.rem_euclid(400);
    let month_index = (month + 9) % 12;
    let day_of_year = (153 * month_index + 2) / 5 + day - 1;
    let day_of_era = year_of_era * 365 + year_of_era / 4 - year_of_era / 100 + day_of_year;
    let days = era * 146_097 + day_of_era - 719_468;
    Some(days * 86_400_000 + hour * 3_600_000 + minute * 60_000 + second * 1_000 + millis)
}

/// A moment written to the second (`2027-01-15T08:00:00Z`), as the Python Host writes one
/// where it tells when something was found.
pub fn to_the_second(ms: i64) -> String {
    iso(ms.div_euclid(1_000) * 1_000).replace(".000Z", "Z")
}

/// The state an app shows for an agent.
pub fn state_kind(status: &Status) -> AgentStateKind {
    match (&status.live, &status.last) {
        (Some(live), _) => match &live.activity {
            Activity::Thinking | Activity::Responding | Activity::Retrying(_) => {
                AgentStateKind::Thinking
            }
            Activity::Tool { .. } => AgentStateKind::Tool,
            Activity::Waiting => AgentStateKind::Waiting,
            Activity::Compacting => AgentStateKind::Compacting,
        },
        // It said so itself: work it left running goes on, or no longer does.
        (None, _) if status.resting == Some(Rest::Background) => AgentStateKind::Background,
        (None, _) if status.resting == Some(Rest::Idle) => AgentStateKind::Idle,
        // An agent that came from another Host, where it had worked, and has not run here yet.
        (None, None) if status.arrived => AgentStateKind::Idle,
        // An agent that has never run a turn, also where it begins with a session its tool
        // kept. The Python Host calls it `spawned`.
        (None, None) => AgentStateKind::Spawned,
        (None, Some(last)) => match &last.outcome {
            Outcome::Completed => AgentStateKind::Done,
            // A turn that was stopped, cut off or failed did not finish: the contract's word
            // for all three is "interrupted".
            Outcome::Stopped { .. } | Outcome::Interrupted { .. } | Outcome::Failed { .. } => {
                AgentStateKind::Interrupted
            }
            Outcome::Withdrawn { .. } | Outcome::Replaced { .. } => AgentStateKind::Idle,
        },
    }
}

/// A state's name on the wire without allocating.
pub(crate) fn state_name_str(kind: &AgentStateKind) -> &str {
    match kind {
        AgentStateKind::Thinking => "thinking",
        AgentStateKind::Tool => "tool",
        AgentStateKind::Idle => "idle",
        AgentStateKind::Spawned => "spawned",
        AgentStateKind::Stopped => "stopped",
        AgentStateKind::Done => "done",
        AgentStateKind::Compacting => "compacting",
        AgentStateKind::Waiting => "waiting",
        AgentStateKind::Interrupted => "interrupted",
        AgentStateKind::Background => "background",
        AgentStateKind::Other(other) => other.as_str(),
    }
}

/// A state's name on the wire.
pub fn state_name(kind: &AgentStateKind) -> String {
    state_name_str(kind).to_string()
}

/// When what the agent does last changed: a live turn's last change (a move, a wait begun, an
/// attempt begun), else the state's own time. The time of an activity, as the Python Host
/// stamps a phase change; a turn that runs tools without one that runs now has not been quiet
/// since it started.
fn activity_since(record: &AgentRecord, status: &Status) -> i64 {
    status.live.as_ref().map_or_else(
        || state_since(record, status),
        |live| live.moved_at_ms.max(live.started_at_ms),
    )
}

/// The one time an agent's state and its activity are stamped with, as the Python Host stamps
/// both with the time of the same change. The apps keep the newest of the two and drop what is
/// older, so they must never disagree, and a note on the state never makes it go back.
pub(crate) fn state_stamp(record: &AgentRecord, status: &Status) -> i64 {
    // A tool that started with no move of its own (a second one of the same name) is a change
    // too: the state is as new as the newest tool, as the Python Host stamps a tool's row.
    let newest_tool = status
        .live
        .as_ref()
        .and_then(|live| live.tools.last())
        .map_or(i64::MIN, |tool| tool.started_at_ms);
    let at = activity_since(record, status).max(newest_tool);
    status.note.as_ref().map_or(at, |note| note.at_ms.max(at))
}

/// When the state an app shows began. An agent that never ran has been as it is since it was made.
pub(crate) fn state_since(record: &AgentRecord, status: &Status) -> i64 {
    match (&status.live, &status.last) {
        (Some(live), _) => live.started_at_ms,
        (None, Some(last)) => last.ended_at_ms,
        (None, None) => record.created_at_ms,
    }
}

/// The name of the tool's session: what the tool said, or, before it has said anything, the
/// name the Host gave it.
pub(crate) fn session_name(record: &AgentRecord, status: &Status) -> String {
    match &status.backend_session {
        Some(session) => session.clone(),
        None => conversation_id(record, status),
    }
}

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
const RECONNECTING: &str = "Reconnecting… Your message is saved.";

/// What a turn shows that waits because its provider turned an attempt away for a moment.
const PROVIDER_BUSY: &str = "The provider is busy. Trying again… Your message is saved.";

/// What a turn that waits for its next attempt says of it: the provider's moment, or a line.
fn retry_said(live: &LiveStatus) -> &'static str {
    match live.parked.as_ref() {
        Some(parked) if parked.kind == failures::TRANSIENT => PROVIDER_BUSY,
        _ => RECONNECTING,
    }
}

/// The attempt a live turn waits a moment for, how long it waits, and of how many tries:
/// when it waits for one. A turn whose launch was refused before its tool was given anything
/// has the tries of R121 (its own, and eight of one refusal) or R193 (ten queued handoff
/// failures). A failure that passes has its own retry limit.
fn reconnecting(live: &LiveStatus) -> Option<(u32, i64, u32)> {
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
fn waiting_for(live: &LiveStatus, backend: &str) -> Option<String> {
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
fn failure(reason: &str, kind: &str, model: &str) -> (String, failures::Told) {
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

fn queue_provenance(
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

/// A background job as the apps are given it: what is kept of it, and what is read off it
/// at this moment (how long ago it was heard from, whether that is still fresh).
pub fn job(record: &AgentRecord, job: &Job, now_ms: i64) -> Value {
    let agent_name = if record.persona.is_empty() {
        &record.session
    } else {
        &record.persona
    };
    owned_job(
        &record.agent_id,
        &record.session,
        agent_name,
        None,
        job,
        now_ms,
    )
}

pub fn computer_job(computer_id: &str, job: &Job, now_ms: i64) -> Value {
    owned_job("", "", "Computer", Some(computer_id), job, now_ms)
}

fn owned_job(
    agent_id: &str,
    session: &str,
    agent_name: &str,
    computer_id: Option<&str>,
    job: &Job,
    now_ms: i64,
) -> Value {
    let active = job.status.is_active();
    // Lost is not failed: nobody heard from it any more, which says nothing about its work.
    let lost = job.lost();
    let signs = [job.heartbeat_at_ms, job.progress_at_ms];
    let last_sign = signs.iter().flatten().max();
    let freshness = match last_sign {
        _ if job.provider_owned() => "unknown",
        _ if lost => "stale",
        None => "unknown",
        Some(at) if (now_ms - at).max(0) <= job.heartbeat_timeout_ms => "fresh",
        Some(_) => "stale",
    };
    let outcome = job.outcome_state();
    json!({
        "job_id": job.id,
        "agent_id": agent_id,
        "session": session,
        "kind": job.kind,
        "title": job.title,
        "detail": job.detail,
        "status": job.status.as_str(),
        "started_at": job.started_at_ms,
        "updated_at": job.updated_at_ms,
        "cancelled_at": job.cancelled_at_ms,
        "heartbeat_at": job.heartbeat_at_ms,
        "heartbeat_timeout_ms": job.heartbeat_timeout_ms,
        "heartbeat_source": job.heartbeat_source,
        "worker_pid": (job.worker.pid != 0).then_some(job.worker.pid),
        "worker_start_token": job.worker.start_token,
        "terminal_at": job.terminal_at_ms,
        "terminal_reason": job.terminal_reason,
        "revision": job.revision,
        "generation": job.generation,
        "owner_kind": if computer_id.is_some() { "computer" } else { "agent" },
        "computer_id": computer_id,
        "progress_text": job.progress_text,
        "progress_at": job.progress_at_ms,
        "log_path": job.log_path,
        "worker_cwd": job.worker_cwd,
        "started_trace_id": job.started_trace_id,
        "metadata": if job.metadata.is_object() { job.metadata.clone() } else { json!({}) },
        "agent_name": agent_name,
        "heartbeat_age_ms": job.heartbeat_at_ms.map(|at| (now_ms - at).max(0)),
        "worker_freshness": freshness,
        "is_terminal": !active,
        "can_cancel": active && !job.provider_owned(),
        "elapsed_ms": (job.terminal_at_ms.unwrap_or(now_ms) - job.started_at_ms).max(0),
        "outcome_state": outcome,
    })
}

/// An artifact changed: an app that shows it asks for it again.
pub fn artifact_updated(record: &AgentRecord, artifact_id: &str) -> Value {
    json!({
        "type": "artifact-updated",
        "session": record.session,
        "agent_id": record.agent_id,
        "artifact_id": artifact_id,
    })
}

/// A clip of what an agent says aloud is there to be played: where a player gets it, as a
/// file, as a stream while it is being made, and whole once it is. Told before the clip's
/// first byte is there.
pub fn audio(record: &AgentRecord, clip: u64, name: &str, trace_id: Option<&str>) -> Value {
    json!({
        "type": "audio",
        "url": format!("/audio/{name}"),
        "name": name,
        "session": record.session,
        "clip_id": clip,
        "agent_id": record.agent_id,
        "persona": record.persona,
        "trace_id": trace_id,
        "streamable": true,
        "stream_url": format!("/clips/{clip}/stream"),
        "complete_url": format!("/clips/{clip}/complete.mp3"),
    })
}

/// The same for a clip that is played whichever agent is open, and before what waits
/// there: one that was held until its agent's turn came.
pub fn audio_across(record: &AgentRecord, clip: u64, name: &str, trace_id: Option<&str>) -> Value {
    let mut event = audio(record, clip, name, trace_id);
    if let Some(fields) = event.as_object_mut() {
        fields.insert("herald".to_string(), json!(true));
    }
    event
}

/// A clip of something said outside every turn: a question the router of spoken messages
/// asks as an agent, or a word of its own (`session`: none). No line of any agent's, and
/// played whichever agent is open.
pub fn announcement(session: Option<&str>, name: &str) -> Value {
    json!({
        "type": "audio",
        "url": format!("/audio/{name}"),
        "name": name,
        "session": session,
        "herald": true,
    })
}

/// The clip that says an agent has something for its user: no line of the agent's, and
/// played whichever agent is open.
pub fn herald(session: &str, name: &str) -> Value {
    json!({
        "type": "audio",
        "url": format!("/audio/{name}"),
        "name": name,
        "session": session,
        "herald": true,
    })
}

/// The clip a line became, as it was announced, for an app that asks what it missed.
/// `None`: the line has no clip.
pub fn audio_of(record: &AgentRecord, line: &Line) -> Option<Value> {
    let mut event = audio(
        record,
        line.clip_id?,
        line.clip.as_deref()?,
        line.trace_id.as_deref(),
    );
    if let Some(fields) = event.as_object_mut() {
        if line.across {
            fields.insert("herald".to_string(), json!(true));
        }
        if let Some(event_id) = line.event_id {
            fields.insert("event_id".to_string(), json!(event_id));
        }
    }
    Some(event)
}

/// The clip a line became, for an app that plays a reply again: where its file is, and
/// when it was made (`message_audio.py`, `retained_events`).
pub fn audio_kept(record: &AgentRecord, line: &Line) -> Option<Value> {
    Some(json!({
        "type": "audio",
        "clip_id": line.clip_id?,
        "session": record.session,
        "agent_id": record.agent_id,
        "persona": record.persona,
        "trace_id": line.trace_id,
        "ts": line.claimed_at_ms.unwrap_or(line.queued_at_ms),
        "url": format!("/audio/{}", line.clip.as_deref()?),
    }))
}

/// A reply that was not spoken (feature `speech_outcome`): words for the user made from the
/// reason and the provider's name, the reason (also as `error`), the provider that was to
/// speak and the turn whose reply it is, each left out when there is none.
pub fn tts_error(
    record: &AgentRecord,
    message: &str,
    reason: &str,
    provider: &str,
    trace: &str,
) -> Value {
    let mut told = json!({
        "type": "tts-error",
        "session": record.session,
        "agent_id": record.agent_id,
        "persona": record.persona,
        "message": message,
        "error": reason,
        "reason": reason,
    });
    if !provider.is_empty() {
        told["provider"] = json!(provider);
    }
    if !trace.is_empty() {
        told["trace_id"] = json!(trace);
    }
    told
}

/// How many requests wait for the user changed, or may have.
pub fn attention_updated(count: usize) -> Value {
    json!({ "type": "attention-updated", "attention_count": count })
}

/// A background job changed: the job as it now stands, under the number of the change.
pub fn job_updated(record: &AgentRecord, changed: &Job, now_ms: i64) -> Value {
    json!({
        "type": "background-job-updated",
        "change_revision": changed.revision,
        "observed_at": now_ms,
        "job_id": changed.id,
        "session": record.session,
        "agent_id": record.agent_id,
        "status": changed.status.as_str(),
        "job": job(record, changed, now_ms),
    })
}

/// A job's timeline as `GET /background-jobs/<id>` gives it: each change with what kind of
/// change it was, read off the entry before it.
pub fn job_timeline(entries: &[JobRecord]) -> Vec<Value> {
    let mut before: Option<&str> = None;
    entries
        .iter()
        .map(|entry| {
            let status = entry.job.status.as_str();
            let change = if before != Some(status) {
                "status"
            } else if !entry.note.is_empty() {
                "progress"
            } else {
                "update"
            };
            before = Some(status);
            json!({
                "event_id": entry.job.revision,
                "observed_at": entry.at_ms,
                "status": status,
                "note": entry.note,
                "change": change,
            })
        })
        .collect()
}

/// A text cut to `max` characters, the last of them an ellipsis when something was left out.
fn cut(text: String, max: usize, trim_before_mark: bool) -> String {
    if text.chars().count() <= max {
        return text;
    }
    let kept: String = text.chars().take(max.saturating_sub(1)).collect();
    let kept = if trim_before_mark {
        kept.trim_end()
    } else {
        kept.as_str()
    };
    format!("{kept}…")
}

/// The longest preview a notification carries.
const NOTIFICATION_PREVIEW_MAX: usize = 180;

/// What an automated check says when it found nothing to do. Nobody is told of those.
const NOTHING_TO_DO: [&str; 3] = [
    "heartbeat check: no action needed.",
    "leader check: no action needed.",
    "automated check: no action needed.",
];

/// What a notification says of a reply, and why the user is told: what the agent said aloud,
/// when it said something aloud (`speak`), otherwise what it wrote (`text-reply`). `None` for
/// a reply that has nothing for the user in it.
pub fn notification_preview(reply: &str) -> Option<(String, &'static str)> {
    // Clean the extracted text inside speak markers so only spoken emotion tags are
    // removed, as in the Python Host's notification preview (R10).
    let spoken = markup::speak_blocks(&markup::strip_team_blocks(reply), true).join(" ");
    let spoken = markup::clean_for_display(&format!("<speak>{spoken}</speak>"), true);
    if !spoken.is_empty() {
        return Some((cut(spoken, NOTIFICATION_PREVIEW_MAX, false), "speak"));
    }
    let written = visible_preview(reply);
    if written.is_empty() {
        return None;
    }
    Some((written, "text-reply"))
}

/// What a notification shows of a written text, as the chat list shows it (an app puts it on
/// the chat's line): what it holds ([`visible_part`]) in English, cut. Empty when nothing is
/// left for the user in it (the Python Host's `_visible_text_preview`).
pub fn visible_preview(text: &str) -> String {
    visible_part(text).map_or_else(String::new, |part| {
        part.cut(NOTIFICATION_PREVIEW_MAX).english()
    })
}

/// What a written text holds as the chat list says it ([`list_line::read`]), or `None` when
/// nothing is left for the user in it: a heartbeat's marker, an automated check that found
/// nothing to do.
pub fn visible_part(text: &str) -> Option<Part> {
    let mut written = text.to_string();
    for marker in ["HEARTBEAT_OK", "LEADER_NOOP"] {
        written = written.replace(marker, "");
    }
    let cleaned = markup::clean_for_display(&written, true);
    if cleaned.is_empty() || NOTHING_TO_DO.contains(&cleaned.to_lowercase().as_str()) {
        return None;
    }
    list_line::read(&markup::clean_for_display(&written, false))
}

/// The kind and values of a notification's `preview` (`preview_parts`, feature
/// `chat_preview_parts`), as an app words it on the chat's line: what was said aloud is its
/// words; what was written, what it holds.
fn notification_parts(reply: &str, kind: Option<&str>, preview: &str) -> Value {
    if kind == Some("speak") {
        return Part::Text(preview.to_string()).json();
    }
    visible_part(reply).map_or(Value::Null, |part| {
        part.cut(NOTIFICATION_PREVIEW_MAX).json()
    })
}

/// What of an agent decides whether the user is told of what it says. A helper reports to the
/// agent that made it: what it says is marked unread and pages nobody, as if it were muted. A
/// quiet agent (a janitor) tells nobody, whatever began its turn. No setting treats automation
/// specially on this Host yet.
fn capabilities(record: &AgentRecord) -> notify::Capabilities {
    notify::Capabilities {
        muted: record.muted || record.is_helper(),
        quiet: record.is_quiet(),
        ..notify::Capabilities::default()
    }
}

/// The user told of an agent's note (`POST /agent-notes`), as the apps are told it (the Python
/// Host's `classify_note` and `event_payload`): a notification of its own, keyed by the note's
/// row, at the note's millisecond. `Err` with the reason when the rule tells nobody (a quiet
/// agent). The turn the note was left in does not silence it: the note is the agent's explicit
/// act addressed to the user. Mute and the helper rule take only the push, as for a reply.
pub fn note_notification(
    record: &AgentRecord,
    message_id: &str,
    text: &str,
    done_ms: i64,
) -> Result<Value, String> {
    match coordination::note_decision(&capabilities(record)) {
        notify::Decision::Notify {
            reason,
            push,
            muted,
            ..
        } => Ok(json!({
            "type": "user-notification",
            "notification_id": coordination::note_notification_id(message_id),
            "agent_id": record.agent_id,
            "session": record.session,
            "persona": record.persona,
            "done_ts": done_ms,
            "source_message_id": message_id,
            "cause_message_id": "",
            "origin": coordination::NOTE_ORIGIN,
            "push": push,
            "badge": true,
            "unread": true,
            "muted": muted,
            "preview": visible_preview(text),
            "preview_parts": notification_parts(text, None, ""),
            "reason": reason,
        })),
        notify::Decision::Suppress { reason } => Err(reason),
    }
}

/// The keys of the texts the Host made for a notification, as the apps are told them beside
/// its English (`title_loc_key`, `title_loc_args`, `body_loc_key`, `body_loc_args`).
fn put_locs(told: &mut Value, title: Option<&notify_events::Loc>, body: &notify_events::Loc) {
    if let Some(title) = title {
        told["title_loc_key"] = json!(title.key);
        told["title_loc_args"] = json!(title.args);
    }
    told["body_loc_key"] = json!(body.key);
    told["body_loc_args"] = json!(body.args);
}

/// What the Host knows of a failed turn beyond how it ended: what [`failed_notification`]
/// explains it from, as the agent's state explains it (`turn_error::explained`).
#[derive(Debug, Clone, Copy, Default)]
pub struct FailedTurn<'a> {
    pub model: &'a str,
    /// The user's own message the turn was for: what a retry sends again. Empty: none.
    pub message_id: &'a str,
    pub trace_id: &'a str,
}

/// The user told that a turn failed (event `failed`): once the Host has stopped trying, of a
/// kind the user is told of ([`failures::NOTIFY`]). Not a Stop, which is someone's own act;
/// not of a helper, which reports to its maker; not of a quiet agent; not of a turn that was
/// talk between agents or routine. The chat is marked unread: what was asked was not done.
/// Its words are the failure as every app draws it (`docs/turn-errors.md`): the key of the
/// sentence and its arguments (a time as epoch milliseconds), the English as the fallback,
/// and the first of its actions. `None` where nobody is told.
pub fn failed_notification(
    record: &AgentRecord,
    ended: &Settled,
    turn: &FailedTurn<'_>,
) -> Option<Value> {
    let (kind, said) = match &ended.outcome {
        Outcome::Failed { kind, reason } => (kind.as_str(), reason.as_str()),
        Outcome::Interrupted { reason } => (failures::INTERRUPTED, reason.as_str()),
        _ => return None,
    };
    let origin = ended.origin.name();
    if !failures::NOTIFY.contains(&kind)
        || record.is_helper()
        || record.is_quiet()
        || !notify::tells_failure(origin)
    {
        return None;
    }
    let error = clarp_kernel::turn_error::explained(&clarp_kernel::turn_error::Failure {
        kind,
        said,
        backend: &record.backend,
        model: turn.model,
        message_id: turn.message_id,
        trace_id: turn.trace_id,
        at_ms: ended.ended_at_ms,
        ..clarp_kernel::turn_error::Failure::default()
    });
    let key = error["key"].as_str().unwrap_or("error.unknown");
    let params = &error["params"];
    let args: Vec<Value> = clarp_kernel::turn_error::placeholders(key)
        .iter()
        .map(|name| match *name {
            "time" => params["time_ms"].clone(),
            name => params[name].clone(),
        })
        .collect();
    let name = crate::pusher::display_name(record);
    let title = notify_events::Loc::new("notify.body.failed_title", &[name]);
    let body = notify_events::Loc {
        key: key.to_string(),
        args,
    };
    let mut told = json!({
        "type": "user-notification",
        "event": notify_events::Event::Failed.id(),
        "notification_id": notify_events::failed_id(&record.agent_id, ended.id.0),
        "agent_id": record.agent_id,
        "session": record.session,
        "persona": record.persona,
        "origin": origin,
        "reason": format!("failed:{kind}"),
        "error_kind": kind,
        "error_code": error["code"],
        "turn_id": ended.id.0,
        "cause_message_id": turn.message_id,
        "source_message_id": "",
        "title": title.english(),
        "preview": error["text"]["en"],
        "done_ts": ended.ended_at_ms,
        "badge": true,
        "unread": true,
        "push": !record.muted,
        "muted": record.muted,
    });
    if !params["time_ms"].is_null() {
        told["time_ms"] = params["time_ms"].clone();
    }
    // The first action is the one a notification offers; never the text to copy.
    if let Some(first) = error["actions"].get(0) {
        let mut primary = json!({ "id": first["id"] });
        if !first["at_ms"].is_null() {
            primary["at_ms"] = first["at_ms"].clone();
        }
        told["primary_action"] = primary;
    }
    put_locs(&mut told, Some(&title), &body);
    Some(told)
}

/// The user told that a job of an agent's own ended (event `job_done`), succeeded or failed.
/// A job that mirrors a helper (`sub-agent`) is the helper's, which reports by itself; a
/// cancelled job was ended on purpose. Not of a helper, a quiet agent, or an agent whose words
/// go to no push service (the job's title is its words). A job's end is no message: no badge,
/// nothing unread.
pub fn job_notification(record: &AgentRecord, job: &Job, at_ms: i64) -> Option<Value> {
    use clarp_kernel::jobs::JobStatus;
    let key = match job.status {
        JobStatus::Succeeded => "notify.body.job_succeeded",
        JobStatus::Failed => "notify.body.job_failed",
        _ => return None,
    };
    if job.kind == "sub-agent" || record.is_helper() || record.is_quiet() || record.bound() {
        return None;
    }
    let named = if job.title.trim().is_empty() {
        job.kind.trim()
    } else {
        job.title.trim()
    };
    let body = notify_events::Loc::new(key, &[named]);
    let status = job.status.as_str();
    let mut told = json!({
        "type": "user-notification",
        "event": notify_events::Event::JobDone.id(),
        "notification_id": notify_events::job_id(&job.id, job.generation, status),
        "agent_id": record.agent_id,
        "session": record.session,
        "persona": record.persona,
        "origin": "job",
        "reason": format!("job:{status}"),
        "job_id": job.id,
        "job_status": status,
        "cause_message_id": "",
        "source_message_id": "",
        "preview": body.english(),
        "done_ts": at_ms,
        "badge": false,
        "unread": false,
        "push": true,
        "alert": true,
        "muted": record.muted,
    });
    put_locs(&mut told, None, &body);
    Some(told)
}

/// The message a finished turn answered, as far as telling the user of the turn looks at it.
#[derive(Debug, Clone, Copy, Default)]
pub struct Asked<'a> {
    /// The message's id.
    pub message_id: &'a str,
    /// The app that sent it, when it said.
    pub client: &'a str,
}

/// A finished turn the user should know about: what an app badges and marks unread from.
/// `None` when the rule says nobody is told ([`clarp_kernel::notify`]): the reply it ended on
/// has nothing for the user in it, or the turn was talk between agents.
pub fn user_notification(
    record: &AgentRecord,
    notification_id: &str,
    asked: &Asked<'_>,
    reply: &Versioned,
    done_ms: i64,
) -> Option<Value> {
    let Entry::Reply(said) = &reply.entry else {
        return None;
    };
    let (preview, kind) = notification_preview(&said.text).unzip();
    let parts = notification_parts(&said.text, kind, preview.as_deref().unwrap_or(""));
    let turn = notify::Completed {
        agent_id: &record.agent_id,
        has_cause: !asked.message_id.is_empty(),
        content: kind.unwrap_or(""),
        interrupted: false,
        client: asked.client,
    };
    let agent = capabilities(record);
    let notify::Decision::Notify {
        reason,
        push,
        muted,
        ..
    } = notify::decide(said.origin.name(), &turn, &agent, false)
    else {
        return None;
    };
    Some(json!({
        "type": "user-notification",
        "notification_id": notification_id,
        "agent_id": record.agent_id,
        "session": record.session,
        "persona": record.persona,
        "origin": said.origin.name(),
        "reason": reason,
        "cause_message_id": asked.message_id,
        "source_message_id": reply.entry.id(),
        "preview": preview.unwrap_or_default(),
        "preview_parts": parts,
        "done_ts": done_ms,
        "badge": true,
        "unread": true,
        "push": push,
        "muted": muted,
    }))
}

/// What this Host has of a turn an agent finished for its user, as the rule that shows such
/// turns to the Oracle's voice takes it ([`clarp_kernel::oracle::attention::finished`]):
/// what the user was told of its end, and the answer and the message that began it as the
/// agent's conversation has them. `None` where nobody was told of its end.
///
/// `asked` and `answer` are that message and the row that closed the turn. Nothing the
/// user or the Oracle wrote has entered the conversation since: or this would not be the
/// last turn they began.
pub fn finished(
    record: &AgentRecord,
    status: &Status,
    asked: &Versioned,
    answer: &Versioned,
) -> Option<Value> {
    let (Entry::Message(message), Some(end)) = (&asked.entry, &answer.turn) else {
        return None;
    };
    let from = Asked {
        message_id: &message.id,
        client: message.client.as_deref().unwrap_or(""),
    };
    let id = notify::id(&record.agent_id, end.ended_at_ms);
    let mut told = user_notification(record, &id, &from, answer, end.ended_at_ms)?;
    let conversation = session_name(record, status);
    let as_it_has = |row: &Versioned| {
        let row = self::row(row);
        json!({
            "role": row["role"], "agent_id": record.agent_id,
            "backend_session_id": conversation, "origin": row["origin"], "text": row["text"],
        })
    };
    told["notify"] = json!(true);
    told["backend_session_id"] = json!(conversation);
    told["answer"] = as_it_has(answer);
    told["asked"] = as_it_has(asked);
    told["written_to_since"] = json!(false);
    Some(told)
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

// ---- a conversation --------------------------------------------------------------------------

/// How a turn ended, on the row that closed it. A turn is named by the trace its message was
/// sent under, which is the name the apps already know it by.
fn turn_end(end: &TurnEnd) -> Value {
    let mut summary = json!({
        "turn_id": end.trace_id.clone().unwrap_or_else(|| end.turn.to_string()),
        "status": end.status,
        "started_at_ms": end.started_at_ms,
        "ended_at_ms": end.ended_at_ms,
        "worked_ms": end.started_at_ms.map(|started| end.ended_at_ms - started),
        "tool_count": end.tool_count,
    });
    // How often the turn spoke to its user from the side (`POST /agent-notes`), when it did.
    if end.note_count > 0 {
        summary["note_count"] = json!(end.note_count);
    }
    if let Some(replaced_by) = &end.replaced_by {
        summary["replaced_by"] = json!(replaced_by);
    }
    // Why a turn that did not complete ended, in the Host's words (`turn_end_reason`).
    if let Some(reason) = end.reason.as_deref().filter(|_| end.status != "completed") {
        summary["reason"] = json!(reason);
    }
    // The kind of a failed turn's failure (`failure_kind`), so an app tells a turn ended from
    // outside from the tool's error without reading the words.
    if let Some(kind) = end.kind.as_deref().filter(|_| end.status == "failed") {
        summary["kind"] = json!(kind);
    }
    if let Some(tokens_in) = end.tokens_in {
        summary["tokens_in"] = json!(tokens_in);
    }
    if let Some(tokens_out) = end.tokens_out {
        summary["tokens_out"] = json!(tokens_out);
    }
    if let Some(micros) = end.cost_micros {
        summary["cost_usd"] = json!(micros as f64 / 1_000_000.0);
    }
    summary
}

/// What a chat shows in place of the prompt of an automated turn: the prompt is the Host's
/// or a watcher's own business.
fn automated_prompt(kind: &str) -> Option<&'static str> {
    match kind {
        "heartbeat" => Some("Automated heartbeat check"),
        "leader_tick" => Some("Automated leader check"),
        "watcher" => Some("Automated watcher event"),
        clarp_kernel::turn::GOAL_WAKE => Some("Goal check-in"),
        _ => None,
    }
}

/// Whether a row the other Host served is a goal's wake: by its id, as this Host files one.
fn imported_goal_wake(row: &Value) -> bool {
    let origin = row["origin"].as_str().unwrap_or("");
    row["role"] == "user"
        && row["id"].as_str().is_some_and(|id| {
            clarp_kernel::turn::message_automation_kind(origin, id) == clarp_kernel::turn::GOAL_WAKE
        })
}

/// A goal's wake as a chat shows it: automated, filed as one, the prompt left out.
fn quiet_goal_wake(row: &mut Value) {
    row["automated"] = json!(true);
    row["automation_kind"] = json!(clarp_kernel::turn::GOAL_WAKE);
    row["text"] = json!(automated_prompt(clarp_kernel::turn::GOAL_WAKE).unwrap_or_default());
}

/// What a chat shows in place of an automated turn's reply that only says there was nothing
/// to do.
fn automated_reply(kind: &str, said: &str) -> Option<&'static str> {
    match kind {
        "heartbeat" if said.contains("HEARTBEAT_OK") => Some("Heartbeat check: no action needed."),
        "leader_tick" if said.contains("LEADER_NOOP") => Some("Leader check: no action needed."),
        _ => None,
    }
}

/// Whether a row is what a list of chats shows as the last thing said in one: something
/// someone said, not a tool call, and nothing automated.
pub fn previewed(version: &Versioned) -> bool {
    previewed_entry(&version.entry)
}

pub(crate) fn previewed_entry(entry: &Entry) -> bool {
    let by_hand = entry.automation_kind().is_empty();
    match entry {
        Entry::Message(message) => by_hand && !message.text.is_empty(),
        Entry::Reply(reply) => by_hand && !reply.text.is_empty(),
        Entry::Notice(notice) => notice.code != Notice::TRANSIT && !notice.text.is_empty(),
        Entry::Note(note) => !note.text.is_empty(),
        Entry::Imported(imported) => {
            let row = &imported.row;
            if imported_goal_wake(row) {
                return false;
            }
            let said = row["text"].as_str().is_some_and(|text| !text.is_empty());
            let tool = row["tool_name"]
                .as_str()
                .is_some_and(|name| !name.is_empty());
            by_hand && said && !tool
        }
        Entry::Tool(_) | Entry::TurnEnd(_) | Entry::Commentary(_) => false,
    }
}

/// One use of a tool as the card a conversation shows of it: what was asked of the tool in
/// the words of its kind, `recorded` while it runs, and `ok` or `error` with the beginning
/// of what came back once it has returned. A use its turn was interrupted under reads
/// `interrupted`. What was given to the tool whole and what it gave back whole do not
/// leave the Host this way.
fn card(call: &ToolCall) -> Value {
    let mut card = tools::card(&call.name, &call.input, &call.id);
    match call.status {
        ToolStatus::Running => {}
        ToolStatus::Interrupted => card["status"] = json!("interrupted"),
        ToolStatus::Ok | ToolStatus::Error => {
            let came_back = Value::from(call.output.clone().unwrap_or_default());
            tools::returned(&mut card, &came_back, call.status == ToolStatus::Error);
        }
    }
    card
}

/// The cell of a call as its row shows it: as it was made when the call was last seen. A
/// call its turn was interrupted under runs no longer: its cell says so.
fn cell_shown(cell: &Value, call: &ToolCall) -> Value {
    let mut cell = cell.clone();
    if call.status == ToolStatus::Interrupted
        && cell["status"] == "running"
        && cell["ephemeral"] != true
    {
        let over = match cell["title"].as_str() {
            Some("Running") => Some("Ran"),
            Some("Calling") => Some("Called"),
            Some("Searching") => Some("Searched"),
            Some("Exploring") => Some("Explored"),
            _ => None,
        };
        if let Some(over) = over {
            cell["title"] = json!(over);
        }
        cell["status"] = json!("recorded");
        let cut_off = json!({ "label": "", "text": "(interrupted)", "kind": "muted" });
        match cell["lines"].as_array_mut() {
            Some(lines) => lines.push(cut_off),
            None => cell["lines"] = json!([cut_off]),
        }
    }
    cell
}

/// One thing of a conversation as the contract's "turn": a row, with every field of a row.
pub fn row(version: &Versioned) -> Value {
    if let Entry::Imported(imported) = &version.entry {
        // A row from the Host the agent came from is served as that Host served it. Only its
        // revision is this Host's: that is what orders it among the rows written here.
        let mut row = imported.row.clone();
        if row.is_object() {
            row["revision"] = json!(version.revision);
            // A goal's wake the other Host showed as typed is the Host's own business here too.
            if imported_goal_wake(&row) {
                quiet_goal_wake(&mut row);
            }
        }
        return row;
    }
    let mut row = json!({
        "id": version.entry.id(),
        "role": "assistant",
        "text": "",
        "revision": version.revision,
        "timestamp": iso(version.ts_ms),
        "kind": null,
        "phase": null,
        "origin": "user",
        "trace_id": "",
        "tool_name": null,
        "tools": [],
        "display_cells": [],
        "automated": false,
        "automation_kind": "",
        "sender_agent_id": "",
        "sender_name": "",
        "sender_session": "",
        "reply_to_agent_id": "",
        "reply_to_name": "",
        "reply_to_session": "",
        "audience": coordination::USER,
    });
    // What a watcher or the Host's own routine began is marked, for an app to fold away.
    let kind = version.entry.automation_kind();
    row["automated"] = json!(!kind.is_empty());
    row["automation_kind"] = json!(kind);
    match &version.entry {
        Entry::Message(message) => {
            row["role"] = json!("user");
            if let Some(sent_at_ms) = message.sent_at_ms {
                row["sent_at"] = json!(iso(sent_at_ms));
            }
            row["text"] = match automated_prompt(kind) {
                Some(shown) => json!(shown),
                None => json!(markup::strip_hidden_blocks(&message.text)),
            };
            row["trace_id"] = json!(message.trace_id.clone().unwrap_or_default());
            // Read into a turn other than its own: that turn's trace (its `turn_id`) and number
            // (feature `read_into`), and how (`at`, feature `read_into_at`): `start`, with the
            // turn's own message in the prompt it began with, so it stands above the turn's work
            // and splits none of it, or `steer`, into the turn as it ran. Absent on a message
            // that began its own turn.
            if let Some(into) = &version.read_into {
                row["read_into"] = json!({
                    "trace_id": into.trace_id, "turn": into.turn, "at": into.at.name(),
                });
            }
            row["origin"] = json!(message.origin.name());
            if let Some(sender) = &message.sender {
                row["sender_agent_id"] = json!(sender.agent_id);
                row["sender_name"] = json!(sender.name);
                row["sender_session"] = json!(sender.session);
            }
        }
        Entry::Reply(reply) => {
            // The app gets the saved voice and team markup and hides it in its display.
            // Internal metadata remains on the Host.
            let said = markup::strip_hidden_blocks(&reply.text);
            row["text"] = match automated_reply(kind, &said) {
                Some(shown) => json!(shown),
                None => json!(said),
            };
            row["trace_id"] = json!(reply.trace_id.clone().unwrap_or_default());
            row["origin"] = json!(reply.origin.name());
            // An answer to another agent says whom it answers. It never names that agent
            // as its sender: the answer is this agent's own. The name and the session are
            // filled in by whoever knows the fleet ([`reply_to`]).
            if let Origin::Agent { agent_id } = &reply.origin {
                row["reply_to_agent_id"] = json!(agent_id);
            }
            // The tools its message calls, a card each, in the message's order.
            row["tools"] = version
                .tools
                .iter()
                .filter(|c| c.cell.is_none())
                .map(card)
                .collect();
            row["display_cells"] = version
                .tools
                .iter()
                .filter_map(|c| c.cell.as_ref().map(|cell| cell_shown(cell, c)))
                .collect();
            // What a message said, it said along the way when tool work came after it in
            // its turn, and at the end otherwise. One that said nothing has no phase, and
            // neither has one that is still being written.
            if !version.live
                && row["text"]
                    .as_str()
                    .is_some_and(|text| !text.trim().is_empty())
            {
                let phase = if version.commentary {
                    "commentary"
                } else {
                    "final"
                };
                row["phase"] = json!(phase);
            }
        }
        // A call no message of the agent carries is a row by itself.
        Entry::Tool(call) => {
            row["kind"] = json!("tool");
            row["trace_id"] = json!(call.trace_id.clone().unwrap_or_default());
            row["origin"] = json!(call.origin.name());
            row["tool_name"] = json!(call.name);
            // Shown as its tool's own reader shows it where that is a cell, and as a card
            // otherwise: never both, since an app shows each.
            match &call.cell {
                Some(cell) => row["display_cells"] = json!([cell_shown(cell, call)]),
                None => row["tools"] = json!([card(call)]),
            }
        }
        // Why a turn failed, under the message that caused it: the Host's own word, not the
        // agent's and not the user's.
        // The Host's row on a change of the agent's backend (feature `agent_backend_transit`).
        Entry::Notice(notice) if notice.code == Notice::TRANSIT => {
            row["role"] = json!("system");
            row["origin"] = json!("system");
            row["kind"] = json!(Notice::TRANSIT);
            row["text"] = json!(notice.text);
            row["trace_id"] = json!("");
        }
        Entry::Notice(notice)
            if matches!(notice.code.as_str(), Notice::TURN_FAILED | Notice::SYSTEM) =>
        {
            row["origin"] = json!("system");
            row["text"] = json!(notice.text);
            row["trace_id"] = json!(notice.trace_id.clone().unwrap_or_default());
            // The failure's kind (`failure_kind`), as the turn's end has it in `turn.kind`. Not
            // the row's `kind`, which says what sort of row it is.
            if let Some(kind) = &notice.kind {
                row["failure_kind"] = json!(kind);
            }
        }
        Entry::Notice(notice) => {
            row["kind"] = json!("notice");
            row["text"] = json!(notice.text);
            row["trace_id"] = json!(notice.trace_id.clone().unwrap_or_default());
        }
        // What the agent left for its user: an ordinary reply to every app, kind `note`.
        Entry::Note(note) => {
            row["kind"] = json!(clarp_kernel::coordination::NOTE_KIND);
            row["origin"] = json!(clarp_kernel::coordination::NOTE_ORIGIN);
            row["text"] = json!(note.text);
            row["trace_id"] = json!(note.trace_id.clone().unwrap_or_default());
        }
        // Served as it came, above.
        Entry::Imported(_) => {}
        // Never rows of their own: they are told on the row they belong to.
        Entry::TurnEnd(_) | Entry::Commentary(_) => {}
    }
    if let Some(end) = &version.turn {
        row["turn"] = turn_end(end);
    }
    // A row of a turn that answers another agent is for the agents; a note never is. Whether
    // the agent's rows are shown so at all is its page's to say ([`log_response`]).
    let marked = version.coordination.as_ref().map(|_| coordination::AGENTS);
    row["audience"] = json!(coordination::row_audience(row["kind"].as_str(), marked));
    row
}

/// The turn error of a row that says why a turn failed or was cut off (feature
/// `turn_error_explained`, `docs/turn-errors.md`): its code, its sentence in both languages,
/// what the user can do and the tool's raw words. `None` for any other row. A row written
/// before the feature is read the same way, so the history is told as plainly.
pub fn turn_error_of(
    version: &Versioned,
    row: &Value,
    backend: &str,
    model: &str,
    sent_by_user: &dyn Fn(&str) -> bool,
) -> Option<Value> {
    use clarp_kernel::turn_error::{Failure, explained};
    let interrupted = |text: &str, kind: Option<&String>| match kind {
        Some(kind) if !kind.is_empty() => kind.clone(),
        _ => match failures::classify_error(text) {
            failures::UNKNOWN | failures::RUNNER_EXIT => failures::INTERRUPTED.to_string(),
            kind => kind.to_string(),
        },
    };
    let (kind, said, message_id, trace_id) = match &version.entry {
        Entry::Notice(notice)
            if notice.code == Notice::TURN_FAILED || notice.code == "usage-limit" =>
        {
            (
                if notice.code == "usage-limit" {
                    failures::USAGE_LIMIT.to_string()
                } else {
                    notice.kind.clone().unwrap_or_default()
                },
                notice.text.as_str(),
                notice.id.strip_prefix("marker-").unwrap_or(""),
                notice.trace_id.as_deref().unwrap_or(""),
            )
        }
        Entry::Notice(notice) if notice.code == "turn-interrupted" => (
            interrupted(&notice.text, notice.kind.as_ref()),
            notice.text.as_str(),
            "",
            notice.trace_id.as_deref().unwrap_or(""),
        ),
        Entry::Imported(_)
            if row["role"] == "assistant"
                && row["origin"] == "system"
                && row.get("error").is_none() =>
        {
            let text = row["text"].as_str().unwrap_or("");
            let kind = row["failure_kind"].as_str().unwrap_or("").to_string();
            // Only what reads as a failure: a system row of the Host it came from may say
            // anything else (a move, a call).
            if kind.is_empty()
                && !text.starts_with("Turn failed")
                && failures::classify_error(text) == failures::UNKNOWN
            {
                return None;
            }
            (kind, text, "", row["trace_id"].as_str().unwrap_or(""))
        }
        _ => return None,
    };
    if said.trim().is_empty() {
        return None;
    }
    // Only the user's own message can be sent again (`POST /turn-retry`): a goal's wake, an
    // agent's word or a schedule's prompt has no button for it.
    let message_id = if sent_by_user(message_id) {
        message_id
    } else {
        ""
    };
    Some(explained(&Failure {
        kind: &kind,
        said,
        backend,
        model,
        message_id,
        trace_id,
        resets_at_ms: None,
        at_ms: version.ts_ms,
        row: true,
    }))
}

/// The name of an agent's conversation. It is the Host's own: chosen when the agent was made,
/// or brought along when the agent moved here, and the same from the first message on. A tool
/// that can be told its session's name is told this one (Claude); one that names its session
/// itself (Codex) is resumed by its own name, which no client sees. An agent that has not been
/// written to has no conversation yet.
pub fn conversation_id(record: &AgentRecord, status: &Status) -> String {
    if status.head_revision > 0 || status.backend_session.is_some() {
        record.conversation_id.clone()
    } else {
        String::new()
    }
}

/// A page of a conversation as `GET /log` answers it. `hides` says whether the agent's rows
/// of turns that answer another agent are shown as such (`coordination::can_leave_note`): an
/// agent that cannot leave a note for its user has every row the user's.
pub fn log_response(
    record: &AgentRecord,
    status: &Status,
    page: &Page,
    replace_required: bool,
    hides: bool,
) -> Value {
    // Claude Code keeps a transcript of its own under the session's name. The Python Host
    // names that file; so does this one, for what it is worth to whoever looks for it.
    let conversation = conversation_id(record, status);
    let file = (record.backend == "claude" && !conversation.is_empty())
        .then(|| format!("{conversation}.jsonl"));
    // The user's own messages on the page: a failure under one of them can be sent again. One
    // under a message the page does not hold is offered, and the Host's answer decides.
    let others: std::collections::HashSet<&str> = page
        .entries
        .iter()
        .filter_map(|version| match &version.entry {
            Entry::Message(message)
                if message.origin != Origin::User || message.sender.is_some() =>
            {
                Some(message.id.as_str())
            }
            _ => None,
        })
        .collect();
    let sent_by_user = |id: &str| !id.is_empty() && !others.contains(id);
    json!({
        "conversation_id": conversation,
        "turns": page.entries.iter().map(|version| {
            let mut row = row(version);
            // A row that tells why a turn failed says it for every app to draw the same way
            // (feature `turn_error_explained`), in the agent's backend and model.
            if let Some(error) = turn_error_of(version, &row, &record.backend, &record.model, &sent_by_user) {
                row["error"] = error;
            }
            // A row brought from another Host is the user's here, as every row of an agent
            // that cannot leave a note.
            if row.is_object() && (!hides || row.get("audience").is_none()) {
                row["audience"] = json!(coordination::USER);
            }
            if let Some(fields) = row.as_object_mut() {
                use clarp_kernel::chat_view::View;
                // A helper's chat holds the turns other agents give it as its conversation.
                let for_agents = fields.get("audience").and_then(Value::as_str) == Some(coordination::AGENTS);
                let view = if clarp_actor::conversation::in_conversation_view(
                    &version.entry,
                    version.session_rows,
                    for_agents,
                    page.helper_chat,
                ) {
                    View::Conversation
                } else {
                    View::Session
                };
                fields.insert("view".into(), json!(view));
                // Which session of the agent's tool the row came from: its own, or its
                // conversation fork's (issue 718, contract 153), and the conversation, which a
                // fork never changes. A session the Host does not know is not said.
                fields.insert("conversation_id".into(), json!(conversation));
                if let Some(session) = &version.session {
                    fields.insert("session_id".into(), json!(session));
                }
                if let Some(count) = version.session_rows {
                    fields.insert("session_rows".into(), json!(count));
                }
            }
            row
        }).collect::<Vec<_>>(),
        "latest_revision": page.latest_revision,
        "has_more": page.has_more,
        "missing": page.head_revision == 0,
        "replace_required": replace_required,
        "latest_ts": page.entries.last().map(|last| iso(last.ts_ms)).unwrap_or_default(),
        "cwd": record.cwd,
        "file": file,
        "includes_automated": true,
    })
}

/// A text as a card's header shows it: 240 signs at most, the last of them an ellipsis.
fn compact_owned(value: Value) -> Value {
    match value {
        Value::String(text) => {
            if text.len() <= 240 || text.chars().count() <= 240 {
                Value::String(text)
            } else {
                let cut: String = text.chars().take(239).collect();
                json!(format!("{}…", cut.trim_end()))
            }
        }
        other => other,
    }
}

fn take_kept(from: &mut Map<String, Value>, keys: &[&str]) -> Map<String, Value> {
    let mut out = Map::with_capacity(keys.len());
    for &key in keys {
        if let Some(value) = from.remove(key) {
            out.insert(key.to_string(), compact_owned(value));
        }
    }
    out
}

/// How many cards a row's tools make, counted before they are shortened: the cells a tool
/// with cells of its own shows, with an edit shown as the edit and not as its patch.
fn activity_count(tools: &[Value], cells: &[Value]) -> usize {
    if cells.is_empty() {
        return tools.len();
    }
    let is_edit = |tool: &&Value| {
        let name = tool.get("name").and_then(Value::as_str);
        tool.is_object() && matches!(name, Some("Edit" | "MultiEdit" | "Write"))
    };
    let edits = tools.iter().filter(is_edit).count();
    let shown = |cell: &&Value| !cell.is_object() || edits == 0 || cell["kind"] != "patch";
    cells.iter().filter(shown).count() + edits
}

/// A page of a conversation as an app asks for it that opens a card's details itself
/// (`include_tool_details=0`): keep every failed card alongside the representative.
/// Tools keep their first header. Display cells fold only non-failed cards
/// (`conversation.py`, PR 691).
/// Page byte budget for `GET /log?...&budget=1` (feature `log_budget`, issue 881).
pub const LOG_PAGE_BUDGET_BYTES: usize = 256 * 1024;
/// Rows larger than this serialized byte size are returned as previews when `budget=1`.
pub const LOG_ROW_PREVIEW_THRESHOLD_BYTES: usize = 128 * 1024;
/// Large text fields inside a preview row are cut to this byte limit at a UTF-8 char boundary.
pub const LOG_ROW_PREVIEW_FIELD_LIMIT_BYTES: usize = 16 * 1024;

fn cut_utf8_bytes(text: &str, max_bytes: usize) -> &str {
    if text.len() <= max_bytes {
        return text;
    }
    let mut end = max_bytes;
    while end > 0 && !text.is_char_boundary(end) {
        end -= 1;
    }
    &text[..end]
}

fn truncate_large_fields_in_object(obj: &mut Map<String, Value>, keys: &[&str], limit: usize) {
    for &key in keys {
        if let Some(Value::String(text)) = obj.get_mut(key)
            && text.len() > limit
        {
            let cut = cut_utf8_bytes(text, limit).to_owned();
            *text = cut;
        }
    }
}

/// Applies the `#881` byte budget to a `GET /log` response when `budget=1` is requested:
/// - Any row larger than 128 KiB is truncated to a preview (large text fields cut to 16 KiB at a
///   UTF-8 boundary) with `truncated: true` and `full_bytes: <original serialized byte size>`.
/// - On non-delta pages (`!is_delta`), keeps the newest rows that fit within 256 KiB (always at
///   least one row so paging moves), setting `has_more: true` when older rows are left out.
/// - On delta pages (`is_delta`), no row is ever left out; large rows still come as previews.
pub fn apply_log_budget(response: &mut Value, is_delta: bool) {
    let Some(rows) = response["turns"].as_array_mut() else {
        return;
    };
    let mut sizes = Vec::with_capacity(rows.len());
    for row in rows.iter_mut() {
        let full_bytes = serde_json::to_vec(row).map_or(0, |buf| buf.len());
        if full_bytes > LOG_ROW_PREVIEW_THRESHOLD_BYTES {
            if let Some(obj) = row.as_object_mut() {
                truncate_large_fields_in_object(
                    obj,
                    &["text", "content", "output", "result", "thinking"],
                    LOG_ROW_PREVIEW_FIELD_LIMIT_BYTES,
                );
                if let Some(Value::Array(tools)) = obj.get_mut("tools") {
                    for tool in tools.iter_mut() {
                        if let Some(tool_obj) = tool.as_object_mut() {
                            truncate_large_fields_in_object(
                                tool_obj,
                                &["output", "result", "input", "text", "content"],
                                LOG_ROW_PREVIEW_FIELD_LIMIT_BYTES,
                            );
                        }
                    }
                }
                if let Some(Value::Array(cells)) = obj.get_mut("display_cells") {
                    for cell in cells.iter_mut() {
                        if let Some(cell_obj) = cell.as_object_mut() {
                            truncate_large_fields_in_object(
                                cell_obj,
                                &["text", "output", "content", "detail"],
                                LOG_ROW_PREVIEW_FIELD_LIMIT_BYTES,
                            );
                        }
                    }
                }
                obj.insert("truncated".to_owned(), Value::Bool(true));
                obj.insert("full_bytes".to_owned(), json!(full_bytes));
            }
            let preview_bytes = serde_json::to_vec(row).map_or(full_bytes, |buf| buf.len());
            sizes.push(preview_bytes);
        } else {
            sizes.push(full_bytes);
        }
    }
    if !is_delta && !rows.is_empty() {
        let mut used = 0usize;
        let mut keep = 0usize;
        for &row_bytes in sizes.iter().rev() {
            if keep == 0 || used.saturating_add(row_bytes) <= LOG_PAGE_BUDGET_BYTES {
                used = used.saturating_add(row_bytes);
                keep += 1;
            } else {
                break;
            }
        }
        if keep < rows.len() {
            let drop_count = rows.len() - keep;
            rows.drain(0..drop_count);
            response["has_more"] = Value::Bool(true);
        }
    }
}

pub fn without_tool_details(response: &mut Value) {
    const TOOL_KEYS: [&str; 5] = ["id", "name", "summary", "action", "status"];
    const CELL_KEYS: [&str; 6] = ["id", "kind", "title", "summary", "status", "ephemeral"];
    let Some(rows) = response["turns"].as_array_mut() else {
        return;
    };
    for row in rows {
        let tools = row
            .get_mut("tools")
            .and_then(Value::as_array_mut)
            .map(std::mem::take)
            .unwrap_or_default();
        let cells = row
            .get_mut("display_cells")
            .and_then(Value::as_array_mut)
            .map(std::mem::take)
            .unwrap_or_default();
        let has_details = !tools.is_empty() || !cells.is_empty();
        let count = activity_count(&tools, &cells);
        let is_failed =
            |map: &Map<String, Value>| map.get("status").and_then(Value::as_str) == Some("error");
        let headers: Vec<Value> = tools
            .into_iter()
            .filter_map(|tool| match tool {
                Value::Object(map) => Some(map),
                _ => None,
            })
            .enumerate()
            .filter(|(index, map)| *index == 0 || is_failed(map))
            .map(|(_, mut map)| Value::Object(take_kept(&mut map, &TOOL_KEYS)))
            .collect();
        let mut behind: u64 = 0;
        let mut first_ok: Option<usize> = None;
        let mut cell_headers: Vec<Value> = Vec::new();
        for cell in cells {
            let Value::Object(mut map) = cell else {
                continue;
            };
            let detail_count = map
                .get("lines")
                .and_then(Value::as_array)
                .map_or(0, Vec::len) as u64;
            if is_failed(&map) {
                let mut header = take_kept(&mut map, &CELL_KEYS);
                header.insert("detail_count".to_string(), json!(detail_count));
                cell_headers.push(Value::Object(header));
            } else {
                behind += detail_count.max(1);
                if first_ok.is_none() {
                    let mut header = take_kept(&mut map, &CELL_KEYS);
                    header.insert("detail_count".to_string(), json!(0));
                    first_ok = Some(cell_headers.len());
                    cell_headers.push(Value::Object(header));
                }
            }
        }
        if let Some(index) = first_ok
            && let Some(Value::Object(header)) = cell_headers.get_mut(index)
        {
            header.insert("detail_count".to_string(), json!(behind));
        }
        row["tool_details_available"] = json!(has_details);
        row["activity_count"] = json!(count);
        row["tools"] = Value::Array(headers);
        row["display_cells"] = Value::Array(cell_headers);
    }
}

/// Fills in the other agents the rows on a page name: who wrote a user's row and whom an
/// answer is to, by the name and the session the roster has for that agent's id when the page
/// is read (`shown_as`), as the Python Host reads them (`provenance_fields`, with its roster
/// joined in). An agent that was removed is named as it was last. An id the roster never had
/// is an agent of another Host, which the Python Host does not take as a sender at all: its
/// row keeps the name it gave when its message was taken. These change without the row's
/// revision moving: whoever follows a conversation learns of a rename or a removal from the
/// roster's events, not from the row.
pub fn roster_names(response: &mut Value, shown_as: &dyn Fn(&str) -> Option<(String, String)>) {
    let Some(rows) = response["turns"].as_array_mut() else {
        return;
    };
    for row in rows {
        for (id, name, session) in [
            ("sender_agent_id", "sender_name", "sender_session"),
            ("reply_to_agent_id", "reply_to_name", "reply_to_session"),
        ] {
            let Some(agent_id) = row[id].as_str().filter(|id| !id.is_empty()) else {
                continue;
            };
            if let Some((named, at)) = shown_as(agent_id) {
                row[name] = json!(named);
                row[session] = json!(at);
            }
        }
    }
}

/// The answer to `GET /log` for a name the Host has no agent under.
pub fn no_conversation(cwd: &str) -> Value {
    json!({
        "conversation_id": "",
        "turns": [],
        "latest_revision": 0,
        "has_more": false,
        "missing": true,
        "latest_ts": "",
        "cwd": cwd,
        "includes_automated": true,
        // The chat list's line of a chat that has said nothing (feature `chat_preview_parts`).
        "last_message": "",
        "last_message_preview": null,
    })
}

/// What a row says in a list of chats: one line, as a screen shows it, no longer than 80
/// characters, and what the user wrote marked as theirs. The spoken part is not the written
/// body (an app shows it as a separate spoken block, or leaves it out): a list's preview is the
/// written part, the text outside the `<speak>` blocks, and the spoken words only where nothing
/// is written. A push keeps the spoken form ([`notification_preview`]).
pub(crate) fn preview(version: &Versioned) -> String {
    preview_part(version).map_or_else(String::new, |(part, theirs)| {
        let line = part.english();
        let line = if theirs { format!("You: {line}") } else { line };
        list_line::cut(&line, LIST_LINE_MAX)
    })
}

/// What a row says in a list of chats, as a kind and its values an app words in the user's
/// language (`last_message_preview`, feature `chat_preview_parts`): with `own` where the user
/// wrote it, `null` where the row has nothing to show. [`preview`] is its English line.
#[cfg(test)]
pub(crate) fn preview_parts(version: &Versioned) -> Value {
    preview_part(version).map_or(Value::Null, |(part, theirs)| {
        let mut parts = part.cut(LIST_LINE_MAX).json();
        parts["own"] = json!(theirs);
        parts
    })
}

/// Typed activity object matching [`activity`] + [`mark_stall`] for direct serialization
/// without building intermediate `serde_json::Value` `IndexMap` trees.
#[derive(Debug, Serialize)]
pub(crate) struct WireActivity {
    #[serde(rename = "type")]
    pub kind_tag: &'static str,
    pub agent_id: String,
    pub session: String,
    pub persona: String,
    pub kind: String,
    pub phase: &'static str,
    pub action: String,
    pub state: &'static str,
    pub status: &'static str,
    pub summary: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub tool: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub file_path: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub call_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub started_at_ms: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub turn_started_ms: Option<i64>,
    pub ts: i64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub waits_for: Option<&'static str>,
    #[serde(flatten)]
    pub provenance: Map<String, Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub stalled_since: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub stalled_action: Option<&'static str>,
}

/// Typed tool info inside `live_activity`.
#[derive(Debug, Serialize)]
pub(crate) struct WireLiveTool {
    pub name: String,
    pub call_id: String,
    pub label: String,
    pub category: &'static str,
    pub item_id: String,
    pub started_at_ms: i64,
}

/// Typed `live_activity` object matching `wire::summary` + `mark_stall`.
#[derive(Debug, Serialize)]
pub(crate) struct WireLiveActivity {
    pub state: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub headline: Option<String>,
    pub since_ms: i64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub turn_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub turn_started_ms: Option<i64>,
    pub running_tools: usize,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tool: Option<WireLiveTool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub item_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub waits_for: Option<&'static str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub stalled_since: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub stalled_action: Option<&'static str>,
}

#[derive(Debug, Serialize)]
pub(crate) struct WireInteractionCapabilities {
    pub can_chat: bool,
    pub can_inspect: bool,
    pub can_restart: bool,
    pub can_voice_target: bool,
}

#[derive(Debug, Serialize)]
pub(crate) struct WireBackgroundJobs {
    pub count: usize,
    pub sub_agents: usize,
}

#[derive(Debug, Serialize)]
pub(crate) struct WireWorkingWith {
    pub agent_id: String,
    pub name: String,
}

/// Full typed agent snapshot row serialized directly to JSON bytes without constructing
/// per-row `serde_json::Value` `IndexMap` DOM trees.
#[derive(Debug, Serialize)]
pub(crate) struct WireAgentRow {
    pub agent_id: String,
    pub session: String,
    pub persona: String,
    pub backend: &'static str,
    pub cwd: String,
    pub model: String,
    pub effort: String,
    pub voice_id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub avatar_symbol: Option<String>,
    pub avatar_url: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub avatar_generation_status: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub model_avatar_url: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub mcp_servers: Option<Vec<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub heartbeat_enabled: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub muted: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub snoozed_until: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub quiet: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub archived_at: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub archived_by: Option<crate::fleet::ArchivedBy>,
    pub created_at: i64,
    pub role: String,
    pub is_janitor: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub parent_agent_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub helper_state: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub child_count: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub running_children: Option<usize>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub team_ids: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub schedules: Option<&'static [(); 0]>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub goal: Option<Value>,
    pub call_mode: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub interaction_capabilities: Option<WireInteractionCapabilities>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub backend_session_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub conversation_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub head_revision: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_message_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_message: Option<String>,
    #[serde(skip_serializing_if = "Value::is_null")]
    pub last_message_preview: Value,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_completed_message: Option<String>,
    pub alive: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub busy: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub focused: Option<bool>,
    pub latest_state: String,
    pub latest_state_ts: i64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub turn_started_at: Option<i64>,
    pub last_activity: i64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_turn_end: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub status_text: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub activity: Option<WireActivity>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub live_activity: Option<Option<WireLiveActivity>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub compacting: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub context_tokens: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub context_window: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_compaction: Option<Option<clarp_kernel::compaction::LastCompaction>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub queued_turn_count: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub queued_turn_revision: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub queue_paused: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub backend_quota: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub account_quota: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub background_jobs: Option<WireBackgroundJobs>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub codex_home: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub codex_provider: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub agy_home: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub agy_provider: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cloud_speech: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub readers: Option<Vec<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub helper_chat: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub stalled_since: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub stalled_action: Option<&'static str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub moved: Option<Option<clarp_kernel::agent_moves::Mark>>,
    pub coordination_visibility: clarp_kernel::hidden_coordination::Visibility,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub coordination_override: Option<clarp_kernel::hidden_coordination::Visibility>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub conversation_fork: Option<bool>,
    pub chat_view: clarp_kernel::chat_view::View,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub working_audience: Option<&'static str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub working_with: Option<WireWorkingWith>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub availability: Option<crate::availability::Availability>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub transit: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub live_call_available: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub voice_profile: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pending_decision_ids: Option<Vec<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pending_decision_count: Option<usize>,
}

pub(crate) fn veil_activity_typed(activity: &mut WireActivity, headline: &str) {
    if !headline.is_empty() {
        activity.tool.clear();
        if activity.phase != "account_recovery" {
            activity.action = "working".to_owned();
            activity.summary = headline.to_owned();
        }
        activity.file_path.clear();
        activity.call_id = None;
    }
}

pub(crate) fn veil_live_typed(live: &mut Option<WireLiveActivity>, headline: &str) {
    if !headline.is_empty()
        && let Some(row) = live.as_mut()
    {
        row.headline = Some(headline.to_owned());
        row.tool = None;
    }
}

pub(crate) fn activity_typed(
    record: &AgentRecord,
    status: &Status,
    stalled_since: Option<i64>,
) -> WireActivity {
    let kind = state_kind(status);
    let running = status.live.as_ref();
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
    let waits = waiting
        .as_ref()
        .and(running)
        .and_then(|live| waits_for(live, &record.backend));
    let marked = match (&status.note, status.last.as_ref()) {
        (Some(note), _) => Some(control::marked(control::REPAIRED, &note.by, &note.released)),
        (None, Some(last)) if running.is_none() => last
            .outcome
            .stopped_by()
            .map(|by| control::marked(control::STOPPED, &by, "")),
        _ => None,
    };
    let mut provenance = marked.as_ref().map(control::provenance).unwrap_or_default();
    if provenance.contains_key("stop_actor") {
        provenance.insert("stop_text".into(), json!(control::STOP_TEXT));
    }
    WireActivity {
        kind_tag: "agent-activity",
        agent_id: record.agent_id.clone(),
        session: record.session.clone(),
        persona: record.persona.clone(),
        kind: state_name(&kind),
        phase,
        action: action.to_owned(),
        state,
        status: outcome,
        summary: summary.to_owned(),
        tool: followed.map_or(tool, |tool| tool.name.as_str()).to_owned(),
        file_path: followed
            .map_or("", |tool| tool.file_path.as_str())
            .to_owned(),
        call_id: followed.map(|tool| tool.id.clone()),
        started_at_ms: followed.map(|tool| tool.started_at_ms),
        turn_started_ms: running.map(|live| live.started_at_ms),
        ts: state_stamp(record, status),
        error: explained,
        waits_for: waits,
        provenance,
        stalled_since,
        stalled_action: stalled_since.map(|_| "stop"),
    }
}

pub(crate) fn live_activity_typed(
    record: &AgentRecord,
    status: &Status,
    backend: &str,
    ended: Option<&TurnEnd>,
    stalled_since: Option<i64>,
) -> Option<WireLiveActivity> {
    let kind = state_kind(status);
    let live = status.live.as_ref();
    let last = status.last.as_ref();
    if live.is_none() && last.is_none() {
        return None;
    }
    let ended = ended.filter(|end| last.is_some_and(|last| last.id.0 == end.turn));
    let completed = last.filter(|last| last.outcome == Outcome::Completed);
    let turn_id = match live {
        Some(live) => live.trace_id.clone(),
        None => ended.and_then(|end| end.trace_id.clone()),
    };
    let tools: &[LiveTool] = live.map_or(&[], |live| live.tools.as_slice());
    let line = |name: &str, category: &str, label: &str| {
        Some(clarp_kernel::tools::headline(name, category, label))
    };
    let waiting = live.and_then(|live| waiting_for(live, backend));
    let (state, headline) = match (live.map(|live| &live.activity), tools.last(), completed) {
        (Some(_), ..) if waiting.is_some() => ("limited", waiting),
        (Some(Activity::Retrying(retry)), ..) => ("thinking", Some(retry.headline())),
        (Some(_), Some(tool), _) => ("tool", line(&tool.name, tool.category, &tool.label)),
        (Some(Activity::Tool { name }), None, _) => {
            let described = clarp_kernel::tools::describe(name, &Value::Null);
            ("tool", line(name, described.category, &described.label))
        }
        (Some(Activity::Thinking), ..) => ("thinking", Some("Thinking".to_string())),
        (Some(Activity::Responding), ..) => ("responding", Some("Responding".to_string())),
        (Some(Activity::Compacting), ..) => ("compacting", Some("Compacting".to_string())),
        (Some(Activity::Waiting), ..) => ("waiting", None),
        (None, _, Some(_)) => ("idle", None),
        (None, _, None) => match last.map(|last| &last.outcome) {
            Some(Outcome::Failed { reason, kind }) => (
                "interrupted",
                Some(failure(reason, kind, &record.model).1.message),
            ),
            _ => ("interrupted", Some("Interrupted".to_string())),
        },
    };
    let tool = tools.last().map(|tool| WireLiveTool {
        name: tool.name.clone(),
        call_id: tool.id.clone(),
        label: tool.label.clone(),
        category: tool.category,
        item_id: tool.id.clone(),
        started_at_ms: tool.started_at_ms,
    });
    let running_tools = match tools.len() {
        0 => usize::from(kind == AgentStateKind::Tool),
        running => running,
    };
    let waits = live
        .filter(|_| state == "limited")
        .and_then(|live| waits_for(live, backend));
    Some(WireLiveActivity {
        state,
        headline,
        since_ms: tools
            .last()
            .map_or_else(|| activity_since(record, status), |tool| tool.started_at_ms),
        turn_id,
        turn_started_ms: live.map(|live| live.started_at_ms),
        running_tools,
        tool,
        item_id: tools.last().map(|tool| tool.id.clone()),
        waits_for: waits,
        stalled_since,
        stalled_action: stalled_since.map(|_| "stop"),
    })
}

pub(crate) fn preview_and_parts(newest: Option<&Versioned>) -> (String, Value) {
    match newest.and_then(preview_part) {
        Some((part, theirs)) => {
            let line = part.english();
            let line = if theirs { format!("You: {line}") } else { line };
            let message = list_line::cut(&line, LIST_LINE_MAX);
            let mut parts = part.cut(LIST_LINE_MAX).json();
            parts["own"] = json!(theirs);
            (message, parts)
        }
        None => (String::new(), Value::Null),
    }
}

/// What a row holds for the chat list, and whether the user wrote it. A resolved decision is
/// its question and how it ended, not the user's words; a tool, what it did.
fn preview_part(version: &Versioned) -> Option<(Part, bool)> {
    let (theirs, text) = match &version.entry {
        Entry::Message(message) => (true, message.text.as_str()),
        Entry::Reply(reply) => (false, reply.text.as_str()),
        Entry::Notice(notice) => (false, notice.text.as_str()),
        Entry::Note(note) => (false, note.text.as_str()),
        Entry::Tool(call) => {
            let described = tools::describe(&call.name, &call.input);
            return Some((
                Part::tool(described.category, &call.name, &described.label),
                false,
            ));
        }
        Entry::Imported(imported) => (
            imported.row["role"] == "user",
            imported.row["text"].as_str().unwrap_or(""),
        ),
        Entry::TurnEnd(_) | Entry::Commentary(_) => (false, ""),
    };
    let written = list_line::read(&markup::clean_for_display(
        &markup::written_part(text),
        false,
    ));
    let part = written.or_else(|| list_line::read(&markup::clean_for_display(text, false)))?;
    let theirs = theirs && !matches!(part, Part::Decision { .. });
    Some((part, theirs))
}

/// The longest line the chat list is sent of a message.
const LIST_LINE_MAX: usize = 80;

/// An agent's row in the snapshot, with every field of a row. `ended` is how the last turn
/// ended, when it is known.
pub fn summary(
    record: &AgentRecord,
    status: &Status,
    backend: &str,
    newest: Option<&Versioned>,
    ended: Option<&TurnEnd>,
    focused: bool,
) -> Value {
    let kind = state_kind(status);
    let live = status.live.as_ref();
    let last = status.last.as_ref();
    let ended = ended.filter(|end| last.is_some_and(|last| last.id.0 == end.turn));
    let since = state_since(record, status);
    let (last_message, last_message_preview) = match newest.and_then(preview_part) {
        Some((part, theirs)) => {
            let line = part.english();
            let line = if theirs { format!("You: {line}") } else { line };
            let message = list_line::cut(&line, LIST_LINE_MAX);
            let mut parts = part.cut(LIST_LINE_MAX).json();
            parts["own"] = json!(theirs);
            (message, parts)
        }
        None => (String::new(), Value::Null),
    };
    let (latest_state, status_text) = own_state(status);
    let completed = last.filter(|last| last.outcome == Outcome::Completed);
    // The turn an app may show as the agent's current or latest one, by its trace.
    let turn_id = match live {
        Some(live) => live.trace_id.clone(),
        None => ended.and_then(|end| end.trace_id.clone()),
    };
    // An agent that never ran has nothing to show there at all.
    let live_activity = if live.is_none() && last.is_none() {
        Value::Null
    } else {
        // What the agent is doing, and the words the apps show for it. A tool that runs
        // comes first, and the line says what it runs or reads. Writing its answer is a
        // state of its own here, though the agent's row calls it thinking.
        let tools: &[LiveTool] = live.map_or(&[], |live| live.tools.as_slice());
        let line = |name: &str, category: &str, label: &str| {
            Some(clarp_kernel::tools::headline(name, category, label))
        };
        let waiting = live.and_then(|live| waiting_for(live, backend));
        let (state, headline) = match (live.map(|live| &live.activity), tools.last(), completed) {
            // A turn that waits for an account: limited, and what it waits for.
            (Some(_), ..) if waiting.is_some() => ("limited", waiting),
            // The provider would not answer and the tool asks it again: thinking, to the
            // apps, in words that say why it takes so long.
            (Some(Activity::Retrying(retry)), ..) => ("thinking", Some(retry.headline())),
            (Some(_), Some(tool), _) => ("tool", line(&tool.name, tool.category, &tool.label)),
            // A tool this Host was told of by its name alone.
            (Some(Activity::Tool { name }), None, _) => {
                let described = clarp_kernel::tools::describe(name, &Value::Null);
                ("tool", line(name, described.category, &described.label))
            }
            (Some(Activity::Thinking), ..) => ("thinking", Some("Thinking".to_string())),
            (Some(Activity::Responding), ..) => ("responding", Some("Responding".to_string())),
            (Some(Activity::Compacting), ..) => ("compacting", Some("Compacting".to_string())),
            (Some(Activity::Waiting), ..) => ("waiting", None),
            (None, _, Some(_)) => ("idle", None),
            (None, _, None) => match last.map(|last| &last.outcome) {
                // A turn that failed: the sentence for its kind of failure.
                Some(Outcome::Failed { reason, kind }) => (
                    "interrupted",
                    Some(failure(reason, kind, &record.model).1.message),
                ),
                _ => ("interrupted", Some("Interrupted".to_string())),
            },
        };
        // The tool that started last stands for all that run.
        let tool = tools.last().map(|tool| {
            json!({
                "name": tool.name,
                "call_id": tool.id,
                "label": tool.label,
                "category": tool.category,
                "item_id": tool.id,
                "started_at_ms": tool.started_at_ms,
            })
        });
        let running_tools = match tools.len() {
            0 => usize::from(kind == AgentStateKind::Tool),
            running => running,
        };
        let mut shown = json!({
            "state": state,
            "headline": headline,
            "since_ms": tools
                .last()
                .map_or_else(|| activity_since(record, status), |tool| tool.started_at_ms),
            "turn_id": turn_id,
            "turn_started_ms": live.map(|live| live.started_at_ms),
            "running_tools": running_tools,
            "tool": tool,
            "item_id": tools.last().map(|tool| &tool.id),
        });
        // What a limited turn waits for, as a word an app keys on (`waits_for`).
        if let Some(kind) = live
            .filter(|_| state == "limited")
            .and_then(|live| waits_for(live, backend))
        {
            shown["waits_for"] = json!(kind);
        }
        shown
    };
    // The start of the turn that runs: what an app counts the running turn from. At rest
    // there is no such turn, however the last one ended.
    let turn_started_at = live.map_or(0, |live| live.started_at_ms);
    let mut row = json!({
        "agent_id": record.agent_id,
        "session": record.session,
        "persona": record.persona,
        "backend": backend,
        "cwd": record.cwd,
        // The model the agent is set to. An agent that is set to none shows the model that
        // answered last. A turn that was cut off may or may not have said its model before
        // it went: what an app shows must not depend on that.
        "model": if record.model.is_empty() {
            status.answered_by.clone().unwrap_or_default()
        } else {
            record.model.clone()
        },
        "effort": record.effort,
        "voice_id": record.voice_id,
        "avatar_symbol": "",
        "avatar_url": "",
        "avatar_generation_status": null,
        "model_avatar_url": "",
        "mcp_servers": record.mcp_servers.as_deref().unwrap_or_default(),
        "heartbeat_enabled": record.heartbeat_enabled,
        "muted": record.muted,
        // A quiet agent (a janitor) is never unread and never counted among the agents at work.
        "quiet": record.is_quiet(),
        "archived_at": record.archived_at_ms,
        "archived_by": record.archived_by,
        "created_at": record.created_at_ms,
        "role": record.role(),
        "is_janitor": record.is_janitor,
        "parent_agent_id": record.parent_agent_id,
        "helper_state": clarp_kernel::helpers::shown_state(record.helper_state.as_deref(), live.is_some()),
        // What the agent made: counted over the whole fleet, by whoever builds the list.
        "child_count": 0,
        "running_children": 0,
        "team_ids": [],
        "schedules": [],
        "goal": null,
        "call_mode": "classic",
        // A janitor is looked at, not spoken to.
        "interaction_capabilities": {
            "can_chat": !record.is_janitor,
            "can_inspect": true,
            "can_restart": !record.is_janitor,
            "can_voice_target": !record.is_janitor,
        },

        "backend_session_id": session_name(record, status),
        "conversation_id": conversation_id(record, status),
        "head_revision": status.head_revision,
        "last_message_id": newest.map(|row| row.entry.id()).unwrap_or_default(),
        "last_message": last_message,
        "last_message_preview": last_message_preview,
        "last_completed_message": last_message,

        "alive": true,
        "busy": live.is_some(),
        "focused": focused,
        "latest_state": latest_state,
        "latest_state_ts": state_stamp(record, status),
        "turn_started_at": turn_started_at,
        "last_activity": since,
        // When a turn last ran to its end: a turn that failed or was stopped since does not
        // take that away.
        "last_turn_end": status.completed_at_ms.unwrap_or(0),
        "status_text": status_text,
        "activity": activity(record, status),
        "live_activity": live_activity,
        "compacting": kind == AgentStateKind::Compacting,
        "context_tokens": status.context_tokens,
        "context_window": clarp_backend::context_window_for_model(
            &record.backend,
            if record.model.is_empty() {
                status.answered_by.as_deref().unwrap_or("")
            } else {
                record.model.as_str()
            },
        ),
        // What the user's last compaction did, from numbers: null until the first
        // (compaction_outcome).
        "last_compaction": status.last_compaction,
        "queued_turn_count": status.queue_depth,
        "queued_turn_revision": status.queue_revision,
        "queue_paused": status.paused,
        "backend_quota": null,
        "background_jobs": { "count": 0, "sub_agents": 0 },
    });
    own_provider_fields(&mut row, record);
    // A chat that is or was a helper's says so, only there: a helper's own chat, and one whose
    // agent is a helper no more. An app can tell a helper's chat by this field alone, and an
    // agent that moves to another Host takes it with it, so the turns other agents gave it stay
    // its conversation there (issue 777).
    if record.is_helper_chat() {
        row["helper_chat"] = json!(true);
    }
    row
}

/// An agent's own state on its row, before the work it left running is counted
/// (`edge::busy_with`): its `latest_state` and its `status_text`.
pub(crate) fn own_state(status: &Status) -> (String, Option<&String>) {
    let said = (!status.label.is_empty()).then_some(&status.label);
    (state_name(&state_kind(status)), said)
}

/// What an agent's row says of a provider of its own and of cloud speech: only where it has
/// either, so that the row of every other agent is the Python Host's, field for field.
pub(crate) fn own_provider_fields(row: &mut Value, record: &AgentRecord) {
    let bound = record.bound();
    if record.codex_bound() {
        row["codex_home"] = json!(record.codex_home);
        row["codex_provider"] = json!(record.codex_provider);
    }
    if record.agy_bound() {
        row["agy_home"] = json!(record.agy_home);
        row["agy_provider"] = json!(record.agy_provider);
    }
    if bound || record.cloud_speech.is_some() {
        row["cloud_speech"] = json!(record.speaks_to_cloud());
    }
    // The agents (by id) its owner lets read it while it is bound (`bound_privacy`).
    if bound || !record.readers.is_empty() {
        row["readers"] = json!(record.readers);
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use clarp_kernel::conversation::{Imported, Message, Reply, ToolCall};
    use clarp_kernel::turn::{Origin, TurnId};
    use clarp_protocol::events::{Envelope, Event};
    use clarp_protocol::log::LogResponse;
    use clarp_protocol::snapshot::AgentSummary;

    use super::*;

    /// A goal's wake waits in the queue as a quiet check-in, and keeps the item's own kind.
    #[test]
    fn a_goals_wake_waits_in_the_queue_as_a_check_in() {
        let waiting = |message_id: &str, text: &str| Waiting {
            turn: TurnId(1),
            message_id: message_id.into(),
            client_id: message_id.into(),
            told_id: String::new(),
            text: text.into(),
            speak: false,
            accepted_at_ms: 1,
            admission: clarp_kernel::turn::Admission::Later,
            status: clarp_actor::QueueItemStatus::Queued,
            origin: Origin::Trigger {
                name: "automation".into(),
            },
            sender_agent_id: None,
            read_together: false,
        };
        let directory = Directory::default();
        let wake = queue_item(
            &waiting(
                "u-task-goal-0123",
                "Continue your durable outcome commitment.",
            ),
            &directory,
        );
        assert_eq!(
            (&wake["text"], &wake["kind"]),
            (&json!("Goal check-in"), &json!("later"))
        );
        let note = queue_item(&waiting("u-9", "[Clarp decision resolved]"), &directory);
        assert_eq!(
            (&note["text"], &note["kind"]),
            (&json!("[Clarp decision resolved]"), &json!("later"))
        );
        let mut watched = waiting("u-8", "poll the queue");
        watched.origin = Origin::Trigger {
            name: "watcher".into(),
        };
        assert_eq!(
            queue_item(&watched, &directory)["text"],
            "poll the queue",
            "only a goal's wake waits under another name"
        );
    }

    #[test]
    fn queue_provenance_uses_the_pythons_item_and_event_shapes() {
        let fixture: Value =
            serde_json::from_str(include_str!("../tests/fixtures/queue-provenance.json")).unwrap();
        let waiting = |origin: &str, sender_agent_id| Waiting {
            turn: TurnId(1),
            message_id: "u-m2".into(),
            client_id: "m2".into(),
            told_id: "m2".into(),
            text: "old".into(),
            speak: false,
            accepted_at_ms: 1,
            admission: clarp_kernel::turn::Admission::Later,
            status: clarp_actor::QueueItemStatus::Queued,
            origin: Origin::Trigger {
                name: origin.into(),
            },
            sender_agent_id,
            read_together: false,
        };
        for row in fixture["rows"].as_array().unwrap() {
            let origin = row["origin"].as_str().unwrap_or_default();
            let item = waiting(origin, row["sender_agent_id"].as_str().map(str::to_owned));
            let actual = Value::Object(
                queue_provenance(
                    &item.origin,
                    item.sender_agent_id.as_deref(),
                    row["name"].as_str(),
                )
                .into_iter()
                .collect(),
            );
            assert_eq!(actual, row["provenance"], "{row}");
        }
        let record = AgentRecord {
            agent_id: "a".into(),
            session: "s".into(),
            ..record()
        };
        let status = Status {
            queue_depth: 1,
            listed_queue_depth: 1,
            paused: true,
            queue_revision: 7,
            ..status(None, None)
        };
        let edited = waiting("agent", Some("mike".into()));
        let deleted = Waiting {
            told_id: "m1".into(),
            ..waiting("user", None)
        };
        for (name, update) in [
            ("mailbox", QueueUpdate::Mailbox),
            (
                "edited",
                QueueUpdate::Edited {
                    item: &edited,
                    text: "changed",
                    sender_name: Some("Mike"),
                },
            ),
            (
                "deleted",
                QueueUpdate::Deleted {
                    item: &deleted,
                    sender_name: None,
                },
            ),
        ] {
            let event = queue_updated(&record, &status, update);
            assert_eq!(event, fixture["events"][name]);
        }
        // Both explicit null and a missing field survive the typed event contract.
        for name in ["mailbox", "edited", "deleted", "retired"] {
            let event = &fixture["events"][name];
            let typed: Envelope = serde_json::from_value(event.clone()).unwrap();
            assert_eq!(serde_json::to_value(typed).unwrap(), *event);
        }
    }

    #[test]
    fn a_time_is_read_back_as_it_was_written() {
        for ms in [
            0,
            1_756_791_660_123,
            951_782_400_000,
            1_794_700_800_000,
            -1,
            4_102_444_799_999,
        ] {
            assert_eq!(from_iso(&iso(ms)), Some(ms), "{}", iso(ms));
        }
        assert_eq!(
            from_iso("2026-11-15T04:27:09.698Z"),
            Some(1_794_716_829_698)
        );
        assert_eq!(from_iso("2026-11-15 04:27:09"), Some(1_794_716_829_000));
        assert_eq!(from_iso("2026-11-15T04:27Z"), Some(1_794_716_820_000));
        assert_eq!(from_iso(""), None);
        assert_eq!(from_iso("yesterday"), None);
        assert_eq!(from_iso("2026-13-01T00:00:00Z"), None);
    }

    #[test]
    fn a_row_from_another_host_is_served_as_it_came() {
        let came = json!({"id": "live-abc", "role": "assistant", "text": "from before", "revision": 812,
                          "tools": [{"name": "Bash"}], "phase": "final"});
        let served = row(&version(
            Entry::Imported(clarp_kernel::conversation::Imported {
                id: "live-abc".to_string(),
                row: came.clone(),
            }),
            5 << 20,
            None,
        ));
        assert_eq!(
            served["revision"],
            5 << 20,
            "only the revision is this Host's"
        );
        let mut same = served.clone();
        same["revision"] = json!(812);
        assert_eq!(same, came);
    }

    #[test]
    fn a_time_is_written_as_the_contract_writes_it() {
        assert_eq!(iso(0), "1970-01-01T00:00:00.000Z");
        assert_eq!(iso(1_756_791_660_123), "2025-09-02T05:41:00.123Z");
        assert_eq!(iso(951_782_400_000), "2000-02-29T00:00:00.000Z");
        assert_eq!(iso(1_794_700_800_000), "2026-11-15T00:00:00.000Z");
        assert_eq!(iso(-1), "1969-12-31T23:59:59.999Z");
    }

    /// The time of an agent's activity is its turn's last move, not the start of the turn: a
    /// turn that ran a tool every few seconds was read as quiet since it began. The chat's own
    /// clock, what orders the list of chats, stays where it was.
    #[test]
    fn an_activity_is_as_new_as_the_turns_last_move() {
        let mut moved = status(Some(Activity::Thinking), None);
        if let Some(live) = moved.live.as_mut() {
            live.moved_at_ms = 9_000;
        }
        assert_eq!(activity(&record(), &moved)["ts"], 9_000);
        let row = summary(&record(), &moved, "agy", None, None, false);
        assert_eq!(row["live_activity"]["since_ms"], 9_000);
        assert_eq!(row["live_activity"]["turn_started_ms"], 5_000);
        assert_eq!(row["last_activity"], 5_000);
        // One stamp for the state and its activity: an app that keeps the newest of the two
        // and drops what is older drops neither.
        assert_eq!(state(&record(), &moved, "claude", None)["ts"], 9_000);
        assert_eq!(row["latest_state_ts"], 9_000);
        // A tool that started after the last move, with no move of its own: both are as new
        // as the tool.
        if let Some(live) = moved.live.as_mut() {
            live.tools = vec![LiveTool {
                id: "c-2".to_string(),
                name: "Bash".to_string(),
                category: "exec",
                label: "npm test".to_string(),
                action: "running command".to_string(),
                summary: "Run the tests".to_string(),
                file_path: String::new(),
                started_at_ms: 12_000,
            }];
        }
        assert_eq!(activity(&record(), &moved)["ts"], 12_000);
        assert_eq!(state(&record(), &moved, "claude", None)["ts"], 12_000);
    }

    fn status(live: Option<Activity>, last: Option<Outcome>) -> Status {
        Status {
            moved: None,
            live: live.map(|activity| LiveStatus {
                turn: TurnId(2),
                message_id: "u-m2".to_string(),
                client_id: "m2".to_string(),
                trace_id: Some("trace-2".to_string()),
                origin: Origin::User,
                from_queue: false,
                starting: false,
                activity,
                started_at_ms: 5_000,
                moved_at_ms: 5_000,
                tool_count: 1,
                tools: Vec::new(),
                stopping: false,
                parked: None,
                handoff_retry: None,
                held_for_an_account: false,
                waits_for_its_model: None,
                failed_attempts: 0,
                waits_for_the_network: false,
                network_retry_at_ms: None,
            }),
            last: last.map(|outcome| Settled {
                id: TurnId(1),
                message_seq: 1,
                origin: Origin::User,
                outcome,
                accepted_at_ms: 1_000,
                started_at_ms: Some(1_100),
                ended_at_ms: 4_000,
                tool_count: 0,
                attempts: 1,
                account_waits: 0,
                never_ran: false,
            }),
            interrupted_since_ms: None,
            waiting: vec![TurnId(3)],
            queue_depth: 1,
            listed_queue_depth: 1,
            paused: true,
            queue_revision: 7,
            stop_generation: 0,
            head_revision: 42,
            backend_session: Some("sess-1".to_string()),
            label: String::new(),
            label_at_ms: None,
            resting: None,
            context_tokens: None,
            last_compaction: None,
            completed_at_ms: None,
            answered_by: None,
            arrived: false,
            note: None,
        }
    }

    #[test]
    fn an_agents_state_is_named_as_the_apps_know_it() {
        let name = |live, last| state_name(&state_kind(&status(live, last)));
        let mut new = status(None, None);
        new.head_revision = 0;
        assert_eq!(state_name(&state_kind(&new)), "spawned");
        assert_eq!(
            name(None, None),
            "spawned",
            "it has a conversation and has run no turn: it began with a session its tool kept"
        );
        let mut came = status(None, None);
        came.arrived = true;
        assert_eq!(
            state_name(&state_kind(&came)),
            "idle",
            "it came from another Host, where it had worked, and has run no turn here yet"
        );
        assert_eq!(name(Some(Activity::Thinking), None), "thinking");
        assert_eq!(
            name(Some(Activity::Responding), Some(Outcome::Completed)),
            "thinking"
        );
        assert_eq!(
            name(
                Some(Activity::Tool {
                    name: "Bash".to_string()
                }),
                None
            ),
            "tool"
        );
        assert_eq!(name(Some(Activity::Compacting), None), "compacting");
        assert_eq!(name(None, Some(Outcome::Completed)), "done");
        assert_eq!(
            name(None, Some(Outcome::stopped(control::Control::by("user")))),
            "interrupted"
        );
        assert!(state_kind(&status(Some(Activity::Thinking), None)).is_busy());
        assert!(!state_kind(&status(None, Some(Outcome::Completed))).is_busy());
    }

    fn record() -> AgentRecord {
        AgentRecord {
            agent_id: "a1".to_string(),
            session: "maximus".to_string(),
            persona: "Maximus".to_string(),
            backend: "claude".to_string(),
            cwd: "/work".to_string(),
            model: String::new(),
            effort: String::new(),
            conversation_id: "conv-1".to_string(),
            created_at_ms: 1,
            ..AgentRecord::default()
        }
    }

    fn version(entry: Entry, revision: u64, turn: Option<TurnEnd>) -> Versioned {
        Versioned {
            turn_number: Some(1),
            turn,
            ..Versioned::of(entry, revision, 0)
        }
    }

    fn reply(id: &str, text: &str, tools: &[&ToolCall]) -> Entry {
        Entry::Reply(Reply {
            origin: Origin::User,
            id: id.to_string(),
            turn: 1,
            text: text.to_string(),
            trace_id: None,
            tools: tools.iter().map(|call| call.id.clone()).collect(),
            backend_session: None,
        })
    }

    fn page() -> Page {
        let end = TurnEnd {
            id: "t-1".to_string(),
            turn: 1,
            closes: "r-1".to_string(),
            status: "completed".to_string(),
            never_ran: None,
            replaced_by: None,
            started_at_ms: Some(10),
            ended_at_ms: 40,
            tool_count: 3,
            trace_id: None,
            model: None,
            tokens_in: None,
            tokens_out: None,
            context_tokens: None,
            cost_micros: None,
            provider_usage: Vec::new(),
            cost_so_far: None,
            total: None,
            limits: None,
            note_count: 0,
            reason: None,
            kind: None,
        };
        let listed = ToolCall {
            id: "toolu_1".to_string(),
            turn: 1,
            name: "Bash".to_string(),
            input: json!({"command": "ls", "description": "List the files"}),
            status: ToolStatus::Ok,
            output: Some("a.txt".to_string()),
            started_at_ms: 10,
            ended_at_ms: Some(20),
            reply: Some("r-0".to_string()),
            ..ToolCall::default()
        };
        let reading = ToolCall {
            id: "toolu_2".to_string(),
            turn: 1,
            name: "Read".to_string(),
            input: json!({"file_path": "/work/a.txt"}),
            started_at_ms: 22,
            reply: Some("r-quiet".to_string()),
            ..ToolCall::default()
        };
        // A call no message carries: a row by itself, as every call once was.
        let alone = ToolCall {
            id: "toolu_3".to_string(),
            turn: 1,
            name: "Bash".to_string(),
            input: json!({"command": "false"}),
            status: ToolStatus::Error,
            output: Some("Exit code 1".to_string()),
            started_at_ms: 24,
            ended_at_ms: Some(26),
            ..ToolCall::default()
        };
        Page {
            entries: vec![
                version(
                    Entry::Message(Message {
                        id: "u-1".to_string(),
                        text: "go".to_string(),
                        origin: Origin::User,
                        trace_id: Some("t-1".to_string()),
                        sender: None,
                        client: None,
                        ..Message::default()
                    }),
                    1 << 20,
                    None,
                ),
                // It said something and called a tool, and tool work came after it.
                Versioned {
                    tools: vec![listed.clone()],
                    commentary: true,
                    ..version(reply("r-0", "I will look.", &[&listed]), 4 << 20, None)
                },
                // It said nothing and calls a tool that still runs.
                Versioned {
                    tools: vec![reading.clone()],
                    ..version(reply("r-quiet", "", &[&reading]), 5 << 20, None)
                },
                version(Entry::Tool(alone), 6 << 20, None),
                Versioned {
                    session_rows: Some(3),
                    ..version(reply("r-1", "One file.", &[]), 7 << 20, Some(end))
                },
            ],
            latest_revision: 7 << 20,
            has_more: true,
            head_revision: 7 << 20,
            begins_after: 0,
            ..Page::default()
        }
    }

    #[test]
    fn a_call_of_codex_is_shown_as_its_cell_and_not_as_a_card() {
        let cell = json!({
            "id": "c-m1-item_0", "kind": "command", "title": "Running", "summary": "cargo test",
            "status": "running", "lines": [],
        });
        let call = |status, cell: Option<&Value>| ToolCall {
            id: "c-m1-item_0".to_string(),
            turn: 1,
            name: "shell".to_string(),
            input: json!({"command": "/usr/bin/bash -lc 'cargo test'"}),
            status,
            started_at_ms: 10,
            cell: cell.cloned(),
            ..ToolCall::default()
        };
        let shown = |call: ToolCall| row(&version(Entry::Tool(call), 3 << 20, None));
        let running = shown(call(ToolStatus::Running, Some(&cell)));
        assert_eq!(
            (&running["kind"], &running["tool_name"]),
            (&json!("tool"), &json!("shell"))
        );
        assert_eq!(running["tools"], json!([]), "never both: an app shows each");
        assert_eq!(running["display_cells"], json!([cell]));
        // Its turn was interrupted under it: it runs no longer, and says so.
        let cut = shown(call(ToolStatus::Interrupted, Some(&cell)));
        assert_eq!(
            cut["display_cells"],
            json!([{
                "id": "c-m1-item_0", "kind": "command", "title": "Ran", "summary": "cargo test",
                "status": "recorded",
                "lines": [{ "label": "", "text": "(interrupted)", "kind": "muted" }],
            }])
        );
        // A call of a tool whose reader has no cells is a card, as before.
        let card = shown(call(ToolStatus::Running, None));
        assert_eq!(card["display_cells"], json!([]));
        assert_eq!(card["tools"][0]["name"], "shell");
    }

    #[test]
    fn a_page_becomes_the_answer_to_log_with_every_field_of_a_row() {
        let answer = log_response(
            &record(),
            &status(None, Some(Outcome::Completed)),
            &page(),
            false,
            true,
        );
        assert_eq!(answer["conversation_id"], "conv-1");
        assert_eq!(answer["latest_revision"], 7 << 20);
        assert_eq!(
            (&answer["has_more"], &answer["missing"]),
            (&json!(true), &json!(false))
        );
        assert_eq!(
            answer["file"], "conv-1.jsonl",
            "Claude Code's own transcript of the session"
        );
        let turns = answer["turns"].as_array().unwrap();
        let said: Vec<(&str, &str, &str)> = turns
            .iter()
            .map(|turn| {
                (
                    turn["id"].as_str().unwrap(),
                    turn["role"].as_str().unwrap(),
                    turn["text"].as_str().unwrap(),
                )
            })
            .collect();
        assert_eq!(
            said,
            vec![
                ("u-1", "user", "go"),
                ("r-0", "assistant", "I will look."),
                ("r-quiet", "assistant", ""),
                ("toolu_3", "assistant", ""),
                ("r-1", "assistant", "One file.")
            ]
        );
        // Every row has the same fields, whatever it is: a decoder can count on them.
        let fields = |turn: &Value| {
            let mut keys: Vec<String> = turn.as_object().unwrap().keys().cloned().collect();
            keys.retain(|key| key != "turn" && key != "session_rows");
            keys
        };
        for turn in turns {
            assert_eq!(fields(&turns[0]), fields(turn), "{}", turn["id"]);
        }
        // 23 with `conversation_id` (Rust contract 153).
        assert_eq!(fields(&turns[0]).len(), 23);
        assert_eq!(turns[0]["view"], "conversation");
        assert_eq!(turns[1]["view"], "session");
        assert_eq!(turns[4]["view"], "conversation");
        assert_eq!(turns[4]["session_rows"], 3);
        assert_eq!(turns[0]["trace_id"], "t-1");
        // None of them is of a turn another agent began: each is the user's.
        assert!(turns.iter().all(|turn| turn["audience"] == "user"));
        assert_eq!(turns[0]["timestamp"], "1970-01-01T00:00:00.000Z");
        // A message of the agent is one row: what it said, and a card for each tool it calls.
        assert_eq!(
            turns[1]["tools"],
            json!([{"name": "Bash", "summary": "List the files", "action": "running command", "file_path": "",
                    "status": "ok", "id": "toolu_1", "command": "ls",
                    "description": "List the files", "result": "a.txt"}])
        );
        assert_eq!(
            (&turns[1]["kind"], &turns[1]["tool_name"]),
            (&Value::Null, &Value::Null)
        );
        // A tool that still runs is `recorded`, and nothing came back yet.
        let running = &turns[2]["tools"][0];
        assert_eq!(
            (&running["name"], &running["status"], &running["file_path"]),
            (&json!("Read"), &json!("recorded"), &json!("/work/a.txt"))
        );
        assert!(running.get("result").is_none());
        // A call that is a row by itself is shown by its card too.
        assert_eq!(
            (&turns[3]["kind"], &turns[3]["tool_name"]),
            (&json!("tool"), &json!("Bash"))
        );
        let failed = &turns[3]["tools"][0];
        assert_eq!(
            (&failed["status"], &failed["result"]),
            (&json!("error"), &json!("Exit code 1"))
        );
        // A use its turn was interrupted under says so, and shows nothing that came back.
        let cut = card(&ToolCall {
            id: "toolu_4".to_string(),
            name: "Bash".to_string(),
            input: json!({"command": "sleep 99"}),
            status: ToolStatus::Interrupted,
            ended_at_ms: Some(30),
            ..ToolCall::default()
        });
        assert_eq!(cut["status"], "interrupted");
        assert!(cut.get("result").is_none());
        // What was given to a tool whole and what it gave back whole stay on the Host.
        for turn in turns {
            for card in turn["tools"].as_array().unwrap() {
                assert!(card.get("input").is_none() && card.get("output").is_none());
            }
        }
        // What was said before tool work was said along the way; what is said after it is
        // the agent's final word; a row that says nothing has no phase.
        let phases: Vec<&Value> = turns.iter().map(|turn| &turn["phase"]).collect();
        assert_eq!(
            phases,
            [
                &Value::Null,
                &json!("commentary"),
                &Value::Null,
                &Value::Null,
                &json!("final")
            ]
        );
        // The row that closed the turn says how it ended.
        assert!(turns[..4].iter().all(|turn| turn.get("turn").is_none()));
        assert_eq!(
            turns[4]["turn"],
            json!({"turn_id": "1", "status": "completed", "started_at_ms": 10, "ended_at_ms": 40, "worked_ms": 30, "tool_count": 3}),
            "a turn without a trace is named by its number"
        );
        // And it is the contract's shape: it reads as the type the apps are generated from.
        let typed: LogResponse = serde_json::from_value(answer).unwrap();
        assert_eq!(typed.turns.len(), 5);

        let nothing = no_conversation("/home/me");
        assert_eq!(
            (&nothing["missing"], &nothing["conversation_id"]),
            (&json!(true), &json!(""))
        );
        assert!(nothing.get("file").is_none());
        assert_eq!(
            (&nothing["last_message"], &nothing["last_message_preview"]),
            (&json!(""), &Value::Null)
        );
    }

    #[test]
    fn a_conversation_has_no_name_until_it_has_a_message() {
        let mut fresh = status(None, None);
        fresh.backend_session = None;
        fresh.head_revision = 0;
        assert_eq!(conversation_id(&record(), &fresh), "");
        fresh.head_revision = 5;
        assert_eq!(
            conversation_id(&record(), &fresh),
            "conv-1",
            "the name the Host chose"
        );
        fresh.arrived = true;
        assert_eq!(
            state_kind(&fresh),
            AgentStateKind::Idle,
            "an agent that arrived with a conversation is not new"
        );
        assert_eq!(
            conversation_id(&record(), &status(None, None)),
            "conv-1",
            "and it stays that, whatever the tool calls its own session"
        );
    }

    fn ended() -> TurnEnd {
        TurnEnd {
            id: "t-1".to_string(),
            turn: 1,
            closes: "r-1".to_string(),
            status: "completed".to_string(),
            never_ran: None,
            replaced_by: None,
            started_at_ms: Some(1_100),
            ended_at_ms: 4_000,
            tool_count: 0,
            trace_id: Some("trace-1".to_string()),
            model: Some("fable".to_string()),
            tokens_in: Some(5),
            tokens_out: Some(7),
            context_tokens: None,
            cost_micros: None,
            provider_usage: Vec::new(),
            cost_so_far: None,
            total: None,
            limits: None,
            note_count: 0,
            reason: None,
            kind: None,
        }
    }

    /// Issue 729: the `turn` of an end that did not complete carries its `reason`, and reads
    /// as the contract's type; a completed one carries none.
    #[test]
    fn an_end_that_did_not_complete_carries_its_reason() {
        let mut done = ended();
        done.reason = Some("left over".to_string());
        assert!(turn_end(&done).get("reason").is_none());
        let mut stopped = ended();
        stopped.status = "interrupted".to_string();
        stopped.reason = Some("Stopped.".to_string());
        let shown = turn_end(&stopped);
        assert_eq!(shown["reason"], json!("Stopped."));
        let typed: clarp_protocol::log::TurnOutcome = serde_json::from_value(shown).unwrap();
        assert_eq!(typed.reason.as_deref(), Some("Stopped."));
        let mut older = ended();
        older.status = "failed".to_string();
        assert!(
            turn_end(&older).get("reason").is_none(),
            "an end written before"
        );
    }

    #[test]
    fn a_status_becomes_a_snapshot_row_with_every_field() {
        let busy = status(
            Some(Activity::Tool {
                name: "Bash".to_string(),
            }),
            Some(Outcome::Completed),
        );
        let newest = version(
            Entry::Message(Message {
                id: "u-9".to_string(),
                text: "newest".to_string(),
                origin: Origin::User,
                trace_id: None,
                sender: None,
                client: None,
                ..Message::default()
            }),
            42,
            None,
        );
        // The gauge and the model are what a turn last said, whichever turn that was.
        let busy = Status {
            context_tokens: Some(5),
            answered_by: Some("fable".to_string()),
            ..busy
        };
        let row = summary(
            &record(),
            &busy,
            "claude",
            Some(&newest),
            Some(&ended()),
            true,
        );
        assert_eq!(row["latest_state"], "tool");
        assert_eq!(
            (&row["busy"], &row["focused"]),
            (&json!(true), &json!(true))
        );
        assert_eq!(
            (
                &row["head_revision"],
                &row["queued_turn_count"],
                &row["queued_turn_revision"],
                &row["queue_paused"]
            ),
            (&json!(42), &json!(1), &json!(7), &json!(true))
        );
        assert_eq!(row["conversation_id"], "conv-1");
        assert_eq!(
            (&row["last_message"], &row["last_message_id"]),
            (&json!("You: newest"), &json!("u-9"))
        );
        assert_eq!(row["activity"]["tool"], "Bash");
        assert_eq!(row["turn_started_at"], 5_000);
        assert_eq!(row["live_activity"]["turn_id"], "trace-2");
        // What it is doing, in the apps' words, for as long as it does it.
        let doing = |activity: Activity| {
            let mut status = busy.clone();
            status.live.as_mut().unwrap().activity = activity;
            let row = summary(&record(), &status, "claude", Some(&newest), None, true);
            (
                row["live_activity"]["state"].clone(),
                row["live_activity"]["headline"].clone(),
                row["latest_state"].clone(),
            )
        };
        assert_eq!(
            doing(Activity::Thinking),
            (json!("thinking"), json!("Thinking"), json!("thinking"))
        );
        assert_eq!(
            doing(Activity::Responding),
            (json!("responding"), json!("Responding"), json!("thinking"))
        );
        assert_eq!(
            doing(Activity::Compacting),
            (
                json!("compacting"),
                json!("Compacting"),
                json!("compacting")
            )
        );
        // A provider that would not answer, asked again by the tool: thinking, to the apps,
        // in words that say why it takes so long.
        assert_eq!(
            doing(Activity::Retrying(clarp_kernel::turn::ProviderRetry {
                attempt: 2,
                of: 10,
                error: "overloaded".to_string(),
                status: Some(529),
            })),
            (
                json!("thinking"),
                json!("API overloaded, retrying 2/10"),
                json!("thinking")
            )
        );
        // A tool it was told of by name alone, and one it follows: the line says what it runs.
        assert_eq!(row["live_activity"]["headline"], "Running Bash");
        assert_eq!(row["live_activity"]["running_tools"], 1);
        let mut followed = busy.clone();
        followed.live.as_mut().unwrap().tools = vec![
            LiveTool {
                id: "c-1".to_string(),
                name: "Read".to_string(),
                category: "read",
                label: "src/main.rs".to_string(),
                action: "reading file".to_string(),
                summary: "src/main.rs".to_string(),
                file_path: "/work/src/main.rs".to_string(),
                started_at_ms: 6_000,
            },
            LiveTool {
                id: "c-2".to_string(),
                name: "Bash".to_string(),
                category: "exec",
                label: "npm test".to_string(),
                action: "running command".to_string(),
                summary: "Run the tests".to_string(),
                file_path: String::new(),
                started_at_ms: 7_000,
            },
        ];
        let with_tools = summary(&record(), &followed, "claude", Some(&newest), None, true);
        let doing = &with_tools["live_activity"];
        assert_eq!(
            (&doing["state"], &doing["headline"], &doing["running_tools"]),
            (&json!("tool"), &json!("Running npm test"), &json!(2))
        );
        assert_eq!(
            (
                &doing["since_ms"],
                &doing["item_id"],
                &doing["turn_started_ms"]
            ),
            (&json!(7_000), &json!("c-2"), &json!(5_000))
        );
        assert_eq!(
            doing["tool"],
            json!({
                "name": "Bash", "call_id": "c-2", "label": "npm test", "category": "exec",
                "item_id": "c-2", "started_at_ms": 7_000,
            })
        );
        // The event of the tool state sums the same call up in its own, older words.
        let event = &with_tools["activity"];
        assert_eq!(
            (&event["action"], &event["summary"], &event["tool"]),
            (
                &json!("running command"),
                &json!("Run the tests"),
                &json!("Bash")
            )
        );
        assert_eq!(
            (&event["call_id"], &event["started_at_ms"], &event["ts"]),
            (&json!("c-2"), &json!(7_000), &json!(7_000))
        );
        assert_eq!(
            (&row["activity"]["action"], &row["activity"]["summary"]),
            (&json!("running command"), &json!("Running shell command"))
        );
        assert_eq!(
            (&row["model"], &row["context_tokens"]),
            (&json!("fable"), &json!(5))
        );
        // Nothing compacted yet: the row says so (compaction_outcome).
        assert_eq!(row["last_compaction"], serde_json::Value::Null);
        // An active agent has no archiver (Rust contract 200, archive_by_anyone).
        assert_eq!(row.get("archived_by"), Some(&serde_json::Value::Null));
        assert_eq!(
            row.as_object().unwrap().len(),
            // The Python Host's 55 minus removed `dreaming_enabled`, plus Rust's `transit`,
            // `archived_by` and `last_message_preview` (contract 219, chat_preview_parts).
            57,
            "the fields of the snapshot row"
        );
        let mut legacy_row = row.clone();
        legacy_row["dreaming_enabled"] = json!(false);
        let typed_legacy: AgentSummary = serde_json::from_value(legacy_row).unwrap();
        assert_eq!(typed_legacy.session, "maximus");
        let typed: AgentSummary = serde_json::from_value(row).unwrap();
        assert_eq!(typed.session, "maximus");
    }

    #[test]
    fn the_row_of_an_agent_that_never_ran_and_of_one_that_was_stopped() {
        let mut fresh = status(None, None);
        fresh.backend_session = None;
        fresh.head_revision = 0;
        let row = summary(&record(), &fresh, "claude", None, None, false);
        assert_eq!(row["latest_state"], "spawned");
        assert_eq!(
            (
                &row["activity"]["action"],
                &row["activity"]["summary"],
                &row["activity"]["state"]
            ),
            (&json!("started"), &json!("Started"), &json!("idle"))
        );
        assert!(
            row["live_activity"].is_null(),
            "nothing to show of a turn that never was"
        );
        assert_eq!(
            (&row["conversation_id"], &row["last_message"]),
            (&json!(""), &json!(""))
        );
        assert_eq!(
            (&row["last_turn_end"], &row["turn_started_at"]),
            (&json!(0), &json!(0))
        );
        assert_eq!(row["latest_state_ts"], 1, "as it is since it was made");

        let halted = status(None, Some(Outcome::stopped(control::Control::by("user"))));
        let row = summary(&record(), &halted, "claude", None, None, false);
        assert_eq!(row["latest_state"], "interrupted");
        assert_eq!(
            (
                &row["live_activity"]["state"],
                &row["live_activity"]["headline"]
            ),
            (&json!("interrupted"), &json!("Interrupted"))
        );
        assert_eq!(
            row["turn_started_at"], 0,
            "at rest no turn runs, however the last one ended"
        );
        assert_eq!(row["last_turn_end"], 0);

        let done = summary(
            &record(),
            &Status {
                completed_at_ms: Some(4_000),
                ..status(None, Some(Outcome::Completed))
            },
            "claude",
            None,
            Some(&ended()),
            false,
        );
        // A turn that failed or was stopped since does not take that away.
        let later = summary(
            &record(),
            &Status {
                completed_at_ms: Some(4_000),
                answered_by: Some("fable".to_string()),
                ..halted
            },
            "claude",
            None,
            None,
            false,
        );
        assert_eq!(
            (
                &later["last_turn_end"],
                &later["model"],
                &later["latest_state"]
            ),
            (&json!(4_000), &json!("fable"), &json!("interrupted"))
        );
        assert_eq!(
            (&done["last_turn_end"], &done["turn_started_at"]),
            (&json!(4_000), &json!(0))
        );
        assert_eq!(done["live_activity"]["state"], "idle");
        assert!(done["live_activity"]["headline"].is_null());
    }

    #[test]
    fn agent_summary_keeps_chat_timestamps_in_epoch_milliseconds() {
        let completed_at_ms = 1_795_350_123_456;
        let mut completed = status(None, Some(Outcome::Completed));
        completed.last.as_mut().unwrap().ended_at_ms = completed_at_ms;
        completed.completed_at_ms = Some(completed_at_ms);
        let row = summary(&record(), &completed, "claude", None, None, false);
        assert_eq!(row["last_activity"], completed_at_ms);
        assert_eq!(row["last_turn_end"], completed_at_ms);
    }

    #[test]
    fn events_have_the_shapes_the_apps_read() {
        let thinking = status(Some(Activity::Thinking), None);
        let live = thinking.live.clone().unwrap();
        let sent = dispatched(&record(), &live, 1, &WorkingWith::User);
        assert_eq!(
            sent,
            json!({"type": "agent-state", "agent_id": "a1", "session": "maximus", "kind": "thinking",
                   "client_msg_id": "m2", "trace_id": "trace-2", "queue_started": false, "queue_remaining": 1,
                   "audience": "user"})
        );
        // A turn another agent began works for the agents, and names that agent where this Host
        // has it; an agent of a peer Host is not named.
        let with = WorkingWith::Agents {
            sender: Some(("a2".to_string(), "Boss".to_string())),
        };
        let for_agents = dispatched(&record(), &live, 1, &with);
        assert_eq!(
            (
                &for_agents["audience"],
                &for_agents["sender_agent_id"],
                &for_agents["sender_name"]
            ),
            (&json!("agents"), &json!("a2"), &json!("Boss"))
        );
        let from_a_peer = dispatched(&record(), &live, 1, &WorkingWith::Agents { sender: None });
        assert_eq!(from_a_peer["audience"], "agents");
        assert!(from_a_peer.get("sender_agent_id").is_none());
        assert!(from_a_peer.get("sender_name").is_none());
        // A turn that an answer or a goal began says so, and one that came through the queue.
        let woken = LiveStatus {
            origin: Origin::Trigger {
                name: "automation".to_string(),
            },
            from_queue: true,
            ..live.clone()
        };
        assert_eq!(
            dispatched(&record(), &woken, 0, &WorkingWith::User)["queue_started"],
            true
        );
        let by_itself = Status {
            live: Some(woken),
            ..thinking.clone()
        };
        assert_eq!(
            state(&record(), &by_itself, "claude", None)["detail"]["origin"],
            "automation"
        );
        let told = state(&record(), &thinking, "claude", None);
        assert_eq!(
            (&told["kind"], &told["status_text"]),
            (&json!("thinking"), &json!(""))
        );
        assert_eq!(
            told["detail"],
            json!({"backend_session_id": "sess-1", "dispatch": "claude", "origin": "user", "source": "pwa", "trace_id": "trace-2"})
        );
        let doing = activity(&record(), &thinking);
        assert_eq!(
            (
                &doing["action"],
                &doing["state"],
                &doing["status"],
                &doing["summary"],
                &doing["turn_started_ms"]
            ),
            (
                &json!("thinking"),
                &json!("thinking"),
                &json!("running"),
                &json!("Thinking"),
                &json!(5_000)
            )
        );
        assert!(doing["call_id"].is_null() && doing.get("stop_actor").is_none());

        let done = status(None, Some(Outcome::Completed));
        // Claude Code tells what its session has cost so far: what the turn cost is said with
        // its end, also where that is not known.
        assert_eq!(
            state(&record(), &done, "claude", Some(&ended()))["detail"],
            json!({"dispatch": "clarp", "duration_ms": 2_900, "origin": "user", "trace_id": "trace-1", "tokens_in": 5, "tokens_out": 7, "cost_usd": null})
        );
        let mut costly = ended();
        costly.cost_micros = Some(250_000);
        assert_eq!(
            state(&record(), &done, "claude", Some(&costly))["detail"]["cost_usd"],
            0.25
        );
        assert_eq!(
            state(&record(), &done, "claude", None)["detail"]["cost_usd"],
            Value::Null
        );
        assert!(
            state(&record(), &done, "codex", Some(&costly))["detail"]
                .get("cost_usd")
                .is_none()
        );
        assert_eq!(
            state(&record(), &done, "scripted", None)["detail"]["dispatch"],
            "scripted"
        );
        assert_eq!(activity(&record(), &done)["summary"], "Done");

        let halted = status(None, Some(Outcome::stopped(control::Control::by("user"))));
        let told = state(&record(), &halted, "claude", None);
        assert_eq!(told["kind"], "interrupted");
        assert_eq!(told["detail"]["source"], "user_stop");
        // A Stop names the trace of the turn it stopped, where its end is known, and no other
        // (R92, the Python Host's PR 451): never the trace of a turn before it.
        assert!(told["detail"].get("trace_id").is_none());
        assert_eq!(
            state(&record(), &halted, "claude", Some(&ended()))["detail"]["trace_id"],
            "trace-1"
        );
        let mut earlier = ended();
        earlier.turn = 0;
        let not_of_it = state(&record(), &halted, "claude", Some(&earlier));
        assert!(not_of_it["detail"].get("trace_id").is_none());
        // A failed turn names its trace, first, on every failure.
        let failed = status(
            None,
            Some(Outcome::Failed {
                reason: "stream error: connection reset by peer".to_string(),
                kind: String::new(),
            }),
        );
        let told = state(&record(), &failed, "claude", Some(&ended()));
        assert_eq!(told["detail"]["trace_id"], "trace-1");
        assert_eq!(
            told["detail"]
                .as_object()
                .unwrap()
                .keys()
                .next()
                .map(String::as_str),
            Some("trace_id")
        );
        assert_eq!(
            state(&record(), &failed, "claude", Some(&earlier))["detail"]["trace_id"],
            ""
        );
        let after = activity(&record(), &halted);
        assert_eq!(
            (
                &after["action"],
                &after["status"],
                &after["summary"],
                &after["stop_actor"]
            ),
            (
                &json!("needs attention"),
                &json!("error"),
                &json!("Turn stopped"),
                &json!("user")
            )
        );

        let held = queue_updated(&record(), &thinking, QueueUpdate::Mailbox);
        assert_eq!(
            (
                &held["queue_depth"],
                &held["queue_paused"],
                &held["queue_revision"],
                &held["queue_started"]
            ),
            (&json!(1), &json!(true), &json!(7), &json!(false))
        );
        assert!(held.get("client_msg_id").is_none());
        let left = queue_updated(
            &record(),
            &thinking,
            QueueUpdate::Started(QueueIdentity {
                client_id: "m2",
                origin: &Origin::User,
                sender_agent_id: None,
                sender_name: None,
            }),
        );
        assert_eq!(
            (&left["client_msg_id"], &left["queue_started"]),
            (&json!("m2"), &json!(true))
        );
        // Each is an event of the contract: it reads as the type the apps are generated from.
        for (event, is) in [
            (sent, "agent-state"),
            (doing, "agent-activity"),
            (left, "queue-updated"),
        ] {
            let mut numbered = event;
            numbered["event_id"] = json!(5);
            let typed: Envelope = serde_json::from_value(numbered).unwrap();
            assert_eq!(typed.event_id, Some(5));
            let name = match typed.event {
                Event::AgentState(_) => "agent-state",
                Event::AgentActivity(_) => "agent-activity",
                Event::QueueUpdated(_) => "queue-updated",
                _ => "other",
            };
            assert_eq!(name, is);
        }
    }

    #[test]
    fn a_finished_turn_is_told_to_the_user() {
        let reply = version(
            Entry::Reply(Reply {
                origin: Origin::User,
                id: "r-1".to_string(),
                turn: 1,
                text: "All done.".to_string(),
                trace_id: None,
                ..Reply::default()
            }),
            9,
            None,
        );
        let from = |client: &'static str| Asked {
            message_id: "u-1",
            client,
        };
        let told = user_notification(&record(), "pn-abc", &from(""), &reply, 4_000).unwrap();
        assert_eq!(
            (
                &told["type"],
                &told["preview"],
                &told["source_message_id"],
                &told["cause_message_id"]
            ),
            (
                &json!("user-notification"),
                &json!("All done."),
                &json!("r-1"),
                &json!("u-1")
            )
        );
        assert_eq!(
            (&told["badge"], &told["unread"], &told["push"]),
            (&json!(true), &json!(true), &json!(true))
        );
        assert_eq!(told["reason"], "text-reply");

        // A user who asked at the desk is told, and not paged.
        let at_the_desk =
            user_notification(&record(), "pn-abc", &from("desktop"), &reply, 4_000).unwrap();
        assert_eq!(
            (&at_the_desk["reason"], &at_the_desk["push"]),
            (&json!("text-reply-desktop"), &json!(false))
        );
        // What one agent answers another tells nobody.
        let between_agents = version(
            Entry::Reply(Reply {
                origin: Origin::Agent {
                    agent_id: "a2".to_string(),
                },
                id: "r-2".to_string(),
                turn: 2,
                text: "Done as you asked.".to_string(),
                trace_id: None,
                ..Reply::default()
            }),
            12,
            None,
        );
        assert_eq!(
            user_notification(&record(), "pn-abc", &from(""), &between_agents, 4_000),
            None
        );
        // What the Host brought the agent for its user (an answer, a goal) is told.
        let by_itself = version(
            Entry::Reply(Reply {
                origin: Origin::Trigger {
                    name: "automation".to_string(),
                },
                id: "r-3".to_string(),
                turn: 3,
                text: "The goal is reached.".to_string(),
                trace_id: None,
                ..Reply::default()
            }),
            15,
            None,
        );
        let told = user_notification(&record(), "pn-abc", &from(""), &by_itself, 4_000).unwrap();
        assert_eq!(
            (&told["origin"], &told["push"]),
            (&json!("automation"), &json!(true))
        );
        // A quiet agent (a janitor) tells nobody of a turn, whatever began it: not of the user's
        // own message, not of what the Host brought it.
        let janitor = AgentRecord {
            is_janitor: true,
            ..record()
        };
        assert_eq!(
            user_notification(&janitor, "pn-abc", &from(""), &reply, 4_000),
            None
        );
        assert_eq!(
            user_notification(&janitor, "pn-abc", &from(""), &by_itself, 4_000),
            None
        );
    }

    #[test]
    fn what_an_agent_finished_for_its_user_is_kept_as_the_oracles_voice_is_shown_it() {
        use clarp_kernel::oracle::attention;
        let end = |ended_at_ms: i64| TurnEnd {
            id: "t-1".to_string(),
            turn: 1,
            closes: "r-1".to_string(),
            status: "completed".to_string(),
            never_ran: None,
            replaced_by: None,
            started_at_ms: Some(10),
            ended_at_ms,
            tool_count: 0,
            trace_id: None,
            model: None,
            tokens_in: None,
            tokens_out: None,
            context_tokens: None,
            cost_micros: None,
            provider_usage: Vec::new(),
            cost_so_far: None,
            total: None,
            limits: None,
            note_count: 0,
            reason: None,
            kind: None,
        };
        let asked = |origin: Origin| {
            let message = Message {
                id: "u-1".to_string(),
                text: "Is it done?".to_string(),
                origin,
                ..Message::default()
            };
            version(Entry::Message(message), 1, None)
        };
        let answer = |origin: Origin, text: &str| {
            let reply = Reply {
                origin,
                id: "r-1".to_string(),
                turn: 1,
                text: text.to_string(),
                trace_id: None,
                ..Reply::default()
            };
            version(Entry::Reply(reply), 9, Some(end(4_000)))
        };
        let oracle = || Origin::Trigger {
            name: "oracle".to_string(),
        };
        let said = "  All done. <speak>It is done.</speak>  ";
        let (rests, user) = (status(None, Some(Outcome::Completed)), Origin::User);
        let kept = finished(
            &record(),
            &rests,
            &asked(user.clone()),
            &answer(user.clone(), said),
        );
        let kept = kept.unwrap();
        // What the user was told of it, under the name both Hosts tell it by; and the two
        // rows as the conversation has them, in the conversation its tool calls its own.
        assert_eq!(
            kept["notification_id"],
            notify::id("a1", 4_000).as_str(),
            "{kept}"
        );
        assert_eq!(
            (&kept["notify"], &kept["unread"], &kept["written_to_since"]),
            (&json!(true), &json!(true), &json!(false))
        );
        assert_eq!(
            (&kept["answer"], &kept["asked"]),
            (
                &json!({
                    "role": "assistant", "agent_id": "a1", "backend_session_id": "sess-1",
                    "origin": "user", "text": said,
                }),
                &json!({
                    "role": "user", "agent_id": "a1", "backend_session_id": "sess-1",
                    "origin": "user", "text": "Is it done?",
                })
            )
        );
        // The rule shows it to a voice, by the agent's name, until it is a day old; and as
        // something old once a quarter of an hour has passed.
        let shown = attention::finished([&kept], 4_000 + 60_000, 20);
        assert_eq!(
            shown,
            [json!({
                "notification_id": notify::id("a1", 4_000), "source_message_id": "r-1",
                "cause_message_id": "u-1", "agent_id": "a1", "agent": "Maximus",
                "session": "maximus", "backend_session_id": "sess-1", "origin": "user",
                "reference_ts": 4_000, "stale": false,
                "source_text": "All done. <speak>It is done.</speak>",
            })]
        );
        let later = attention::finished([&kept], 4_000 + 16 * 60_000, 20);
        assert_eq!(later[0]["stale"], true);
        assert_eq!(
            attention::finished([&kept], 4_001 + 24 * 3_600_000, 20),
            [] as [Value; 0]
        );
        // What the Oracle handed on for the user is the user's own too.
        let handed = finished(
            &record(),
            &rests,
            &asked(oracle()),
            &answer(oracle(), "Found."),
        );
        let shown = attention::finished([&handed.unwrap()], 5_000, 20);
        assert_eq!(shown[0]["origin"], "oracle");
        // An agent that was never told its tool's name for the conversation has the Host's.
        let unnamed = Status {
            backend_session: None,
            ..rests.clone()
        };
        let kept = finished(
            &record(),
            &unnamed,
            &asked(user.clone()),
            &answer(user.clone(), said),
        );
        assert_eq!(kept.unwrap()["backend_session_id"], "conv-1");
        // Nothing is kept of a turn nobody was told the end of: one that said nothing for
        // the user, and what one agent answered another.
        let nothing = answer(user.clone(), "");
        assert_eq!(
            finished(&record(), &rests, &asked(user.clone()), &nothing),
            None
        );
        let other = || Origin::Agent {
            agent_id: "a2".to_string(),
        };
        let between = finished(
            &record(),
            &rests,
            &asked(other()),
            &answer(other(), "Done."),
        );
        assert_eq!(between, None);
        // Nor of a row that closed no turn, or of a turn no message began.
        let open = version(answer(user.clone(), said).entry, 9, None);
        assert_eq!(
            finished(&record(), &rests, &asked(user.clone()), &open),
            None
        );
        let no_message = answer(user.clone(), said);
        assert_eq!(finished(&record(), &rests, &no_message, &no_message), None);
    }

    /// The prompt a goal's owner is woken with never shows as something the user typed: it is
    /// a quiet automated row in every view, on rows kept before this rule and on rows the other
    /// Host served, and in the queue while it waits. What the agent answers is shown as ever.
    #[test]
    fn a_goals_wake_is_the_hosts_own_business_in_every_view() {
        let automation = Origin::Trigger {
            name: "automation".to_string(),
        };
        let prompt = "Continue your durable outcome commitment. Reassess current conditions.";
        let wake = version(
            Entry::Message(Message {
                id: "u-task-goal-0123456789abcdef".to_string(),
                text: prompt.to_string(),
                origin: automation.clone(),
                trace_id: Some("task-goal-0123456789abcdef".to_string()),
                sender: None,
                client: None,
                ..Message::default()
            }),
            1,
            None,
        );
        let shown = row(&wake);
        assert_eq!(
            (
                &shown["role"],
                &shown["text"],
                &shown["automated"],
                &shown["automation_kind"]
            ),
            (
                &json!("user"),
                &json!("Goal check-in"),
                &json!(true),
                &json!("goal")
            )
        );
        assert!(
            !previewed(&wake),
            "no list of chats shows it as the last thing said"
        );
        let answer = version(
            Entry::Reply(Reply {
                origin: automation.clone(),
                id: "r-1".to_string(),
                turn: 1,
                text: "Train GT is live.".to_string(),
                trace_id: None,
                ..Reply::default()
            }),
            2,
            None,
        );
        let answered = row(&answer);
        assert_eq!(
            (&answered["text"], &answered["automated"]),
            (&json!("Train GT is live."), &json!(false)),
            "the agent's answer is shown as ever"
        );
        let carried = version(
            Entry::Imported(Imported {
                id: "u-task-goal-fedcba9876543210".to_string(),
                row: json!({"id": "u-task-goal-fedcba9876543210", "role": "user",
                            "origin": "automation", "text": prompt,
                            "automated": false, "automation_kind": ""}),
            }),
            3,
            None,
        );
        let from_before = row(&carried);
        assert_eq!(
            (
                &from_before["text"],
                &from_before["automated"],
                &from_before["automation_kind"]
            ),
            (&json!("Goal check-in"), &json!(true), &json!("goal"))
        );
        assert!(!previewed(&carried));
        let typed = version(
            Entry::Imported(Imported {
                id: "u-7".to_string(),
                row: json!({"id": "u-7", "role": "user", "text": "Hello", "automated": false}),
            }),
            4,
            None,
        );
        assert_eq!(
            row(&typed)["text"],
            "Hello",
            "what the user typed stays as it was"
        );
    }

    #[test]
    fn what_a_watcher_or_the_hosts_routine_began_is_marked_and_shown_as_such() {
        let from = |name: &str| Origin::Trigger {
            name: name.to_string(),
        };
        let asked = |origin: Origin, text: &str| {
            version(
                Entry::Message(Message {
                    id: "u-1".to_string(),
                    text: text.to_string(),
                    origin,
                    trace_id: None,
                    sender: None,
                    client: None,
                    ..Message::default()
                }),
                1,
                None,
            )
        };
        let said = |origin: Origin, text: &str| {
            version(
                Entry::Reply(Reply {
                    origin,
                    id: "r-1".to_string(),
                    turn: 1,
                    text: text.to_string(),
                    trace_id: None,
                    ..Reply::default()
                }),
                2,
                None,
            )
        };
        let event = row(&asked(from("watcher"), "poll the synthetic queue"));
        assert_eq!(
            (
                &event["text"],
                &event["automated"],
                &event["automation_kind"]
            ),
            (
                &json!("Automated watcher event"),
                &json!(true),
                &json!("watcher")
            )
        );
        let nothing = row(&said(from("heartbeat"), "HEARTBEAT_OK"));
        assert_eq!(nothing["text"], "Heartbeat check: no action needed.");
        let something = row(&said(from("heartbeat"), "The disk is full."));
        assert_eq!(
            (&something["text"], &something["automated"]),
            (&json!("The disk is full."), &json!(true))
        );
        // What the Host brings an agent for its user is no routine: shown as it is.
        let brought = row(&asked(from("automation"), "[Clarp decision resolved]"));
        assert_eq!(
            (
                &brought["text"],
                &brought["automated"],
                &brought["automation_kind"]
            ),
            (
                &json!("[Clarp decision resolved]"),
                &json!(false),
                &json!("")
            )
        );
        // A list of chats shows the last thing someone said, and nothing automated.
        assert!(!previewed(&said(from("heartbeat"), "The disk is full.")));
        assert!(!previewed(&asked(from("watcher"), "poll")));
        assert!(previewed(&asked(from("automation"), "The answer is yes.")));
        assert!(previewed(&said(Origin::User, "Done.")));
        assert!(!previewed(&said(Origin::User, "")));
    }

    #[test]
    fn a_notification_says_what_was_said_aloud_or_else_what_was_written() {
        assert_eq!(
            notification_preview(
                "Here is the table.\n<speak>Done, <vox>um,</vox> two files changed.</speak>\n| a | b |"
            ),
            Some(("Done, two files changed.".to_string(), "speak")),
            "what the agent said aloud, as a screen shows it"
        );
        assert_eq!(
            notification_preview("All <break time=\"300ms\"/> done."),
            Some(("All done.".to_string(), "text-reply"))
        );
        assert_eq!(
            notification_preview("<speak>Good. [sigh] Finally done.</speak>"),
            Some(("Good. Finally done.".to_string(), "speak")),
            "what the engine acts out is not shown"
        );
        assert_eq!(notification_preview("HEARTBEAT_OK"), None);
        assert_eq!(
            notification_preview("Heartbeat check: no action needed."),
            None
        );
        assert_eq!(notification_preview("<team>only for the team</team>"), None);
        let long = "word ".repeat(60);
        let (preview, _) = notification_preview(&long).unwrap();
        assert!(preview.chars().count() <= 180, "{preview}");
        assert!(preview.ends_with("word…"), "{preview}");
    }

    #[test]
    fn a_preview_is_one_line_without_markup_and_not_long() {
        let asked_text = |text: &str| {
            version(
                Entry::Message(Message {
                    id: "u-1".to_string(),
                    text: text.to_string(),
                    origin: Origin::User,
                    ..Message::default()
                }),
                9,
                None,
            )
        };
        let reply = |text: &str| {
            version(
                Entry::Reply(Reply {
                    origin: Origin::User,
                    id: "r-1".to_string(),
                    turn: 1,
                    text: text.to_string(),
                    trace_id: None,
                    ..Reply::default()
                }),
                9,
                None,
            )
        };
        // What the chat draws of a reply with a spoken gist before its answer: the answer,
        // never the gist (the UX loop's round 3, issue 802).
        assert_eq!(
            preview(&reply(
                "<speak>Hi <vox>um</vox> there.</speak>\n\nSecond line."
            )),
            "Second line."
        );
        let gist = "<speak>Sure <break time=\"350ms\"/> <vox>so</vox>, the gist: Postgres never \
                    overwrites rows.</speak>\n\n# PostgreSQL MVCC\n\nEvery row has versions.";
        assert_eq!(
            preview(&reply(gist)),
            "PostgreSQL MVCC Every row has versions."
        );
        // A reply that is only spoken shows its spoken words: there is nothing else.
        assert_eq!(
            preview(&reply("<speak>Done <vox>um</vox>, it is green.</speak>")),
            "Done it is green."
        );
        // A spoken block still arriving is not the written part either.
        assert_eq!(
            preview(&reply("Written first. <speak>And then")),
            "Written first."
        );
        let long = preview(&reply(&"abcdefghi ".repeat(20)));
        assert!(long.chars().count() <= 80, "{long}");
        assert!(long.ends_with("abcdefghi…"), "{long}");
        assert_eq!(preview(&reply("<team>x</team>")), "");
        // What the chat draws, the list names: never the Markdown that draws it.
        let image = reply("![Synthetic picker fixture](clarp-media://asset/asset_AbC_123)");
        assert_eq!(preview(&image), "Image: Synthetic picker fixture");
        // The apps word it in the user's language from its kind and values.
        assert_eq!(
            preview_parts(&image),
            json!({"kind": "image", "caption": "Synthetic picker fixture", "own": false})
        );
        let sent = asked_text(
            "![photo](clarp-media://asset/asset_1)\n![two](clarp-media://asset/asset_2)",
        );
        assert_eq!(preview(&sent), "You: 2 images");
        assert_eq!(
            preview_parts(&sent),
            json!({"kind": "images", "count": 2, "own": true})
        );
        // A row never carries what is metadata.
        let shown = row(&reply("Visible.\n<oai-mem-citation>c</oai-mem-citation>"));
        assert_eq!(shown["text"], "Visible.\n");
    }

    #[test]
    fn a_rows_tools_are_one_header_for_an_app_that_opens_cards_itself() {
        let long = "x".repeat(300);
        let mut page = json!({ "turns": [
            { "id": "u-1", "tools": [], "display_cells": [] },
            { "id": "t-1", "display_cells": [], "tools": [
                { "id": "toolu_1", "name": "Bash", "summary": long, "action": "Ran", "status": "ok",
                  "command": "echo", "result": "synthetic" },
                { "id": "toolu_2", "name": "Read", "summary": "notes.md", "action": "Read", "status": "ok" },
            ] },
            { "id": "t-2", "tools": [{ "id": "c-1", "name": "Edit", "summary": "notes.md" }, "odd"],
              "display_cells": [
                { "id": "cell-1", "kind": "exec", "title": "Ran", "lines": [1, 2, 3], "more": true },
                { "id": "cell-2", "kind": "patch", "title": "Edited", "lines": [] },
                { "id": "cell-3", "kind": "search", "title": "Searched" },
            ] },
        ] });
        without_tool_details(&mut page);
        let rows = page["turns"].as_array().unwrap();
        // A row without tools says so.
        assert_eq!(
            (
                &rows[0]["tool_details_available"],
                &rows[0]["activity_count"],
                &rows[0]["tools"]
            ),
            (&json!(false), &json!(0), &json!([]))
        );
        // Two cards: one header, cut to what a header holds, and nothing of what the card held.
        assert_eq!(
            (
                &rows[1]["tool_details_available"],
                &rows[1]["activity_count"]
            ),
            (&json!(true), &json!(2))
        );
        let header = &rows[1]["tools"][0];
        assert_eq!(rows[1]["tools"].as_array().unwrap().len(), 1);
        assert_eq!(header["summary"].as_str().unwrap().chars().count(), 240);
        assert!(header["summary"].as_str().unwrap().ends_with('…'));
        assert_eq!(
            (&header["id"], &header["name"], &header["status"]),
            (&json!("toolu_1"), &json!("Bash"), &json!("ok"))
        );
        assert_eq!((header.get("command"), header.get("result")), (None, None));
        // Cells: one header that says how much is behind it; an edit counts as the edit, not
        // as its patch.
        assert_eq!(
            rows[2]["activity_count"], 3,
            "two cells that are no patch, and the edit"
        );
        assert_eq!(
            rows[2]["display_cells"],
            json!([{ "id": "cell-1", "kind": "exec", "title": "Ran", "detail_count": 5 }])
        );
        assert_eq!(
            rows[2]["tools"],
            json!([{ "id": "c-1", "name": "Edit", "summary": "notes.md" }])
        );
    }

    #[test]
    fn compact_log_keeps_failed_entries_as_in_the_python_host() {
        let vectors: Value = serde_json::from_str(include_str!(
            "../../clarp-kernel/tests/fixtures/compact-log-vectors.json"
        ))
        .unwrap();
        let mut page = json!({ "turns": vectors["full"] });
        without_tool_details(&mut page);
        assert_eq!(page["turns"], vectors["compact"]);
    }

    /// The other agents a row names are named as the roster has them when the row is read,
    /// as the Python Host names them (`tools/roster-names-vectors.py`, from its `list_messages`
    /// and `provenance_fields`): the same rows read as they were written, after their sender
    /// was renamed, and after it was removed; and a row of an agent the roster never had.
    #[test]
    fn the_agents_a_row_names_are_named_as_the_python_hosts_roster_has_them_when_it_is_read() {
        let vectors: Value = serde_json::from_str(include_str!(
            "../../clarp-kernel/tests/fixtures/roster-names-vectors.json"
        ))
        .unwrap();
        const FIELDS: [&str; 6] = [
            "sender_agent_id",
            "sender_name",
            "sender_session",
            "reply_to_agent_id",
            "reply_to_name",
            "reply_to_session",
        ];
        for state in vectors["states"].as_array().unwrap() {
            let roster = &state["roster"];
            let shown_as = |id: &str| -> Option<(String, String)> {
                let agent = roster.get(id)?;
                let text = |key: &str| agent[key].as_str().map(str::to_string);
                Some((text("persona")?, text("session")?))
            };
            let expected = state["rows"].as_array().unwrap();
            // The rows as this Host keeps them: a user's row with its sender as it was when the
            // message was taken, an answer with the id of whom it answers.
            let kept: Vec<Value> = expected
                .iter()
                .enumerate()
                .map(|(n, said)| {
                    let entry = if said["role"] == "user" {
                        let agent_id = said["sender_agent_id"].as_str().unwrap().to_string();
                        Entry::Message(Message {
                            id: format!("u-{n}"),
                            text: said["text"].as_str().unwrap().to_string(),
                            origin: Origin::Agent {
                                agent_id: agent_id.clone(),
                            },
                            sender: Some(clarp_kernel::conversation::Sender {
                                agent_id,
                                name: "as it was named when the message was taken".to_string(),
                                session: "a session it had then".to_string(),
                            }),
                            ..Message::default()
                        })
                    } else {
                        let agent_id = said["reply_to_agent_id"].as_str().unwrap().to_string();
                        Entry::Reply(Reply {
                            id: format!("r-{n}"),
                            turn: 1,
                            text: said["text"].as_str().unwrap().to_string(),
                            trace_id: None,
                            origin: Origin::Agent { agent_id },
                            tools: Vec::new(),
                            backend_session: None,
                        })
                    };
                    row(&version(entry, (n as u64 + 1) << 20, None))
                })
                .collect();
            let mut answer = json!({ "turns": kept });
            roster_names(&mut answer, &shown_as);
            for (shown, expected) in answer["turns"].as_array().unwrap().iter().zip(expected) {
                for field in FIELDS {
                    assert_eq!(
                        shown[field], expected[field],
                        "{}: {field} of {}",
                        state["state"], expected["text"]
                    );
                }
            }
        }
    }

    fn settled(outcome: Outcome, origin: Origin) -> Settled {
        Settled {
            id: clarp_kernel::turn::TurnId(41),
            message_seq: 3,
            origin,
            outcome,
            accepted_at_ms: 1_000,
            started_at_ms: Some(1_100),
            ended_at_ms: 9_000,
            tool_count: 0,
            attempts: 3,
            account_waits: 0,
            never_ran: false,
        }
    }

    fn failed(kind: &str) -> Outcome {
        Outcome::Failed {
            reason: "it broke".to_string(),
            kind: kind.to_string(),
        }
    }

    #[test]
    fn a_failed_turn_is_told_once_under_its_turns_id_and_marks_the_chat_unread() {
        let ended = settled(failed(failures::USAGE_LIMIT), Origin::User);
        let turn = FailedTurn {
            model: "opus",
            message_id: "m-1",
            trace_id: "t-1",
        };
        let told = failed_notification(&record(), &ended, &turn).unwrap();
        assert_eq!(told["type"], "user-notification");
        assert_eq!(told["event"], "failed");
        assert_eq!(told["error_kind"], "usage_limit");
        assert_eq!(told["error_code"], "usage_limit");
        assert_eq!(told["cause_message_id"], "m-1");
        assert_eq!(told["title"], "Maximus couldn't finish");
        assert_eq!(told["title_loc_key"], "notify.body.failed_title");
        assert_eq!(told["title_loc_args"], json!(["Maximus"]));
        // The sentence as every app draws it: its key, the arguments its catalog string
        // takes, the English as the fallback.
        let key = told["body_loc_key"].as_str().unwrap();
        assert_eq!(key, "error.usage_limit");
        let wanted = clarp_kernel::turn_error::placeholders(key).len();
        assert_eq!(told["body_loc_args"].as_array().unwrap().len(), wanted);
        assert!(!told["preview"].as_str().unwrap().is_empty());
        // Never the text to copy: only the first action's id, and its moment.
        if let Some(primary) = told["primary_action"].as_object() {
            assert!(primary.keys().all(|key| key == "id" || key == "at_ms"));
        }
        assert_eq!(told["unread"], true);
        assert_eq!(told["badge"], true);
        assert_eq!(told["push"], true);
        // Told again (a client that asks, a second look), the same turn goes by the same id:
        // the phone replaces it, never shows two.
        let again = failed_notification(&record(), &ended, &turn).unwrap();
        assert_eq!(again["notification_id"], told["notification_id"]);
        let next = Settled {
            id: clarp_kernel::turn::TurnId(42),
            ..ended.clone()
        };
        let other = failed_notification(&record(), &next, &turn).unwrap();
        assert_ne!(other["notification_id"], told["notification_id"]);
        // The process went away under it: the same, of its own kind.
        let gone = Outcome::Interrupted {
            reason: "shim gone".to_string(),
        };
        let told = failed_notification(&record(), &settled(gone, Origin::User), &turn).unwrap();
        assert_eq!(told["error_kind"], "interrupted");
        // The push says the same.
        let pushed = crate::pusher::failed(&record(), &told);
        assert_eq!(pushed.body_loc.unwrap().key, told["body_loc_key"]);
        assert_eq!(pushed.preview, told["preview"]);
        assert_eq!(pushed.message_id, "m-1");
    }

    #[test]
    fn a_stop_a_helper_a_quiet_agent_and_talk_between_agents_tell_no_failure() {
        let user = Origin::User;
        let stopped = Outcome::Stopped {
            by: "user".to_string(),
            verified: true,
            reason: String::new(),
        };
        assert!(
            failed_notification(
                &record(),
                &settled(stopped, user.clone()),
                &FailedTurn::default()
            )
            .is_none()
        );
        assert!(
            failed_notification(
                &record(),
                &settled(Outcome::Completed, user.clone()),
                &FailedTurn::default()
            )
            .is_none()
        );
        // A kind the user is not told of.
        let unknown = settled(failed(failures::UNKNOWN), user.clone());
        assert!(failed_notification(&record(), &unknown, &FailedTurn::default()).is_none());
        let ended = settled(failed(failures::AUTH), user);
        let helper = AgentRecord {
            role: "helper".to_string(),
            ..record()
        };
        assert!(failed_notification(&helper, &ended, &FailedTurn::default()).is_none());
        let janitor = AgentRecord {
            is_janitor: true,
            ..record()
        };
        assert!(failed_notification(&janitor, &ended, &FailedTurn::default()).is_none());
        let from_an_agent = Origin::Agent {
            agent_id: "a2".to_string(),
        };
        let between = settled(failed(failures::AUTH), from_an_agent);
        assert!(failed_notification(&record(), &between, &FailedTurn::default()).is_none());
        let scheduled = Origin::Trigger {
            name: "heartbeat".to_string(),
        };
        assert!(
            failed_notification(
                &record(),
                &settled(failed(failures::AUTH), scheduled),
                &FailedTurn::default()
            )
            .is_none()
        );
        // A muted agent's failure marks the chat unread and pages nobody.
        let muted = AgentRecord {
            muted: true,
            ..record()
        };
        assert_eq!(
            failed_notification(&muted, &ended, &FailedTurn::default()).unwrap()["push"],
            false
        );
    }

    fn job(kind: &str, status: &str) -> Job {
        serde_json::from_value(json!({
            "id": "job-1", "kind": kind, "title": "Nightly build", "status": status,
            "generation": 2, "revision": 9, "started_at_ms": 1, "updated_at_ms": 2,
            "heartbeat_timeout_ms": 60_000,
        }))
        .unwrap()
    }

    #[test]
    fn a_job_that_ended_is_told_once_per_run_and_end_and_never_a_helpers_mirror() {
        let told = job_notification(&record(), &job("worker", "succeeded"), 5).unwrap();
        assert_eq!(told["event"], "job_done");
        assert_eq!(told["notification_id"], "job-job-1-2-succeeded");
        assert_eq!(told["preview"], "Finished: Nightly build");
        assert_eq!(told["body_loc_key"], "notify.body.job_succeeded");
        assert_eq!(told["body_loc_args"], json!(["Nightly build"]));
        assert_eq!(told["unread"], false);
        let failed = job_notification(&record(), &job("worker", "failed"), 5).unwrap();
        assert_eq!(failed["preview"], "Failed: Nightly build");
        for (kind, status) in [
            ("worker", "running"),
            ("worker", "cancelled"),
            ("sub-agent", "failed"),
        ] {
            assert!(
                job_notification(&record(), &job(kind, status), 5).is_none(),
                "{kind} {status}"
            );
        }
    }
}
