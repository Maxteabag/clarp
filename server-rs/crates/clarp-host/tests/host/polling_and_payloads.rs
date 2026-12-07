//! Idle polling elimination, keeper-receipt pruning, and bounded HTTP payloads
//! for `/artifacts`, `/agents/snapshot`, and `/intentions`.

use super::*;

fn has_thread_named(pid: u32, expected: &str) -> bool {
    let Ok(entries) = std::fs::read_dir(format!("/proc/{pid}/task")) else {
        return false;
    };
    entries.flatten().any(|entry| {
        std::fs::read_to_string(entry.path().join("comm"))
            .map(|comm| comm.trim() == expected)
            .unwrap_or(false)
    })
}

#[test]
fn explain_and_janitors_wake_promptly_and_skip_unused_lane_pressure_thread() {
    let place = Place::new("polling-wakeup");
    let (fake_codex, _) = explaining_model(&place);
    let host = place.start_in(
        "",
        &[],
        &[("CLARP_CODEX_PROGRAM", fake_codex.to_str().unwrap())],
    );

    // No chat lanes are enabled, so no dedicated lane-pressure OS thread is spawned.
    assert!(
        !has_thread_named(host.process.id(), "lane-pressure"),
        "lane-pressure thread should not run when all chat lanes are disabled"
    );

    // Enable tool explanations and the tool-explainer janitor on a default-interval Host
    // (no fast polling flag); verify the event-driven Notify wakes explain immediately.
    let agent = host.new_agent("Wake");
    assert_eq!(
        host.ask(
            "POST",
            "/tool-explanations/settings",
            Some(&json!({ "enabled": true, "detail_level": 2 })),
        )
        .0,
        200
    );
    let explainer = host.get("/janitors/clarp-tool-explainer")["janitor"].clone();
    assert_eq!(
        host.ask(
            "POST",
            "/janitors/clarp-tool-explainer/enabled",
            Some(&json!({
                "expected_revision": explainer["revision"],
                "enabled": true,
            })),
        )
        .0,
        200
    );
    let ask = || {
        host.post(
            "/tool-explanations",
            json!({
                "session": agent,
                "detail_level": 2,
                "items": [{
                    "id": "wake-item",
                    "activity": { "name": "Bash", "command": "custom_wakeup_probe --fast" }
                }]
            }),
        )
    };
    let first = ask();
    assert_eq!(first["items"][0]["status"], "pending", "{first}");
    wait_for("event-driven explain wakeup to answer promptly", || {
        ask()["items"][0]["status"] == "ready"
    });
    assert_eq!(ask()["items"][0]["text"], "Runs custom_wakeup_probe.");

    // Enabling a janitor wakes the janitor runner via Notify without waiting for IDLE_CAP (120s).
    let quota = host.get("/janitors/clarp-quota-monitor")["janitor"].clone();
    assert_eq!(
        host.ask(
            "POST",
            "/janitors/clarp-quota-monitor/enabled",
            Some(&json!({
                "expected_revision": quota["revision"],
                "enabled": true,
            })),
        )
        .0,
        200
    );
    wait_for("quota-monitor janitor wakes promptly on enable", || {
        host.get("/janitors/clarp-quota-monitor/runs?limit=5")["runs"]
            .as_array()
            .is_some_and(|runs| !runs.is_empty())
    });
}

#[test]
fn keeper_receipts_pruning_caps_total_and_expired_rows_in_fleet_db() {
    let place = Place::new("keeper-receipts-cap");
    // Bootstrap fleet.db, then stop and seed 650 keeper-receipts across multiple goals.
    drop(place.start());
    let now_ms = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_millis() as i64;
    let eight_days_ms = 8 * 86_400_000_i64;
    for i in 0..50 {
        let id = format!("expired-run-{i}:old-plan");
        keep_record(
            &place,
            "keeper-receipts",
            &id,
            &json!({
                "receipt_id": id,
                "run_id": format!("expired-run-{i}"),
                "plan_id": "old-plan",
                "outcome": "updated",
                "created_at": now_ms - eight_days_ms - i,
            }),
        );
    }
    for g in 0..6 {
        let plan_id = format!("recent-plan-{g}");
        for i in 0..100 {
            let id = format!("run-{g}-{i:03}:{plan_id}");
            keep_record(
                &place,
                "keeper-receipts",
                &id,
                &json!({
                    "receipt_id": id,
                    "run_id": format!("run-{g}-{i:03}"),
                    "plan_id": plan_id,
                    "outcome": "updated",
                    "created_at": now_ms - 600_000 + (g * 100 + i),
                }),
            );
        }
    }
    assert_eq!(kept_records(&place, "keeper-receipts").len(), 650);

    let host = place.start();
    // Querying receipts triggers Desk::held() load + retention sweep.
    let loaded = goal(&host, &place.root, &["receipts", "recent-plan-5", "20"]);
    assert_eq!(loaded.as_array().unwrap().len(), 20, "{loaded}");
    let expired = goal(&host, &place.root, &["receipts", "old-plan", "20"]);
    assert_eq!(expired.as_array().unwrap().len(), 0, "{expired}");
    drop(host);

    let remaining = kept_records(&place, "keeper-receipts");
    assert_eq!(
        remaining.len(),
        500,
        "keeper-receipts should be pruned to global cap of 500"
    );
    assert!(
        !remaining.keys().any(|k| k.starts_with("expired-run-")),
        "expired receipts older than 7 days must be removed"
    );
    assert!(
        !remaining.keys().any(|k| k.starts_with("run-0-")),
        "oldest recent receipts above global 500 cap must be evicted"
    );
}

