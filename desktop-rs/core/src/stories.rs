//! Clarp Stories model, lenient Host artifact parser, local seen-state store,
//! and multi-segment viewer navigation state machine.
//!
//! Stories are built from recent `type: "story"` artifacts published by
//! `clarp-story` (including multi-slide `story_group` sequences and `--split`
//! video clips) plus recent visual/media/release deliverables within a rolling
//! 24-hour window, matching the iOS client's Stories behavior.

use std::collections::{BTreeSet, HashMap};
use std::path::{Path, PathBuf};

use serde_json::{Map, Value};

use crate::json;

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

fn trimmed_non_empty(raw: Option<&str>) -> Option<String> {
    raw.map(str::trim).filter(|s| !s.is_empty()).map(str::to_owned)
}

fn str_field<'a>(obj: &'a Map<String, Value>, payload: Option<&'a Map<String, Value>>, keys: &[&str]) -> Option<String> {
    for &key in keys {
        if let Some(s) = obj.get(key).and_then(Value::as_str).and_then(|v| trimmed_non_empty(Some(v))) {
            return Some(s);
        }
        if let Some(s) = payload
            .and_then(|p| p.get(key))
            .and_then(Value::as_str)
            .and_then(|v| trimmed_non_empty(Some(v)))
        {
            return Some(s);
        }
    }
    None
}

fn meta_str(obj: &Map<String, Value>, payload: Option<&Map<String, Value>>, keys: &[&str]) -> Option<String> {
    let top_meta = obj.get("metadata").and_then(Value::as_object);
    let pay_meta = payload.and_then(|p| p.get("metadata")).and_then(Value::as_object);
    for &key in keys {
        for source in [top_meta, pay_meta, Some(obj), payload] {
            if let Some(s) = source
                .and_then(|m| m.get(key))
                .and_then(Value::as_str)
                .and_then(|v| trimmed_non_empty(Some(v)))
            {
                return Some(s);
            }
        }
    }
    None
}

fn meta_int(obj: &Map<String, Value>, payload: Option<&Map<String, Value>>, keys: &[&str]) -> Option<i64> {
    let top_meta = obj.get("metadata").and_then(Value::as_object);
    let pay_meta = payload.and_then(|p| p.get("metadata")).and_then(Value::as_object);
    for &key in keys {
        for source in [top_meta, pay_meta, Some(obj), payload] {
            if let Some(v) = source.and_then(|m| m.get(key)) {
                if let Some(i) = parse_int_value(v) {
                    return Some(i);
                }
            }
        }
    }
    None
}

fn parse_int_value(v: &Value) -> Option<i64> {
    match v {
        Value::Number(n) => n.as_i64().or_else(|| n.as_f64().map(|f| f as i64)),
        Value::String(s) => s.trim().parse::<i64>().ok(),
        _ => None,
    }
}

fn parse_timestamp_ms(v: Option<&Value>) -> Option<i64> {
    let v = v?;
    match v {
        Value::Number(n) => {
            let raw = n.as_i64().or_else(|| n.as_f64().map(|f| f as i64))?;
            if raw <= 0 {
                return None;
            }
            // Treat 10-digit unix timestamps as seconds; 13-digit as milliseconds.
            Some(if raw < 10_000_000_000 { raw.saturating_mul(1000) } else { raw })
        }
        Value::String(s) => {
            let trimmed = s.trim();
            if trimmed.is_empty() {
                return None;
            }
            if let Ok(raw) = trimmed.parse::<i64>() {
                if raw <= 0 {
                    return None;
                }
                return Some(if raw < 10_000_000_000 { raw.saturating_mul(1000) } else { raw });
            }
            chrono::DateTime::parse_from_rfc3339(trimmed)
                .ok()
                .map(|dt| dt.timestamp_millis())
        }
        _ => None,
    }
}

fn path_extension(raw: Option<&str>) -> Option<String> {
    let raw = raw?.trim();
    if raw.is_empty() {
        return None;
    }
    let no_frag = raw.split('#').next().unwrap_or(raw);
    let no_query = no_frag.split('?').next().unwrap_or(no_frag);
    let last = no_query.rsplit('/').next().unwrap_or(no_query);
    let ext = Path::new(last).extension()?.to_str()?;
    let lower = ext.to_ascii_lowercase();
    (!lower.is_empty()).then_some(lower)
}

