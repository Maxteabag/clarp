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
