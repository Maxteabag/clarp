//! Clarp Stories model, lenient Host artifact parser, local seen-state store,
//! and multi-segment viewer navigation state machine.
//!
//! Stories are built from recent `type: "story"` artifacts published by
//! `clarp-story` (including multi-slide `story_group` sequences and `--split`
//! video clips) plus recent visual/media/release deliverables within a rolling
//! 24-hour window, matching the iOS client's Stories behavior.

use std::collections::{BTreeSet, HashMap};
use std::path::{Path, PathBuf};

use serde_json::Value;

/// Default rolling recency window (24 hours) so Stories stay fresh.
pub const DEFAULT_WINDOW_MS: i64 = 24 * 3_600_000;
/// Seen-state retention (7 days) before entries are pruned.
pub const DEFAULT_RETENTION_MS: i64 = 7 * 24 * 3_600_000;

/// Default auto-advance durations (seconds).
pub const DEFAULT_STATIC_SLIDE_SECS: f64 = 6.0;
pub const DEFAULT_GIF_SLIDE_SECS: f64 = 8.0;
pub const DEFAULT_VIDEO_SLIDE_SECS: f64 = 10.0;
pub const MIN_SLIDE_SECS: f64 = 3.0;
pub const MAX_SLIDE_SECS: f64 = 30.0;
/// Maximum single-clip duration for a story video segment (90 seconds).
pub const MAX_VIDEO_SLIDE_SECS: f64 = 90.0;
pub const MAX_VIDEO_SLIDE_MS: i64 = 90_000;

const ALWAYS_ELIGIBLE_TYPES: &[&str] = &["story", "video", "audio", "release"];
const EXCLUDED_TYPES: &[&str] = &[
    "plan",
    "decision",
    "question",
    "workflow_run",
    "code_change",
    "directory",
    "countdown",
    "html_form",
    "render_spec",
];
const IMAGE_EXTENSIONS: &[&str] = &["png", "jpg", "jpeg", "webp", "heic", "heif", "bmp"];
const GIF_EXTENSIONS: &[&str] = &["gif"];
const VIDEO_EXTENSIONS: &[&str] = &["mp4", "mov", "m4v", "webm"];

/// High-level kind of a Story slide.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum StorySlideKind {
    Story,
    Media,
    Deliverable,
}

/// Visual media format carried by a Story slide.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum StoryMediaKind {
    None,
    Image,
    AnimatedGif,
    Video,
}

impl StoryMediaKind {
    pub fn as_str(self) -> &'static str {
        match self {
            StoryMediaKind::None => "none",
            StoryMediaKind::Image => "image",
            StoryMediaKind::AnimatedGif => "gif",
            StoryMediaKind::Video => "video",
        }
    }
}

/// Ring indicator state for an agent avatar.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum StoryRingState {
    #[default]
    None,
    Unseen {
        total: usize,
        unseen: usize,
    },
    Seen {
        total: usize,
    },
}

impl StoryRingState {
    pub fn has_story(self) -> bool {
        !matches!(self, StoryRingState::None)
    }

    pub fn has_unseen(self) -> bool {
        matches!(self, StoryRingState::Unseen { .. })
    }

    pub fn has_seen_only(self) -> bool {
        matches!(self, StoryRingState::Seen { .. })
    }

    pub fn total(self) -> usize {
        match self {
            StoryRingState::None => 0,
            StoryRingState::Unseen { total, .. } | StoryRingState::Seen { total } => total,
        }
    }
}

/// Lightweight agent metadata used to resolve story ownership and filtering.
#[derive(Debug, Clone, Default)]
pub struct StoryAgentMeta {
    pub session: String,
    pub agent_id: String,
    pub display_name: String,
    pub host: String,
    pub is_janitor: bool,
    pub is_helper: bool,
}

/// A single slide/segment inside an agent's Story strip.
#[derive(Debug, Clone, PartialEq)]
pub struct StorySlide {
    /// Stable per-slide key used for local seen tracking.
    pub id: String,
    pub artifact_id: String,
    pub session: String,
    pub agent_id: String,
    pub agent_name: String,
    pub host: String,
    pub kind: StorySlideKind,
    pub media_kind: StoryMediaKind,
    pub artifact_type: String,
    pub title: String,
    pub summary: String,
    pub created_at_ms: i64,
    pub updated_at_ms: i64,
    pub expires_at_ms: Option<i64>,
    /// Host-relative or HTTPS image / GIF path, or poster thumbnail for videos.
    pub image_path: Option<String>,
    /// Host-relative or HTTPS video path for video slides.
    pub video_path: Option<String>,
    /// Optional external link attached to the story.
    pub source_url: Option<String>,
    pub file_name: String,
    pub duration_secs: f64,
    pub duration_ms: Option<i64>,
    pub story_group: Option<String>,
    pub slide_index: Option<i64>,
    pub part_index: Option<i64>,
    pub part_count: Option<i64>,
    /// Whether the upstream JSON explicitly marked this slide viewed/seen.
    pub server_viewed: bool,
}

