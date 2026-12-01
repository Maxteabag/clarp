//! `clarp-story`: first-class agent tool for publishing visual-first Stories.
//!
//! Stores media files through the Host's gallery/media store ([`crate::media::store_bytes`])
//! and creates `type: "story"` artifacts through [`crate::library`].

use std::path::Path;

use axum::body::Bytes;
use clarp_kernel::media as kernel_media;
use serde_json::{Map, Value, json};

use crate::edge::{ApiError, App};
use crate::fleet::Member;
use crate::ids;
use crate::library;
use crate::media_manage::Denied;
use crate::tools::{ToolAnswer, ToolCall};

const USAGE: &str = "usage: clarp-story publish [--session SESSION] [--media PATH]... \
[--title TITLE] [--caption TEXT] [--thumbnail PATH] [--url LINK]\n\
       clarp-story [PATH]... [--session SESSION] [--title TITLE] [--caption TEXT] \
[--thumbnail PATH] [--url LINK]\n\
       clarp-story list [--session SESSION]\n\
       clarp-story delete ARTIFACT_ID [--session SESSION]";

#[derive(Debug, Default, PartialEq, Eq)]
struct PublishArgs {
    session: Option<String>,
    media: Vec<String>,
    title: Option<String>,
    caption: Option<String>,
    thumbnail: Option<String>,
    url: Option<String>,
}

#[derive(Debug, Default, PartialEq, Eq)]
struct ListArgs {
    session: Option<String>,
}

#[derive(Debug, Default, PartialEq, Eq)]
struct DeleteArgs {
    artifact_id: String,
    session: Option<String>,
}

fn turn(call: &ToolCall) -> Option<&str> {
    call.env
        .get(crate::turn_identity::TURN_ENV)
        .map(String::as_str)
}

fn resolve_session(explicit: Option<&str>, call: &ToolCall) -> Result<String, String> {
    if let Some(session) = explicit.map(str::trim).filter(|s| !s.is_empty()) {
        return Ok(session.to_string());
    }
    for key in ["CLARP_SESSION", "CLAUDE_PWA_SESSION"] {
        if let Some(session) = call.env.get(key).map(|s| s.trim()).filter(|s| !s.is_empty()) {
            return Ok(session.to_string());
        }
    }
    Err(
        "session required (pass --session or set CLARP_SESSION / CLAUDE_PWA_SESSION)".to_string(),
    )
}

fn split_option(arg: &str) -> (&str, Option<&str>) {
    match arg.split_once('=') {
        Some((name, value)) if name.starts_with("--") => (name, Some(value)),
        _ => (arg, None),
    }
}

fn parse_publish(args: &[String]) -> Result<PublishArgs, String> {
    let mut parsed = PublishArgs::default();
    let mut iter = args.iter();
    while let Some(arg) = iter.next() {
        let (name, attached) = split_option(arg);
        match name {
            "--session" | "--media" | "--title" | "--caption" | "--thumbnail" | "--url" => {
                let value = match attached {
                    Some(v) => v.to_string(),
                    None => iter
                        .next()
                        .cloned()
                        .ok_or_else(|| format!("argument {name}: expected one argument"))?,
                };
                match name {
                    "--session" => parsed.session = Some(value),
                    "--media" => parsed.media.push(value),
                    "--title" => parsed.title = Some(value),
                    "--caption" => parsed.caption = Some(value),
                    "--thumbnail" => parsed.thumbnail = Some(value),
                    "--url" => parsed.url = Some(value),
                    _ => unreachable!(),
                }
            }
            other if other.starts_with("--") => {
                return Err(format!("unrecognized argument: {arg}"));
            }
            _ => parsed.media.push(arg.clone()),
        }
    }
    Ok(parsed)
}

fn parse_list(args: &[String]) -> Result<ListArgs, String> {
    let mut parsed = ListArgs::default();
    let mut iter = args.iter();
    while let Some(arg) = iter.next() {
        let (name, attached) = split_option(arg);
        match name {
            "--session" => {
                let value = match attached {
                    Some(v) => v.to_string(),
                    None => iter
                        .next()
                        .cloned()
                        .ok_or_else(|| "argument --session: expected one argument".to_string())?,
                };
                parsed.session = Some(value);
            }
            _ => return Err(format!("unrecognized argument: {arg}")),
        }
    }
    Ok(parsed)
}

