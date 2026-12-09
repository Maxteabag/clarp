---
name: clarp-video
description: Publish an existing video with inline playback and a thumbnail.
---
# Video
> **Availability:** `video` artifacts are part of core Chats/Artifacts; the `clarp-story` highlight path is available when `GET /server-info`'s `modules` lists `stories`.

Publish with `clarp-agent-artifacts create "$CLAUDE_PWA_SESSION" video TITLE SUMMARY JSON_PAYLOAD`.
Upload with `clarp-media-publish --session "$CLAUDE_PWA_SESSION" --json FILE`, then create type `video` with the returned `asset.url`, `mime_type`, `file_name`, and optional `thumbnail_url` and `duration_ms`.
Use `clarp-video` for full-length videos and walkthroughs in Chat/Artifacts (videos longer than 90 seconds are not shown in Stories). For quick visual highlights in the Story strip, record or trim a clip up to 90 seconds and publish it with `clarp-story`.