#[test]
fn artifacts_list_slims_bulky_rows_while_detail_and_full_preserve_everything() {
    let place = Place::new("artifacts-slim");
    let host = place.start();
    let session = host.new_agent("Slim");

    // 1. Bulky HTML report (> 4 KB)
    let big_html = format!(
        "<!doctype html><html><body>{}</body></html>",
        "H".repeat(12_000)
    );
    let (status, _) = host.ask(
        "POST",
        "/artifacts",
        Some(&json!({
            "session": session,
            "artifact_id": "big-report",
            "type": "html_form",
            "title": "Large HTML Report",
            "summary": "Short summary",
            "payload": {
                "content": big_html,
                "read_only": true,
                "version": "1",
            },
        })),
    );
    assert_eq!(status, 201);

    // 2. Bulky markdown document (> 16 KB)
    let big_doc = "D".repeat(32_000);
    let (status, _) = host.ask(
        "POST",
        "/artifacts",
        Some(&json!({
            "session": session,
            "artifact_id": "big-doc",
            "type": "document",
            "title": "Large Document",
            "summary": "Doc summary",
            "payload": { "content": big_doc },
        })),
    );
    assert_eq!(status, 201);

    // 3. Bulky durable goal plan with steps, evidence, document, subgoal, and > 5 history entries
    let long_outcome = format!("Ship slim artifacts {}", "O".repeat(260));
    let long_limits = format!("Keep detail full {}", "L".repeat(260));
    let long_evidence = "E".repeat(4_000);
    let long_progress = "P".repeat(4_000);
    let long_detail = "X".repeat(1_200);
    let long_step_title = format!("Step two {}", "T".repeat(200));
    let items = json!([
        { "id": "step-1", "title": "Step one" },
        { "id": "step-2", "title": long_step_title },
        { "id": "step-3", "title": "Step three" },
    ])
    .to_string();
    let commitment = json!({
        "outcome": long_outcome,
        "criteria": ["List stays small"],
        "limits": long_limits,
    })
    .to_string();
    let plan = goal(
        &host,
        &place.root,
        &[
            "create",
            &session,
            "slim-plan",
            "Bulky Plan",
            &items,
            &commitment,
        ],
    );
    let plan_id = plan["plan_id"].as_str().unwrap().to_string();
    let mut rev = 0_u64;
    goal(
        &host,
        &place.root,
        &[
            "step",
            &plan_id,
            &rev.to_string(),
            "step-1",
            "completed",
            &long_detail,
        ],
    );
    rev += 1;
    let note = json!({
        "name": "working-notes.md",
        "format": "markdown",
        "content": "# Notes\nDetailed working context.",
        "document_revision": 0,
        "reason": "Initial findings",
    })
    .to_string();
    goal(
        &host,
        &place.root,
        &["document", &plan_id, &rev.to_string(), &note],
    );
    rev += 1;
    let subgoal = json!({
        "subgoal_id": "sg-1",
        "title": "Subgoal one",
        "intent": "Verify subgoals are omitted in list view",
    })
    .to_string();
    goal(&host, &place.root, &["subgoal", &plan_id, "add", &subgoal]);
    for step in 0..6 {
        let checkpoint = json!({
            "progress": format!("Progress step {step} {long_progress}"),
            "next_work": format!("Next step {}", step + 1),
            "evidence": { "criterion-1": long_evidence },
        })
        .to_string();
        goal(
            &host,
            &place.root,
            &["checkpoint", &plan_id, &rev.to_string(), &checkpoint],
        );
        rev += 1;
    }

    // Default GET /artifacts list slims all 3 bulky artifacts.
    let listed = host.get(&format!("/artifacts?session={session}"))["artifacts"]
        .as_array()
        .unwrap()
        .clone();
    assert_eq!(listed.len(), 3);

    let report_row = listed
        .iter()
        .find(|row| row["artifact_id"] == "big-report")
        .unwrap();
    assert!(
        report_row.get("content").is_none(),
        "bulky html_form must omit content in list view: {report_row}"
    );
    assert!(
        report_row["payload"].get("content").is_none(),
        "bulky html_form must not duplicate content in payload: {report_row}"
    );
    let omitted = &report_row["content_omitted"];
    assert_eq!(omitted["bytes"], big_html.len());
    assert!(
        omitted["sha256"]
            .as_str()
            .is_some_and(|s| s.starts_with("c1:") && s.len() == 67),
        "content_omitted sha256 must match iOS c1:<64 hex> contract: {omitted}"
    );

    let doc_row = listed
        .iter()
        .find(|row| row["artifact_id"] == "big-doc")
        .unwrap();
    assert!(
        doc_row["payload"].get("content").is_none(),
        "duplicate payload.content > 4 KB must be omitted in list view: {doc_row}"
    );
    let doc_content = doc_row["content"].as_str().unwrap();
    assert!(
        doc_content.len() < big_doc.len(),
        "huge document content must be capped in list view"
    );

    let plan_row = listed.iter().find(|row| row["type"] == "plan").unwrap();
    let slim_plan = &plan_row["plan"];
    let slim_goal = &slim_plan["goal"];
    assert!(
        slim_goal.get("history").is_none(),
        "bulky plan history must be omitted in list view: {plan_row}"
    );
    let hist_omitted = &slim_goal["history_omitted"];
    assert!(
        hist_omitted["count"].as_u64().is_some_and(|n| n >= 7),
        "{hist_omitted}"
    );
    assert!(
        hist_omitted["digest"]
            .as_str()
            .is_some_and(|s| s.starts_with("h1:") && s.len() == 67),
        "history_omitted digest must match iOS h1:<64 hex> contract: {hist_omitted}"
    );
    for omitted_key in [
        "subgoals",
        "ledger",
        "updater",
        "counts",
        "agent_id",
        "session",
        "recovery_enabled",
        "completion_verified",
    ] {
        assert!(
            slim_plan.get(omitted_key).is_none(),
            "slimmed plan must omit {omitted_key}: {slim_plan}"
        );
    }
    for omitted_goal_key in ["documents", "updater", "checkpoint", "native_session_id"] {
        assert!(
            slim_goal.get(omitted_goal_key).is_none(),
            "slimmed goal must omit {omitted_goal_key}: {slim_goal}"
        );
    }
    // Required iOS DurableTaskGoal fields stay present and decode-safe.
    assert_eq!(slim_goal["criteria"], json!([]));
    assert_eq!(slim_goal["limits"], "");
    let slim_outcome = slim_goal["outcome"].as_str().unwrap();
    assert!(
        slim_outcome.chars().count() <= 121 && slim_outcome.ends_with('…'),
        "long outcome should be truncated cleanly: {slim_outcome}"
    );
    assert!(slim_goal["continuation"]["state"].is_string());
    assert!(slim_goal["continuation"]["reason"].is_string());
    // All items stay present so iOS/Android/Desktop accomplishedCount stays exact.
    let slim_items = slim_plan["items"].as_array().unwrap();
    assert_eq!(slim_items.len(), 3);
    assert_eq!(slim_items[0]["status"], "completed");
    assert_eq!(slim_items[0]["detail"], "");
    assert!(slim_items[0].get("plan_id").is_none());
    for required_item_key in [
        "item_id",
        "position",
        "title",
        "detail",
        "status",
        "created_at",
        "active_ms",
        "elapsed_ms",
        "subtasks",
    ] {
        assert!(
            slim_items[0].get(required_item_key).is_some(),
            "slimmed plan item must keep iOS required key {required_item_key}: {}",
            slim_items[0]
        );
    }
    let clipped_title = slim_items[1]["title"].as_str().unwrap();
    assert!(
        clipped_title.chars().count() <= 121 && clipped_title.ends_with('…'),
        "long item title should be clipped cleanly: {clipped_title}"
    );

    // GET /artifacts/{id} detail preserves 100% of content, history, criteria, checkpoint, docs, subgoals, and item details!
    let full_report = host.get("/artifacts/big-report")["artifact"].clone();
    assert_eq!(full_report["content"], big_html);
    assert!(full_report.get("content_omitted").is_none());

    let full_doc = host.get("/artifacts/big-doc")["artifact"].clone();
    assert_eq!(full_doc["content"], big_doc);

    let plan_artifact_id = plan_row["artifact_id"].as_str().unwrap();
    let full_plan = host.get(&format!("/artifacts/{plan_artifact_id}"))["artifact"].clone();
    assert!(
        full_plan["plan"]["goal"]["history"]
            .as_array()
            .is_some_and(|h| h.len() >= 7),
        "{full_plan}"
    );
    assert!(full_plan["plan"]["goal"].get("history_omitted").is_none());
    assert_eq!(full_plan["plan"]["goal"]["outcome"], long_outcome);
    assert_eq!(full_plan["plan"]["goal"]["limits"], long_limits);
    assert_eq!(
        full_plan["plan"]["goal"]["criteria"][0]["evidence"],
        long_evidence
    );
    assert!(full_plan["plan"]["goal"]["checkpoint"].is_object());
    assert_eq!(
        full_plan["plan"]["goal"]["documents"][0]["name"],
        "working-notes.md"
    );
    assert_eq!(full_plan["plan"]["subgoals"][0]["subgoal_id"], "sg-1");
    assert_eq!(full_plan["plan"]["items"][0]["detail"], long_detail);

    let slim_plan_bytes = serde_json::to_vec(slim_plan).unwrap().len();
    let full_plan_bytes = serde_json::to_vec(&full_plan["plan"]).unwrap().len();
    assert!(
        slim_plan_bytes * 4 < full_plan_bytes,
        "slimmed plan ({slim_plan_bytes} B) should be <25% of full plan ({full_plan_bytes} B)"
    );

    // GET /artifacts?full=true preserves complete payloads and full plans in list view too.
    let full_list = host.get(&format!("/artifacts?session={session}&full=true"))["artifacts"]
        .as_array()
        .unwrap()
        .clone();
    let full_list_report = full_list
        .iter()
        .find(|row| row["artifact_id"] == "big-report")
        .unwrap();
    assert_eq!(full_list_report["content"], big_html);
    let full_list_doc = full_list
        .iter()
        .find(|row| row["artifact_id"] == "big-doc")
        .unwrap();
    assert_eq!(full_list_doc["content"], big_doc);
    let full_list_plan = full_list.iter().find(|row| row["type"] == "plan").unwrap();
    assert_eq!(
        full_list_plan["plan"]["goal"]["criteria"][0]["evidence"],
        long_evidence
    );
    assert_eq!(full_list_plan["plan"]["items"][0]["detail"], long_detail);
    assert!(
        full_list_plan["plan"]["goal"]
            .get("history_omitted")
            .is_none()
    );
}

