use std::collections::{HashMap, HashSet};

use serde_json::{Value, json};

use super::{
    Fields, Hub, READ_ROWS_KEPT, STEER, TEXT_PACE_MS, View, idle, text_of, truthy, unsettled,
    whole_of,
};
use crate::tools;

impl Hub {
    pub fn new(epoch: &str, agent_id: &str, session: &str) -> Self {
        Self {
            epoch: epoch.to_string(),
            agent_id: agent_id.to_string(),
            session: session.to_string(),
            conv: String::new(),
            begun: false,
            view: View::new(),
            pending_text: HashMap::new(),
            pending_output: HashMap::new(),
            order: Vec::new(),
            due_ms: None,
            ordinal: 0,
            explore_group: None,
            account_wait: None,
            provider_retry: None,
            grows: false,
            pending: None,
            last_words: None,
            read_seen: HashSet::new(),
        }
    }

    /// A hub whose messages only grow into answers, as the conversation's rows do (issue
    /// 771): what a client was shown as an answer never turns into narration. A message
    /// streams as `commentary` and becomes `final` when the turn decides it is an answer:
    /// other words come after it with no work between ([`Hub::close_answer`]), a message is
    /// read into the turn ([`Hub::close_answers`]), or the turn ends with it as its newest
    /// words. A tool, or a plan that changes, after it leaves it narration.
    pub fn growing(mut self) -> Self {
        self.grows = true;
        self
    }

    // --- reads ---

    /// When [`Hub::fire`] is to be called at the latest: something is held back until then.
    pub fn due_ms(&self) -> Option<i64> {
        self.due_ms
    }

    pub fn has_open_turn(&self) -> bool {
        self.current_turn_id().is_some()
    }

    /// The running turn's id.
    pub fn current_turn_id(&self) -> Option<&str> {
        let turn = self.view.turn.as_ref().filter(|_| self.begun)?;
        (text_of(turn.get("status").unwrap_or(&Value::Null)) == "running")
            .then(|| text_of(turn.get("turn_id").unwrap_or(&Value::Null)))
    }

    pub fn has_item(&self, id: &str) -> bool {
        self.begun && self.view.items.contains_key(id)
    }

    /// The status line as it stands, for a list of agents. `None` before the first turn.
    pub fn activity(&self) -> Option<&Value> {
        self.begun.then_some(&self.view.activity)
    }

    /// The turn that is shown, open or the last one. `None` before the first turn.
    pub fn turn(&self) -> Option<&Fields> {
        self.view.turn.as_ref().filter(|_| self.begun)
    }

    /// The number of the last event sent.
    pub fn lseq(&self) -> i64 {
        self.view.lseq.unwrap_or(0)
    }

    /// Numbers the next event so that a client that holds `lseq` or anything below it sees a
    /// gap and asks for the snapshot. For an agent whose clients are shown another hub's turn
    /// from now on (its conversation fork, issue 718): the events of the two never interleave
    /// as if they were one stream.
    pub fn continue_after(&mut self, lseq: i64) {
        let next = self.lseq().max(lseq.saturating_add(1));
        self.view.lseq = Some(next);
    }

    /// Sends one operation of a kind the reducer leaves alone (`View::apply_op`): for what a
    /// client that knows it draws beside the turn, in order with the turn's own events.
    /// Nothing before the first turn.
    pub fn tell(&mut self, op: Value, now: i64) -> Vec<Value> {
        let mut out = Vec::new();
        if !self.begun {
            return out;
        }
        self.flush(now, &mut out);
        self.emit(vec![op], (false, ""), now, &mut out);
        out
    }

    /// Everything held, as `GET /live` answers it, and the events that sending what was held
    /// back made. `None` before the first turn: there is no conversation to show.
    pub fn snapshot(&mut self, now: i64) -> Option<(Value, Vec<Value>)> {
        if !self.begun {
            return None;
        }
        let mut out = Vec::new();
        self.flush(now, &mut out);
        let items: Vec<Value> = self.view.items().into_iter().cloned().collect();
        let snapshot = json!({
            "conv": self.conv, "session": self.session, "agent_id": self.agent_id,
            "epoch": self.epoch, "lseq": self.view.lseq.unwrap_or(0), "server_now_ms": now,
            "activity": self.view.activity,
            "turn": self.view.turn.clone().map_or(Value::Null, Value::Object),
            "items": items,
        });
        Some((snapshot, out))
    }

