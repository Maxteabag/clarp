//! Connection lifecycle, startup cache restoration, roster snapshots, and agent conversations.

use std::time::{Duration, Instant};

use clarp_core::json::{self, Object};
use clarp_core::roster::Roster;
use clarp_core::settings::{default_token, normalized_base_url};
use serde_json::{Value, json};
use url::Url;

use crate::{
    Change, Engine, Message, SNAPSHOT_ACTIVE_ONLY_PATH, SNAPSHOT_MIN_INTERVAL, SNAPSHOT_PATH,
    roster_freshness,
};

impl Engine {
    // ---- connection ----------------------------------------------------

    /// Connects to the configured Host, looking the credential up first
    /// when there is no token.
    pub fn start(&mut self) {
        self.restored_session = self.panes.tree.active_session();
        self.restore_startup_cache();
        self.default_all_hosts_once();
        self.apply_all_hosts();
        if !self.token.is_empty() {
            self.reconnect();
            return;
        }
        self.look_up_credential();
    }

    /// Shows the last cached roster and open pane transcripts on Frame 1
    /// before the Host answers `/agents/snapshot`.
    pub(crate) fn restore_startup_cache(&mut self) {
        if std::env::var_os("CLARP_EMPTY_STARTUP").is_some() {
            return;
        }
        let Some(cache) = self.transcript_cache.clone() else { return };
        let snapshot = cache.load_roster(&self.cache_key);
        if !snapshot.is_empty() && self.roster.agents().is_empty() {
            self.mutate_roster(|r| r.apply_snapshot(&snapshot));
            self.changes.push(Change::Roster);
            if let Some(count) = snapshot.get("archived_count").and_then(Value::as_u64).map(|n| n as usize) {
                self.archived_count = Some(count);
                self.changes.push(Change::Archive);
            } else {
                self.archived.apply_snapshot(&snapshot);
                if self.archived.take_changed() {
                    self.changes.push(Change::Archive);
                }
            }
            self.restored_from_cache = true;
            let restored = self.restored_session.clone();
            let first = Some(restored)
                .filter(|s| !s.is_empty() && (self.roster.find(s).is_some() || s.starts_with("pair:") || self.reads_peer_session(s)))
                .or_else(|| self.roster.first_session().map(str::to_owned));
            if let Some(first) = first.filter(|_| !self.waiting_for_session_choice && !self.peer) {
                self.selected = first.clone();
                self.ensure_conversation(&first);
                self.changes.push(Change::Selection);
                if self.panes.tree.active_session() != first {
                    self.panes.tree.set_active_session(&first);
                    let _ = self.panes.tree.take_signals();
                    self.changes.push(Change::Panes);
                }
            }
        } else if self.selected.is_empty() && !self.restored_session.is_empty() && !self.waiting_for_session_choice && !self.peer {
            let cached = cache.load(&self.cache_key, &self.restored_session);
            if !cached.is_empty() {
                let first = self.restored_session.clone();
                self.restored_from_cache = true;
                self.selected = first.clone();
                self.ensure_conversation(&first);
                self.changes.push(Change::Selection);
            }
        }
        let mut sessions: Vec<String> = self
            .panes
            .tree
            .visible_sessions()
            .into_iter()
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
            .collect();
        if !self.selected.is_empty() && !sessions.contains(&self.selected) {
            sessions.push(self.selected.clone());
        }
        for session in sessions.into_iter().filter(|s| !clarp_core::all_hosts::is_peer_session(s)) {
            self.ensure_conversation(&session);
            let cached = cache.load(&self.cache_key, &session);
            if !cached.is_empty() {
                self.with_conversation(&session, |c| c.restore_cache_snapshot(&cached));
            }
        }
    }

    pub(crate) fn credential_looked_up(&mut self, server: &str, token: String) {
        if normalized_base_url(server) != self.base_url {
            return;
        }
        let stored = !token.is_empty();
        if self.token.is_empty() {
            self.token = if token.is_empty() { default_token(&self.base_url) } else { token };
        }
        if stored != self.has_stored_credential {
            self.has_stored_credential = stored;
            self.changes.push(Change::Connection);
        }
        self.reconnect();
    }

