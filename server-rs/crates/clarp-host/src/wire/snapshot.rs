//! Typed snapshot rows, live activity summaries, and chat-list message previews.

use std::borrow::Cow;

use clarp_actor::conversation::Versioned;
use clarp_actor::{LiveTool, Status};
use clarp_kernel::control;
use clarp_kernel::conversation::{Entry, TurnEnd};
use clarp_kernel::tools;
use clarp_kernel::turn::{Activity, Outcome};
use clarp_protocol::events::AgentStateKind;
use clarp_speech::list_line::{self, Part};
use clarp_speech::markup;
use serde_json::{Value, json};

use crate::fleet::AgentRecord;

pub(crate) use super::snapshot_types::{
    WireActivity, WireAgentRow, WireBackgroundJobs, WireInteractionCapabilities, WireLiveActivity,
    WireLiveTool, WireWorkingWith,
};

use super::events::{RECONNECTING, failure, reconnecting, retry_said, waiting_for};
use super::{
    activity, activity_since, conversation_id, own_provider_fields, own_state, session_name,
    state_kind, state_since, state_stamp, waits_for,
};

fn state_name_cow(kind: &AgentStateKind) -> Cow<'static, str> {
    match kind {
        AgentStateKind::Thinking => Cow::Borrowed("thinking"),
        AgentStateKind::Tool => Cow::Borrowed("tool"),
        AgentStateKind::Idle => Cow::Borrowed("idle"),
        AgentStateKind::Spawned => Cow::Borrowed("spawned"),
        AgentStateKind::Stopped => Cow::Borrowed("stopped"),
        AgentStateKind::Done => Cow::Borrowed("done"),
        AgentStateKind::Compacting => Cow::Borrowed("compacting"),
        AgentStateKind::Waiting => Cow::Borrowed("waiting"),
        AgentStateKind::Interrupted => Cow::Borrowed("interrupted"),
        AgentStateKind::Background => Cow::Borrowed("background"),
        AgentStateKind::Other(other) => Cow::Owned(other.clone()),
    }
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

pub(crate) fn veil_activity_typed(activity: &mut WireActivity, headline: &str) {
    if !headline.is_empty() {
        activity.tool = Cow::Borrowed("");
        if activity.phase != "account_recovery" {
            activity.action = Cow::Borrowed("working");
            activity.summary = Cow::Owned(headline.to_owned());
        }
        activity.file_path = Cow::Borrowed("");
        activity.call_id = None;
    }
}