impl StorySlide {
    pub fn has_visual_media(&self) -> bool {
        self.media_kind != StoryMediaKind::None
    }

    pub fn is_animated_gif(&self) -> bool {
        self.media_kind == StoryMediaKind::AnimatedGif
    }
}

/// One agent's collection of recent Story slides, ordered chronologically
/// (explicit `story` slides first, then fallback visual/media deliverables).
#[derive(Debug, Clone, PartialEq)]
pub struct AgentStoryGroup {
    pub session: String,
    pub agent_id: String,
    pub agent_name: String,
    pub host: String,
    pub slides: Vec<StorySlide>,
    pub latest_timestamp_ms: i64,
    pub unseen_count: usize,
    pub seen_indices: BTreeSet<usize>,
}

impl AgentStoryGroup {
    pub fn has_unseen(&self) -> bool {
        self.unseen_count > 0
    }

    pub fn first_unseen_index(&self) -> usize {
        for idx in 0..self.slides.len() {
            if !self.seen_indices.contains(&idx) {
                return idx;
            }
        }
        0
    }

    pub fn ring_state(&self) -> StoryRingState {
        let total = self.slides.len();
        if total == 0 {
            StoryRingState::None
        } else if self.unseen_count > 0 {
            StoryRingState::Unseen {
                total,
                unseen: self.unseen_count,
            }
        } else {
            StoryRingState::Seen { total }
        }
    }
}

/// Local persistence for per-slide seen timestamps (`slide_id -> epoch_ms`).
#[derive(Debug, Clone, Default)]
pub struct StorySeenStore {
    seen_at: HashMap<String, i64>,
    path: Option<PathBuf>,
}

impl StorySeenStore {
    pub fn in_memory() -> Self {
        Self::default()
    }

    pub fn load_or_create(path: PathBuf) -> Self {
        let mut store = Self {
            seen_at: HashMap::new(),
            path: Some(path),
        };
        store.reload();
        store
    }

    pub fn reload(&mut self) {
        let Some(path) = self.path.as_ref() else {
            return;
        };
        let Ok(raw) = std::fs::read_to_string(path) else {
            return;
        };
        let Ok(value) = serde_json::from_str::<Value>(&raw) else {
            return;
        };
        let Some(map) = value.as_object() else {
            return;
        };
        self.seen_at.clear();
        for (k, v) in map {
            if let Some(ts) = v.as_i64() {
                self.seen_at.insert(k.clone(), ts);
            }
        }
    }

    pub fn is_seen(&self, slide_id: &str) -> bool {
        self.seen_at.contains_key(slide_id)
    }

    pub fn seen_timestamp(&self, slide_id: &str) -> Option<i64> {
        self.seen_at.get(slide_id).copied()
    }

    /// Marks `slide_id` seen at `now_ms`, prunes entries older than retention,
    /// and persists to disk if file-backed. Returns `true` if state changed.
    pub fn mark_seen(&mut self, slide_id: &str, now_ms: i64) -> bool {
        if slide_id.is_empty() {
            return false;
        }
        if let Some(&existing) = self.seen_at.get(slide_id)
            && existing >= now_ms
        {
            return false;
        }
        self.seen_at.insert(slide_id.to_owned(), now_ms);
        self.prune_older_than(now_ms - DEFAULT_RETENTION_MS);
        self.persist();
        true
    }

    pub fn prune_older_than(&mut self, cutoff_ms: i64) -> bool {
        let before = self.seen_at.len();
        self.seen_at.retain(|_, ts| *ts >= cutoff_ms);
        let changed = self.seen_at.len() != before;
        if changed {
            self.persist();
        }
        changed
    }

    pub fn persist(&self) {
        let Some(path) = self.path.as_ref() else {
            return;
        };
        if let Some(parent) = path.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        if let Ok(bytes) = serde_json::to_vec(&self.seen_at) {
            let tmp = path.with_extension("json.tmp");
            if std::fs::write(&tmp, &bytes).is_ok() {
                let _ = std::fs::rename(&tmp, path);
            } else {
                let _ = std::fs::write(path, &bytes);
            }
        }
    }
}


mod extract;
pub use extract::*;

#[cfg(test)]
mod tests;