fn parse_delete(args: &[String]) -> Result<DeleteArgs, String> {
    let mut parsed = DeleteArgs::default();
    let mut iter = args.iter();
    let mut positional = Vec::new();
    while let Some(arg) = iter.next() {
        let (name, attached) = split_option(arg);
        match name {
            "--session" => {
                let value = match attached {
                    Some(v) => v.to_string(),
                    None => iter
                        .next()
                        .cloned()
                        .ok_or_else(|| "argument --session: expected one argument".to_string())?,
                };
                parsed.session = Some(value);
            }
            other if other.starts_with("--") => {
                return Err(format!("unrecognized argument: {arg}"));
            }
            _ => positional.push(arg.clone()),
        }
    }
    match positional.as_slice() {
        [id] if !id.trim().is_empty() => {
            parsed.artifact_id = id.trim().to_string();
            Ok(parsed)
        }
        [] => Err("the following argument is required: ARTIFACT_ID".to_string()),
        _ => Err(format!(
            "unrecognized arguments: {}",
            positional[1..].join(" ")
        )),
    }
}

fn declared_mime_for_path(path: &Path) -> &'static str {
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

fn media_kind_for_mime(mime: &str) -> Option<&'static str> {
    let lower = mime.to_ascii_lowercase();
    if lower == "image/gif" {
        Some("gif")
    } else if lower.starts_with("image/") {
        Some("image")
    } else if lower.starts_with("video/") {
        Some("video")
    } else {
        None
    }
}

