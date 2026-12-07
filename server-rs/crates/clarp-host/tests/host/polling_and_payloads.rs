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

const FAKE_EXPLAIN_CODEX: &str = r#"#!/usr/bin/env python3
import json, pathlib, sys
argv = sys.argv[1:]
out_path = None
for idx, arg in enumerate(argv):
    if arg in ("-o", "--output-last-message") and idx + 1 < len(argv):
        out_path = argv[idx + 1]
text = json.dumps({"explanations": [{"index": 0, "explanation": "Explained promptly."}]})
if out_path:
    pathlib.Path(out_path).write_text(text)
else:
    print(text)
"#;

#[test]
fn explain_and_janitors_wake_promptly_and_skip_unused_lane_pressure_thread() {
    let place = Place::new("polling-wakeup");
    let fake_codex = place.root.join("codex");
    program(&fake_codex, FAKE_EXPLAIN_CODEX);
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
    assert_eq!(ask()["items"][0]["text"], "Explained promptly.");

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

    // 3. Bulky durable goal plan (> 5 history entries)
    let commitment = json!({
        "outcome": "Ship slim artifacts",
        "criteria": ["List stays small"],
        "limits": "Keep detail full",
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
            "[]",
            &commitment,
        ],
    );
    let plan_id = plan["plan_id"].as_str().unwrap().to_string();
    for step in 0..7 {
        goal(
            &host,
            &place.root,
            &[
                "checkpoint",
                &plan_id,
                &format!("Progress step {step}"),
                &format!("Next step {}", step + 1),
            ],
        );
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
    assert!(
        plan_row["plan"]["goal"].get("history").is_none(),
        "bulky plan history must be omitted in list view: {plan_row}"
    );
    let hist_omitted = &plan_row["plan"]["goal"]["history_omitted"];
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

    // GET /artifacts/{id} detail preserves 100% of content and history!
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

    // GET /artifacts?full=true preserves complete payloads in list view too.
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

    // Active row keeps live-only fields.
    for key in [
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

    // Archived row keeps required identity/display fields and omits live-only heavy fields.
    for key in ["agent_id", "session", "persona", "cwd", "archived_at"] {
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
    ] {
        assert!(
            archived_row.get(key).is_none(),
            "archived row should omit live-only field {key}: {archived_row}"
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
