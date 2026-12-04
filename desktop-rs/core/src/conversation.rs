//! Transcript state for one agent. Port of the C++ client's `ConversationModel`.
//!
//! Every mutation is recorded as an ordered [`Op`]. The Qt list model keeps a
//! mirror of the rows and replays each op between the matching
//! begin/end notifications, so views never observe a half-applied change and
//! the model never re-enters this state while it is borrowed.

use std::collections::HashMap;
use std::sync::LazyLock;

use chrono::{SecondsFormat, Utc};
use fancy_regex::Regex;
use serde_json::{Value, json};

use crate::json::{self, Object};
pub use crate::list_ops::{ListOp, replay};
use crate::protocol::{Message, describe_subagent_cell};
use crate::tr;

// i18n-screen: chat

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Role {
    MessageId,
    Author,
    Body,
    Timestamp,
    DayLabel,
    Revision,
    Kind,
    ToolName,
    Origin,
    SenderName,
    Pending,
    DeliveryFailed,
    Activity,
    Tools,
    DisplayCells,
    ActivityStatus,
    Automated,
    Category,
    ToolDetailsAvailable,
    ActivityCount,
    SenderAgentId,
    SenderSession,
    ReplyToAgentId,
    ReplyToName,
    ReplyToSession,
    Delivery,
}

#[derive(Debug, Clone, PartialEq)]
pub enum Signal {
    SessionChanged,
    ConversationIdChanged,
    LatestRevisionChanged,
    HasMoreChanged,
    LoadingChanged,
    ErrorChanged,
    VoiceErrorChanged,
    CountChanged,
    RowsAppended { from_current_user: bool },
    RowsPrepended,
    ReplacementRequired,
    DeliveryConfirmed(String),
    /// Bracket one applied log response; whole-transcript listeners defer to
    /// BatchFinished instead of repeating work per row.
    BatchStarted,
    BatchFinished,
}

pub type Op = ListOp<Message, Role, Signal>;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LoadKind {
    Tail,
    Delta,
    Older,
    Replace,
}

const MAX_ACTIVITY_ROWS: usize = 80;

#[derive(Debug, Default)]
pub struct Conversation {
    session: String,
    conversation_id: String,
    latest_revision: i64,
    has_more: bool,
    loading: bool,
    error: String,
    voice_error: String,
    messages: Vec<Message>,
    by_id: HashMap<String, usize>,
    activity_counter: u64,
    ops: Vec<Op>,
    /// The policy the rows were read under (`hidden_coordination`'s echo
    /// `{hidden, source, visibility}`), none for a read without it.
    coordination: Option<Object>,
    /// Rows the Host left out after the newest visible row.
    hidden_after: Option<Object>,
    /// Monotonically bumped on any row mutation; lets callers memoize derived views.
    version: u64,
    /// Monotonically bumped only when durable transcript cache data changes.
    durable_version: u64,
}

/// Owned durable data extracted from a [`Conversation`] for off-thread cache
/// serialization without building intermediate `serde_json::Value` maps on the UI thread.
#[derive(Debug, Clone)]
pub struct CacheData {
    pub conversation_id: String,
    pub turns: Vec<Message>,
    pub latest_revision: i64,
    pub has_more: bool,
    pub coordination: Option<Object>,
    pub hidden_after: Option<Object>,
}

fn is_durable(message: &Message) -> bool {
    !message.activity && !message.pending && message.kind != "live"
}

/// QJsonValue::toString(fallback): the value when it is a string.
fn string_or(object: &Object, key: &str, fallback: &str) -> String {
    object.get(key).and_then(Value::as_str).unwrap_or(fallback).to_owned()
}

fn now_iso() -> String {
    Utc::now().to_rfc3339_opts(SecondsFormat::Millis, true)
}

impl Conversation {
    pub fn new() -> Self {
        Self::default()
    }

    // ---- read side -------------------------------------------------------

    pub fn session(&self) -> &str {
        &self.session
    }
    pub fn conversation_id(&self) -> &str {
        &self.conversation_id
    }
    pub fn latest_revision(&self) -> i64 {
        self.latest_revision
    }
    pub fn has_more(&self) -> bool {
        self.has_more
    }
    pub fn loading(&self) -> bool {
        self.loading
    }
    pub fn error(&self) -> &str {
        &self.error
    }
    pub fn voice_error(&self) -> &str {
        &self.voice_error
    }
    pub fn rows(&self) -> &[Message] {
        &self.messages
    }
    pub fn len(&self) -> usize {
        self.messages.len()
    }
    pub fn is_empty(&self) -> bool {
        self.messages.is_empty()
    }
    pub fn index_of(&self, id: &str) -> Option<usize> {
        self.by_id.get(id).copied()
    }
    /// Monotonically increasing revision of `self.messages` for view memoization.
    pub fn version(&self) -> u64 {
        self.version
    }
    /// Monotonically increasing revision of durable cacheable transcript state.
    pub fn durable_version(&self) -> u64 {
        self.durable_version
    }