fn fallback_title(caption: &str, media_path: Option<&str>) -> Option<String> {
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

fn denied_message(denied: Denied) -> String {
    match denied {
        Denied::Error(error) => api_refusal(&error),
        Denied::Gone { id, .. } => format!("media asset '{id}' was removed"),
    }
}

fn api_refusal(error: &ApiError) -> String {
    let status = error.status();
    format!(
        "HTTP Error {}: {}: {}",
        status.as_u16(),
        status.canonical_reason().unwrap_or("Error"),
        error.message()
    )
}

struct StoredMedia {
    asset: clarp_kernel::media::Asset,
    media_kind: &'static str,
    url: String,
    duration_ms: Option<i64>,
}

async fn store_story_media(
    app: &App,
    member: &Member,
    cwd: &str,
    raw_path: &str,
    caption: &str,
    require_image_only: bool,
) -> Result<StoredMedia, String> {
    let resolved = Path::new(cwd).join(raw_path);
    let bytes = tokio::fs::read(&resolved).await.map_err(|error| {
        let said = error.to_string();
        let what = said.split(" (os error").next().unwrap_or(&said);
        format!("cannot read '{raw_path}': {what}")
    })?;
    let file_name = resolved
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or(raw_path);
    let declared = declared_mime_for_path(&resolved);
    let reading = kernel_media::read(&bytes, file_name, declared).map_err(|refused| {
        format!(
            "invalid media '{}': {} (expected png/jpg/webp/heic, gif, or mp4/mov/m4v/webm)",
            raw_path,
            refused.words()
        )
    })?;
    let Some(media_kind) = media_kind_for_mime(&reading.mime) else {
        return Err(format!(
            "unsupported story media type '{}' for '{}'; expected an image (png/jpg/webp/heic), gif, or video (mp4/mov/m4v/webm)",
            reading.mime, raw_path
        ));
    };
    if require_image_only && media_kind == "video" {
        return Err(format!(
            "thumbnail '{}' must be an image, got '{}'",
            raw_path, reading.mime
        ));
    }
    let stored = crate::media::store_bytes(
        app,
        member,
        Bytes::from(bytes),
        file_name,
        declared,
        caption,
        "clarp-story",
    )
    .await
    .map_err(denied_message)?;
    let duration_ms = if media_kind == "video" {
        crate::media::probe_duration_ms(app, &stored.asset).await
    } else {
        None
    };
    let url = format!("/media/{}", stored.asset.asset_id);
    Ok(StoredMedia {
        asset: stored.asset,
        media_kind,
        url,
        duration_ms,
    })
}

fn story_output(artifact: &Value, media_kind: &str) -> Value {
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
    out.insert("media_kind".to_string(), json!(media_kind));
    if let Some(metadata) = artifact
        .get("metadata")
        .or_else(|| artifact.get("payload").and_then(|p| p.get("metadata")))
    {
        out.insert("metadata".to_string(), metadata.clone());
    }
    out.insert("artifact".to_string(), artifact.clone());
    Value::Object(out)
}

async fn publish(app: &App, call: &ToolCall, args: &[String]) -> Result<Value, String> {
    let parsed = parse_publish(args)?;
    let session = resolve_session(parsed.session.as_deref(), call)?;
    let member = app
        .member(&session)
        .ok_or_else(|| format!("unknown session '{session}'"))?;
    let caption = parsed.caption.as_deref().unwrap_or("").trim().to_string();
    let explicit_title = parsed.title.as_deref().unwrap_or("").trim().to_string();
    let link_url = parsed
        .url
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);

    if parsed.media.is_empty() && caption.is_empty() && explicit_title.is_empty() {
        return Err("provide --media, --caption, or --title".to_string());
    }

    let thumbnail_url = match parsed.thumbnail.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
        Some(thumb_path) => {
            let stored =
                store_story_media(app, &member, &call.cwd, thumb_path, "", true).await?;
            Some(stored.url)
        }
        None => None,
    };

    if parsed.media.is_empty() {
        let title = if !explicit_title.is_empty() {
            explicit_title
        } else {
            fallback_title(&caption, None)
                .ok_or_else(|| "provide --media, --caption, or --title".to_string())?
        };
        let mut payload = Map::new();
        if let Some(ref link) = link_url {
            payload.insert("url".to_string(), json!(link));
            payload.insert("source_url".to_string(), json!(link));
        }
        if let Some(ref thumb) = thumbnail_url {
            payload.insert("thumbnail_url".to_string(), json!(thumb));
        }
        payload.insert("metadata".to_string(), json!({ "media_kind": "text" }));
        let mut body = Map::new();
        body.insert("session".to_string(), json!(session));
        body.insert("type".to_string(), json!("story"));
        body.insert("title".to_string(), json!(title));
        body.insert("summary".to_string(), json!(caption));
        body.insert("payload".to_string(), Value::Object(payload));
        let artifact = library::create(app, &body, turn(call))
            .await
            .map_err(|error| api_refusal(&error))?;
        return Ok(story_output(&artifact, "text"));
    }

    // Validate and store all media slides before creating story artifacts so an invalid file
    // fails cleanly.
    let mut slides = Vec::with_capacity(parsed.media.len());
    for raw_path in &parsed.media {
        let stored =
            store_story_media(app, &member, &call.cwd, raw_path, &caption, false).await?;
        slides.push((raw_path.as_str(), stored));
    }

    let slide_count = slides.len();
    let story_group = (slide_count > 1).then(|| format!("story-group-{}", ids::hex(8)));
    let mut published = Vec::with_capacity(slide_count);

    for (index, (raw_path, stored)) in slides.into_iter().enumerate() {
        let title = if !explicit_title.is_empty() {
            explicit_title.clone()
        } else {
            fallback_title(&caption, Some(raw_path)).unwrap_or_else(|| "Story".to_string())
        };
        let mut metadata = Map::new();
        metadata.insert("media_kind".to_string(), json!(stored.media_kind));
        if let Some(ref group) = story_group {
            metadata.insert("story_group".to_string(), json!(group));
            metadata.insert("slide_index".to_string(), json!(index));
            metadata.insert("slide_count".to_string(), json!(slide_count));
        }
        let mut payload = Map::new();
        payload.insert("url".to_string(), json!(stored.url));
        payload.insert("asset_id".to_string(), json!(stored.asset.asset_id));
        payload.insert("mime_type".to_string(), json!(stored.asset.mime_type));
        payload.insert("file_name".to_string(), json!(stored.asset.source_name));
        payload.insert("size_bytes".to_string(), json!(stored.asset.bytes));
        if let Some(duration_ms) = stored.duration_ms.filter(|ms| *ms > 0) {
            payload.insert("duration_ms".to_string(), json!(duration_ms));
        }
        if let Some(ref thumb) = thumbnail_url {
            payload.insert("thumbnail_url".to_string(), json!(thumb));
        }
        if let Some(ref link) = link_url {
            payload.insert("source_url".to_string(), json!(link));
        }
        payload.insert("metadata".to_string(), Value::Object(metadata));

        let mut body = Map::new();
        body.insert("session".to_string(), json!(session));
        body.insert("type".to_string(), json!("story"));
        body.insert("title".to_string(), json!(title));
        body.insert("summary".to_string(), json!(caption));
        body.insert("payload".to_string(), Value::Object(payload));

        let artifact = library::create(app, &body, turn(call))
            .await
            .map_err(|error| api_refusal(&error))?;
        published.push(story_output(&artifact, stored.media_kind));
    }

    if published.len() == 1 {
        Ok(published.remove(0))
    } else {
        let artifact_ids: Vec<Value> = published
            .iter()
            .filter_map(|item| item.get("artifact_id").cloned())
            .collect();
        Ok(json!({
            "ok": true,
            "session": session,
            "story_group": story_group,
            "count": published.len(),
            "artifact_ids": artifact_ids,
            "stories": published,
        }))
    }
}

