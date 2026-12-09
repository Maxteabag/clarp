//! Clarp Stories state on `Engine`: fetches explicit `type=story` artifacts on
//! connect and SSE updates, merges them with recent eligible visual artifacts
//! across primary and peer Hosts, tracks local seen state, and exposes per-agent
//! Story ring state and media download routing.

use std::collections::HashMap;
use std::path::Path;

use clarp_core::all_hosts;
use clarp_core::json::Object;
use clarp_core::modules::ClarpModule;
use clarp_core::stories::{
    AgentStoryGroup, DEFAULT_WINDOW_MS, StoryAgentMeta, StoryRingState, StorySeenStore, build_story_groups,
};
use clarp_core::update_feeds;
use clarp_net::SseSignal;
use serde_json::Value;

use crate::updates::UPDATES_TIMEOUT;
use crate::{Change, Engine};

#[derive(Default)]
pub(crate) struct Stories {
    /// Explicit `type == "story"` artifacts fetched via `GET /artifacts?type=story`.
    items: Vec<Value>,
    /// Local seen-slide store (persisted beside `settings.json` when file-backed).
    seen: StorySeenStore,
    pending: bool,
    owed: bool,
    generation: u64,
    /// Older Hosts that reject `representation=flat-v1` fall back to plain responses.
    plain: bool,
}

impl Stories {
    pub(crate) fn for_settings_path(settings_path: Option<&Path>) -> Self {
        let seen = settings_path
            .and_then(Path::parent)
            .map(|dir| StorySeenStore::load_or_create(dir.join("stories_seen.json")))
            .unwrap_or_else(StorySeenStore::in_memory);
        Self {
            seen,
            ..Self::default()
        }
    }

    pub(crate) fn items(&self) -> &[Value] {
        &self.items
    }
}

fn tag_for(generation: u64) -> String {
    format!("stories:list:{generation}")
}

fn generation_from_tag(tag: &str) -> Option<u64> {
    tag.strip_prefix("stories:list:")?.parse::<u64>().ok()
}

impl Engine {
    /// Fetches explicit `type=story` artifacts from this Host (and listed peers).
    pub fn load_stories(&mut self) {
        if !self.peer {
            for peer in &mut self.peers.list {
                if peer.engine.connected {
                    peer.engine.load_stories();
                }
            }
        }
        if !self.connected || !self.module_enabled(ClarpModule::Stories) {
            if !self.module_enabled(ClarpModule::Stories) && !self.stories.items.is_empty() {
                self.stories.items.clear();
                self.stories.pending = false;
                self.stories.owed = false;
                self.changes.push(Change::Updates);
            }
            return;
        }
        if self.stories.pending {
            self.stories.owed = true;
            return;
        }
        self.stories.pending = true;
        self.stories.owed = false;
        self.stories.generation += 1;
        let tag = tag_for(self.stories.generation);
        self.api.list_story_artifacts(&tag, !self.stories.plain, UPDATES_TIMEOUT);
    }

    /// All active per-agent Story groups (unseen first, most recent first).
    pub fn story_groups(&self) -> Vec<AgentStoryGroup> {
        self.story_groups_at(chrono::Utc::now().timestamp_millis())
    }

