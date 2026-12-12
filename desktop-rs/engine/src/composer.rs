//! The composer's state (the Qt controller's drafts and composer
//! attachments): a draft and its attachments belong to the chat on this
//! Host, not to a pane, and survive a restart in settings.

use std::time::Duration;

use clarp_core::json::{self, Object};
use serde_json::{Value, json};

use crate::{Change, Engine, Message};
use clarp_core::tr;

// i18n-screen: composer

/// Drafts change on every keystroke; writing settings per key blocked typing
/// in the C++ client, so text waits in memory until the composer has been
/// idle this long (or the engine closes).
pub(crate) const DRAFT_FLUSH_DELAY: Duration = Duration::from_millis(1000);

impl Engine {
    /// A peer chat's draft is kept here, under its Host's server id and its
    /// session (never under an address, which can change).
    fn draft_key(&self, session: &str) -> String {
        if let Some((server_id, local)) = clarp_core::all_hosts::split(session) {
            return format!("{}/text", clarp_core::settings::draft_scope_key(&format!("clarp-server:{server_id}"), local));
        }
        format!("{}/text", clarp_core::settings::draft_scope_key(&self.base_url, session))
    }

    fn attachments_key(&self, session: &str) -> String {
        format!("{}/attachments", clarp_core::settings::draft_scope_key(&self.base_url, session))
    }

    pub fn draft(&self, session: &str) -> String {
        if session.is_empty() {
            return String::new();
        }
        let key = self.draft_key(session);
        match self.pending_drafts.get(&key) {
            Some(text) => text.clone(),
            None => self.settings.string(&key, ""),
        }
    }

    pub fn set_draft(&mut self, session: &str, text: &str) {
        if session.is_empty() {
            return;
        }
        let cache_hit = self
            .last_draft_key
            .as_ref()
            .is_some_and(|(base, s, _)| base == &self.base_url && s == session);
        if !cache_hit {
            let key = self.draft_key(session);
            self.last_draft_key = Some((self.base_url.clone(), session.to_owned(), key));
        }
        let key = self.last_draft_key.as_ref().map(|(_, _, k)| k.as_str()).unwrap_or_default();
        let unchanged = match self.pending_drafts.get(key) {
            Some(current) => current == text,
            None => self.settings.get(key).and_then(Value::as_str).unwrap_or("") == text,
        };
        if unchanged {
            return;
        }
        if let Some(slot) = self.pending_drafts.get_mut(key) {
            slot.clear();
            slot.push_str(text);
        } else {
            self.pending_drafts.insert(key.to_owned(), text.to_owned());
        }
        self.draft_flush_deadline = Some(std::time::Instant::now() + DRAFT_FLUSH_DELAY);
        if !self.draft_flush_scheduled {
            self.draft_flush_scheduled = true;
            self.draft_flush_token += 1;
            self.after(DRAFT_FLUSH_DELAY, Message::DraftsDue(self.draft_flush_token));
        }
    }

    pub(crate) fn drafts_due(&mut self, token: u64) {
        if token != self.draft_flush_token {
            return;
        }
        self.draft_flush_scheduled = false;
        if self.pending_drafts.is_empty() {
            self.draft_flush_deadline = None;
            return;
        }
        let now = std::time::Instant::now();
        if let Some(deadline) = self.draft_flush_deadline
            && deadline > now
        {
            self.draft_flush_scheduled = true;
            self.draft_flush_token += 1;
            self.after(deadline.saturating_duration_since(now), Message::DraftsDue(self.draft_flush_token));
            return;
        }
        self.draft_flush_deadline = None;
        self.flush_drafts();
    }

    pub fn flush_drafts(&mut self) {
        self.draft_flush_deadline = None;
        for (key, text) in std::mem::take(&mut self.pending_drafts) {
            if text.is_empty() {
                self.settings.remove(&key);
            } else {
                self.settings.set(&key, text);
            }
        }
    }

    pub fn attachments(&self, session: &str) -> Vec<Value> {
        on_peer!(self.peer_ref(session), |engine, local| engine.attachments(local));
        if session.is_empty() {
            return Vec::new();
        }
        self.settings.get(&self.attachments_key(session)).and_then(Value::as_array).cloned().unwrap_or_default()
    }

    fn store_attachments(&mut self, session: &str, attachments: Vec<Value>) {
        on_peer!(self.peer_mut(session), |engine, local| engine.store_attachments(local, attachments));
        if session.is_empty() {
            return;
        }
        let key = self.attachments_key(session);
        if attachments.is_empty() {
            self.settings.remove(&key);
        } else {
            self.settings.set(&key, Value::Array(attachments));
        }
        self.changes.push(Change::Composer(session.to_owned()));
    }