fn detect_video_path(kind: &str, url: Option<&str>, mime: Option<&str>, file_name: Option<&str>, media_kind_hint: Option<&str>) -> Option<String> {
    let url = trimmed_non_empty(url)?;
    if let Some(m) = mime
        && m.to_ascii_lowercase().starts_with("video/")
    {
        return Some(url);
    }
    if let Some(hint) = media_kind_hint
        && hint.eq_ignore_ascii_case("video")
    {
        return Some(url);
    }
    if let Some(ext) = path_extension(Some(&url))
        && VIDEO_EXTENSIONS.contains(&ext.as_str())
    {
        return Some(url);
    }
    if let Some(ext) = path_extension(file_name)
        && VIDEO_EXTENSIONS.contains(&ext.as_str())
    {
        return Some(url);
    }
    if kind == "video" {
        return Some(url);
    }
    None
}

fn detect_animated_gif(
    video_path: Option<&str>,
    url: Option<&str>,
    thumb: Option<&str>,
    mime: Option<&str>,
    file_name: Option<&str>,
    media_kind_hint: Option<&str>,
) -> bool {
    if video_path.is_some() {
        return false;
    }
    if let Some(m) = mime
        && m.eq_ignore_ascii_case("image/gif")
    {
        return true;
    }
    if let Some(hint) = media_kind_hint
        && hint.eq_ignore_ascii_case("gif")
    {
        return true;
    }
    if let Some(ext) = path_extension(url)
        && GIF_EXTENSIONS.contains(&ext.as_str())
    {
        return true;
    }
    if let Some(ext) = path_extension(file_name)
        && GIF_EXTENSIONS.contains(&ext.as_str())
    {
        return true;
    }
    if trimmed_non_empty(url).is_none()
        && let Some(ext) = path_extension(thumb)
        && GIF_EXTENSIONS.contains(&ext.as_str())
    {
        return true;
    }
    false
}

fn detect_image_path(
    video_path: Option<&str>,
    url: Option<&str>,
    thumb: Option<&str>,
    mime: Option<&str>,
    file_name: Option<&str>,
    media_kind_hint: Option<&str>,
) -> Option<String> {
    if video_path.is_some() {
        return trimmed_non_empty(thumb);
    }
    if let Some(url_str) = trimmed_non_empty(url) {
        if let Some(m) = mime
            && m.to_ascii_lowercase().starts_with("image/")
        {
            return Some(url_str);
        }
        if let Some(hint) = media_kind_hint
            && (hint.eq_ignore_ascii_case("image") || hint.eq_ignore_ascii_case("gif"))
        {
            return Some(url_str);
        }
        if let Some(ext) = path_extension(Some(&url_str))
            && (IMAGE_EXTENSIONS.contains(&ext.as_str()) || GIF_EXTENSIONS.contains(&ext.as_str()))
        {
            return Some(url_str);
        }
        if let Some(ext) = path_extension(file_name)
            && (IMAGE_EXTENSIONS.contains(&ext.as_str()) || GIF_EXTENSIONS.contains(&ext.as_str()))
        {
            return Some(url_str);
        }
    }
    trimmed_non_empty(thumb)
}

fn resolve_duration_secs(duration_ms: Option<i64>, media_kind: StoryMediaKind) -> f64 {
    let cap = if media_kind == StoryMediaKind::Video {
        MAX_VIDEO_SLIDE_SECS
    } else {
        MAX_SLIDE_SECS
    };
    if let Some(ms) = duration_ms
        && ms > 0
    {
        return (ms as f64 / 1000.0).clamp(MIN_SLIDE_SECS, cap);
    }
    match media_kind {
        StoryMediaKind::AnimatedGif => DEFAULT_GIF_SLIDE_SECS,
        StoryMediaKind::Video => DEFAULT_VIDEO_SLIDE_SECS,
        StoryMediaKind::Image | StoryMediaKind::None => DEFAULT_STATIC_SLIDE_SECS,
    }
}

fn is_story_eligible(artifact_type: &str, image_path: Option<&str>, video_path: Option<&str>) -> bool {
    if EXCLUDED_TYPES.contains(&artifact_type) {
        return false;
    }
    if ALWAYS_ELIGIBLE_TYPES.contains(&artifact_type) {
        return true;
    }
    image_path.is_some() || video_path.is_some()
}

