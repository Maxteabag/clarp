//! Contact session history and fresh/compacted session rotation (contract 232, feature
//! `contact_session_history`).
//!
//! Every contact keeps a lossless archive of its previous sessions under
//! `<agent_dir>/session-history/` (`index.json` + `<history_id>.json`), written atomically via
//! temp-file + rename. The user can list previous sessions, read a full archived transcript, start
//! a fresh or compacted new session while preserving contact identity/settings/goals/artifacts,
//! restore a previous session losslessly (archiving the current live session first), or delete an
//! archived entry.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock, PoisonError};

use axum::body::Bytes;
use axum::extract::{Path as AxumPath, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use clarp_actor::ImportedRow;
use clarp_actor::conversation::{Versioned, Which};
use clarp_backend::transit::{CARRIED_MOST, Role as TransitRole, Said as TransitSaid};
use clarp_kernel::conversation::Entry;
use clarp_kernel::turn::{COMPACTION, Origin, TRANSIT_SUMMARY};
use clarp_speech::markup;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::agent::{AgentHandle, RotateRefused, SessionSeed};
use crate::edge::{ApiError, App};
use crate::fleet::{AgentRecord, Amend, Member};
use crate::wire;

const HISTORY_DIR: &str = "session-history";
const INDEX_FILE: &str = "index.json";
const TITLE_MAX_CHARS: usize = 72;
const PREVIEW_MAX_CHARS: usize = 160;
const SUMMARY_DIGEST_MAX_CHARS: usize = 3_500;
const EXTRACT_PAGE_SIZE: usize = 200;
const EXTRACT_MAX_PAGES: usize = 500;

/// One message stored in an archived session snapshot.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct SessionMessage {
    pub id: String,
    pub role: String,
    pub text: String,
    pub timestamp_ms: i64,
    pub origin: String,
}

/// Summary metadata for one archived session, returned in list & detail responses and stored in
/// `index.json`.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct SessionHistoryEntry {
    pub history_id: String,
    pub title: String,
    pub preview: String,
    pub backend: String,
    pub model: String,
    pub backend_session: Option<String>,
    pub message_count: usize,
    pub started_at_ms: i64,
    pub ended_at_ms: i64,
    pub archived_at_ms: i64,
    pub transition: String,
    pub has_compacted_summary: bool,
    pub compacted_summary: Option<String>,
}

/// Full archived session persisted under `<agent_dir>/session-history/<history_id>.json`.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
struct SessionSnapshot {
    entry: SessionHistoryEntry,
    messages: Vec<SessionMessage>,
}

/// Persisted index file under `<agent_dir>/session-history/index.json`.
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
struct SessionIndex {
    #[serde(default)]
    entries: Vec<SessionHistoryEntry>,
}

/// Summary of the contact's currently active live session in `GET /agents/{session}/sessions`.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
struct ActiveSessionSummary {
    conversation_id: String,
    backend: String,
    model: String,
    backend_session: Option<String>,
    message_count: usize,
    started_at_ms: i64,
    updated_at_ms: i64,
    preview: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum NewSessionMode {
    Fresh,
    Compacted,
}

impl NewSessionMode {
    fn as_str(self) -> &'static str {
        match self {
            Self::Fresh => "fresh",
            Self::Compacted => "compacted",
        }
    }
}

// ---- concurrency guards ---------------------------------------------------------------------

static AGENT_LOCKS: OnceLock<Mutex<HashMap<String, Arc<tokio::sync::Mutex<()>>>>> = OnceLock::new();
static IN_FLIGHT: OnceLock<Mutex<HashSet<String>>> = OnceLock::new();

fn agent_lock(agent_id: &str) -> Arc<tokio::sync::Mutex<()>> {
    let mut map = AGENT_LOCKS
        .get_or_init(|| Mutex::new(HashMap::new()))
        .lock()
        .unwrap_or_else(PoisonError::into_inner);
    map.entry(agent_id.to_string())
        .or_insert_with(|| Arc::new(tokio::sync::Mutex::new(())))
        .clone()
}

fn in_flight_set() -> &'static Mutex<HashSet<String>> {
    IN_FLIGHT.get_or_init(|| Mutex::new(HashSet::new()))
}

struct InFlightGuard {
    agent_id: String,
}

impl InFlightGuard {
    fn try_acquire(agent_id: &str) -> Option<Self> {
        let mut set = in_flight_set()
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if set.insert(agent_id.to_string()) {
            Some(Self {
                agent_id: agent_id.to_string(),
            })
        } else {
            None
        }
    }
}

impl Drop for InFlightGuard {
    fn drop(&mut self) {
        let mut set = in_flight_set()
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        set.remove(&self.agent_id);
    }
}

// ---- path & storage helpers -----------------------------------------------------------------

fn history_dir(app: &App, agent_id: &str) -> PathBuf {
    app.config
        .data_dir
        .join("agents")
        .join(agent_id)
        .join(HISTORY_DIR)
}

