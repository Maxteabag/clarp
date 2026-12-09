#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::collections::BTreeMap;
use std::path::Path;

use serde_json::json;

use crate::payload::StoryPublishMeta;
use crate::*;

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
fn parse_command_handles_subcommands_help_empty_and_shorthand() {
    assert_eq!(parse_command(&[]).unwrap(), StoryCommand::Empty);
    assert_eq!(
        parse_command(&args(&["--help"])).unwrap(),
        StoryCommand::Help
    );
    assert!(matches!(
        parse_command(&args(&["publish", "shot.png"])).unwrap(),
        StoryCommand::Publish(p) if p.media == vec!["shot.png"]
    ));
    assert!(matches!(
        parse_command(&args(&["shot.png", "--caption", "Quick"])).unwrap(),
        StoryCommand::Publish(p) if p.media == vec!["shot.png"] && p.caption.as_deref() == Some("Quick")
    ));
    assert!(matches!(
        parse_command(&args(&["list", "--session=nova"])).unwrap(),
        StoryCommand::List(l) if l.session.as_deref() == Some("nova")
    ));
    assert!(matches!(
        parse_command(&args(&["delete", "art-1"])).unwrap(),
        StoryCommand::Delete(d) if d.artifact_id == "art-1"
    ));
}

#[test]
fn resolve_session_prefers_explicit_then_clarp_then_claude_pwa() {
    let mut env = BTreeMap::new();
    assert!(resolve_session(None, &env).is_err());

    env.insert("CLAUDE_PWA_SESSION".into(), "legacy-1".into());
    assert_eq!(resolve_session(None, &env).unwrap(), "legacy-1");

    env.insert("CLARP_SESSION".into(), "modern-2".into());
    assert_eq!(resolve_session(None, &env).unwrap(), "modern-2");

    assert_eq!(
        resolve_session(Some("explicit-3"), &env).unwrap(),
        "explicit-3"
    );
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
        ("a.png", "image/png", MediaKind::Image),
        ("a.jpg", "image/jpeg", MediaKind::Image),
        ("a.JPEG", "image/jpeg", MediaKind::Image),
        ("a.webp", "image/webp", MediaKind::Image),
        ("a.heic", "image/heic", MediaKind::Image),
        ("a.gif", "image/gif", MediaKind::Gif),
        ("a.mp4", "video/mp4", MediaKind::Video),
        ("a.m4v", "video/mp4", MediaKind::Video),
        ("a.mov", "video/quicktime", MediaKind::Video),
        ("a.webm", "video/webm", MediaKind::Video),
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

#[test]
fn parse_publish_handles_split_flag_and_rejects_value() {
    let parsed = parse_publish(&args(&["clip.mp4", "--split", "--title", "Demo"])).unwrap();
    assert!(parsed.split);
    assert_eq!(parsed.media, vec!["clip.mp4"]);
    assert!(parse_publish(&args(&["--split=true"])).is_err());
}

#[test]
fn story_video_cap_helpers_compute_parts_labels_and_plan() {
    assert_eq!(story_video_part_count(30_000), 1);
    assert_eq!(story_video_part_count(90_000), 1);
    assert_eq!(story_video_part_count(90_001), 2);
    assert_eq!(story_video_part_count(180_000), 2);
    assert_eq!(story_video_part_count(180_001), 3);

    assert_eq!(format_part_title("Demo", 1, 3), "Demo (Part 1/3)");
    let msg = over_limit_video_error("walkthrough.mp4", 185_000);
    assert!(msg.contains("185s"));
    assert!(msg.contains("90s"));
    assert!(msg.contains("--split"));

    let segments = plan_video_splits("walkthrough", 185_000);
    assert_eq!(segments.len(), 3);
    assert_eq!(segments[0].start_secs, 0);
    assert_eq!(segments[0].file_name, "walkthrough-part-1-of-3.mp4");
    assert_eq!(segments[1].start_secs, 90);
    assert_eq!(segments[2].start_secs, 180);
    assert_eq!(segments[2].file_name, "walkthrough-part-3-of-3.mp4");
}

#[test]
fn slide_and_text_builders_emit_canonical_story_payloads() {
    let meta = StoryPublishMeta {
        session: "nova-1",
        explicit_title: "",
        caption: "Release recap\nDetails",
        link_url: Some("https://example.com/release"),
        thumbnail_url: Some("/media/thumb-1"),
    };
    let text_body = build_text_story_body(&meta).unwrap();
    assert_eq!(text_body["type"], "story");
    assert_eq!(text_body["title"], "Release recap");
    assert_eq!(text_body["payload"]["metadata"]["media_kind"], "text");
    assert_eq!(
        text_body["payload"]["source_url"],
        "https://example.com/release"
    );

    let slide = StorySlideInput {
        raw_path: "demo.mp4",
        asset: StoredAssetMeta {
            asset_id: "asset-1".into(),
            mime_type: "video/mp4".into(),
            source_name: "demo-part-1-of-2.mp4".into(),
            bytes: 4096,
            url: "/media/asset-1".into(),
            media_kind: MediaKind::Video,
            duration_ms: Some(90_000),
        },
        part_label: Some(PartLabel {
            part_index: 1,
            part_count: 2,
        }),
    };
    let slide_body = build_media_slide_body(&meta, &slide, 0, 2, Some("story-group-ab12"));
    assert_eq!(slide_body["title"], "Release recap (Part 1/2)");
    assert_eq!(
        slide_body["payload"]["metadata"]["story_group"],
        "story-group-ab12"
    );
    assert_eq!(slide_body["payload"]["metadata"]["slide_index"], 0);
    assert_eq!(slide_body["payload"]["metadata"]["slide_count"], 2);
    assert_eq!(slide_body["payload"]["duration_ms"], 90_000);
    assert!(is_video_story_payload(
        slide_body["payload"].as_object().unwrap()
    ));
}

#[test]
fn delete_target_validation_checks_type_and_session_ownership() {
    let artifact = json!({
        "artifact_id": "art-7",
        "type": "story",
        "session": "nova-1",
        "updated_at": 12345,
    });
    let target = validate_delete_target(&artifact, "art-7", Some("nova-1")).unwrap();
    assert_eq!(target.artifact_session, "nova-1");
    assert_eq!(target.expected_updated_at, 12345);

    assert!(validate_delete_target(&artifact, "art-7", Some("other-2")).is_err());
    let non_story = json!({ "artifact_id": "art-8", "type": "document", "session": "nova-1" });
    assert!(validate_delete_target(&non_story, "art-8", None).is_err());
}

#[test]
fn grouping_filtering_and_recap_policies_order_and_summarize_decks() {
    let artifacts = [
        json!({
            "artifact_id": "s-2",
            "type": "story",
            "session": "nova-1",
            "title": "Deck Slide 2",
            "summary": "Second",
            "created_at": 2_000,
            "updated_at": 2_000,
            "payload": {
                "mime_type": "video/mp4",
                "duration_ms": 45_000,
                "metadata": {
                    "media_kind": "video",
                    "story_group": "grp-1",
                    "slide_index": 1,
                    "slide_count": 2
                }
            }
        }),
        json!({
            "artifact_id": "s-1",
            "type": "story",
            "session": "nova-1",
            "title": "Deck Slide 1",
            "summary": "First",
            "created_at": 1_000,
            "updated_at": 1_000,
            "payload": {
                "mime_type": "image/png",
                "metadata": {
                    "media_kind": "image",
                    "story_group": "grp-1",
                    "slide_index": 0,
                    "slide_count": 2
                }
            }
        }),
        json!({
            "artifact_id": "s-3",
            "type": "story",
            "session": "aria-2",
            "title": "Standalone Note",
            "summary": "Shipped",
            "created_at": 5_000,
            "updated_at": 5_000,
            "payload": {
                "metadata": { "media_kind": "text" }
            }
        }),
        json!({
            "artifact_id": "not-a-story",
            "type": "report",
            "session": "nova-1"
        }),
    ];

    let items: Vec<StoryItem> = artifacts
        .iter()
        .filter_map(StoryItem::from_artifact)
        .collect();
    assert_eq!(items.len(), 3);

    let only_nova = filter_stories(
        &items,
        &StoryFilter {
            session: Some("nova-1"),
            ..StoryFilter::default()
        },
    );
    assert_eq!(only_nova.len(), 2);

    let groups = group_stories(&items);
    assert_eq!(groups.len(), 2);
    assert_eq!(groups[0].group_id, "s-3");
    assert_eq!(groups[1].group_id, "grp-1");
    assert_eq!(groups[1].slides[0].artifact_id, "s-1");
    assert_eq!(groups[1].slides[1].artifact_id, "s-2");

    let recap = build_recap(&items, 5);
    assert_eq!(recap.total_slides, 3);
    assert_eq!(recap.group_count, 2);
    assert_eq!(recap.session_count, 2);
    assert_eq!(recap.image_count, 1);
    assert_eq!(recap.video_count, 1);
    assert_eq!(recap.text_count, 1);
    assert_eq!(recap.total_video_duration_ms, 45_000);
    assert_eq!(recap.latest_at_ms, Some(5_000));
    assert_eq!(recap.headlines, vec!["Standalone Note", "Deck Slide 1"]);
}
