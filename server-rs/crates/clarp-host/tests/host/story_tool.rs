//! Integration tests for the `clarp-story` agent tool and `type: "story"` artifacts.

use super::*;

fn story_env_as(
    host: &Host,
    dir: &std::path::Path,
    tool_name: &str,
    envs: &[(&str, &str)],
    args: &[&str],
) -> (i32, String, String) {
    let mut command = sealed_command(dir, env!("CARGO_BIN_EXE_clarp-host"));
    command
        .arg("tool")
        .arg(tool_name)
        .args(args)
        .current_dir(dir)
        .env("CLARP_HOST_ADDR", &host.address)
        .env("CLARP_HOST_TOKEN", &host.token)
        .env_remove("CLARP_BACKGROUND_WORKER_PID")
        .env_remove("CLARP_SESSION")
        .env_remove("CLAUDE_PWA_SESSION");
    for (k, v) in envs {
        command.env(k, v);
    }
    let out = command.ended();
    (
        out.status.code().unwrap_or(-1),
        String::from_utf8_lossy(&out.stdout).into_owned(),
        String::from_utf8_lossy(&out.stderr).into_owned(),
    )
}

fn story_env(
    host: &Host,
    dir: &std::path::Path,
    envs: &[(&str, &str)],
    args: &[&str],
) -> (i32, String, String) {
    story_env_as(host, dir, "pod-story", envs, args)
}

fn fetch_bytes(host: &Host, path: &str) -> (u16, Vec<u8>) {
    let mut stream = TcpStream::connect(&host.address).unwrap();
    stream
        .set_read_timeout(Some(Duration::from_secs(20)))
        .unwrap();
    let authorization = if host.token.is_empty() {
        String::new()
    } else {
        format!("Authorization: Bearer {}\r\n", host.token)
    };
    let request =
        format!("GET {path} HTTP/1.1\r\nHost: test\r\nConnection: close\r\n{authorization}\r\n");
    stream.write_all(request.as_bytes()).unwrap();
    let mut response = Vec::new();
    stream.read_to_end(&mut response).unwrap();
    let split = response
        .windows(4)
        .position(|w| w == b"\r\n\r\n")
        .unwrap_or(response.len());
    let head = std::str::from_utf8(&response[..split]).unwrap();
    let body = if split + 4 <= response.len() {
        response[split + 4..].to_vec()
    } else {
        Vec::new()
    };
    let status = head
        .split_whitespace()
        .nth(1)
        .and_then(|code| code.parse().ok())
        .unwrap_or_else(|| panic!("no status in: {head}"));
    (status, body)
}

fn minimal_png() -> Vec<u8> {
    // 1x1 transparent PNG
    vec![
        0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A, 0x00, 0x00, 0x00, 0x0D, b'I', b'H', b'D',
        b'R', 0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x01, 0x08, 0x06, 0x00, 0x00, 0x00, 0x1F,
        0x15, 0xC4, 0x89, 0x00, 0x00, 0x00, 0x0A, b'I', b'D', b'A', b'T', 0x78, 0x9C, 0x63, 0x00,
        0x01, 0x00, 0x00, 0x05, 0x00, 0x01, 0x0D, 0x0A, 0x2D, 0xB4, 0x00, 0x00, 0x00, 0x00, b'I',
        b'E', b'N', b'D', 0xAE, 0x42, 0x60, 0x82,
    ]
}

fn minimal_gif() -> Vec<u8> {
    // 1x1 GIF89a
    vec![
        b'G', b'I', b'F', b'8', b'9', b'a', 0x01, 0x00, 0x01, 0x00, 0x80, 0x00, 0x00, 0x00, 0x00,
        0x00, 0xFF, 0xFF, 0xFF, 0x2C, 0x00, 0x00, 0x00, 0x00, 0x01, 0x00, 0x01, 0x00, 0x00, 0x02,
        0x02, 0x44, 0x01, 0x00, 0x3B,
    ]
}

