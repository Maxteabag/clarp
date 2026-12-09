//! Pure artifact request/response payload builders and delete validation for Stories.

use serde_json::{Map, Value, json};

use crate::media::{MediaKind, fallback_title, format_part_title};
use crate::model::StorySlideInput;

/// Parameters shared across text and multi-slide media story publication.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StoryPublishMeta<'a> {
    pub session: &'a str,
    pub explicit_title: &'a str,
    pub caption: &'a str,
    pub link_url: Option<&'a str>,
    pub thumbnail_url: Option<&'a str>,
}

/// Builds the artifact creation body for a text-only story.
pub fn build_text_story_body(meta: &StoryPublishMeta<'_>) -> Result<Map<String, Value>, String> {
    let title = if !meta.explicit_title.is_empty() {
        meta.explicit_title.to_string()
    } else {
        fallback_title(meta.caption, None)
            .ok_or_else(|| "provide --media, --caption, or --title".to_string())?
    };

    let mut payload = Map::new();
    if let Some(link) = meta.link_url {
        payload.insert("url".to_string(), json!(link));
        payload.insert("source_url".to_string(), json!(link));
    }
    if let Some(thumb) = meta.thumbnail_url {
        payload.insert("thumbnail_url".to_string(), json!(thumb));
    }
    payload.insert(
        "metadata".to_string(),
        json!({ "media_kind": MediaKind::Text.as_str() }),
    );

    let mut body = Map::new();
    body.insert("session".to_string(), json!(meta.session));
    body.insert("type".to_string(), json!("story"));
    body.insert("title".to_string(), json!(title));
    body.insert("summary".to_string(), json!(meta.caption));
    body.insert("payload".to_string(), Value::Object(payload));
    Ok(body)
}

/// Builds the artifact creation body for one media slide within a single or multi-slide story.
pub fn build_media_slide_body(
    meta: &StoryPublishMeta<'_>,
    slide: &StorySlideInput<'_>,
    slide_index: usize,
    slide_count: usize,
    story_group: Option<&str>,
) -> Map<String, Value> {
    let base_title = if !meta.explicit_title.is_empty() {
        meta.explicit_title.to_string()
    } else {
        fallback_title(meta.caption, Some(slide.raw_path)).unwrap_or_else(|| "Story".to_string())
    };
    let title = match slide.part_label {
        Some(part) => format_part_title(&base_title, part.part_index, part.part_count),
        None => base_title,
    };

    let mut metadata = Map::new();
    metadata.insert(
        "media_kind".to_string(),
        json!(slide.asset.media_kind.as_str()),
    );
    if let Some(part) = slide.part_label {
        metadata.insert("part_index".to_string(), json!(part.part_index));
        metadata.insert("part_count".to_string(), json!(part.part_count));
    }
    if let Some(group) = story_group {
        metadata.insert("story_group".to_string(), json!(group));
        metadata.insert("slide_index".to_string(), json!(slide_index));
        metadata.insert("slide_count".to_string(), json!(slide_count));
    }

    let mut payload = Map::new();
    payload.insert("url".to_string(), json!(slide.asset.url));
    payload.insert("asset_id".to_string(), json!(slide.asset.asset_id));
    payload.insert("mime_type".to_string(), json!(slide.asset.mime_type));
    payload.insert("file_name".to_string(), json!(slide.asset.source_name));
    payload.insert("size_bytes".to_string(), json!(slide.asset.bytes));
    if let Some(duration_ms) = slide.asset.duration_ms.filter(|ms| *ms > 0) {
        payload.insert("duration_ms".to_string(), json!(duration_ms));
    }
    if let Some(thumb) = meta.thumbnail_url {
        payload.insert("thumbnail_url".to_string(), json!(thumb));
    }
    if let Some(link) = meta.link_url {
        payload.insert("source_url".to_string(), json!(link));
    }
    payload.insert("metadata".to_string(), Value::Object(metadata));

    let mut body = Map::new();
    body.insert("session".to_string(), json!(meta.session));
    body.insert("type".to_string(), json!("story"));
    body.insert("title".to_string(), json!(title));
    body.insert("summary".to_string(), json!(meta.caption));
    body.insert("payload".to_string(), Value::Object(payload));
    body
}

