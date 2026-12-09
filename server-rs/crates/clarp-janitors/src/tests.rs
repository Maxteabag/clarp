#![allow(clippy::unwrap_used, clippy::expect_used)]

use serde_json::{Map, Value, json};

use crate::*;

#[test]
fn revision_parsing_matches_positive_integer_contract() {
    let read = |said: Value| parse_revision(Some(&said));
    assert_eq!(read(json!(3)), Ok(json!(3)));
    assert_eq!(read(json!("3")), Ok(json!(3)));
    assert_eq!(read(json!(" 12 ")), Ok(json!(12)));
    assert_eq!(read(json!(3.0)), Ok(json!(3)));
    assert_eq!(
        read(json!(3.5)),
        Err("expected_revision must be a positive integer")
    );
    assert_eq!(
        read(json!(0)),
        Err("expected_revision must be a positive integer")
    );
    assert_eq!(
        read(json!(-2)),
        Err("expected_revision must be a positive integer")
    );
    assert_eq!(
        read(json!(true)),
        Err("expected_revision must be an integer")
    );
    assert_eq!(read(json!("three")), Err("expected_revision is required"));
    assert_eq!(read(json!("3.5")), Err("expected_revision is required"));
    assert_eq!(read(json!(null)), Err("expected_revision is required"));
    assert_eq!(read(json!([3])), Err("expected_revision is required"));
    assert_eq!(parse_revision(None), Err("expected_revision is required"));
}

#[test]
fn scope_normalization_populates_both_sides() {
    let own = normalize_scope(json!({ "session": "clarp-goal-keeper", "scope": {} }));
    assert_eq!(
        own["scope"],
        json!({ "agent_ids": [], "exclude_agent_ids": [] })
    );
    let set = normalize_scope(
        json!({ "scope": { "agent_ids": ["a"], "exclude_agent_ids": ["b"] } }),
    );
    assert_eq!(
        set["scope"],
        json!({ "agent_ids": ["a"], "exclude_agent_ids": ["b"] })
    );
}

#[test]
fn book_table_diff_emits_only_changed_rows_and_removals() {
    let before = json!({
        "configs": { "a1": { "rev": 1 }, "a2": { "rev": 1 } },
        "runs": { "r1": { "status": "running" } },
        "model_policy": { "rev": 1 }
    });
    let after = json!({
        "configs": { "a1": { "rev": 2 } },
        "runs": { "r1": { "status": "running" }, "r2": { "status": "queued" } },
        "model_policy": { "rev": 1 }
    });
    assert!(has_legacy_whole_tables(&before));

    let (rows, gone) = diff_book_values(Some(before), after);
    let row_keys: Vec<(&str, &str)> = rows.iter().map(|(k, id, _)| (*k, id.as_str())).collect();
    assert_eq!(row_keys, vec![("janitor-config", "a1"), ("janitor-run", "r2")]);
    assert_eq!(gone, vec![("janitor-config", "a2".to_string())]);
}

#[test]
fn builtin_seeding_helpers_compute_names_backends_attachments_and_options() {
    assert_eq!(resolve_builtin_backend("claude", true), "claude");
    assert_eq!(resolve_builtin_backend("claude", false), OWN_TOOL);
    assert_eq!(
        builtin_session_name("goal-keeper", "abcdef123456", false),
        "clarp-goal-keeper"
    );
    assert_eq!(
        builtin_session_name("goal-keeper", "abcdef123456", true),
        "clarp-goal-keeper-abcdef12"
    );

    let job = json!({
        "default_trigger_id": "scheduled",
        "seed_attachments": [
            { "trigger_id": "scheduled", "config": { "cron": "0 * * * *" } },
            { "trigger_id": "manual", "config": {} }
        ],
        "seed_execution": { "isolated": true },
        "options": [
            { "key": "mode", "default": "auto" }
        ]
    });
    let (wanted, plain) = builtin_execution_candidates(&job, "codex");
    assert_eq!(wanted["isolated"], true);
    assert_eq!(plain["provider"], "codex");

    let seeds = builtin_attachment_seeds("message-delegator", &job);
    assert_eq!(seeds.len(), 2);
    assert_eq!(seeds[0]["attachment_id"], "builtin-message-delegator-v1");
    assert_eq!(
        seeds[1]["attachment_id"],
        "builtin-message-delegator-manual-v1"
    );

    let opts = builtin_default_options("message-delegator", &job);
    assert_eq!(opts.get("mode"), Some(&json!("auto")));
    assert!(builtin_default_options("goal-keeper", &job).is_empty());
}

#[test]
fn policy_helpers_detect_providers_and_extract_frozen_managed_model() {
    let cfg = json!({
        "model_chain": [
            { "provider": "antigravity", "model": "gemini-4-neon" }
        ]
    });
    assert!(policy_mentions_provider(&cfg, "agy", |p| if p == "antigravity" { "agy" } else { p }));
    assert!(!policy_mentions_provider(&cfg, "codex", |p| p));

    let mut run_cfg = Map::new();
    run_cfg.insert(
        "effective_chain".into(),
        json!({
            "source": "global",
            "chain": [{ "provider": "codex", "model": "gpt-5.4-mini" }]
        }),
    );
    assert_eq!(
        frozen_managed_model(&run_cfg, "codex").as_deref(),
        Some("gpt-5.4-mini")
    );
    assert_eq!(frozen_managed_model(&run_cfg, "claude"), None);
}