    /// Ops recorded since the last call, in the order they must be applied.
    pub fn take_ops(&mut self) -> Vec<Op> {
        std::mem::take(&mut self.ops)
    }

    fn emit(&mut self, signal: Signal) {
        self.ops.push(Op::Signal(signal));
    }

    fn rebuild_index(&mut self) {
        self.by_id = self
            .messages
            .iter()
            .enumerate()
            .filter(|(_, m)| !m.id.is_empty())
            .map(|(row, m)| (m.id.clone(), row))
            .collect();
    }

    /// Rows from `at` on moved by `by`: shift their index entries instead of
    /// rebuilding the whole map (a streamed reply inserts and removes often).
    fn shift_index(&mut self, at: usize, by: isize) {
        for row in self.by_id.values_mut() {
            if *row >= at {
                *row = row.wrapping_add_signed(by);
            }
        }
    }

    fn insert(&mut self, at: usize, rows: Vec<Message>) {
        if rows.iter().any(is_durable) {
            self.durable_version += 1;
        }
        self.version += 1;
        self.ops.push(Op::Insert { at, rows: rows.clone() });
        if at < self.messages.len() {
            self.shift_index(at, rows.len() as isize);
        }
        for (offset, message) in rows.iter().enumerate().filter(|(_, m)| !m.id.is_empty()) {
            self.by_id.insert(message.id.clone(), at + offset);
        }
        self.messages.splice(at..at, rows);
    }

    fn remove(&mut self, at: usize) {
        self.version += 1;
        self.ops.push(Op::Remove { at, count: 1 });
        let removed = self.messages.remove(at);
        if is_durable(&removed) {
            self.durable_version += 1;
        }
        if self.by_id.get(&removed.id) == Some(&at) {
            self.by_id.remove(&removed.id);
        }
        self.shift_index(at + 1, -1);
    }

    fn update(&mut self, row: usize, message: Message, roles: Vec<Role>) {
        if is_durable(&self.messages[row]) || is_durable(&message) {
            self.durable_version += 1;
        }
        self.version += 1;
        self.ops.push(Op::Update { first: row, items: vec![message.clone()], roles });
        self.messages[row] = message;
    }

    fn reset(&mut self, rows: Vec<Message>) {
        self.version += 1;
        self.durable_version += 1;
        self.ops.push(Op::Reset(rows.clone()));
        self.messages = rows;
        self.rebuild_index();
    }

    // ---- write side ------------------------------------------------------

    pub fn open_session(&mut self, session: &str) {
        if self.session == session {
            return;
        }
        self.session = session.to_owned();
        self.conversation_id.clear();
        self.latest_revision = 0;
        self.has_more = false;
        self.error.clear();
        self.set_voice_error("");
        self.reset(Vec::new());
        for signal in [
            Signal::SessionChanged,
            Signal::ConversationIdChanged,
            Signal::LatestRevisionChanged,
            Signal::HasMoreChanged,
            Signal::ErrorChanged,
            Signal::CountChanged,
        ] {
            self.emit(signal);
        }
    }