#[test]
fn agents_snapshot_slims_archived_rows_and_honors_include_archived_false() {
    let place = Place::new("snapshot-slim");
    let host = place.start();
    let active = host.new_agent("ActiveOne");
    let archived = host.new_agent("ArchivedOne");

    assert_eq!(
        host.post(
            "/agent-archive",
            json!({ "session": archived, "archived": true }),
        )["archived"],
        true
    );

    // Default snapshot includes both, with slimmed archived row and full active row.
    let snap = host.get("/agents/snapshot");
    let agents = snap["agents"].as_array().unwrap();
    let active_row = agents.iter().find(|a| a["session"] == active).unwrap();
    let archived_row = agents.iter().find(|a| a["session"] == archived).unwrap();

    // Active row keeps required + live-only fields and omits absent optional fields.
    for key in [
        "agent_id",
        "session",
        "persona",
        "cwd",
        "busy",
        "is_janitor",
        "last_compaction",
        "moved",
        "activity",
        "availability",
        "interaction_capabilities",
        "background_jobs",
        "schedules",
        "live_activity",
    ] {
        assert!(
            active_row.get(key).is_some(),
            "active row must keep {key}: {active_row}"
        );
    }
    for omitted_null_key in [
        "avatar_generation_status",
        "archived_at",
        "archived_by",
        "parent_agent_id",
        "helper_state",
        "goal",
        "last_message_preview",
        "status_text",
        "stalled_since",
        "stalled_action",
        "coordination_override",
        "working_audience",
        "working_with",
        "backend_quota",
        "transit",
        "team_ids",
    ] {
        assert!(
            active_row.get(omitted_null_key).is_none(),
            "active row should omit absent/empty optional field {omitted_null_key}: {active_row}"
        );
    }
    // Nested WireActivity omits empty/null optional fields on idle rows.
    for omitted_act_key in [
        "tool",
        "file_path",
        "call_id",
        "started_at_ms",
        "turn_started_ms",
        "stalled_since",
        "stalled_action",
    ] {
        assert!(
            active_row["activity"].get(omitted_act_key).is_none(),
            "idle activity should omit empty/null {omitted_act_key}: {}",
            active_row["activity"]
        );
    }

    // Archived row keeps required identity/display fields and omits live-only + default fields.
    for key in [
        "agent_id",
        "session",
        "persona",
        "cwd",
        "archived_at",
        "is_janitor",
    ] {
        assert!(
            archived_row.get(key).is_some(),
            "archived row must keep required field {key}: {archived_row}"
        );
    }
    for key in [
        "activity",
        "live_activity",
        "availability",
        "interaction_capabilities",
        "background_jobs",
        "backend_quota",
        "schedules",
        "transit",
        "voice_profile",
        "last_completed_message",
        "model_avatar_url",
        "avatar_symbol",
        "mcp_servers",
        "turn_started_at",
        "last_turn_end",
        "queued_turn_count",
        "queued_turn_revision",
        "queue_paused",
        "compacting",
        "busy",
        "focused",
        "heartbeat_enabled",
        "conversation_fork",
        "live_call_available",
        "last_compaction",
        "moved",
    ] {
        assert!(
            archived_row.get(key).is_none(),
            "archived row should omit live-only/default field {key}: {archived_row}"
        );
    }

    let active_bytes = serde_json::to_vec(active_row).unwrap().len();
    let archived_bytes = serde_json::to_vec(archived_row).unwrap().len();
    assert!(
        archived_bytes < active_bytes,
        "archived row ({archived_bytes} B) should be smaller than active row ({active_bytes} B)"
    );

    // GET /agents/archived returns the same slimmed archived row.
    let archived_page = host.get("/agents/archived");
    assert_eq!(&archived_page["agents"][0], archived_row);

    // Both ?include_archived=false and ?include_archived=0 omit archived rows and report count.
    for query in ["?include_archived=false", "?include_archived=0"] {
        let filtered = host.get(&format!("/agents/snapshot{query}"));
        let rows = filtered["agents"].as_array().unwrap();
        assert!(rows.iter().any(|a| a["session"] == active), "{query}");
        assert!(
            !rows.iter().any(|a| a["session"] == archived),
            "{query} must omit archived agent"
        );
        assert_eq!(filtered["archived_count"], 1, "{query}");
    }
}