    /// Overrides SSE watchdog and reconnect backoff timing (tests).
    pub fn set_sse_timing(&mut self, timing: clarp_core::endpoint::SseTiming) {
        self.sse.set_timing(timing);
    }

    pub fn reconnect(&mut self) {
        self.host_down.started = true;
        self.rooms_unsupported = false;
        let endpoint = match Url::parse(&self.base_url) {
            Ok(url) if url.host_str().is_some_and(|h| !h.is_empty()) => url,
            _ => {
                // i18n: pairing dialog, error: the Host address is not a web address
                self.set_error(&clarp_core::tr!("Enter a valid Pod server URL"));
                return;
            }
        };
        self.sse.stop();
        self.sse.set_endpoint(endpoint.clone(), &self.token);
        self.reset_transient_state();
        // The features are read again from /server-info.
        self.server_info_loaded = false;
        self.host_modules = clarp_core::modules::HostModuleManifest::default();
        self.reconcile_features();
        self.reset_launch_capabilities();
        self.reset_live();
        self.reset_lanes();
        self.reset_form_events();
        self.reset_artifact_summary();
        self.reset_render_specs();
        self.reset_roster_rows();
        self.reset_host_status();
        self.reset_loaded_skills();
        self.api.set_endpoint(endpoint, &self.token);
        self.changes.push(Change::Endpoint);
        self.set_error("");
        self.set_connecting(true);
        // Still out of reach after the grace: say so again, not "connecting".
        if !self.outage.outage.shown() {
            self.set_connection_state("connecting");
        }
        self.outage_reconnecting();
        self.api.get("server-info", "/server-info", &[]);
        self.force_snapshot();
        if self.restored_from_cache && !self.selected.is_empty() && !clarp_core::all_hosts::is_peer_session(&self.selected) {
            let selected = self.selected.clone();
            if !selected.starts_with("pair:") && !self.roster.find(&selected).is_some_and(|a| a.janitor) {
                self.api.post_json(&format!("select:{selected}"), "/select", json!({"session": selected}), None);
            }
            self.open_log(&selected);
            self.request_recoverable_clips(&selected);
            let shown: Vec<String> = self
                .panes
                .tree
                .visible_sessions()
                .into_iter()
                .filter(|s| !s.is_empty() && *s != selected)
                .map(str::to_owned)
                .collect();
            for session in shown {
                self.open_log(&session);
            }
        }
    }

    pub(crate) fn reset_transient_state(&mut self) {
        self.reset_transcript_images();
        self.presentation_cache.clear();
        self.roster_loaded = false;
        self.roster_saved = false;
        self.snapshot_generation += 1;
        self.snapshot_in_flight = false;
        self.snapshot_dirty = false;
        self.snapshot_retry = 0;
        self.archived_loading = false;
        self.archived_dirty = true;
        self.archived_generation += 1;
        self.freshness.abandoned();
        self.changes.push(Change::RosterFreshness);
        self.pending_log_mode.clear();
        for session in std::mem::take(&mut self.log_in_flight) {
            self.with_conversation(&session, |c| c.set_loading(false));
        }
        self.send_in_flight.clear();
        for (session, queued) in std::mem::take(&mut self.pending_sends) {
            for pending in queued {
                self.with_conversation(&session, |c| c.mark_delivery_failed(&pending.client_id));
            }
        }
        for (client, (session, _)) in std::mem::take(&mut self.deliveries) {
            self.with_conversation(&session, |c| c.mark_delivery_failed(&client));
        }
        self.set_sending(false);
    }

    pub(crate) fn set_connecting(&mut self, value: bool) {
        if self.connecting != value {
            self.connecting = value;
            self.changes.push(Change::Connection);
        }
    }
    pub(crate) fn set_connection_state(&mut self, value: &str) {
        if self.connection_state != value {
            self.connection_state = value.into();
            self.changes.push(Change::Connection);
            if value == "live" {
                self.live_epoch += 1;
                self.media_back_online();
            }
        }
    }