    pub fn apply_log(&mut self, response: &Object, kind: LoadKind) {
        let next_id = json::string(response, "conversation_id");
        if kind == LoadKind::Delta && json::boolean(response, "replace_required") {
            self.emit(Signal::ReplacementRequired);
            return;
        }
        if !matches!(kind, LoadKind::Tail | LoadKind::Replace)
            && !self.conversation_id.is_empty()
            && !next_id.is_empty()
            && next_id != self.conversation_id
        {
            self.emit(Signal::ReplacementRequired);
            return;
        }

        self.emit(Signal::BatchStarted);
        // Automated rows (a heartbeat, a watcher, a goal check-in) are never
        // drawn: the desktop reads /log without them and has no setting that
        // shows them, so one that comes anyway (a delta, a cached snapshot, a
        // row the Host marked automated later) is left out, and a row held
        // from before it was marked goes.
        let all = response.get("turns").and_then(Value::as_array).map(Vec::as_slice).unwrap_or(&[]);
        let automated = |row: &Object| crate::protocol::automated_row(row);
        let mut marked: std::collections::HashSet<&str> = std::collections::HashSet::new();
        let mut turns: Vec<&Object> = Vec::with_capacity(all.len());
        for object in all.iter().filter_map(Value::as_object) {
            if automated(object) {
                if let Some(id) = object.get("id").and_then(Value::as_str) {
                    marked.insert(id);
                }
            } else {
                turns.push(object);
            }
        }
        if !marked.is_empty() {
            self.remove_where(|message| marked.contains(message.id.as_str()));
        }
        let replaces = kind == LoadKind::Replace
            || (kind == LoadKind::Tail
                && (self.conversation_id.is_empty() || next_id != self.conversation_id));
        if replaces {
            let rows = turns.iter().map(|object| Message::from_json(object)).collect();
            self.replace_rows(rows);
        } else if kind == LoadKind::Older {
            self.prepend_rows(&turns);
        } else {
            self.merge_rows(&turns);
            if kind == LoadKind::Tail {
                self.adopt_tail_order(&turns);
            }
        }

        // Every answer to a read with `coordination` echoes its policy; a
        // tail page or a delta also says what it left out at the end. An
        // older page leaves both as they are.
        if kind != LoadKind::Older {
            if let Some(echo) = response.get("coordination").and_then(Value::as_object) {
                if self.coordination.as_ref() != Some(echo) {
                    self.coordination = Some(echo.clone());
                    self.durable_version += 1;
                }
                let next_hidden = response.get("hidden_after").and_then(Value::as_object);
                if self.hidden_after.as_ref() != next_hidden {
                    self.hidden_after = next_hidden.cloned();
                    self.durable_version += 1;
                }
            } else if replaces && (self.coordination.is_some() || self.hidden_after.is_some()) {
                self.coordination = None;
                self.hidden_after = None;
                self.durable_version += 1;
            }
        }
        if self.conversation_id != next_id {
            self.conversation_id = next_id;
            self.durable_version += 1;
            self.emit(Signal::ConversationIdChanged);
        }
        let response_revision = json::integer(response, "latest_revision");
        let revision =
            if replaces { response_revision } else { self.latest_revision.max(response_revision) };
        if self.latest_revision != revision {
            self.latest_revision = revision;
            self.durable_version += 1;
            self.emit(Signal::LatestRevisionChanged);
        }
        // `has_more` says whether older history exists only on a full or
        // older page. On a delta the Host uses it for a backlog of newer rows
        // beyond the limit, so a delta never changes it (the C++ client let a
        // delta that arrived just after opening a long chat hide "load older").
        let more = if kind == LoadKind::Delta { self.has_more } else { json::boolean(response, "has_more") };
        if self.has_more != more {
            self.has_more = more;
            self.durable_version += 1;
            self.emit(Signal::HasMoreChanged);
        }
        self.set_loading(false);
        self.set_error("");
        self.emit(Signal::BatchFinished);
    }

    /// Durable rows only: activity, pending and live rows are never cached.
    pub fn cache_snapshot(&self) -> Object {
        let turns: Vec<Value> = self
            .messages
            .iter()
            .filter(|m| is_durable(m))
            .map(message_to_json)
            .collect();
        let mut snapshot = json!({
            "conversation_id": self.conversation_id,
            "turns": turns,
            "latest_revision": self.latest_revision,
            "has_more": self.has_more,
        })
        .as_object()
        .cloned()
        .unwrap_or_default();
        // The policy it was read under, so a delta says it (`coordination_read`).
        if let Some(echo) = &self.coordination {
            snapshot.insert("coordination".into(), Value::Object(echo.clone()));
            if let Some(after) = &self.hidden_after {
                snapshot.insert("hidden_after".into(), Value::Object(after.clone()));
            }
        }
        snapshot
    }

    /// Lightweight clone of durable rows for off-thread streaming JSON cache
    /// persistence without constructing `serde_json::Value` maps on the UI thread.
    pub fn cache_data(&self) -> CacheData {
        CacheData {
            conversation_id: self.conversation_id.clone(),
            turns: self.messages.iter().filter(|m| is_durable(m)).cloned().collect(),
            latest_revision: self.latest_revision,
            has_more: self.has_more,
            coordination: self.coordination.clone(),
            hidden_after: self.coordination.as_ref().and_then(|_| self.hidden_after.clone()),
        }
    }

    /// The `coordination` echo the rows were read under.
    pub fn coordination(&self) -> Option<&Object> {
        self.coordination.as_ref()
    }

    /// Rows left out after the newest visible row, if any.
    pub fn hidden_after(&self) -> Option<&Object> {
        self.hidden_after.as_ref()
    }

