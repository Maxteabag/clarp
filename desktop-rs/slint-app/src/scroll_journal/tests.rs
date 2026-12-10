use super::*;
    

    fn moved(cause: &str, old_place: f32, new_place: f32) -> Move {
        Move {
            pane: "pane-1".into(),
            cause: cause.into(),
            old: -9000.0,
            new: -1000.0,
            old_place,
            new_place,
            content: 10_480.0,
            viewport: 480.0,
            at_end: false,
            follow: false,
            rows: 321,
        }
    }

    #[test]
    fn following_is_silent_unless_it_moves_the_reader_up() {
        let mut journal = Journal::default();
        let now = Instant::now();
        assert_eq!(journal.record(&moved("follow", 0.98, 1.0), now, "t"), None);
        let up = journal.record(&moved("follow", 1.0, 0.5), now, "t").expect("a pin that carried the reader up is logged");
        assert!(up.contains("cause=follow"), "{up}");
        assert!(up.contains("10.4 viewports up"), "{up}");
    }

    #[test]
    fn a_line_says_the_cause_offsets_place_and_rows() {
        let line = Journal::default().record(&moved("key:Home", 1.0, 0.0), Instant::now(), "12:00:00.000").expect("logged");
        assert_eq!(
            line,
            "scroll 12:00:00.000 pane=pane-1 cause=key:Home offset -9000 -> -1000 place 1.000 -> 0.000 (row ~320 -> ~0 of 321; 20.8 viewports up) content 10480 viewport 480 at-end false follow false"
        );
    }

    #[test]
    fn each_pane_and_cause_logs_a_few_lines_per_window_then_counts_the_rest() {
        let mut journal = Journal::default();
        let start = Instant::now();
        let logged = (0..10).filter(|_| journal.record(&moved("seek", 1.0, 0.9), start, "t").is_some()).count();
        assert_eq!(logged, LINES_PER_WINDOW as usize);
        assert!(journal.record(&moved("unexplained", 1.0, 0.0), start, "t").is_some(), "another cause has its own window");
        let next = journal.record(&moved("seek", 1.0, 0.9), start + WINDOW, "t").expect("a new window logs again");
        assert!(next.ends_with("(4 more like it not logged)"), "{next}");
    }

    fn at_end(rows: i32, content: f32) -> Shot {
        Shot { offset: 480.0 - content, content, viewport: 480.0, top: format!("row-{}", rows - 4), top_index: rows - 4, follow: true, rows, ..Shot::default() }
    }

    fn frames(shots: &[(Shot, &[&str])]) -> Vec<Frame> {
        shots
            .iter()
            .enumerate()
            .map(|(i, (shot, events))| Frame { at: Duration::from_millis(16 * i as u64), shot: shot.clone(), events: events.iter().map(|e| (*e).to_owned()).collect() })
            .collect()
    }

    #[test]
    fn a_jump_up_that_comes_back_is_a_flash() {
        let end = at_end(78, 8421.0);
        let up = Shot { offset: -3887.0, top: "row-39".into(), top_index: 39, ..end.clone() };
        let shots = [(end.clone(), &[][..]), (up.clone(), &["rows -1 +1"][..]), (up, &[][..]), (end, &["follow"][..])];
        let found = frames(&shots);
        assert_eq!(detect(&found[..3]), None, "still away is not a flash yet");
        let flash = detect(&found).expect("back within three frames");
        assert_eq!(flash.kind, "jump_back");
        assert_eq!(flash.frames_away, 2);
        assert_eq!(flash.jumped, Duration::from_millis(16));
        assert!((flash.viewports - 4054.0 / 480.0).abs() < 0.01, "{flash:?}");
    }

    #[test]
    fn blank_space_past_the_end_that_comes_back_is_a_flash() {
        let end = at_end(93, 6095.0);
        let past = Shot { offset: -6115.0 - 700.0, ..end.clone() };
        let flash = detect(&frames(&[(end.clone(), &[][..]), (past, &[][..]), (end, &[][..])])).expect("overshoot and back");
        assert_eq!(flash.kind, "jump_back");
    }

    #[test]
    fn the_readers_own_moves_and_slow_returns_are_not_flashes() {
        let end = at_end(78, 8421.0);
        let up = Shot { offset: -3887.0, ..end.clone() };
        assert_eq!(detect(&frames(&[(end.clone(), &[][..]), (up.clone(), &["reader"][..]), (end.clone(), &[][..])])), None);
        assert_eq!(detect(&frames(&[(end.clone(), &[][..]), (up.clone(), &["key:Home"][..]), (end.clone(), &["jump-latest"][..])])), None);
        // Another chat and back again, each at its end, is not.
        let other = Shot { top: "other-9".into(), top_index: 9, offset: -9000.0, content: 9480.0, ..end.clone() };
        assert_eq!(detect(&frames(&[(end.clone(), &[][..]), (other, &["reset:chat"][..]), (end.clone(), &["reset:chat"][..])])), None);
        // Another chat opened at its middle, then pinned to its end, is one.
        assert!(detect(&frames(&[(end.clone(), &[][..]), (up.clone(), &["reset:chat", "rows -0 +78 ~0"][..]), (end.clone(), &["jump-latest"][..])])).is_some());
        let slow = [(end.clone(), &[][..]), (up.clone(), &[][..]), (up.clone(), &[][..]), (up.clone(), &[][..]), (up, &[][..]), (end.clone(), &[][..])];
        assert_eq!(detect(&frames(&slow)), None, "four frames away is a move, not a flash");
        // A re-estimate moves the offset a long way, the place not at all.
        let estimate = Shot { offset: 480.0 - 20_000.0, content: 20_000.0, ..end.clone() };
        assert_eq!(detect(&frames(&[(end.clone(), &[][..]), (estimate, &["estimate"][..]), (end, &["estimate"][..])])), None);
    }

    #[test]
    fn another_row_across_the_top_and_back_is_a_flash() {
        let end = at_end(78, 8421.0);
        let other = Shot { top: "row-60".into(), top_index: 60, offset: end.offset + 100.0, ..end.clone() };
        let flash = detect(&frames(&[(end.clone(), &[][..]), (other, &[][..]), (end, &[][..])])).expect("top row flash");
        assert_eq!(flash.kind, "top_flip");
    }

    #[test]
    fn a_pane_records_frames_only_when_its_picture_changes_and_tags_reestimates() {
        let mut cam = Dashcam::default();
        let start = Instant::now();
        let end = at_end(78, 8421.0);
        cam.shot("pane-1", end.clone());
        assert!(cam.drawn(Duration::ZERO, start).is_empty());
        assert!(cam.drawn(Duration::from_millis(16), start).is_empty());
        assert_eq!(cam.frames("pane-1").len(), 1, "an unchanged picture is not another frame");
        cam.shot("pane-1", Shot { content: 9000.0, offset: 480.0 - 9000.0, ..end });
        cam.drawn(Duration::from_millis(32), start);
        assert_eq!(cam.frames("pane-1")[1].events, ["estimate"]);
        cam.drawn(Duration::from_secs(5), start);
        cam.event("pane-1", "live");
        cam.drawn(Duration::from_secs(5), start);
        assert_eq!(cam.frames("pane-1").len(), 1, "frames older than three seconds are let go");
    }

    #[test]
    fn a_pane_records_one_flash_per_ten_seconds() {
        let mut cam = Dashcam::default();
        let start = Instant::now();
        let end = at_end(78, 8421.0);
        let up = Shot { offset: -3887.0, ..end.clone() };
        let mut t = 0;
        let mut flash = |cam: &mut Dashcam, now: Instant| {
            let mut found = Vec::new();
            // Away and back, then still at the end (or the way back up
            // from the end would look like a flash too).
            for shot in [&end, &up, &end, &end, &end, &end, &end] {
                cam.shot("pane-1", shot.clone());
                cam.event("pane-1", "live");
                t += 16;
                found.extend(cam.drawn(Duration::from_millis(t), now));
            }
            found
        };
        assert_eq!(flash(&mut cam, start).len(), 1);
        assert!(flash(&mut cam, start + Duration::from_secs(2)).is_empty());
        let next = flash(&mut cam, start + FLASH_EVERY);
        assert_eq!(next.len(), 1);
        assert_eq!(next[0].2, 1, "the one not recorded is counted");
    }

    #[test]
    fn the_scroll_flash_event_has_the_shared_shape_and_fits_four_kb() {
        let end = at_end(78, 8421.0);
        let up = Shot { offset: -3887.0, ..end.clone() };
        // 180 frames before the flash, each another top row (so each is kept).
        let mut shots: Vec<(Shot, &[&str])> = (0..180)
            .map(|i| (Shot { top: format!("a-long-message-id-{i:04}-0123456789"), ..end.clone() }, &["live", "height", "rows -1 +2 ~1"][..]))
            .collect();
        shots.push((end.clone(), &["reset:chat"][..]));
        shots.push((up, &["rows -3 +1 ~0"][..]));
        shots.push((end.clone(), &["follow"][..]));
        shots.push((end.clone(), &["live"][..]));
        let frames = frames(&shots);
        let flash = detect(&frames[..frames.len() - 1]).expect("flash");
        let detail = flash_detail("rachel", "pane-3", &flash, &frames);
        assert!(detail.to_string().len() <= 3900, "{}", detail.to_string().len());
        let mut keys: Vec<&String> = detail.as_object().unwrap().keys().collect();
        keys.sort();
        assert_eq!(keys, ["chat", "events", "frames", "rule", "screen", "window"]);
        assert_eq!((detail["chat"].as_str(), detail["window"].as_str(), detail["screen"].as_i64(), detail["rule"].as_str()), (Some("rachel"), Some("pane-3"), Some(480), Some("jump_back")));
        let shown = detail["frames"].as_array().unwrap();
        assert!(shown.len() <= 60);
        for frame in shown {
            let mut fields: Vec<&String> = frame.as_object().unwrap().keys().collect();
            fields.sort();
            assert_eq!(fields, ["g", "h", "t", "top", "y"]);
        }
        // The flash: before it, away and back (the last frame did not move).
        let tail: Vec<(i64, i64)> = shown[shown.len() - 3..].iter().map(|f| (f["t"].as_i64().unwrap(), f["y"].as_i64().unwrap())).collect();
        assert_eq!(tail, [(-16, -7941), (0, -3887), (16, -7941)]);
        let events = detail["events"].as_array().unwrap();
        assert!(events.len() <= 30);
        for event in events {
            assert!(["reload", "insert", "remove", "height", "live"].contains(&event["kind"].as_str().unwrap()), "{event}");
            let mut fields: Vec<&String> = event.as_object().unwrap().keys().collect();
            fields.sort();
            assert_eq!(fields, ["kind", "note", "t"]);
        }
        let last: Vec<(&str, &str)> = events[events.len() - 4..].iter().map(|e| (e["kind"].as_str().unwrap(), e["note"].as_str().unwrap())).collect();
        assert_eq!(last, [("reload", "chat"), ("remove", "3 rows"), ("insert", "1 rows"), ("live", "tick")]);
        let lines = flash_lines("pane-3", &flash, &frames, 0, "t");
        assert_eq!(lines.len(), frames.len() + 1);
    }

    /// A pinned chat whose last row is `h` px taller than at first.
    fn settled(h: f32) -> Shot {
        Shot { top_y: -20.0 - h, top_h: 120.0, bottom: "row-77".into(), bottom_y: 380.0 - h, bottom_h: 100.0 + h, ..at_end(78, 8421.0 + h) }
    }

    #[test]
    fn a_shake_in_one_pane_is_reported_once_and_another_panes_waits_its_minute() {
        let mut cam = Dashcam::default();
        let start = Instant::now();
        let mut t = 0;
        let mut shake = |cam: &mut Dashcam, pane: &str, now: Instant| {
            for h in [0.0, 30.0, 0.0, 30.0, 0.0, 30.0, 0.0] {
                cam.shot(pane, settled(h));
                cam.event(pane, "live");
                t += 40;
                cam.drawn(Duration::from_millis(t), now);
            }
            t += 1000;
        };
        shake(&mut cam, "pane-1", start);
        let rules: Vec<&str> = cam.unasked.iter().map(|u| u.1.rule).collect();
        assert_eq!(rules, ["shift", "layout_shift", "shake"], "each rule once");
        assert_eq!(cam.moved["shake"], 1);
        assert_eq!(cam.moved["shift"], 3);
        cam.unasked.clear();
        shake(&mut cam, "pane-2", start + Duration::from_secs(30));
        assert!(cam.unasked.is_empty(), "one report per rule a minute across windows: {:?}", cam.unasked);
        assert_eq!(cam.moved["shake"], 2, "found all the same");
        shake(&mut cam, "pane-2", start + Duration::from_secs(61));
        let shake = cam.unasked.iter().find(|u| u.1.rule == "shake").expect("a minute later, reported");
        assert_eq!((shake.0.as_str(), shake.2), ("pane-2", 1));
        // A settled, following chat: rows streaming in at the end only.
        let mut quiet = Dashcam::default();
        for (i, h) in [0.0, 10.0, 25.0, 25.0, 60.0, 90.0, 90.0].iter().enumerate() {
            quiet.shot("pane-1", settled(*h));
            quiet.event("pane-1", "live");
            quiet.drawn(Duration::from_millis(16 * i as u64), start);
        }
        assert!(quiet.moved.is_empty() && quiet.unasked.is_empty(), "{:?}", quiet.moved);
    }

    #[test]
    fn the_unasked_event_has_the_shared_shape_ids_and_numbers_and_fits_four_kb() {
        let shots: Vec<(Shot, &[&str])> = (0..400)
            .map(|i| (Shot { top: format!("a-long-message-id-{i:04}-0123456789"), bottom: format!("another-long-id-{i:04}-0123456789"), ..settled((i % 2) as f32 * 30.0) }, &["live", "rows -1 +2 ~1"][..]))
            .collect();
        let frames = frames(&shots);
        let found = crate::unasked::Found { rule: "shake", at: frames[200].at, step: 0.0, reversals: 2, max_step: 30.0, score: 0.0, scope: "" };
        let tally = crate::unasked::Tally { reversals: 7, max_step: 30.0 };
        let detail = unasked_detail("rachel", "pane-3", &found, Some(&tally), 0.4321, &frames, 2);
        assert!(detail.to_string().len() <= 3900, "{}", detail.to_string().len());
        let mut keys: Vec<&String> = detail.as_object().unwrap().keys().collect();
        keys.sort();
        assert_eq!(keys, ["build", "chat", "events", "frames", "held", "max_step", "reversals", "rule", "score", "screen", "window"]);
        assert_eq!((detail["rule"].as_str(), detail["reversals"].as_u64(), detail["max_step"].as_f64(), detail["score"].as_f64()), (Some("shake"), Some(7), Some(30.0), Some(0.4321)));
        let shown = detail["frames"].as_array().unwrap();
        assert!(!shown.is_empty() && shown.len() <= 40);
        assert!(shown.iter().any(|f| f["t"] == 0), "the frame it was found at is kept");
        let mut fields: Vec<&String> = shown[0].as_object().unwrap().keys().collect();
        fields.sort();
        assert_eq!(fields, ["bot", "by", "f", "g", "h", "t", "th", "top", "ty", "y"]);
        let layout = crate::unasked::Found { rule: "layout_shift", score: 0.031, scope: "minute", ..found };
        let detail = unasked_detail("rachel", "pane-3", &layout, None, 0.5, &frames[195..205], 0);
        assert_eq!((detail["score"].as_f64(), detail["scope"].as_str()), (Some(0.031), Some("minute")));
        assert!(detail.get("reversals").is_none());
    }
