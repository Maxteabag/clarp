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

#[test]
fn ingress_capture_injects_intention_reminder_without_polluting_transcript() {
    let place = Place::new("intentions-prompt");
    let claude = place.root.join("claude");
    program(&claude, CLAUDE_INTENTIONS);
    let host = place.start_in(
        "",
        &[],
        &[("CLARP_CLAUDE_PROGRAM", claude.to_str().unwrap())],
    );
    let prompts = place.root.join("prompts.jsonl");

    let alpha = host.post("/agents", json!({"name": "Alpha", "backend": "claude"}));
    let alpha_session = alpha["session"].as_str().unwrap().to_string();
    let beta = host.post("/agents", json!({"name": "Beta", "backend": "claude"}));
    let beta_session = beta["session"].as_str().unwrap().to_string();

    // 1. Actionable user message creates a captured intention and injects the reminder into
    //    the backend's `<system-reminder>` block while keeping `/log` text clean.
    let actionable = "Fix the terminal crash when opening from More menu";
    host.send(&alpha_session, actionable, "int-user-1");
    wait_for("first actionable turn to finish", || {
        std::fs::read_to_string(&prompts).is_ok_and(|lines| lines.lines().count() == 1)
            && host.state(&alpha_session) == "done"
    });

    let captured = host.get("/intentions");
    let items = captured["items"].as_array().unwrap();
    assert_eq!(items.len(), 1, "{captured}");
    assert_eq!(items[0]["status"], "captured");
    assert_eq!(items[0]["owner_session"], alpha_session);
    let user_int_id = items[0]["id"].as_str().unwrap().to_string();
    assert!(user_int_id.starts_with("int-"), "{user_int_id}");

    let raw_lines = std::fs::read_to_string(&prompts).unwrap();
    let first_blocks: Vec<String> =
        serde_json::from_str(raw_lines.lines().next().unwrap()).unwrap();
    assert_eq!(first_blocks.len(), 2, "{first_blocks:?}");
    assert!(first_blocks[0].contains(actionable), "{first_blocks:?}");
    assert!(
        !first_blocks[0].contains("[Intention captured:"),
        "user prompt block must stay clean: {first_blocks:?}"
    );
    assert!(
        first_blocks[1].contains(&format!("[Intention captured: {user_int_id}]")),
        "system reminder must carry captured intention id: {first_blocks:?}"
    );
    assert!(
        first_blocks[1].contains(&format!(
            "clarp-admin intention checkpoint {user_int_id} --status active"
        )),
        "system reminder must include intention CLI guidance: {first_blocks:?}"
    );

    let log_alpha = host.get(&format!("/log?session={alpha_session}"));
    let user_row = log_alpha["turns"]
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["role"] == "user")
        .unwrap();
    assert_eq!(user_row["text"], actionable);

    // 2. Socratic explanatory reply creates NO new intention, does not append to Alpha's
    //    existing intention, and injects NO `[Intention captured: ...]` into the turn prompt.
    let socratic = "well you have to multiply the vector score by an appropriate amount to balance out the BM25 standard.";
    host.send(&alpha_session, socratic, "int-socratic-1");
    wait_for("socratic explanatory turn to finish", || {
        std::fs::read_to_string(&prompts).is_ok_and(|lines| lines.lines().count() == 2)
            && host.state(&alpha_session) == "done"
    });

    let after_socratic = host.get("/intentions");
    let items = after_socratic["items"].as_array().unwrap();
    assert_eq!(items.len(), 1, "{after_socratic}");
    assert_eq!(
        items[0]["prompt_entries"].as_array().unwrap().len(),
        1,
        "socratic reply must not attach to existing captured intention: {after_socratic}"
    );

    let raw_lines = std::fs::read_to_string(&prompts).unwrap();
    let second_blocks: Vec<String> =
        serde_json::from_str(raw_lines.lines().nth(1).unwrap()).unwrap();
    assert_eq!(second_blocks.len(), 1, "{second_blocks:?}");
    assert!(
        !second_blocks
            .iter()
            .any(|block| block.contains("[Intention captured:")),
        "non-captured turn must not receive intention reminder: {second_blocks:?}"
    );

    // 3. Actionable Oracle-delegated message (`origin: "oracle"`) ALSO creates a captured
    //    intention and injects `[Intention captured: int-...]` into the backend turn prompt.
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

    let after_oracle = host.get("/intentions");
    let items = after_oracle["items"].as_array().unwrap();
    assert_eq!(items.len(), 2, "{after_oracle}");
    let oracle_item = items
        .iter()
        .find(|item| item["owner_session"] == beta_session)
        .unwrap();
    assert_eq!(oracle_item["status"], "captured");
    let oracle_int_id = oracle_item["id"].as_str().unwrap().to_string();
    assert!(oracle_int_id.starts_with("int-"), "{oracle_int_id}");

    let raw_lines = std::fs::read_to_string(&prompts).unwrap();
    let third_blocks: Vec<String> =
        serde_json::from_str(raw_lines.lines().nth(2).unwrap()).unwrap();
    assert_eq!(third_blocks.len(), 2, "{third_blocks:?}");
    assert!(
        !third_blocks[0].contains("[Intention captured:"),
        "{third_blocks:?}"
    );
    assert!(
        third_blocks[1].contains(&format!("[Intention captured: {oracle_int_id}]")),
        "oracle-delegated turn must carry captured intention id: {third_blocks:?}"
    );

    let log_beta = host.get(&format!("/log?session={beta_session}"));
    let beta_user_row = log_beta["turns"]
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["role"] == "user")
        .unwrap();
    assert_eq!(beta_user_row["text"], oracle_task);
}