    pub fn restore_cache_snapshot(&mut self, snapshot: &Object) -> bool {
        if snapshot.is_empty() || !snapshot.get("turns").is_some_and(Value::is_array) {
            return false;
        }
        self.apply_log(snapshot, LoadKind::Tail);
        true
    }

    pub fn add_optimistic(&mut self, client_message_id: &str, text: &str) {
        let message = Message {
            id: format!("u-{client_message_id}"),
            role: "user".into(),
            text: text.to_owned(),
            display_text: text.to_owned(),
            timestamp: now_iso(),
            pending: true,
            sent_here: true,
            ..Message::default()
        };
        let at = self.messages.len();
        self.insert(at, vec![message]);
        self.emit(Signal::CountChanged);
        self.emit(Signal::RowsAppended { from_current_user: true });
    }

    pub fn mark_delivery_failed(&mut self, client_message_id: &str) {
        self.mark_delivery_failed_because(client_message_id, "");
    }

    /// A failed send with the Host's reason, its first line, shown on the
    /// bubble (empty: none, as for a lost connection).
    /// A row the delivery timer already failed takes the Host's late reason;
    /// a confirmed row is never failed again.
    pub fn mark_delivery_failed_because(&mut self, client_message_id: &str, reason: &str) {
        let Some(row) = self.index_of(&format!("u-{client_message_id}")) else { return };
        let late_reason = self.messages[row].delivery_failed && !reason.trim().is_empty();
        if !self.messages[row].pending && !late_reason {
            return;
        }
        let mut message = self.messages[row].clone();
        message.delivery_failed = true;
        message.pending = false;
        message.delivery_error = reason.lines().next().unwrap_or_default().trim().to_owned();
        self.update(row, message, vec![Role::Pending, Role::DeliveryFailed]);
    }

    /// This client's /send was answered 2xx (CLIENT-SEND-500): the only thing
    /// that makes its own row delivered. A sync carrying the row does not,
    /// because the Host saves it before the turn starts.
    pub fn confirm_delivery(&mut self, client_message_id: &str) {
        let Some(row) = self.index_of(&format!("u-{client_message_id}")) else { return };
        if !self.messages[row].pending && !self.messages[row].delivery_failed {
            return;
        }
        let mut message = self.messages[row].clone();
        message.pending = false;
        message.delivery_failed = false;
        message.delivery_error.clear();
        self.update(row, message, vec![Role::Pending, Role::DeliveryFailed]);
        self.emit(Signal::DeliveryConfirmed(client_message_id.to_owned()));
    }

    /// A failed row sent again under its own id, in place: the Host launches a
    /// send it saved but never started exactly once, and answers a started one
    /// without a second turn. Hands back (client id, text) to post.
    pub fn resend_failed(&mut self, message_id: &str) -> Option<(String, String)> {
        let row = self.index_of(message_id).filter(|&row| self.messages[row].delivery_failed)?;
        let client_id = message_id.strip_prefix("u-")?.to_owned();
        let mut message = self.messages[row].clone();
        message.delivery_failed = false;
        message.delivery_error.clear();
        message.pending = true;
        let text = message.text.clone();
        self.update(row, message, vec![Role::Pending, Role::DeliveryFailed]);
        Some((client_id, text))
    }

    /// Remove a failed optimistic row and hand back its text for a resend.
    pub fn take_failed_message_for_retry(&mut self, message_id: &str) -> Option<String> {
        let row = self.index_of(message_id).filter(|&row| self.messages[row].delivery_failed)?;
        let text = self.messages[row].text.clone();
        self.remove(row);
        self.emit(Signal::CountChanged);
        Some(text)
    }