    // --- turns ---

    /// A turn begins. A turn that never settled is ended first, interrupted. The same turn
    /// begun again while it runs changes nothing. `audience` is whom it is for
    /// (`coordination::AGENTS` for a turn that answers another agent, else `USER`), as the
    /// Host decided it at the turn's message.
    pub fn begin_turn(
        &mut self,
        session: &str,
        conv: &str,
        turn_id: &str,
        started_at_ms: Option<i64>,
        audience: &str,
        now: i64,
    ) -> Vec<Value> {
        let mut out = Vec::new();
        if !self.begun || self.conv != conv {
            // Another conversation: its events count from one again.
            let epoch = self.epoch.clone();
            let agent_id = self.agent_id.clone();
            let grows = self.grows;
            *self = Self::new(&epoch, &agent_id, session);
            self.grows = grows;
            self.view.apply_snapshot(&json!({
                "epoch": self.epoch, "lseq": 0, "activity": idle(), "turn": null, "items": [],
            }));
            self.conv = conv.to_string();
            self.begun = true;
        }
        if !session.is_empty() {
            self.session = session.to_string();
        }
        let running = self.current_turn_id().map(str::to_string);
        if running.as_deref() == Some(turn_id) {
            return out;
        }
        // The turn that never settled ends first, and decides its newest words as its end does.
        if running.is_some() {
            self.end(("interrupted", None), None, now, &mut out);
        }
        self.pending = None;
        self.last_words = None;
        self.read_seen.clear();
        self.flush(now, &mut out);
        self.explore_group = None;
        self.account_wait = None;
        self.provider_retry = None;
        let started = started_at_ms.filter(|at| *at != 0).unwrap_or(now);
        let turn = json!({
            "turn_id": turn_id, "status": "running", "started_at_ms": started,
            "ended_at_ms": null, "worked_ms": null, "tool_count": 0, "audience": audience,
        });
        let op = json!({"op": "turn", "conv": self.conv, "turn": turn});
        self.emit(vec![op], (true, ""), now, &mut out);
        out
    }

    /// A user stepped into a running coordination turn. Keep its identity and state intact.
    pub fn set_turn_audience(&mut self, audience: &str, now: i64) -> Vec<Value> {
        let mut out = Vec::new();
        if self.has_open_turn()
            && self
                .view
                .turn
                .as_ref()
                .is_some_and(|turn| turn.get("audience").and_then(Value::as_str) != Some(audience))
            && let Some(mut turn) = self.view.turn.clone()
        {
            turn.insert("audience".to_owned(), json!(audience));
            let op = json!({"op": "turn", "conv": self.conv, "turn": turn});
            self.emit(vec![op], (false, ""), now, &mut out);
        }
        out
    }

    /// Whether a message of the owner's sent now would be read into the running turn rather
    /// than wait until it is done (issue 867): the turn carries it as `steerable` once it is
    /// true, and is told again whenever it changes. A turn that never said it is not.
    pub fn set_turn_steerable(&mut self, steerable: bool, now: i64) -> Vec<Value> {
        let mut out = Vec::new();
        if self.has_open_turn()
            && self.view.turn.as_ref().is_some_and(|turn| {
                turn.get("steerable")
                    .and_then(Value::as_bool)
                    .unwrap_or(false)
                    != steerable
            })
            && let Some(mut turn) = self.view.turn.clone()
        {
            turn.insert("steerable".to_owned(), json!(steerable));
            let op = json!({"op": "turn", "conv": self.conv, "turn": turn});
            self.emit(vec![op], (false, ""), now, &mut out);
        }
        out
    }

    /// Messages were read into the running turn (`rows`: their rows' ids, in the order they were
    /// read): steered into it, or read with its own at its start. The turn carries them as
    /// `read_rows`, oldest first, so a client puts the turn's working line after the last of
    /// them (issue 808). It keeps the newest [`READ_ROWS_KEPT`]; where older ones were left out,
    /// `read_rows_more` is true. Told again only when the list grows.
    pub fn read_rows(&mut self, rows: &[String], now: i64) -> Vec<Value> {
        let rows: Vec<(String, &str)> = rows.iter().map(|row| (row.clone(), STEER)).collect();
        self.read_rows_at(&rows, now)
    }