    /// Deterministic variant of [`story_groups`](Self::story_groups) for tests.
    pub fn story_groups_at(&self, now_ms: i64) -> Vec<AgentStoryGroup> {
        if !self.module_enabled_across_hosts(ClarpModule::Stories) {
            return Vec::new();
        }
        let agents: Vec<StoryAgentMeta> = self
            .roster()
            .agents()
            .iter()
            .map(|agent| StoryAgentMeta {
                session: agent.session.clone(),
                agent_id: agent.agent_id.clone(),
                display_name: clarp_core::protocol::display_name(agent).to_owned(),
                host: agent.host.clone(),
                is_janitor: agent.janitor,
                is_helper: agent.is_helpers_chat(),
            })
            .collect();

        let update_artifacts = self.update_artifacts();
        let mut combined: Vec<Value> = Vec::with_capacity(update_artifacts.len() + self.stories.items.len());
        combined.extend(update_artifacts.iter().cloned());
        combined.extend(self.stories.items.iter().cloned());

        if !self.peer {
            for peer in &self.peers.list {
                for item in peer.engine.stories.items() {
                    let mut tagged = item.clone();
                    if let Some(obj) = tagged.as_object_mut() {
                        if let Some(local) = obj.get("session").and_then(Value::as_str).map(str::to_owned)
                            && !local.is_empty()
                            && !all_hosts::is_peer_session(&local)
                        {
                            obj.insert("session".into(), Value::String(all_hosts::qualify(&peer.server_id, &local)));
                        }
                        if !peer.label.is_empty() {
                            obj.insert("host".into(), Value::String(peer.label.clone()));
                        }
                    }
                    combined.push(tagged);
                }
            }
        }

        build_story_groups(&combined, &agents, &self.stories.seen, now_ms, DEFAULT_WINDOW_MS)
    }

    /// Active Story group for one agent session, if any.
    pub fn story_group_for_session(&self, session: &str) -> Option<AgentStoryGroup> {
        self.story_groups().into_iter().find(|g| g.session == session)
    }

    /// Map of `session -> StoryRingState` for fast sidebar/overview row refreshes.
    pub fn story_ring_map(&self) -> HashMap<String, StoryRingState> {
        self.story_groups()
            .into_iter()
            .map(|group| {
                let state = group.ring_state();
                (group.session, state)
            })
            .collect()
    }

    /// Ring state for one agent session (`Unseen`, `Seen`, or `None`).
    pub fn story_ring_for_session(&self, session: &str) -> StoryRingState {
        self.story_group_for_session(session)
            .map_or(StoryRingState::None, |group| group.ring_state())
    }

    /// Marks one Story slide seen locally (persisted) and notifies UI views so
    /// avatar rings update immediately.
    pub fn mark_story_slide_seen(&mut self, slide_id: &str) -> bool {
        let now_ms = chrono::Utc::now().timestamp_millis();
        let changed = self.stories.seen.mark_seen(slide_id, now_ms);
        if changed {
            self.changes.push(Change::Updates);
        }
        changed
    }

    /// Fetches authenticated Story media bytes (`/media/...`) from the Host that
    /// owns `session` (primary or peer).
    pub fn fetch_story_media(&mut self, session: &str, artifact_id: &str, purpose: &str, path: &str) {
        if let Some(peer) = self.peer_mut(session) {
            if let Some((engine, _)) = peer {
                engine.fetch_artifact_bytes(artifact_id, purpose, path);
            }
            return;
        }
        self.fetch_artifact_bytes(artifact_id, purpose, path);
    }

    /// Retrieves fetched Story media bytes once delivered.
    pub fn take_story_media(&mut self, session: &str, artifact_id: &str, purpose: &str) -> Option<Result<Vec<u8>, String>> {
        if let Some(peer) = self.peer_mut(session) {
            return peer.and_then(|(engine, _)| engine.take_artifact_bytes(artifact_id, purpose));
        }
        self.take_artifact_bytes(artifact_id, purpose)
    }

    pub(crate) fn stories_json(&mut self, tag: &str, object: &Object) -> bool {
        let Some(generation) = generation_from_tag(tag) else {
            return false;
        };
        if !self.stories.pending || self.stories.generation != generation {
            return true;
        }
        let incoming = object
            .get("artifacts")
            .or_else(|| object.get("stories"))
            .and_then(Value::as_array)
            .map(Vec::as_slice)
            .unwrap_or(&[]);
        if self.stories.items.as_slice() != incoming {
            self.stories.items = incoming.to_vec();
            self.changes.push(Change::Updates);
        }
        self.stories.pending = false;
        if std::mem::take(&mut self.stories.owed) && self.connected {
            self.load_stories();
        }
        true
    }