/// Parses one Host artifact or story JSON object into one or more `StorySlide`s.
/// Supports both flat-v1/summary-v1 Host artifacts (including multi-slide
/// `story_group` sequences) and lenient embedded `segments`/`slides` arrays.
pub fn parse_story_slides(
    value: &Value,
    agents_by_session: &HashMap<&str, &StoryAgentMeta>,
    agents_by_id: &HashMap<&str, &StoryAgentMeta>,
    now_ms: i64,
    window_ms: i64,
) -> Vec<StorySlide> {
    let Some(obj) = value.as_object() else {
        return Vec::new();
    };
    if obj.get("deleted_at").is_some_and(|v| !v.is_null()) {
        return Vec::new();
    }
    let payload = obj.get("payload").and_then(Value::as_object);
    let artifact_type = str_field(obj, payload, &["type"]).unwrap_or_else(|| "story".to_owned());
    let artifact_type_lc = artifact_type.to_ascii_lowercase();
    if EXCLUDED_TYPES.contains(&artifact_type_lc.as_str()) {
        return Vec::new();
    }
    let status = str_field(obj, payload, &["status"]).unwrap_or_default().to_ascii_lowercase();
    if status == "cancelled" || status == "deleted" || status == "discarded" {
        return Vec::new();
    }

    let created_ms = parse_timestamp_ms(obj.get("created_at").or_else(|| payload.and_then(|p| p.get("created_at")))).unwrap_or(0);
    let updated_ms = parse_timestamp_ms(obj.get("updated_at").or_else(|| payload.and_then(|p| p.get("updated_at")))).unwrap_or(created_ms);
    let timestamp = updated_ms.max(created_ms);
    if timestamp > 0 && timestamp < now_ms - window_ms {
        return Vec::new();
    }
    let expires_at_ms = parse_timestamp_ms(obj.get("expires_at").or_else(|| payload.and_then(|p| p.get("expires_at"))));
    if let Some(exp) = expires_at_ms
        && exp <= now_ms
    {
        return Vec::new();
    }

    let raw_session = str_field(obj, payload, &["session", "agent_session"]).unwrap_or_default();
    let raw_agent_id = str_field(obj, payload, &["agent_id"]).unwrap_or_default();
    let matched_agent = (!raw_session.is_empty())
        .then(|| agents_by_session.get(raw_session.as_str()).copied())
        .flatten()
        .or_else(|| (!raw_agent_id.is_empty()).then(|| agents_by_id.get(raw_agent_id.as_str()).copied()).flatten());

    if artifact_type_lc != "story"
        && let Some(agent) = matched_agent
        && (agent.is_janitor || agent.is_helper)
    {
        return Vec::new();
    }

    let resolved_session = matched_agent
        .map(|a| a.session.clone())
        .filter(|s| !s.is_empty())
        .unwrap_or(raw_session);
    if resolved_session.is_empty() {
        return Vec::new();
    }
    let resolved_agent_id = matched_agent
        .map(|a| a.agent_id.clone())
        .filter(|s| !s.is_empty())
        .unwrap_or(raw_agent_id);
    let resolved_name = matched_agent
        .map(|a| a.display_name.clone())
        .filter(|s| !s.is_empty())
        .or_else(|| str_field(obj, payload, &["agent_name"]))
        .unwrap_or_else(|| resolved_session.clone());
    let resolved_host = matched_agent
        .map(|a| a.host.clone())
        .filter(|s| !s.is_empty())
        .or_else(|| str_field(obj, payload, &["host"]))
        .unwrap_or_default();

    let artifact_id = str_field(obj, payload, &["artifact_id", "id"]).unwrap_or_default();
    if artifact_id.is_empty() {
        return Vec::new();
    }

    let parent_viewed = obj.get("viewed").or_else(|| obj.get("seen")).is_some_and(json::boolean_value);

    // Lenient support for an embedded `segments` or `slides` array on a single story object.
    let embedded = obj
        .get("segments")
        .or_else(|| obj.get("slides"))
        .or_else(|| payload.and_then(|p| p.get("segments").or_else(|| p.get("slides"))))
        .and_then(Value::as_array);
    if let Some(segments) = embedded
        && !segments.is_empty()
    {
        let mut out = Vec::with_capacity(segments.len());
        let parent_title = str_field(obj, payload, &["title"]).unwrap_or_default();
        let parent_summary = str_field(obj, payload, &["summary", "caption"]).unwrap_or_default();
        let total = segments.len() as i64;
        for (idx, seg) in segments.iter().enumerate() {
            let Some(seg_obj) = seg.as_object() else { continue };
            let url = str_field(seg_obj, None, &["url", "media_url"]);
            let thumb = str_field(seg_obj, None, &["thumbnail_url", "poster_url"]);
            let mime = str_field(seg_obj, None, &["mime_type"]);
            let file_name = str_field(seg_obj, None, &["file_name"]).unwrap_or_default();
            let hint = str_field(seg_obj, None, &["media_kind", "media_type"]);
            let video_path = detect_video_path(&artifact_type_lc, url.as_deref(), mime.as_deref(), Some(&file_name), hint.as_deref());
            let image_path = detect_image_path(video_path.as_deref(), url.as_deref(), thumb.as_deref(), mime.as_deref(), Some(&file_name), hint.as_deref());
            let media_kind = if video_path.is_some() {
                StoryMediaKind::Video
            } else if image_path.is_some() {
                if detect_animated_gif(video_path.as_deref(), url.as_deref(), thumb.as_deref(), mime.as_deref(), Some(&file_name), hint.as_deref()) {
                    StoryMediaKind::AnimatedGif
                } else {
                    StoryMediaKind::Image
                }
            } else {
                StoryMediaKind::None
            };
            let duration_ms = seg_obj.get("duration_ms").and_then(parse_int_value).filter(|d| *d > 0);
            let title = str_field(seg_obj, None, &["title"]).unwrap_or_else(|| parent_title.clone());
            let summary = str_field(seg_obj, None, &["caption", "summary"]).unwrap_or_else(|| parent_summary.clone());
            let seg_id = str_field(seg_obj, None, &["id", "segment_id"]).unwrap_or_else(|| format!("{artifact_id}#seg{idx}"));
            let seg_viewed = parent_viewed || seg_obj.get("viewed").or_else(|| seg_obj.get("seen")).is_some_and(json::boolean_value);
            out.push(StorySlide {
                id: format!("{seg_id}:{timestamp}"),
                artifact_id: artifact_id.clone(),
                session: resolved_session.clone(),
                agent_id: resolved_agent_id.clone(),
                agent_name: resolved_name.clone(),
                host: resolved_host.clone(),
                kind: StorySlideKind::Story,
                media_kind,
                artifact_type: artifact_type_lc.clone(),
                title: if title.is_empty() { resolved_name.clone() } else { title },
                summary,
                created_at_ms: if created_ms > 0 { created_ms } else { timestamp },
                updated_at_ms: timestamp,
                expires_at_ms,
                image_path,
                video_path,
                source_url: str_field(seg_obj, None, &["source_url"]).or_else(|| str_field(obj, payload, &["source_url"])),
                file_name,
                duration_secs: resolve_duration_secs(duration_ms, media_kind),
                duration_ms,
                story_group: Some(artifact_id.clone()),
                slide_index: Some(idx as i64),
                part_index: Some((idx + 1) as i64),
                part_count: Some(total),
                server_viewed: seg_viewed,
            });
        }
        return out;
    }

    let url = str_field(obj, payload, &["url", "media_url"]);
    let thumb = str_field(obj, payload, &["thumbnail_url", "poster_url"]);
    let mime = str_field(obj, payload, &["mime_type"]);
    let file_name = str_field(obj, payload, &["file_name"]).unwrap_or_default();
    let media_hint = meta_str(obj, payload, &["media_kind", "media_type"]);

    let video_path = detect_video_path(
        &artifact_type_lc,
        url.as_deref(),
        mime.as_deref(),
        Some(&file_name),
        media_hint.as_deref(),
    );
    let image_path = detect_image_path(
        video_path.as_deref(),
        url.as_deref(),
        thumb.as_deref(),
        mime.as_deref(),
        Some(&file_name),
        media_hint.as_deref(),
    );
    if !is_story_eligible(&artifact_type_lc, image_path.as_deref(), video_path.as_deref()) {
        return Vec::new();
    }

    let duration_ms = meta_int(obj, payload, &["duration_ms"]).filter(|ms| *ms > 0);
    // Full-length non-story video deliverables (> 90s) belong in Chat & Artifacts, not Stories.
    if artifact_type_lc != "story"
        && video_path.is_some()
        && let Some(ms) = duration_ms
        && ms > MAX_VIDEO_SLIDE_MS
    {
        return Vec::new();
    }

    let media_kind = if video_path.is_some() {
        StoryMediaKind::Video
    } else if image_path.is_some() {
        if detect_animated_gif(
            video_path.as_deref(),
            url.as_deref(),
            thumb.as_deref(),
            mime.as_deref(),
            Some(&file_name),
            media_hint.as_deref(),
        ) {
            StoryMediaKind::AnimatedGif
        } else {
            StoryMediaKind::Image
        }
    } else {
        StoryMediaKind::None
    };

    let slide_kind = if artifact_type_lc == "story" {
        StorySlideKind::Story
    } else if video_path.is_some() || image_path.is_some() || artifact_type_lc == "video" || artifact_type_lc == "audio" {
        StorySlideKind::Media
    } else {
        StorySlideKind::Deliverable
    };

    let title = str_field(obj, payload, &["title"]).unwrap_or_default();
    let summary = str_field(obj, payload, &["summary", "caption"]).unwrap_or_default();
    if title.is_empty() && summary.is_empty() && image_path.is_none() && video_path.is_none() {
        return Vec::new();
    }

    let story_group = meta_str(obj, payload, &["story_group"]);
    let slide_index = meta_int(obj, payload, &["slide_index"]);
    let part_index = meta_int(obj, payload, &["part_index"]);
    let part_count = meta_int(obj, payload, &["part_count"]);
    let source_url = str_field(obj, payload, &["source_url"]).or_else(|| {
        // Text-only stories with `--url` store the external link in `url`.
        if media_kind == StoryMediaKind::None {
            url.clone().filter(|u| u.starts_with("https://") || u.starts_with("http://"))
        } else {
            None
        }
    });

    let slide_id = format!("{artifact_id}:{timestamp}");
    vec![StorySlide {
        id: slide_id,
        artifact_id,
        session: resolved_session,
        agent_id: resolved_agent_id,
        agent_name: resolved_name.clone(),
        host: resolved_host,
        kind: slide_kind,
        media_kind,
        artifact_type: artifact_type_lc,
        title: if title.is_empty() { resolved_name } else { title },
        summary,
        created_at_ms: if created_ms > 0 { created_ms } else { timestamp },
        updated_at_ms: timestamp,
        expires_at_ms,
        image_path,
        video_path,
        source_url,
        file_name,
        duration_secs: resolve_duration_secs(duration_ms, media_kind),
        duration_ms,
        story_group,
        slide_index,
        part_index,
        part_count,
        server_viewed: parent_viewed,
    }]
}

