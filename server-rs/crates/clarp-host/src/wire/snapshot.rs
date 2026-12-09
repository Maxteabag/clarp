//! Typed snapshot rows, live activity summaries, and chat-list message previews.

use clarp_actor::conversation::Versioned;
use clarp_actor::{LiveTool, Status};
use clarp_kernel::control;
use clarp_kernel::conversation::{Entry, TurnEnd};
use clarp_kernel::tools;
use clarp_kernel::turn::{Activity, Outcome};
use clarp_protocol::events::AgentStateKind;
use clarp_speech::list_line::{self, Part};
use clarp_speech::markup;
use serde::Serialize;
use serde_json::{Map, Value, json};

use crate::fleet::AgentRecord;

use super::events::{RECONNECTING, failure, reconnecting, retry_said, waiting_for};
use super::{
    activity, activity_since, conversation_id, own_provider_fields, own_state, session_name,
    state_kind, state_name, state_since, state_stamp, waits_for,
};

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