fn minimal_mp4() -> Vec<u8> {
    // Minimal ISO BMFF ftyp box recognized as video/mp4
    vec![
        0x00, 0x00, 0x00, 0x14, b'f', b't', b'y', b'p', b'i', b's', b'o', b'm', 0x00, 0x00, 0x02,
        0x00, b'i', b's', b'o', b'm',
    ]
}

fn mp4_with_duration_secs(seconds: u32) -> Vec<u8> {
    // ftyp + moov(mvhd v0 with timescale=1000, duration=seconds*1000)
    let mut out = minimal_mp4();
    let timescale: u32 = 1_000;
    let duration: u32 = seconds.saturating_mul(timescale);
    // mvhd FullBox v0: 8-byte header + 4-byte version/flags + 16-byte times/timescale/duration = 28 bytes
    let mut mvhd = Vec::with_capacity(28);
    mvhd.extend_from_slice(&28u32.to_be_bytes());
    mvhd.extend_from_slice(b"mvhd");
    mvhd.extend_from_slice(&[0u8; 4]); // version 0 + flags
    mvhd.extend_from_slice(&0u32.to_be_bytes()); // creation_time
    mvhd.extend_from_slice(&0u32.to_be_bytes()); // modification_time
    mvhd.extend_from_slice(&timescale.to_be_bytes());
    mvhd.extend_from_slice(&duration.to_be_bytes());

    let moov_size = u32::try_from(8 + mvhd.len()).unwrap_or(36);
    out.extend_from_slice(&moov_size.to_be_bytes());
    out.extend_from_slice(b"moov");
    out.extend_from_slice(&mvhd);
    out
}