#[test]
fn schedule_helpers_parse_routes_triggers_and_compute_runner_sleep_budget() {
    assert_eq!(
        parse_run_route("run-42/context"),
        Some(RunRouteTarget::Context("run-42"))
    );
    assert_eq!(
        parse_run_route("run-42/activity"),
        Some(RunRouteTarget::Activity("run-42"))
    );
    assert_eq!(parse_run_route("run-42/unknown"), None);

    assert_eq!(
        parse_versioned_trigger("agent-work-completed@2"),
        Some(VersionedTrigger {
            trigger_id: "agent-work-completed",
            version: 2,
        })
    );
    assert_eq!(parse_versioned_trigger("agent-work-completed@0"), None);
    assert_eq!(parse_versioned_trigger("@1"), None);
    assert_eq!(parse_versioned_trigger("no-version"), None);

    assert_eq!(clamp_runs_limit(500, 30), 100);
    assert_eq!(clamp_runs_limit(-4, 30), 1);
    assert_eq!(clamp_preview_count(50, 3), 10);

    // Idle Host sleeps up to IDLE_CAP_MS.
    let idle = RunnerScheduleSnapshot {
        checked_every_ms: 2_000,
        now_ms: 10_000,
        has_visitable_bindings: false,
        has_in_flight_scheduled_run: false,
        scheduled_deadlines_ms: vec![Some(500_000)],
        has_audio_bookkeeper: false,
        has_label_auditor: false,
        quota_due_ms: None,
    };
    assert_eq!(compute_runner_wait_ms(&idle), IDLE_CAP_MS);

    // Label auditor caps idle sleep to 15s.
    let mut with_auditor = idle.clone();
    with_auditor.has_label_auditor = true;
    assert_eq!(compute_runner_wait_ms(&with_auditor), LABEL_AUDITOR_CAP_MS);

    // Soon scheduled trigger overrides idle cap.
    let mut soon = idle.clone();
    soon.scheduled_deadlines_ms = vec![Some(14_500)];
    assert_eq!(compute_runner_wait_ms(&soon), 4_500);

    // Fast test cadence short-circuits immediately.
    let mut fast = idle;
    fast.checked_every_ms = 250;
    assert_eq!(compute_runner_wait_ms(&fast), 250);
}

#[test]
fn run_state_classifies_outcomes_and_identifies_cut_off_runs() {
    assert_eq!(
        classify_turn_end(TurnOutcomeSummary::Completed),
        RunEndDecision::Ended {
            failed: false,
            why: String::new(),
        }
    );
    assert_eq!(
        classify_turn_end(TurnOutcomeSummary::StoppedBy("user".into())),
        RunEndDecision::Ended {
            failed: true,
            why: "Stopped by user".into(),
        }
    );
    assert_eq!(
        classify_turn_end(TurnOutcomeSummary::Replaced),
        RunEndDecision::Ignore
    );
    assert_eq!(
        classify_turn_end(TurnOutcomeSummary::FallbackStatus("failed".into())),
        RunEndDecision::Ended {
            failed: true,
            why: String::new(),
        }
    );

    let cut = find_cut_off_runs([("a1", "r1"), ("a2", "r2")], |id| id == "r2");
    assert_eq!(cut, vec![("a1".to_string(), "r1".to_string())]);
}

#[test]
fn cli_helpers_encode_validate_and_build_janitor_payloads() {
    assert_eq!(percent_encode("a/b c~1"), "a%2Fb%20c~1");
    assert_eq!(
        parse_uuid("urn:uuid:{01234567-89AB-CDEF-0123-456789ABCDEF}").as_deref(),
        Some("01234567-89ab-cdef-0123-456789abcdef")
    );
    assert_eq!(parse_uuid("not-a-uuid"), None);

    let mut bad_cfg = Map::new();
    bad_cfg.insert("bogus".into(), json!(1));
    assert!(build_configuration_body(Some(&bad_cfg), None, None, None, None, false).is_err());

    let create_plan = build_create_body(&CreateBodyInput {
        base_config: None,
        template: None,
        model: Some("gpt-5"),
        effort: None,
        scope: None,
        agent: None,
        name: Some("Watcher"),
        backend: Some("codex"),
        cwd: Some("/tmp"),
        explicit_request_id: None,
        generated_hex_16: "0123456789abcdef0123456789abcdef",
    })
    .unwrap();
    assert_eq!(create_plan.body["template_id"], "task-labels");
    assert_eq!(
        create_plan.announced_request_id.as_deref(),
        Some("01234567-89ab-cdef-0123-456789abcdef")
    );

    let current = json!({
        "revision": 4,
        "attachments": [{
            "attachment_id": "att-1",
            "trigger_id": "scheduled",
            "trigger_version": 1,
            "enabled": true,
            "config": {},
            "extra_ignored": true
        }]
    });
    let attach = build_attach_body("agent-work-completed@1", &current, None, None, None).unwrap();
    assert_eq!(attach["expected_revision"], 4);
    assert_eq!(attach["attachments"].as_array().unwrap().len(), 2);
    assert!(attach["attachments"][0].get("extra_ignored").is_none());

    assert!(validate_review_label("changed", None, char::is_whitespace).is_err());
    assert!(validate_review_label("changed", Some("Solo"), char::is_whitespace).is_err());
    assert!(validate_review_label("changed", Some("Fix Auth"), char::is_whitespace).is_ok());
    let review = build_review_body(Some("nova"), Some(7), "changed", Some("clear"), Some("Fix Auth"));
    assert_eq!(review["label"], "Fix Auth");
    assert_eq!(review["observed_state_id"], 7);

    let err_409 = format_http_error(409, Some("Conflict"), &json!({ "error": "stale revision" }));
    assert!(err_409.contains("stale revision"));
    assert!(err_409.contains("nothing was retried"));
}
