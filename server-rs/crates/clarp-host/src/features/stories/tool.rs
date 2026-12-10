//! `clarp-story`: thin Host adapter for publishing visual-first Stories.
//!
//! Pure CLI parsing, media classification, video-cap/split planning, and artifact payload
//! construction live in [`clarp_stories`]. This module only handles Host I/O: reading local
//! media files, invoking `ffmpeg` when `--split` is requested, storing media bytes through
//! [`crate::media::store_bytes`], and managing `type: "story"` artifacts via [`crate::library`].

use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;

use axum::body::Bytes;
use clarp_kernel::media as kernel_media;
use clarp_stories::payload::StoryPublishMeta;
use clarp_stories::{
    DeleteArgs, ListArgs, MAX_STORY_VIDEO_DURATION_MS, MAX_STORY_VIDEO_DURATION_SECS, MediaKind,
    PartLabel, PublishArgs, StoryCommand, StorySlideInput, StoredAssetMeta, USAGE,
    build_batch_publish_output, build_delete_output, build_list_output, build_media_slide_body,
    build_story_output, build_text_story_body, declared_mime_for_path, media_kind_for_mime,
    over_limit_video_error, parse_command, plan_video_splits, resolve_session,
    validate_delete_target,
};
use serde_json::{Map, Value, json};

use crate::edge::{ApiError, App};
use crate::fleet::Member;
use crate::ids;
use crate::library;
use crate::media_manage::Denied;
use crate::tools::{ToolAnswer, ToolCall};

const SPLIT_FFMPEG_TIMEOUT: Duration = Duration::from_secs(120);

