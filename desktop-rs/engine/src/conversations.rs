//! Conversation selection, log pagination, eviction, caching, sending, and stopping.

use std::collections::HashSet;
use std::time::{Duration, Instant};

use clarp_core::conversation::{Conversation, LoadKind, Op as ConversationOp, Signal as ConversationSignal};
use clarp_core::json::{self, Object};
use serde_json::{Value, json};

use crate::{
    Change, DELIVERY_TIMEOUT, Engine, MAX_INACTIVE_CONVERSATIONS, Message, PendingSend,
    TRANSCRIPT_SAVE_BUSY_RETRY, TRANSCRIPT_SAVE_COOLDOWN, viewport,
};

impl Engine {
    // ---- selection and conversations ------------------------------------

    pub fn select(&mut self, session: &str) {
        if session.is_empty() {
            return;
        }
        if self.select_on_peer(session) {
            return;
        }
        self.waiting_for_session_choice = false;
        let changed = self.selected != session;
        let left = std::mem::replace(&mut self.selected, session.to_owned());
        if changed {
            self.end_coordination_visits(session);
            // The chat left takes its "not spoken" banner with it.
            self.with_conversation(&left, |c| c.set_voice_error(""));
        }
        // /select causes a Host focus event with the authoritative read boundary.
        // Also clear local unread immediately so opening a chat always clears
        // stale-epoch or positionless unread badges right away.
        self.clear_local_unread(session);
        if changed {
            self.ensure_conversation(session);
            self.changes.push(Change::Selection);
            if self.panes.tree.active_session() != session {
                self.with_panes(|panes| panes.set_active_session(session));
            }
            self.evict_inactive_conversations(MAX_INACTIVE_CONVERSATIONS);
        } else {
            self.touch_conversation(session);
        }
        self.live_chat_opened(session);
        if session.starts_with("pair:") {
            // A pair room is a projection, not an agent: no Host focus.
            let latest = self.room(session).and_then(|r| r.get("latest_revision")).and_then(Value::as_i64).unwrap_or(0);
            self.mark_agent_conversation_seen(session, latest);
            self.open_log(session);
            return;
        }
        let janitor = self.roster.find(session).is_some_and(|a| a.janitor);
        if !janitor {
            self.api.post_json(&format!("select:{session}"), "/select", json!({"session": session}), None);
        }
        self.open_log(session);
        self.request_recoverable_clips(session);
    }

    /// Opening a chat: what this client holds (in memory, else its cached
    /// copy, shown at once) and the delta after it; the tail when nothing.
    pub(crate) fn open_log(&mut self, session: &str) {
        on_peer!(self.peer_mut(session), |engine, local| engine.open_log(local));
        self.ensure_conversation(session);
        let empty = self.conversations.get(session).is_none_or(|c| c.is_empty() && c.latest_revision() == 0);
        if empty && let Some(cache) = &self.transcript_cache {
            let snapshot = cache.load(&self.cache_key, session);
            if !snapshot.is_empty() && self.with_conversation(session, |c| c.restore_cache_snapshot(&snapshot)).unwrap_or(false) {
                self.order_check.insert(session.to_owned());
            }
        }
        if self.conversations.get(session).is_some_and(|c| c.latest_revision() > 0) {
            self.catching_up.insert(session.to_owned());
            self.request_delta(session);
        } else {
            self.request_tail(session, false);
        }
    }

    /// A chat's rows changed from the Host: cache them a moment later, at
    /// most once per cooldown. Skips scheduling when nothing durable changed.
    pub(crate) fn schedule_cache_save(&mut self, session: &str) {
        if self.transcript_cache.is_none() || session.is_empty() || !self.coordination_cacheable(session) {
            return;
        }
        let Some(conversation) = self.conversations.get(session) else { return };
        if conversation.latest_revision() <= 0 || self.cache_saved_version.get(session) == Some(&conversation.durable_version()) {
            return;
        }
        if !self.cache_save_due.insert(session.to_owned()) {
            return;
        }
        let delay = Duration::from_millis(clarp_core::transcript_cache::SAVE_DELAY_MS);
        let cooling = self.cache_saved_at.get(session).map_or(Duration::ZERO, |at| TRANSCRIPT_SAVE_COOLDOWN.saturating_sub(at.elapsed()));
        self.after(delay.max(cooling), Message::CacheSaveDue(session.to_owned()));
    }