#[test]
fn intentions_bounds_uncaptured_activity_and_supports_include_uncaptured_false() {
    let place = Place::new("intentions-bound");
    let host = place.start();
    let session = host.new_agent("Planner");

    // Seed 30 unlinked plans with long titles.
    let commitment = json!({
        "outcome": "Bounded intentions",
        "criteria": ["Capped cleanly"],
        "limits": "No huge payloads",
    })
    .to_string();
    for i in 0..30 {
        let slug = format!("unlinked-{i:02}");
        let long_title = format!("Goal {i:02} {}", "T".repeat(260));
        goal(
            &host,
            &place.root,
            &["create", &session, &slug, &long_title, "[]", &commitment],
        );
    }

    let default_resp = host.get("/intentions");
    let uncaptured = default_resp["uncaptured_activity"].as_array().unwrap();
    assert_eq!(
        uncaptured.len(),
        25,
        "uncaptured_activity must be capped at 25 rows"
    );
    assert_eq!(
        default_resp["summary"]["uncaptured_count"], 30,
        "summary.uncaptured_count should still report total count"
    );
    for item in uncaptured {
        let title = item["title"].as_str().unwrap();
        assert!(
            title.chars().count() <= 201,
            "uncaptured title should be truncated (got {} chars)",
            title.chars().count()
        );
        assert!(
            title.ends_with('…'),
            "truncated title should end with ellipsis"
        );
    }

    for query in ["?include_uncaptured=false", "?include_uncaptured=0"] {
        let slim = host.get(&format!("/intentions{query}"));
        assert_eq!(
            slim["uncaptured_activity"].as_array().unwrap().len(),
            0,
            "{query} must omit uncaptured_activity rows"
        );
        assert_eq!(slim["summary"]["uncaptured_count"], 30, "{query}");
    }
}