async fn list(app: &App, call: &ToolCall, args: &[String]) -> Result<Value, String> {
    let parsed = parse_list(args)?;
    let session = resolve_session(parsed.session.as_deref(), call)?;
    if app.member(&session).is_none() {
        return Err(format!("unknown session '{session}'"));
    }
    let stories = library::of_session_kind(app, &session, "story").await;
    Ok(json!({
        "ok": true,
        "session": session,
        "count": stories.len(),
        "stories": stories,
    }))
}

async fn delete(app: &App, _call: &ToolCall, args: &[String]) -> Result<Value, String> {
    let parsed = parse_delete(args)?;
    let Some(artifact) = library::find(app, &parsed.artifact_id) else {
        return Err(format!("story not found: '{}'", parsed.artifact_id));
    };
    if artifact.get("type").and_then(Value::as_str) != Some("story") {
        return Err(format!(
            "artifact '{}' is not a story",
            parsed.artifact_id
        ));
    }
    let artifact_session = artifact
        .get("session")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    if let Some(explicit) = parsed
        .session
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        && explicit != artifact_session
    {
        return Err(format!(
            "story '{}' belongs to session '{}', not '{}'",
            parsed.artifact_id, artifact_session, explicit
        ));
    }
    let expected_updated_at = artifact
        .get("updated_at")
        .and_then(Value::as_i64)
        .unwrap_or(0);
    let mut body = Map::new();
    body.insert("expected_updated_at".to_string(), json!(expected_updated_at));
    let done = library::change(app, &format!("{}/discard", parsed.artifact_id), body)
        .await
        .map_err(|error| api_refusal(&error))?;
    Ok(json!({
        "ok": true,
        "deleted": true,
        "artifact_id": parsed.artifact_id,
        "session": artifact_session,
        "changed": done.get("changed").cloned().unwrap_or(json!(true)),
    }))
}

