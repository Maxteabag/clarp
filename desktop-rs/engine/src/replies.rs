//! HTTP API reply routing (`handle_reply`, `handle_not_modified`, `handle_json`, `handle_failure`).

use std::collections::HashSet;

use clarp_core::conversation::LoadKind;
use clarp_core::json::{self, Object};
use clarp_net::ApiReply;
use serde_json::Value;

use crate::{
    Change, Engine, SNAPSHOT_ACTIVE_ONLY_PATH, SNAPSHOT_PATH, SNAPSHOT_WITHOUT_ARCHIVED_FEATURE,
};

impl Engine {
    // ---- replies -----------------------------------------------------------

    pub(crate) fn handle_reply(&mut self, reply: ApiReply) {
        match reply {
            ApiReply::Json { tag, mut object } => {
                self.keep_newer_focus(&tag, &mut object);
                self.handle_json(&tag, &object);
            }
            ApiReply::NotModified { tag } => self.handle_not_modified(&tag),
            ApiReply::Failed { tag, message, status } => self.handle_failure(&tag, &message, status),
            ApiReply::Bytes { tag, bytes, content_type } => self.panels_bytes(&tag, &bytes, &content_type),
        }
    }

    pub(crate) fn handle_not_modified(&mut self, tag: &str) {
        if self.panels_not_modified(tag) {
            return;
        }
        if let Some(generation) = tag.strip_prefix("snapshot:") {
            if generation.parse::<u64>().ok() != Some(self.snapshot_generation) {
                return;
            }
            if !self.snapshot_applied {
                self.snapshot_in_flight = false;
                self.api.clear_conditional_etag(SNAPSHOT_PATH);
                self.api.clear_conditional_etag(SNAPSHOT_ACTIVE_ONLY_PATH);
                self.force_snapshot();
                return;
            }
            self.snapshot_not_modified_count += 1;
            self.complete_snapshot_request();
            self.restored_from_cache = false;
            if !self.roster_loaded {
                self.roster_loaded = true;
                self.changes.push(Change::Roster);
            }
            self.open_shown_panes();
            let generation = self.snapshot_generation;
            self.catch_up_snapshot(generation);
        }
    }