    /// Writes a chat's durable rows off the UI thread; not while its agent
    /// is busy (the reply is still changing), then once it settles.
    pub(crate) fn cache_save_due(&mut self, session: &str) {
        if self.roster.find(session).is_some_and(|a| a.busy) || self.log_in_flight.contains(session) {
            self.after(TRANSCRIPT_SAVE_BUSY_RETRY, Message::CacheSaveDue(session.to_owned()));
            return;
        }
        self.cache_save_due.remove(session);
        if !self.coordination_cacheable(session) {
            return;
        }
        let (Some(cache), Some(conversation)) = (self.transcript_cache.clone(), self.conversations.get(session)) else { return };
        if conversation.latest_revision() <= 0 {
            return;
        }
        let version = conversation.durable_version();
        if self.cache_saved_version.get(session) == Some(&version) {
            return;
        }
        let data = conversation.cache_data();
        self.cache_saved_version.insert(session.to_owned(), version);
        self.cache_saved_at.insert(session.to_owned(), Instant::now());
        let (base, session) = (self.cache_key.clone(), session.to_owned());
        self.runtime.spawn_blocking(move || {
            if let Err(error) = cache.save_cache_data(&base, &session, &data) {
                eprintln!("clarp-engine: transcript cache: {error}");
            }
        });
        self.evict_inactive_conversations(MAX_INACTIVE_CONVERSATIONS);
    }

    pub(crate) fn touch_conversation(&mut self, session: &str) {
        if session.is_empty() || !self.conversations.contains_key(session) {
            return;
        }
        if self.conversation_lru.back().map(String::as_str) != Some(session) {
            self.conversation_lru.retain(|s| s != session);
            self.conversation_lru.push_back(session.to_owned());
        }
    }

    pub(crate) fn protected_conversation_sessions(&self) -> HashSet<String> {
        let mut protected = HashSet::new();
        if !self.selected.is_empty() {
            protected.insert(self.selected.clone());
        }
        if self.peer {
            protected.extend(self.live.shown.iter().cloned());
        } else {
            protected.extend(self.panes.tree.visible_sessions().into_iter().filter(|s| !s.is_empty()).map(str::to_owned));
        }
        protected.extend(self.log_in_flight.iter().cloned());
        protected.extend(self.pending_log_mode.keys().cloned());
        protected.extend(self.cache_save_due.iter().cloned());
        protected.extend(self.deliveries.values().map(|(s, _)| s.clone()));
        protected.extend(self.send_owners.values().map(|(s, _)| s.clone()));
        protected.extend(self.send_in_flight.keys().cloned());
        protected.extend(self.pending_sends.keys().cloned());
        protected.extend(self.tool_detail_requests.values().map(|(s, _)| s.clone()));
        for (session, conversation) in &self.conversations {
            if conversation.rows().iter().any(|m| m.pending || m.delivery_failed) {
                protected.insert(session.clone());
            }
        }
        protected
    }

    pub(crate) fn evict_conversation(&mut self, session: &str) {
        self.search_before_evict(session);
        self.conversations.remove(session);
        self.presentation_cache.remove(session);
        self.order_check.remove(session);
        self.catching_up.remove(session);
        self.cache_saved_version.remove(session);
        self.live.viewport.deferred.remove(session);
        self.live.viewport.after_read.remove(session);
    }

    /// Enforces an LRU cap of `max_inactive` conversations not currently shown
    /// in any open pane or carrying in-flight/pending state.
    pub(crate) fn evict_inactive_conversations(&mut self, max_inactive: usize) {
        let protected = self.protected_conversation_sessions();
        let mut inactive = self.conversations.keys().filter(|s| !protected.contains(*s)).count();
        if inactive <= max_inactive {
            return;
        }
        self.conversation_lru.retain(|s| self.conversations.contains_key(s));
        let mut victims = Vec::with_capacity(inactive - max_inactive);
        for session in &self.conversation_lru {
            if inactive <= max_inactive {
                break;
            }
            if !protected.contains(session) {
                victims.push(session.clone());
                inactive -= 1;
            }
        }
        if inactive > max_inactive {
            let mut extra: Vec<String> = self
                .conversations
                .keys()
                .filter(|s| !protected.contains(*s) && !victims.contains(*s))
                .cloned()
                .collect();
            extra.sort();
            for session in extra {
                if inactive <= max_inactive {
                    break;
                }
                victims.push(session);
                inactive -= 1;
            }
        }
        for victim in &victims {
            self.evict_conversation(victim);
        }
        if !victims.is_empty() {
            let evicted: HashSet<&str> = victims.iter().map(String::as_str).collect();
            self.conversation_lru.retain(|s| !evicted.contains(s.as_str()));
        }
    }

