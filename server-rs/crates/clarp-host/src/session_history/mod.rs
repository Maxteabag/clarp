//! Contact session history and fresh/compacted session rotation (contract 232, feature
//! `contact_session_history`).
//!
//! Every contact keeps a lossless archive of its previous sessions under
//! `<agent_dir>/session-history/` (`index.json` + `<history_id>.json`), written atomically via
//! temp-file + rename. The user can list previous sessions, read a full archived transcript, start
//! a fresh or compacted new session while preserving contact identity/settings/goals/artifacts,
//! restore a previous session losslessly (archiving the current live session first), or delete an
//! archived entry.

mod routes;

pub use routes::routes;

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

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests;
