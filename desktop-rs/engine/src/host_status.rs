//! The Host status the settings surface shows (the Qt controller's
//! `loadSettingsStatus`): diagnostics, speech to text, and the voice
//! providers, with commands to change voice routing and Host transcription
//! settings (engine selection + live streaming toggle).

use clarp_core::features::FeatureDataRequirement;
use clarp_core::json::Object;
use clarp_core::transcription::{
    LEGACY_PROVIDERS_PATH, SETTINGS_PATH, TranscriptionCapabilities, TranscriptionFeatures,
    should_use_live,
};
use serde_json::{Value, json};

use crate::{Change, Engine};

#[derive(Debug, Default)]
pub(crate) struct HostStatus {
    generation: u64,
    pending: i32,
    diagnostics: Object,
    transcription: Object,
    transcription_features: TranscriptionFeatures,
    transcription_caps: TranscriptionCapabilities,
    pending_transcription_engine: Option<String>,
    pending_live_streaming: Option<bool>,
    tts: Object,
}

impl Engine {
    /// Clears Host-derived status and transcription capabilities on reconnect.
    pub(crate) fn reset_host_status(&mut self) {
        self.host_status.generation += 1;
        self.host_status.pending = 0;
        self.host_status.diagnostics.clear();
        self.host_status.transcription.clear();
        self.host_status.transcription_features = TranscriptionFeatures::default();
        self.host_status.transcription_caps = TranscriptionCapabilities::default();
        self.host_status.pending_transcription_engine = None;
        self.host_status.pending_live_streaming = None;
        self.host_status.tts.clear();
    }

    /// Reads transcription feature flags (`transcription_gemini`, `live_transcription`)
    /// from `/server-info` and fetches `/transcription-capabilities` automatically
    /// when live or Gemini transcription is advertised and the Voice feature is active.
    pub(crate) fn transcription_server_info(&mut self, info: &Object) {
        let features = TranscriptionFeatures::from_server_info(info);
        self.host_status.transcription_features = features;
        if (features.live || features.gemini)
            && self.has_data_requirement(FeatureDataRequirement::TranscriptionCapabilities)
        {
            let generation = self.host_status.generation;
            self.api.get(
                &format!("transcription-caps:{generation}"),
                "/transcription-capabilities",
                &[],
            );
        }
        self.changes.push(Change::HostStatus);
    }

    /// Asks the Host for status routes whose modules are enabled; older answers are ignored.
    pub fn load_host_status(&mut self) {
        let need_transcription = self.has_data_requirement(FeatureDataRequirement::TranscriptionCapabilities);
        let need_tts = self.has_data_requirement(FeatureDataRequirement::VoicePlayback);
        let status = &mut self.host_status;
        status.generation += 1;
        status.pending = 1 + i32::from(need_transcription) + i32::from(need_tts);
        if !need_transcription {
            status.transcription.clear();
            status.transcription_caps = TranscriptionCapabilities::default();
        }
        if !need_tts {
            status.tts.clear();
        }
        let generation = status.generation;
        self.changes.push(Change::HostStatus);
        self.api.get(&format!("settings-status:{generation}:diagnostics"), "/diagnostics/health", &[]);
        if need_transcription {
            self.api.get(&format!("settings-status:{generation}:transcription"), "/transcription-capabilities", &[]);
        }
        if need_tts {
            self.api.get(&format!("settings-status:{generation}:tts"), "/tts/providers", &[]);
        }
    }