    pub fn apply_activity_event(&mut self, event: &Object) {
        let field = |primary: &str, fallback: &str| string_or(event, primary, &json::string(event, fallback));
        let action = field("activity_action", "action");
        let tool = field("activity_tool", "tool");
        let file_path = field("activity_file_path", "file_path");
        let phase = field("activity_phase", "phase");
        let kind = field("activity_kind", "kind");
        // Session creation is lifecycle metadata, not a tool performed for a
        // user turn. Rendering it invites the explainer to invent a task.
        if kind == "spawned" || phase == "spawned" {
            return;
        }
        let label = [&action, &phase, &tool, &kind]
            .into_iter()
            .find(|c| !c.is_empty())
            .cloned()
            .unwrap_or_default();
        let mut summary = field("activity_summary", "summary");
        if summary.is_empty() {
            summary = tool.clone();
        }
        if label.is_empty() && summary.is_empty() {
            return;
        }
        let mut status = field("activity_status", "status");
        if status.is_empty() {
            let state = json::string(event, "state");
            status = if matches!(state.as_str(), "thinking" | "tool" | "compacting") {
                "running".into()
            } else {
                "ok".into()
            };
        }
        let match_key = format!("{action}|{tool}|{file_path}");

        for row in (0..self.messages.len()).rev() {
            let existing = &self.messages[row];
            if !existing.activity || existing.activity_match_key != match_key {
                continue;
            }
            let existing_running = existing.activity_status == "running";
            if status == "running" && !existing_running {
                continue;
            }
            if status != "running" && !existing_running {
                return;
            }
            let mut message = existing.clone();
            message.activity_status = status;
            if !label.is_empty() {
                message.tool_name = label;
            }
            if !summary.is_empty() {
                message.text = summary.clone();
                message.display_text = summary;
            }
            self.update(row, message, vec![Role::Body, Role::ToolName, Role::ActivityStatus]);
            return;
        }

        self.activity_counter += 1;
        let message = Message {
            id: format!("activity:{}:{}", self.session, self.activity_counter),
            role: "activity".into(),
            activity: true,
            kind,
            tool_name: label,
            text: summary.clone(),
            display_text: summary,
            activity_status: status,
            activity_match_key: match_key,
            timestamp: now_iso(),
            ..Message::default()
        };
        let at = self.messages.len();
        self.insert(at, vec![message]);
        self.emit(Signal::CountChanged);
        self.emit(Signal::RowsAppended { from_current_user: false });

        let mut overflow = self.messages.iter().filter(|m| m.activity).count().saturating_sub(MAX_ACTIVITY_ROWS);
        let mut row = 0;
        while row < self.messages.len() && overflow > 0 {
            if !self.messages[row].activity {
                row += 1;
                continue;
            }
            self.remove(row);
            overflow -= 1;
            self.emit(Signal::CountChanged);
        }
    }

    pub fn apply_tool_details(&mut self, message_id: &str, details: &Object) -> bool {
        let Some(row) = self.index_of(message_id) else { return false };
        let mut message = self.messages[row].clone();
        message.tools = json::array(details, "tools");
        message.display_cells = json::array(details, "display_cells");
        message.tool_details_available = false;
        self.update(row, message, vec![Role::Tools, Role::DisplayCells, Role::ToolDetailsAvailable]);
        true
    }

    pub fn clear_activity(&mut self) {
        self.remove_where(|m| m.activity);
    }

    pub fn show_transient_thinking(&mut self, _persona: &str) {
        let event = json!({
            "activity_status": "running",
            "activity_action": "thinking",
            // i18n: chat, working indicator shown at once after the user sends, before the Host reports (verb, ongoing)
            "activity_summary": tr!("Working"),
        });
        self.apply_activity_event(event.as_object().expect("literal object"));
    }

    pub fn clear_running_activity(&mut self) {
        self.remove_where(|m| m.activity && m.activity_status == "running");
    }

    fn remove_where(&mut self, predicate: impl Fn(&Message) -> bool) {
        for row in (0..self.messages.len()).rev() {
            if predicate(&self.messages[row]) {
                self.remove(row);
                self.emit(Signal::CountChanged);
            }
        }
    }

    pub fn set_loading(&mut self, loading: bool) {
        if self.loading != loading {
            self.loading = loading;
            self.emit(Signal::LoadingChanged);
        }
    }

    pub fn set_error(&mut self, error: &str) {
        if self.error != error {
            self.error = error.to_owned();
            self.emit(Signal::ErrorChanged);
        }
    }

    pub fn set_voice_error(&mut self, error: &str) {
        if self.voice_error != error {
            self.voice_error = error.to_owned();
            self.emit(Signal::VoiceErrorChanged);
        }
    }

    // ---- merging ---------------------------------------------------------

    fn replace_rows(&mut self, mut rows: Vec<Message>) {
        // This client's unconfirmed sends survive an authoritative
        // replacement, in the order they were sent. A new row with the same
        // id as an unconfirmed or failed send takes its place but keeps its
        // pending/failed flags: only the /send answer confirms it
        // (CLIENT-SEND-500).
        let mut optimistic: Vec<Message> =
            self.messages.iter().filter(|m| m.pending || m.delivery_failed || m.sent_here).cloned().collect();
        for message in rows.iter_mut() {
            // F4: a reload that omits a send's receipt (unknown) keeps its last state.
            if message.send_state.is_empty()
                && let Some(row) = self.index_of(&message.id) {
                    message.send_state = self.messages[row].send_state.clone();
                }
            if let Some(at) = optimistic.iter().position(|local| local.id == message.id) {
                let local = optimistic.remove(at);
                message.pending = local.pending;
                message.delivery_failed = local.delivery_failed;
                message.delivery_error = local.delivery_error;
            }
        }
        // A failed send the new rows do not carry goes with the replaced
        // chat, as before; an unconfirmed one stays at the end, and so does a
        // delivered one the Host has not sent back yet (a message steered into
        // a running turn comes back when the turn reads it).
        optimistic.retain(|local| local.pending || (local.sent_here && !local.delivery_failed));
        rows.extend(optimistic);
        self.reset(rows);
        self.emit(Signal::CountChanged);
        self.drop_superseded_live_turns();
    }