    /// As [`Hub::read_rows`], with how each row was read: [`READ_AT_START`], with the turn's own
    /// message in the prompt it started with, or [`STEER`], into its process as it ran. The
    /// turn carries the words as `read_rows_at`, one for each of its `read_rows`, in the same
    /// order (issue 859): a client splits the turn's work at a steer only, as the row's own
    /// `read_into.at` tells it in the history. A list beside the other, so an app that reads
    /// `read_rows` as names reads them as before.
    pub fn read_rows_at(&mut self, rows: &[(String, &str)], now: i64) -> Vec<Value> {
        let mut out = Vec::new();
        if !self.open(None) {
            return out;
        }
        let Some(mut turn) = self.view.turn.clone() else {
            return out;
        };
        let mut read: Vec<Value> = turn
            .get("read_rows")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        let mut at: Vec<Value> = turn
            .get("read_rows_at")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        // The two lists always have one length; a list from before is read as steers.
        at.resize(read.len(), json!(STEER));
        let before = read.len();
        // A row the turn read before is not read again, also one the list no longer holds: told
        // the whole list again (a second show, a replay), the newest stays last.
        for (row, how) in rows.iter().filter(|(row, _)| !row.is_empty()) {
            if self.read_seen.insert(row.clone()) {
                read.push(json!(row));
                at.push(json!(how));
            }
        }
        if read.len() == before {
            return out;
        }
        // Only the newest are needed to place the working line: a turn the user keeps writing
        // into for hours would otherwise grow every op of its turn without end.
        if read.len() > READ_ROWS_KEPT {
            read.drain(..read.len() - READ_ROWS_KEPT);
            at.drain(..at.len() - READ_ROWS_KEPT);
            turn.insert("read_rows_more".to_string(), json!(true));
        }
        turn.insert("read_rows".to_string(), Value::Array(read));
        turn.insert("read_rows_at".to_string(), Value::Array(at));
        self.flush(now, &mut out);
        let op = json!({"op": "turn", "conv": self.conv, "turn": turn});
        self.emit(vec![op], (false, ""), now, &mut out);
        out
    }

    /// The turn ended: `completed`, `failed` or `interrupted`. What still ran is settled
    /// with it. A turn that failed says why (`error`: reason, message, the provider's words).
    pub fn end_turn(&mut self, status: &str, error: Option<&Value>, now: i64) -> Vec<Value> {
        let mut out = Vec::new();
        self.end((status, error), None, now, &mut out);
        out
    }

    /// The turn ended, and its conversation kept this many tool calls: the turn says that
    /// count, whatever it counted of the calls it was shown begin (issue 801).
    pub fn end_turn_kept(
        &mut self,
        status: &str,
        error: Option<&Value>,
        kept_tools: Option<u64>,
        now: i64,
    ) -> Vec<Value> {
        let mut out = Vec::new();
        self.end((status, error), kept_tools, now, &mut out);
        out
    }

    fn end(
        &mut self,
        how: (&str, Option<&Value>),
        kept_tools: Option<u64>,
        now: i64,
        out: &mut Vec<Value>,
    ) {
        let (status, error) = how;
        if !self.open(None) {
            return;
        }
        self.flush(now, out);
        // The turn's newest words since its last answer are its answer at its end, as the
        // conversation settles it.
        if let Some(words) = self.last_words.take() {
            self.promote(&[words], now, out);
        }
        self.pending = None;
        let settle = if status == "completed" {
            "completed"
        } else {
            "interrupted"
        };
        let mut ops: Vec<Value> = self
            .view
            .items()
            .into_iter()
            .filter(|item| unsettled(item))
            .map(|item| self.done_op(item, settle, now, None))
            .collect();
        let held = self.view.turn.clone().unwrap_or_default();
        let started = held
            .get("started_at_ms")
            .map(whole_of)
            .filter(|at| *at != 0)
            .unwrap_or(now);
        let mut turn: Fields = held.into_iter().filter(|(key, _)| key != "error").collect();
        turn.insert("status".to_string(), json!(status));
        turn.insert("ended_at_ms".to_string(), json!(now));
        turn.insert("worked_ms".to_string(), json!(now - started));
        if let Some(kept) = kept_tools {
            turn.insert("tool_count".to_string(), json!(kept));
        }
        if let Some(error) = error.filter(|error| status == "failed" && truthy(error)) {
            turn.insert("error".to_string(), error.clone());
        }
        ops.push(json!({"op": "turn", "conv": self.conv, "turn": turn}));
        self.emit(ops, (true, status), now, out);
    }

