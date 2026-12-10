use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};

use serde_json::{Value, json};

use crate::error::ErrorKind;
use crate::model::*;
use crate::ops::*;
use crate::payload::*;
use crate::record::*;
use crate::store::*;
use crate::text::*;

struct TestDir(PathBuf);

impl TestDir {
    fn new(label: &str) -> Self {
        let path =
            std::env::temp_dir().join(format!("clarp-intentions-{label}-{}", crate::id::hex(6)));
        if let Err(err) = std::fs::create_dir_all(&path) {
            panic!("failed creating temp dir {}: {err}", path.display());
        }
        Self(path)
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for TestDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

#[test]
fn validates_ids_and_normalizes_canonical_and_legacy_statuses() {
    assert!(valid_id("NF-68"));
    assert!(valid_id("int-a1b2c3"));
    assert!(valid_id("goal:plan-123"));
    assert!(valid_id("item_2.0"));
    assert!(!valid_id(""));
    assert!(!valid_id("../escape"));
    assert!(!valid_id("has/slash"));

    assert_eq!(normalize_status("captured"), "captured");
    assert_eq!(normalize_status("OPEN"), "captured");
    assert_eq!(normalize_status("unknown-status"), "captured");
    assert_eq!(normalize_status("triaged"), "triaged");
    assert_eq!(normalize_status("ACTIVE"), "active");
    assert_eq!(normalize_status("PARTIAL"), "active");
    assert_eq!(normalize_status("VERIFY"), "verify");
    assert_eq!(normalize_status("BLOCKED"), "blocked");
    assert_eq!(normalize_status("DONE"), "done");
    assert_eq!(normalize_status("ANSWERED"), "done");
    assert_eq!(normalize_status("CLOSED_SUPERSEDED"), "closed");
}

#[test]
fn ingress_capture_skips_non_human_and_trivial_acks_and_groups_quick_fragments() {
    let mut records = Vec::new();
    let t0 = 1_764_930_000_000_i64;

    // 1. Agent-to-agent / scheduled / helper report messages MUST be skipped.
    let agent_msg = IngressCapture {
        text: "Helper report: finished NF-68 draft".to_string(),
        session: "builder-agent".to_string(),
        owner_name: "Builder Agent".to_string(),
        message_id: "msg-agent-1".to_string(),
        timestamp_ms: t0,
        is_human_user: false,
        last_agent_message_was_question: false,
    };
    assert_eq!(
        capture_into_records(&mut records, &agent_msg),
        CaptureOutcome::SkippedNonHuman
    );
    assert!(records.is_empty());

    // 2. Trivial acknowledgements and emoji-only messages MUST be skipped.
    for trivial in [
        "", "   ", "ok", "OK!", "yes", "thanks!", "👍", "takk", "/compact",
    ] {
        let ack = IngressCapture {
            text: trivial.to_string(),
            session: "builder-agent".to_string(),
            owner_name: "Builder Agent".to_string(),
            message_id: format!("msg-ack-{trivial}"),
            timestamp_ms: t0 + 1_000,
            is_human_user: true,
            last_agent_message_was_question: false,
        };
        assert_eq!(
            capture_into_records(&mut records, &ack),
            CaptureOutcome::SkippedTrivial,
            "expected '{trivial}' to be skipped"
        );
    }
    assert!(records.is_empty());

    // 3. Substantive human demand creates a durable captured intention.
    let first = IngressCapture {
        text: "Make intentions first-class saved entities with evidence-gated completion"
            .to_string(),
        session: "builder-agent".to_string(),
        owner_name: "Builder Agent".to_string(),
        message_id: "msg-1".to_string(),
        timestamp_ms: t0 + 5_000,
        is_human_user: true,
        last_agent_message_was_question: false,
    };
    let CaptureOutcome::Created(first_id) = capture_into_records(&mut records, &first) else {
        panic!("expected first substantive message to create an intention");
    };
    assert_eq!(records.len(), 1);
    assert_eq!(records[0].status, "captured");
    assert_eq!(records[0].owner_session, "builder-agent");
    assert_eq!(records[0].prompt_entries.len(), 1);
    assert_eq!(records[0].prompt_entries[0].message_id, "msg-1");
    assert_eq!(records[0].status_history.len(), 1);
    assert_eq!(records[0].status_history[0].status, "captured");
    assert_eq!(records[0].status_history[0].actor, "intentions-observer");
    assert_eq!(records[0].progress, None);

    // 4. Duplicate message_id is ignored cleanly.
    assert_eq!(
        capture_into_records(&mut records, &first),
        CaptureOutcome::Duplicate(first_id.clone())
    );
    assert_eq!(records[0].prompt_entries.len(), 1);

    // 5. Quick follow-up fragment within 3 minutes attaches as a second immutable prompt_entry.
    let followup = IngressCapture {
        text: "Also stop mixing unlinked goals into the main list".to_string(),
        session: "builder-agent".to_string(),
        owner_name: "Builder Agent".to_string(),
        message_id: "msg-2".to_string(),
        timestamp_ms: t0 + 65_000,
        is_human_user: true,
        last_agent_message_was_question: false,
    };
    assert_eq!(
        capture_into_records(&mut records, &followup),
        CaptureOutcome::Appended(first_id.clone())
    );
    assert_eq!(records.len(), 1);
    assert_eq!(records[0].prompt_entries.len(), 2);
    assert_eq!(records[0].prompt_entries[0].message_id, "msg-1");
    assert_eq!(records[0].prompt_entries[1].message_id, "msg-2");
    assert_eq!(records[0].source_prompts.len(), 2);

    // 6. Message to a DIFFERENT agent does NOT group into builder-agent's intention.
    let other_agent = IngressCapture {
        text: "Check the iOS TestFlight crash log".to_string(),
        session: "chopin".to_string(),
        owner_name: "Chopin".to_string(),
        message_id: "msg-3".to_string(),
        timestamp_ms: t0 + 70_000,
        is_human_user: true,
        last_agent_message_was_question: false,
    };
    let CaptureOutcome::Created(other_id) = capture_into_records(&mut records, &other_agent) else {
        panic!("expected message to another agent to create a separate intention");
    };
    assert_ne!(other_id, first_id);
    assert_eq!(records.len(), 2);

    // 7. Follow-up after window expires (> 3 minutes) creates a new intention.
    let later = IngressCapture {
        text: "Fix Quick Chat close button on iOS".to_string(),
        session: "builder-agent".to_string(),
        owner_name: "Builder Agent".to_string(),
        message_id: "msg-4".to_string(),
        timestamp_ms: t0 + 65_000 + FRAGMENT_GROUP_WINDOW_MS + 1_000,
        is_human_user: true,
        last_agent_message_was_question: false,
    };
    let CaptureOutcome::Created(later_id) = capture_into_records(&mut records, &later) else {
        panic!("expected message after fragment window to create a new intention");
    };
    assert_ne!(later_id, first_id);
    assert_eq!(records.len(), 3);
}

#[test]
fn lifecycle_status_history_immutable_prompts_and_evidence_gate() {
    let mut records = Vec::new();
    let t0 = 1_764_930_000_000_i64;
    let captured = IngressCapture {
        text: "Fix Settings navigation bug".to_string(),
        session: "builder-agent".to_string(),
        owner_name: "Builder Agent".to_string(),
        message_id: "msg-nav-1".to_string(),
        timestamp_ms: t0,
        is_human_user: true,
        last_agent_message_was_question: false,
    };
    let CaptureOutcome::Created(id) = capture_into_records(&mut records, &captured) else {
        panic!("capture should create intention");
    };
    let original_prompt_id = records[0].prompt_entries[0].id.clone();

    // Attempt to overwrite/clear prompt_entries and source_prompts via PUT: originals MUST survive.
    let triage_req = UpsertIntentionRequest {
        status: Some("triaged".to_string()),
        linked_plan_id: Some("plan-nav".to_string()),
        prompt_entries: Some(vec![PromptEntry {
            id: original_prompt_id.clone(),
            text: "TAMPERED TEXT".to_string(),
            session: "builder-agent".to_string(),
            timestamp_ms: t0 + 10_000,
            message_id: "msg-nav-1".to_string(),
        }]),
        source_prompts: Some(vec!["Follow-up detail".to_string()]),
        actor: Some("agent:builder-agent".to_string()),
        note: Some("Triaged and linked plan".to_string()),
        ..UpsertIntentionRequest::default()
    };
    let Ok(_) = apply_upsert_record(&mut records, &id, triage_req, t0 + 10_000) else {
        panic!("triage update should succeed");
    };
    assert_eq!(records[0].status, "triaged");
    assert_eq!(records[0].status_history.len(), 2);
    assert_eq!(records[0].status_history[1].status, "triaged");
    assert_eq!(records[0].status_history[1].actor, "agent:builder-agent");
    assert_eq!(
        records[0].prompt_entries[0].text,
        "Fix Settings navigation bug"
    );
    assert_eq!(records[0].prompt_entries.len(), 2);
    assert_eq!(records[0].prompt_entries[1].text, "Follow-up detail");

    // Evidence gate: marking done WITHOUT evidence MUST fail with 400.
    let bad_done = UpsertIntentionRequest {
        status: Some("done".to_string()),
        actor: Some("agent:builder-agent".to_string()),
        ..UpsertIntentionRequest::default()
    };
    let Err(err) = apply_upsert_record(&mut records, &id, bad_done, t0 + 20_000) else {
        panic!("marking done without evidence should be rejected");
    };
    assert_eq!(err.kind(), ErrorKind::BadRequest);
    assert!(
        err.message()
            .contains("Cannot mark intention done without attached evidence")
    );
    assert_eq!(records[0].status, "triaged");
    assert_eq!(records[0].status_history.len(), 2);

    // Evidence gate: marking done WITH evidence succeeds.
    let good_done = UpsertIntentionRequest {
        status: Some("done".to_string()),
        evidence: Some(vec![IntentionEvidence {
            kind: "commit".to_string(),
            label: "abc1234".to_string(),
            target: "https://github.com/Maxteabag/clarp-ios/commit/abc1234".to_string(),
        }]),
        actor: Some("agent:builder-agent".to_string()),
        note: Some("Verified on simulator".to_string()),
        ..UpsertIntentionRequest::default()
    };
    let Ok(_) = apply_upsert_record(&mut records, &id, good_done, t0 + 30_000) else {
        panic!("marking done with evidence should succeed");
    };
    assert_eq!(records[0].status, "done");
    assert_eq!(records[0].evidence.len(), 1);
    assert_eq!(records[0].status_history.len(), 3);
    assert_eq!(records[0].status_history[2].status, "done");

    // Explicit force_without_evidence override is allowed on a fresh intention.
    let force_req = UpsertIntentionRequest {
        title: Some("Quick verbal question".to_string()),
        status: Some("done".to_string()),
        force_without_evidence: Some(true),
        actor: Some("owner".to_string()),
        ..UpsertIntentionRequest::default()
    };
    let Ok(_) = apply_upsert_record(&mut records, "int-force-1", force_req, t0 + 40_000) else {
        panic!("force_without_evidence should allow done without evidence");
    };
    assert_eq!(records[1].status, "done");
    assert!(records[1].evidence.is_empty());
}

#[test]
fn never_fabricates_progress_from_status() {
    for status in [
        "captured", "triaged", "active", "verify", "blocked", "closed",
    ] {
        assert_eq!(
            compute_progress(status, 0, 0, None, false),
            None,
            "status '{status}' must not fabricate progress when total_steps == 0"
        );
    }
    // Done without evidence has no fabricated progress unless steps/explicit progress exist.
    assert_eq!(compute_progress("done", 0, 0, None, false), None);
    // Done WITH evidence is 1.0.
    assert_eq!(compute_progress("done", 0, 0, None, true), Some(1.0));
    // Real steps yield real ratio (including 0/4 = 0.0).
    assert_eq!(compute_progress("active", 0, 4, None, false), Some(0.0));
    assert_eq!(compute_progress("active", 2, 4, None, false), Some(0.5));
    // Explicit recorded progress is respected and clamped.
    assert_eq!(
        compute_progress("active", 0, 0, Some(0.42), false),
        Some(0.42)
    );
    assert_eq!(
        compute_progress("active", 0, 0, Some(1.8), false),
        Some(1.0)
    );
}

#[test]
fn separates_tracked_items_from_uncaptured_activity_and_computes_accurate_summary() {
    let now_ms = 1_764_930_500_000_i64;
    let tracked = vec![
        TrackedIntentionRecord {
            id: "int-linked".to_string(),
            title: "Linked intention".to_string(),
            status: "active".to_string(),
            owner_session: "builder-agent".to_string(),
            owner_name: "Builder Agent".to_string(),
            linked_plan_id: "plan-1".to_string(),
            created_at: now_ms - 10_000,
            updated_at: now_ms - 5_000,
            ..TrackedIntentionRecord::default()
        },
        TrackedIntentionRecord {
            id: "int-captured".to_string(),
            title: "Freshly captured demand".to_string(),
            status: "captured".to_string(),
            owner_session: "builder-agent".to_string(),
            created_at: now_ms - 2_000,
            updated_at: now_ms - 2_000,
            ..TrackedIntentionRecord::default()
        },
        TrackedIntentionRecord {
            id: "int-blocked".to_string(),
            title: "Waiting on user".to_string(),
            status: "blocked".to_string(),
            owner_session: "builder-agent".to_string(),
            created_at: now_ms - 3_000,
            updated_at: now_ms - 3_000,
            ..TrackedIntentionRecord::default()
        },
        TrackedIntentionRecord {
            id: "int-verify".to_string(),
            title: "Ready to verify".to_string(),
            status: "verify".to_string(),
            owner_session: "builder-agent".to_string(),
            created_at: now_ms - 4_000,
            updated_at: now_ms - 4_000,
            ..TrackedIntentionRecord::default()
        },
    ];

    let mut live_goals = BTreeMap::new();
    live_goals.insert(
        "plan-1".to_string(),
        LiveGoalInfo {
            plan_id: "plan-1".to_string(),
            title: "Linked goal".to_string(),
            status: "active".to_string(),
            completed_steps: 3,
            total_steps: 4,
            checkpoint: "In progress: Wire Host".to_string(),
            created_at: now_ms - 10_000,
            updated_at: now_ms - 1_000,
            owner_session: "builder-agent".to_string(),
            owner_name: "Builder Agent".to_string(),
            worker_sessions: vec!["nf68-intentions-entity".to_string()],
            live_state: "working".to_string(),
        },
    );
    live_goals.insert(
        "plan-unlinked".to_string(),
        LiveGoalInfo {
            plan_id: "plan-unlinked".to_string(),
            title: "Unlinked live goal".to_string(),
            status: "active".to_string(),
            completed_steps: 0,
            total_steps: 0,
            checkpoint: String::new(),
            created_at: now_ms - 5_000,
            updated_at: now_ms - 500,
            owner_session: "chopin".to_string(),
            owner_name: "Chopin".to_string(),
            worker_sessions: Vec::new(),
            live_state: "working".to_string(),
        },
    );

    let payload = assemble_payload(
        tracked,
        &HashMap::new(),
        &HashMap::new(),
        live_goals,
        now_ms,
    );

    // `items` contains ONLY tracked entities (4); unlinked live goal stays in `uncaptured_activity` (1).
    assert_eq!(payload.items.len(), 4);
    assert!(payload.items.iter().all(|i| i.source == "tracked"));
    assert_eq!(payload.uncaptured_activity.len(), 1);
    assert_eq!(payload.uncaptured_activity[0].source, "projected");
    assert_eq!(
        payload.uncaptured_activity[0].linked_plan_id,
        "plan-unlinked"
    );
    assert_eq!(payload.uncaptured_activity[0].progress, None);

    // Linked intention was enriched with real steps, checkpoint, and workers from `plan-1`.
    let Some(linked) = payload.items.iter().find(|i| i.id == "int-linked") else {
        panic!("expected int-linked in items");
    };
    assert_eq!(linked.completed_steps, 3);
    assert_eq!(linked.total_steps, 4);
    assert_eq!(linked.progress, Some(0.75));
    assert_eq!(linked.checkpoint, "In progress: Wire Host");
    assert_eq!(linked.worker_sessions, vec!["nf68-intentions-entity"]);

    // Captured / blocked / verify without steps have progress == None (serialized as JSON null).
    let Some(captured) = payload.items.iter().find(|i| i.id == "int-captured") else {
        panic!("expected int-captured in items");
    };
    assert_eq!(captured.progress, None);
    let serialized = json!(captured);
    assert_eq!(serialized.get("progress"), Some(&Value::Null));

    // Summary counts: attention = blocked + verify ONLY (never captured!), in_flight = triaged + active.
    assert_eq!(payload.summary.total, 4);
    assert_eq!(payload.summary.captured, 1);
    assert_eq!(payload.summary.triaged, 0);
    assert_eq!(payload.summary.active, 1);
    assert_eq!(payload.summary.verify, 1);
    assert_eq!(payload.summary.blocked, 1);
    assert_eq!(payload.summary.done, 0);
    assert_eq!(payload.summary.closed, 0);
    assert_eq!(payload.summary.in_flight, 1);
    assert_eq!(payload.summary.attention, 2);
    assert_eq!(payload.summary.uncaptured_count, 1);
}

#[test]
fn merges_fragment_intentions_into_target_and_closes_source() {
    let now_ms = 1_764_930_900_000_i64;
    let mut records = vec![
        TrackedIntentionRecord {
            id: "int-target".to_string(),
            title: "Build intentions backend".to_string(),
            status: "active".to_string(),
            source_prompts: vec!["Build intentions backend".to_string()],
            prompt_entries: vec![PromptEntry {
                id: "pe-1".to_string(),
                text: "Build intentions backend".to_string(),
                session: "builder-agent".to_string(),
                timestamp_ms: now_ms - 50_000,
                message_id: "m-1".to_string(),
            }],
            status_history: vec![StatusHistoryEntry {
                status: "active".to_string(),
                at_ms: now_ms - 50_000,
                actor: "host-ingress".to_string(),
                note: String::new(),
            }],
            owner_session: "builder-agent".to_string(),
            worker_sessions: vec!["nf68".to_string()],
            evidence: vec![IntentionEvidence {
                kind: "commit".to_string(),
                label: "1111111".to_string(),
                target: "c1".to_string(),
            }],
            created_at: now_ms - 50_000,
            updated_at: now_ms - 40_000,
            ..TrackedIntentionRecord::default()
        },
        TrackedIntentionRecord {
            id: "int-fragment".to_string(),
            title: "Also add merge endpoint".to_string(),
            status: "captured".to_string(),
            source_prompts: vec!["Also add merge endpoint".to_string()],
            prompt_entries: vec![PromptEntry {
                id: "pe-2".to_string(),
                text: "Also add merge endpoint".to_string(),
                session: "builder-agent".to_string(),
                timestamp_ms: now_ms - 10_000,
                message_id: "m-2".to_string(),
            }],
            status_history: vec![StatusHistoryEntry {
                status: "captured".to_string(),
                at_ms: now_ms - 10_000,
                actor: "host-ingress".to_string(),
                note: String::new(),
            }],
            owner_session: "builder-agent".to_string(),
            worker_sessions: vec!["nf69".to_string()],
            evidence: vec![IntentionEvidence {
                kind: "pr".to_string(),
                label: "#1032".to_string(),
                target: "p1".to_string(),
            }],
            linked_plan_id: "plan-99".to_string(),
            created_at: now_ms - 10_000,
            updated_at: now_ms - 10_000,
            ..TrackedIntentionRecord::default()
        },
    ];

    // Self-merge is rejected.
    let self_merge = MergeIntentionsRequest {
        source_id: "int-target".to_string(),
        target_id: "int-target".to_string(),
        actor: Some("agent:builder-agent".to_string()),
        note: None,
    };
    assert!(apply_merge_records(&mut records, &self_merge, now_ms).is_err());

    // Merging fragment into target consolidates prompts, evidence, workers, plan, and closes source.
    let merge_req = MergeIntentionsRequest {
        source_id: "int-fragment".to_string(),
        target_id: "int-target".to_string(),
        actor: Some("agent:builder-agent".to_string()),
        note: None,
    };
    let Ok(merged_id) = apply_merge_records(&mut records, &merge_req, now_ms) else {
        panic!("merge should succeed");
    };
    assert_eq!(merged_id, "int-target");
    assert_eq!(records[0].prompt_entries.len(), 2);
    assert_eq!(records[0].source_prompts.len(), 2);
    assert_eq!(records[0].evidence.len(), 2);
    assert_eq!(records[0].worker_sessions, vec!["nf68", "nf69"]);
    assert_eq!(records[0].linked_plan_id, "plan-99");
    assert_eq!(records[0].status_history.len(), 2);
    assert_eq!(records[1].status, "closed");
    assert_eq!(records[1].superseded_by.as_deref(), Some("int-target"));
    assert_eq!(records[1].status_history.len(), 2);
}

#[test]
fn promotes_uncaptured_live_goal_into_tracked_intention_idempotently() {
    let now_ms = 1_764_931_000_000_i64;
    let mut records = Vec::new();
    let live_goal = LiveGoalInfo {
        plan_id: "plan-77".to_string(),
        title: "Ship NF-68 Host changes".to_string(),
        status: "active".to_string(),
        completed_steps: 1,
        total_steps: 3,
        checkpoint: "In progress: Unit tests".to_string(),
        created_at: now_ms - 20_000,
        updated_at: now_ms - 5_000,
        owner_session: "builder-agent".to_string(),
        owner_name: "Builder Agent".to_string(),
        worker_sessions: vec!["nf68-intentions-entity".to_string()],
        live_state: "working".to_string(),
    };
    let req = PromoteIntentionRequest {
        projected_id: "goal:plan-77".to_string(),
        source_prompt: Some("Track the NF-68 Host work".to_string()),
        actor: Some("owner".to_string()),
        ..PromoteIntentionRequest::default()
    };
    let Ok(promoted_id) = apply_promote_record(&mut records, &req, Some(&live_goal), now_ms) else {
        panic!("promote should succeed");
    };
    assert_eq!(records.len(), 1);
    assert_eq!(records[0].id, promoted_id);
    assert_eq!(records[0].title, "Ship NF-68 Host changes");
    assert_eq!(records[0].status, "active");
    assert_eq!(records[0].linked_plan_id, "plan-77");
    assert_eq!(records[0].completed_steps, 1);
    assert_eq!(records[0].total_steps, 3);
    assert_eq!(records[0].progress, None);
    assert!(records[0].evidence.is_empty());
    assert_eq!(records[0].prompt_entries.len(), 1);

    // Promoting the same plan again is idempotent and returns the same intention ID.
    let Ok(second_id) = apply_promote_record(&mut records, &req, Some(&live_goal), now_ms + 100)
    else {
        panic!("idempotent promote should succeed");
    };
    assert_eq!(second_id, promoted_id);
    assert_eq!(records.len(), 1);

    // After promotion, assembling payload moves plan-77 out of uncaptured_activity into items.
    let mut live_map = BTreeMap::new();
    live_map.insert("plan-77".to_string(), live_goal);
    let payload = assemble_payload(records, &HashMap::new(), &HashMap::new(), live_map, now_ms);
    assert_eq!(payload.items.len(), 1);
    assert_eq!(payload.items[0].source, "tracked");
    assert!(payload.uncaptured_activity.is_empty());
    assert_eq!(payload.summary.uncaptured_count, 0);
}

#[test]
fn does_not_silently_auto_seed_from_issue_register_file() {
    let dir = TestDir::new("no-autoseed");
    let seed_path = dir.path().join("issue_register.json");
    if let Err(err) = std::fs::write(
        &seed_path,
        br#"[{"id":"NF-99","title":"Phantom seed","status":"OPEN"}]"#,
    ) {
        panic!("failed writing seed fixture: {err}");
    }
    let loaded = load_tracked_records(dir.path(), 1_764_930_000_000);
    assert!(
        loaded.is_empty(),
        "fresh Host must not auto-seed phantom items from issue_register.json"
    );
}

#[test]
fn persists_ingress_capture_atomically_to_items_json() {
    let dir = TestDir::new("ingress-disk");
    let t0 = 1_764_932_000_000_i64;
    let first = IngressCapture {
        text: "Fix Terminal crash on launch".to_string(),
        session: "builder-agent".to_string(),
        owner_name: "Builder Agent".to_string(),
        message_id: "msg-disk-1".to_string(),
        timestamp_ms: t0,
        is_human_user: true,
        last_agent_message_was_question: false,
    };
    let Ok(CaptureOutcome::Created(id)) = capture_from_ingress_at(dir.path(), &first) else {
        panic!("disk ingress capture should create intention");
    };
    let followup = IngressCapture {
        text: "Capture crash log and add regression test".to_string(),
        session: "builder-agent".to_string(),
        owner_name: "Builder Agent".to_string(),
        message_id: "msg-disk-2".to_string(),
        timestamp_ms: t0 + 30_000,
        is_human_user: true,
        last_agent_message_was_question: false,
    };
    let Ok(CaptureOutcome::Appended(appended_id)) = capture_from_ingress_at(dir.path(), &followup)
    else {
        panic!("disk ingress follow-up should append to captured intention");
    };
    assert_eq!(appended_id, id);

    let reloaded = load_tracked_records(dir.path(), t0 + 60_000);
    assert_eq!(reloaded.len(), 1);
    assert_eq!(reloaded[0].id, id);
    assert_eq!(reloaded[0].prompt_entries.len(), 2);
    assert_eq!(reloaded[0].status, "captured");
    assert_eq!(reloaded[0].progress, None);
}

#[test]
fn imports_issue_register_seed_format_with_evidence_explicitly() {
    let raw = br#"[
            {
                "id": "NF-65",
                "title": "Custom dashboards as a menu item",
                "status": "OPEN",
                "prompts": ["P142"],
                "evidence_or_next_action": "Shipped Host Maxteabag/clarp#1028 and iOS branch feat/intentions-tab.",
                "owner": "Builder Agent (lead; delegate to helper)"
            },
            {
                "id": "NF-66",
                "title": "Intentions menu item",
                "status": "ACTIVE",
                "prompts": ["P143"],
                "evidence_or_next_action": "Build unified Intentions tab fed by Host goals.",
                "owner": "Builder Agent"
            }
        ]"#;
    let Ok(parsed) = parse_import_payload(raw, 1_760_000_000_000) else {
        panic!("seed import should parse");
    };
    assert_eq!(parsed.len(), 2);
    assert_eq!(parsed[0].id, "NF-65");
    assert_eq!(parsed[0].status, "captured");
    assert_eq!(parsed[0].progress, None);
    assert_eq!(parsed[0].owner_session, "builder-agent");
    assert_eq!(parsed[0].owner_name, "Builder Agent");
    assert_eq!(parsed[0].source_prompts, vec!["P142"]);
    assert_eq!(parsed[0].prompt_entries.len(), 1);
    assert!(
        parsed[0]
            .evidence
            .iter()
            .any(|e| e.kind == "pr" && e.target.contains("Maxteabag/clarp/pull/1028"))
    );
    assert!(
        parsed[0]
            .evidence
            .iter()
            .any(|e| e.kind == "branch" && e.label == "feat/intentions-tab")
    );
    assert_eq!(parsed[1].status, "active");
    assert_eq!(parsed[1].progress, None);
}

#[test]
fn extracts_goal_checkpoint_and_step_counts() {
    let plan = json!({
        "items": [
            { "title": "Audit menu", "status": "completed", "subtasks": [] },
            { "title": "Build Intentions API", "status": "in_progress", "subtasks": [
                { "title": "Host route", "status": "completed" },
                { "title": "iOS view", "status": "pending" }
            ]}
        ]
    });
    let (done, total, checkpoint) = extract_goal_checkpoint(&plan);
    assert_eq!(done, 2);
    assert_eq!(total, 4);
    assert_eq!(checkpoint, "In progress: Build Intentions API");
}

#[test]
fn rejects_all_observed_false_positives_and_casual_qa_discussion() {
    let mut records = Vec::new();
    let t0 = 1_764_940_000_000_i64;

    // Real false positives observed live (screenshot upload + 6 Q&A messages).
    let live_false_positives = [
        "huh",
        "both",
        "So but open code only get like the JSON file only has the ID. So does the JSON file contain the whole history or just a pointer?",
        "So what do you mean that a what do you mean that context for? Are you saying that a tool loads it lazily?",
        "Can u tell me about how Claude code vs opencode handles skills? Does opencode use markdown files too?",
        "On the Excel MCP thing, I don't think you are correct. I don't think a skill asks a model to run a separate daemon.",
        "Okay, so for the GitHub MCP is more useful. If the host has no shell or locally installed gh CLI it makes sense.",
        "the client launches the server? Really? But the server sometimes live on another host.",
    ];
    for (idx, text) in live_false_positives.iter().enumerate() {
        let capture = IngressCapture {
            text: (*text).to_string(),
            session: "chopin".to_string(),
            owner_name: "Chopin".to_string(),
            message_id: format!("fp-live-{idx}"),
            timestamp_ms: t0 + (idx as i64) * 5_000,
            is_human_user: true,
            last_agent_message_was_question: false,
        };
        let outcome = capture_into_records(&mut records, &capture);
        assert!(
            matches!(
                outcome,
                CaptureOutcome::SkippedTrivial | CaptureOutcome::SkippedNonActionable
            ),
            "live false positive MUST be rejected: '{text}' (got {outcome:?})"
        );
    }
    assert!(records.is_empty());

    // Reactions, choices, continuations, status checks, and conceptual questions.
    let other_false_positives = [
        "either",
        "all of them",
        "yes do both",
        "option 1",
        "option 2",
        "first one",
        "go ahead",
        "proceed",
        "continue",
        "try again",
        "looks good",
        "nice",
        "what?",
        "why?",
        "wait",
        "nevermind",
        "stop",
        "hæ",
        "begge",
        "kjør på",
        "greit",
        "fint",
        "status?",
        "any update?",
        "did that work?",
        "did it work?",
        "is it live yet?",
        "how is it going?",
        "How does X work?",
        "What is the difference between A and B?",
        "Explain why Tailscale uses DERP relays",
        "How does Clarp build the iOS app?",
        "Can you explain how to configure Tailscale?",
        "Build is green",
        "Fix looks good",
        "Update worked",
        "/home/user/.local/share/clarp-host/data/uploads/agent-a/u-0c7671a7922abb2b0e80d73f-clipboard.jpg",
    ];
    for (idx, text) in other_false_positives.iter().enumerate() {
        let capture = IngressCapture {
            text: (*text).to_string(),
            session: "builder-agent".to_string(),
            owner_name: "Builder Agent".to_string(),
            message_id: format!("fp-other-{idx}"),
            timestamp_ms: t0 + 100_000 + (idx as i64) * 1_000,
            is_human_user: true,
            last_agent_message_was_question: false,
        };
        let outcome = capture_into_records(&mut records, &capture);
        assert!(
            matches!(
                outcome,
                CaptureOutcome::SkippedTrivial | CaptureOutcome::SkippedNonActionable
            ),
            "expected non-intention to be rejected: '{text}' (got {outcome:?})"
        );
    }
    assert!(records.is_empty());
}

#[test]
fn captures_genuine_actionable_intentions_and_strips_upload_paths_from_titles() {
    let t0 = 1_764_941_000_000_i64;

    // 1. Upload path stripped cleanly from title while raw text stays preserved in prompt_entries.
    let mut records = Vec::new();
    let with_upload = "We need to raise the standard of what we recognize as an intention \
            /home/user/.local/share/clarp-host/data/uploads/agent-a/u-0c7671a7922abb2b0e80d73f-clipboard-AB388D88-FF56-43AC-A88D-03083AD4C459.jpg";
    let capture = IngressCapture {
        text: with_upload.to_string(),
        session: "builder-agent".to_string(),
        owner_name: "Builder Agent".to_string(),
        message_id: "msg-upload-1".to_string(),
        timestamp_ms: t0,
        is_human_user: true,
        last_agent_message_was_question: false,
    };
    let CaptureOutcome::Created(_) = capture_into_records(&mut records, &capture) else {
        panic!("expected prompt with screenshot upload to be captured");
    };
    assert_eq!(
        records[0].title,
        "We need to raise the standard of what we recognize as an intention"
    );
    assert_eq!(records[0].prompt_entries[0].text, with_upload);

    // Source-code paths are preserved while /tmp and upload paths are stripped.
    assert_eq!(
        strip_attachment_paths(
            "Fix the parser in /home/user/src/clarp/server-rs/src/edge.rs /tmp/shot.png"
        ),
        "Fix the parser in /home/user/src/clarp/server-rs/src/edge.rs"
    );

    // 2. All positive actionable intention classes (English + Norwegian) MUST be captured.
    let positive_prompts = [
        "Fix the terminal crash when opening from More menu",
        "I want you to work on the WhatsApp stories for the updates, because clicking right does nothing",
        "I think it would be interesting to have a custom menu item where you can have the server serve your custom dashboards",
        "Always update Workstation Host when you want",
        "Research AI vendor GDPR DPAs and produce a PDF report",
        "Add an obvious back/close button to Quick Chat",
        "Raise the bar for intention detection",
        "Can you fix the login timeout on iOS?",
        "Stop notifying me about failed turns",
        "The terminal crashes every time I tap More",
        "Fiks terminal-krasjen",
        "Vi må forbedre hvordan intensjoner gjenkjennes",
        "Lag en ny side for egendefinerte dashboards",
        "Bygg støtte for sletting av intensjoner",
        "Oppdater Workstation Host til siste versjon",
        "Kan du legge til en knapp for å slette intensjoner?",
    ];
    for (idx, text) in positive_prompts.iter().enumerate() {
        let mut single = Vec::new();
        let input = IngressCapture {
            text: (*text).to_string(),
            session: "builder-agent".to_string(),
            owner_name: "Builder Agent".to_string(),
            message_id: format!("pos-{idx}"),
            timestamp_ms: t0 + (idx as i64) * 1_000,
            is_human_user: true,
            last_agent_message_was_question: false,
        };
        let outcome = capture_into_records(&mut single, &input);
        assert!(
            matches!(outcome, CaptureOutcome::Created(_)),
            "genuine actionable intention MUST be captured: '{text}' (got {outcome:?})"
        );
        assert_eq!(single.len(), 1);
    }
}

#[test]
fn fragment_grouping_never_attaches_trivial_or_conversational_replies() {
    let mut records = Vec::new();
    let t0 = 1_764_942_000_000_i64;

    let initial = IngressCapture {
        text: "Raise the bar for intention detection".to_string(),
        session: "builder-agent".to_string(),
        owner_name: "Builder Agent".to_string(),
        message_id: "frag-1".to_string(),
        timestamp_ms: t0,
        is_human_user: true,
        last_agent_message_was_question: false,
    };
    let CaptureOutcome::Created(id) = capture_into_records(&mut records, &initial) else {
        panic!("initial actionable prompt should create intention");
    };

    // Trivial, reaction, choice, status, and Q&A follow-ups within 3 minutes MUST NOT attach.
    for noise in [
        "huh",
        "both",
        "yes do both",
        "did that work?",
        "Can u tell me how opencode handles skills?",
        "/home/user/.local/share/clarp-host/data/uploads/agent-a/u-only-image.png",
    ] {
        let msg = IngressCapture {
            text: noise.to_string(),
            session: "builder-agent".to_string(),
            owner_name: "Builder Agent".to_string(),
            message_id: format!("frag-noise-{noise}"),
            timestamp_ms: t0 + 10_000,
            is_human_user: true,
            last_agent_message_was_question: false,
        };
        let outcome = capture_into_records(&mut records, &msg);
        assert!(
            matches!(
                outcome,
                CaptureOutcome::SkippedTrivial | CaptureOutcome::SkippedNonActionable
            ),
            "noise '{noise}' must not attach to captured intention (got {outcome:?})"
        );
    }
    assert_eq!(records.len(), 1);
    assert_eq!(records[0].prompt_entries.len(), 1);
    assert_eq!(records[0].source_prompts.len(), 1);

    // Substantive actionable follow-up within 3 minutes DOES attach.
    let substantive = IngressCapture {
        text: "Also strip upload file paths before generating the title".to_string(),
        session: "builder-agent".to_string(),
        owner_name: "Builder Agent".to_string(),
        message_id: "frag-real-2".to_string(),
        timestamp_ms: t0 + 20_000,
        is_human_user: true,
        last_agent_message_was_question: false,
    };
    assert_eq!(
        capture_into_records(&mut records, &substantive),
        CaptureOutcome::Appended(id)
    );
    assert_eq!(records[0].prompt_entries.len(), 2);
}

#[test]
fn context_aware_reply_guard_rejects_short_answers_to_agent_questions() {
    assert!(agent_message_asks_question(
        "Should I use SQLite or keep the JSON store?"
    ));
    assert!(agent_message_asks_question(
        "Which approach do you prefer?\n1. Option A\n2. Option B"
    ));
    assert!(agent_message_asks_question(
        "Let me know which option you prefer before I proceed."
    ));
    assert!(!agent_message_asks_question(
        "Shipped the fix and pushed commit abc1234."
    ));

    let mut records = Vec::new();
    let t0 = 1_764_943_000_000_i64;

    // Short replies answering an agent's question MUST be rejected.
    for reply in [
        "Use SQLite for now",
        "Keep the JSON file",
        "Yes include unit tests",
        "The dark blue theme",
        "Bruk SQLite i stedet",
    ] {
        let input = IngressCapture {
            text: reply.to_string(),
            session: "builder-agent".to_string(),
            owner_name: "Builder Agent".to_string(),
            message_id: format!("q-reply-{reply}"),
            timestamp_ms: t0,
            is_human_user: true,
            last_agent_message_was_question: true,
        };
        assert_eq!(
            capture_into_records(&mut records, &input),
            CaptureOutcome::SkippedNonActionable,
            "short answer '{reply}' to agent question should be skipped"
        );
    }
    assert!(records.is_empty());

    // A clear, standalone new directive is STILL captured even when the agent ended with a question.
    let fresh = IngressCapture {
        text: "Add an obvious back/close button to Quick Chat".to_string(),
        session: "builder-agent".to_string(),
        owner_name: "Builder Agent".to_string(),
        message_id: "q-fresh-1".to_string(),
        timestamp_ms: t0 + 1_000,
        is_human_user: true,
        last_agent_message_was_question: true,
    };
    assert!(matches!(
        capture_into_records(&mut records, &fresh),
        CaptureOutcome::Created(_)
    ));
}

#[test]
fn delete_record_removes_tracked_intention_cleanly() {
    let mut records = vec![
        TrackedIntentionRecord {
            id: "int-keep11".to_string(),
            title: "Keep me".to_string(),
            status: "captured".to_string(),
            ..TrackedIntentionRecord::default()
        },
        TrackedIntentionRecord {
            id: "int-f4efb93b52a2".to_string(),
            title: "huh".to_string(),
            status: "captured".to_string(),
            ..TrackedIntentionRecord::default()
        },
    ];

    let Ok(removed) = delete_record(&mut records, "INT-F4EFB93B52A2") else {
        panic!("expected case-insensitive delete to succeed");
    };
    assert_eq!(removed, "int-f4efb93b52a2");
    assert_eq!(records.len(), 1);
    assert_eq!(records[0].id, "int-keep11");

    let Err(missing) = delete_record(&mut records, "int-f4efb93b52a2") else {
        panic!("deleting already-removed intention should return NOT_FOUND");
    };
    assert_eq!(missing.kind(), ErrorKind::NotFound);

    let Err(invalid) = delete_record(&mut records, "../bad") else {
        panic!("invalid id should return BAD_REQUEST");
    };
    assert_eq!(invalid.kind(), ErrorKind::BadRequest);
}

#[test]
fn rejects_socratic_explanatory_study_replies_while_keeping_real_directives() {
    let socratic_false_positives = [
        "so the practical consequence would be that if i want to find the people who are not coming, their names arent ranked first",
        "well you have to multiply the vector score by an appropriate amount to balance out the BM25 standard.",
        "well, you need to calculate the delta, the least difference between all axis. so you need to calculate citys A X, with city B X, and also Y vs city B y, and then do that 1024 times, and then do that 500 million times",
        "right, so thats why we need to put the header in there.",
        "aha! because we need to be able to associate the content of the same context due to overlap, but we cant guarantee due to arbitrary length that other tickets wont end up on other tickets. so we are using the header to... idk... tell it that its a different context... and then programmatically discard due to like a special YAML format or something?",
        "hmm... so you embed the users questions with QWEN... so it translates his words into vectors, and it has to be compared to auto tasks that was embedded into vectors.. and we need to figure out if they match. i would be really surprised if there would be a match. i think the search would fail.",
        "so basically when you query the index, you need to normalize both scores first.",
    ];
    for text in socratic_false_positives {
        assert!(
            !qualifies_as_intention(text, true),
            "Socratic reply (after question) MUST be rejected: '{text}'"
        );
        assert!(
            !qualifies_as_intention(text, false),
            "Socratic explanatory prose MUST be rejected: '{text}'"
        );
    }

    let real_directives = [
        "i will answer the question. but i just want you to remember till later that im curious why we use different embedding models across our projects. lets come back to that later tho",
        "Ticket sync: Wrong. Check the repo on GitHub for Acme Corp. Alex has been responsible for this.",
        "i think each word gets their own embedding? maybe we can have a sub agent do research while you are socrates. Btw: Rename yourself to socrates with appropriate profile pic.",
        "ask Aquarius about the FINN annonse of our position. Generate 10 interview questions for the role",
        "Can we allow up to 6 menu items visible in the bar??",
    ];
    for text in real_directives {
        assert!(
            qualifies_as_intention(text, true),
            "real directive (after question) MUST still qualify: '{text}'"
        );
        assert!(
            qualifies_as_intention(text, false),
            "real directive MUST qualify: '{text}'"
        );
    }
}

#[test]
fn capture_batch_skips_disk_io_when_no_messages_qualify_and_captures_when_actionable() {
    let dir = TestDir::new("batch-prefilter");
    let items_path = dir.path().join(ITEMS_FILE);

    // Trivial & non-actionable prompts must not even create items.json on disk.
    capture_batch_at(
            dir.path(),
            &[
                IngressCapture {
                    text: "ok thanks".to_string(),
                    session: "alpha".to_string(),
                    owner_name: "Alpha".to_string(),
                    message_id: "m-1".to_string(),
                    timestamp_ms: 1_700_000_000_000,
                    is_human_user: true,
                    last_agent_message_was_question: false,
                },
                IngressCapture {
                    text: "well you have to multiply the vector score by an appropriate amount to balance out the BM25 standard.".to_string(),
                    session: "alpha".to_string(),
                    owner_name: "Alpha".to_string(),
                    message_id: "m-2".to_string(),
                    timestamp_ms: 1_700_000_001_000,
                    is_human_user: true,
                    last_agent_message_was_question: false,
                },
            ],
        );
    assert!(
        !items_path.exists(),
        "non-actionable batch must write no items.json"
    );

    // Actionable prompt writes items.json once and deduplicates on repeat.
    let actionable = IngressCapture {
        text: "Fix the terminal crash when opening from More menu".to_string(),
        session: "alpha".to_string(),
        owner_name: "Alpha".to_string(),
        message_id: "m-3".to_string(),
        timestamp_ms: 1_700_000_002_000,
        is_human_user: true,
        last_agent_message_was_question: false,
    };
    capture_batch_at(dir.path(), std::slice::from_ref(&actionable));
    assert!(
        items_path.exists(),
        "actionable batch should write items.json"
    );
    let loaded = load_tracked_records(dir.path(), 1_700_000_003_000);
    assert_eq!(loaded.len(), 1);
    assert_eq!(loaded[0].status, "captured");
    assert_eq!(loaded[0].status_history[0].actor, "intentions-observer");

    capture_batch_at(dir.path(), &[actionable]);
    let after_dup = load_tracked_records(dir.path(), 1_700_000_004_000);
    assert_eq!(after_dup.len(), 1);
    assert_eq!(after_dup[0].prompt_entries.len(), 1);
}
