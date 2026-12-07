//! Contact session history, fresh/compacted session rotation, restore, and delete (contract 232,
//! feature `contact_session_history`).

use super::*;

#[test]
fn server_info_advertises_contact_session_history_contract() {
    let place = Place::new("session-history-contract");
    let host = place.start();
    let info = host.get("/server-info");
    assert!(
        info["contract"]["host"].as_u64().unwrap_or(0) >= 232,
        "{info}"
    );
    assert_eq!(
        info["contract"]["features"]["contact_session_history"], 232,
        "{info}"
    );
}

#[test]
fn fresh_new_session_archives_losslessly_clears_log_and_preserves_contact() {
    let place = Place::new("session-history-fresh");
    let host = place.start();
    let events = host.listen();

    let made = host.post(
        "/agents",
        json!({
            "name": "Nora",
            "session": "nora",
            "backend": "scripted",
            "model": "test-model-v1",
        }),
    );
    let session = made["session"].as_str().unwrap().to_string();
    let agent_id = made["agent"]["agent_id"].as_str().unwrap().to_string();

    // Brand-new agent has 0 messages and empty archive list.
    let initial = host.get(&format!("/agents/{session}/sessions"));
    assert_eq!(initial["session"], session);
    assert_eq!(initial["agent_id"], agent_id);
    assert_eq!(initial["active"]["backend"], "scripted");
    assert_eq!(initial["active"]["model"], "test-model-v1");
    assert_eq!(initial["active"]["message_count"], 0);
    assert_eq!(initial["sessions"].as_array().unwrap().len(), 0);
    let conv_1 = initial["active"]["conversation_id"]
        .as_str()
        .unwrap()
        .to_string();
    assert!(!conv_1.is_empty());

    // Run two turns on the initial session.
    host.send(&session, "Plan the Q3 architecture", "sh-fresh-1");
    wait_for("first turn settles", || {
        host.turns(&session).len() >= 2 && host.state(&session) == "done"
    });
    host.send(&session, "Include failover strategy", "sh-fresh-2");
    wait_for("second turn settles", || {
        host.turns(&session).len() >= 4 && host.state(&session) == "done"
    });

    let active_list = host.get(&format!("/agents/{session}/sessions"));
    assert_eq!(active_list["active"]["message_count"], 4);
    assert!(
        active_list["active"]["preview"]
            .as_str()
            .unwrap()
            .contains("Include failover strategy")
    );

    // Invalid mode returns 400.
    let (bad_status, _) = host.ask(
        "POST",
        &format!("/agents/{session}/sessions/new"),
        Some(&json!({ "mode": "bogus" })),
    );
    assert_eq!(bad_status, 400);

    // Start a fresh session.
    let fresh = host.post(
        &format!("/agents/{session}/sessions/new"),
        json!({ "mode": "fresh" }),
    );
    assert_eq!(fresh["ok"], true, "{fresh}");
    assert_eq!(fresh["mode"], "fresh");
    assert!(fresh["compacted_summary"].is_null());
    let conv_2 = fresh["conversation_id"].as_str().unwrap().to_string();
    assert!(!conv_2.is_empty());
    assert_ne!(conv_2, conv_1, "conversation_id must rotate");

    let archived = &fresh["archived_session"];
    let history_id = archived["history_id"].as_str().unwrap().to_string();
    assert!(history_id.starts_with("hist-"), "{history_id}");
    assert_eq!(archived["transition"], "fresh");
    assert_eq!(archived["has_compacted_summary"], false);
    assert!(archived["compacted_summary"].is_null());
    assert_eq!(archived["message_count"], 4);
    assert_eq!(archived["backend"], "scripted");
    assert_eq!(archived["model"], "test-model-v1");
    assert!(
        archived["title"]
            .as_str()
            .unwrap()
            .contains("Plan the Q3 architecture")
    );

    // Live /log is cleared.
    assert!(
        host.turns(&session).is_empty(),
        "live log should be empty after fresh session"
    );

    // Contact identity/model/settings stay intact.
    let row = host.get(&format!("/agents/{session}"));
    assert_eq!(row["agent_id"], agent_id);
    assert_eq!(row["persona"], "Nora");
    assert_eq!(row["backend"], "scripted");
    assert_eq!(row["model"], "test-model-v1");

    // SSE stream received transcript-updated and agent-status for the new conversation.
    wait_for("session rotation SSE events", || {
        let seen = events.lock().unwrap();
        let has_transcript = seen.iter().any(|ev| {
            ev["type"] == "transcript-updated"
                && ev["session"] == session
                && ev["conversation_id"] == conv_2
        });
        let has_status = seen.iter().any(|ev| {
            ev["type"] == "agent-status"
                && ev["session"] == session
                && ev["conversation_id"] == conv_2
        });
        has_transcript && has_status
    });

    // Archived transcript detail returns all 4 messages losslessly.
    let detail = host.get(&format!("/agents/{session}/sessions/{history_id}"));
    assert_eq!(detail["session"], session);
    assert_eq!(detail["agent_id"], agent_id);
    assert_eq!(detail["entry"]["history_id"], history_id);
    let msgs = detail["messages"].as_array().unwrap();
    assert_eq!(msgs.len(), 4, "{detail}");
    assert_eq!(msgs[0]["role"], "user");
    assert_eq!(msgs[0]["text"], "Plan the Q3 architecture");
    assert_eq!(msgs[1]["role"], "assistant");
    assert_eq!(msgs[2]["role"], "user");
    assert_eq!(msgs[2]["text"], "Include failover strategy");
    assert_eq!(msgs[3]["role"], "assistant");

    // Next turn on the fresh session runs cleanly (turn 1 does not collide with old spool).
    host.send(&session, "Brand new topic", "sh-fresh-3");
    wait_for("fresh session turn settles", || {
        host.turns(&session).len() >= 2 && host.state(&session) == "done"
    });
    let log = host.get(&format!("/log?session={session}&limit=50"));
    assert_eq!(log["conversation_id"], conv_2);
    assert_eq!(log["turns"].as_array().unwrap().len(), 2);

    // Invalid or unknown history IDs return 404.
    assert_eq!(
        host.ask(
            "GET",
            &format!("/agents/{session}/sessions/hist-doesnotexist"),
            None
        )
        .0,
        404
    );
    assert_eq!(
        host.ask(
            "GET",
            &format!("/agents/{session}/sessions/not-valid-id"),
            None
        )
        .0,
        404
    );
}