fn raw_get(
    host: &Host,
    token: &str,
    path: &str,
    extra_headers: &[(&str, &str)],
) -> (u16, Option<String>, Vec<u8>) {
    let mut stream = TcpStream::connect(&host.address).unwrap();
    stream
        .set_read_timeout(Some(Duration::from_secs(20)))
        .unwrap();
    let mut req = format!("GET {path} HTTP/1.1\r\nHost: test\r\nConnection: close\r\n");
    if !token.is_empty() {
        req.push_str(&format!("Authorization: Bearer {token}\r\n"));
    }
    for (name, value) in extra_headers {
        req.push_str(&format!("{name}: {value}\r\n"));
    }
    req.push_str("\r\n");
    stream.write_all(req.as_bytes()).unwrap();
    let mut raw = Vec::new();
    stream.read_to_end(&mut raw).unwrap();
    let split = raw
        .windows(4)
        .position(|w| w == b"\r\n\r\n")
        .unwrap_or(raw.len());
    let head = std::str::from_utf8(&raw[..split]).unwrap();
    let body = if split + 4 <= raw.len() {
        raw[split + 4..].to_vec()
    } else {
        Vec::new()
    };
    let status = head
        .split_whitespace()
        .nth(1)
        .and_then(|code| code.parse::<u16>().ok())
        .unwrap_or_else(|| panic!("no status in: {head}"));
    let etag = head.lines().skip(1).find_map(|line| {
        let (name, value) = line.split_once(':')?;
        name.trim()
            .eq_ignore_ascii_case("etag")
            .then(|| value.trim().to_string())
    });
    (status, etag, body)
}