    fn merge_rows(&mut self, rows: &[&Object]) {
        let mut inserted = false;
        let mut appended = false;
        for object in rows {
            let incoming = Message::from_json(object);
            if incoming.id.is_empty() {
                continue;
            }
            if let Some(existing) = self.index_of(&incoming.id) {
                let previous = &self.messages[existing];
                if previous.revision > incoming.revision && incoming.revision != 0 {
                    continue;
                }
                // This client's own send keeps its pending/failed flags: a sync
                // updates the content, the /send answer confirms it.
                let mut incoming = incoming;
                incoming.pending = previous.pending;
                incoming.delivery_failed = previous.delivery_failed || incoming.delivery_failed;
                incoming.delivery_error = previous.delivery_error.clone();
                // F4: a read that omits the receipt (unknown) keeps the last state.
                if incoming.send_state.is_empty() {
                    incoming.send_state = previous.send_state.clone();
                }
                if previous == &incoming {
                    continue;
                }
                let roles = changed_roles(previous, &incoming);
                self.update(existing, incoming, roles);
                continue;
            }
            let at = self.insertion_row(&incoming);
            appended |= at == self.messages.len();
            inserted = true;
            self.insert(at, vec![incoming]);
        }
        if inserted {
            self.emit(Signal::CountChanged);
            if appended {
                self.emit(Signal::RowsAppended { from_current_user: false });
            }
            self.clear_running_activity();
        }
        self.drop_superseded_live_turns();
    }

    /// A new durable row goes after the live row it finalises (not one
    /// written before that row began), before any optimistic/failed/live
    /// tail, and before a row with a higher revision.
    fn insertion_row(&self, incoming: &Message) -> usize {
        for (row, candidate) in self.messages.iter().enumerate() {
            if candidate.kind == "live"
                && incoming.role == "assistant"
                && incoming.kind != "live"
                && (candidate.revision == 0 || incoming.revision >= candidate.revision)
                && !written_after(candidate, incoming)
            {
                return row + 1;
            }
            // A live row is the newest row while it streams, unless the
            // incoming one was written after it began (the next message
            // once the turn settled): that one goes below it.
            if candidate.kind == "live" && written_after(incoming, candidate) {
                continue;
            }
            // A send that never filed stays where it was written: a row the
            // Host wrote after it goes below it. (It used to pull every later
            // Host row above it, under every message sent after it.)
            if candidate.delivery_failed && written_after(incoming, candidate) {
                continue;
            }
            // An unconfirmed send the Host already carries (it has a
            // revision) is a Host row here: its answer goes below it.
            if (candidate.pending && candidate.revision == 0) || candidate.delivery_failed || candidate.kind == "live" {
                return row;
            }
            if incoming.revision > 0 && candidate.revision > incoming.revision {
                return row;
            }
        }
        self.messages.len()
    }