/// Answers `clarp-story`.
pub async fn run(app: &App, call: &ToolCall) -> ToolAnswer {
    let failed = |why: String| ToolAnswer::said(1, format!("clarp-story: {why}"));
    let Some((first, rest)) = call.argv.split_first() else {
        return ToolAnswer::said(2, USAGE);
    };
    if matches!(first.as_str(), "-h" | "--help" | "help") {
        return ToolAnswer::printed(0, USAGE);
    }
    let result = match first.as_str() {
        "publish" => publish(app, call, rest).await,
        "list" => list(app, call, rest).await,
        "delete" => delete(app, call, rest).await,
        // Ergonomic shorthand: `clarp-story [PATH] --caption "..."`
        _ => publish(app, call, &call.argv).await,
    };
    match result {
        Ok(value) => ToolAnswer::printed(0, value.to_string()),
        Err(why) => failed(why),
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;

    fn args(items: &[&str]) -> Vec<String> {
        items.iter().map(|s| (*s).to_string()).collect()
    }

    #[test]
    fn parse_publish_supports_flags_equals_and_positional_media() {
        let parsed = parse_publish(&args(&[
            "shot1.png",
            "--media",
            "clip.mp4",
            "--media=anim.gif",
            "--title",
            "Before & After",
            "--caption=Look at the new FPS!",
            "--thumbnail",
            "poster.jpg",
            "--url",
            "https://example.com/demo",
            "--session",
            "nova-1234",
        ]))
        .unwrap();
        assert_eq!(parsed.media, vec!["shot1.png", "clip.mp4", "anim.gif"]);
        assert_eq!(parsed.title.as_deref(), Some("Before & After"));
        assert_eq!(parsed.caption.as_deref(), Some("Look at the new FPS!"));
        assert_eq!(parsed.thumbnail.as_deref(), Some("poster.jpg"));
        assert_eq!(parsed.url.as_deref(), Some("https://example.com/demo"));
        assert_eq!(parsed.session.as_deref(), Some("nova-1234"));
    }

    #[test]
    fn parse_publish_rejects_unknown_flag_and_missing_value() {
        assert_eq!(
            parse_publish(&args(&["--unknown"])).unwrap_err(),
            "unrecognized argument: --unknown"
        );
        assert_eq!(
            parse_publish(&args(&["--media"])).unwrap_err(),
            "argument --media: expected one argument"
        );
    }

    #[test]
    fn resolve_session_prefers_explicit_then_clarp_then_claude_pwa() {
        let mut call = ToolCall::default();
        assert!(resolve_session(None, &call).is_err());

        call.env
            .insert("CLAUDE_PWA_SESSION".into(), "legacy-1".into());
        assert_eq!(resolve_session(None, &call).unwrap(), "legacy-1");

        call.env.insert("CLARP_SESSION".into(), "modern-2".into());
        assert_eq!(resolve_session(None, &call).unwrap(), "modern-2");

        assert_eq!(resolve_session(Some("explicit-3"), &call).unwrap(), "explicit-3");
    }

    #[test]
    fn fallback_title_derives_from_caption_or_filename() {
        assert_eq!(
            fallback_title("  First line  \nSecond line", Some("shot.png")).as_deref(),
            Some("First line")
        );
        assert_eq!(
            fallback_title("", Some("/tmp/new-dashboard.png")).as_deref(),
            Some("new-dashboard")
        );
        assert_eq!(fallback_title("", None), None);
        let long = "a".repeat(100);
        let titled = fallback_title(&long, None).unwrap();
        assert!(titled.ends_with('…'));
        assert_eq!(titled.chars().count(), 80);
    }

    #[test]
    fn mime_and_media_kind_mapping_covers_images_gifs_and_videos() {
        for (file, expected_mime, expected_kind) in [
            ("a.png", "image/png", "image"),
            ("a.jpg", "image/jpeg", "image"),
            ("a.JPEG", "image/jpeg", "image"),
            ("a.webp", "image/webp", "image"),
            ("a.heic", "image/heic", "image"),
            ("a.gif", "image/gif", "gif"),
            ("a.mp4", "video/mp4", "video"),
            ("a.m4v", "video/mp4", "video"),
            ("a.mov", "video/quicktime", "video"),
            ("a.webm", "video/webm", "video"),
        ] {
            let mime = declared_mime_for_path(Path::new(file));
            assert_eq!(mime, expected_mime, "{file}");
            assert_eq!(media_kind_for_mime(mime), Some(expected_kind), "{file}");
        }
        assert_eq!(media_kind_for_mime("application/pdf"), None);
        assert_eq!(media_kind_for_mime("text/plain"), None);
    }

    #[test]
    fn parse_delete_and_list_validate_arguments() {
        let del = parse_delete(&args(&["artifact-abc", "--session", "nova"])).unwrap();
        assert_eq!(del.artifact_id, "artifact-abc");
        assert_eq!(del.session.as_deref(), Some("nova"));
        assert!(parse_delete(&args(&[])).is_err());

        let lst = parse_list(&args(&["--session=nova"])).unwrap();
        assert_eq!(lst.session.as_deref(), Some("nova"));
        assert!(parse_list(&args(&["extra"])).is_err());
    }
}
