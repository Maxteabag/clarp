//! Herald cues, outside-a-turn clip prefixes, voice hub events, and clip retention policies.

use serde_json::{Value, json};

/// Filename prefix applied to herald hand-raise audio clips.
pub const HERALD_FILE_PREFIX: &str = "herald-internal-";

/// Cache-Control header for completed immutable clips under `/audio/<name>`.
pub const AUDIO_IMMUTABLE_CACHE: &str = "private, max-age=86400, immutable";

/// Cache-Control header for content-addressed router phrase blobs under `/audio/phrase-*.mp3`.
pub const PHRASE_IMMUTABLE_CACHE: &str = "private, max-age=604800, immutable";

/// Exact hub event types owned by the Voice feature.
pub const VOICE_EVENT_EXACT: &[&str] = &["audio", "tts-error"];

/// Roster event `kind` prefixes owned by the Voice feature.
pub const VOICE_EVENT_ROSTER_PREFIXES: &[&str] = &["voice-"];

/// Kinds of clips synthesized outside a normal agent turn.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OutsideClipKind {
    Herald,
    RingOpening,
    Announcement,
}

impl OutsideClipKind {
    /// Filename prefix used when saving this clip kind in `<data>/audio`.
    pub const fn file_prefix(self) -> &'static str {
        match self {
            Self::Herald => HERALD_FILE_PREFIX,
            Self::RingOpening | Self::Announcement => "",
        }
    }
}

/// Copies any fields under `tag["tag"]` onto a hub audio event object.
pub fn merge_opening_tag(event: &mut Value, tag: &Value) {
    if let Some(fields) = tag["tag"].as_object() {
        for (k, v) in fields {
            event[k] = v.clone();
        }
    }
}

/// Builds the `agent-roster` event emitted after updating an agent's voice assignment.
pub fn voice_changed_roster_event(session: &str) -> Value {
    json!({
        "type": "agent-roster",
        "kind": "voice-changed",
        "session": session,
    })
}

/// Builds the `audio` preview event emitted by the legacy `/preview` endpoint.
pub fn legacy_preview_audio_event(name: &str, session: &str) -> Value {
    json!({
        "type": "audio",
        "url": format!("/audio/{name}"),
        "name": name,
        "session": session,
        "preview": true,
    })
}

/// Computes which clip indices should be evicted during `<data>/audio` retention sweep.
///
/// `clips` contains `(created_at_ms, size_bytes)` pairs in arbitrary order. Clips are ranked
/// newest-first; any clip older than `kept_for_ms` or whose cumulative byte total exceeds
/// `kept_bytes` is marked for eviction (returning original indices sorted newest-first).
pub fn clip_retention_evictions(
    clips: &[(i64, u64)],
    now_ms: i64,
    kept_for_ms: i64,
    kept_bytes: u64,
) -> Vec<usize> {
    let mut ranked: Vec<(usize, i64, u64)> = clips
        .iter()
        .enumerate()
        .map(|(idx, &(made, bytes))| (idx, made, bytes))
        .collect();
    ranked.sort_by_key(|&(_, made, _)| std::cmp::Reverse(made));
    let mut kept = 0_u64;
    let mut evict = Vec::new();
    for (idx, made, bytes) in ranked {
        kept = kept.saturating_add(bytes);
        if now_ms - made > kept_for_ms || kept > kept_bytes {
            evict.push(idx);
        }
    }
    evict
}
