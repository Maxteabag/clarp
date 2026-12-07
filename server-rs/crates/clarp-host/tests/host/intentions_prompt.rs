use super::*;

const CLAUDE_INTENTIONS: &str = r#"#!/usr/bin/env python3
import json
import os
import pathlib
import sys

if "--version" in sys.argv:
    print("2.1.320 (Claude Code)")
    raise SystemExit(0)

root = pathlib.Path(__file__).resolve().parent
incoming = json.loads(sys.stdin.readline())
blocks = [
    block["text"]
    for block in incoming["message"]["content"]
    if block.get("type") == "text"
]
with (root / "prompts.jsonl").open("a") as lines:
    lines.write(json.dumps(blocks) + "\n")

session_id = "int-fixture-" + os.environ.get("CLARP_SESSION", "default")

def send(kind, **fields):
    print(json.dumps({"type": kind, "session_id": session_id, **fields}), flush=True)

send("system", subtype="init")
send("assistant", message={"id": "msg_1", "role": "assistant", "content": [
    {"type": "text", "text": "Noted."}
]})
send("result", subtype="success", is_error=False, result="Noted.")
"#;

fn assert_no_intention_prompt_tax(blocks: &[String]) {
    assert!(
        !blocks.iter().any(|block| {
            block.contains("[Intention captured:") || block.contains("clarp-admin intention")
        }),
        "worker prompt must pay zero intention prompt tax: {blocks:?}"
    );
}

fn put_archived_agent(place: &Place, record: &Value) {
    use clarp_ports::kv::KeyValueEngine as _;
    clarp_store_sqlite::SqliteKeyValue
        .open(&place.root.join("data/fleet.db"))
        .unwrap()
        .put(
            "agent",
            record["agent_id"].as_str().unwrap(),
            &serde_json::to_vec(record).unwrap(),
        )
        .unwrap();
}

fn count_agent_threads(pid: u32) -> usize {
    let Ok(entries) = std::fs::read_dir(format!("/proc/{pid}/task")) else {
        return 0;
    };
    entries
        .flatten()
        .filter(|entry| {
            std::fs::read_to_string(entry.path().join("comm"))
                .map(|comm| comm.starts_with("agent-"))
                .unwrap_or(false)
        })
        .count()
}

#[test]
fn default_send_captures_zero_intentions_writes_no_disk_and_injects_zero_prompt_tax() {
    let place = Place::new("intentions-default-off");
    let claude = place.root.join("claude");
    program(&claude, CLAUDE_INTENTIONS);
    let host = place.start_in(
        "",
        &[],
        &[("CLARP_CLAUDE_PROGRAM", claude.to_str().unwrap())],
    );
    let prompts = place.root.join("prompts.jsonl");
    let items_file = place.root.join("data/intentions/items.json");

    let alpha = host.post("/agents", json!({"name": "Alpha", "backend": "claude"}));
    let alpha_session = alpha["session"].as_str().unwrap().to_string();

    let actionable_1 = "Fix the terminal crash when opening from More menu";
    host.send(&alpha_session, actionable_1, "int-off-1");
    wait_for("first actionable turn to finish", || {
        std::fs::read_to_string(&prompts).is_ok_and(|lines| lines.lines().count() == 1)
            && host.state(&alpha_session) == "done"
    });

    // Second actionable turn on the primed session must emit zero `<system-reminder>` block.
    let actionable_2 = "Research AI vendor GDPR DPAs and produce a PDF report";
    host.send(&alpha_session, actionable_2, "int-off-2");
    wait_for("second actionable turn to finish", || {
        std::fs::read_to_string(&prompts).is_ok_and(|lines| lines.lines().count() == 2)
            && host.state(&alpha_session) == "done"
    });

    let raw_lines = std::fs::read_to_string(&prompts).unwrap();
    let first_blocks: Vec<String> =
        serde_json::from_str(raw_lines.lines().next().unwrap()).unwrap();
    assert_eq!(first_blocks.len(), 2, "{first_blocks:?}");
    assert!(first_blocks[0].contains(actionable_1), "{first_blocks:?}");
    assert_no_intention_prompt_tax(&first_blocks);

    let second_blocks: Vec<String> =
        serde_json::from_str(raw_lines.lines().nth(1).unwrap()).unwrap();
    assert_eq!(
        second_blocks.len(),
        1,
        "primed actionable turn must carry zero system-reminder blocks: {second_blocks:?}"
    );
    assert!(second_blocks[0].contains(actionable_2), "{second_blocks:?}");
    assert_no_intention_prompt_tax(&second_blocks);

    // Default auto_capture is off: zero captured intentions and no items.json written.
    let listed = host.get("/intentions");
    assert_eq!(listed["items"].as_array().unwrap().len(), 0, "{listed}");
    assert!(
        !items_file.exists(),
        "items.json must not be created when auto_capture is disabled"
    );
}

