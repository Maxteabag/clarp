//! Routes replies and stream signals to the panels (`updates`, `teams`,
//! `profile`) ahead of the engine's own handling.

use clarp_core::json::Object;
use clarp_net::SseSignal;

use crate::Engine;

impl Engine {
    /// True when a panel owned the reply.
    pub(crate) fn panels_json(&mut self, tag: &str, object: &Object) -> bool {
        self.artifact_summary_json(tag, object)
            || self.stories_json(tag, object)
            || self.updates_json(tag, object)
            || self.teams_json(tag, object)
            || self.intentions_json(tag, object)
            || self.dashboards_json(tag, object)
            || self.profile_json(tag, object)
            || self.publications_json(tag, object)
    }

    /// True when a panel owned a `304 Not Modified` conditional reply.
    pub(crate) fn panels_not_modified(&mut self, tag: &str) -> bool {
        self.artifact_summary_not_modified(tag);
        self.stories_not_modified(tag) || self.updates_not_modified(tag)
    }

    /// True when a panel owned the failure; the rest become the engine's error.
    pub(crate) fn panels_failure(&mut self, tag: &str, message: &str, status: u16) -> bool {
        let detail = if status > 0 { format!("{message} (HTTP {status})") } else { message.to_owned() };
        if self.artifact_summary_failure(tag, message, status) {
            return true;
        }
        self.stories_failure(tag, &detail, status)
            || self.updates_failure(tag, &detail, status)
            || self.teams_failure(tag, &detail)
            || self.intentions_failure(tag, message, status, &detail)
            || self.dashboards_failure(tag, &detail)
            || self.avatar_failure(tag, &detail)
            || self.profile_failure(tag, message, status, &detail)
            || self.publications_failure(tag, message, status, &detail)
    }

    /// Watches the stream; the engine handles every signal after.
    pub(crate) fn panels_sse(&mut self, signal: &SseSignal) {
        self.updates_sse(signal);
        self.stories_sse(signal);
        self.intentions_sse(signal);
        self.dashboards_sse(signal);
    }

    /// Byte replies (portraits, media images); anything else is unexpected.
    pub(crate) fn panels_bytes(&mut self, tag: &str, bytes: &[u8], content_type: &str) {
        if !self.updates_bytes(tag, bytes) && !self.avatar_bytes(tag, bytes, content_type) && !self.profile_bytes(tag, bytes, content_type) && !self.publications_bytes(tag, bytes, content_type) {
            eprintln!("Engine: unexpected bytes reply {tag}");
        }
    }
}