    /// The turn waits for an account that can run it (`message` says so), or no longer.
    pub fn account_recovery(&mut self, message: Option<&str>, now: i64) -> Vec<Value> {
        let mut out = Vec::new();
        if !self.open(None) || self.account_wait.as_deref() == message {
            return out;
        }
        self.flush(now, &mut out);
        self.account_wait = message.map(str::to_string);
        self.emit(Vec::new(), (true, ""), now, &mut out);
        out
    }

    /// A message was read into the running turn: what the turn said before it with no work
    /// after it answered what came before ([`Hub::growing`]), and is an answer from now on.
    ///
    /// Only words that are whole: a message still being written when another is read in is
    /// decided later, as the conversation decides the row it becomes.
    pub fn close_answers(&mut self, now: i64) -> Vec<Value> {
        let mut out = Vec::new();
        let whole = self
            .pending
            .as_ref()
            .is_some_and(|id| self.view.items.get(id).is_some_and(|item| !unsettled(item)));
        if whole && let Some(words) = self.pending.take() {
            self.promote(&[words], now, &mut out);
        }
        out
    }

    /// The conversation decided that the message written into this row was an answer: other
    /// words came after it with no work between ([`Hub::growing`]). It is one from now on.
    pub fn close_answer(&mut self, row: &str, now: i64) -> Vec<Value> {
        let mut out = Vec::new();
        let answers: Vec<String> = self
            .view
            .items()
            .into_iter()
            .filter(|item| text_of(&item["kind"]) == "message" && text_of(&item["row_id"]) == row)
            .map(|item| text_of(&item["id"]).to_string())
            .collect();
        self.promote(&answers, now, &mut out);
        out
    }

    /// These messages are answers: `final`, for good. Only a hub whose messages grow into
    /// answers promotes; one that is not leaves its messages as they are.
    pub(super) fn promote(&mut self, messages: &[String], now: i64, out: &mut Vec<Value>) {
        if !self.grows || !self.open(None) {
            return;
        }
        for id in messages {
            if self.pending.as_deref() == Some(id) {
                self.pending = None;
            }
            if self.last_words.as_deref() == Some(id) {
                self.last_words = None;
            }
        }
        let ops: Vec<Value> = messages
            .iter()
            .filter(|id| {
                self.view.items.get(id.as_str()).is_some_and(|item| {
                    text_of(&item["kind"]) == "message" && text_of(&item["phase"]) != "final"
                })
            })
            .map(|id| self.upsert_op(id, "message", json!({"phase": "final"})))
            .collect();
        if ops.is_empty() {
            return;
        }
        self.flush(now, out);
        self.emit(ops, (false, ""), now, out);
    }

    /// The tool asks the provider again, after a refusal (`headline` says which try and why),
    /// or no longer.
    pub fn provider_retry(&mut self, headline: Option<&str>, now: i64) -> Vec<Value> {
        let mut out = Vec::new();
        if !self.open(None) || self.provider_retry.as_deref() == headline {
            return out;
        }
        self.flush(now, &mut out);
        self.provider_retry = headline.map(str::to_string);
        self.emit(Vec::new(), (true, ""), now, &mut out);
        out
    }

    // --- inside ---

    /// Whether there is a turn to add to. With the id of the turn that something was seen
    /// of: only while that very turn runs.
    pub(super) fn open(&self, turn_id: Option<&str>) -> bool {
        let Some(turn) = self.view.turn.as_ref().filter(|_| self.begun) else {
            return false;
        };
        match turn_id {
            None => true,
            Some(turn_id) => {
                text_of(turn.get("turn_id").unwrap_or(&Value::Null)) == turn_id
                    && text_of(turn.get("status").unwrap_or(&Value::Null)) == "running"
            }
        }
    }

    pub(super) fn kind_of(&self, id: &str) -> String {
        self.view
            .items
            .get(id)
            .map_or("", |item| text_of(&item["kind"]))
            .to_string()
    }