    pub fn host_status_loading(&self) -> bool {
        self.host_status.pending > 0
    }
    pub fn diagnostics_health(&self) -> &Object {
        &self.host_status.diagnostics
    }
    pub fn transcription_capabilities(&self) -> &Object {
        &self.host_status.transcription
    }
    pub fn parsed_transcription_capabilities(&self) -> &TranscriptionCapabilities {
        &self.host_status.transcription_caps
    }
    pub fn transcription_features(&self) -> TranscriptionFeatures {
        self.host_status.transcription_features
    }
    /// True when the active Host advertises `live_transcription`, supports
    /// live streaming, and has `live_streaming_enabled` turned on.
    pub fn live_transcription_active(&self) -> bool {
        should_use_live(
            self.host_status.transcription_features,
            &self.host_status.transcription_caps,
        )
    }
    /// WebSocket path for live streaming transcription (defaults to `/transcribe/live`).
    pub fn live_transcription_path(&self) -> &str {
        &self.host_status.transcription_caps.live_streaming_path
    }
    pub fn tts_provider_status(&self) -> &Object {
        &self.host_status.tts
    }

    /// Updates the Host's default batch transcription engine (e.g.
    /// `google:gemini-transcribe-1` or `google:gemini-transcribe-1-smart`).
    pub fn set_transcription_engine(&mut self, engine_id: &str) {
        let engine_id = engine_id.trim();
        if engine_id.is_empty()
            || !self.has_data_requirement(FeatureDataRequirement::TranscriptionCapabilities)
            || self.host_status.pending_transcription_engine.is_some()
        {
            return;
        }
        let previous = self.host_status.transcription_caps.engine.clone();
        self.host_status.pending_transcription_engine = Some(previous);
        self.host_status.transcription_caps.engine = engine_id.to_owned();
        self.host_status
            .transcription
            .insert("engine".into(), Value::String(engine_id.to_owned()));
        self.host_status.pending += 1;
        self.changes.push(Change::HostStatus);
        let path = if self.host_status.transcription_features.gemini
            || self.host_status.transcription_features.live
        {
            SETTINGS_PATH
        } else {
            LEGACY_PROVIDERS_PATH
        };
        self.api.post_json(
            "settings-action:transcription-engine",
            path,
            json!({ "engine": engine_id }),
            None,
        );
    }

    /// Toggles `transcription.live_streaming` on the active Host via
    /// `POST /transcription-settings` (`{"live_streaming": bool}`).
    pub fn set_live_streaming_enabled(&mut self, enabled: bool) {
        if !self.has_data_requirement(FeatureDataRequirement::TranscriptionCapabilities)
            || self.host_status.pending_live_streaming.is_some()
        {
            return;
        }
        let previous = self.host_status.transcription_caps.live_streaming_enabled;
        self.host_status.pending_live_streaming = Some(previous);
        self.host_status.transcription_caps.live_streaming_enabled = enabled;
        self.host_status
            .transcription
            .insert("live_streaming_enabled".into(), Value::Bool(enabled));
        self.host_status.pending += 1;
        self.changes.push(Change::HostStatus);
        self.api.post_json(
            "settings-action:live-streaming",
            SETTINGS_PATH,
            json!({ "live_streaming": enabled }),
            None,
        );
    }

    /// Routes speech to `provider`, falling back to `fallback` ("none" when
    /// empty).
    pub fn set_tts_providers(&mut self, provider: &str, fallback: &str, voice: &str) {
        let provider = provider.trim();
        if provider.is_empty() || !self.has_data_requirement(FeatureDataRequirement::VoicePlayback) {
            return;
        }
        let fallback = if fallback.trim().is_empty() { "none" } else { fallback.trim() };
        self.host_status.pending += 1;
        self.changes.push(Change::HostStatus);
        let body = json!({"provider": provider, "fallback": fallback, "voice": voice.trim()});
        self.api.post_json("settings-action:tts", "/tts/providers", body, None);
    }

    fn apply_transcription_capabilities(&mut self, object: &Object) {
        self.host_status.transcription = object.clone();
        self.host_status.transcription_caps = TranscriptionCapabilities::from_json(object);
    }

    fn refresh_transcription_capabilities_quietly(&mut self) {
        if self.has_data_requirement(FeatureDataRequirement::TranscriptionCapabilities) {
            let generation = self.host_status.generation;
            self.api.get(
                &format!("transcription-caps:{generation}"),
                "/transcription-capabilities",
                &[],
            );
        }
    }