pub(crate) fn veil_live_typed(live: &mut Option<WireLiveActivity>, headline: &str) {
    if !headline.is_empty()
        && let Some(row) = live.as_mut()
    {
        row.headline = Some(Cow::Owned(headline.to_owned()));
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
    let (action, phase, state, outcome, summary): (
        Cow<'static, str>,
        &'static str,
        &'static str,
        &'static str,
        Cow<'static, str>,
    ) = match (&kind, status.last.as_ref()) {
        (AgentStateKind::Thinking, _)
            if running.is_some_and(|live| reconnecting(live).is_some()) =>
        {
            (
                Cow::Borrowed("reconnecting"),
                "thinking",
                "thinking",
                "running",
                match running {
                    Some(live) => Cow::Owned(retry_said(live).to_owned()),
                    None => Cow::Borrowed(RECONNECTING),
                },
            )
        }
        (AgentStateKind::Thinking, _) if responding => (
            Cow::Borrowed("responding"),
            "responding",
            "responding",
            "running",
            Cow::Borrowed("Responding"),
        ),
        (AgentStateKind::Thinking, _) => (
            Cow::Borrowed("thinking"),
            "thinking",
            "thinking",
            "running",
            retrying.map_or(Cow::Borrowed("Thinking"), Cow::Owned),
        ),
        (AgentStateKind::Tool, _) => match tool_words {
            Some((act, sum)) => (
                Cow::Owned(act.to_owned()),
                "tool",
                "tool",
                "running",
                Cow::Owned(sum.to_owned()),
            ),
            None => (
                Cow::Borrowed("tool"),
                "tool",
                "tool",
                "running",
                Cow::Borrowed("Using a tool"),
            ),
        },
        (AgentStateKind::Compacting, _) => (
            Cow::Borrowed("compacting"),
            "compacting",
            "compacting",
            "running",
            Cow::Borrowed("Compacting context"),
        ),
        (AgentStateKind::Waiting, _) => (
            Cow::Borrowed("needs attention"),
            "waiting",
            "waiting",
            "error",
            Cow::Borrowed("Needs attention"),
        ),
        (AgentStateKind::Done, _) => (
            Cow::Borrowed("done"),
            "done",
            "idle",
            "ok",
            Cow::Borrowed("Done"),
        ),
        (AgentStateKind::Interrupted, Some(last)) => match &last.outcome {
            Outcome::Stopped { .. } => (
                Cow::Borrowed("needs attention"),
                "interrupted",
                "interrupted",
                "error",
                Cow::Borrowed("Turn stopped"),
            ),
            _ => (
                Cow::Borrowed("needs attention"),
                "interrupted",
                "interrupted",
                "error",
                Cow::Borrowed("Turn failed"),
            ),
        },
        (AgentStateKind::Spawned, _) => (
            Cow::Borrowed("started"),
            "spawned",
            "idle",
            "ok",
            Cow::Borrowed("Started"),
        ),
        _ => (
            Cow::Borrowed("idle"),
            "idle",
            "idle",
            "ok",
            Cow::Borrowed("Idle"),
        ),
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
    let summary = match failed {
        Some(told) => Cow::Owned(told.summary),
        None => summary,
    };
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
    let waits = waiting
        .as_ref()
        .and(running)
        .and_then(|live| waits_for(live, &record.backend));
    let (action, phase, state, summary) = match waiting {
        Some(message) => (
            Cow::Borrowed("waiting for account"),
            "account_recovery",
            "limited",
            Cow::Owned(message),
        ),
        None => (action, phase, state, summary),
    };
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
    let tool_cow = match followed {
        Some(t) => Cow::Owned(t.name.clone()),
        None if tool.is_empty() => Cow::Borrowed(""),
        None => Cow::Owned(tool.to_owned()),
    };
    let file_path_cow = match followed {
        Some(t) if !t.file_path.is_empty() => Cow::Owned(t.file_path.clone()),
        _ => Cow::Borrowed(""),
    };
    WireActivity {
        kind_tag: "agent-activity",
        agent_id: record.agent_id.clone(),
        session: record.session.clone(),
        persona: record.persona.clone(),
        kind: state_name_cow(&kind),
        phase,
        action,
        state,
        status: outcome,
        summary,
        tool: tool_cow,
        file_path: file_path_cow,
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
        Some(Cow::Owned(clarp_kernel::tools::headline(name, category, label)))
    };
    let waiting = live.and_then(|live| waiting_for(live, backend));
    let (state, headline): (&'static str, Option<Cow<'static, str>>) =
        match (live.map(|live| &live.activity), tools.last(), completed) {
            (Some(_), ..) if waiting.is_some() => ("limited", waiting.map(Cow::Owned)),
            (Some(Activity::Retrying(retry)), ..) => ("thinking", Some(Cow::Owned(retry.headline()))),
            (Some(_), Some(tool), _) => ("tool", line(&tool.name, tool.category, &tool.label)),
            (Some(Activity::Tool { name }), None, _) => {
                let described = clarp_kernel::tools::describe(name, &Value::Null);
                ("tool", line(name, described.category, &described.label))
            }
            (Some(Activity::Thinking), ..) => ("thinking", Some(Cow::Borrowed("Thinking"))),
            (Some(Activity::Responding), ..) => ("responding", Some(Cow::Borrowed("Responding"))),
            (Some(Activity::Compacting), ..) => ("compacting", Some(Cow::Borrowed("Compacting"))),
            (Some(Activity::Waiting), ..) => ("waiting", None),
            (None, _, Some(_)) => ("idle", None),
            (None, _, None) => match last.map(|last| &last.outcome) {
                Some(Outcome::Failed { reason, kind }) => (
                    "interrupted",
                    Some(Cow::Owned(failure(reason, kind, &record.model).1.message)),
                ),
                _ => ("interrupted", Some(Cow::Borrowed("Interrupted"))),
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
pub(super) fn preview_part(version: &Versioned) -> Option<(Part, bool)> {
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
    let (last_message, last_message_preview) = preview_and_parts(newest);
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
        "context_window": effective_context_window(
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

/// Resolves the live context window for `(backend, model)`, honoring Codex's configured
/// `model_context_window` in `$CODEX_HOME/config.toml` (or `~/.codex/config.toml`) so models
/// running with a 1M window (e.g. `gpt-6.3-astra`) report their real window instead of 272K.
pub(crate) fn effective_context_window(backend: &str, model: &str) -> Option<u64> {
    if backend == "codex"
        && let Some(configured) = codex_configured_context_window()
    {
        return Some(configured);
    }
    clarp_backend::context_window_for_model(backend, model)
}

fn codex_configured_context_window() -> Option<u64> {
    use std::path::PathBuf;
    use std::sync::{Mutex, OnceLock};
    use std::time::SystemTime;

    type Cached = (PathBuf, Option<SystemTime>, Option<u64>);
    static CACHE: OnceLock<Mutex<Option<Cached>>> = OnceLock::new();

    let path = std::env::var_os("CODEX_HOME")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".codex")))?
        .join("config.toml");
    let mtime = std::fs::metadata(&path).and_then(|m| m.modified()).ok();
    let cache = CACHE.get_or_init(|| Mutex::new(None));
    if let Ok(guard) = cache.lock()
        && let Some((ref cached_path, cached_mtime, cached_val)) = *guard
        && *cached_path == path
        && cached_mtime == mtime
    {
        return cached_val;
    }
    let parsed = std::fs::read_to_string(&path)
        .ok()
        .and_then(|raw| parse_codex_config_window(&raw));
    if let Ok(mut guard) = cache.lock() {
        *guard = Some((path, mtime, parsed));
    }
    parsed
}

fn parse_codex_config_window(raw: &str) -> Option<u64> {
    let table: toml::Table = raw.parse().ok()?;
    let profile_win = table
        .get("profile")
        .and_then(toml::Value::as_str)
        .and_then(|name| table.get("profiles")?.as_table()?.get(name)?.as_table())
        .and_then(|tbl| tbl.get("model_context_window"))
        .and_then(toml::Value::as_integer);
    let root_win = table
        .get("model_context_window")
        .and_then(toml::Value::as_integer);
    profile_win
        .or(root_win)
        .and_then(|n| u64::try_from(n).ok())
        .filter(|n| *n > 0)
}

#[cfg(test)]
mod context_window_tests {
    use super::parse_codex_config_window;

    #[test]
    fn parses_top_level_and_profile_codex_context_window() {
        assert_eq!(
            parse_codex_config_window("model = \"gpt-6-luna\"\nmodel_context_window = 1000000\n"),
            Some(1_000_000)
        );
        assert_eq!(
            parse_codex_config_window(
                "profile = \"big\"\nmodel_context_window = 272000\n[profiles.big]\nmodel_context_window = 1000000\n"
            ),
            Some(1_000_000)
        );
        assert_eq!(parse_codex_config_window("model = \"gpt-6.3-astra\"\n"), None);
    }
}