#[test]
fn hot_path_snapshot_and_artifacts_cache_serve_identical_hits_invalidate_and_isolate_privacy() {
    let place = Place::new("hotpath-cache-privacy");
    let token = "owner-hotpath-secret";
    let host = place.start_in(token, &[], &[]);
    let active = host.new_agent("Alpha");
    let other = host.new_agent("Beta");
    let archived = host.new_agent("Gamma");

    assert_eq!(
        host.post(
            "/agent-archive",
            json!({ "session": archived, "archived": true }),
        )["archived"],
        true
    );
    assert_eq!(
        host.ask(
            "POST",
            "/artifacts",
            Some(&json!({
                "session": active,
                "artifact_id": "alpha-doc-1",
                "type": "document",
                "title": "Alpha Doc 1",
                "summary": "Initial artifact",
                "payload": { "content": "Hello alpha" },
            })),
        )
        .0,
        201
    );

    // 1. GET /agents/snapshot: non-304 repeat returns byte-identical body + identical ETag;
    //    If-None-Match returns 304 with empty body.
    let (s1, tag1, body1) = raw_get(&host, token, "/agents/snapshot", &[]);
    assert_eq!(s1, 200);
    let tag1 = tag1.expect("snapshot must carry ETag");
    let (s2, tag2, body2) = raw_get(&host, token, "/agents/snapshot", &[]);
    assert_eq!(s2, 200);
    assert_eq!(tag2.as_deref(), Some(tag1.as_str()));
    assert_eq!(
        body2, body1,
        "repeat non-304 snapshot must be byte-identical"
    );
    let (s304, tag304, body304) = raw_get(
        &host,
        token,
        "/agents/snapshot",
        &[("If-None-Match", tag1.as_str())],
    );
    assert_eq!(s304, 304);
    assert_eq!(tag304.as_deref(), Some(tag1.as_str()));
    assert!(body304.is_empty());

    // 2. ?include_archived=false gets its own cache slot & ETag and stays byte-identical on repeat.
    let (sf1, tag_f1, body_f1) =
        raw_get(&host, token, "/agents/snapshot?include_archived=false", &[]);
    assert_eq!(sf1, 200);
    let tag_f1 = tag_f1.expect("filtered snapshot must carry ETag");
    assert_ne!(tag_f1, tag1);
    let (sf2, tag_f2, body_f2) =
        raw_get(&host, token, "/agents/snapshot?include_archived=false", &[]);
    assert_eq!(sf2, 200);
    assert_eq!(tag_f2.as_deref(), Some(tag_f1.as_str()));
    assert_eq!(body_f2, body_f1);

    // 3. Privacy scope isolation: limited device and tools token never share owner's cache or ETag.
    let (limited_token, _dev_id) = pair(&host, "LimitedCachePhone", "limited");
    let (sl1, tag_l1, body_l1) = raw_get(&host, &limited_token, "/agents/snapshot", &[]);
    assert_eq!(sl1, 200);
    let tag_l1 = tag_l1.expect("limited snapshot must carry its own ETag");
    assert_ne!(tag_l1, tag1, "limited scope must never share owner ETag");
    // Sending owner's ETag as limited device must NOT return 304.
    let (sl_cross, _, _) = raw_get(
        &host,
        &limited_token,
        "/agents/snapshot",
        &[("If-None-Match", tag1.as_str())],
    );
    assert_eq!(sl_cross, 200);
    let (sl2, tag_l2, body_l2) = raw_get(&host, &limited_token, "/agents/snapshot", &[]);
    assert_eq!(sl2, 200);
    assert_eq!(tag_l2.as_deref(), Some(tag_l1.as_str()));
    assert_eq!(body_l2, body_l1);

    let tools_token = clarp_host::tool_token(token);
    let (st1, tag_t1, body_t1) = raw_get(&host, &tools_token, "/agents/snapshot", &[]);
    assert_eq!(st1, 200);
    let tag_t1 = tag_t1.expect("tools snapshot must carry its own ETag");
    assert_ne!(tag_t1, tag1, "tools scope must never share owner ETag");
    assert_ne!(tag_t1, tag_l1, "tools scope must never share limited ETag");
    let (st2, tag_t2, body_t2) = raw_get(&host, &tools_token, "/agents/snapshot", &[]);
    assert_eq!(st2, 200);
    assert_eq!(tag_t2.as_deref(), Some(tag_t1.as_str()));
    assert_eq!(body_t2, body_t1);
    let (st304, _, body_t304) = raw_get(
        &host,
        &tools_token,
        "/agents/snapshot",
        &[("If-None-Match", tag_t1.as_str())],
    );
    assert_eq!(st304, 304);
    assert!(body_t304.is_empty());

    // 4. Snapshot mutation immediately invalidates owner and non-owner caches (zero stale data).
    let fresh = host.new_agent("Delta");
    let (sm, tag_m, body_m) = raw_get(
        &host,
        token,
        "/agents/snapshot",
        &[("If-None-Match", tag1.as_str())],
    );
    assert_eq!(sm, 200);
    assert_ne!(tag_m.as_deref(), Some(tag1.as_str()));
    let snap_after: Value = serde_json::from_slice(&body_m).unwrap();
    assert!(
        snap_after["agents"]
            .as_array()
            .unwrap()
            .iter()
            .any(|a| a["session"] == fresh),
        "new agent must appear immediately after mutation"
    );
    let (smt, tag_mt, body_mt) = raw_get(
        &host,
        &tools_token,
        "/agents/snapshot",
        &[("If-None-Match", tag_t1.as_str())],
    );
    assert_eq!(smt, 200);
    assert_ne!(tag_mt.as_deref(), Some(tag_t1.as_str()));
    let tools_after: Value = serde_json::from_slice(&body_mt).unwrap();
    assert!(
        tools_after["agents"]
            .as_array()
            .unwrap()
            .iter()
            .any(|a| a["session"] == fresh),
        "non-owner scoped snapshot cache must invalidate immediately on mutation"
    );

    // 5. GET /artifacts?limit=200 & scoped GET /artifacts?session=...:
    //    byte-identical hits, ETag 304, scoped isolation across unrelated agent writes, and
    //    immediate invalidation on mutation + privacy scope isolation.
    let (a1, atag1, abody1) = raw_get(&host, token, "/artifacts?limit=200", &[]);
    assert_eq!(a1, 200);
    let atag1 = atag1.expect("artifacts must carry ETag");
    let (a2, atag2, abody2) = raw_get(&host, token, "/artifacts?limit=200", &[]);
    assert_eq!(a2, 200);
    assert_eq!(atag2.as_deref(), Some(atag1.as_str()));
    assert_eq!(abody2, abody1);
    let (a304, _, abody304) = raw_get(
        &host,
        token,
        "/artifacts?limit=200",
        &[("If-None-Match", atag1.as_str())],
    );
    assert_eq!(a304, 304);
    assert!(abody304.is_empty());

    // Limited device gets its own artifacts cache entry & ETag (never shares owner's).
    let (al1, altag1, albody1) = raw_get(&host, &limited_token, "/artifacts?limit=200", &[]);
    assert_eq!(al1, 200);
    let altag1 = altag1.expect("limited artifacts must carry ETag");
    assert_ne!(altag1, atag1);
    let (al2, altag2, albody2) = raw_get(&host, &limited_token, "/artifacts?limit=200", &[]);
    assert_eq!(al2, 200);
    assert_eq!(altag2.as_deref(), Some(altag1.as_str()));
    assert_eq!(albody2, albody1);

    // Scoped /artifacts?session=<active>
    let scoped_path = format!("/artifacts?session={active}");
    let (sc1, sctag1, scbody1) = raw_get(&host, token, &scoped_path, &[]);
    assert_eq!(sc1, 200);
    let sctag1 = sctag1.expect("scoped artifacts must carry ETag");

    // Mutate an UNRELATED agent's artifacts: global /artifacts invalidates immediately while
    // scoped /artifacts?session=<active> remains byte-identical with the same ETag!
    assert_eq!(
        host.ask(
            "POST",
            "/artifacts",
            Some(&json!({
                "session": other,
                "artifact_id": "beta-doc-1",
                "type": "document",
                "title": "Beta Doc 1",
                "summary": "Unrelated agent artifact",
                "payload": { "content": "Hello beta" },
            })),
        )
        .0,
        201
    );
    let (am, atag_m, abody_m) = raw_get(
        &host,
        token,
        "/artifacts?limit=200",
        &[("If-None-Match", atag1.as_str())],
    );
    assert_eq!(am, 200);
    assert_ne!(atag_m.as_deref(), Some(atag1.as_str()));
    let arts_after: Value = serde_json::from_slice(&abody_m).unwrap();
    assert!(
        arts_after["artifacts"]
            .as_array()
            .unwrap()
            .iter()
            .any(|row| row["artifact_id"] == "beta-doc-1")
    );
    let (sc2, sctag2, scbody2) = raw_get(&host, token, &scoped_path, &[]);
    assert_eq!(sc2, 200);
    assert_eq!(sctag2.as_deref(), Some(sctag1.as_str()));
    assert_eq!(scbody2, scbody1);

    // Mutating <active>'s own artifacts immediately invalidates the scoped query too.
    assert_eq!(
        host.ask(
            "POST",
            "/artifacts",
            Some(&json!({
                "session": active,
                "artifact_id": "alpha-doc-2",
                "type": "document",
                "title": "Alpha Doc 2",
                "summary": "Updated artifact",
                "payload": { "content": "Hello alpha 2" },
            })),
        )
        .0,
        201
    );
    let (sc3, sctag3, scbody3) = raw_get(
        &host,
        token,
        &scoped_path,
        &[("If-None-Match", sctag1.as_str())],
    );
    assert_eq!(sc3, 200);
    assert_ne!(sctag3.as_deref(), Some(sctag1.as_str()));
    let scoped_after: Value = serde_json::from_slice(&scbody3).unwrap();
    assert!(
        scoped_after["artifacts"]
            .as_array()
            .unwrap()
            .iter()
            .any(|row| row["artifact_id"] == "alpha-doc-2")
    );
}