/// Builds per-agent Story groups from recent Host artifacts and local seen state.
///
/// Within each agent, explicit `type == "story"` slides come first (oldest to
/// newest, preserving `story_group` + `slide_index` order), followed by recent
/// visual/media/release deliverables. Across agents, unseen groups come first
/// (most recent first), followed by seen groups (most recent first).
pub fn build_story_groups(
    artifacts: &[Value],
    agents: &[StoryAgentMeta],
    seen_store: &StorySeenStore,
    now_ms: i64,
    window_ms: i64,
) -> Vec<AgentStoryGroup> {
    let mut by_session: HashMap<&str, &StoryAgentMeta> = HashMap::with_capacity(agents.len());
    let mut by_id: HashMap<&str, &StoryAgentMeta> = HashMap::with_capacity(agents.len());
    for agent in agents {
        if !agent.session.is_empty() {
            by_session.insert(agent.session.as_str(), agent);
        }
        if !agent.agent_id.is_empty() {
            by_id.entry(agent.agent_id.as_str()).or_insert(agent);
        }
    }

    let mut slides_by_session: HashMap<String, HashMap<String, StorySlide>> = HashMap::new();
    for artifact in artifacts {
        for slide in parse_story_slides(artifact, &by_session, &by_id, now_ms, window_ms) {
            let entry = slides_by_session.entry(slide.session.clone()).or_default();
            // Deduplicate by slide id; if the same artifact appears from multiple
            // artifact feeds, keep the entry with the newer timestamp.
            match entry.get(&slide.id) {
                Some(existing) if existing.updated_at_ms > slide.updated_at_ms => {}
                _ => {
                    entry.insert(slide.id.clone(), slide);
                }
            }
        }
    }

    let mut groups = Vec::with_capacity(slides_by_session.len());
    for (session, unique_slides) in slides_by_session {
        let mut ordered: Vec<StorySlide> = unique_slides.into_values().collect();
        ordered.sort_by(|lhs, rhs| {
            let lhs_story = lhs.kind == StorySlideKind::Story;
            let rhs_story = rhs.kind == StorySlideKind::Story;
            if lhs_story != rhs_story {
                return rhs_story.cmp(&lhs_story);
            }
            if let (Some(lg), Some(rg)) = (lhs.story_group.as_deref(), rhs.story_group.as_deref())
                && lg == rg
                && let (Some(li), Some(ri)) = (lhs.slide_index, rhs.slide_index)
                && li != ri
            {
                return li.cmp(&ri);
            }
            if lhs.created_at_ms != rhs.created_at_ms {
                return lhs.created_at_ms.cmp(&rhs.created_at_ms);
            }
            if let (Some(li), Some(ri)) = (lhs.slide_index, rhs.slide_index)
                && li != ri
            {
                return li.cmp(&ri);
            }
            lhs.id.cmp(&rhs.id)
        });
        let Some(latest_timestamp_ms) = ordered.iter().map(|s| s.updated_at_ms).max() else {
            continue;
        };
        let first = &ordered[0];
        let agent_id = first.agent_id.clone();
        let agent_name = first.agent_name.clone();
        let host = first.host.clone();
        let mut seen_indices = BTreeSet::new();
        for (idx, slide) in ordered.iter().enumerate() {
            if slide.server_viewed || seen_store.is_seen(&slide.id) {
                seen_indices.insert(idx);
            }
        }
        let unseen_count = ordered.len().saturating_sub(seen_indices.len());
        groups.push(AgentStoryGroup {
            session,
            agent_id,
            agent_name,
            host,
            slides: ordered,
            latest_timestamp_ms,
            unseen_count,
            seen_indices,
        });
    }

    groups.sort_by(|lhs, rhs| {
        if lhs.has_unseen() != rhs.has_unseen() {
            return rhs.has_unseen().cmp(&lhs.has_unseen());
        }
        if lhs.latest_timestamp_ms != rhs.latest_timestamp_ms {
            return rhs.latest_timestamp_ms.cmp(&lhs.latest_timestamp_ms);
        }
        lhs.agent_name.to_ascii_lowercase().cmp(&rhs.agent_name.to_ascii_lowercase())
    });
    groups
}

