use std::sync::LazyLock;

use fancy_regex::Regex;
use serde_json::Value;

use crate::json::Object;
use crate::protocol::Message;

use super::helpers::{changed_roles, written_after};
use super::{Conversation, Signal};

impl Conversation {
    pub(super) fn replace_rows(&mut self, mut rows: Vec<Message>) {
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

    pub(super) fn merge_rows(&mut self, rows: &[&Object]) {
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
                let first_host_revision = previous.revision == 0 && incoming.revision > 0;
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
                if first_host_revision {
                    self.reconcile_first_host_revision_order(existing);
                }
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

    /// When a local optimistic row (`revision == 0`) first receives its Host
    /// revision, reconcile it with any Host rows it drifted past while unfiled
    /// (e.g., a later user message inserted above a pending send or returned by
    /// a replacement before this row arrived). Already-filed Host rows keep
    /// their place even when their revision later rises.
    fn reconcile_first_host_revision_order(&mut self, existing: usize) {
        let rev = self.messages[existing].revision;
        if rev <= 0 {
            return;
        }
        if let Some(target) = self.messages[..existing]
            .iter()
            .position(|c| c.revision > rev && !written_after(&self.messages[existing], c))
        {
            self.move_row(existing, target);
            return;
        }
        if self.messages[existing].role == "user"
            && let Some(offset) = self.messages[existing + 1..]
                .iter()
                .rposition(|c| c.role == "user" && c.revision > 0 && c.revision < rev && !written_after(c, &self.messages[existing]))
        {
            self.move_row(existing, existing + 1 + offset);
        }
    }

    /// A tail load of the same chat is the Host's order for its newest rows.
    /// Rows that drifted from it (a cached chat restored out of order) go
    /// back: the tail's rows take the Host's order in the places they hold,
    /// and the chat's other durable rows with a time (older history, failed
    /// sends) go by their time among them. A row without a time, and local
    /// rows still on their way (unconfirmed sends, streaming and activity
    /// rows), keep their place. Nothing is reset when nothing moves.
    pub(super) fn adopt_tail_order(&mut self, turns: &[&Object]) {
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
        // Local sends not yet returned by the Host (pending, or confirmed 2xx
        // while steered into a running turn) carry the desktop's local clock,
        // not a Host time: they stay in send order instead of being sorted by
        // timestamp against Host rows. Authoritative tail rows are never
        // transient even if their /send confirmation is still in flight.
        let transient = |i: usize| {
            let m = &self.messages[i];
            let local_unfiled = !in_tail.contains(m.id.as_str())
                && (m.pending || (m.sent_here && !m.delivery_failed));
            local_unfiled || m.activity || m.kind == "live"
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

    pub(super) fn prepend_rows(&mut self, rows: &[&Object]) {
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

    pub(super) fn drop_superseded_live_turns(&mut self) {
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