#[test]
fn opt_in_observer_captures_committed_turns_out_of_band_without_worker_prompt_tax() {
    let place = Place::new("intentions-observer-opt-in");
    let claude = place.root.join("claude");
    program(&claude, CLAUDE_INTENTIONS);
    let host = place.start_in(
        "",
        &[],
        &[
            ("CLARP_CLAUDE_PROGRAM", claude.to_str().unwrap()),
            ("CLARP_INTENTIONS_AUTO_CAPTURE", "1"),
        ],
    );
    let prompts = place.root.join("prompts.jsonl");

    let alpha = host.post("/agents", json!({"name": "Alpha", "backend": "claude"}));
    let alpha_session = alpha["session"].as_str().unwrap().to_string();
    let beta = host.post("/agents", json!({"name": "Beta", "backend": "claude"}));
    let beta_session = beta["session"].as_str().unwrap().to_string();

    // 1. Actionable user message is captured asynchronously out-of-band by the observer,
    //    while injecting ZERO `[Intention captured: ...]` text into Alpha's prompt or `/log`.
    let actionable = "Fix the terminal crash when opening from More menu";
    host.send(&alpha_session, actionable, "int-user-1");
    wait_for("first actionable turn to finish", || {
        std::fs::read_to_string(&prompts).is_ok_and(|lines| lines.lines().count() == 1)
            && host.state(&alpha_session) == "done"
    });
    wait_for("observer to capture alpha actionable prompt", || {
        host.get("/intentions")["items"]
            .as_array()
            .is_some_and(|items| items.len() == 1)
    });

    let captured = host.get("/intentions");
    let items = captured["items"].as_array().unwrap();
    assert_eq!(items.len(), 1, "{captured}");
    assert_eq!(items[0]["status"], "captured");
    assert_eq!(items[0]["owner_session"], alpha_session);
    assert_eq!(
        items[0]["status_history"][0]["actor"],
        "intentions-observer"
    );
    let user_int_id = items[0]["id"].as_str().unwrap().to_string();
    assert!(user_int_id.starts_with("int-"), "{user_int_id}");

    let raw_lines = std::fs::read_to_string(&prompts).unwrap();
    let first_blocks: Vec<String> =
        serde_json::from_str(raw_lines.lines().next().unwrap()).unwrap();
    assert_eq!(first_blocks.len(), 2, "{first_blocks:?}");
    assert!(first_blocks[0].contains(actionable), "{first_blocks:?}");
    assert_no_intention_prompt_tax(&first_blocks);

    let log_alpha = host.get(&format!("/log?session={alpha_session}"));
    let user_row = log_alpha["turns"]
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["role"] == "user")
        .unwrap();
    assert_eq!(user_row["text"], actionable);

    // 2. Socratic explanatory reply creates NO new intention, does not attach to Alpha's
    //    existing intention, and injects ZERO prompt tax into the primed turn.
    let socratic = "well you have to multiply the vector score by an appropriate amount to balance out the BM25 standard.";
    host.send(&alpha_session, socratic, "int-socratic-1");
    wait_for("socratic explanatory turn to finish", || {
        std::fs::read_to_string(&prompts).is_ok_and(|lines| lines.lines().count() == 2)
            && host.state(&alpha_session) == "done"
    });

    let raw_lines = std::fs::read_to_string(&prompts).unwrap();
    let second_blocks: Vec<String> =
        serde_json::from_str(raw_lines.lines().nth(1).unwrap()).unwrap();
    assert_eq!(second_blocks.len(), 1, "{second_blocks:?}");
    assert_no_intention_prompt_tax(&second_blocks);

    // 3. Actionable Oracle-delegated message (`origin: "oracle"`) is also captured out-of-band
    //    with ZERO worker prompt injection.
    let oracle_task = "Research AI vendor GDPR DPAs and produce a PDF report";
    host.post(
        "/send",
        json!({
            "session": beta_session,
            "text": oracle_task,
            "origin": "oracle",
            "client_msg_id": "int-oracle-1",
        }),
    );
    wait_for("oracle-delegated turn to finish", || {
        std::fs::read_to_string(&prompts).is_ok_and(|lines| lines.lines().count() == 3)
            && host.state(&beta_session) == "done"
    });
    wait_for("observer to capture beta oracle-delegated prompt", || {
        host.get("/intentions")["items"]
            .as_array()
            .is_some_and(|items| items.len() == 2)
    });

    let after_oracle = host.get("/intentions");
    let items = after_oracle["items"].as_array().unwrap();
    assert_eq!(items.len(), 2, "{after_oracle}");
    let alpha_item = items
        .iter()
        .find(|item| item["owner_session"] == alpha_session)
        .unwrap();
    assert_eq!(
        alpha_item["prompt_entries"].as_array().unwrap().len(),
        1,
        "socratic reply must not attach to alpha's captured intention: {after_oracle}"
    );
    let oracle_item = items
        .iter()
        .find(|item| item["owner_session"] == beta_session)
        .unwrap();
    assert_eq!(oracle_item["status"], "captured");
    assert!(oracle_item["id"].as_str().unwrap().starts_with("int-"));

    let raw_lines = std::fs::read_to_string(&prompts).unwrap();
    let third_blocks: Vec<String> =
        serde_json::from_str(raw_lines.lines().nth(2).unwrap()).unwrap();
    assert_eq!(third_blocks.len(), 2, "{third_blocks:?}");
    assert!(third_blocks[0].contains(oracle_task), "{third_blocks:?}");
    assert_no_intention_prompt_tax(&third_blocks);

    let log_beta = host.get(&format!("/log?session={beta_session}"));
    let beta_user_row = log_beta["turns"]
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["role"] == "user")
        .unwrap();
    assert_eq!(beta_user_row["text"], oracle_task);
}