/// Outcome of a Story viewer navigation step.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StepOutcome {
    Moved { group_index: usize, slide_index: usize },
    RestartCurrentSegment,
    Dismiss,
}

/// Deterministic navigation state machine for multi-agent, multi-segment Stories.
#[derive(Debug, Clone, PartialEq)]
pub struct StoryViewerNavigator {
    groups: Vec<AgentStoryGroup>,
    group_index: usize,
    slide_index: usize,
}

impl StoryViewerNavigator {
    pub fn new(groups: Vec<AgentStoryGroup>, initial_session: &str) -> Self {
        if let Some(idx) = groups.iter().position(|g| g.session == initial_session) {
            let slide_index = Self::clamped_initial_slide(&groups[idx]);
            Self {
                groups,
                group_index: idx,
                slide_index,
            }
        } else if let Some(first) = groups.first() {
            let slide_index = Self::clamped_initial_slide(first);
            Self {
                groups,
                group_index: 0,
                slide_index,
            }
        } else {
            Self {
                groups,
                group_index: 0,
                slide_index: 0,
            }
        }
    }

    fn clamped_initial_slide(group: &AgentStoryGroup) -> usize {
        if group.slides.is_empty() {
            0
        } else {
            group.first_unseen_index().min(group.slides.len() - 1)
        }
    }

