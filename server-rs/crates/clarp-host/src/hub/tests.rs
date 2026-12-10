#![allow(clippy::unwrap_used, clippy::expect_used)]

use super::*;

fn roster(kind: &str) -> Value {
    json!({ "type": "agent-roster", "kind": kind })
}

#[tokio::test]
async fn startup_numbers_are_kept_off_the_wire_until_the_reservation_is_written() {
    let place =
        std::env::temp_dir().join(format!("clarp-deferred-events-{}", crate::ids::hex(8)));
    std::fs::create_dir(&place).unwrap();
    let file = place.join("event-numbers");
    let floor = (1_700_000_000_u64 << 20) + 16;
    std::fs::write(&file, format!("{floor}\n")).unwrap();
    let now = 1_700_000_000_000;
    let hub = Arc::new(Hub::new(now).preparing_in_blocks(file.clone(), 8));
    let mut heard = hub.live.subscribe();
    let first = hub.publish(roster("first"), now);
    let second = hub.publish(roster("second"), now + 1);
    assert_eq!((first, second), (floor, floor + 1));
    assert!(hub.event_numbers_pending());
    assert!(matches!(
        heard.try_recv(),
        Err(broadcast::error::TryRecvError::Empty)
    ));
    assert_eq!(
        std::fs::read_to_string(&file).unwrap(),
        format!("{floor}\n")
    );

    hub.reserve_at_start();
    tokio::time::timeout(std::time::Duration::from_secs(5), hub.event_numbers_ready())
        .await
        .unwrap();
    let end: u64 = std::fs::read_to_string(&file)
        .unwrap()
        .trim()
        .parse()
        .unwrap();
    assert!(end > second);
    assert_eq!(heard.try_recv().unwrap().id, first);
    assert_eq!(heard.try_recv().unwrap().id, second);
    assert!(matches!(
        heard.try_recv(),
        Err(broadcast::error::TryRecvError::Empty)
    ));
    let mut resumed = hub.resume(Some(floor - 1));
    assert!(resumed.truncated);
    assert_eq!(
        resumed
            .missed
            .iter()
            .map(|event| event.id)
            .collect::<Vec<_>>(),
        [first, second]
    );
    let next = hub.publish(roster("next"), now + 2);
    assert_eq!(resumed.live.try_recv().unwrap().id, next);
    std::fs::remove_dir_all(place).unwrap();
}

#[test]
fn events_are_numbered_kept_and_heard_without_a_gap() {
    let hub = Hub::new(1_700_000_000_000);
    let first = hub.publish(roster("one"), 1_700_000_000_000);
    let second = hub.publish(roster("two"), 1_700_000_000_001);
    assert_eq!(second, first + 1);

    let (missed, mut live) = hub.subscribe(Some(first));
    assert_eq!(
        missed.iter().map(|e| e.id).collect::<Vec<_>>(),
        vec![second]
    );
    let third = hub.publish(roster("three"), 1_700_000_000_002);
    let heard = live.try_recv().unwrap();
    assert_eq!(heard.id, third);
    assert!(heard.json.contains("\"type\":\"agent-roster\"") && heard.json.contains("three"));
    assert!(heard.json.contains(&format!("\"event_id\":{third}")));

    let (everything, _) = hub.subscribe(None);
    assert_eq!(
        everything.len(),
        3,
        "a client that names no event is given what is kept"
    );
}

