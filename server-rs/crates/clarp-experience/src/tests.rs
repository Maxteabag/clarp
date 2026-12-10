use std::collections::{BTreeMap, BTreeSet};

use serde_json::json;

use crate::*;

const START: i64 = 1_800_000_000_000;
const MINUTE: i64 = 60_000;

#[test]
fn settings_parsing_and_recipient_routing_cover_families_and_front_desk_dedup() {
    let section = json!({
        "enabled": true,
        "interval_seconds": 10,
        "summary_hour": 8,
        "front_desk": "desk@peer-a",
        "owners": {
            "app_crash_ios": ["ios-owner"],
            "queue": "queue-owner",
            "backend_failures": ["ops-a", "desk@peer-a"]
        },
        "thresholds": {
            "wait_seconds": 45,
            "crash_events": 3
        }
    });
    let settings = ExperienceSettings::from_json_section(Some(&section));
    assert!(settings.enabled);
    assert_eq!(settings.interval.as_secs(), 30); // clamped to >= 30s
    assert_eq!(settings.wait_ms, 45_000);
    assert_eq!(settings.crash_events, 3);
    assert_eq!(
        settings.recipients("scroll_flash_ios"),
        vec!["ios-owner", "desk@peer-a"]
    );
    assert_eq!(
        settings.recipients("stall"),
        vec!["queue-owner", "desk@peer-a"]
    );
    assert_eq!(
        settings.recipients("backend_failures"),
        vec!["ops-a", "desk@peer-a"]
    );
}

#[test]
fn duration_and_recipient_address_parsers_handle_valid_and_invalid_inputs() {
    assert_eq!(parse_duration_ms("30s"), Some(30_000));
    assert_eq!(parse_duration_ms("5m"), Some(300_000));
    assert_eq!(parse_duration_ms("2h"), Some(7_200_000));
    assert_eq!(parse_duration_ms("1d"), Some(86_400_000));
    assert_eq!(parse_duration_ms("42"), Some(42_000));
    assert_eq!(parse_duration_ms("-5m"), None);
    assert_eq!(parse_duration_ms("bad"), None);

    assert_eq!(
        parse_recipient_address("helper-01@workstation"),
        ("helper-01", Some("workstation"))
    );
    assert_eq!(parse_recipient_address("nori"), ("nori", None));
    assert_eq!(parse_recipient_address("@workstation"), ("@workstation", None));
    assert_eq!(stalled_after_ms_from_minutes(None), 600_000);
    assert_eq!(stalled_after_ms_from_minutes(Some(0)), 600_000);
    assert_eq!(stalled_after_ms_from_minutes(Some(15)), 900_000);
}