fn turn(call: &ToolCall) -> Option<&str> {
    call.env
        .get(crate::turn_identity::TURN_ENV)
        .map(String::as_str)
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

struct SplitPart {
    file_name: String,
    bytes: Vec<u8>,
    duration_ms: Option<i64>,
    part_label: PartLabel,
}

async fn run_ffmpeg_segment(
    input: &Path,
    output: &Path,
    start_secs: i64,
    duration_secs: i64,
    reencode: bool,
) -> Result<(), String> {
    let start_arg = start_secs.to_string();
    let duration_arg = duration_secs.to_string();
    let mut cmd = crate::child::asynchronous("ffmpeg");
    cmd.args([
        "-hide_banner",
        "-loglevel",
        "error",
        "-y",
        "-ss",
        &start_arg,
        "-i",
    ])
    .arg(input)
    .args(["-t", &duration_arg]);
    if reencode {
        cmd.args([
            "-c:v",
            "libx264",
            "-preset",
            "veryfast",
            "-pix_fmt",
            "yuv420p",
            "-c:a",
            "aac",
            "-movflags",
            "+faststart",
        ]);
    } else {
        cmd.args(["-c", "copy", "-movflags", "+faststart"]);
    }
    cmd.arg(output)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    let out = tokio::time::timeout(SPLIT_FFMPEG_TIMEOUT, cmd.output())
        .await
        .map_err(|_| "ffmpeg timed out while splitting story video".to_string())?
        .map_err(|error| {
            format!(
                "cannot run ffmpeg to split story video ({error}); trim the clip to <= {MAX_STORY_VIDEO_DURATION_SECS}s manually"
            )
        })?;
    if !out.status.success() {
        let stderr = String::from_utf8_lossy(&out.stderr);
        let detail = stderr.trim();
        return Err(if detail.is_empty() {
            format!("ffmpeg exited with status {}", out.status)
        } else {
            format!("ffmpeg failed: {detail}")
        });
    }
    Ok(())
}

async fn split_video_into_parts(
    input: &Path,
    raw_path: &str,
    total_duration_ms: i64,
) -> Result<Vec<SplitPart>, String> {
    let stem = input
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("story");
    let segments = plan_video_splits(stem, total_duration_ms);
    let temp_dir = std::env::temp_dir().join(format!("clarp-story-split-{}", ids::hex(8)));
    tokio::fs::create_dir_all(&temp_dir)
        .await
        .map_err(|error| format!("cannot create temp dir for video split: {error}"))?;
    let result = split_video_into_parts_in_dir(input, raw_path, &segments, &temp_dir).await;
    let _ = tokio::fs::remove_dir_all(&temp_dir).await;
    result
}

async fn split_video_into_parts_in_dir(
    input: &Path,
    raw_path: &str,
    segments: &[clarp_stories::SplitSegment],
    temp_dir: &Path,
) -> Result<Vec<SplitPart>, String> {
    let mut parts = Vec::with_capacity(segments.len());
    for seg in segments {
        let out_path: PathBuf = temp_dir.join(&seg.file_name);

        let mut bytes: Option<Vec<u8>> = None;
        let mut duration_ms: Option<i64> = None;
        if run_ffmpeg_segment(input, &out_path, seg.start_secs, seg.duration_secs, false)
            .await
            .is_ok()
            && let Ok(candidate) = tokio::fs::read(&out_path).await
            && !candidate.is_empty()
        {
            let probed = crate::media::probe_local_video_duration_ms(&out_path, &candidate).await;
            if probed.is_none_or(|ms| ms <= MAX_STORY_VIDEO_DURATION_MS) {
                bytes = Some(candidate);
                duration_ms = probed;
            }
        }

        if bytes.is_none() {
            run_ffmpeg_segment(input, &out_path, seg.start_secs, seg.duration_secs, true)
                .await
                .map_err(|why| {
                    format!(
                        "failed to split '{raw_path}' (part {}/{}): {why}",
                        seg.part_index, seg.part_count
                    )
                })?;
            let candidate = tokio::fs::read(&out_path).await.map_err(|error| {
                format!(
                    "cannot read split video part {}/{}: {error}",
                    seg.part_index, seg.part_count
                )
            })?;
            if candidate.is_empty() {
                return Err(format!(
                    "splitting '{raw_path}' produced an empty file for part {}/{}",
                    seg.part_index, seg.part_count
                ));
            }
            let probed = crate::media::probe_local_video_duration_ms(&out_path, &candidate).await;
            if let Some(ms) = probed
                && ms > MAX_STORY_VIDEO_DURATION_MS
            {
                return Err(format!(
                    "split part {}/{} of '{raw_path}' still exceeded {MAX_STORY_VIDEO_DURATION_SECS}s",
                    seg.part_index, seg.part_count
                ));
            }
            bytes = Some(candidate);
            duration_ms = probed;
        }

        if let Some(part_bytes) = bytes {
            parts.push(SplitPart {
                file_name: seg.file_name.clone(),
                bytes: part_bytes,
                duration_ms,
                part_label: PartLabel {
                    part_index: seg.part_index,
                    part_count: seg.part_count,
                },
            });
        }
    }
    Ok(parts)
}

fn asset_meta(
    asset: clarp_kernel::media::Asset,
    media_kind: MediaKind,
    duration_ms: Option<i64>,
) -> StoredAssetMeta {
    let url = format!("/media/{}", asset.asset_id);
    StoredAssetMeta {
        asset_id: asset.asset_id,
        mime_type: asset.mime_type,
        source_name: asset.source_name,
        bytes: asset.bytes,
        url,
        media_kind,
        duration_ms,
    }
}

async fn read_and_validate_media(
    cwd: &str,
    raw_path: &str,
) -> Result<(PathBuf, Vec<u8>, String, &'static str, MediaKind, String), String> {
    let resolved = Path::new(cwd).join(raw_path);
    let bytes = tokio::fs::read(&resolved).await.map_err(|error| {
        let said = error.to_string();
        let what = said.split(" (os error").next().unwrap_or(&said);
        format!("cannot read '{raw_path}': {what}")
    })?;
    let file_name = resolved
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or(raw_path)
        .to_string();
    let declared = declared_mime_for_path(&resolved);
    let reading = kernel_media::read(&bytes, &file_name, declared).map_err(|refused| {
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
    Ok((resolved, bytes, file_name, declared, media_kind, reading.mime))
}

async fn prepare_story_slides<'a>(
    app: &App,
    member: &Member,
    cwd: &str,
    raw_path: &'a str,
    caption: &str,
    allow_split: bool,
) -> Result<Vec<StorySlideInput<'a>>, String> {
    let (resolved, bytes, file_name, declared, media_kind, _mime) =
        read_and_validate_media(cwd, raw_path).await?;

    let probed_video_ms = if media_kind == MediaKind::Video {
        crate::media::probe_local_video_duration_ms(&resolved, &bytes).await
    } else {
        None
    };

    if media_kind == MediaKind::Video
        && let Some(duration_ms) = probed_video_ms
        && duration_ms > MAX_STORY_VIDEO_DURATION_MS
    {
        if !allow_split {
            return Err(over_limit_video_error(raw_path, duration_ms));
        }
        let split_parts = split_video_into_parts(&resolved, raw_path, duration_ms).await?;
        let mut prepared = Vec::with_capacity(split_parts.len());
        for part in split_parts {
            let stored = crate::media::store_bytes(
                app,
                member,
                Bytes::from(part.bytes),
                &part.file_name,
                "video/mp4",
                caption,
                "clarp-story",
            )
            .await
            .map_err(denied_message)?;
            let part_duration_ms = match part.duration_ms {
                Some(ms) if ms > 0 => Some(ms),
                _ => crate::media::probe_duration_ms(app, &stored.asset).await,
            };
            prepared.push(StorySlideInput {
                raw_path,
                asset: asset_meta(stored.asset, MediaKind::Video, part_duration_ms),
                part_label: Some(part.part_label),
            });
        }
        return Ok(prepared);
    }

    let stored = crate::media::store_bytes(
        app,
        member,
        Bytes::from(bytes),
        &file_name,
        declared,
        caption,
        "clarp-story",
    )
    .await
    .map_err(denied_message)?;
    let duration_ms = if media_kind == MediaKind::Video {
        match probed_video_ms {
            Some(ms) if ms > 0 => Some(ms),
            _ => crate::media::probe_duration_ms(app, &stored.asset).await,
        }
    } else {
        None
    };
    Ok(vec![StorySlideInput {
        raw_path,
        asset: asset_meta(stored.asset, media_kind, duration_ms),
        part_label: None,
    }])
}

async fn store_story_thumbnail(
    app: &App,
    member: &Member,
    cwd: &str,
    raw_path: &str,
) -> Result<String, String> {
    let (_resolved, bytes, file_name, declared, media_kind, mime) =
        read_and_validate_media(cwd, raw_path).await?;
    if media_kind == MediaKind::Video {
        return Err(format!("thumbnail '{raw_path}' must be an image, got '{mime}'"));
    }
    let stored = crate::media::store_bytes(
        app,
        member,
        Bytes::from(bytes),
        &file_name,
        declared,
        "",
        "clarp-story",
    )
    .await
    .map_err(denied_message)?;
    Ok(format!("/media/{}", stored.asset.asset_id))
}

async fn publish(app: &App, call: &ToolCall, parsed: PublishArgs) -> Result<Value, String> {
    let session = resolve_session(parsed.session.as_deref(), &call.env)?;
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

    let thumbnail_url = match parsed
        .thumbnail
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        Some(thumb_path) => Some(store_story_thumbnail(app, &member, &call.cwd, thumb_path).await?),
        None => None,
    };

    let meta = StoryPublishMeta {
        session: &session,
        explicit_title: &explicit_title,
        caption: &caption,
        link_url: link_url.as_deref(),
        thumbnail_url: thumbnail_url.as_deref(),
    };

    if parsed.media.is_empty() {
        let body = build_text_story_body(&meta)?;
        let artifact = library::create(app, &body, turn(call))
            .await
            .map_err(|error| api_refusal(&error))?;
        return Ok(build_story_output(&artifact, MediaKind::Text));
    }

    // Validate and store all media slides before creating story artifacts so an invalid or
    // over-cap video fails cleanly.
    let mut slides = Vec::with_capacity(parsed.media.len());
    for raw_path in &parsed.media {
        let prepared =
            prepare_story_slides(app, &member, &call.cwd, raw_path, &caption, parsed.split).await?;
        slides.extend(prepared);
    }

    let slide_count = slides.len();
    let story_group = (slide_count > 1).then(|| format!("story-group-{}", ids::hex(8)));
    let mut published = Vec::with_capacity(slide_count);

    for (index, slide) in slides.into_iter().enumerate() {
        let media_kind = slide.asset.media_kind;
        let body = build_media_slide_body(&meta, &slide, index, slide_count, story_group.as_deref());
        let artifact = library::create(app, &body, turn(call))
            .await
            .map_err(|error| api_refusal(&error))?;
        published.push(build_story_output(&artifact, media_kind));
    }

    Ok(build_batch_publish_output(
        &session,
        story_group.as_deref(),
        published,
    ))
}