    pub(super) fn remember(&mut self, id: &str) {
        if !self.order.iter().any(|held| held == id) {
            self.order.push(id.to_string());
        }
    }

    pub(super) fn arm(&mut self, pace_ms: i64, now: i64) {
        if self.due_ms.is_none() {
            self.due_ms = Some(now + pace_ms);
        }
    }

    pub(super) fn grow_text(
        &mut self,
        which: (&str, &str),
        text: &str,
        made: impl FnOnce() -> Value,
        turn_id: Option<&str>,
        now: i64,
        out: &mut Vec<Value>,
    ) {
        let (id, kind) = which;
        if !self.open(turn_id) {
            return;
        }
        let Some(item) = self.view.items.get(id) else {
            self.flush(now, out);
            // A message, or thinking, ends a run of tools that look at things.
            self.explore_group = None;
            if kind == "message" {
                self.pending = Some(id.to_string());
                self.last_words = Some(id.to_string());
            }
            let mut fields = made();
            fields["text"] = json!(text);
            let op = self.new_op(id, kind, fields, now);
            self.emit(vec![op], (true, ""), now, out);
            return;
        };
        if !unsettled(item) {
            return;
        }
        let base = text_of(&item["text"]);
        let more = match self.pending_text.get(id) {
            Some(pending) => text
                .strip_prefix(base)
                .and_then(|rest| rest.strip_prefix(pending.as_str())),
            None => text.strip_prefix(base),
        };
        if let Some(more) = more {
            if more.is_empty() {
                return;
            }
            if let Some(pending) = self.pending_text.get_mut(id) {
                pending.push_str(more);
            } else {
                self.pending_text.insert(id.to_string(), more.to_string());
            }
            self.remember(id);
            self.arm(TEXT_PACE_MS, now);
            return;
        }
        // The provider wrote the text anew: it is replaced whole.
        self.flush(now, out);
        let op = self.upsert_op(id, kind, json!({"text": text}));
        self.emit(vec![op], (false, ""), now, out);
    }

    /// Sends what was held back, in the order it came.
    pub(super) fn flush(&mut self, now: i64, out: &mut Vec<Value>) {
        self.due_ms = None;
        if self.order.is_empty() {
            return;
        }
        let mut ops = Vec::new();
        for id in std::mem::take(&mut self.order) {
            let Some(item) = self.view.items.get(&id) else {
                continue;
            };
            let kind = item["kind"].clone();
            let mut rev = whole_of(&item["rev"]);
            if let Some(chunk) = self
                .pending_text
                .remove(&id)
                .filter(|chunk| !chunk.is_empty())
            {
                rev += 1;
                ops.push(json!({
                    "op": "append", "conv": self.conv, "id": id, "kind": kind, "rev": rev,
                    "field": "text", "chunk": chunk,
                }));
            }
            if let Some((lines, total)) = self.pending_output.remove(&id) {
                rev += 1;
                ops.push(json!({
                    "op": "append", "conv": self.conv, "id": id, "kind": kind, "rev": rev,
                    "field": "tool.output", "lines": lines, "total_lines": total,
                }));
            }
        }
        self.pending_text.clear();
        self.pending_output.clear();
        if !ops.is_empty() {
            self.emit(ops, (true, ""), now, out);
        }
    }

    pub(super) fn new_op(&mut self, id: &str, kind: &str, fields: Value, now: i64) -> Value {
        self.ordinal += 1;
        let turn_id = self
            .view
            .turn
            .as_ref()
            .and_then(|turn| turn.get("turn_id"))
            .filter(|turn_id| truthy(turn_id))
            .cloned()
            .unwrap_or_else(|| json!(""));
        let mut item = json!({
            "id": id, "conv": self.conv, "turn_id": turn_id, "kind": kind, "status": "running",
            "ordinal": self.ordinal, "started_at_ms": now, "ended_at_ms": null,
        });
        if let (Some(item), Some(fields)) = (item.as_object_mut(), fields.as_object()) {
            for (key, value) in fields {
                item.insert(key.clone(), value.clone());
            }
        }
        json!({"op": "upsert", "conv": self.conv, "id": id, "kind": kind, "rev": 1, "item": item})
    }