fn index_path(dir: &Path) -> PathBuf {
    dir.join(INDEX_FILE)
}

fn snapshot_path(dir: &Path, history_id: &str) -> PathBuf {
    dir.join(format!("{history_id}.json"))
}

fn valid_history_id(raw: &str) -> bool {
    let Some(suffix) = raw.strip_prefix("hist-") else {
        return false;
    };
    !suffix.is_empty()
        && suffix.len() <= 64
        && suffix
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

fn atomic_write_json<T: Serialize>(path: &Path, value: &T) -> Result<(), String> {
    static TMP_SEQ: AtomicU64 = AtomicU64::new(0);
    let parent = path
        .parent()
        .ok_or_else(|| format!("invalid storage path: {}", path.display()))?;
    std::fs::create_dir_all(parent)
        .map_err(|err| format!("could not create {}: {err}", parent.display()))?;
    let bytes = serde_json::to_vec_pretty(value)
        .map_err(|err| format!("could not serialize session history json: {err}"))?;
    let seq = TMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let file_name = path
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("session");
    let tmp = parent.join(format!(".{file_name}.{}.{seq}.tmp", std::process::id()));
    if let Err(err) = std::fs::write(&tmp, &bytes) {
        cleanup_file(&tmp);
        return Err(format!("could not write {}: {err}", tmp.display()));
    }
    if let Err(err) = std::fs::rename(&tmp, path) {
        cleanup_file(&tmp);
        return Err(format!("could not commit {}: {err}", path.display()));
    }
    Ok(())
}

fn cleanup_file(path: &Path) {
    if let Err(err) = std::fs::remove_file(path)
        && err.kind() != std::io::ErrorKind::NotFound
    {
        eprintln!(
            "clarp-host: could not remove session history file {}: {err}",
            path.display()
        );
    }
}

fn load_index(dir: &Path) -> Result<Vec<SessionHistoryEntry>, String> {
    let path = index_path(dir);
    let bytes = match std::fs::read(&path) {
        Ok(bytes) => bytes,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(err) => return Err(format!("could not read {}: {err}", path.display())),
    };
    let mut index: SessionIndex = serde_json::from_slice(&bytes)
        .map_err(|err| format!("could not parse {}: {err}", path.display()))?;
    index
        .entries
        .sort_by_key(|a| std::cmp::Reverse(a.archived_at_ms));
    Ok(index.entries)
}

fn write_index(dir: &Path, mut entries: Vec<SessionHistoryEntry>) -> Result<(), String> {
    entries.sort_by_key(|a| std::cmp::Reverse(a.archived_at_ms));
    atomic_write_json(&index_path(dir), &SessionIndex { entries })
}

fn load_snapshot(dir: &Path, history_id: &str) -> Result<Option<SessionSnapshot>, String> {
    let path = snapshot_path(dir, history_id);
    let bytes = match std::fs::read(&path) {
        Ok(bytes) => bytes,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(err) => return Err(format!("could not read {}: {err}", path.display())),
    };
    let snapshot: SessionSnapshot = serde_json::from_slice(&bytes)
        .map_err(|err| format!("could not parse {}: {err}", path.display()))?;
    Ok(Some(snapshot))
}

fn write_snapshot(dir: &Path, snapshot: &SessionSnapshot) -> Result<(), String> {
    atomic_write_json(&snapshot_path(dir, &snapshot.entry.history_id), snapshot)
}

// ---- transcript extraction, formatting & summarization --------------------------------------

fn collapse_whitespace(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn truncate_chars(text: &str, max_chars: usize) -> String {
    if max_chars == 0 {
        return String::new();
    }
    let count = text.chars().count();
    if count <= max_chars {
        return text.to_string();
    }
    if max_chars == 1 {
        return "\u{2026}".to_string();
    }
    let prefix: String = text.chars().take(max_chars - 1).collect();
    format!("{}\u{2026}", prefix.trim_end())
}

fn derive_title(messages: &[SessionMessage]) -> String {
    let candidate = messages
        .iter()
        .find(|m| m.role == "user" && !m.text.trim().is_empty())
        .or_else(|| messages.iter().find(|m| !m.text.trim().is_empty()));
    let Some(msg) = candidate else {
        return "Session".to_string();
    };
    let first_line = msg
        .text
        .lines()
        .map(str::trim)
        .find(|line| !line.is_empty())
        .unwrap_or(&msg.text);
    let cleaned = collapse_whitespace(first_line);
    if cleaned.is_empty() {
        "Session".to_string()
    } else {
        truncate_chars(&cleaned, TITLE_MAX_CHARS)
    }
}

fn derive_preview(messages: &[SessionMessage]) -> String {
    let candidate = messages
        .iter()
        .rev()
        .find(|m| m.role == "user" && !m.text.trim().is_empty())
        .or_else(|| messages.iter().rev().find(|m| !m.text.trim().is_empty()));
    let Some(msg) = candidate else {
        return String::new();
    };
    let cleaned = collapse_whitespace(&msg.text);
    truncate_chars(&cleaned, PREVIEW_MAX_CHARS)
}

fn versioned_to_message(row: &Versioned) -> Option<SessionMessage> {
    match &row.entry {
        Entry::Message(message) => {
            if matches!(
                &message.origin,
                Origin::Trigger { name } if name == COMPACTION || name == TRANSIT_SUMMARY
            ) {
                return None;
            }
            let text = markup::strip_hidden_blocks(&message.text);
            if text.trim().is_empty() {
                return None;
            }
            let origin = match &message.origin {
                Origin::Trigger { .. } => "system",
                _ => "user",
            };
            Some(SessionMessage {
                id: message.id.clone(),
                role: "user".to_string(),
                text,
                timestamp_ms: row.ts_ms,
                origin: origin.to_string(),
            })
        }
        Entry::Reply(reply) => {
            if matches!(&reply.origin, Origin::Trigger { name } if name == TRANSIT_SUMMARY) {
                return None;
            }
            let text = markup::strip_hidden_blocks(&reply.text);
            if text.trim().is_empty() {
                return None;
            }
            Some(SessionMessage {
                id: reply.id.clone(),
                role: "assistant".to_string(),
                text,
                timestamp_ms: row.ts_ms,
                origin: "assistant".to_string(),
            })
        }
        Entry::Note(note) => {
            if note.text.trim().is_empty() {
                return None;
            }
            Some(SessionMessage {
                id: note.id.clone(),
                role: "assistant".to_string(),
                text: note.text.clone(),
                timestamp_ms: row.ts_ms,
                origin: "assistant".to_string(),
            })
        }
        Entry::Notice(notice) => {
            if notice.text.trim().is_empty() {
                return None;
            }
            Some(SessionMessage {
                id: notice.id.clone(),
                role: "system".to_string(),
                text: notice.text.clone(),
                timestamp_ms: row.ts_ms,
                origin: "system".to_string(),
            })
        }
        Entry::Imported(imported) => {
            let text = imported.row["text"].as_str().unwrap_or_default();
            if text.trim().is_empty() {
                return None;
            }
            if imported.row["tool_name"]
                .as_str()
                .is_some_and(|name| !name.is_empty())
            {
                return None;
            }
            let raw_role = imported.row["role"].as_str();
            let raw_origin = imported.row["origin"].as_str();
            let (role, origin) = match raw_role {
                Some("user") => ("user", "user"),
                Some("system") => ("system", "system"),
                Some("assistant") if raw_origin == Some("system") => ("system", "system"),
                Some("assistant") => ("assistant", "assistant"),
                _ => return None,
            };
            Some(SessionMessage {
                id: imported.id.clone(),
                role: role.to_string(),
                text: text.to_string(),
                timestamp_ms: row.ts_ms,
                origin: origin.to_string(),
            })
        }
        Entry::Tool(_) | Entry::TurnEnd(_) | Entry::Commentary(_) => None,
    }
}

async fn extract_messages(agent: &AgentHandle) -> Result<Vec<SessionMessage>, ApiError> {
    let mut reversed: Vec<SessionMessage> = Vec::new();
    let mut page = agent
        .tail(EXTRACT_PAGE_SIZE, Which::All)
        .await
        .map_err(ApiError::from)?;
    let mut pages_read = 0usize;
    let mut prev_oldest: Option<String> = None;
    loop {
        pages_read += 1;
        for row in page.entries.iter().rev() {
            if let Some(msg) = versioned_to_message(row) {
                reversed.push(msg);
            }
        }
        if !page.has_more || pages_read >= EXTRACT_MAX_PAGES {
            break;
        }
        let Some(oldest) = page.entries.first().map(|row| row.entry.id().to_string()) else {
            break;
        };
        if prev_oldest.as_deref() == Some(oldest.as_str()) {
            break;
        }
        prev_oldest = Some(oldest.clone());
        match agent
            .before(oldest, EXTRACT_PAGE_SIZE, Which::All)
            .await
            .map_err(ApiError::from)?
        {
            Some(older) if !older.entries.is_empty() => page = older,
            _ => break,
        }
    }
    reversed.reverse();
    Ok(reversed)
}

fn messages_to_transit_said(messages: &[SessionMessage]) -> Vec<TransitSaid> {
    messages
        .iter()
        .filter_map(|msg| match msg.role.as_str() {
            "user" => Some(TransitSaid::new(
                TransitRole::User,
                msg.text.clone(),
                msg.timestamp_ms,
            )),
            "assistant" => Some(TransitSaid::new(
                TransitRole::Assistant,
                msg.text.clone(),
                msg.timestamp_ms,
            )),
            _ => None,
        })
        .collect()
}

/// Deterministic transcript digest used when no external summarizer model is configured,
/// when the agent is bound to an isolated provider, or in offline/scripted test environments.
fn deterministic_digest(messages: &[SessionMessage]) -> String {
    let conversational: Vec<&SessionMessage> = messages
        .iter()
        .filter(|m| m.role == "user" || m.role == "assistant")
        .collect();
    if conversational.is_empty() {
        let preview = derive_preview(messages);
        return if preview.is_empty() {
            "Previous session compacted.".to_string()
        } else {
            format!("Previous session summary: {preview}")
        };
    }

    let user_count = conversational.iter().filter(|m| m.role == "user").count();
    let assistant_count = conversational.len().saturating_sub(user_count);

    let mut lines: Vec<String> = Vec::new();
    lines.push(format!(
        "Compacted from {} previous messages ({} user, {} assistant).",
        conversational.len(),
        user_count,
        assistant_count
    ));

    if let Some(first_user) = conversational.iter().find(|m| m.role == "user") {
        let topic = truncate_chars(&collapse_whitespace(&first_user.text), 260);
        lines.push(format!("- Initial topic: {topic}"));
    }

    // Keep up to the 8 most recent conversational messages (skipping duplicate if already the
    // single initial user message).
    let recent_start = conversational.len().saturating_sub(8);
    let recent = &conversational[recent_start..];
    if !recent.is_empty() {
        lines.push("Recent context:".to_string());
        for msg in recent {
            let speaker = if msg.role == "user" {
                "User"
            } else {
                "Assistant"
            };
            let snippet = truncate_chars(&collapse_whitespace(&msg.text), 360);
            lines.push(format!("- {speaker}: {snippet}"));
        }
    }

    let joined = lines.join("\n");
    truncate_chars(&joined, SUMMARY_DIGEST_MAX_CHARS)
}

async fn produce_compacted_summary(
    app: &App,
    member: &Member,
    messages: &[SessionMessage],
) -> String {
    // Bound agents never send conversation words to Host background LLM summarizers.
    if !member.record.bound() {
        let said = match member.agent.said_so_far(CARRIED_MOST).await {
            Ok(said) if !said.is_empty() => said,
            _ => messages_to_transit_said(messages),
        };
        if let Some(summary) =
            crate::agent_transit::summarize_for_session_compaction(app, &said).await
        {
            return summary;
        }
    }
    deterministic_digest(messages)
}

fn build_compacted_opening(summary: &str) -> String {
    format!(
        "[Clarp: This is a new session continued from compacted context of the previous session. \
         Carry on seamlessly from the summary below. The user's new message follows.]\n\n\
         {summary}\n\n\
         [End of compacted context]"
    )
}

fn build_compacted_notice_row(summary: &str, now_ms: i64) -> ImportedRow {
    let id = format!("session-compacted-{now_ms}");
    let text = format!("Started new session from compacted context\n\n{summary}");
    let row = json!({
        "id": id,
        "role": "system",
        "text": text,
        "timestamp": wire::iso(now_ms),
        "kind": "session_compacted",
        "phase": null,
        "origin": "system",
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
        "audience": clarp_kernel::coordination::USER,
    });
    ImportedRow {
        id,
        ts_ms: now_ms,
        row,
    }
}

fn session_message_to_imported_row(msg: &SessionMessage) -> ImportedRow {
    let (role, origin, phase) = match msg.role.as_str() {
        "user" => ("user", "user", Value::Null),
        "assistant" => ("assistant", "assistant", json!("final")),
        _ => ("system", "system", Value::Null),
    };
    let row = json!({
        "id": msg.id,
        "role": role,
        "text": msg.text,
        "timestamp": wire::iso(msg.timestamp_ms),
        "kind": null,
        "phase": phase,
        "origin": origin,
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
        "audience": clarp_kernel::coordination::USER,
    });
    ImportedRow {
        id: msg.id.clone(),
        ts_ms: msg.timestamp_ms,
        row,
    }
}

fn build_restored_opening(
    messages: &[SessionMessage],
    compacted_summary: Option<&str>,
) -> Option<String> {
    let pairs: Vec<(bool, &str)> = messages
        .iter()
        .filter_map(|msg| match msg.role.as_str() {
            "user" => Some((true, msg.text.as_str())),
            "assistant" => Some((false, msg.text.as_str())),
            _ => None,
        })
        .collect();
    if pairs.is_empty() {
        return compacted_summary
            .filter(|text| !text.trim().is_empty())
            .map(build_compacted_opening);
    }
    let head = compacted_summary
        .filter(|text| !text.trim().is_empty())
        .map(|summary| format!("[Clarp: prior compacted summary]\n{summary}"));
    clarp_kernel::told::carried_opening(
        "this session",
        "the restored session",
        head.as_deref(),
        &pairs,
        clarp_kernel::told::CARRIED_MOST,
    )
}

fn build_entry(
    record: &AgentRecord,
    backend_session: Option<String>,
    messages: &[SessionMessage],
    transition: &str,
    compacted_summary: Option<String>,
    now_ms: i64,
) -> SessionHistoryEntry {
    let started_at_ms = messages.first().map_or(now_ms, |m| m.timestamp_ms);
    let ended_at_ms = messages.last().map_or(started_at_ms, |m| m.timestamp_ms);
    let has_compacted_summary = compacted_summary
        .as_deref()
        .is_some_and(|s| !s.trim().is_empty());
    SessionHistoryEntry {
        history_id: format!("hist-{}", crate::ids::hex(8)),
        title: derive_title(messages),
        preview: derive_preview(messages),
        backend: record.backend.clone(),
        model: record.model.clone(),
        backend_session,
        message_count: messages.len(),
        started_at_ms,
        ended_at_ms,
        archived_at_ms: now_ms,
        transition: transition.to_string(),
        has_compacted_summary,
        compacted_summary: if has_compacted_summary {
            compacted_summary
        } else {
            None
        },
    }
}

// ---- agent lookup, busy check, events -------------------------------------------------------

fn busy_response() -> Response {
    (
        StatusCode::CONFLICT,
        Json(json!({ "ok": false, "error": "agent is busy" })),
    )
        .into_response()
}

fn not_found_response(message: &str) -> Response {
    (
        StatusCode::NOT_FOUND,
        Json(json!({ "ok": false, "error": message })),
    )
        .into_response()
}

fn bad_request_response(message: &str) -> Response {
    (
        StatusCode::BAD_REQUEST,
        Json(json!({ "ok": false, "error": message })),
    )
        .into_response()
}

fn conflict_response(message: &str) -> Response {
    (
        StatusCode::CONFLICT,
        Json(json!({ "ok": false, "error": message })),
    )
        .into_response()
}

fn resolve_agent(app: &App, session: &str) -> Result<Arc<Member>, Box<Response>> {
    let directory = app.fleet.directory();
    if let Some(member) = directory.named(session) {
        if member.record.is_janitor || member.record.is_oracle_internal {
            return Err(Box::new(conflict_response(
                "this agent does not support session history",
            )));
        }
        return Ok(member.clone());
    }
    if directory.janitor(session).is_some() || directory.oracle_internal_named(session).is_some() {
        return Err(Box::new(conflict_response(
            "this agent does not support session history",
        )));
    }
    Err(Box::new(not_found_response("no such agent")))
}

fn is_agent_busy(member: &Member) -> bool {
    if !crate::agent_transit::running_of(&member.record.agent_id).is_null() {
        return true;
    }
    let view = member.agent.view();
    let status = &view.status;
    status.live.is_some() || status.queue_depth > 0 || !status.waiting.is_empty()
}

fn publish_session_changed(
    app: &App,
    record: &AgentRecord,
    conversation_id: &str,
    head_revision: u64,
    now_ms: i64,
) {
    if record.is_oracle_internal {
        return;
    }
    app.hub.publish(
        json!({
            "type": "transcript-updated",
            "agent_id": record.agent_id,
            "session": record.session,
            "head_revision": head_revision,
            "conversation_id": conversation_id,
        }),
        now_ms,
    );
    app.hub.publish(
        json!({
            "type": "agent-status",
            "agent_id": record.agent_id,
            "session": record.session,
            "conversation_id": conversation_id,
            "head_revision": head_revision,
        }),
        now_ms,
    );
    app.hub
        .publish(wire::roster("session-changed", &record.session), now_ms);
    app.hub.availability_moved(&record.agent_id);
}

async fn persist_conversation_id(app: &App, agent_id: &str, conversation_id: &str) {
    match app
        .fleet
        .amend_any(
            agent_id.to_string(),
            Amend::ConversationId(conversation_id.to_string()),
        )
        .await
    {
        Ok(Ok(_)) => {}
        Ok(Err(why)) => app
            .fleet
            .unkept("session-history", &format!("amend refused: {why:?}")),
        Err(why) => app.fleet.unkept("session-history", &why.0),
    }
}

fn parse_new_session_mode(body: &Bytes) -> Result<NewSessionMode, Box<Response>> {
    if body.is_empty() || body.iter().all(u8::is_ascii_whitespace) {
        return Ok(NewSessionMode::Fresh);
    }
    let value: Value = match serde_json::from_slice(body) {
        Ok(value) => value,
        Err(_) => return Err(Box::new(bad_request_response("bad json"))),
    };
    let Some(obj) = value.as_object() else {
        return Err(Box::new(bad_request_response(
            "request body must be a JSON object",
        )));
    };
    match obj.get("mode") {
        None | Some(Value::Null) => Ok(NewSessionMode::Fresh),
        Some(Value::String(mode)) => match mode.trim() {
            "" | "fresh" => Ok(NewSessionMode::Fresh),
            "compacted" => Ok(NewSessionMode::Compacted),
            _ => Err(Box::new(bad_request_response(
                "invalid mode; expected 'fresh' or 'compacted'",
            ))),
        },
        Some(_) => Err(Box::new(bad_request_response("mode must be a string"))),
    }
}

// ---- HTTP handlers --------------------------------------------------------------------------

/// `GET /agents/{session}/sessions`
async fn list_sessions(State(app): State<App>, AxumPath(session): AxumPath<String>) -> Response {
    let member = match resolve_agent(&app, &session) {
        Ok(member) => member,
        Err(resp) => return *resp,
    };
    let record = &member.record;
    let view = member.agent.view();
    let messages = match extract_messages(&member.agent).await {
        Ok(messages) => messages,
        Err(err) => return err.into_response(),
    };
    let started_at_ms = messages
        .first()
        .map_or(record.created_at_ms, |m| m.timestamp_ms);
    let updated_at_ms = messages.last().map_or(started_at_ms, |m| m.timestamp_ms);
    let active = ActiveSessionSummary {
        conversation_id: record.conversation_id.clone(),
        backend: record.backend.clone(),
        model: record.model.clone(),
        backend_session: view.status.backend_session.clone(),
        message_count: messages.len(),
        started_at_ms,
        updated_at_ms,
        preview: derive_preview(&messages),
    };
    let dir = history_dir(&app, &record.agent_id);
    let sessions = match load_index(&dir) {
        Ok(sessions) => sessions,
        Err(why) => {
            return ApiError::new(StatusCode::INTERNAL_SERVER_ERROR, why).into_response();
        }
    };
    Json(json!({
        "session": record.session,
        "agent_id": record.agent_id,
        "active": active,
        "sessions": sessions,
    }))
    .into_response()
}

/// `GET /agents/{session}/sessions/{history_id}`
async fn get_session(
    State(app): State<App>,
    AxumPath((session, history_id)): AxumPath<(String, String)>,
) -> Response {
    let member = match resolve_agent(&app, &session) {
        Ok(member) => member,
        Err(resp) => return *resp,
    };
    if !valid_history_id(&history_id) {
        return not_found_response("session history entry not found");
    }
    let dir = history_dir(&app, &member.record.agent_id);
    let snapshot = match load_snapshot(&dir, &history_id) {
        Ok(Some(snapshot)) => snapshot,
        Ok(None) => return not_found_response("session history entry not found"),
        Err(why) => {
            return ApiError::new(StatusCode::INTERNAL_SERVER_ERROR, why).into_response();
        }
    };
    Json(json!({
        "session": member.record.session,
        "agent_id": member.record.agent_id,
        "entry": snapshot.entry,
        "messages": snapshot.messages,
    }))
    .into_response()
}

/// `POST /agents/{session}/sessions/new`
async fn new_session(
    State(app): State<App>,
    AxumPath(session): AxumPath<String>,
    body: Bytes,
) -> Response {
    let mode = match parse_new_session_mode(&body) {
        Ok(mode) => mode,
        Err(resp) => return *resp,
    };
    let member = match resolve_agent(&app, &session) {
        Ok(member) => member,
        Err(resp) => return *resp,
    };
    if let Err(why) = member.agent.require_here() {
        return ApiError::from(why).into_response();
    }
    let Some(_flight) = InFlightGuard::try_acquire(&member.record.agent_id) else {
        return busy_response();
    };
    if is_agent_busy(&member) {
        return busy_response();
    }
    let lock = agent_lock(&member.record.agent_id);
    let _guard = lock.lock().await;
    if is_agent_busy(&member) {
        return busy_response();
    }

    let messages = match extract_messages(&member.agent).await {
        Ok(messages) => messages,
        Err(err) => return err.into_response(),
    };
    let now_ms = app.clock.now_ms();
    let compacted_summary = if mode == NewSessionMode::Compacted && !messages.is_empty() {
        Some(produce_compacted_summary(&app, &member, &messages).await)
    } else {
        None
    };

    // Re-check after async summarization in case a turn started meanwhile.
    if is_agent_busy(&member) {
        return busy_response();
    }

    let dir = history_dir(&app, &member.record.agent_id);
    let backend_session = member.agent.view().status.backend_session.clone();
    let archived_snapshot = if !messages.is_empty() {
        let entry = build_entry(
            &member.record,
            backend_session,
            &messages,
            mode.as_str(),
            compacted_summary.clone(),
            now_ms,
        );
        let snapshot = SessionSnapshot { entry, messages };
        if let Err(why) = write_snapshot(&dir, &snapshot) {
            return ApiError::new(StatusCode::INTERNAL_SERVER_ERROR, why).into_response();
        }
        Some(snapshot)
    } else {
        None
    };

    let new_conversation_id = crate::ids::uuid();
    let seed = match (&mode, &compacted_summary) {
        (NewSessionMode::Compacted, Some(summary)) => SessionSeed::Compacted {
            opening: build_compacted_opening(summary),
            notice: Some(build_compacted_notice_row(summary, now_ms)),
        },
        _ => SessionSeed::Fresh,
    };

    let rotated = match member
        .agent
        .rotate_session(new_conversation_id.clone(), seed)
        .await
    {
        Ok(Ok(rotated)) => rotated,
        Ok(Err(RotateRefused::Busy)) => {
            if let Some(snapshot) = &archived_snapshot {
                cleanup_file(&snapshot_path(&dir, &snapshot.entry.history_id));
            }
            return busy_response();
        }
        Err(why) => {
            if let Some(snapshot) = &archived_snapshot {
                cleanup_file(&snapshot_path(&dir, &snapshot.entry.history_id));
            }
            return ApiError::from(why).into_response();
        }
    };

    let archived_entry = if let Some(snapshot) = archived_snapshot {
        let mut entries = match load_index(&dir) {
            Ok(entries) => entries,
            Err(why) => {
                eprintln!("clarp-host: session history index load failed: {why}");
                Vec::new()
            }
        };
        entries.push(snapshot.entry.clone());
        if let Err(why) = write_index(&dir, entries) {
            eprintln!("clarp-host: session history index write failed: {why}");
        }
        Some(snapshot.entry)
    } else {
        None
    };

    persist_conversation_id(&app, &member.record.agent_id, &rotated.conversation_id).await;
    publish_session_changed(
        &app,
        &member.record,
        &rotated.conversation_id,
        rotated.head_revision,
        app.clock.now_ms(),
    );

    Json(json!({
        "ok": true,
        "mode": mode.as_str(),
        "conversation_id": rotated.conversation_id,
        "archived_session": archived_entry,
        "compacted_summary": compacted_summary,
    }))
    .into_response()
}

/// `POST /agents/{session}/sessions/{history_id}/restore`
async fn restore_session(
    State(app): State<App>,
    AxumPath((session, history_id)): AxumPath<(String, String)>,
) -> Response {
    let member = match resolve_agent(&app, &session) {
        Ok(member) => member,
        Err(resp) => return *resp,
    };
    if !valid_history_id(&history_id) {
        return not_found_response("session history entry not found");
    }
    if let Err(why) = member.agent.require_here() {
        return ApiError::from(why).into_response();
    }
    let Some(_flight) = InFlightGuard::try_acquire(&member.record.agent_id) else {
        return busy_response();
    };
    if is_agent_busy(&member) {
        return busy_response();
    }
    let lock = agent_lock(&member.record.agent_id);
    let _guard = lock.lock().await;
    if is_agent_busy(&member) {
        return busy_response();
    }

    let dir = history_dir(&app, &member.record.agent_id);
    let target = match load_snapshot(&dir, &history_id) {
        Ok(Some(snapshot)) => snapshot,
        Ok(None) => return not_found_response("session history entry not found"),
        Err(why) => {
            return ApiError::new(StatusCode::INTERNAL_SERVER_ERROR, why).into_response();
        }
    };

    let current_messages = match extract_messages(&member.agent).await {
        Ok(messages) => messages,
        Err(err) => return err.into_response(),
    };
    let now_ms = app.clock.now_ms();
    let current_backend_session = member.agent.view().status.backend_session.clone();
    let archived_current_snapshot = if !current_messages.is_empty() {
        let entry = build_entry(
            &member.record,
            current_backend_session,
            &current_messages,
            "switched",
            None,
            now_ms,
        );
        let snapshot = SessionSnapshot {
            entry,
            messages: current_messages,
        };
        if let Err(why) = write_snapshot(&dir, &snapshot) {
            return ApiError::new(StatusCode::INTERNAL_SERVER_ERROR, why).into_response();
        }
        Some(snapshot)
    } else {
        None
    };

    let restored_rows: Vec<ImportedRow> = target
        .messages
        .iter()
        .map(session_message_to_imported_row)
        .collect();
    let can_resume_native = target.entry.backend == member.record.backend
        && target
            .entry
            .backend_session
            .as_deref()
            .is_some_and(clarp_kernel::native_session_name);
    let (restored_backend_session, restored_opening) = if can_resume_native {
        (target.entry.backend_session.clone(), None)
    } else {
        (
            None,
            build_restored_opening(&target.messages, target.entry.compacted_summary.as_deref()),
        )
    };

    let new_conversation_id = crate::ids::uuid();
    let seed = SessionSeed::Restored {
        rows: restored_rows,
        backend_session: restored_backend_session,
        opening: restored_opening,
    };

    let rotated = match member
        .agent
        .rotate_session(new_conversation_id.clone(), seed)
        .await
    {
        Ok(Ok(rotated)) => rotated,
        Ok(Err(RotateRefused::Busy)) => {
            if let Some(snapshot) = &archived_current_snapshot {
                cleanup_file(&snapshot_path(&dir, &snapshot.entry.history_id));
            }
            return busy_response();
        }
        Err(why) => {
            if let Some(snapshot) = &archived_current_snapshot {
                cleanup_file(&snapshot_path(&dir, &snapshot.entry.history_id));
            }
            return ApiError::from(why).into_response();
        }
    };

    let mut entries = match load_index(&dir) {
        Ok(entries) => entries,
        Err(why) => {
            eprintln!("clarp-host: session history index load failed: {why}");
            Vec::new()
        }
    };
    entries.retain(|entry| entry.history_id != history_id);
    let archived_current = archived_current_snapshot.map(|snapshot| {
        entries.push(snapshot.entry.clone());
        snapshot.entry
    });
    if let Err(why) = write_index(&dir, entries) {
        eprintln!("clarp-host: session history index write failed: {why}");
    }
    cleanup_file(&snapshot_path(&dir, &history_id));

    persist_conversation_id(&app, &member.record.agent_id, &rotated.conversation_id).await;
    publish_session_changed(
        &app,
        &member.record,
        &rotated.conversation_id,
        rotated.head_revision,
        app.clock.now_ms(),
    );

    Json(json!({
        "ok": true,
        "conversation_id": rotated.conversation_id,
        "restored": target.entry,
        "archived_current": archived_current,
    }))
    .into_response()
}

/// `DELETE /agents/{session}/sessions/{history_id}`
async fn delete_session(
    State(app): State<App>,
    AxumPath((session, history_id)): AxumPath<(String, String)>,
) -> Response {
    let member = match resolve_agent(&app, &session) {
        Ok(member) => member,
        Err(resp) => return *resp,
    };
    if !valid_history_id(&history_id) {
        return not_found_response("session history entry not found");
    }
    let lock = agent_lock(&member.record.agent_id);
    let _guard = lock.lock().await;
    let dir = history_dir(&app, &member.record.agent_id);
    let mut entries = match load_index(&dir) {
        Ok(entries) => entries,
        Err(why) => {
            return ApiError::new(StatusCode::INTERNAL_SERVER_ERROR, why).into_response();
        }
    };
    let before = entries.len();
    entries.retain(|entry| entry.history_id != history_id);
    let existed_file = snapshot_path(&dir, &history_id).is_file();
    if entries.len() == before && !existed_file {
        return not_found_response("session history entry not found");
    }
    if let Err(why) = write_index(&dir, entries) {
        return ApiError::new(StatusCode::INTERNAL_SERVER_ERROR, why).into_response();
    }
    cleanup_file(&snapshot_path(&dir, &history_id));
    Json(json!({
        "ok": true,
        "history_id": history_id,
    }))
    .into_response()
}

pub fn routes() -> Router<App> {
    Router::new()
        .route("/agents/{session}/sessions", get(list_sessions))
        .route("/agents/{session}/sessions/new", post(new_session))
        .route(
            "/agents/{session}/sessions/{history_id}",
            get(get_session).delete(delete_session),
        )
        .route(
            "/agents/{session}/sessions/{history_id}/restore",
            post(restore_session),
        )
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;

    fn msg(id: &str, role: &str, text: &str, ts: i64) -> SessionMessage {
        SessionMessage {
            id: id.to_string(),
            role: role.to_string(),
            text: text.to_string(),
            timestamp_ms: ts,
            origin: role.to_string(),
        }
    }

    #[test]
    fn valid_history_id_rejects_traversal_and_malformed_ids() {
        assert!(valid_history_id("hist-0123456789abcdef"));
        assert!(valid_history_id("hist-abc_123-XYZ"));
        assert!(!valid_history_id(""));
        assert!(!valid_history_id("hist-"));
        assert!(!valid_history_id("other-123"));
        assert!(!valid_history_id("hist-../etc/passwd"));
        assert!(!valid_history_id("hist-a/b"));
        assert!(!valid_history_id("hist-a.json"));
    }

    #[test]
    fn truncate_chars_is_utf8_safe_and_bounded() {
        assert_eq!(truncate_chars("hello", 10), "hello");
        assert_eq!(truncate_chars("hello world", 5), "hell\u{2026}");
        let norwegian = "ÆØÅ blåbærsyltetøy og kaffe";
        let cut = truncate_chars(norwegian, 10);
        assert!(cut.chars().count() <= 10);
        assert!(cut.ends_with('\u{2026}'));
    }

    #[test]
    fn derive_title_and_preview_prefer_user_messages() {
        let msgs = vec![
            msg("m1", "system", "System init", 100),
            msg(
                "m2",
                "user",
                "Build contact session history\nwith second line",
                200,
            ),
            msg("m3", "assistant", "Working on it", 300),
            msg("m4", "user", "Add restore endpoint too", 400),
        ];
        assert_eq!(derive_title(&msgs), "Build contact session history");
        assert_eq!(derive_preview(&msgs), "Add restore endpoint too");
    }

    #[test]
    fn deterministic_digest_captures_initial_topic_and_recent_turns() {
        let msgs = vec![
            msg("m1", "user", "Refactor the billing service", 100),
            msg("m2", "assistant", "Updated invoice calculation", 200),
            msg("m3", "user", "Check tax rounding edge cases", 300),
            msg("m4", "assistant", "Verified half-even rounding", 400),
        ];
        let digest = deterministic_digest(&msgs);
        assert!(digest.contains("Refactor the billing service"));
        assert!(digest.contains("Verified half-even rounding"));
        assert!(digest.chars().count() <= SUMMARY_DIGEST_MAX_CHARS);
    }
}
