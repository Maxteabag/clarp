use std::time::{Duration, SystemTime, UNIX_EPOCH};

use crate::*;

fn at_secs(secs: u64) -> SystemTime {
    UNIX_EPOCH + Duration::from_secs(secs)
}

#[test]
fn heard_filename_classifiers_match_only_expected_patterns() {
    assert!(is_heard_temp(".recording.tmp"));
    assert!(!is_heard_temp("recording.tmp"));
    assert!(!is_heard_temp(".recording.clip"));

    assert!(is_heard_clip("clip-1.clip"));
    assert!(is_heard_clip("nested.clip"));
    assert!(!is_heard_clip("clip-1.wav"));
    assert!(!is_heard_clip("clip"));
}

#[test]
fn sub_agent_suffix_splitting_requires_non_empty_base() {
    assert_eq!(
        split_sub_agent_file("helper-1.prompt.md"),
        Some(("helper-1", ".prompt.md"))
    );
    assert_eq!(
        split_sub_agent_file("helper-1.exit"),
        Some(("helper-1", ".exit"))
    );
    assert_eq!(split_sub_agent_file(".exit"), None);
    assert_eq!(split_sub_agent_file("notes.txt"), None);
}

#[test]
fn upload_staging_temp_matcher_spares_user_files_and_records() {
    assert!(is_upload_staging_temp(".photo.png.0123456789ab"));
    assert!(!is_upload_staging_temp(".photo.png.0123456789AB"));
    assert!(!is_upload_staging_temp(".photo.png.0123456789a"));
    assert!(!is_upload_staging_temp("photo.png.0123456789ab"));
    assert!(!is_upload_staging_temp("..0123456789ab"));
    assert!(!is_upload_staging_temp("upload.json"));
}

#[test]
fn plan_heard_prune_enforces_age_byte_cap_oldest_first_and_active_grace() {
    let now = at_secs(100_000);
    let temps = vec![
        HeardTempItem {
            id: ".stale.tmp".into(),
            modified: now - TEMP_STALE_AGE - Duration::from_secs(10),
            size: 100,
        },
        HeardTempItem {
            id: ".fresh.tmp".into(),
            modified: now - Duration::from_secs(60),
            size: 200,
        },
    ];
    let clips = vec![
        HeardClipItem {
            id: "expired.clip".into(),
            modified: now - Duration::from_secs(7_200),
            size: 400,
        },
        HeardClipItem {
            id: "oldest-kept.clip".into(),
            modified: now - Duration::from_secs(1_800),
            size: 600,
        },
        HeardClipItem {
            id: "newer-kept.clip".into(),
            modified: now - Duration::from_secs(900),
            size: 600,
        },
        HeardClipItem {
            id: "active-grace.clip".into(),
            modified: now - Duration::from_secs(60),
            size: 800,
        },
    ];

    let plan = plan_heard_prune(&temps, &clips, now, Duration::from_secs(3_600), 1_400);
    assert_eq!(plan.remove_ids, vec![".stale.tmp", "expired.clip", "oldest-kept.clip"]);
    assert_eq!(plan.planned_files, 3);
    assert_eq!(plan.planned_bytes, 1_100);
}

#[test]
fn plan_sub_agent_prune_respects_active_grace_no_exit_and_group_cap() {
    let now = at_secs(5_000_000);
    let mut active = ActiveSubAgentsSnapshot::default();
    active.active_sessions.insert("sess-live".into());
    active.active_names.insert("worker-live".into());

    let groups = vec![
        SubAgentGroupInput {
            name: "worker-live".into(),
            session: None,
            newest_mtime: now - Duration::from_secs(20 * 86_400),
            has_exit: true,
            has_session_file: false,
            files: vec![("worker-live.log".into(), 50)],
        },
        SubAgentGroupInput {
            name: "helper-by-session".into(),
            session: Some("  sess-live \n".into()),
            newest_mtime: now - Duration::from_secs(20 * 86_400),
            has_exit: true,
            has_session_file: true,
            files: vec![("helper-by-session.log".into(), 50)],
        },
        SubAgentGroupInput {
            name: "no-exit-young".into(),
            session: Some("sess-old".into()),
            newest_mtime: now - Duration::from_secs(30 * 60),
            has_exit: false,
            has_session_file: true,
            files: vec![("no-exit-young.log".into(), 50)],
        },
        SubAgentGroupInput {
            name: "raw-worker-young".into(),
            session: None,
            newest_mtime: now - Duration::from_secs(12 * 3_600),
            has_exit: false,
            has_session_file: false,
            files: vec![("raw-worker-young.log".into(), 50)],
        },
        SubAgentGroupInput {
            name: "done-newest".into(),
            session: None,
            newest_mtime: now - Duration::from_secs(600),
            has_exit: true,
            has_session_file: false,
            files: vec![("done-newest.log".into(), 100)],
        },
        SubAgentGroupInput {
            name: "done-over-cap".into(),
            session: None,
            newest_mtime: now - Duration::from_secs(1_200),
            has_exit: true,
            has_session_file: false,
            files: vec![("done-over-cap.log".into(), 200), ("done-over-cap.exit".into(), 5)],
        },
        SubAgentGroupInput {
            name: "done-expired".into(),
            session: None,
            newest_mtime: now - Duration::from_secs(15 * 86_400),
            has_exit: true,
            has_session_file: false,
            files: vec![("done-expired.log".into(), 300)],
        },
    ];

    let plan = plan_sub_agent_prune(groups, &active, now, SUB_AGENTS_MAX_AGE, 1);
    assert_eq!(
        plan.remove_ids,
        vec!["done-over-cap.log", "done-over-cap.exit", "done-expired.log"]
    );
    assert_eq!(plan.planned_files, 3);
    assert_eq!(plan.planned_bytes, 505);
}