    /// How many times the connection to `host` (this engine's or a peer's
    /// base URL) has turned live; None for a Host this engine does not
    /// read. A picture that failed under an older epoch is fetched again.
    pub fn live_epoch(&self, host: &str) -> Option<u64> {
        if self.base_url == host {
            return Some(self.live_epoch);
        }
        self.peers.list.iter().find(|peer| peer.url == host).map(|peer| peer.engine.live_epoch)
    }
    pub(crate) fn set_error(&mut self, message: &str) {
        self.error_source.clear();
        if self.error != message {
            self.error = message.into();
            self.changes.push(Change::Error);
        }
    }
    pub fn clear_error(&mut self) {
        self.set_error("");
    }
    /// The banner's dismiss: the Host's error and the open conversation's,
    /// which a failed fetch sets too (clearing one leaves the other showing).
    pub fn dismiss_error(&mut self) {
        self.set_error("");
        let session = self.selected.clone();
        on_peer!(self.peer_mut(&session), |engine, _local| engine.dismiss_error());
        self.with_conversation(&session, |c| {
            c.set_error("");
            c.set_voice_error("");
        });
    }
    pub(crate) fn set_sending(&mut self, value: bool) {
        if self.sending != value {
            self.sending = value;
            self.changes.push(Change::Sending);
        }
    }

    // ---- roster --------------------------------------------------------

    /// Fetches the roster now (the Refresh agents command), even while a
    /// retry after a failure is waiting.
    pub fn refresh_agents(&mut self) {
        self.force_snapshot();
    }

    /// A snapshot now: a waiting retry is cancelled (this request is it).
    pub(crate) fn force_snapshot(&mut self) {
        self.snapshot_retry = 0;
        self.request_snapshot();
    }

    /// A snapshot soon. While one is on its way, or a retry after a failure
    /// waits, the roster is only marked dirty: that request (or the one
    /// after it) brings the change, and requests never stack.
    pub(crate) fn request_snapshot(&mut self) {
        if self.snapshot_in_flight || self.snapshot_retry != 0 {
            self.snapshot_dirty = true;
            return;
        }
        if let Some(elapsed) = self.snapshot_last.map(|t| t.elapsed()).filter(|e| *e < SNAPSHOT_MIN_INTERVAL) {
            if !self.snapshot_scheduled {
                self.snapshot_scheduled = true;
                self.after(SNAPSHOT_MIN_INTERVAL - elapsed, Message::SnapshotDue);
            }
            return;
        }
        self.snapshot_in_flight = true;
        // Sent now, it covers every change marked before it (one marked
        // while an earlier request failed in an outage included).
        self.snapshot_dirty = false;
        self.snapshot_last = Some(Instant::now());
        self.snapshot_generation += 1;
        self.freshness.started();
        self.changes.push(Change::RosterFreshness);
        let path = if self.snapshot_without_archived { SNAPSHOT_ACTIVE_ONLY_PATH } else { SNAPSHOT_PATH };
        self.api.get_if_modified_with_timeout(&format!("snapshot:{}", self.snapshot_generation), path, self.snapshot_timeout);
    }

    pub(crate) fn complete_snapshot_request(&mut self) {
        self.snapshot_in_flight = false;
        self.snapshot_retry = 0;
        self.freshness.succeeded(std::time::SystemTime::now());
        self.changes.push(Change::RosterFreshness);
        if std::mem::take(&mut self.snapshot_dirty) {
            self.after(Duration::from_millis(100), Message::SnapshotDue);
        }
    }

    /// The roster shown is kept and marked stale; the next try waits out
    /// the back-off and also covers any roster change marked meanwhile.
    pub(crate) fn snapshot_failed(&mut self, detail: &str) {
        self.snapshot_in_flight = false;
        let failures = self.freshness.failed(detail);
        self.changes.push(Change::RosterFreshness);
        let delay = roster_freshness::retry_delay(failures);
        eprintln!("Engine: the agent list is stale ({failures} failed in a row: {detail}); retrying in {} s", delay.as_secs());
        self.snapshot_retry_counter += 1;
        self.snapshot_retry = self.snapshot_retry_counter;
        self.after(delay, Message::SnapshotRetryDue(self.snapshot_retry));
    }