    pub(crate) fn ensure_conversation(&mut self, session: &str) {
        if session.is_empty() || clarp_core::all_hosts::is_peer_session(session) {
            return;
        }
        if self.conversations.contains_key(session) {
            self.touch_conversation(session);
            return;
        }
        let mut conversation = Conversation::new();
        conversation.open_session(session);
        conversation.take_ops();
        self.conversations.insert(session.to_owned(), conversation);
        self.touch_conversation(session);
        self.evict_inactive_conversations(MAX_INACTIVE_CONVERSATIONS);
    }

    /// Runs `change` on a conversation and records what it changed; a
    /// confirmed delivery ends that send's wait.
    pub(crate) fn with_conversation<R>(&mut self, session: &str, change: impl FnOnce(&mut Conversation) -> R) -> Option<R> {
        let conversation = self.conversations.get_mut(session)?;
        let result = change(conversation);
        let ops = conversation.take_ops();
        if !ops.is_empty() {
            self.changes.push(Change::Conversation(session.to_owned()));
            self.search.changed(session);
        }
        for op in ops {
            match op {
                ConversationOp::Signal(ConversationSignal::DeliveryConfirmed(client_id)) => self.delivery_confirmed(&client_id),
                // The Host's conversation moved on: load it afresh.
                ConversationOp::Signal(ConversationSignal::ReplacementRequired) => self.request_tail(session, true),
                _ => {}
            }
        }
        Some(result)
    }

    pub fn refresh_session(&mut self, session: &str) {
        on_peer!(self.peer_mut(session), |engine, local| engine.refresh_session(local));
        self.request_tail(session, false);
    }

    pub fn load_older(&mut self, session: &str) {
        self.load_older_page(session, 100);
    }

    /// The page of `limit` rows before the oldest loaded (a jump to an
    /// older message asks for larger pages).
    pub fn load_older_page(&mut self, session: &str, limit: usize) {
        on_peer!(self.peer_mut(session), |engine, local| engine.load_older_page(local, limit));
        if session.is_empty() || self.log_in_flight.contains(session) {
            return;
        }
        self.ensure_conversation(session);
        let before = match self.conversations.get(session) {
            Some(c) if c.has_more() && !c.is_empty() => c.rows()[0].id.clone(),
            _ => return,
        };
        self.log_in_flight.insert(session.to_owned());
        self.with_conversation(session, |c| c.set_loading(true));
        let limit = limit.max(1).to_string();
        let mut query = vec![("session", session), ("limit", limit.as_str()), ("include_automated", "0"), ("before", before.as_str())];
        query.extend(self.coordination_query(session, false));
        self.log_request_sent(session, true);
        self.api.get(&format!("log-older:{session}"), "/log", &query);
    }

    pub(crate) fn begin_log_request(&mut self, session: &str, mode: &str) -> bool {
        if !self.log_in_flight.contains(session) {
            self.log_in_flight.insert(session.to_owned());
            return true;
        }
        let queued = self.pending_log_mode.get(session).cloned().unwrap_or_default();
        if queued.is_empty() || mode == "replace" || (mode == "tail" && queued != "replace") {
            self.pending_log_mode.insert(session.to_owned(), mode.to_owned());
        }
        false
    }

    pub(crate) fn continue_pending_log_request(&mut self, session: &str) {
        if self.log_in_flight.contains(session) {
            return;
        }
        match self.pending_log_mode.remove(session).as_deref() {
            Some("tail") => self.request_tail(session, false),
            Some("replace") => self.request_tail(session, true),
            Some("delta") => self.request_delta(session),
            _ => {}
        }
    }

    pub(crate) fn request_tail(&mut self, session: &str, replace: bool) {
        let session = if session.is_empty() { self.selected.clone() } else { session.to_owned() };
        on_peer!(self.peer_mut(&session), |engine, local| engine.request_tail(local, replace));
        // A chat no pane shows reads its history once it is shown (#905).
        let read = if replace { viewport::Read::Replace } else { viewport::Read::Tail };
        if session.is_empty() || !self.history_now(&session, read) {
            return;
        }
        let replace = replace || self.take_deferred(&session) == Some(viewport::Read::Replace);
        if !self.begin_log_request(&session, if replace { "replace" } else { "tail" }) {
            return;
        }
        self.ensure_conversation(&session);
        self.with_conversation(&session, |c| c.set_loading(true));
        let tag = format!("{}{session}", if replace { "log-replace:" } else { "log-tail:" });
        let mut query = vec![("session", session.as_str()), ("limit", "100"), ("include_automated", "0")];
        query.extend(self.coordination_query(&session, false));
        self.log_request_sent(&session, false);
        self.api.get(&tag, "/log", &query);
    }