    /// A tail load of the same chat is the Host's order for its newest rows.
    /// Rows that drifted from it (a cached chat restored out of order) go
    /// back: the tail's rows take the Host's order in the places they hold,
    /// and the chat's other durable rows with a time (older history, failed
    /// sends) go by their time among them. A row without a time, and local
    /// rows still on their way (unconfirmed sends, streaming and activity
    /// rows), keep their place. Nothing is reset when nothing moves.
    fn adopt_tail_order(&mut self, turns: &[&Object]) {
        let tail: Vec<&str> = turns.iter().filter_map(|t| t.get("id").and_then(Value::as_str)).filter(|id| !id.is_empty()).collect();
        if tail.is_empty() {
            return;
        }
        let in_tail: std::collections::HashSet<&str> = tail.iter().copied().collect();
        // Compute the desired permutation by index without cloning any `Message`.
        let mut host = tail.iter().filter_map(|id| self.index_of(id));
        let ordered: Vec<usize> = self
            .messages
            .iter()
            .enumerate()
            .map(|(i, m)| if in_tail.contains(m.id.as_str()) { host.next().unwrap_or(i) } else { i })
            .collect();
        // Precompute timestamps once per row instead of re-parsing inside O(M*N) scans.
        let row_ms: Vec<Option<i64>> = self.messages.iter().map(|m| crate::time_format::epoch_ms(&m.timestamp)).collect();
        let transient = |i: usize| {
            let m = &self.messages[i];
            m.pending || m.activity || m.kind == "live"
        };
        let movable = |i: usize| !in_tail.contains(self.messages[i].id.as_str()) && !transient(i) && row_ms[i].is_some();
        let mut kept: Vec<usize> = Vec::with_capacity(ordered.len());
        let mut moving: Vec<usize> = Vec::new();
        for idx in ordered {
            if movable(idx) {
                moving.push(idx);
            } else {
                kept.push(idx);
            }
        }
        for idx in moving {
            let at = row_ms[idx];
            let place = kept
                .iter()
                .position(|&r| !transient(r) && row_ms[r].is_some_and(|t| Some(t) > at))
                .unwrap_or_else(|| kept.iter().rposition(|&r| !transient(r)).map_or(0, |i| i + 1));
            kept.insert(place, idx);
        }
        if kept.iter().enumerate().all(|(i, &idx)| i == idx) {
            return;
        }
        let rebuilt: Vec<Message> = kept.into_iter().map(|idx| self.messages[idx].clone()).collect();
        self.reset(rebuilt);
        self.emit(Signal::CountChanged);
    }

    fn prepend_rows(&mut self, rows: &[&Object]) {
        let mut older: Vec<Message> = Vec::new();
        for object in rows {
            let incoming = Message::from_json(object);
            if incoming.id.is_empty() || self.by_id.contains_key(&incoming.id) {
                continue;
            }
            older.push(incoming);
        }
        if older.is_empty() {
            return;
        }
        self.insert(0, older);
        self.emit(Signal::CountChanged);
        self.emit(Signal::RowsPrepended);
    }

    fn drop_superseded_live_turns(&mut self) {
        static TAGS: LazyLock<Regex> = LazyLock::new(|| Regex::new("<[^>]+>").expect("pattern"));
        let normalized = |text: &str| {
            crate::text::simplified(&TAGS.replace_all(text, ""))
        };
        let mut row = self.messages.len();
        while row > 0 {
            row -= 1;
            let message = &self.messages[row];
            if message.role != "assistant" || message.kind != "live" {
                continue;
            }
            let live = normalized(&message.text);
            let mut covered = false;
            // Prefer the protocol correlation id. Older Hosts did not send it
            // on live rows, so the fallback is deliberately narrow: only the
            // next durable assistant row in this turn may supersede it.
            for candidate in &self.messages[row + 1..] {
                if candidate.activity {
                    continue;
                }
                if candidate.role == "user" || candidate.kind == "live" {
                    break;
                }
                if candidate.role != "assistant" {
                    continue;
                }
                let correlated = message.trace_id.is_empty()
                    || candidate.trace_id.is_empty()
                    || message.trace_id == candidate.trace_id;
                let final_text = normalized(&candidate.text);
                covered = correlated
                    && !live.is_empty()
                    && !final_text.is_empty()
                    && (final_text.starts_with(&live) || live.starts_with(&final_text));
                break;
            }
            if covered {
                self.remove(row);
                self.emit(Signal::CountChanged);
            }
        }
    }
}

/// Both rows carry Host times and `later`'s is after `earlier`'s.
fn written_after(later: &Message, earlier: &Message) -> bool {
    let ms = |m: &Message| crate::time_format::epoch_ms(&m.timestamp);
    matches!((ms(later), ms(earlier)), (Some(a), Some(b)) if a > b)
}