    pub(crate) fn stories_not_modified(&mut self, tag: &str) -> bool {
        let Some(generation) = generation_from_tag(tag) else {
            return false;
        };
        if !self.stories.pending || self.stories.generation != generation {
            return true;
        }
        self.stories.pending = false;
        if std::mem::take(&mut self.stories.owed) && self.connected {
            self.load_stories();
        }
        true
    }

    pub(crate) fn stories_failure(&mut self, tag: &str, detail: &str, status: u16) -> bool {
        let Some(generation) = generation_from_tag(tag) else {
            return false;
        };
        if !self.stories.pending || self.stories.generation != generation {
            return true;
        }
        if update_feeds::is_unsupported_representation(status, detail) && !self.stories.plain {
            self.stories.plain = true;
            self.stories.pending = false;
            self.load_stories();
            return true;
        }
        self.stories.pending = false;
        if std::mem::take(&mut self.stories.owed) && self.connected {
            self.load_stories();
        }
        true
    }

    pub(crate) fn stories_sse(&mut self, signal: &SseSignal) {
        match signal {
            SseSignal::Connected(true) => {
                self.stories.plain = false;
                self.stories.pending = false;
                self.stories.owed = false;
                self.stories.generation += 1;
            }
            SseSignal::Event(event) => {
                if !self.active_sse_event_kinds().contains("story-updated") {
                    return;
                }
                let event_type = event.get("type").and_then(Value::as_str).unwrap_or("");
                if event_type == "artifact-updated" {
                    let kind = event.get("artifact_type").or_else(|| event.get("kind")).and_then(Value::as_str).unwrap_or("");
                    let action = event.get("action").and_then(Value::as_str).unwrap_or("");
                    let artifact_id = event.get("artifact_id").and_then(Value::as_str).unwrap_or("");
                    if kind == "story"
                        || (matches!(action, "deleted" | "discarded")
                            && !artifact_id.is_empty()
                            && self.stories.items.iter().any(|item| item.get("artifact_id").and_then(Value::as_str) == Some(artifact_id)))
                    {
                        self.load_stories();
                    }
                } else if event_type == "story-updated" || event_type == "stories-updated" {
                    self.load_stories();
                }
            }
            _ => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Config;
    use clarp_core::settings::Settings;
    use serde_json::json;

    #[test]
    fn engine_tracks_story_rings_and_marks_seen() {
        let mut engine = Engine::new(
            Config {
                base_url: "http://127.0.0.1:1".into(),
                token: String::new(),
                settings: Settings::in_memory(),
                workspace_store: None,
                keyring: false,
                transcript_cache: None,
                form_events: None,
            },
            || {},
        )
        .expect("engine");
        let now = chrono::Utc::now().timestamp_millis();
        // Inject a story artifact directly via the JSON handler as if GET /artifacts?type=story returned.
        engine.stories.pending = true;
        engine.stories.generation = 1;
        let payload = json!({
            "artifacts": [
                {
                    "artifact_id": "st-1",
                    "session": "theo",
                    "agent_name": "Theo",
                    "type": "story",
                    "title": "New build",
                    "summary": "Fast startup",
                    "url": "/media/demo.png",
                    "mime_type": "image/png",
                    "created_at": now - 1_000,
                    "updated_at": now - 1_000
                }
            ]
        });
        assert!(engine.stories_json("stories:list:1", payload.as_object().unwrap()));
        let ring = engine.story_ring_for_session("theo");
        assert_eq!(ring, StoryRingState::Unseen { total: 1, unseen: 1 });

        let group = engine.story_group_for_session("theo").expect("story group");
        let slide_id = group.slides[0].id.clone();
        assert!(engine.mark_story_slide_seen(&slide_id));
        assert_eq!(engine.story_ring_for_session("theo"), StoryRingState::Seen { total: 1 });
        assert_eq!(engine.story_ring_for_session("other"), StoryRingState::None);
    }
}