    pub(super) fn upsert_op(&self, id: &str, kind: &str, fields: Value) -> Value {
        let rev = self
            .view
            .items
            .get(id)
            .map_or(0, |item| whole_of(&item["rev"]))
            + 1;
        json!({"op": "upsert", "conv": self.conv, "id": id, "kind": kind, "rev": rev, "item": fields})
    }

    pub(super) fn done_op(&self, item: &Value, status: &str, now: i64, patch: Option<&Value>) -> Value {
        let started = Some(whole_of(&item["started_at_ms"]))
            .filter(|at| *at != 0)
            .unwrap_or(now);
        let mut op = json!({
            "op": "done", "conv": self.conv, "id": item["id"], "kind": item["kind"],
            "rev": whole_of(&item["rev"]) + 1, "status": status,
            "started_at_ms": started, "ended_at_ms": now,
        });
        if let Some(patch) = patch.filter(|patch| truthy(patch)) {
            op["item"] = patch.clone();
        }
        op
    }

    /// Sends operations as one event, with the status line after them when it changed
    /// (`status_after`, or always when the turn `ended`). What the event says is applied to
    /// the view here, by the reducer the clients run.
    pub(super) fn emit(&mut self, mut ops: Vec<Value>, status: (bool, &str), now: i64, out: &mut Vec<Value>) {
        let (status_after, ended) = status;
        if !self.view.can_apply_ops(&ops) {
            // An operation the reducer does not take is a fault of this hub. It is not sent:
            // a client could do nothing with it but ask for a snapshot that says the same.
            return;
        }
        let prev_activity = ((status_after || !ended.is_empty())
            && ops.iter().any(|op| text_of(&op["op"]) == "status"))
        .then(|| self.view.activity.clone());
        for op in &ops {
            self.view.apply_op(op);
        }
        if status_after || !ended.is_empty() {
            let old_activity = prev_activity.as_ref().unwrap_or(&self.view.activity);
            let activity = self.activity_of(old_activity, ended, now);
            if changed(old_activity, &activity) {
                let op = json!({"op": "status", "conv": self.conv, "activity": activity});
                self.view.apply_op(&op);
                ops.push(op);
            }
        }
        let lseq = self.view.lseq.unwrap_or(0) + 1;
        self.view.lseq = Some(lseq);
        out.push(json!({
            "type": "live", "agent_id": self.agent_id, "session": self.session,
            "conv": self.conv, "epoch": self.epoch, "lseq": lseq, "server_now_ms": now,
            "ops": ops,
        }));
    }