    /// Every attachment has a path and finished uploading.
    pub fn can_send(&self, session: &str) -> bool {
        clarp_core::attachments::can_send(&self.attachments(session))
    }

    pub fn uploading(&self) -> bool {
        !self.pending_uploads.is_empty()
    }

    /// The Host reads files where they are: auto-enabled for loopback Hosts
    /// (`127.0.0.1`, `localhost`, `::1`), or when `CLARP_SHARED_FILESYSTEM_HOST`
    /// or the per-Host manual override says so.
    pub fn shared_filesystem(&self) -> bool {
        let override_host = std::env::var("CLARP_SHARED_FILESYSTEM_HOST").unwrap_or_default();
        if !override_host.trim().is_empty() && clarp_core::settings::normalized_base_url(&override_host) == self.base_url {
            return true;
        }
        let default = clarp_core::settings::is_loopback_url(&self.base_url);
        self.settings.boolean(&clarp_core::settings::shared_filesystem_key(&self.base_url), default)
    }

    /// Trusts (or stops trusting) this Host with local paths.
    pub fn set_shared_filesystem(&mut self, shared: bool) {
        let key = clarp_core::settings::shared_filesystem_key(&self.base_url);
        self.settings.set(&key, shared);
        self.changes.push(Change::Preferences);
    }

    /// Attaches a local file to the chat's composer: referenced in place on
    /// a shared filesystem, else uploaded to `/upload`.
    pub fn attach_file(&mut self, session: &str, path: &std::path::Path) {
        on_peer!(self.peer_mut(session), |engine, local| engine.attach_file(local, path));
        let metadata = std::fs::metadata(path).ok();
        let valid = metadata.as_ref().is_some_and(|m| m.is_file() && m.len() > 0 && m.len() <= clarp_core::attachments::MAX_UPLOAD_BYTES);
        if !valid || session.is_empty() {
            // i18n: composer, error banner when attaching a file that cannot be read or is too big
            self.set_error(&tr!("Choose a readable file no larger than 50 MB"));
            return;
        }
        let canonical = std::fs::canonicalize(path).unwrap_or_else(|_| path.to_owned());
        let name = canonical.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
        let bytes = match std::fs::read(&canonical) {
            Ok(bytes) => bytes,
            Err(error) => {
                eprintln!("Engine: could not read {}: {error}", canonical.display());
                // i18n: composer, error banner: an attached file could not be read; {} is its name
                self.set_error(&tr!("Could not read {}", name));
                return;
            }
        };
        let content_type = clarp_core::attachments::content_type(&name, &bytes[..bytes.len().min(64)]);
        let id = uuid::Uuid::new_v4().to_string();
        let mut attachments = self.attachments(session);
        if self.shared_filesystem() {
            attachments.push(json!({"id": id, "path": canonical.to_string_lossy(), "name": name,
                                    "content_type": content_type, "local": true, "status": "ready"}));
            self.store_attachments(session, attachments);
            return;
        }
        let tag = format!("composer-upload:{id}");
        let pending = json!({"session": session, "id": id, "name": name, "content_type": content_type,
                             "local_source": canonical.to_string_lossy(), "status": "uploading"});
        self.pending_uploads.insert(tag.clone(), pending.as_object().cloned().unwrap_or_default());
        attachments.push(pending);
        self.store_attachments(session, attachments);
        let encoded_name = clarp_core::endpoint::percent_encode_segment(&name);
        self.api.post_bytes(&tag, "/upload", bytes, &content_type, &[("X-File-Name", &encoded_name), ("X-Session", session), ("X-Upload-ID", &id)]);
    }

    pub fn remove_attachment(&mut self, session: &str, id: &str) {
        on_peer!(self.peer_mut(session), |engine, local| engine.remove_attachment(local, id));
        self.pending_uploads.retain(|_, pending| !(json::string(pending, "session") == session && json::string(pending, "id") == id));
        let mut attachments = self.attachments(session);
        let before = attachments.len();
        attachments.retain(|a| a.get("id").and_then(Value::as_str) != Some(id));
        if attachments.len() != before {
            self.store_attachments(session, attachments);
        }
    }

    /// Sends the composer's text with its attachments' paths; false (and
    /// nothing sent) while an attachment is not ready or there is nothing
    /// to send. `queue_if_busy` (Ctrl+Enter) waits for the running turn.
    pub fn send_composer(&mut self, session: &str, text: &str, queue_if_busy: bool) -> bool {
        self.send_composer_to(session, session, text, queue_if_busy)
    }

