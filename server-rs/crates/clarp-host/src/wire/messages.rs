//! Conversation row shaping, `GET /log` paging, turn-error explanation, and byte budgeting.

use clarp_actor::Status;
use clarp_actor::conversation::{Page, Versioned};
use clarp_kernel::conversation::{Entry, Notice, ToolCall, ToolStatus, TurnEnd};
use clarp_kernel::coordination;
use clarp_kernel::failures;
use clarp_kernel::tools;
use clarp_kernel::turn::Origin;
use clarp_speech::markup;
use serde_json::{Map, Value, json};

use crate::fleet::AgentRecord;

use super::{conversation_id, iso};

// ---- a conversation --------------------------------------------------------------------------

/// How a turn ended, on the row that closed it. A turn is named by the trace its message was
/// sent under, which is the name the apps already know it by.
pub(super) fn turn_end(end: &TurnEnd) -> Value {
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
pub(super) fn automated_prompt(kind: &str) -> Option<&'static str> {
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
pub(super) fn card(call: &ToolCall) -> Value {
    let mut card = tools::card(&call.name, &call.input, &call.id);
    match call.status {
        ToolStatus::Running => {}
        ToolStatus::Interrupted => card["status"] = json!("interrupted"),
        ToolStatus::Ok | ToolStatus::Error => {
            let came_back = match call.output.as_deref() {
                Some(out) => Value::String(out.to_owned()),
                None => Value::String(String::new()),
            };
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
    let kind = version.entry.automation_kind();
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
        "automated": !kind.is_empty(),
        "automation_kind": kind,
        "sender_agent_id": "",
        "sender_name": "",
        "sender_session": "",
        "reply_to_agent_id": "",
        "reply_to_name": "",
        "reply_to_session": "",
        "audience": coordination::USER,
    });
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
            if let Some(trace_id) = message.trace_id.as_deref().filter(|s| !s.is_empty()) {
                row["trace_id"] = json!(trace_id);
            }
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
            if message.origin.name() != "user" {
                row["origin"] = json!(message.origin.name());
            }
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
            if let Some(trace_id) = reply.trace_id.as_deref().filter(|s| !s.is_empty()) {
                row["trace_id"] = json!(trace_id);
            }
            if reply.origin.name() != "user" {
                row["origin"] = json!(reply.origin.name());
            }
            // An answer to another agent says whom it answers. It never names that agent
            // as its sender: the answer is this agent's own. The name and the session are
            // filled in by whoever knows the fleet ([`reply_to`]).
            if let Origin::Agent { agent_id } = &reply.origin {
                row["reply_to_agent_id"] = json!(agent_id);
            }
            // The tools its message calls, a card each, in the message's order.
            if !version.tools.is_empty() {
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
            }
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
            if let Some(trace_id) = call.trace_id.as_deref().filter(|s| !s.is_empty()) {
                row["trace_id"] = json!(trace_id);
            }
            if call.origin.name() != "user" {
                row["origin"] = json!(call.origin.name());
            }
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
        }
        Entry::Notice(notice)
            if matches!(notice.code.as_str(), Notice::TURN_FAILED | Notice::SYSTEM) =>
        {
            row["origin"] = json!("system");
            row["text"] = json!(notice.text);
            if let Some(trace_id) = notice.trace_id.as_deref().filter(|s| !s.is_empty()) {
                row["trace_id"] = json!(trace_id);
            }
            // The failure's kind (`failure_kind`), as the turn's end has it in `turn.kind`. Not
            // the row's `kind`, which says what sort of row it is.
            if let Some(kind) = &notice.kind {
                row["failure_kind"] = json!(kind);
            }
        }
        Entry::Notice(notice) => {
            row["kind"] = json!("notice");
            row["text"] = json!(notice.text);
            if let Some(trace_id) = notice.trace_id.as_deref().filter(|s| !s.is_empty()) {
                row["trace_id"] = json!(trace_id);
            }
        }
        // What the agent left for its user: an ordinary reply to every app, kind `note`.
        Entry::Note(note) => {
            row["kind"] = json!(clarp_kernel::coordination::NOTE_KIND);
            row["origin"] = json!(clarp_kernel::coordination::NOTE_ORIGIN);
            row["text"] = json!(note.text);
            if let Some(trace_id) = note.trace_id.as_deref().filter(|s| !s.is_empty()) {
                row["trace_id"] = json!(trace_id);
            }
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
    if version.coordination.is_some() {
        let audience = coordination::row_audience(row["kind"].as_str(), Some(coordination::AGENTS));
        if audience != coordination::USER {
            row["audience"] = json!(audience);
        }
    }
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
/// Truncates in place to avoid allocating intermediate `String` buffers.
fn compact_owned(value: Value) -> Value {
    match value {
        Value::String(mut text) => {
            if text.len() <= 240 {
                return Value::String(text);
            }
            let mut indices = text.char_indices();
            if let Some((cut_at, _)) = indices.nth(239)
                && indices.next().is_some()
            {
                text.truncate(cut_at);
                let trimmed = text.trim_end().len();
                text.truncate(trimmed);
                text.push('…');
            }
            Value::String(text)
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
pub(super) fn activity_count(tools: &[Value], cells: &[Value]) -> usize {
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

struct ByteCounter(usize);

impl std::io::Write for ByteCounter {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.0 = self.0.saturating_add(buf.len());
        Ok(buf.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

/// Computes the exact compact JSON byte length of `value` with zero heap allocation.
pub(crate) fn serialized_json_len(value: &Value) -> usize {
    let mut counter = ByteCounter(0);
    if serde_json::to_writer(&mut counter, value).is_ok() {
        counter.0
    } else {
        0
    }
}

fn truncate_large_fields_in_object(obj: &mut Map<String, Value>, keys: &[&str], limit: usize) {
    for &key in keys {
        if let Some(Value::String(text)) = obj.get_mut(key)
            && text.len() > limit
        {
            let end = cut_utf8_bytes(text, limit).len();
            text.truncate(end);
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
        let full_bytes = serialized_json_len(row);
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
            let preview_bytes = serialized_json_len(row);
            sizes.push(if preview_bytes > 0 {
                preview_bytes
            } else {
                full_bytes
            });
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

