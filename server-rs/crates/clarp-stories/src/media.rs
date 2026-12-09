//! Pure media classification, fallback titles, video duration cap, and segment split plans.

use std::path::Path;

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

/// Maximum single-clip duration for a video story segment (90 seconds).
pub const MAX_STORY_VIDEO_DURATION_SECS: i64 = 90;

/// Maximum single-clip duration for a video story segment in milliseconds (90,000 ms).
pub const MAX_STORY_VIDEO_DURATION_MS: i64 = MAX_STORY_VIDEO_DURATION_SECS * 1_000;

/// Canonical kind of a story slide.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum MediaKind {
    Image,
    Gif,
    Video,
    Text,
}

impl MediaKind {
    /// Wire representation used in `metadata.media_kind` and tool output.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Image => "image",
            Self::Gif => "gif",
            Self::Video => "video",
            Self::Text => "text",
        }
    }

    /// Parses a wire `media_kind` string.
    pub fn parse(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "image" => Some(Self::Image),
            "gif" => Some(Self::Gif),
            "video" => Some(Self::Video),
            "text" => Some(Self::Text),
            _ => None,
        }
    }
}

/// Planned segment when splitting an over-limit video into <=90s story clips.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SplitSegment {
    pub part_index: usize,
    pub part_count: usize,
    pub start_secs: i64,
    pub duration_secs: i64,
    pub file_name: String,
}

/// Maps a file path's extension to its declared MIME type for story media uploads.
pub fn declared_mime_for_path(path: &Path) -> &'static str {
    let ext = path
        .extension()
        .and_then(|e| e.to_str())
        .map(str::to_ascii_lowercase);
    match ext.as_deref() {
        Some("png") => "image/png",
        Some("jpg" | "jpeg") => "image/jpeg",
        Some("webp") => "image/webp",
        Some("heic") => "image/heic",
        Some("heif") => "image/heif",
        Some("gif") => "image/gif",
        Some("mp4" | "m4v") => "video/mp4",
        Some("mov") => "video/quicktime",
        Some("webm") => "video/webm",
        _ => "",
    }
}

/// Classifies a MIME type into a supported story media kind (`image`, `gif`, or `video`).
pub fn media_kind_for_mime(mime: &str) -> Option<MediaKind> {
    let lower = mime.to_ascii_lowercase();
    if lower == "image/gif" {
        Some(MediaKind::Gif)
    } else if lower.starts_with("image/") {
        Some(MediaKind::Image)
    } else if lower.starts_with("video/") {
        Some(MediaKind::Video)
    } else {
        None
    }
}

/// Derives a fallback title from the first non-empty line of a caption (capped at 80 chars)
/// or from a media path's filename stem.
pub fn fallback_title(caption: &str, media_path: Option<&str>) -> Option<String> {
    let first_line = caption
        .lines()
        .map(str::trim)
        .find(|line| !line.is_empty())
        .unwrap_or("");
    if !first_line.is_empty() {
        let collapsed: String = first_line.split_whitespace().collect::<Vec<_>>().join(" ");
        let chars: Vec<char> = collapsed.chars().collect();
        if chars.len() <= 80 {
            return Some(collapsed);
        }
        let truncated: String = chars[..79].iter().collect();
        return Some(format!("{}…", truncated.trim_end()));
    }
    if let Some(raw_path) = media_path {
        let stem = Path::new(raw_path)
            .file_stem()
            .and_then(|s| s.to_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or("Story");
        return Some(stem.to_string());
    }
    None
}

/// Number of 90-second parts required to split a video of `duration_ms`.
pub fn story_video_part_count(duration_ms: i64) -> usize {
    if duration_ms <= MAX_STORY_VIDEO_DURATION_MS {
        return 1;
    }
    let parts = (duration_ms + MAX_STORY_VIDEO_DURATION_MS - 1) / MAX_STORY_VIDEO_DURATION_MS;
    usize::try_from(parts.max(1)).unwrap_or(1)
}

/// Formats a sequential part title: `"<base> (Part i/n)"`.
pub fn format_part_title(base_title: &str, part_index: usize, part_count: usize) -> String {
    format!("{base_title} (Part {part_index}/{part_count})")
}

/// Actionable refusal message when a video story exceeds the 90-second single-clip limit.
pub fn over_limit_video_error(raw_path: &str, duration_ms: i64) -> String {
    let secs = (duration_ms + 500) / 1_000;
    format!(
        "story video '{raw_path}' is {secs}s, exceeding the {MAX_STORY_VIDEO_DURATION_SECS}s single-clip story limit; \
record or trim a short highlight clip (<= {MAX_STORY_VIDEO_DURATION_SECS}s), \
pass --split to split it into sequential labelled {MAX_STORY_VIDEO_DURATION_SECS}s parts (Part 1/N .. Part N/N), \
or publish a regular video artifact for full-length recordings"
    )
}

/// Builds the deterministic segment split plan for a video of `total_duration_ms`.
pub fn plan_video_splits(stem: &str, total_duration_ms: i64) -> Vec<SplitSegment> {
    let clean_stem = stem.trim();
    let stem = if clean_stem.is_empty() {
        "story"
    } else {
        clean_stem
    };
    let part_count = story_video_part_count(total_duration_ms);
    let mut plan = Vec::with_capacity(part_count);
    for index in 0..part_count {
        let part_index = index + 1;
        let start_secs = i64::try_from(index)
            .unwrap_or(0)
            .saturating_mul(MAX_STORY_VIDEO_DURATION_SECS);
        plan.push(SplitSegment {
            part_index,
            part_count,
            start_secs,
            duration_secs: MAX_STORY_VIDEO_DURATION_SECS,
            file_name: format!("{stem}-part-{part_index}-of-{part_count}.mp4"),
        });
    }
    plan
}

/// True when a `story` artifact payload represents a video clip.
pub fn is_video_story_payload(payload: &Map<String, Value>) -> bool {
    if let Some(mime) = payload.get("mime_type").and_then(Value::as_str)
        && mime.trim().to_ascii_lowercase().starts_with("video/")
    {
        return true;
    }
    payload
        .get("metadata")
        .and_then(Value::as_object)
        .and_then(|meta| meta.get("media_kind"))
        .and_then(Value::as_str)
        .is_some_and(|kind| kind.trim().eq_ignore_ascii_case("video"))
}