/// Formats a single published story artifact into the `clarp-story` JSON response envelope.
pub fn build_story_output(artifact: &Value, media_kind: MediaKind) -> Value {
    let mut out = Map::new();
    out.insert("ok".to_string(), json!(true));
    if let Some(id) = artifact.get("artifact_id") {
        out.insert("artifact_id".to_string(), id.clone());
    }
    if let Some(session) = artifact.get("session") {
        out.insert("session".to_string(), session.clone());
    }
    out.insert("type".to_string(), json!("story"));
    if let Some(title) = artifact.get("title") {
        out.insert("title".to_string(), title.clone());
    }
    if let Some(summary) = artifact.get("summary") {
        out.insert("summary".to_string(), summary.clone());
    }
    if let Some(url) = artifact.get("url") {
        out.insert("url".to_string(), url.clone());
    }
    if let Some(mime_type) = artifact.get("mime_type") {
        out.insert("mime_type".to_string(), mime_type.clone());
    }
    if let Some(thumbnail_url) = artifact.get("thumbnail_url") {
        out.insert("thumbnail_url".to_string(), thumbnail_url.clone());
    }
    if let Some(duration_ms) = artifact.get("duration_ms") {
        out.insert("duration_ms".to_string(), duration_ms.clone());
    }
    out.insert("media_kind".to_string(), json!(media_kind.as_str()));
    if let Some(metadata) = artifact
        .get("metadata")
        .or_else(|| artifact.get("payload").and_then(|p| p.get("metadata")))
    {
        out.insert("metadata".to_string(), metadata.clone());
    }
    out.insert("artifact".to_string(), artifact.clone());
    Value::Object(out)
}

/// Collapses published slide responses: returns the single slide object when `published.len() == 1`,
/// or a batch envelope containing `story_group`, `count`, `artifact_ids`, and `stories`.
pub fn build_batch_publish_output(
    session: &str,
    story_group: Option<&str>,
    mut published: Vec<Value>,
) -> Value {
    if published.len() == 1 {
        return published.remove(0);
    }
    let artifact_ids: Vec<Value> = published
        .iter()
        .filter_map(|item| item.get("artifact_id").cloned())
        .collect();
    json!({
        "ok": true,
        "session": session,
        "story_group": story_group,
        "count": published.len(),
        "artifact_ids": artifact_ids,
        "stories": published,
    })
}

/// Builds the JSON output for `clarp-story list`.
pub fn build_list_output(session: &str, stories: Vec<Value>) -> Value {
    json!({
        "ok": true,
        "session": session,
        "count": stories.len(),
        "stories": stories,
    })
}

/// Validated deletion target extracted from a story artifact.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DeleteTarget {
    pub artifact_session: String,
    pub expected_updated_at: i64,
}

/// Validates that an artifact exists as a story and belongs to `explicit_session` (if provided).
pub fn validate_delete_target(
    artifact: &Value,
    artifact_id: &str,
    explicit_session: Option<&str>,
) -> Result<DeleteTarget, String> {
    if artifact.get("type").and_then(Value::as_str) != Some("story") {
        return Err(format!("artifact '{artifact_id}' is not a story"));
    }
    let artifact_session = artifact
        .get("session")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    if let Some(explicit) = explicit_session.map(str::trim).filter(|s| !s.is_empty())
        && explicit != artifact_session
    {
        return Err(format!(
            "story '{artifact_id}' belongs to session '{artifact_session}', not '{explicit}'"
        ));
    }
    let expected_updated_at = artifact
        .get("updated_at")
        .and_then(Value::as_i64)
        .unwrap_or(0);
    Ok(DeleteTarget {
        artifact_session,
        expected_updated_at,
    })
}

/// Builds the JSON output for `clarp-story delete`.
pub fn build_delete_output(artifact_id: &str, session: &str, changed: Option<Value>) -> Value {
    json!({
        "ok": true,
        "deleted": true,
        "artifact_id": artifact_id,
        "session": session,
        "changed": changed.unwrap_or(json!(true)),
    })
}