    /// True when `tag` was a Host status reply.
    pub(crate) fn host_status_json(&mut self, tag: &str, object: &Object) -> bool {
        if let Some(generation) = tag.strip_prefix("transcription-caps:") {
            if generation.parse::<u64>().ok() == Some(self.host_status.generation) {
                self.apply_transcription_capabilities(object);
                self.changes.push(Change::HostStatus);
            }
            return true;
        }
        if let Some(rest) = tag.strip_prefix("settings-status:") {
            let (generation, kind) = rest.split_once(':').unwrap_or((rest, ""));
            if generation.parse::<u64>().ok() == Some(self.host_status.generation) {
                match kind {
                    "diagnostics" => self.host_status.diagnostics = object.clone(),
                    "transcription" => self.apply_transcription_capabilities(object),
                    "tts" => self.host_status.tts = object.clone(),
                    other => eprintln!("Engine: unknown Host status part {other}"),
                }
                self.host_status.pending = (self.host_status.pending - 1).max(0);
                self.changes.push(Change::HostStatus);
            }
            return true;
        }
        if tag == "settings-action:tts" {
            self.host_status.tts = object.clone();
            self.host_status.pending = (self.host_status.pending - 1).max(0);
            self.changes.push(Change::HostStatus);
            return true;
        }
        if tag == "settings-action:transcription-engine" {
            self.host_status.pending_transcription_engine = None;
            self.host_status.transcription_caps.apply_settings_reply(object);
            let current = self.host_status.transcription_caps.engine.clone();
            if !current.is_empty() {
                self.host_status
                    .transcription
                    .insert("engine".into(), Value::String(current));
            }
            self.host_status.pending = (self.host_status.pending - 1).max(0);
            self.changes.push(Change::HostStatus);
            self.refresh_transcription_capabilities_quietly();
            return true;
        }
        if tag == "settings-action:live-streaming" {
            self.host_status.pending_live_streaming = None;
            self.host_status.transcription_caps.apply_settings_reply(object);
            let enabled = self.host_status.transcription_caps.live_streaming_enabled;
            self.host_status
                .transcription
                .insert("live_streaming_enabled".into(), Value::Bool(enabled));
            self.host_status.pending = (self.host_status.pending - 1).max(0);
            self.changes.push(Change::HostStatus);
            self.refresh_transcription_capabilities_quietly();
            return true;
        }
        false
    }

    pub(crate) fn host_status_failed(&mut self, tag: &str, detail: &str) -> bool {
        if tag.starts_with("transcription-caps:") {
            return true;
        }
        if let Some(rest) = tag.strip_prefix("settings-status:") {
            if rest.split(':').next().and_then(|g| g.parse::<u64>().ok()) == Some(self.host_status.generation) {
                self.host_status.pending = (self.host_status.pending - 1).max(0);
                self.changes.push(Change::HostStatus);
            }
            return true;
        }
        if tag == "settings-action:tts" {
            self.host_status.pending = (self.host_status.pending - 1).max(0);
            self.changes.push(Change::HostStatus);
            self.set_error(detail);
            return true;
        }
        if tag == "settings-action:transcription-engine" {
            if let Some(previous) = self.host_status.pending_transcription_engine.take() {
                self.host_status.transcription_caps.engine = previous.clone();
                self.host_status
                    .transcription
                    .insert("engine".into(), Value::String(previous));
            }
            self.host_status.pending = (self.host_status.pending - 1).max(0);
            self.changes.push(Change::HostStatus);
            self.set_error(detail);
            return true;
        }
        if tag == "settings-action:live-streaming" {
            if let Some(previous) = self.host_status.pending_live_streaming.take() {
                self.host_status.transcription_caps.live_streaming_enabled = previous;
                self.host_status
                    .transcription
                    .insert("live_streaming_enabled".into(), Value::Bool(previous));
            }
            self.host_status.pending = (self.host_status.pending - 1).max(0);
            self.changes.push(Change::HostStatus);
            self.set_error(detail);
            return true;
        }
        false
    }
}