const CLAUDE_COMPACT_PROBE: &str = r#"#!/usr/bin/env python3
import json
import os
import pathlib
import sys

if "--version" in sys.argv:
    print("2.1.320 (Claude Code)")
    raise SystemExit(0)
if "haiku" in sys.argv:
    raise SystemExit(1)

root = pathlib.Path(__file__).resolve().parent
incoming = json.loads(sys.stdin.readline())
blocks = [
    block["text"]
    for block in incoming["message"]["content"]
    if block.get("type") == "text"
]
with (root / "prompts.jsonl").open("a") as lines:
    lines.write(json.dumps({"argv": sys.argv[1:], "blocks": blocks}) + "\n")

session_id = "compact-probe-" + os.environ.get("CLARP_SESSION", "default")
if "--session-id" in sys.argv:
    idx = sys.argv.index("--session-id")
    if idx + 1 < len(sys.argv):
        session_id = sys.argv[idx + 1]

def send(kind, **fields):
    print(json.dumps({"type": kind, "session_id": session_id, **fields}), flush=True)

send("system", subtype="init")
send("assistant", message={"id": "msg_1", "role": "assistant", "content": [
    {"type": "text", "text": "Acknowledged."}
]})
send("result", subtype="success", is_error=False, result="Acknowledged.")
"#;