async fn list(app: &App, call: &ToolCall, parsed: ListArgs) -> Result<Value, String> {
    let session = resolve_session(parsed.session.as_deref(), &call.env)?;
    if app.member(&session).is_none() {
        return Err(format!("unknown session '{session}'"));
    }
    let stories = library::of_session_kind(app, &session, "story").await;
    Ok(build_list_output(&session, stories))
}

async fn delete(app: &App, parsed: DeleteArgs) -> Result<Value, String> {
    let Some(artifact) = library::find(app, &parsed.artifact_id) else {
        return Err(format!("story not found: '{}'", parsed.artifact_id));
    };
    let target = validate_delete_target(&artifact, &parsed.artifact_id, parsed.session.as_deref())?;
    let mut body = Map::new();
    body.insert(
        "expected_updated_at".to_string(),
        json!(target.expected_updated_at),
    );
    let done = library::change(app, &format!("{}/discard", parsed.artifact_id), body)
        .await
        .map_err(|error| api_refusal(&error))?;
    Ok(build_delete_output(
        &parsed.artifact_id,
        &target.artifact_session,
        done.get("changed").cloned(),
    ))
}

/// Answers `pod-story` (and backwards-compatible alias `clarp-story`).
pub(super) async fn run(app: &App, call: &ToolCall) -> ToolAnswer {
    let label = if call.tool.is_empty() {
        "pod-story"
    } else {
        call.tool.as_str()
    };
    let failed = |why: String| ToolAnswer::said(1, format!("{label}: {why}"));
    let cmd = match parse_command(&call.argv) {
        Ok(cmd) => cmd,
        Err(why) => return failed(why),
    };
    let result = match cmd {
        StoryCommand::Empty => return ToolAnswer::said(2, USAGE),
        StoryCommand::Help => return ToolAnswer::printed(0, USAGE),
        StoryCommand::Publish(parsed) => publish(app, call, parsed).await,
        StoryCommand::List(parsed) => list(app, call, parsed).await,
        StoryCommand::Delete(parsed) => delete(app, parsed).await,
    };
    match result {
        Ok(value) => ToolAnswer::printed(0, value.to_string()),
        Err(why) => failed(why),
    }
}