#[test]
fn no_run_gives_out_a_number_an_earlier_run_may_have_given_out_however_that_run_ended() {
    let place = std::env::temp_dir().join(format!("hub-reserved-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&place);
    std::fs::create_dir_all(&place).unwrap();
    let file = place.join("event-numbers");
    let now = 1_700_000_000_000;
    let run = |at: i64| Hub::new(at).reserving_in_blocks(file.clone(), 8);

    // Without a reservation two runs in one second of numbers give out the same numbers, and a
    // client resuming from the old run's last is told nothing was missed.
    let old = Hub::new(now);
    let b = old.publish(roster("one"), now);
    let last = old.publish(roster("two"), now + 1);
    let unreserved = Hub::new(now + 500);
    let reused: Vec<u64> = (0..3)
        .map(|n| unreserved.publish(roster("new"), now + 500 + n))
        .collect();
    assert_eq!(reused, vec![b, b + 1, b + 2]);
    assert!(!unreserved.resume(Some(last)).truncated);

    // A runs past two blocks (one reserved ahead while it ran), then crashes: nothing is written
    // at its end. B starts in the same second, gives out numbers, and crashes too. C as well.
    let a = run(now);
    let a_ids: Vec<u64> = (0..20).map(|n| a.publish(roster("a"), now + n)).collect();
    drop(a);
    let b_run = run(now + 300);
    let b_ids: Vec<u64> = (0..5)
        .map(|n| b_run.publish(roster("b"), now + 300 + n))
        .collect();
    assert!(
        b_ids[0] > *a_ids.last().unwrap(),
        "{b_ids:?} after {a_ids:?}"
    );
    drop(b_run);
    let c = run(now + 600);
    let c_first = c.publish(roster("c"), now + 600);
    assert!(
        c_first > *b_ids.last().unwrap(),
        "{c_first} after {b_ids:?}"
    );
    // A client resuming from B's last number is told it missed something, and given C's.
    let resumed = c.resume(Some(*b_ids.last().unwrap()));
    assert!(resumed.truncated);
    assert_eq!(resumed.missed.len(), 1);

    // Every number given out was below the reservation on disk when it was given out.
    let on_disk: u64 = std::fs::read_to_string(&file)
        .unwrap()
        .trim()
        .parse()
        .unwrap();
    assert!(on_disk > c_first);
    // A reservation file that is there and cannot be read is kept as it is: never written over
    // with a lower end, the run lapsed from its start, its numbers unreserved.
    for (name, kept) in [("malformed", "18829279\nnot a number\n"), ("cut", "18829")] {
        let path = place.join(name);
        std::fs::write(&path, kept).unwrap();
        let unknown = Hub::new(now).reserving_in_blocks(path.clone(), 8);
        for n in 0..20 {
            unknown.publish(roster("unknown"), now + n);
        }
        std::thread::sleep(std::time::Duration::from_millis(100));
        assert_eq!(std::fs::read_to_string(&path).unwrap(), kept, "{name}");
        let reserved = unknown.reserved.as_ref().unwrap();
        assert!(
            reserved.lapsed.load(std::sync::atomic::Ordering::Acquire),
            "{name}"
        );
        assert_eq!(
            reserved.attempts.load(std::sync::atomic::Ordering::Relaxed),
            0,
            "{name}"
        );
    }
    let folder = place.join("a-folder");
    std::fs::create_dir_all(&folder).unwrap();
    let unreadable = Hub::new(now).reserving_in_blocks(folder.clone(), 8);
    unreadable.publish(roster("unknown"), now);
    assert!(folder.is_dir());
    assert!(
        unreadable
            .reserved
            .as_ref()
            .unwrap()
            .unknown
            .load(std::sync::atomic::Ordering::Acquire)
    );
    // A reservation that cannot be written lapses: the hub goes on giving out numbers, and no
    // publish touches the disk; it is tried again in the background, at most every 30 s.
    let unwritable = Hub::new(now).reserving_in_blocks(place.join("no/such/folder/file"), 8);
    let given: Vec<u64> = (0..100)
        .map(|n| unwritable.publish(roster("still"), now + n))
        .collect();
    assert!(given.windows(2).all(|pair| pair[1] == pair[0] + 1));
    std::thread::sleep(std::time::Duration::from_millis(200));
    let reserved = unwritable.reserved.as_ref().unwrap();
    let tried = reserved.attempts.load(std::sync::atomic::Ordering::Relaxed);
    assert!(
        tried <= 2,
        "the disk was tried {tried} times for 100 events"
    );
    assert!(reserved.lapsed.load(std::sync::atomic::Ordering::Acquire));
    std::fs::remove_dir_all(&place).unwrap();
}

#[test]
fn what_a_turn_shows_goes_whole_to_those_who_follow_it_and_in_short_to_the_rest() {
    let hub = Hub::new(1_700_000_000_000);
    assert_eq!(hub.epoch(), "018bcfe56800");
    let event = |ops: Value| json!({"type": "live", "agent_id": "a1", "session": "claire", "lseq": 4, "server_now_ms": 1, "ops": ops});
    // Nobody watches: nothing is made.
    hub.show(event(json!([{"op": "status"}])), 5, None);
    let mut watching = hub.watch();
    hub.show(
        event(json!([{"op": "upsert", "id": "cl:1"}, {"op": "status", "activity": {}}, {"op": "turn"}])),
        7,
        None,
    );
    hub.show(event(json!([{"op": "append", "id": "cl:1"}])), 8, None);
    let first = watching.try_recv().unwrap();
    let wanted = |names: &[&str]| names.iter().map(|name| (*name).to_string()).collect();
    let whole: Value =
        serde_json::from_str(first.for_one(&wanted(&["claire"])).unwrap()).unwrap();
    assert_eq!(whole["ops"].as_array().unwrap().len(), 3);
    assert_eq!(
        whole["server_now_ms"], 7,
        "the clock is read when it is sent"
    );
    assert_eq!(
        first.for_one(&wanted(&["a1"])),
        first.for_one(&wanted(&["*"]))
    );
    let short: Value =
        serde_json::from_str(first.for_one(&wanted(&["mike"])).unwrap()).unwrap();
    let ops: Vec<&str> = short["ops"]
        .as_array()
        .unwrap()
        .iter()
        .map(|op| op["op"].as_str().unwrap())
        .collect();
    assert_eq!(ops, ["status", "turn"]);
    assert_eq!(short["lseq"], 4, "under the same number");
    // A stream that shows previews: whole where it shows the chat whole, else its turn ops.
    assert_eq!(first.for_previews(true), Some(first.whole.as_str()));
    let turns: Value = serde_json::from_str(first.for_previews(false).unwrap()).unwrap();
    assert_eq!(turns["ops"], json!([{"op": "turn"}]));
    assert_eq!(turns["lseq"], 4);
    assert_eq!(
        first.for_one(&wanted(&[])),
        first.for_one(&wanted(&["mike"]))
    );
    // An event with nothing for a list of agents is for those who follow the agent alone.
    let second = watching.try_recv().unwrap();
    assert!(second.for_one(&wanted(&["claire"])).is_some());
    assert_eq!(second.for_one(&wanted(&["mike"])), None);
    assert_eq!(second.for_previews(false), None);
    assert!(watching.try_recv().is_err());
}

#[test]
fn a_resume_says_whether_the_kept_events_reach_back_to_it() {
    let hub = Hub::new(1_700_000_000_000);
    let first = hub.publish(roster("one"), 1_700_000_000_000);
    let second = hub.publish(roster("two"), 1_700_000_000_001);
    let whole = hub.resume(Some(first));
    assert_eq!(
        whole.missed.iter().map(|e| e.id).collect::<Vec<_>>(),
        vec![second]
    );
    assert!(!whole.truncated);
    assert_eq!(whole.head, second);
    assert!(!hub.resume(Some(second)).truncated, "nothing missed");
    assert!(hub.resume(Some(second)).missed.is_empty());
    // No cursor: nothing is missed, and the connection stands at the newest.
    let fresh = hub.resume(None);
    assert!(fresh.missed.is_empty() && !fresh.truncated);
    assert_eq!(fresh.head, second);
    // A number of an earlier run, or one this run never gave.
    assert!(hub.resume(Some(first - 1)).truncated);
    assert!(hub.resume(Some(second + 1)).truncated);
    // Forgotten: the run went on past what it keeps.
    hub.publish(roster("much later"), 1_700_000_000_000 + KEEP_MS + 5);
    let cut = hub.resume(Some(first));
    assert_eq!((cut.missed.len(), cut.truncated), (1, true));
    // What is heard after a resume follows what it was given, with no gap.
    let mut taken = hub.resume(Some(cut.head));
    let next = hub.publish(roster("after"), 1_700_000_000_000 + KEEP_MS + 6);
    assert_eq!(taken.live.try_recv().unwrap().id, next);
}

#[test]
fn old_events_are_forgotten_and_a_later_hub_starts_above_an_earlier_one() {
    let hub = Hub::new(1_700_000_000_000);
    let old = hub.publish(roster("old"), 1_700_000_000_000);
    let new = hub.publish(roster("new"), 1_700_000_000_000 + KEEP_MS + 1);
    let (kept, _) = hub.subscribe(None);
    assert_eq!(kept.iter().map(|e| e.id).collect::<Vec<_>>(), vec![new]);
    assert!(new > old);

    let later = Hub::new(1_700_000_001_000);
    assert!(
        later.publish(roster("after a restart"), 1_700_000_001_000) > new,
        "a hub started a second later numbers above the one before it"
    );
}

#[test]
fn sse_frame_formatting_handles_single_and_multiline_payloads() {
    assert_eq!(
        &format_sse_frame("{\"ok\":true}", "")[..],
        b"data: {\"ok\":true}\n\n"
    );
    assert_eq!(
        &format_sse_frame("{\"ok\":true}", "42")[..],
        b"data: {\"ok\":true}\nid: 42\n\n"
    );
    assert_eq!(
        &format_sse_frame("a\nb\r\nc", "7")[..],
        b"data: a\ndata: b\ndata: c\nid: 7\n\n"
    );
}

#[test]
fn event_module_classifies_optional_modules_and_preserves_core_events() {
    // Optional modules are tagged cleanly.
    assert_eq!(
        event_module(&json!({"type": "agent-ring", "ring_id": "r1"})),
        Some(Module::Calls)
    );
    assert_eq!(
        event_module(&json!({"type": "group-call", "call_id": "c1"})),
        Some(Module::Calls)
    );
    assert_eq!(
        event_module(&json!({"type": "audio", "name": "clip.mp3"})),
        Some(Module::Voice)
    );
    assert_eq!(
        event_module(&json!({"type": "tts-error", "session": "s1"})),
        Some(Module::Voice)
    );
    assert_eq!(
        event_module(
            &json!({"type": "agent-roster", "kind": "voice-changed", "session": "s1"})
        ),
        Some(Module::Voice)
    );
    assert_eq!(
        event_module(&json!({"type": "agent-roster", "kind": "voice-profile"})),
        Some(Module::Voice)
    );
    assert_eq!(
        event_module(&json!({"type": "agent-roster", "kind": "janitor-changed"})),
        Some(Module::Janitors)
    );
    assert_eq!(
        event_module(&json!({"type": "agent-roster", "kind": "janitor-attention"})),
        Some(Module::Janitors)
    );
    assert_eq!(
        event_module(&json!({"type": "team-updated", "team_id": "t1"})),
        Some(Module::Teams)
    );
    assert_eq!(
        event_module(&json!({"type": "story-published", "id": "st1"})),
        Some(Module::Stories)
    );
    assert_eq!(
        event_module(&json!({"type": "artifact-updated", "artifact_type": "story"})),
        Some(Module::Stories)
    );
    assert_eq!(
        event_module(&json!({"type": "dashboard-updated", "id": "d1"})),
        Some(Module::Dashboards)
    );
    assert_eq!(
        event_module(&json!({"type": "intention-updated", "id": "i1"})),
        Some(Module::Intentions)
    );
    assert_eq!(
        event_module(&json!({"type": "goal-updated", "plan_id": "p1"})),
        Some(Module::Goals)
    );
    assert_eq!(
        event_module(&json!({"type": "task-plan-updated", "plan_id": "p1"})),
        Some(Module::Goals)
    );
    assert_eq!(
        event_module(&json!({"type": "oracle_v2.session", "state": "open"})),
        Some(Module::Oracle)
    );
    assert_eq!(
        event_module(&json!({"type": "orchestrator-decision", "session": "s1"})),
        Some(Module::Oracle)
    );
    // Every kind a feature declares, on every path it may come by.
    for (event, module) in [
        (json!({"type": "teams-changed"}), Module::Teams),
        (json!({"type": "team_message"}), Module::Teams),
        (
            json!({"type": "agent-roster", "kind": "team-joined"}),
            Module::Teams,
        ),
        (
            json!({"type": "agent-roster", "kind": "story-seen"}),
            Module::Stories,
        ),
        (
            json!({"type": "artifact-updated", "kind": "story"}),
            Module::Stories,
        ),
        (json!({"type": "dashboards-changed"}), Module::Dashboards),
        (
            json!({"type": "agent-roster", "kind": "dashboard-x"}),
            Module::Dashboards,
        ),
        (
            json!({"type": "artifact-updated", "artifact_type": "dashboard"}),
            Module::Dashboards,
        ),
        (json!({"type": "intention_captured"}), Module::Intentions),
        (
            json!({"type": "agent-roster", "kind": "intentions-x"}),
            Module::Intentions,
        ),
        (json!({"type": "janitors-changed"}), Module::Janitors),
        (json!({"type": "janitor_run"}), Module::Janitors),
        (json!({"type": "goal_due"}), Module::Goals),
        (json!({"type": "oracle-handoff"}), Module::Oracle),
        (
            json!({"type": "artifact-updated", "artifact_type": "podcast"}),
            Module::Podcasts,
        ),
        (json!({"type": "meeting-started"}), Module::Meetings),
        (json!({"type": "car_mode_on"}), Module::CarMode),
        (json!({"type": "watch-x"}), Module::Watch),
        (json!({"type": "flic_click"}), Module::Flic),
        (json!({"type": "call_ended"}), Module::Calls),
        (json!({"type": "agent_live.turn"}), Module::Calls),
    ] {
        assert_eq!(event_module(&event), Some(module), "{event}");
    }

    // Core events (agent, message, turn, artifact, decision, update) always stay untagged.
    for core_event in [
        json!({"type": "transcript-updated", "session": "s1"}),
        json!({"type": "agent-state", "session": "s1", "kind": "thinking"}),
        json!({"type": "agent-activity", "session": "s1"}),
        json!({"type": "agent-roster"}),
        json!({"type": "agent-roster", "kind": "agent-created", "session": "s1"}),
        json!({"type": "agent-roster", "kind": "availability", "session": "s1"}),
        json!({"type": "agent-roster", "resync": true, "truncated": false, "skipped": 0}),
        json!({"type": "artifact-updated", "session": "s1", "artifact_id": "a1"}),
        json!({"type": "attention-updated", "attention_count": 2}),
        json!({"type": "queue-updated", "session": "s1"}),
        json!({"type": "server-version", "version": "1.0"}),
        json!({"type": "host-updating"}),
        json!({"type": "user-notification", "session": "s1"}),
    ] {
        assert_eq!(
            event_module(&core_event),
            None,
            "must stay core: {core_event}"
        );
    }
}

#[test]
fn module_filter_combines_host_config_and_query_and_never_excludes_core() {
    let full = ModulesConfig::full();
    let default_filter = ModuleFilter::from_host_and_query(&full, None);
    assert!(default_filter.is_pass_through());
    for module in Module::ALL {
        assert!(default_filter.allows(Some(module)));
    }
    assert!(default_filter.allows(None));

    // Client query excludes optional modules and ignores unknown/core tokens.
    let query_filter = ModuleFilter::from_host_and_query(
        &full,
        Some("teams, stories, voice, chats, core, settings, unknown_mod"),
    );
    assert!(!query_filter.is_pass_through());
    assert!(!query_filter.allows(Some(Module::Teams)));
    assert!(!query_filter.allows(Some(Module::Stories)));
    assert!(!query_filter.allows(Some(Module::Voice)));
    assert!(query_filter.allows(Some(Module::Calls)));
    assert!(query_filter.allows(Some(Module::Janitors)));
    assert!(query_filter.allows(Some(Module::Chats)));
    assert!(query_filter.allows(Some(Module::Core)));
    assert!(query_filter.allows(Some(Module::Settings)));
    assert!(query_filter.allows(None));

    // Host standard profile disables optional modules automatically even with no query param.
    let standard = ModulesConfig::from_preset(crate::modules::Preset::Standard);
    let host_filter = ModuleFilter::from_host_and_query(&standard, None);
    assert!(!host_filter.allows(Some(Module::Teams)));
    assert!(!host_filter.allows(Some(Module::Janitors)));
    assert!(!host_filter.allows(Some(Module::Voice)));
    assert!(!host_filter.allows(Some(Module::Calls)));
    assert!(!host_filter.allows(Some(Module::Stories)));
    assert!(!host_filter.allows(Some(Module::Dashboards)));
    assert!(!host_filter.allows(Some(Module::Intentions)));
    assert!(host_filter.allows(None));
}

#[test]
fn published_and_shown_share_single_sse_frame_allocation_with_exact_wire_parity() {
    let hub = Hub::new(1_700_000_000_000);
    let (_, mut live) = hub.subscribe(None);
    let mut watched = hub.watch();

    // Publish an object event and verify zero-copy SharedStr + byte-for-byte SSE frame parity.
    let id = hub.publish(
        json!({"type": "agent-ring", "ring_id": "ring-42", "session": "alpha"}),
        1_700_000_000_001,
    );
    let published = live.try_recv().unwrap();
    assert_eq!(published.id, id);
    assert!(published.is_ring);
    assert_eq!(published.ring_id.as_deref(), Some("ring-42"));
    assert!(
        published.json.shares_allocation_with(&published.sse_frame),
        "Published.json must be a zero-copy slice into Published.sse_frame"
    );
    let expected_frame = format_sse_frame(published.json.as_str(), &published.id_str);
    assert_eq!(published.sse_frame, expected_frame);
    let parsed: Value = serde_json::from_str(&published.json).unwrap();
    assert_eq!(parsed["event_id"], id);
    assert_eq!(parsed["ring_id"], "ring-42");

    // Empty object edge case: must NOT emit leading comma before event_id.
    let empty_id = hub.publish(json!({}), 1_700_000_000_002);
    let empty_pub = live.try_recv().unwrap();
    assert_eq!(empty_pub.json.as_str(), format!("{{\"event_id\":{empty_id}}}"));
    assert!(empty_pub.json.shares_allocation_with(&empty_pub.sse_frame));

    // Shown live delta shares single allocation between whole and whole_frame.
    hub.show(
        json!({
            "type": "live",
            "agent_id": "a1",
            "session": "s1",
            "ops": [{"op": "text", "delta": "hello"}]
        }),
        1_700_000_000_003,
        None,
    );
    let shown = watched.try_recv().unwrap();
    assert!(
        shown.whole.shares_allocation_with(&shown.whole_frame),
        "Shown.whole must be a zero-copy slice into Shown.whole_frame"
    );
    assert_eq!(
        shown.whole_frame,
        format_sse_frame(shown.whole.as_str(), "")
    );

    // Farewell is pre-framed once and shared across subscribers.
    hub.close_streams_with(&json!({"type": "host-updating"}));
    let f1 = hub.farewell_frame().unwrap();
    let f2 = hub.farewell_frame().unwrap();
    assert_eq!(f1, Bytes::from_static(b"data: {\"type\":\"host-updating\"}\n\n"));
    assert_eq!(f1.as_ptr(), f2.as_ptr(), "farewell Bytes must be shared without copying");
}

#[test]
fn hot_path_hub_optimizations_preserve_exact_wire_and_cursor_parity() {
    // 1. Stack decimal formatter parity across edge values.
    assert_eq!(format_id_str(0).as_ref(), "");
    for n in [1u64, 9, 10, 42, 1_700_000_000_000, u64::MAX] {
        assert_eq!(format_id_str(n).as_ref(), n.to_string());
    }

    // 2. Hub::show in-place ops.retain preserves whole, summary (status+turn), and turns frames.
    let hub = Hub::new(1_700_000_000_000);
    let mut watched = hub.watch();
    hub.show(
        json!({
            "type": "live",
            "agent_id": "a1",
            "session": "s1",
            "ops": [
                {"op": "text", "delta": "hi"},
                {"op": "status", "phase": "thinking"},
                {"op": "tool", "name": "read"},
                {"op": "turn", "audience": "user"}
            ]
        }),
        1_700_000_000_010,
        None,
    );
    let shown = watched.try_recv().unwrap();
    let whole: Value = serde_json::from_str(shown.whole.as_str()).unwrap();
    assert_eq!(whole["ops"].as_array().unwrap().len(), 4);

    let summary_str = shown.for_one(&HashSet::new()).unwrap();
    let summary: Value = serde_json::from_str(summary_str).unwrap();
    let summary_ops: Vec<&str> = summary["ops"]
        .as_array()
        .unwrap()
        .iter()
        .map(|o| o["op"].as_str().unwrap())
        .collect();
    assert_eq!(summary_ops, vec!["status", "turn"]);

    let turns_str = shown.for_previews(false).unwrap();
    let turns: Value = serde_json::from_str(turns_str).unwrap();
    let turn_ops: Vec<&str> = turns["ops"]
        .as_array()
        .unwrap()
        .iter()
        .map(|o| o["op"].as_str().unwrap())
        .collect();
    assert_eq!(turn_ops, vec!["turn"]);

    // 3. Binary-search subscribe/resume cursor parity.
    let mut ids = Vec::new();
    for i in 0..8 {
        ids.push(hub.publish(json!({"type": "ping", "i": i}), 1_700_000_000_100 + i));
    }
    let (all, _) = hub.subscribe(None);
    assert_eq!(all.len(), 8);
    let (after_mid, _) = hub.subscribe(Some(ids[3]));
    let after_mid_ids: Vec<u64> = after_mid.iter().map(|e| e.id).collect();
    assert_eq!(after_mid_ids, ids[4..]);
    let resumed_mid = hub.resume(Some(ids[3]));
    assert!(!resumed_mid.truncated);
    assert_eq!(
        resumed_mid.missed.iter().map(|e| e.id).collect::<Vec<_>>(),
        ids[4..]
    );
    let resumed_head = hub.resume(Some(ids[7]));
    assert!(!resumed_head.truncated);
    assert!(resumed_head.missed.is_empty());

    // 4. Deduplicated availability_moved & waiting_for_user updates.
    hub.availability_moved("a1");
    hub.availability_moved("a1");
    hub.availability_moved("a2");
    let moved = hub.take_availability_moved();
    assert_eq!(moved.len(), 2);
    assert_eq!(hub.waiting_for_user("a1", 2), 2);
    assert_eq!(hub.waiting_for_user("a1", 3), 3);
    assert_eq!(hub.waiting_for_user("a1", 0), 0);
}