    /// The status line that follows from the current view: what the turn does now.
    fn activity_of(&self, prev_activity: &Value, ended: &str, now: i64) -> Value {
        let nothing = Fields::new();
        let turn = self.view.turn.as_ref().unwrap_or(&nothing);
        let of_turn = |key: &str| turn.get(key).cloned().unwrap_or(Value::Null);
        let mut activity = json!({
            "tool": null, "running_tools": 0, "headline": null, "item_id": null,
            "since_ms": now, "turn_id": of_turn("turn_id"),
            "turn_started_ms": of_turn("started_at_ms"),
        });
        let status = turn.get("status").and_then(Value::as_str);
        if !ended.is_empty() || !matches!(status, None | Some("running")) {
            let last = match ended {
                "" => status.filter(|s| !s.is_empty()).unwrap_or("completed"),
                ended => ended,
            };
            let interrupted = matches!(last, "interrupted" | "failed");
            activity["state"] = json!(if interrupted { "interrupted" } else { "idle" });
            activity["turn_started_ms"] = Value::Null;
            if interrupted {
                let why = turn
                    .get("error")
                    .and_then(|err| err.get("message"))
                    .unwrap_or(&Value::Null);
                activity["headline"] = if truthy(why) {
                    json!(text_of(why))
                } else {
                    json!("Interrupted")
                };
            }
            return activity;
        }
        if let Some(wait) = &self.account_wait {
            activity["state"] = json!("limited");
            activity["headline"] = json!(wait);
            activity["since_ms"] = json!(previous_since(prev_activity, "limited", now));
            return activity;
        }
        // Nothing of an answer has come while the provider is asked again: thinking, in words
        // that say why it takes so long.
        if let Some(retry) = &self.provider_retry {
            activity["state"] = json!("thinking");
            activity["headline"] = json!(retry);
            activity["since_ms"] = json!(previous_since(prev_activity, "thinking", now));
            return activity;
        }
        let mut tool_count = 0usize;
        let mut newest_tool: Option<(i64, &Value)> = None;
        let mut newest_compaction: Option<(i64, &Value)> = None;
        let mut newest_message: Option<(i64, &Value)> = None;
        let mut newest_reasoning: Option<(i64, &Value)> = None;
        for item in self.view.items.values() {
            if !unsettled(item) {
                continue;
            }
            let ord = whole_of(&item["ordinal"]);
            let slot = match text_of(&item["kind"]) {
                "tool" => {
                    tool_count += 1;
                    &mut newest_tool
                }
                "compaction" => &mut newest_compaction,
                "message" => &mut newest_message,
                "reasoning" => &mut newest_reasoning,
                _ => continue,
            };
            if slot.is_none_or(|(best, _)| ord >= best) {
                *slot = Some((ord, item));
            }
        }
        let since = |item: &Value| {
            if truthy(&item["started_at_ms"]) {
                item["started_at_ms"].clone()
            } else {
                json!(now)
            }
        };
        if let Some((_, newest)) = newest_tool {
            let tool = &newest["tool"];
            activity["state"] = json!("tool");
            activity["running_tools"] = json!(tool_count);
            activity["item_id"] = newest["id"].clone();
            activity["since_ms"] = since(newest);
            activity["headline"] = json!(tools::headline(
                text_of(&tool["name"]),
                text_of(&tool["category"]),
                text_of(&tool["label"])
            ));
            activity["tool"] = json!({
                "name": tool["name"], "call_id": tool["call_id"], "label": tool["label"],
                "category": tool["category"], "item_id": newest["id"],
                "started_at_ms": newest["started_at_ms"],
            });
            return activity;
        }
        for (candidate, state) in [
            (newest_compaction, "compacting"),
            (newest_message, "responding"),
            (newest_reasoning, "thinking"),
        ] {
            let Some((_, item)) = candidate else {
                continue;
            };
            activity["state"] = json!(state);
            activity["item_id"] = item["id"].clone();
            activity["since_ms"] = since(item);
            activity["headline"] = match state {
                "compacting" => json!("Compacting"),
                "responding" => json!("Responding"),
                _ if truthy(&item["title"]) => {
                    json!(format!("Thinking: {}", text_of(&item["title"])))
                }
                _ => json!("Thinking"),
            };
            return activity;
        }
        activity["state"] = json!("thinking");
        activity["headline"] = json!("Thinking");
        activity["since_ms"] = json!(previous_since(prev_activity, "thinking", now));
        activity
    }
}

/// What `GET /live` answers for an agent of which nothing is shown: an idle, empty view.
/// `names` are its conversation and session, `whose` the agent and this run of the Host.
pub fn empty_snapshot(names: (&str, &str), whose: (&str, &str), now: i64) -> Value {
    let ((conv, session), (agent_id, epoch)) = (names, whose);
    json!({
        "conv": conv, "session": session, "agent_id": agent_id, "epoch": epoch, "lseq": 0,
        "server_now_ms": now,
        "activity": {
            "state": "idle", "tool": null, "running_tools": 0, "headline": null,
            "item_id": null, "since_ms": null, "turn_id": null, "turn_started_ms": null,
        },
        "turn": null, "items": [],
    })
}

/// Since when a state has held: since before, when the status line already said it.
fn previous_since(activity: &Value, state: &str, now: i64) -> i64 {
    if text_of(&activity["state"]) == state && truthy(&activity["since_ms"]) {
        return whole_of(&activity["since_ms"]);
    }
    now
}

/// Whether a status line says something else than the one before it. Since when is not
/// something else by itself.
fn changed(old: &Value, new: &Value) -> bool {
    let (Some(old), Some(new)) = (
        old.as_object().filter(|old| !old.is_empty()),
        new.as_object(),
    ) else {
        return true;
    };
    let differs = |key: &String| {
        key != "since_ms"
            && old.get(key).unwrap_or(&Value::Null) != new.get(key).unwrap_or(&Value::Null)
    };
    old.keys().any(differs) || new.keys().any(differs)
}