#[test]
fn clarp_story_publishes_image_gif_video_multislide_and_text_then_lists_and_deletes() {
    let place = Place::new("story-tool-e2e");
    let host = place.start();
    let session = host.new_agent("Storyteller");

    let png_bytes = minimal_png();
    let gif_bytes = minimal_gif();
    let mp4_bytes = minimal_mp4();
    std::fs::write(place.root.join("shot.png"), &png_bytes).unwrap();
    std::fs::write(place.root.join("anim.gif"), &gif_bytes).unwrap();
    std::fs::write(place.root.join("clip.mp4"), &mp4_bytes).unwrap();
    std::fs::write(place.root.join("poster.png"), &png_bytes).unwrap();
    std::fs::write(place.root.join("notes.txt"), b"not visual").unwrap();

    // 1. Ergonomic shorthand with CLARP_SESSION env auto-resolution (image).
    let (exit, out, err) = story_env(
        &host,
        &place.root,
        &[("CLARP_SESSION", &session)],
        &["shot.png", "--caption", "Fresh UI build"],
    );
    assert_eq!(exit, 0, "stderr: {err}");
    let img_story: Value = serde_json::from_str(&out).unwrap();
    assert_eq!(img_story["ok"], true);
    assert_eq!(img_story["type"], "story");
    assert_eq!(img_story["title"], "Fresh UI build");
    assert_eq!(img_story["summary"], "Fresh UI build");
    assert_eq!(img_story["media_kind"], "image");
    assert_eq!(img_story["mime_type"], "image/png");
    assert_eq!(img_story["metadata"]["media_kind"], "image");
    let img_url = img_story["url"].as_str().unwrap();
    assert!(img_url.starts_with("/media/"), "unexpected url: {img_url}");
    let (status, fetched) = fetch_bytes(&host, img_url);
    assert_eq!(status, 200);
    assert_eq!(fetched, png_bytes);

    // 2. GIF story with CLAUDE_PWA_SESSION fallback env auto-resolution.
    let (exit, out, err) = story_env(
        &host,
        &place.root,
        &[("CLAUDE_PWA_SESSION", &session)],
        &[
            "publish",
            "--media",
            "anim.gif",
            "--title",
            "Smooth loop",
            "--caption",
            "60 fps drawer spring",
        ],
    );
    assert_eq!(exit, 0, "stderr: {err}");
    let gif_story: Value = serde_json::from_str(&out).unwrap();
    assert_eq!(gif_story["media_kind"], "gif");
    assert_eq!(gif_story["mime_type"], "image/gif");
    assert_eq!(gif_story["metadata"]["media_kind"], "gif");
    let gif_url = gif_story["url"].as_str().unwrap();
    let (status, fetched_gif) = fetch_bytes(&host, gif_url);
    assert_eq!(status, 200);
    assert_eq!(fetched_gif, gif_bytes);

    // 3. Video story with explicit --session, --thumbnail, and --url.
    let (exit, out, err) = story_env(
        &host,
        &place.root,
        &[],
        &[
            "publish",
            "--session",
            &session,
            "--media",
            "clip.mp4",
            "--thumbnail",
            "poster.png",
            "--title",
            "Physics clip",
            "--caption",
            "Quick particle demo",
            "--url",
            "https://example.com/demo",
        ],
    );
    assert_eq!(exit, 0, "stderr: {err}");
    let vid_story: Value = serde_json::from_str(&out).unwrap();
    assert_eq!(vid_story["media_kind"], "video");
    assert_eq!(vid_story["mime_type"], "video/mp4");
    assert_eq!(vid_story["metadata"]["media_kind"], "video");
    assert_eq!(
        vid_story["artifact"]["source_url"],
        "https://example.com/demo"
    );
    let thumb_url = vid_story["thumbnail_url"].as_str().unwrap();
    assert!(thumb_url.starts_with("/media/"));
    let (status, fetched_thumb) = fetch_bytes(&host, thumb_url);
    assert_eq!(status, 200);
    assert_eq!(fetched_thumb, png_bytes);

    // 4. Multi-slide story sequence sharing a story_group.
    let (exit, out, err) = story_env(
        &host,
        &place.root,
        &[("CLARP_SESSION", &session)],
        &[
            "publish",
            "--media",
            "shot.png",
            "--media",
            "anim.gif",
            "--title",
            "Before & after",
            "--caption",
            "Two-slide sequence",
        ],
    );
    assert_eq!(exit, 0, "stderr: {err}");
    let multi: Value = serde_json::from_str(&out).unwrap();
    assert_eq!(multi["ok"], true);
    assert_eq!(multi["count"], 2);
    let group = multi["story_group"].as_str().unwrap();
    assert!(group.starts_with("story-group-"));
    let slides = multi["stories"].as_array().unwrap();
    assert_eq!(slides.len(), 2);
    assert_eq!(slides[0]["media_kind"], "image");
    assert_eq!(slides[0]["metadata"]["story_group"], group);
    assert_eq!(slides[0]["metadata"]["slide_index"], 0);
    assert_eq!(slides[0]["metadata"]["slide_count"], 2);
    assert_eq!(slides[1]["media_kind"], "gif");
    assert_eq!(slides[1]["metadata"]["story_group"], group);
    assert_eq!(slides[1]["metadata"]["slide_index"], 1);
    assert_eq!(slides[1]["metadata"]["slide_count"], 2);

    // 5. Text-only story.
    let (exit, out, err) = story_env(
        &host,
        &place.root,
        &[("CLARP_SESSION", &session)],
        &[
            "publish",
            "--title",
            "Quick note",
            "--caption",
            "Zero regressions on the new build",
        ],
    );
    assert_eq!(exit, 0, "stderr: {err}");
    let text_story: Value = serde_json::from_str(&out).unwrap();
    assert_eq!(text_story["media_kind"], "text");
    assert_eq!(text_story["type"], "story");
    assert_eq!(text_story["metadata"]["media_kind"], "text");
    assert!(text_story.get("url").is_none());

    // 6. Non-visual media file is refused cleanly.
    let (exit, _, err) = story_env(
        &host,
        &place.root,
        &[("CLARP_SESSION", &session)],
        &["publish", "--media", "notes.txt", "--caption", "nope"],
    );
    assert_eq!(exit, 1);
    assert!(
        err.contains("invalid media") || err.contains("unsupported story media"),
        "unexpected stderr: {err}"
    );

    // 7. List returns all 6 published stories.
    let (exit, out, err) = story_env(
        &host,
        &place.root,
        &[("CLARP_SESSION", &session)],
        &["list"],
    );
    assert_eq!(exit, 0, "stderr: {err}");
    let listed: Value = serde_json::from_str(&out).unwrap();
    assert_eq!(listed["ok"], true);
    assert_eq!(listed["count"], 6);
    assert_eq!(listed["stories"].as_array().unwrap().len(), 6);

    // 8. Delete removes one story and list reflects the deletion.
    let to_delete = text_story["artifact_id"].as_str().unwrap();
    let (exit, out, err) = story_env(
        &host,
        &place.root,
        &[("CLARP_SESSION", &session)],
        &["delete", to_delete, "--session", &session],
    );
    assert_eq!(exit, 0, "stderr: {err}");
    let deleted: Value = serde_json::from_str(&out).unwrap();
    assert_eq!(deleted["ok"], true);
    assert_eq!(deleted["deleted"], true);
    assert_eq!(deleted["artifact_id"], to_delete);

    let (exit, out, err) = story_env(
        &host,
        &place.root,
        &[("CLARP_SESSION", &session)],
        &["list"],
    );
    assert_eq!(exit, 0, "stderr: {err}");
    let after: Value = serde_json::from_str(&out).unwrap();
    assert_eq!(after["count"], 5);
    assert!(
        after["stories"]
            .as_array()
            .unwrap()
            .iter()
            .all(|s| s["artifact_id"] != to_delete)
    );

    // Deleting the same story again fails cleanly (tested via legacy `clarp-story` alias too).
    let (exit, _, err) = story_env_as(&host, &place.root, "clarp-story", &[], &["delete", to_delete]);
    assert_eq!(exit, 1);
    assert!(err.contains("story not found"), "unexpected stderr: {err}");

    // Legacy `clarp-story` alias still lists and publishes identically to `pod-story`.
    let (exit, out, err) = story_env_as(
        &host,
        &place.root,
        "clarp-story",
        &[("POD_SESSION", &session)],
        &["list"],
    );
    assert_eq!(exit, 0, "stderr: {err}");
    let listed_alias: Value = serde_json::from_str(&out).unwrap();
    assert_eq!(listed_alias["session"], session);
}