#[test]
fn intentions_crud_works_and_never_wakes_dormant_archived_agents() {
    let place = Place::new("intentions-crud-dormant");
    drop(place.start());
    let work = place.root.join("work");
    std::fs::create_dir_all(&work).unwrap();

    for i in 0..30 {
        let id = format!("arch-int-{i:04}");
        put_archived_agent(
            &place,
            &json!({
                "agent_id": id,
                "session": format!("archived-int-{i:04}"),
                "persona": format!("Archived {i}"),
                "backend": "scripted",
                "cwd": work,
                "conversation_id": format!("conv-arch-int-{i:04}"),
                "created_at_ms": 1_000 + i,
                "archived_at_ms": 2_000 + i,
            }),
        );
    }

    let host = place.start();
    let pid = host.process.id();
    let active_session = host.new_agent("Active");
    let before_threads = count_agent_threads(pid);

    // Create a tracked intention via PUT /intentions/{id}.
    let (put_status, created) = host.ask(
        "PUT",
        "/intentions/int-crud-1",
        Some(&json!({
            "title": "Verify intentions CRUD without waking dormant agents",
            "status": "active",
            "owner_session": active_session,
            "checkpoint": "Started verification",
        })),
    );
    assert_eq!(put_status, 200, "{created}");
    assert_eq!(created["id"], "int-crud-1");
    assert_eq!(created["status"], "active");

    // Read via GET /intentions, GET /intentions?include_uncaptured=false, and GET /intentions/{id}.
    let listed = host.get("/intentions");
    assert_eq!(listed["items"].as_array().unwrap().len(), 1, "{listed}");
    let slim = host.get("/intentions?include_uncaptured=false");
    assert_eq!(slim["items"].as_array().unwrap().len(), 1, "{slim}");
    assert_eq!(
        slim["uncaptured_activity"].as_array().unwrap().len(),
        0,
        "{slim}"
    );
    let fetched = host.get("/intentions/int-crud-1");
    assert_eq!(
        fetched["title"],
        "Verify intentions CRUD without waking dormant agents"
    );

    // Update to done with evidence.
    let (done_status, completed) = host.ask(
        "PUT",
        "/intentions/int-crud-1",
        Some(&json!({
            "status": "done",
            "checkpoint": "Verified end-to-end",
            "evidence": [{ "kind": "note", "label": "CRUD passed", "target": "" }],
        })),
    );
    assert_eq!(done_status, 200, "{completed}");
    assert_eq!(completed["status"], "done");

    // Delete via DELETE /intentions/{id}.
    let (del_status, deleted) = host.ask("DELETE", "/intentions/int-crud-1", None);
    assert_eq!(del_status, 200, "{deleted}");
    assert_eq!(deleted["ok"], true);
    let (gone_status, _) = host.ask("GET", "/intentions/int-crud-1", None);
    assert_eq!(gone_status, 404);

    // None of the 30 dormant archived agents may have been woken by any /intentions endpoint.
    let after_threads = count_agent_threads(pid);
    assert_eq!(
        after_threads, before_threads,
        "GET/PUT/DELETE /intentions must never wake dormant archived agents"
    );
}