    pub fn groups(&self) -> &[AgentStoryGroup] {
        &self.groups
    }

    pub fn group_index(&self) -> usize {
        self.group_index
    }

    pub fn slide_index(&self) -> usize {
        self.slide_index
    }

    pub fn active_group(&self) -> Option<&AgentStoryGroup> {
        self.groups.get(self.group_index)
    }

    pub fn active_slide(&self) -> Option<&StorySlide> {
        self.active_group()?.slides.get(self.slide_index)
    }

    /// Advances one segment within the active agent; past the last segment moves
    /// to the next agent's first unseen segment; past the final agent returns `Dismiss`.
    pub fn tap_right(&mut self) -> StepOutcome {
        let Some(group) = self.active_group() else {
            return StepOutcome::Dismiss;
        };
        if self.slide_index + 1 < group.slides.len() {
            self.slide_index += 1;
            return StepOutcome::Moved {
                group_index: self.group_index,
                slide_index: self.slide_index,
            };
        }
        self.next_group()
    }

    /// Retreats one segment within the active agent; from segment 0 moves to the
    /// previous agent's last segment; from the very first segment returns `RestartCurrentSegment`.
    pub fn tap_left(&mut self) -> StepOutcome {
        if self.active_group().is_none() {
            return StepOutcome::Dismiss;
        }
        if self.slide_index > 0 {
            self.slide_index -= 1;
            return StepOutcome::Moved {
                group_index: self.group_index,
                slide_index: self.slide_index,
            };
        }
        self.prev_group()
    }

    /// Jumps to the next non-empty agent group, or `Dismiss` past the last group.
    pub fn next_group(&mut self) -> StepOutcome {
        let mut next = self.group_index + 1;
        while next < self.groups.len() && self.groups[next].slides.is_empty() {
            next += 1;
        }
        if next >= self.groups.len() {
            return StepOutcome::Dismiss;
        }
        self.group_index = next;
        self.slide_index = Self::clamped_initial_slide(&self.groups[next]);
        StepOutcome::Moved {
            group_index: self.group_index,
            slide_index: self.slide_index,
        }
    }