#[test]
fn clarp_story_enforces_90s_single_clip_video_duration_limit() {
    let place = Place::new("story-tool-video-cap");
    let host = place.start();
    let session = host.new_agent("Clipper");

    std::fs::write(place.root.join("cap90.mp4"), mp4_with_duration_secs(90)).unwrap();
    std::fs::write(place.root.join("long120.mp4"), mp4_with_duration_secs(120)).unwrap();

    // 90s clip is accepted at the cap boundary.
    let (exit, out, err) = story_env(
        &host,
        &place.root,
        &[("CLARP_SESSION", &session)],
        &[
            "publish",
            "--media",
            "cap90.mp4",
            "--title",
            "90s highlight",
        ],
    );
    assert_eq!(exit, 0, "stderr: {err}");
    let ok_story: Value = serde_json::from_str(&out).unwrap();
    assert_eq!(ok_story["ok"], true);
    assert_eq!(ok_story["media_kind"], "video");
    assert_eq!(ok_story["duration_ms"], 90_000);

    // 120s clip is rejected with actionable guidance pointing to <= 90s clips and --split.
    let (exit, _, err) = story_env(
        &host,
        &place.root,
        &[("CLARP_SESSION", &session)],
        &[
            "publish",
            "--media",
            "long120.mp4",
            "--title",
            "Full walkthrough",
        ],
    );
    assert_eq!(exit, 1);
    assert!(
        err.contains("90s") && err.contains("--split"),
        "expected 90s cap and --split guidance, got: {err}"
    );
}