    pub(crate) fn request_delta(&mut self, session: &str) {
        let session = if session.is_empty() { self.selected.clone() } else { session.to_owned() };
        on_peer!(self.peer_mut(&session), |engine, local| engine.request_delta(local));
        if session.is_empty() || !self.history_now(&session, viewport::Read::Delta) {
            return;
        }
        // A tail asked while the chat was hidden goes ahead instead.
        match self.take_deferred(&session) {
            Some(viewport::Read::Replace) => return self.request_tail(&session, true),
            Some(viewport::Read::Tail) => return self.request_tail(&session, false),
            _ => {}
        }
        if !self.begin_log_request(&session, "delta") {
            return;
        }
        self.ensure_conversation(&session);
        let after = self.conversations.get(&session).map_or(0, |c| c.latest_revision()).to_string();
        let mut query = vec![("session", session.as_str()), ("limit", "100"), ("include_automated", "0"), ("after_revision", after.as_str())];
        query.extend(self.coordination_query(&session, true));
        self.log_request_sent(&session, false);
        self.api.get(&format!("log-delta:{session}"), "/log", &query);
    }

    pub(crate) fn apply_log(&mut self, session: &str, object: &Object, kind: LoadKind) {
        self.log_in_flight.remove(session);
        let answered = self.outage.log_sent.remove(session);
        self.ensure_conversation(session);
        if kind == LoadKind::Delta && json::boolean(object, "has_more") && self.catching_up.remove(session) {
            // A chat opened from a copy over a page behind: its latest page
            // replaces it, so it opens at the end. Walking the backlog forward
            // a page at a time showed the chat far in the past while it
            // loaded (and every page moved the view); older rows come on
            // scrolling up, as for a chat opened fresh.
            self.order_check.remove(session);
            self.request_tail(session, true);
            self.continue_pending_log_request(session);
            self.catch_up_log(session, answered);
            return;
        }
        self.with_conversation(session, |c| c.apply_log(object, kind));
        if kind == LoadKind::Delta {
            self.mutate_roster(|r| r.apply_log_delta(session, object));
        }
        self.schedule_cache_save(session);
        if kind == LoadKind::Delta && json::boolean(object, "has_more") {
            self.request_delta(session);
        } else if kind == LoadKind::Delta && self.order_check.remove(session) {
            // A cached copy kept the order it was saved in: once caught up,
            // the Host's tail puts drifted rows back.
            self.request_tail(session, false);
        } else if kind != LoadKind::Delta {
            self.order_check.remove(session);
        }
        if kind != LoadKind::Older {
            self.catching_up.remove(session);
        }
        self.continue_pending_log_request(session);
        self.viewport_log_settled(session);
        self.catch_up_log(session, answered);
        self.evict_inactive_conversations(MAX_INACTIVE_CONVERSATIONS);
    }

    // ---- sending ---------------------------------------------------------

    pub fn send(&mut self, text: &str) {
        let session = self.selected.clone();
        self.send_to(&session, text, false);
    }

    pub fn send_to(&mut self, session: &str, text: &str, queue_if_busy: bool) {
        on_peer!(self.peer_mut(session), |engine, local| engine.send_to(local, text, queue_if_busy));
        self.send_with_voice(session, text, queue_if_busy, "", "", false);
    }

    /// A send, carrying the dictation it came from (trace and
    /// transcription ids, hands-free) when there was one.
    pub(crate) fn send_with_voice(&mut self, session: &str, text: &str, queue_if_busy: bool, trace: &str, transcription: &str, hands_free: bool) {
        on_peer!(self.peer_mut(session), |engine, local| engine.send_with_voice(local, text, queue_if_busy, trace, transcription, hands_free));
        let trimmed = text.trim();
        if trimmed.is_empty() || session.is_empty() {
            return;
        }
        self.ensure_conversation(session);
        self.mutate_roster(|r| r.record_outgoing_activity(session));
        let client_id = uuid::Uuid::new_v4().to_string();
        self.with_conversation(session, |c| c.add_optimistic(&client_id, trimmed));
        self.post_send(session, &client_id, trimmed, queue_if_busy, trace, transcription, hands_free);
    }