    pub(crate) fn handle_json(&mut self, tag: &str, object: &Object) {
        // An answer from a popup the Host holds: the popup offers Undo.
        self.notification_answer_json(tag, object);
        if self.form_events_json(tag, object) {
            return;
        }
        if self.lifecycle_json(tag, object) || self.notifications_json(tag, object) {
            return;
        }
        if self.render_spec_json(tag, object) || self.panels_json(tag, object) {
            return;
        }
        if tag == "agent-conversations" {
            self.rooms_in_flight = false;
            if std::mem::take(&mut self.rooms_dirty) {
                self.schedule_agent_conversations();
            }
            let conversations = object.get("conversations").and_then(Value::as_array).map(Vec::as_slice).unwrap_or(&[]);
            self.apply_agent_conversations(conversations);
            return;
        }
        if tag.starts_with("composer-upload:") {
            self.finish_upload(tag, Some(object));
            return;
        }
        if self.voice_json(tag, object) || self.narrator_json(tag, object) {
            return;
        }
        if self.host_status_json(tag, object) || self.loaded_skills_json(tag, object) || self.stop_json(tag, object) || self.turn_retry_json(tag, object) || self.host_search_json(tag, object) || self.chat_find_json(tag, object) {
            return;
        }
        if tag.starts_with("tool-details:") {
            if let Some((session, message_id)) = self.tool_detail_requests.remove(tag) {
                self.ensure_conversation(&session);
                self.with_conversation(&session, |c| c.apply_tool_details(&message_id, object));
            }
            return;
        }
        if tag == "pairing" {
            self.handle_pairing(object);
            return;
        }
        if self.live_json(tag, object) || self.lanes_json(tag, object) || self.coordination_json(tag, object) || self.transit_json(tag, object) || self.chat_view_json(tag) || self.roster_rows_json(tag, object) || self.send_while_working_json(tag, object) {
            return;
        }
        if tag == "server-info" {
            if self.repair_identity.as_deref().is_some_and(|expected| !clarp_net::probe::same_host(object, expected)) {
                self.set_connecting(false);
                self.set_connection_state("offline");
                // i18n: connection dialog, error when an edited address answers as a different paired Host
                self.set_error(&clarp_core::tr!("This address belongs to a different Host."));
                return;
            }
            self.outage.server_info_attempt = 0;
            self.keep_working_token();
            self.server_name = object.get("name").and_then(Value::as_str).unwrap_or("Pod").to_owned();
            self.server_version = json::string(object, "clarp_version");
            self.server_contract = object.get("contract").and_then(|c| c.get("host").unwrap_or(c).as_u64()).and_then(|n| u32::try_from(n).ok());
            self.server_info_loaded = true;
            self.host_modules = clarp_core::modules::HostModuleManifest::from_server_info(object);
            self.reconcile_features();
            self.changes.push(Change::ServerInfo);
            // A Host that answered is kept for switching back to it.
            let before = clarp_core::hosts::list(&self.settings);
            clarp_core::hosts::remember(&mut self.settings, &self.base_url, &self.server_name);
            clarp_core::hosts::set_identity(&mut self.settings, &self.base_url, "", &json::string(object, "server_id"));
            if clarp_core::hosts::list(&self.settings) != before {
                self.changes.push(Change::Hosts);
            }
            self.set_connecting(false);
            let features_have = |name: &str| {
                object
                    .get("capabilities")
                    .and_then(|c| c.get("features"))
                    .and_then(Value::as_array)
                    .is_some_and(|features| features.iter().any(|f| f.as_str() == Some(name)))
            };
            let without_archived = features_have(SNAPSHOT_WITHOUT_ARCHIVED_FEATURE);
            let stall_offered = clarp_core::stall::offered_by(object);
            let availability_offered = clarp_core::availability::offered_by(object);
            let snapshot_features_changed = without_archived != self.snapshot_without_archived
                || (stall_offered && !self.stall_feature_offered)
                || (availability_offered && !self.availability_feature_offered);
            let enabled_active_only = without_archived && !self.snapshot_without_archived;
            self.snapshot_without_archived = without_archived;
            self.stall_feature_offered = stall_offered;
            self.availability_feature_offered = availability_offered;
            self.mutate_roster(|r| r.set_stall_feature(stall_offered));
            self.mutate_roster(|r| r.set_availability_feature(availability_offered));
            if enabled_active_only && !self.archived_open {
                let empty = serde_json::Map::from_iter([("agents".to_owned(), Value::Array(Vec::new()))]);
                self.archived.apply_snapshot(&empty);
                let _ = self.archived.take_changed();
                self.archived_raw.clear();
                self.archived_loaded = false;
                self.archived_dirty = true;
                self.archived_next_cursor = None;
            }
            if snapshot_features_changed {
                self.api.clear_conditional_etag(SNAPSHOT_PATH);
                self.api.clear_conditional_etag(SNAPSHOT_ACTIVE_ONLY_PATH);
                // Discard any pre-feature-detection snapshot still in flight so
                // an older full snapshot cannot race ahead and populate archived
                // rows after `snapshot_without_archived` turns on.
                self.snapshot_in_flight = false;
                self.snapshot_generation += 1;
                self.snapshot_last = None;
            }
            self.force_snapshot();
            self.live_server_info(object);
            self.coordination_server_info(object);
            self.lanes_server_info(object);
            self.launch_server_info(object);
            self.transit_server_info(object);
            self.chat_view_server_info(object);
            self.roster_rows_server_info(object);
            self.form_events_server_info(object);
            self.stop_server_info(object);
            self.notifications_server_info(object);
            self.search_server_info(object);
            self.queue_server_info(object);
            self.send_while_working_server_info(object);
            self.artifact_summary_server_info(object);
            self.transcription_server_info(object);
            self.loaded_skills_server_info(object);
            self.live_rewatch();
            if !self.selected.is_empty() && !clarp_core::all_hosts::is_peer_session(&self.selected) {
                let selected = self.selected.clone();
                self.request_recoverable_clips(&selected);
            }
            self.sse.start();
        } else if let Some(rest) = tag.strip_prefix("archived-agents:") {
            let (generation, mode) = rest.split_once(':').unwrap_or((rest, "reset"));
            if generation.parse::<u64>().ok() != Some(self.archived_generation) {
                return;
            }
            self.archived_loading = false;
            self.archived_loaded = true;
            let page = object.get("agents").and_then(Value::as_array).map(Vec::as_slice).unwrap_or(&[]);
            if mode == "reset" {
                self.archived_raw = page.to_vec();
            } else {
                let mut seen: HashSet<String> = self
                    .archived_raw
                    .iter()
                    .filter_map(|row| row.get("session").and_then(Value::as_str).map(str::to_owned))
                    .collect();
                for row in page {
                    let key = row.get("session").and_then(Value::as_str).unwrap_or_default();
                    if !key.is_empty() && seen.insert(key.to_owned()) {
                        self.archived_raw.push(row.clone());
                    }
                }
            }
            self.archived_next_cursor = object
                .get("next_cursor")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|cursor| !cursor.is_empty())
                .map(str::to_owned);
            if let Some(total) = object.get("total").and_then(Value::as_u64).map(|n| n as usize) {
                self.archived_count = Some(total);
            }
            let wrapper = serde_json::Map::from_iter([("agents".to_owned(), Value::Array(self.archived_raw.clone()))]);
            self.archived.apply_snapshot(&wrapper);
            let _ = self.archived.take_changed();
            self.changes.push(Change::Archive);
        } else if let Some(generation) = tag.strip_prefix("snapshot:") {
            if generation.parse::<u64>().ok() != Some(self.snapshot_generation) {
                return;
            }
            self.complete_snapshot_request();
            self.apply_snapshot(object);
            // A fresh roster for a catch-up round (`outage.rs`).
            let generation = self.snapshot_generation;
            self.catch_up_snapshot(generation);
        } else if let Some(session) = tag.strip_prefix("log-tail:") {
            self.apply_log(session, object, LoadKind::Tail);
        } else if let Some(session) = tag.strip_prefix("log-replace:") {
            self.apply_log(session, object, LoadKind::Replace);
        } else if let Some(session) = tag.strip_prefix("log-delta:") {
            self.apply_log(session, object, LoadKind::Delta);
        } else if let Some(session) = tag.strip_prefix("log-older:") {
            self.apply_log(session, object, LoadKind::Older);
        } else if let Some(client_id) = tag.strip_prefix("send:") {
            // The 2xx is what makes this send delivered (CLIENT-SEND-500), in
            // the chat that sent it, even after its timer marked it failed.
            if let Some(session) = self.send_answered(client_id) {
                self.send_while_working_send_answer(&session, object);
                self.with_conversation(&session, |c| c.confirm_delivery(client_id));
                self.request_delta(&session);
                self.finish_send_in_flight(&session, client_id);
            }
        }
        // select: and other acknowledgements need no action.
    }

    pub(crate) fn handle_failure(&mut self, tag: &str, message: &str, status: u16) {
        let detail = if status > 0 { format!("{message} (HTTP {status})") } else { message.to_owned() };
        eprintln!("Engine: {tag} failed: {detail}");
        self.stop_failure(tag);
        if self.turn_retry_failure(tag, message, status) || self.form_events_failure(tag, message, status) || self.host_status_failed(tag, &detail) || self.loaded_skills_failure(tag, &detail, status) || self.narrator_failure(tag, status) || self.live_failure(tag, &detail, status) || self.lanes_failure(tag, message, status) || self.coordination_failure(tag, &detail) || self.transit_failure(tag, message, status) || self.chat_view_failure(tag) || self.send_while_working_failure(tag, message) || self.roster_rows_failure(tag, status) || self.host_search_failure(tag, message, status) || self.chat_find_failure(tag, message, status) {
            return;
        }
        if tag == "desktop-presence" || tag == "application-activity" || tag == "client-event" {
            // Older or offline Hosts ignore these optional leases and
            // diagnostics: say so once, never as a chat error.
            if self.quiet_failures.insert(tag.to_owned()) {
                eprintln!("Engine: {tag} is not accepted by this Host: {detail}");
            }
            return;
        }
        if self.lifecycle_failure(tag, message, status) || self.notifications_failure(tag, &detail) {
            return;
        }
        if self.render_spec_failure(tag, message, status) || self.panels_failure(tag, message, status) {
            return;
        }
        if tag.starts_with("composer-upload:") {
            self.finish_upload(tag, None);
            self.set_error(&if status > 0 { format!("{message} (HTTP {status})") } else { message.to_owned() });
            return;
        }
        if let Some((session, message_id)) = self.tool_detail_requests.remove(tag) {
            // Left available, so opening the row again retries.
            eprintln!("Engine: tool details for {session}/{message_id} failed ({status}): {message}");
            return;
        }
        if let Some(rest) = tag.strip_prefix("archived-agents:") {
            let (generation, _) = rest.split_once(':').unwrap_or((rest, ""));
            if generation.parse::<u64>().ok() == Some(self.archived_generation) {
                self.archived_loading = false;
                self.archived_dirty = true;
            }
            return;
        }
        if let Some(generation) = tag.strip_prefix("snapshot:") {
            // Not a banner: the explorer and the switcher say the list is
            // stale, and the engine retries on its own.
            if generation.parse::<u64>().ok() == Some(self.snapshot_generation) {
                self.snapshot_failed(&detail);
                self.catch_up_snapshot_failed(status);
            }
            return;
        }
        if tag == "agent-conversations" {
            self.rooms_in_flight = false;
            if std::mem::take(&mut self.rooms_dirty) {
                self.schedule_agent_conversations();
            }
            // A Host without this route simply has no pair rooms to show; it
            // is said once and not asked again until the next connection.
            if status == 404 {
                if !self.rooms_unsupported {
                    eprintln!("clarp-engine: this Host has no pair conversations (GET /agent-conversations: HTTP 404)");
                }
                self.rooms_unsupported = true;
            } else {
                eprintln!("clarp-engine: agent conversations failed: {message} (HTTP {status})");
            }
            if !self.rooms.is_empty() {
                self.rooms.clear();
                self.changes.push(Change::Rooms);
            }
            return;
        }
        let detail = if status > 0 { format!("{message} (HTTP {status})") } else { message.to_owned() };
        // On the way to the Host, a read: kept quiet, tried again, caught up.
        if self.outage_read_failed(tag, &detail, status) {
            return;
        }
        self.set_error(&detail);
        self.error_source = tag.to_owned();
        // No HTTP status: the Host was unreachable. Reconnecting answers it.
        self.error_is_transport = status == 0;
        if tag == "server-info" || tag == "pairing" {
            self.set_connecting(false);
            self.set_connection_state(if status == 401 { "unauthorized" } else { "offline" });
        } else if tag.starts_with("log-") {
            let session = tag.split_once(':').map(|(_, s)| s.to_owned()).unwrap_or_default();
            self.log_in_flight.remove(&session);
            self.pending_log_mode.remove(&session);
            self.with_conversation(&session, |c| {
                c.set_loading(false);
                c.set_error(&detail);
            });
            self.viewport_log_settled(&session);
            // The Host answered (with a refusal): a catch-up round has
            // nothing more to read for this chat.
            let answered = self.outage.log_sent.remove(&session);
            self.catch_up_log(&session, answered);
        } else if let Some(client_id) = tag.strip_prefix("send:") {
            // The chat that sent it, also after its timer marked it failed.
            let owner = self.send_answered(client_id);
            let timed = self.deliveries.remove(client_id).map(|(session, _)| session);
            if let Some(session) = timed.or(owner) {
                // The Host answered with a reason (e.g. 413 'too long for this
                // agent'): the bubble says it, so Resend is not pressed blindly.
                let reason = if status > 0 { message } else { "" };
                self.with_conversation(&session, |c| c.mark_delivery_failed_because(client_id, reason));
                self.finish_send_in_flight(&session, client_id);
            }
            if !self.has_active_sends() {
                self.set_sending(false);
            }
        }
    }
}
