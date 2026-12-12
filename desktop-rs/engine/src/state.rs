//! Engine read queries, preference accessors, archive pagination, and presentation helpers.

use std::collections::HashSet;

use clarp_core::conversation::Conversation;
use clarp_core::features::{DesktopFeatureRegistry, FeatureDataRequirement};
use clarp_core::json::{self, Object};
use clarp_core::protocol::{Agent, display_name};
use clarp_core::roster::Roster;
use clarp_core::settings::{FontEdit, Settings};
use serde_json::Value;

use crate::{ARCHIVED_PAGE_LIMIT, Change, Engine, HIDDEN_INACTIVE_CONVERSATIONS, blocks, roster_freshness};

impl Engine {
    // ---- queries -------------------------------------------------------

    pub fn base_url(&self) -> &str {
        &self.base_url
    }
    pub fn connected(&self) -> bool {
        self.connected
    }
    pub fn connecting(&self) -> bool {
        self.connecting
    }
    pub fn connection_state(&self) -> &str {
        &self.connection_state
    }
    pub fn error(&self) -> &str {
        &self.error
    }
    pub fn server_version(&self) -> &str {
        &self.server_version
    }
    pub fn server_name(&self) -> &str {
        &self.server_name
    }
    /// The chat list: this Host's agents, or with "Chats from all paired
    /// Hosts" on and another Host read, every Host's (`peers.rs`).
    pub fn roster(&self) -> &Roster {
        self.peers.merged.as_ref().unwrap_or(&self.roster)
    }
    /// The Host's `server_id` from `/server-info` (empty before it answered).
    pub fn server_id(&self) -> &str {
        &self.server_id
    }
    /// The Host's parsed `/server-info` module manifest.
    pub fn host_modules(&self) -> &clarp_core::modules::HostModuleManifest {
        &self.host_modules
    }
    /// Parsed `/server-info` module manifests for this Host and every connected peer Host.
    pub fn all_host_modules(&self) -> Vec<&clarp_core::modules::HostModuleManifest> {
        let mut manifests = Vec::with_capacity(self.peers.list.len() + 1);
        manifests.push(&self.host_modules);
        for peer in &self.peers.list {
            manifests.push(&peer.engine.host_modules);
        }
        manifests
    }
    /// Active Desktop feature registry reconciled against this Host's manifest
    /// and local settings.
    pub fn features(&self) -> &DesktopFeatureRegistry {
        &self.features
    }
    /// Reconciles `self.features` against current local settings and this Host's
    /// `/server-info` module manifest.
    pub fn reconcile_features(&mut self) {
        let host = self.host_modules.clone();
        self.features
            .reconcile_for_settings(&self.settings, Some(&host), &[&host]);
    }
    /// Union of Host SSE event kinds subscribed by currently active features.
    pub fn active_sse_event_kinds(&self) -> &HashSet<&'static str> {
        self.features.active_sse_event_kinds()
    }
    /// True if an incoming SSE event of `event_kind` should be handled for the
    /// currently active features.
    pub fn is_sse_event_allowed(&self, event_kind: &str) -> bool {
        self.features.is_sse_event_allowed(event_kind)
    }
    /// True when at least one active feature declares `requirement`.
    pub fn has_data_requirement(&self, requirement: FeatureDataRequirement) -> bool {
        self.features.has_data_requirement(requirement)
    }
    /// Whether `module` is active for this Host connection (local preset/config
    /// intersected with the Host's `module_manifest` when advertised).
    pub fn module_enabled(&self, module: clarp_core::modules::ClarpModule) -> bool {
        self.features.is_feature_active(module)
    }
    /// Whether `module` is active on this Host or any connected peer Host.
    pub fn module_enabled_across_hosts(&self, module: clarp_core::modules::ClarpModule) -> bool {
        if self.peers.list.is_empty() {
            return self.module_enabled(module);
        }
        let mut manifests = Vec::with_capacity(self.peers.list.len() + 1);
        manifests.push(&self.host_modules);
        for peer in &self.peers.list {
            manifests.push(&peer.engine.host_modules);
        }
        clarp_core::modules::module_enabled_any_host(&self.settings, &manifests, module)
    }
    /// Whether this Host needs the global `/artifacts` and `/attention` feed.
    pub fn needs_artifacts_and_attention_feed(&self) -> bool {
        self.features
            .has_data_requirement(FeatureDataRequirement::ArtifactsFeed)
    }
    /// Whether this Host needs transcription capabilities (`/transcription-capabilities`).
    pub fn needs_transcription_capabilities(&self) -> bool {
        self.features
            .has_data_requirement(FeatureDataRequirement::TranscriptionCapabilities)
    }
    /// Whether this Host needs voice playback & TTS capabilities (`/tts/providers`, `/clips/recoverable`).
    pub fn needs_voice_playback(&self) -> bool {
        self.features
            .has_data_requirement(FeatureDataRequirement::VoicePlayback)
    }
    /// Whether the roster is current, being fetched, or stale since a
    /// failed snapshot (kept while the engine retries).
    pub fn roster_freshness(&self) -> roster_freshness::State {
        self.freshness.state()
    }
    pub fn archived(&self) -> &Roster {
        &self.archived
    }
    /// Total archived agent count (from `archived_count` on active-only snapshots,
    /// else the number of rows currently in `archived()`).
    pub fn archived_count(&self) -> usize {
        self.archived_count.unwrap_or_else(|| self.archived.agents().len())
    }
    pub fn archived_loading(&self) -> bool {
        self.archived_loading
    }
    pub fn has_more_archived(&self) -> bool {
        self.archived_next_cursor.is_some()
    }
    /// Whether this Host advertises active-only snapshot sync (`snapshot_without_archived`).
    pub fn snapshot_without_archived(&self) -> bool {
        self.snapshot_without_archived
    }
    /// Number of `/agents/snapshot` refreshes satisfied by HTTP 304 Not Modified.
    pub fn snapshot_not_modified_count(&self) -> u64 {
        self.snapshot_not_modified_count
    }
    /// Tracks whether the UI currently displays the Archived list; opening it
    /// lazily loads `/agents/archived` when active-only snapshots are enabled.
    pub fn set_archived_open(&mut self, open: bool) {
        self.archived_open = open;
        if open {
            self.load_archived_agents();
        }
    }
    /// Lazily fetches the first page of archived agents (`GET /agents/archived`)
    /// when the Host supports active-only snapshots and the archive is not yet
    /// loaded (or has changed since the last fetch).
    pub fn load_archived_agents(&mut self) {
        if !self.snapshot_without_archived || self.archived_loading {
            return;
        }
        if self.archived_loaded && !self.archived_dirty {
            return;
        }
        self.archived_generation += 1;
        self.archived_loading = true;
        self.archived_dirty = false;
        self.archived_next_cursor = None;
        let path = format!("/agents/archived?limit={ARCHIVED_PAGE_LIMIT}");
        self.api.get_with_timeout(&format!("archived-agents:{}:reset", self.archived_generation), &path, self.snapshot_timeout);
    }
    /// Loads the next page of archived agents when `has_more_archived()` is true.
    pub fn load_more_archived_agents(&mut self) {
        if !self.snapshot_without_archived || self.archived_loading {
            return;
        }
        let Some(cursor) = self.archived_next_cursor.clone() else {
            return;
        };
        self.archived_generation += 1;
        self.archived_loading = true;
        let path = format!(
            "/agents/archived?limit={ARCHIVED_PAGE_LIMIT}&cursor={}",
            clarp_core::endpoint::percent_encode_segment(&cursor)
        );
        self.api.get_with_timeout(&format!("archived-agents:{}:more", self.archived_generation), &path, self.snapshot_timeout);
    }
    pub(crate) fn reset_archive_state(&mut self) {
        let empty = serde_json::Map::from_iter([("agents".to_owned(), Value::Array(Vec::new()))]);
        self.archived.apply_snapshot(&empty);
        let _ = self.archived.take_changed();
        self.snapshot_without_archived = false;
        self.snapshot_applied = false;
        self.stall_feature_offered = false;
        self.availability_feature_offered = false;
        self.archived_count = None;
        self.archived_loaded = false;
        self.archived_loading = false;
        self.archived_dirty = false;
        self.archived_next_cursor = None;
        self.archived_raw.clear();
        self.archived_generation += 1;
    }
    pub(crate) fn note_archive_mutation(&mut self, session: &str, archived: bool) {
        self.archived_dirty = true;
        if !archived && self.snapshot_without_archived {
            let before = self.archived_raw.len();
            self.archived_raw.retain(|row| row.get("session").and_then(Value::as_str) != Some(session));
            let mut changed = self.archived_raw.len() != before;
            if changed {
                let wrapper = serde_json::Map::from_iter([("agents".to_owned(), Value::Array(self.archived_raw.clone()))]);
                self.archived.apply_snapshot(&wrapper);
                let _ = self.archived.take_changed();
            }
            if let Some(count) = self.archived_count.as_mut()
                && *count > 0
            {
                *count -= 1;
                changed = true;
            }
            if changed {
                self.changes.push(Change::Archive);
            }
        }
    }
    /// Agent-to-agent rooms (`pair:` conversations), each with `unread`.
    pub fn rooms(&self) -> &[Value] {
        &self.rooms
    }
    pub fn unread_rooms(&self) -> usize {
        self.rooms.iter().filter(|room| room.get("unread").and_then(Value::as_bool) == Some(true)).count()
    }
    pub fn room(&self, conversation_id: &str) -> Option<&Object> {
        self.rooms
            .iter()
            .filter_map(Value::as_object)
            .find(|room| room.get("conversation_id").and_then(Value::as_str) == Some(conversation_id))
    }
    /// The name a chat shows: an agent's, or a room's title.
    pub fn chat_name(&self, session: &str) -> String {
        on_peer!(self.peer_ref(session), |engine, local| engine.chat_name(local));
        if session.starts_with("pair:") {
            let title = self.room(session).map(|r| json::string(r, "title")).unwrap_or_default();
            // i18n: chat title of a conversation between agents that has no title of its own
            return if title.is_empty() { clarp_core::tr!("Agent conversation") } else { title };
        }
        self.roster.find(session).map_or_else(|| session.to_owned(), |a| display_name(a).to_owned())
    }
    pub fn selected_session(&self) -> &str {
        &self.selected
    }
    pub fn selected_agent(&self) -> Option<&Agent> {
        self.roster().find(&self.selected)
    }
    pub fn conversation(&self, session: &str) -> Option<&Conversation> {
        on_peer!(self.peer_ref(session), |engine, local| engine.conversation(local));
        self.conversations.get(session)
    }

    /// Number of full conversations currently retained in RAM for this Host.
    pub fn loaded_conversation_count(&self) -> usize {
        self.conversations.len()
    }

    /// Releases non-essential in-memory caches (evicting older inactive
    /// conversations, clearing presentation/block/transient caches) when the
    /// window is hidden or occluded.
    pub fn trim_memory(&mut self) {
        self.evict_inactive_conversations(HIDDEN_INACTIVE_CONVERSATIONS);
        self.presentation_cache.clear();
        self.updates.clear_transient_caches();
        blocks::clear_caches();
        for peer in &mut self.peers.list {
            peer.engine.trim_memory();
        }
    }
    pub fn sending(&self) -> bool {
        self.sending
    }
    /// Whether a `/log` request for this chat is still out (tests, benchmarks).
    pub fn log_pending(&self, session: &str) -> bool {
        on_peer!(self.peer_ref(session), |engine, local| engine.log_pending(local));
        self.log_in_flight.contains(session)
    }
    /// Whether a `/log` request for this chat is in flight, queued behind an
    /// active read, or deferred by viewport streaming until the chat is shown.
    pub fn log_waiting(&self, session: &str) -> bool {
        on_peer!(self.peer_ref(session), |engine, local| engine.log_waiting(local));
        self.log_in_flight.contains(session)
            || self.pending_log_mode.contains_key(session)
            || self.live.viewport.deferred.contains_key(session)
    }
    pub fn muted(&self) -> bool {
        self.muted
    }
    /// A conversation as the transcript shows it: tool activity grouped
    /// and collapsed per the activity mode (`clarp_core::presentation`).
    pub fn presented(&mut self, session: &str) -> Vec<clarp_core::presentation::PresentedRow> {
        on_peer!(self.peer_mut(session), |engine, local| engine.presented(local));
        self.present_with_explanations(session, &Default::default(), &Default::default())
    }
    /// The conversation without the rows in `hide` and without the tools
    /// and cells whose ids are in `strip`: what live item rows show instead.
    pub fn presented_except(
        &mut self,
        session: &str,
        hide: &std::collections::HashSet<String>,
        strip: &std::collections::HashSet<String>,
    ) -> Vec<clarp_core::presentation::PresentedRow> {
        // The chat's own Tool activity (this device's), else the global one.
        let mode = self.chat_activity_mode(session);
        self.presented_as(session, hide, strip, mode)
    }
    pub(crate) fn presented_as(
        &mut self,
        session: &str,
        hide: &std::collections::HashSet<String>,
        strip: &std::collections::HashSet<String>,
        mode: i32,
    ) -> Vec<clarp_core::presentation::PresentedRow> {
        on_peer!(self.peer_mut(session), |engine, local| engine.presented_as(local, hide, strip, mode));
        let global = self.presentation.activity_mode;
        self.presentation.activity_mode = mode;
        let rows = self.present_with_explanations(session, hide, strip);
        self.presentation.activity_mode = global;
        rows
    }
    /// The settings key of a chat's own choices on this device (#653):
    /// `@<server_id>/<session>`.
    pub(crate) fn chat_key(&self, session: &str) -> String {
        clarp_core::presentation::chat_key(&self.server_id, session)
    }
    /// A chat's own Tool activity on this device, if it has one (None:
    /// Follow Settings).
    pub fn chat_activity_choice(&self, session: &str) -> Option<i32> {
        clarp_core::presentation::chat_activity(&self.settings, &self.chat_key(session))
    }
    /// The Tool activity a chat shows: its own choice, else the global one.
    pub fn chat_activity_mode(&self, session: &str) -> i32 {
        self.chat_activity_choice(session).unwrap_or(self.presentation.activity_mode)
    }
    /// Sets a chat's own Tool activity (None: it follows the global one).
    pub fn set_chat_activity(&mut self, session: &str, mode: Option<i32>) {
        let key = self.chat_key(session);
        if key.is_empty() || self.chat_activity_choice(session) == mode {
            return;
        }
        clarp_core::presentation::set_chat_activity(&mut self.settings, &key, mode);
        self.changes.push(Change::Preferences);
        self.changes.push(Change::Conversation(session.to_owned()));
    }
    /// Fetches the tool calls of a message the Host sent without them
    /// (`tool_details_available`), once per message at a time.
    pub fn load_tool_details(&mut self, session: &str, message_id: &str) {
        on_peer!(self.peer_mut(session), |engine, local| engine.load_tool_details(local, message_id));
        if session.is_empty()
            || message_id.is_empty()
            || self.tool_detail_requests.values().any(|(s, m)| s == session && m == message_id)
        {
            return;
        }
        let tag = format!("tool-details:{}", uuid::Uuid::new_v4());
        self.tool_detail_requests.insert(tag.clone(), (session.to_owned(), message_id.to_owned()));
        self.api.get(&tag, "/message-tool-details", &[("session", session), ("message_id", message_id)]);
    }
    /// Opens or closes a group of old activity.
    pub fn toggle_group(&mut self, group_id: &str) {
        for peer in &mut self.peers.list {
            peer.engine.presentation.toggle_group(group_id);
        }
        self.presentation.toggle_group(group_id);
        let selected = self.selected.clone();
        self.changes.push(Change::Conversation(selected));
    }
    /// 0 grouped, 1 always visible, 2 group old, 3 hidden
    /// (C++ `activityDisplayMode`, extended with hidden).
    pub fn activity_mode(&self) -> i32 {
        self.presentation.activity_mode
    }
    pub fn set_activity_mode(&mut self, mode: i32) {
        let mode = mode.clamp(0, clarp_core::presentation::HIDE_WHEN_DONE);
        if self.presentation.activity_mode != mode {
            self.presentation.activity_mode = mode;
            self.settings.set("conversation/activityDisplayMode", i64::from(mode));
            self.settings.set("conversation/toolsVisible", mode == clarp_core::presentation::ALWAYS_VISIBLE);
            self.changes.push(Change::Preferences);
            let selected = self.selected.clone();
            self.changes.push(Change::Conversation(selected));
        }
    }
    pub fn show_when_ready(&self) -> bool {
        self.presentation.show_when_ready
    }
    pub fn set_show_when_ready(&mut self, value: bool) {
        if self.presentation.show_when_ready != value {
            self.presentation.show_when_ready = value;
            self.settings.set("conversation/showWhenReady", value);
            self.changes.push(Change::Preferences);
            let selected = self.selected.clone();
            self.changes.push(Change::Conversation(selected));
        }
    }

    /// The reading theme's id, remembered (C++ `setReadingTheme`).
    pub fn reading_theme(&self) -> String {
        clarp_core::prefs::theme_of(&self.settings)
    }
    pub fn set_reading_theme(&mut self, id: &str) {
        let id = clarp_core::reading_theme::normalized_theme_id(id);
        if id != self.reading_theme() {
            self.settings.set(clarp_core::prefs::THEME_KEY, id);
            self.changes.push(Change::Preferences);
        }
    }

    /// The reader's own font for `theme` (Settings → Font), if any.
    pub fn font_override(&self, theme: &str) -> Option<clarp_core::reading_theme::FontOverride> {
        use clarp_core::reading_theme as reading;
        reading::font_override(self.settings.get(reading::FONT_OVERRIDES_KEY), &reading::normalized_theme_id(theme))
    }
    /// Sets `theme`'s own font, or removes it (None: the theme's default).
    pub fn set_font_override(&mut self, theme: &str, value: Option<clarp_core::reading_theme::FontOverride>) {
        use clarp_core::reading_theme as reading;
        if theme == reading::CUSTOM_ID {
            let edit = FontEdit::new(&self.settings, theme);
            if let Err(error) = self.commit_font_override(&edit, value) {
                eprintln!("settings: {error}");
            }
            return;
        }
        let theme = reading::normalized_theme_id(theme);
        if self.font_override(&theme) == value {
            return;
        }
        let all = reading::with_font_override(self.settings.get(reading::FONT_OVERRIDES_KEY), &theme, value.as_ref());
        if all.as_object().is_some_and(serde_json::Map::is_empty) {
            self.settings.remove(reading::FONT_OVERRIDES_KEY);
        } else {
            self.settings.set(reading::FONT_OVERRIDES_KEY, all);
        }
        self.changes.push(Change::Preferences);
    }

    pub fn commit_font_override(&mut self, edit: &FontEdit, value: Option<clarp_core::reading_theme::FontOverride>) -> Result<(), String> {
        edit.commit(&mut self.settings, value.as_ref())?;
        self.changes.push(Change::Preferences);
        Ok(())
    }

    /// Voice replies on or off, remembered (C++ `setMuted`).
    pub fn set_muted(&mut self, muted: bool) {
        if self.muted != muted {
            self.muted = muted;
            self.settings.set("audio/muted", muted);
            self.changes.push(Change::Preferences);
        }
    }
    /// Reads the preferences the engine keeps a copy of (voice, streaming,
    /// tool activity and detail) from the settings again: they were changed
    /// through `clarp_core::prefs` or by editing the settings file.
    pub fn reload_preferences(&mut self) {
        let muted = self.settings.boolean("audio/muted", true);
        if self.muted != muted {
            self.muted = muted;
        }
        let show = self.settings.boolean("conversation/showWhenReady", false);
        if self.presentation.show_when_ready != show {
            self.presentation.show_when_ready = show;
            let selected = self.selected.clone();
            self.changes.push(Change::Conversation(selected));
        }
        let tools_visible = self.settings.boolean("conversation/toolsVisible", false);
        let mode = self
            .settings
            .integer("conversation/activityDisplayMode", i64::from(tools_visible))
            .clamp(0, i64::from(clarp_core::presentation::HIDE_WHEN_DONE)) as i32;
        if self.presentation.activity_mode != mode {
            self.set_activity_mode(mode);
        }
        let level = self.settings.integer("experiments/toolDetailLevel", 0).clamp(0, 4) as i32;
        if self.narrator_detail_level() != level {
            self.set_narrator_detail_level(level);
        }
        self.reconcile_features();
        self.changes.push(Change::Preferences);
        self.share_preferences_with_peers();
        self.apply_all_hosts();
    }
    pub fn settings(&self) -> &Settings {
        &self.settings
    }
    pub fn settings_mut(&mut self) -> &mut Settings {
        &mut self.settings
    }
    pub fn runtime(&self) -> tokio::runtime::Handle {
        self.runtime.handle().clone()
    }

}

#[cfg(test)]
mod tests {
    use super::{Engine, Settings};
    use crate::Config;
    use clarp_core::prefs;

    #[test]
    fn keyboard_picker_can_select_studio_dark_from_an_unset_theme() {
        let mut settings = Settings::in_memory();
        settings.set(prefs::INTERACTION_MODE_KEY, "keyboard");
        let mut engine = Engine::new(
            Config {
                base_url: "http://127.0.0.1:9".into(),
                token: String::new(),
                settings,
                workspace_store: None,
                keyring: false,
                transcript_cache: None,
                form_events: None,
            },
            || {},
        )
        .unwrap();
        assert!(engine.settings().get(prefs::THEME_KEY).is_none());
        assert_eq!(engine.reading_theme(), "terminal");
        engine.set_reading_theme("studio-dark");
        assert_eq!(engine.reading_theme(), "studio-dark");
        assert_eq!(engine.settings().string(prefs::THEME_KEY, ""), "studio-dark");
    }
}