#[test]
fn crash_count_and_scroll_flash_classifiers_enforce_release_build_rules() {
    assert_eq!(
        crash_event_count("metrickit_report", Some(r#"{"crashes": 4}"#)),
        4
    );
    assert_eq!(crash_event_count("ios.app_crash", None), 1);
    assert_eq!(crash_event_count("sync.error", None), 0);

    assert!(is_counted_scroll_flash("ios", "1234"));
    assert!(!is_counted_scroll_flash("ios", "1"));
    assert!(!is_counted_scroll_flash("android", "1152-debug"));
    assert!(is_counted_scroll_flash("desktop", "0.1.0"));
}

#[test]
fn release_step_classifier_and_hold_evaluator_distinguish_checks_from_builds() {
    let args = |xs: &[&str]| xs.iter().map(|s| (*s).to_owned()).collect::<Vec<_>>();
    assert_eq!(
        classify_release_step(&args(&["cargo", "test", "--workspace"])),
        Some(ReleaseStep::Check("cargo test"))
    );
    assert_eq!(
        classify_release_step(&args(&["bash", "python3", "-m", "pytest"])),
        Some(ReleaseStep::Check("python -m pytest"))
    );
    assert_eq!(
        classify_release_step(&args(&["xcodebuild", "archive"])),
        Some(ReleaseStep::Other)
    );
    assert_eq!(
        classify_release_step(&args(&["xcodebuild", "test-without-building"])),
        Some(ReleaseStep::Check("xcodebuild test"))
    );

    let settings = ExperienceSettings::default();
    let now = START;
    let started = now - 15 * MINUTE;
    let mut seen = Seen::default();
    evaluate_release_hold(
        &mut seen,
        &settings,
        "job-1",
        true,
        "test",
        started,
        &[(ReleaseStep::Check("cargo test"), 12 * MINUTE)],
        now,
        |_| "10:00".into(),
    );
    assert!(seen.found.contains_key(&("release".into(), "job-1".into())));

    // Presence of a non-check build step suppresses release-hold finding.
    let mut seen_build = Seen::default();
    evaluate_release_hold(
        &mut seen_build,
        &settings,
        "job-1",
        true,
        "test",
        started,
        &[
            (ReleaseStep::Check("cargo test"), 12 * MINUTE),
            (ReleaseStep::Other, MINUTE),
        ],
        now,
        |_| "10:00".into(),
    );
    assert!(seen_build.found.is_empty());
}

#[test]
fn backend_failure_folding_and_window_rules_handle_silent_and_hysteresis() {
    let mut kept = Vec::new();
    let mk = |turn, at, how| Ended {
        agent_id: format!("agent-{turn}"),
        session: format!("kai-{turn}"),
        backend: "deepseek".into(),
        turn,
        at,
        how,
    };
    fold_ended_turns(&mut kept, vec![mk(1, START, How::Empty)], START);
    fold_ended_turns(
        &mut kept,
        vec![mk(1, START, How::Empty), mk(2, START + MINUTE, How::Answered)],
        START + MINUTE,
    );
    assert_eq!(kept.len(), 2);

    // 1 bad out of 2 is not enough to open, but keeps an already-open finding open.
    let mut seen_closed = Seen::default();
    evaluate_backend_findings(
        &mut seen_closed,
        &kept,
        &BTreeSet::new(),
        "host-a",
        START + 2 * MINUTE,
        |_| "08:00".into(),
    );
    assert!(seen_closed.found.is_empty());

    let mut seen_open = Seen::default();
    let open = BTreeSet::from(["deepseek".to_owned()]);
    evaluate_backend_findings(
        &mut seen_open,
        &kept,
        &open,
        "host-a",
        START + 2 * MINUTE,
        |_| "08:00".into(),
    );
    assert!(
        seen_open
            .found
            .contains_key(&(BACKEND_FAILURES_KIND.into(), "deepseek".into()))
    );
}

#[test]
fn findings_book_reconcile_opens_dedups_retold_clears_and_formats_daily_summary() {
    let settings = ExperienceSettings::from_json_section(Some(&json!({
        "enabled": true,
        "front_desk": "desk@host-a",
        "owners": { "backend_failures": ["ops"] }
    })));
    let mut book = Book::default();

    let mut pass1 = Seen::default();
    pass1.add(BACKEND_FAILURES_KIND, "deepseek", "first failure".into());
    book.reconcile_with(
        pass1,
        &settings,
        START,
        None,
        |_| {},
        |_| "2026-12-10 08:00 +00:00".into(),
    );
    assert_eq!(book.rows.len(), 1);
    assert_eq!(book.owed.len(), 2);
    assert!(book.owed[0].message_id().starts_with("experience-watch-open-1-"));
    for owed in std::mem::take(&mut book.owed) {
        book.told(owed);
    }

    // Detail change within 1 hour does not emit Update yet.
    let mut pass2 = Seen::default();
    pass2.add(BACKEND_FAILURES_KIND, "deepseek", "second failure".into());
    book.reconcile_with(
        pass2,
        &settings,
        START + 20 * MINUTE,
        None,
        |_| {},
        |_| "2026-12-10 08:20 +00:00".into(),
    );
    assert!(book.owed.is_empty());

    // After 1 hour, untold update fires.
    let mut pass3 = Seen::default();
    pass3.add(BACKEND_FAILURES_KIND, "deepseek", "second failure".into());
    book.reconcile_with(
        pass3,
        &settings,
        START + 61 * MINUTE,
        Some("2026-12-10".into()),
        |_| {},
        |_| "2026-12-10 09:01 +00:00".into(),
    );
    assert!(book.owed.iter().any(|o| matches!(o.notice, Notice::Update(1, _))));
    assert!(book.owed.iter().any(|o| matches!(o.notice, Notice::Summary(ref d) if d == "2026-12-10")));

    // Clearing removes finding and emits Clear notices.
    book.owed.clear();
    book.reconcile_with(
        Seen::default(),
        &settings,
        START + 90 * MINUTE,
        None,
        |_| {},
        |_| "2026-12-10 09:30 +00:00".into(),
    );
    assert!(book.rows[0].cleared_at.is_some());
    assert!(book.owed.iter().any(|o| matches!(o.notice, Notice::Clear(1))));

    let report = format_text_report(&book.rows, &settings, |_| "09:30".into());
    assert!(report.contains("experience watch: on"));
    assert!(report.contains("backend_failures"));
}

#[test]
fn agent_checks_cards_crashes_flashes_and_skills_emit_expected_findings() {
    let settings = ExperienceSettings::from_json_section(Some(&json!({
        "thresholds": {
            "wait_seconds": 10,
            "wait_count": 1,
            "queue_stuck_seconds": 20,
            "failed_sends": 1,
            "card_age_hours": 1,
            "crash_events": 2
        }
    })));
    let now = START;
    let mut seen = Seen::default();
    evaluate_agent_checks(
        &mut seen,
        &settings,
        "agent-1",
        now,
        &AgentCheckInput {
            queue: vec![QueueWaitRow {
                accepted_at_ms: now - 30_000,
                is_queued: true,
                is_claimed: false,
                is_started: false,
                is_user_wait: true,
            }],
            parked: None,
            paused: false,
            reads: vec![ReadWaitRow {
                waited_ms: 15_000,
                steered: true,
            }],
            failed: 1,
        },
        2,
    );
    assert!(seen.found.contains_key(&("queue".into(), "agent-1".into())));
    assert!(seen.found.contains_key(&("wait".into(), "agent-1".into())));
    assert!(seen.found.contains_key(&("sends".into(), "agent-1".into())));

    evaluate_open_cards(
        &mut seen,
        &settings,
        &[PendingCardInput {
            created_at: now - 2 * HOUR_MS,
            deleted: false,
            archived: false,
            pending: true,
            expires_at: None,
            agent_label: "Kai (kai)".into(),
        }],
        now,
    );
    assert!(seen.found.contains_key(&("cards".into(), "open".into())));

    evaluate_app_crashes(
        &mut seen,
        &settings,
        vec![CrashSignal {
            device: "dev-1".into(),
            client: "ios".into(),
            event: "metrickit_report".into(),
            build: "1200".into(),
            contract: Some(240),
            report: Some(r#"{"crashes": 2}"#.into()),
        }],
        &BTreeMap::new(),
    );
    assert!(seen.found.contains_key(&("app_crash_ios".into(), "dev-1".into())));

    let mut flashes = BTreeMap::new();
    flashes.insert(
        ("dev-1".into(), "ios".into()),
        ScrollFlashSummary {
            count: 2,
            first_at: now - 5 * MINUTE,
            newest_at: now - MINUTE,
            rule: "jump".into(),
            causes: vec!["resize".into()],
        },
    );
    evaluate_scroll_flashes(&mut seen, &flashes, |_| "08:00".into());
    assert!(seen.found.contains_key(&("scroll_flash_ios".into(), "dev-1".into())));

    evaluate_unhealthy_skills(
        &mut seen,
        &[json!({"id": "my-skill", "enabled": true, "links": {"claude": "broken", "codex": "healthy"}})],
    );
    assert!(seen.found.contains_key(&("skills".into(), "claude".into())));
    assert!(!seen.found.contains_key(&("skills".into(), "codex".into())));
}

#[test]
fn short_reason_truncates_multiline_and_long_strings_cleanly() {
    assert_eq!(short_reason("\n  first line \nsecond line", "err"), "first line");
    assert_eq!(short_reason("   ", "runner_exit"), "runner_exit");
    assert_eq!(short_reason("", ""), "unknown");
    let long = "x".repeat(200);
    let cut = short_reason(&long, "err");
    assert_eq!(cut.chars().count(), REASON_CHARS);
    assert!(cut.ends_with('…'));
}