    /// Sends a failed message again under its own id (CLIENT-SEND-500).
    pub(crate) fn resend_failed(&mut self, session: &str, message_id: &str) {
        on_peer!(self.peer_mut(session), |engine, local| engine.resend_failed(local, message_id));
        let Some((client_id, text)) = self.with_conversation(session, |c| c.resend_failed(message_id)).flatten() else { return };
        self.post_send(session, &client_id, &text, false, "", "", false);
    }

    /// POST /send for a row already shown, and wait for its answer.
    /// Serialized per session so rapid back-to-back sends reach the Host and
    /// confirm in exact FIFO send order.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn post_send(&mut self, session: &str, client_id: &str, text: &str, queue_if_busy: bool, trace: &str, transcription: &str, hands_free: bool) {
        let trimmed = text;
        let client_id = client_id.to_owned();
        self.set_sending(true);
        let mut body = json!({
            // "client" tells the Host the desktop sent it, so the reply is
            // not pushed to the phone.
            "session": session, "text": trimmed, "client_msg_id": client_id, "client": "desktop",
            "synthesize_audio": !self.muted, "hands_free": hands_free, "queue_if_busy": queue_if_busy,
        });
        if !trace.is_empty() {
            body["trace_id"] = json!(trace);
        }
        self.send_while_working_field(&mut body);
        if !transcription.is_empty() {
            body["transcription_id"] = json!(transcription);
        }
        // Your own words stop the voice that was speaking.
        self.changes.push(Change::Silence);
        if self.send_in_flight.contains_key(session) {
            self.pending_sends
                .entry(session.to_owned())
                .or_default()
                .push_back(PendingSend { client_id, body });
            return;
        }
        self.dispatch_send(session, client_id, body);
    }

    fn dispatch_send(&mut self, session: &str, client_id: String, body: Value) {
        self.set_sending(true);
        self.send_in_flight.insert(session.to_owned(), client_id.clone());
        self.api.post_json(&format!("send:{client_id}"), "/send", body, None);
        self.send_owners.entry(client_id.clone()).or_insert_with(|| (session.to_owned(), 0)).1 += 1;
        self.delivery_counter += 1;
        let token = self.delivery_counter;
        self.deliveries.insert(client_id.clone(), (session.to_owned(), token));
        self.after(DELIVERY_TIMEOUT, Message::DeliveryDue { client_id, token });
    }

    pub(crate) fn has_active_sends(&self) -> bool {
        !self.deliveries.is_empty() || self.pending_sends.values().any(|q| !q.is_empty())
    }

    /// Marks `client_id` no longer occupying `session`'s active POST /send slot
    /// and dispatches the next queued send for that session, if any.
    pub(crate) fn finish_send_in_flight(&mut self, session: &str, client_id: &str) {
        if self.send_in_flight.get(session).map(String::as_str) != Some(client_id) {
            return;
        }
        self.send_in_flight.remove(session);
        let next = self.pending_sends.get_mut(session).and_then(|q| q.pop_front());
        if self.pending_sends.get(session).is_some_and(|q| q.is_empty()) {
            self.pending_sends.remove(session);
        }
        if let Some(next) = next {
            self.dispatch_send(session, next.client_id, next.body);
        }
    }

    pub(crate) fn delivery_timed_out(&mut self, client_id: &str, token: u64) {
        let Some((session, _)) = self.deliveries.get(client_id).filter(|(_, t)| *t == token).cloned() else { return };
        self.deliveries.remove(client_id);
        self.with_conversation(&session, |c| c.mark_delivery_failed(client_id));
        self.finish_send_in_flight(&session, client_id);
        if !self.has_active_sends() {
            self.set_sending(false);
        }
    }

    /// One /send for `client_id` was answered: the chat it belongs to.
    pub(crate) fn send_answered(&mut self, client_id: &str) -> Option<String> {
        let (session, unanswered) = self.send_owners.get_mut(client_id)?;
        let session = session.clone();
        *unanswered -= 1;
        if *unanswered == 0 {
            self.send_owners.remove(client_id);
        }
        Some(session)
    }

    pub(crate) fn delivery_confirmed(&mut self, client_id: &str) {
        self.deliveries.remove(client_id);
        if !self.has_active_sends() {
            self.set_sending(false);
        }
    }

    pub fn stop(&mut self) {
        let session = self.selected.clone();
        self.stop_session(&session);
    }

    pub fn stop_session(&mut self, session: &str) {
        on_peer!(self.peer_mut(session), |engine, local| engine.stop_session(local));
        if !session.is_empty() {
            self.stop_requested(session);
            self.api.post_json(&format!("stop:{session}"), "/stop", json!({"session": session}), None);
        }
    }

}