#[test]
fn plan_upload_staging_prune_selects_only_stale_staging_temps() {
    let now = at_secs(100_000);
    let items = vec![
        UploadStagingItem {
            id: "a/.img.png.0123456789ab".into(),
            name: ".img.png.0123456789ab".into(),
            modified: now - TEMP_STALE_AGE - Duration::from_secs(5),
            size: 1234,
        },
        UploadStagingItem {
            id: "a/.img.png.abcdef012345".into(),
            name: ".img.png.abcdef012345".into(),
            modified: now - Duration::from_secs(120),
            size: 999,
        },
        UploadStagingItem {
            id: "a/user-photo.png".into(),
            name: "user-photo.png".into(),
            modified: now - Duration::from_secs(50_000),
            size: 9999,
        },
    ];
    let plan = plan_upload_staging_prune(&items, now);
    assert_eq!(plan.remove_ids, vec!["a/.img.png.0123456789ab"]);
    assert_eq!(plan.planned_bytes, 1234);
}

#[test]
fn classify_and_prioritize_dormant_logs_respects_safety_thresholds_and_largest_first() {
    let now = at_secs(100_000);
    let old = Some(now - Duration::from_secs(3_600));
    let recent = Some(now - Duration::from_secs(30));

    let candidates = vec![
        DormantLogCandidate {
            agent_id: "active-huge".into(),
            db_bytes: 20 * 1024 * 1024,
            wal_bytes: 0,
            is_active: true,
            has_handle: true,
            newest_mtime: old,
        },
        DormantLogCandidate {
            agent_id: "small-clean".into(),
            db_bytes: 1024 * 1024,
            wal_bytes: 64 * 1024,
            is_active: false,
            has_handle: true,
            newest_mtime: old,
        },
        DormantLogCandidate {
            agent_id: "small-bloated-wal".into(),
            db_bytes: 512 * 1024,
            wal_bytes: DORMANT_LOG_BLOATED_WAL_BYTES + 1,
            is_active: false,
            has_handle: true,
            newest_mtime: old,
        },
        DormantLogCandidate {
            agent_id: "untracked-recent".into(),
            db_bytes: 8 * 1024 * 1024,
            wal_bytes: 0,
            is_active: false,
            has_handle: false,
            newest_mtime: recent,
        },
        DormantLogCandidate {
            agent_id: "dormant-large".into(),
            db_bytes: 10 * 1024 * 1024,
            wal_bytes: 0,
            is_active: false,
            has_handle: false,
            newest_mtime: old,
        },
    ];

    assert_eq!(
        classify_dormant_log(&candidates[0], now, DORMANT_LOG_MIN_BYTES),
        DormantClassification::SkipActive
    );
    assert_eq!(
        classify_dormant_log(&candidates[1], now, DORMANT_LOG_MIN_BYTES),
        DormantClassification::SkipBelowThreshold
    );
    assert_eq!(
        classify_dormant_log(&candidates[3], now, DORMANT_LOG_MIN_BYTES),
        DormantClassification::SkipActiveGrace
    );

    let ordered = plan_dormant_logs(&candidates, now, DORMANT_LOG_MIN_BYTES);
    assert_eq!(
        ordered.iter().map(|(_, id)| id.as_str()).collect::<Vec<_>>(),
        vec!["dormant-large", "small-bloated-wal"]
    );
}

#[test]
fn report_types_summarize_and_roundtrip_dry_run_json() {
    let mut heard = PruneStats::default();
    assert!(format_prune_summary(heard, PruneStats::default(), PruneStats::default()).is_none());
    heard.record_removed(512);
    let summary = format_prune_summary(heard, PruneStats::default(), PruneStats::default()).unwrap();
    assert!(summary.contains("heard=1 (512B)"));

    let mut dormant = DormantLogSweepStats::default();
    assert!(format_dormant_summary(dormant).is_none());
    assert!(!should_record_compaction(0, 0, false, 0, 0));
    assert!(should_record_compaction(0, 0, true, 0, 0));
    dormant.record_compacted(4096, 3, 1, true, 10);
    let dormant_line = format_dormant_summary(dormant).unwrap();
    assert!(dormant_line.contains("dormant-logs=1 reclaimed=4096B"));

    let report = DryRunHygieneReport {
        heard: PrunePlan {
            remove_ids: vec!["a.clip".into()],
            planned_files: 1,
            planned_bytes: 100,
        },
        sub_agents: PrunePlan::default(),
        upload_staging: PrunePlan {
            remove_ids: vec![".x.0123456789ab".into()],
            planned_files: 1,
            planned_bytes: 250,
        },
        dormant_candidates: vec![(5_000_000, "agent-1".into())],
    };
    assert_eq!(report.total_planned_files(), 2);
    assert_eq!(report.total_planned_bytes(), 350);
    let json = serde_json::to_string(&report).unwrap();
    let parsed: DryRunHygieneReport = serde_json::from_str(&json).unwrap();
    assert_eq!(parsed, report);

    let db = SharedDbHygieneReport {
        fleet: true,
        gallery: true,
        teams: true,
        playback: true,
        client_events: true,
        search: true,
    };
    assert!(db.all_ok());
}