#[test]
fn sse_events_skip_excluded_and_disabled_modules_while_preserving_core_and_compat() {
    // Part 1: Full Host (default backward-compatible profile) with client ?exclude_modules=
    let place = Place::new("sse-exclude-query");
    let host = place.start();
    let agent = host.new_agent("VoiceCore");

    let all_stream = host.listen_at("/events");
    let filtered_stream = host.listen_at(
        "/events?exclude_modules=janitors,voice,teams,stories,dashboards,intentions,calls",
    );
    wait_for("both SSE streams receive initial agent-roster", || {
        !all_stream.lock().unwrap().is_empty() && !filtered_stream.lock().unwrap().is_empty()
    });

    // Trigger a voice module event (voice-changed), a janitor module event (janitor-changed),
    // and core events (agent creation + artifact creation).
    assert_eq!(
        host.ask(
            "POST",
            "/agent-voice",
            Some(&json!({ "session": agent, "provider": "cartesia", "voice_id": "filter-v1" })),
        )
        .0,
        200
    );
    let quota = host.get("/janitors/clarp-quota-monitor")["janitor"].clone();
    assert_eq!(
        host.ask(
            "POST",
            "/janitors/clarp-quota-monitor/enabled",
            Some(&json!({
                "expected_revision": quota["revision"],
                "enabled": true,
            })),
        )
        .0,
        200
    );
    let core_agent = host.new_agent("CoreAfter");
    assert_eq!(
        host.ask(
            "POST",
            "/artifacts",
            Some(&json!({
                "session": core_agent,
                "artifact_id": "core-art-1",
                "type": "document",
                "title": "Core Doc",
                "summary": "Core artifact",
                "payload": { "content": "Core body" },
            })),
        )
        .0,
        201
    );

    // Default /events receives BOTH optional-module events AND core events.
    wait_for(
        "unfiltered SSE stream receives voice, janitor, and core events",
        || {
            let seen = all_stream.lock().unwrap();
            let has_voice = seen
                .iter()
                .any(|e| e["type"] == "agent-roster" && e["kind"] == "voice-changed");
            let has_janitor = seen
                .iter()
                .any(|e| e["type"] == "agent-roster" && e["kind"] == "janitor-changed");
            let has_artifact = seen
                .iter()
                .any(|e| e["type"] == "artifact-updated" && e["artifact_id"] == "core-art-1");
            has_voice && has_janitor && has_artifact
        },
    );

    // Filtered /events?exclude_modules=... receives core events with intact event_ids and
    // NEVER receives the excluded voice or janitor module frames!
    wait_for("filtered SSE stream receives core artifact-updated", || {
        filtered_stream
            .lock()
            .unwrap()
            .iter()
            .any(|e| e["type"] == "artifact-updated" && e["artifact_id"] == "core-art-1")
    });
    {
        let seen = filtered_stream.lock().unwrap();
        assert!(
            !seen
                .iter()
                .any(|e| e["type"] == "agent-roster" && e["kind"] == "voice-changed"),
            "excluded voice module event must not be sent over wire: {seen:?}"
        );
        assert!(
            !seen
                .iter()
                .any(|e| e["type"] == "agent-roster" && e["kind"] == "janitor-changed"),
            "excluded janitor module event must not be sent over wire: {seen:?}"
        );
        let core_art = seen
            .iter()
            .find(|e| e["type"] == "artifact-updated" && e["artifact_id"] == "core-art-1")
            .unwrap();
        assert!(
            core_art["event_id"].as_u64().is_some_and(|id| id > 0),
            "core event must preserve Hub event_id: {core_art}"
        );
    }

    // Part 2: Host-level [modules] disable suppresses disabled-module frames even without
    // ?exclude_modules= on /events.
    let disabled_place = Place::new("sse-host-modules-disabled");
    let disabled_host = disabled_place.start_in(
        "",
        &[],
        &[(
            "CLARP_MODULES_DISABLE",
            "voice,janitors,teams,stories,dashboards,intentions,calls",
        )],
    );
    let host_agent = disabled_host.new_agent("DisabledModHost");
    let plain_stream = disabled_host.listen_at("/events");
    wait_for("plain stream on module-disabled Host connects", || {
        !plain_stream.lock().unwrap().is_empty()
    });
    assert_eq!(
        disabled_host
            .ask(
                "POST",
                "/agent-voice",
                Some(&json!({
                    "session": host_agent,
                    "provider": "cartesia",
                    "voice_id": "disabled-v1",
                })),
            )
            .0,
        200
    );
    assert_eq!(
        disabled_host
            .ask(
                "POST",
                "/artifacts",
                Some(&json!({
                    "session": host_agent,
                    "artifact_id": "core-art-2",
                    "type": "document",
                    "title": "Core Doc 2",
                    "summary": "Core artifact on lean host",
                    "payload": { "content": "Lean body" },
                })),
            )
            .0,
        201
    );
    wait_for(
        "plain stream receives core event after suppressed voice event",
        || {
            plain_stream
                .lock()
                .unwrap()
                .iter()
                .any(|e| e["type"] == "artifact-updated" && e["artifact_id"] == "core-art-2")
        },
    );
    let seen = plain_stream.lock().unwrap();
    assert!(
        !seen
            .iter()
            .any(|e| e["type"] == "agent-roster" && e["kind"] == "voice-changed"),
        "Host-disabled voice module event must not stream over /events: {seen:?}"
    );
}