#[test]
fn compacted_new_session_writes_handoff_row_and_carries_context_into_next_turn() {
    let place = Place::new("session-history-compacted");
    let claude = place.root.join("claude");
    program(&claude, CLAUDE_COMPACT_PROBE);
    let host = place.start_in(
        "",
        &[],
        &[("CLARP_CLAUDE_PROGRAM", claude.to_str().unwrap())],
    );
    let prompts = place.root.join("prompts.jsonl");

    let made = host.post(
        "/agents",
        json!({
            "name": "Milo",
            "session": "milo",
            "backend": "claude",
        }),
    );
    let session = made["session"].as_str().unwrap().to_string();

    host.send(
        &session,
        "Remember the secret codename AURORA-42 for deployment",
        "sh-compact-1",
    );
    wait_for("initial turn settles", || {
        std::fs::read_to_string(&prompts).is_ok_and(|lines| lines.lines().count() >= 1)
            && host.turns(&session).len() >= 2
            && host.state(&session) == "done"
    });

    let compacted = host.post(
        &format!("/agents/{session}/sessions/new"),
        json!({ "mode": "compacted" }),
    );
    assert_eq!(compacted["ok"], true, "{compacted}");
    assert_eq!(compacted["mode"], "compacted");
    let summary = compacted["compacted_summary"]
        .as_str()
        .expect("compacted summary must be present")
        .to_string();
    assert!(
        summary.contains("AURORA-42"),
        "compacted summary should capture key context: {summary}"
    );
    let archived = &compacted["archived_session"];
    assert_eq!(archived["transition"], "compacted");
    assert_eq!(archived["has_compacted_summary"], true);
    assert_eq!(archived["compacted_summary"], summary);

    // New live /log immediately shows the visible handoff notice row.
    let turns = host.turns(&session);
    assert_eq!(turns.len(), 1, "expected 1 handoff notice row: {turns:?}");
    assert_eq!(turns[0]["role"], "system");
    assert_eq!(turns[0]["origin"], "system");
    let notice_text = turns[0]["text"].as_str().unwrap();
    assert!(
        notice_text.contains("Started new session from compacted context"),
        "{notice_text}"
    );
    assert!(notice_text.contains("AURORA-42"), "{notice_text}");

    // The very next turn's prompt sent to the backend carries the compacted context
    // in a fresh session (never resuming the archived session).
    host.send(&session, "What codename are we deploying?", "sh-compact-2");
    wait_for("next turn after compaction settles", || {
        std::fs::read_to_string(&prompts).is_ok_and(|lines| lines.lines().count() >= 2)
            && host.turns(&session).len() >= 3
            && host.state(&session) == "done"
    });

    let raw = std::fs::read_to_string(&prompts).unwrap();
    let entries: Vec<Value> = raw
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    let second = entries.last().unwrap();
    let argv: Vec<&str> = second["argv"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(Value::as_str)
        .collect();
    assert!(
        !argv.contains(&"--resume"),
        "fresh compacted session must not pass --resume: {argv:?}"
    );
    let prompt_sent = second["blocks"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(Value::as_str)
        .collect::<Vec<_>>()
        .join("\n");
    assert!(
        prompt_sent.contains("AURORA-42"),
        "next turn prompt must carry compacted context: {prompt_sent}"
    );
    assert!(
        prompt_sent.contains("What codename are we deploying?"),
        "next turn prompt must include user message: {prompt_sent}"
    );
}

#[test]
fn restore_archives_current_session_restores_messages_and_delete_removes_entry() {
    let place = Place::new("session-history-restore-delete");
    let host = place.start();
    let session = host.new_agent("Soren");

    // Session A
    host.send(&session, "Alpha session first prompt", "sh-res-1");
    wait_for("session A settles", || {
        host.turns(&session).len() >= 2 && host.state(&session) == "done"
    });

    let rotated = host.post(
        &format!("/agents/{session}/sessions/new"),
        json!({ "mode": "fresh" }),
    );
    let hist_a = rotated["archived_session"]["history_id"]
        .as_str()
        .unwrap()
        .to_string();

    // Session B
    host.send(&session, "Beta session second prompt", "sh-res-2");
    wait_for("session B settles", || {
        host.turns(&session).len() >= 2 && host.state(&session) == "done"
    });

    // Restore Session A: archives Session B as "switched" and restores Session A rows.
    let restored = host.post(
        &format!("/agents/{session}/sessions/{hist_a}/restore"),
        json!({}),
    );
    assert_eq!(restored["ok"], true, "{restored}");
    assert_eq!(restored["restored"]["history_id"], hist_a);
    let hist_b = restored["archived_current"]["history_id"]
        .as_str()
        .expect("current non-empty session must be archived on restore")
        .to_string();
    assert_eq!(restored["archived_current"]["transition"], "switched");
    assert_ne!(hist_b, hist_a);

    // Live /log now contains Session A's messages.
    let live_turns = host.turns(&session);
    assert_eq!(live_turns.len(), 2, "{live_turns:?}");
    assert_eq!(live_turns[0]["role"], "user");
    assert_eq!(live_turns[0]["text"], "Alpha session first prompt");

    // Archived list no longer contains hist_a, and now contains hist_b.
    let listed = host.get(&format!("/agents/{session}/sessions"));
    let sessions = listed["sessions"].as_array().unwrap();
    assert_eq!(sessions.len(), 1, "{listed}");
    assert_eq!(sessions[0]["history_id"], hist_b);
    assert!(
        sessions[0]["title"]
            .as_str()
            .unwrap()
            .contains("Beta session second prompt")
    );

    // Archived history persists across Host restart.
    host.kill();
    let host = place.start();
    let after_restart = host.get(&format!("/agents/{session}/sessions"));
    let sessions_after = after_restart["sessions"].as_array().unwrap();
    assert_eq!(sessions_after.len(), 1);
    assert_eq!(sessions_after[0]["history_id"], hist_b);

    // Delete archived entry hist_b cleanly.
    let (del_status, del_body) = host.ask(
        "DELETE",
        &format!("/agents/{session}/sessions/{hist_b}"),
        None,
    );
    assert_eq!(del_status, 200, "{del_body}");
    assert_eq!(del_body["ok"], true);
    assert_eq!(del_body["history_id"], hist_b);

    let after_delete = host.get(&format!("/agents/{session}/sessions"));
    assert!(after_delete["sessions"].as_array().unwrap().is_empty());
    assert_eq!(
        host.ask("GET", &format!("/agents/{session}/sessions/{hist_b}"), None)
            .0,
        404
    );
    assert_eq!(
        host.ask(
            "DELETE",
            &format!("/agents/{session}/sessions/{hist_b}"),
            None
        )
        .0,
        404
    );
}

#[test]
fn new_session_refuses_conflict_while_turn_is_running() {
    let place = Place::new("session-history-busy");
    let host = place.start();
    let session = host.new_agent("Freja");

    host.send(&session, "sleep 10", "sh-busy-1");
    wait_for("agent enters running state", || {
        let state = host.state(&session);
        state == "thinking" || state == "tool" || state == "responding"
    });

    let (status, body) = host.ask(
        "POST",
        &format!("/agents/{session}/sessions/new"),
        Some(&json!({ "mode": "fresh" })),
    );
    assert_eq!(status, 409, "{body}");
    assert_eq!(body["ok"], false);
    assert_eq!(body["error"], "agent is busy");

    // Cleanly stop the sleeping turn so the test shuts down fast.
    host.post("/stop", json!({ "session": session }));
}
