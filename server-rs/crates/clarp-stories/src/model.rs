//! Pure Stories domain models: slides, groups, items, and recaps.

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::media::{MediaKind, media_kind_for_mime};

/// Sequential part label for a split video story (`Part index/count`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct PartLabel {
    pub part_index: usize,
    pub part_count: usize,
}

/// Transport-free metadata of an already-stored media asset used to build a story slide.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StoredAssetMeta {
    pub asset_id: String,
    pub mime_type: String,
    pub source_name: String,
    pub bytes: u64,
    pub url: String,
    pub media_kind: MediaKind,
    pub duration_ms: Option<i64>,
}

/// Pure input for building one media slide's artifact request body.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StorySlideInput<'a> {
    pub raw_path: &'a str,
    pub asset: StoredAssetMeta,
    pub part_label: Option<PartLabel>,
}

/// Normalized view of a published story artifact for grouping, filtering, and recaps.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StoryItem {
    pub artifact_id: String,
    pub session: String,
    pub title: String,
    pub summary: String,
    pub media_kind: MediaKind,
    pub story_group: Option<String>,
    pub slide_index: Option<usize>,
    pub slide_count: Option<usize>,
    pub part_index: Option<usize>,
    pub part_count: Option<usize>,
    pub duration_ms: Option<i64>,
    pub created_at_ms: i64,
    pub updated_at_ms: i64,
}

impl StoryItem {
    /// Extracts a normalized [`StoryItem`] from a wire story artifact JSON object.
    /// Returns `None` if the artifact is not of `type == "story"` or lacks an `artifact_id`.
    pub fn from_artifact(artifact: &Value) -> Option<Self> {
        if artifact.get("type").and_then(Value::as_str) != Some("story") {
            return None;
        }
        let artifact_id = artifact
            .get("artifact_id")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())?
            .to_string();
        let session = artifact
            .get("session")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string();
        let title = artifact
            .get("title")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string();
        let summary = artifact
            .get("summary")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string();

        let metadata = artifact
            .get("metadata")
            .or_else(|| artifact.get("payload").and_then(|p| p.get("metadata")))
            .and_then(Value::as_object);

        let media_kind = metadata
            .and_then(|m| m.get("media_kind"))
            .and_then(Value::as_str)
            .and_then(MediaKind::parse)
            .or_else(|| {
                artifact
                    .get("mime_type")
                    .or_else(|| artifact.get("payload").and_then(|p| p.get("mime_type")))
                    .and_then(Value::as_str)
                    .and_then(media_kind_for_mime)
            })
            .unwrap_or(MediaKind::Text);

        let usize_field = |key: &str| {
            metadata
                .and_then(|m| m.get(key))
                .and_then(Value::as_u64)
                .and_then(|n| usize::try_from(n).ok())
        };

        let story_group = metadata
            .and_then(|m| m.get("story_group"))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string);

        let duration_ms = artifact
            .get("duration_ms")
            .or_else(|| artifact.get("payload").and_then(|p| p.get("duration_ms")))
            .and_then(Value::as_i64)
            .filter(|ms| *ms > 0);

        let created_at_ms = artifact
            .get("created_at")
            .and_then(Value::as_i64)
            .unwrap_or(0);
        let updated_at_ms = artifact
            .get("updated_at")
            .and_then(Value::as_i64)
            .unwrap_or(created_at_ms);

        Some(Self {
            artifact_id,
            session,
            title,
            summary,
            media_kind,
            story_group,
            slide_index: usize_field("slide_index"),
            slide_count: usize_field("slide_count"),
            part_index: usize_field("part_index"),
            part_count: usize_field("part_count"),
            duration_ms,
            created_at_ms,
            updated_at_ms,
        })
    }
}

/// A logical story group: either a multi-slide batch sharing a `story_group` ID or a single slide.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StoryGroup {
    pub group_id: String,
    pub session: String,
    pub latest_at_ms: i64,
    pub slides: Vec<StoryItem>,
}

/// Aggregate summary of a collection of stories (for recaps and digests).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StoryRecap {
    pub total_slides: usize,
    pub group_count: usize,
    pub session_count: usize,
    pub image_count: usize,
    pub gif_count: usize,
    pub video_count: usize,
    pub text_count: usize,
    pub total_video_duration_ms: i64,
    pub latest_at_ms: Option<i64>,
    pub headlines: Vec<String>,
}