    /// Jumps to the previous non-empty agent group's final slide, or `RestartCurrentSegment` at the start.
    pub fn prev_group(&mut self) -> StepOutcome {
        let mut prev = self.group_index;
        while prev > 0 {
            prev -= 1;
            if !self.groups[prev].slides.is_empty() {
                self.group_index = prev;
                self.slide_index = self.groups[prev].slides.len() - 1;
                return StepOutcome::Moved {
                    group_index: self.group_index,
                    slide_index: self.slide_index,
                };
            }
        }
        StepOutcome::RestartCurrentSegment
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    const NOW: i64 = 1_765_000_000_000;

    fn agent(session: &str, name: &str) -> StoryAgentMeta {
        StoryAgentMeta {
            session: session.into(),
            agent_id: format!("id-{session}"),
            display_name: name.into(),
            host: String::new(),
            is_janitor: false,
            is_helper: false,
        }
    }

    #[test]
    fn parses_multi_slide_story_group_preserving_slide_order() {
        let agents = vec![agent("theo", "Theo")];
        let artifacts = vec![
            // Arrive out of order within the same millisecond.
            json!({
                "artifact_id": "art-2",
                "session": "theo",
                "type": "story",
                "title": "After",
                "summary": "Cleaned layout",
                "url": "/media/after",
                "mime_type": "image/png",
                "created_at": NOW - 10_000,
                "updated_at": NOW - 10_000,
                "metadata": {
                    "media_kind": "image",
                    "story_group": "story-group-1",
                    "slide_index": 1,
                    "slide_count": 2
                }
            }),
            json!({
                "artifact_id": "art-1",
                "session": "theo",
                "type": "story",
                "title": "Before",
                "summary": "Old layout",
                "url": "/media/before",
                "mime_type": "image/png",
                "created_at": NOW - 10_000,
                "updated_at": NOW - 10_000,
                "metadata": {
                    "media_kind": "image",
                    "story_group": "story-group-1",
                    "slide_index": 0,
                    "slide_count": 2
                }
            }),
        ];
        let seen = StorySeenStore::in_memory();
        let groups = build_story_groups(&artifacts, &agents, &seen, NOW, DEFAULT_WINDOW_MS);
        assert_eq!(groups.len(), 1);
        let group = &groups[0];
        assert_eq!(group.session, "theo");
        assert_eq!(group.slides.len(), 2);
        assert_eq!(group.slides[0].artifact_id, "art-1");
        assert_eq!(group.slides[1].artifact_id, "art-2");
        assert_eq!(group.unseen_count, 2);
        assert_eq!(group.ring_state(), StoryRingState::Unseen { total: 2, unseen: 2 });
    }

    #[test]
    fn parses_embedded_segments_and_lenient_fields() {
        let agents = vec![agent("solu", "Solu")];
        let artifacts = vec![json!({
            "id": "story-embedded",
            "agent_session": "solu",
            "type": "story",
            "title": "Build demo",
            "caption": "Default caption",
            "created_at": (NOW - 5_000) / 1000,
            "viewed": 0,
            "segments": [
                {"id": "s1", "media_url": "/media/a.gif", "caption": "Looping transition", "viewed": 1},
                {"id": "s2", "media_url": "/media/b.mp4", "poster_url": "/media/b-thumb.png", "duration_ms": 12000}
            ]
        })];
        let seen = StorySeenStore::in_memory();
        let groups = build_story_groups(&artifacts, &agents, &seen, NOW, DEFAULT_WINDOW_MS);
        assert_eq!(groups.len(), 1);
        let g = &groups[0];
        assert_eq!(g.slides.len(), 2);
        assert_eq!(g.slides[0].media_kind, StoryMediaKind::AnimatedGif);
        assert!(g.slides[0].server_viewed);
        assert_eq!(g.slides[1].media_kind, StoryMediaKind::Video);
        assert_eq!(g.slides[1].image_path.as_deref(), Some("/media/b-thumb.png"));
        assert_eq!(g.slides[1].video_path.as_deref(), Some("/media/b.mp4"));
        assert_eq!(g.slides[1].duration_secs, 12.0);
        // Segment 0 was already viewed, segment 1 is unseen -> opens on index 1.
        assert_eq!(g.unseen_count, 1);
        assert_eq!(g.first_unseen_index(), 1);
    }

    #[test]
    fn filters_expired_excluded_old_and_long_non_story_videos() {
        let mut helper = agent("helper-1", "Helper");
        helper.is_helper = true;
        let agents = vec![agent("mike", "Mike"), helper];
        let artifacts = vec![
            // Excluded type
            json!({"artifact_id": "p1", "session": "mike", "type": "plan", "title": "Plan", "updated_at": NOW - 1000}),
            // Expired story
            json!({"artifact_id": "exp", "session": "mike", "type": "story", "title": "Gone", "updated_at": NOW - 1000, "expires_at": NOW - 10}),
            // Older than 24h window
            json!({"artifact_id": "old", "session": "mike", "type": "story", "title": "Old", "updated_at": NOW - DEFAULT_WINDOW_MS - 1000}),
            // Non-story video > 90s
            json!({"artifact_id": "longv", "session": "mike", "type": "video", "title": "Long", "url": "/media/long.mp4", "duration_ms": 120_000, "updated_at": NOW - 1000}),
            // Helper non-story media excluded
            json!({"artifact_id": "hv", "session": "helper-1", "type": "video", "title": "Clip", "url": "/media/h.mp4", "duration_ms": 5000, "updated_at": NOW - 1000}),
            // Helper explicit story IS included
            json!({"artifact_id": "hs", "session": "helper-1", "type": "story", "title": "Highlight", "url": "/media/h.png", "updated_at": NOW - 1000}),
            // Valid explicit story for Mike
            json!({"artifact_id": "ok", "session": "mike", "type": "story", "title": "Shipped", "summary": "New UI", "updated_at": NOW - 2000}),
        ];
        let seen = StorySeenStore::in_memory();
        let groups = build_story_groups(&artifacts, &agents, &seen, NOW, DEFAULT_WINDOW_MS);
        assert_eq!(groups.len(), 2);
        let mike = groups.iter().find(|g| g.session == "mike").expect("mike group");
        assert_eq!(mike.slides.len(), 1);
        assert_eq!(mike.slides[0].artifact_id, "ok");
        let helper_group = groups.iter().find(|g| g.session == "helper-1").expect("helper story");
        assert_eq!(helper_group.slides.len(), 1);
        assert_eq!(helper_group.slides[0].artifact_id, "hs");
    }

    #[test]
    fn navigator_walks_multi_segment_and_multi_agent_stories() {
        let agents = vec![agent("a", "Alice"), agent("b", "Bob")];
        let artifacts = vec![
            json!({"artifact_id": "a1", "session": "a", "type": "story", "title": "A1", "created_at": NOW - 5000, "updated_at": NOW - 5000}),
            json!({"artifact_id": "a2", "session": "a", "type": "story", "title": "A2", "created_at": NOW - 4000, "updated_at": NOW - 4000}),
            json!({"artifact_id": "b1", "session": "b", "type": "story", "title": "B1", "created_at": NOW - 3000, "updated_at": NOW - 3000}),
            json!({"artifact_id": "b2", "session": "b", "type": "story", "title": "B2", "created_at": NOW - 2000, "updated_at": NOW - 2000}),
        ];
        let mut seen = StorySeenStore::in_memory();
        // Mark b1 seen so opening Bob jumps directly to b2.
        seen.mark_seen(&format!("b1:{}", NOW - 3000), NOW);
        let groups = build_story_groups(&artifacts, &agents, &seen, NOW, DEFAULT_WINDOW_MS);
        // Bob has newer timestamp (NOW - 2000) and is unseen, so Bob is group 0, Alice is group 1.
        assert_eq!(groups[0].session, "b");
        assert_eq!(groups[1].session, "a");

        let mut nav = StoryViewerNavigator::new(groups, "b");
        assert_eq!(nav.group_index(), 0);
        assert_eq!(nav.slide_index(), 1);
        assert_eq!(nav.active_slide().unwrap().artifact_id, "b2");

        // Tap left retreats to b1; another tap left at (0, 0) restarts current segment.
        assert_eq!(nav.tap_left(), StepOutcome::Moved { group_index: 0, slide_index: 0 });
        assert_eq!(nav.tap_left(), StepOutcome::RestartCurrentSegment);

        // Tap right walks b1 -> b2 -> a1 -> a2 -> Dismiss.
        assert_eq!(nav.tap_right(), StepOutcome::Moved { group_index: 0, slide_index: 1 });
        assert_eq!(nav.tap_right(), StepOutcome::Moved { group_index: 1, slide_index: 0 });
        assert_eq!(nav.tap_right(), StepOutcome::Moved { group_index: 1, slide_index: 1 });
        assert_eq!(nav.tap_right(), StepOutcome::Dismiss);

        // Tap left from Alice slide 0 returns to Bob's final slide (b2).
        let _ = nav.tap_left(); // a1
        assert_eq!(nav.tap_left(), StepOutcome::Moved { group_index: 0, slide_index: 1 });
    }

    #[test]
    fn seen_store_persists_and_prunes() {
        let dir = std::env::temp_dir().join(format!("clarp-stories-seen-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let path = dir.join("stories_seen.json");
        {
            let mut store = StorySeenStore::load_or_create(path.clone());
            assert!(store.mark_seen("old-slide", NOW - DEFAULT_RETENTION_MS - 5000));
            assert!(store.mark_seen("fresh-slide", NOW));
            assert!(!store.is_seen("old-slide"));
            assert!(store.is_seen("fresh-slide"));
        }
        let reloaded = StorySeenStore::load_or_create(path);
        assert!(!reloaded.is_seen("old-slide"));
        assert!(reloaded.is_seen("fresh-slide"));
        let _ = std::fs::remove_dir_all(&dir);
    }
}