fn changed_roles(previous: &Message, incoming: &Message) -> Vec<Role> {
    let mut roles = Vec::new();
    let mut check = |changed: bool, role: Role| {
        if changed {
            roles.push(role);
        }
    };
    check(previous.role != incoming.role, Role::Author);
    check(previous.display_text != incoming.display_text, Role::Body);
    check(previous.timestamp != incoming.timestamp, Role::Timestamp);
    check(previous.revision != incoming.revision, Role::Revision);
    check(previous.kind != incoming.kind, Role::Kind);
    check(previous.tool_name != incoming.tool_name, Role::ToolName);
    check(previous.origin != incoming.origin, Role::Origin);
    check(previous.sender_name != incoming.sender_name, Role::SenderName);
    check(previous.sender_agent_id != incoming.sender_agent_id, Role::SenderAgentId);
    check(previous.sender_session != incoming.sender_session, Role::SenderSession);
    check(previous.reply_to_agent_id != incoming.reply_to_agent_id, Role::ReplyToAgentId);
    check(previous.reply_to_name != incoming.reply_to_name, Role::ReplyToName);
    check(previous.reply_to_session != incoming.reply_to_session, Role::ReplyToSession);
    check(previous.delivery != incoming.delivery, Role::Delivery);
    check(previous.pending != incoming.pending, Role::Pending);
    check(previous.delivery_failed != incoming.delivery_failed
        || previous.delivery_error != incoming.delivery_error
        || previous.send_state != incoming.send_state, Role::DeliveryFailed);
    check(previous.activity != incoming.activity, Role::Activity);
    check(previous.tools != incoming.tools, Role::Tools);
    check(previous.display_cells != incoming.display_cells, Role::DisplayCells);
    check(previous.activity_status != incoming.activity_status, Role::ActivityStatus);
    check(previous.automated != incoming.automated, Role::Automated);
    check(previous.category != incoming.category, Role::Category);
    check(previous.tool_details_available != incoming.tool_details_available, Role::ToolDetailsAvailable);
    // A turn's anchor arrives again as conversation once the turn ends.
    check(previous.revision == incoming.revision && (previous.view != incoming.view || previous.session_rows != incoming.session_rows), Role::Revision);
    check(previous.activity_count != incoming.activity_count, Role::ActivityCount);
    check(previous.timestamp != incoming.timestamp, Role::DayLabel);
    roles
}

/// The cached/wire shape of a row.
pub fn message_to_json(message: &Message) -> Value {
    json!({
        "id": message.id, "role": message.role, "text": message.text,
        "timestamp": message.timestamp, "revision": message.revision, "kind": message.kind,
        "tool_name": message.tool_name, "origin": message.origin,
        "sender_name": message.sender_name, "sender_agent_id": message.sender_agent_id,
        "sender_session": message.sender_session, "reply_to_agent_id": message.reply_to_agent_id,
        "reply_to_name": message.reply_to_name, "reply_to_session": message.reply_to_session,
        "delivery": message.delivery, "trace_id": message.trace_id, "category": message.category,
        "automated": message.automated, "activity_count": message.activity_count, "failure_kind": message.failure_kind,
        "tool_details_available": message.tool_details_available,
        "delivery_failed": message.delivery_failed, "tools": message.tools,
        "display_cells": message.display_cells, "hidden_before": message.hidden_before,
        "view": message.view, "session_rows": message.session_rows,
    })
}

/// Display cells as the transcript sees them: sub-agent cells gain a derived
/// `_subagent` summary on the way out, so caches keep the Host's shape.
pub fn presented_display_cells(message: &Message) -> Vec<Value> {
    message
        .display_cells
        .iter()
        .map(|cell| {
            let Some(object) = cell.as_object() else { return cell.clone() };
            let summary = describe_subagent_cell(object);
            if summary.is_empty() {
                return cell.clone();
            }
            let mut object = object.clone();
            object.insert("_subagent".into(), Value::Object(summary));
            Value::Object(object)
        })
        .collect()
}

#[cfg(test)]
mod version_tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn durable_version_skips_unchanged_deltas_and_transient_activity() {
        let mut c = Conversation::new();
        c.open_session("rachel");
        let tail = json!({
            "conversation_id": "c-1",
            "latest_revision": 2,
            "has_more": false,
            "turns": [
                {"id": "m1", "role": "user", "text": "hi", "revision": 1, "timestamp": "2026-11-25T10:00:00Z"},
                {"id": "m2", "role": "assistant", "text": "hello", "revision": 2, "timestamp": "2026-11-25T10:00:01Z"}
            ]
        });
        c.apply_log(tail.as_object().unwrap(), LoadKind::Tail);
        let v_after_tail = c.version();
        let dv_after_tail = c.durable_version();

        // Empty delta with same revision must not bump durable_version or version.
        let empty_delta = json!({"conversation_id": "c-1", "latest_revision": 2, "turns": []});
        c.apply_log(empty_delta.as_object().unwrap(), LoadKind::Delta);
        assert_eq!(c.version(), v_after_tail);
        assert_eq!(c.durable_version(), dv_after_tail);

        // Identical row re-delivered in tail must not bump version or durable_version.
        c.apply_log(tail.as_object().unwrap(), LoadKind::Tail);
        assert_eq!(c.version(), v_after_tail);
        assert_eq!(c.durable_version(), dv_after_tail);

        // Transient activity bumps version (for presentation) but not durable_version.
        c.show_transient_thinking("Rachel");
        assert!(c.version() > v_after_tail);
        assert_eq!(c.durable_version(), dv_after_tail);
    }
}