    /// Sends `session`'s composer (its text and attachments) to `target`'s
    /// chat: an @-mention of another agent (`/send` to its session).
    pub fn send_composer_to(&mut self, session: &str, target: &str, text: &str, queue_if_busy: bool) -> bool {
        self.send_composer_with_mode(session, target, text, queue_if_busy, None)
    }

    /// Sends the composer with the choice from Send's menu for this message.
    pub fn send_composer_with_mode(&mut self, session: &str, target: &str, text: &str, queue_if_busy: bool, mode: Option<clarp_core::send_while_working::Mode>) -> bool {
        let Some(outbound) = clarp_core::attachments::outbound_text(text, &self.attachments(session)) else {
            // i18n: composer, error banner on Send while attachments still upload
            self.set_error(&tr!("Wait for attachments to finish uploading or remove them"));
            return false;
        };
        if session.is_empty() || target.is_empty() || outbound.is_empty() {
            return false;
        }
        self.set_draft(session, "");
        self.store_attachments(session, Vec::new());
        self.changes.push(Change::Composer(session.to_owned()));
        if let Some(mode) = mode {
            self.send_next_as(target, mode);
        }
        self.send_to(target, &outbound, queue_if_busy);
        true
    }

    /// Turns queued behind the running one.
    pub fn queue_count(&self, session: &str) -> i32 {
        self.roster().find(session).map_or(0, |a| a.queued_turn_count)
    }

    /// A Stop paused `session`'s queue (the snapshot's or `queue-updated`'s
    /// `queue_paused`).
    pub fn queue_paused(&self, session: &str) -> bool {
        self.roster().find(session).is_some_and(|a| a.queue_paused)
    }

    /// Said before the send, so an exhausted provider is not discovered
    /// through a failed reply.
    pub fn quota_notice(&self, session: &str) -> String {
        self.roster().find(session).map_or_else(String::new, |agent| {
            let label = self.session_tier_label(agent);
            agent.quota_notice_for(chrono::Utc::now(), label.as_deref(), self.session_tiers(session))
        })
    }

    /// An `/upload` answered (`object`) or failed (`None`).
    pub(crate) fn finish_upload(&mut self, tag: &str, object: Option<&Object>) -> bool {
        let Some(pending) = self.pending_uploads.remove(tag) else { return tag.starts_with("composer-upload:") };
        let (session, id) = (json::string(&pending, "session"), json::string(&pending, "id"));
        let server_path = object.map(|o| json::string(o, "path")).unwrap_or_default();
        let mut attachments = self.attachments(&session);
        let Some(slot) = attachments.iter_mut().find(|a| a.get("id").and_then(Value::as_str) == Some(id.as_str())) else {
            self.changes.push(Change::Composer(session));
            return true;
        };
        if server_path.is_empty() {
            slot["status"] = json!("failed");
            self.store_attachments(&session, attachments);
            if object.is_some() {
                // i18n: composer, error banner: the Host's answer to an upload lacked the file's place
                self.set_error(&tr!("Upload completed without a file path"));
            }
            return true;
        }
        slot["path"] = json!(server_path);
        slot["status"] = json!("ready");
        if let Some(name) = object.map(|o| json::string(o, "name")).filter(|n| !n.is_empty()) {
            slot["name"] = json!(name);
        }
        self.store_attachments(&session, attachments);
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Config;
    use clarp_core::settings::Settings;

    fn test_engine() -> Engine {
        Engine::new(
            Config {
                base_url: "http://127.0.0.1:9".into(),
                token: String::new(),
                settings: Settings::in_memory(),
                workspace_store: None,
                keyring: false,
                transcript_cache: None,
                form_events: None,
            },
            || {},
        )
        .unwrap()
    }

    #[test]
    fn rapid_draft_edits_coalesce_into_single_flush_timer() {
        let mut engine = test_engine();
        let mut text = String::new();
        for ch in "hello world from wave four".chars() {
            text.push(ch);
            engine.set_draft("rachel", &text);
        }
        assert_eq!(engine.draft("rachel"), text);
        assert_eq!(engine.draft_flush_token, 1, "rapid edits must reuse one active flush timer");
        assert!(engine.draft_flush_scheduled);
        // Duplicate call with identical text is a no-op.
        engine.set_draft("rachel", &text);
        assert_eq!(engine.draft_flush_token, 1);

        engine.flush_drafts();
        assert!(engine.pending_drafts.is_empty());
        assert_eq!(engine.draft("rachel"), text);
    }
}