    pub(crate) fn snapshot_retry_due(&mut self, token: u64) {
        if token != self.snapshot_retry {
            return;
        }
        self.snapshot_retry = 0;
        if (!self.connected && self.outage_active())
            || (self.outage_active() && self.viewport_streaming() && self.live.viewport.stream_id.is_none())
        {
            // Event stream is down or not yet named during an outage: wait for
            // reconnect / catch-up instead of spinning redundant `/agents/snapshot`
            // fetches before the stream's opening.
            self.snapshot_dirty = true;
            return;
        }
        self.snapshot_dirty = false;
        self.request_snapshot();
    }

    pub(crate) fn mutate_roster<R>(&mut self, change: impl FnOnce(&mut Roster) -> R) -> R {
        let result = change(&mut self.roster);
        if self.roster.take_changed() {
            self.changes.push(Change::Roster);
        }
        result
    }

    pub(crate) fn apply_snapshot(&mut self, object: &Object) {
        self.snapshot_applied = true;
        self.restored_from_cache = false;
        if self.live.enabled {
            self.live_explanations(object.get("tool_explanations").and_then(Value::as_object));
        }
        let changes_before = self.changes.len();
        self.mutate_roster(|r| r.apply_snapshot(object));
        self.restore_notification_badges();
        let roster_changed = self.changes.len() > changes_before;
        if !self.roster_loaded {
            self.roster_loaded = true;
            if !roster_changed {
                self.changes.push(Change::Roster);
            }
        }
        let mut archive_changed = false;
        if let Some(host_count) = object.get("archived_count").and_then(Value::as_u64).map(|n| n as usize) {
            if !self.archived_loaded && !self.archived.agents().is_empty() {
                let empty = serde_json::Map::from_iter([("agents".to_owned(), Value::Array(Vec::new()))]);
                self.archived.apply_snapshot(&empty);
                let _ = self.archived.take_changed();
                self.archived_raw.clear();
                archive_changed = true;
            }
            if !self.archived_raw.is_empty() {
                let before = self.archived_raw.len();
                self.archived_raw.retain(|row| {
                    row.get("session")
                        .and_then(Value::as_str)
                        .is_none_or(|session| self.roster.find(session).is_none())
                });
                if self.archived_raw.len() != before {
                    let wrapper = serde_json::Map::from_iter([("agents".to_owned(), Value::Array(self.archived_raw.clone()))]);
                    self.archived.apply_snapshot(&wrapper);
                    let _ = self.archived.take_changed();
                    archive_changed = true;
                }
            }
            if self.archived_count != Some(host_count) {
                self.archived_count = Some(host_count);
                self.archived_dirty = true;
                archive_changed = true;
            }
            if archive_changed {
                self.changes.push(Change::Archive);
            }
            if self.archived_open && self.archived_dirty && !self.archived_loading {
                self.load_archived_agents();
            }
        } else {
            self.archived_count = None;
            self.archived_loaded = true;
            self.archived_dirty = false;
            self.archived_next_cursor = None;
            self.archived_raw.clear();
            self.archived.apply_snapshot(object);
            archive_changed = self.archived.take_changed();
            if archive_changed {
                self.changes.push(Change::Archive);
            }
        }
        if (!self.roster_saved || roster_changed || archive_changed)
            && let Some(cache) = self.transcript_cache.clone()
        {
            self.roster_saved = true;
            let key = self.cache_key.clone();
            let snapshot = object.clone();
            self.runtime.spawn_blocking(move || {
                if let Err(error) = cache.save_roster(&key, &snapshot) {
                    eprintln!("clarp-engine: roster cache: {error}");
                }
            });
        }
        self.schedule_agent_conversations();
        self.coordination_reloads();
        self.transit_snapshot();
        self.open_shown_panes();
        if self.lifecycle_snapshot(object) {
            return;
        }
        let selected_known =
            self.roster.find(&self.selected).is_some() || self.selected.starts_with("pair:") || self.reads_peer_session(&self.selected);
        if (self.selected.is_empty() || !selected_known) && !self.peer {
            // A restored layout reopens its active chat when it still exists.
            let restored = std::mem::take(&mut self.restored_session);
            let first = Some(restored)
                .filter(|s| self.roster.find(s).is_some() || s.starts_with("pair:") || self.reads_peer_session(s))
                .or_else(|| self.roster.first_session().map(str::to_owned));
            match first {
                Some(first) if !self.waiting_for_session_choice => self.select(&first),
                _ if !self.selected.is_empty() => {
                    self.selected.clear();
                    self.changes.push(Change::Selection);
                }
                _ => {}
            }
        }
        // Caches behind the Host's head, or on a dead conversation, catch up.
        // Following the panes, a new stream's `stream` event does this for
        // the chats it streams in full, and hidden ones wait for their pane.
        if self.viewport_streaming() {
            return;
        }
        let stale: Vec<(String, bool)> = self
            .conversations
            .iter()
            .filter_map(|(session, conversation)| {
                let agent = self.roster.find(session)?;
                if !conversation.conversation_id().is_empty()
                    && !agent.conversation_id.is_empty()
                    && conversation.conversation_id() != agent.conversation_id
                {
                    Some((session.clone(), true))
                } else if conversation.latest_revision() != agent.head_revision {
                    Some((session.clone(), false))
                } else {
                    None
                }
            })
            .collect();
        for (session, tail) in stale {
            if tail {
                self.request_tail(&session, false);
            } else {
                self.request_delta(&session);
            }
        }
    }

    // ---- agent-to-agent rooms --------------------------------------------

    pub(crate) fn load_agent_conversations(&mut self) {
        if self.rooms_in_flight {
            self.rooms_dirty = true;
            return;
        }
        if self.token.is_empty() || self.rooms_unsupported {
            return;
        }
        self.rooms_in_flight = true;
        self.api.get("agent-conversations", "/agent-conversations", &[]);
    }

    pub(crate) fn schedule_agent_conversations(&mut self) {
        self.rooms_refresh += 1;
        self.after(Duration::from_millis(400), Message::RoomsDue(self.rooms_refresh));
    }

    pub(crate) fn seen_key(&self, conversation_id: &str) -> String {
        clarp_core::settings::agent_conversation_seen_key(&self.base_url, conversation_id)
    }

    pub(crate) fn seen_revision(&self, conversation_id: &str) -> i64 {
        self.settings.integer(&self.seen_key(conversation_id), 0)
    }

    pub(crate) fn mark_agent_conversation_seen(&mut self, conversation_id: &str, revision: i64) {
        if conversation_id.is_empty() || revision <= 0 {
            return;
        }
        if revision > self.seen_revision(conversation_id) {
            let key = self.seen_key(conversation_id);
            self.settings.set(&key, revision);
        }
        let mut changed = false;
        for room in &mut self.rooms {
            if room.get("conversation_id").and_then(Value::as_str) == Some(conversation_id)
                && room.get("unread").and_then(Value::as_bool) == Some(true)
            {
                room["unread"] = json!(false);
                changed = true;
            }
        }
        if changed {
            self.changes.push(Change::Rooms);
        }
    }

    pub(crate) fn apply_agent_conversations(&mut self, conversations: &[Value]) {
        let mut rooms = Vec::new();
        let mut behind = Vec::new();
        for room in conversations.iter().filter_map(Value::as_object) {
            let id = json::string(room, "conversation_id");
            if !id.starts_with("pair:") {
                continue;
            }
            let latest = room.get("latest_revision").and_then(Value::as_i64).unwrap_or(0);
            if id == self.selected {
                self.mark_agent_conversation_seen(&id, latest);
            }
            let mut room = room.clone();
            room.insert("unread".into(), json!(latest > self.seen_revision(&id)));
            room.insert("session".into(), json!(id));
            rooms.push(Value::Object(room));
            if self.conversations.get(&id).is_some_and(|c| c.latest_revision() < latest) {
                behind.push(id);
            }
        }
        for id in behind {
            self.request_delta(&id);
        }
        if self.rooms != rooms {
            self.rooms = rooms;
            self.changes.push(Change::Rooms);
        }
    }

    pub(crate) fn refresh_pair_conversations_for(&mut self, session: &str) {
        let agent_id = self.roster.find(session).map(|a| a.agent_id.clone()).unwrap_or_default();
        if !agent_id.is_empty() {
            let related: Vec<String> =
                self.conversations.keys().filter(|id| id.starts_with("pair:") && id.contains(&agent_id)).cloned().collect();
            for id in related {
                self.request_delta(&id);
            }
        }
        self.schedule_agent_conversations();
    }

}
