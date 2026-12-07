//! Per-turn prompt diet: emit static Clarp guidance and `whose` identity once per backend
//! session (and re-emit after compaction, session reset, restore, or persona rename) instead
//! of repeating ~1.1 KB on every turn.

use super::*;

const CLAUDE_DIET: &str = r#"#!/usr/bin/env python3
import json
import pathlib
import sys

if "--version" in sys.argv:
    print("2.1.320 (Claude Code)")
    raise SystemExit(0)

root = pathlib.Path(__file__).resolve().parent
args = sys.argv[1:]
named = "--resume" if "--resume" in args else "--session-id"
session_id = args[args.index(named) + 1] if named in args else "diet-claude-1"
incoming = json.loads(sys.stdin.readline())
blocks = [
    block["text"]
    for block in incoming["message"]["content"]
    if block.get("type") == "text"
]
with (root / "claude_prompts.jsonl").open("a") as lines:
    lines.write(json.dumps({"session_id": session_id, "blocks": blocks}) + "\n")

def send(kind, **fields):
    print(json.dumps({"type": kind, "session_id": session_id, **fields}), flush=True)

send("system", subtype="init", model="stand-in")
if blocks == ["/compact"]:
    send("system", subtype="status", status="compacting")
    send("system", subtype="status", status=None, compact_result="success")
    send(
        "system",
        subtype="compact_boundary",
        compact_metadata={"trigger": "manual", "pre_tokens": 20000, "post_tokens": 4000},
    )
    send(
        "result",
        subtype="success",
        is_error=False,
        result="",
        num_turns=0,
        usage={"input_tokens": 0, "output_tokens": 0},
    )
else:
    if blocks and "auto-compact-marker" in blocks[0]:
        send(
            "system",
            subtype="compact_boundary",
            compact_metadata={"trigger": "auto", "pre_tokens": 25000, "post_tokens": 5000},
        )
    send(
        "assistant",
        message={
            "id": "msg_1",
            "role": "assistant",
            "content": [{"type": "text", "text": "Ok."}],
        },
    )
    send("result", subtype="success", is_error=False, result="Ok.")
"#;

const CODEX_DIET: &str = r#"#!/usr/bin/env python3
import json
import pathlib
import sys

if sys.argv[1:2] != ["exec"]:
    raise SystemExit(0)

root = pathlib.Path(__file__).resolve().parent
prompt = sys.stdin.read()
with (root / "codex_prompts.jsonl").open("a") as lines:
    lines.write(json.dumps(prompt) + "\n")

def say(value):
    print(json.dumps(value), flush=True)

say({"type": "thread.started", "thread_id": "00000000-0000-7000-8000-000000000d1e"})
say({"type": "turn.started"})
say(
    {
        "type": "item.completed",
        "item": {"id": "item_1", "type": "agent_message", "text": "Done."},
    }
)
say(
    {
        "type": "turn.completed",
        "usage": {
            "input_tokens": 10,
            "cached_input_tokens": 0,
            "output_tokens": 4,
            "reasoning_output_tokens": 0,
        },
    }
)
"#;

#[test]
fn claude_multi_turn_diet_suppresses_repeated_boilerplate_and_handles_lifecycle() {
    let place = Place::new("prompt-diet-claude");
    let claude = place.root.join("claude");
    program(&claude, CLAUDE_DIET);
    let voice = cartesia_stand_in(vec![7; 2000]);
    let speech = place.root.join("speech.toml");
    std::fs::write(
        &speech,
        "[tts]\nprovider='cartesia'\nfallback='none'\n[cartesia]\napi_key='fixture'\n",
    )
    .unwrap();
    let host = place.start_in(
        "",
        &["--speech-keys", speech.to_str().unwrap()],
        &[
            ("CLARP_CLAUDE_PROGRAM", claude.to_str().unwrap()),
            ("CLARP_CARTESIA_ENDPOINT", voice.address.as_str()),
        ],
    );
    let log = place.root.join("claude_prompts.jsonl");
    let read_entries = || -> Vec<Value> {
        std::fs::read_to_string(&log)
            .unwrap_or_default()
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect()
    };
    let mut seq = 0usize;
    let mut send_turn = |session: &str, text: &str, spoken: bool| -> Vec<String> {
        seq += 1;
        let before = read_entries().len();
        host.post(
            "/send",
            json!({
                "session": session,
                "text": text,
                "synthesize_audio": spoken,
                "client_msg_id": format!("diet-{seq}"),
            }),
        );
        wait_for("turn to settle", || {
            read_entries().len() > before && host.state(session) == "done"
        });
        read_entries().last().unwrap()["blocks"]
            .as_array()
            .unwrap()
            .iter()
            .map(|v| v.as_str().unwrap().to_string())
            .collect()
    };

    let made = host.post("/agents", json!({"name": "Clara", "backend": "claude"}));
    let session = made["session"].as_str().unwrap().to_string();

    // 1. Turn 1 includes standing guidance and `whose` identity.
    let t1 = send_turn(&session, "Hello turn 1", false);
    assert_eq!(t1.len(), 2, "{t1:?}");
    assert_eq!(t1[0], "Hello turn 1");
    assert!(t1[1].starts_with("<system-reminder>\nYou are running inside Clarp."));
    assert!(t1[1].contains(&format!(
        "This turn belongs to Clara (Clarp session {session})."
    )));
    let t1_overhead = t1[1].len();

    // 2. Turns 2..4 in the same session emit 0 bytes of repeated boilerplate.
    let mut t2_to_4_overhead = 0usize;
    for n in 2..=4 {
        let msg = format!("Plain follow-up {n}");
        let blocks = send_turn(&session, &msg, false);
        assert_eq!(
            blocks,
            vec![msg],
            "primed plain turn {n} must omit <system-reminder>"
        );
        t2_to_4_overhead += blocks.get(1).map_or(0, String::len);
    }
    assert!(
        t1_overhead > 1_000,
        "turn 1 carries guidance + whose ({t1_overhead} B)"
    );
    assert_eq!(t2_to_4_overhead, 0);

    // 2b. Primed user-typed text turn (`input_kind = "text"`) also emits 0 reminder bytes
    //     because `text_turn_ack` defaults to opt-in (false).
    {
        let before = read_entries().len();
        host.post(
            "/send",
            json!({
                "session": session,
                "text": "Plain typed follow-up",
                "input_kind": "text",
                "synthesize_audio": false,
                "client_msg_id": "diet-typed-text",
            }),
        );
        wait_for("typed plain turn to settle", || {
            read_entries().len() > before && host.state(&session) == "done"
        });
        let blocks: Vec<String> = read_entries().last().unwrap()["blocks"]
            .as_array()
            .unwrap()
            .iter()
            .map(|v| v.as_str().unwrap().to_string())
            .collect();
        assert_eq!(
            blocks,
            vec!["Plain typed follow-up"],
            "primed typed text turn must omit text_turn_ack reminder by default"
        );
    }

    // 3. Voice turn on primed session preserves voice directives without repeating guidance/whose.
    let voice_blocks = send_turn(&session, "Read this aloud", true);
    assert_eq!(voice_blocks.len(), 2, "{voice_blocks:?}");
    assert!(voice_blocks[1].contains("<speak>"));
    assert!(voice_blocks[1].contains("Humanness:"));
    assert!(!voice_blocks[1].contains("You are running inside Clarp."));
    assert!(!voice_blocks[1].contains("This turn belongs to"));

    // 4. Persona rename re-emits `whose` once without repeating `guidance`.
    host.post(
        "/agent-rename",
        json!({"session": session, "name": "Clarissa"}),
    );
    let renamed = send_turn(&session, "After rename", false);
    assert_eq!(renamed.len(), 2, "{renamed:?}");
    assert!(!renamed[1].contains("You are running inside Clarp."));
    assert!(renamed[1].contains(&format!(
        "This turn belongs to Clarissa (Clarp session {session})."
    )));
    let after_rename = send_turn(&session, "Quiet again", false);
    assert_eq!(after_rename, vec!["Quiet again"]);

    // 5. Auto-compaction clears priming so the following turn re-emits guidance + whose.
    let compacting = send_turn(&session, "auto-compact-marker", false);
    assert_eq!(compacting, vec!["auto-compact-marker"]);
    let post_auto = send_turn(&session, "After auto compaction", false);
    assert_eq!(post_auto.len(), 2, "{post_auto:?}");
    assert!(post_auto[1].contains("You are running inside Clarp."));
    assert!(post_auto[1].contains(&format!(
        "This turn belongs to Clarissa (Clarp session {session})."
    )));
    let post_auto_2 = send_turn(&session, "Settled after auto compaction", false);
    assert_eq!(post_auto_2, vec!["Settled after auto compaction"]);

    // 6. Explicit /compact clears priming too.
    let before_compact = read_entries().len();
    let (status, _) = host.ask("POST", "/compact", Some(&json!({"session": session})));
    assert_eq!(status, 200);
    wait_for("explicit compaction turn to finish", || {
        read_entries().len() > before_compact && host.state(&session) == "done"
    });
    let post_compact = send_turn(&session, "After manual compact", false);
    assert_eq!(post_compact.len(), 2, "{post_compact:?}");
    assert!(post_compact[1].contains("You are running inside Clarp."));
    assert!(post_compact[1].contains(&format!(
        "This turn belongs to Clarissa (Clarp session {session})."
    )));

    // 7. Fresh session reset re-emits guidance + whose on its first turn, then drops to 0.
    let reset = host.post(
        &format!("/agents/{session}/sessions/new"),
        json!({"mode": "fresh"}),
    );
    assert_eq!(reset["ok"], true, "{reset}");
    let history_id = reset["archived_session"]["history_id"]
        .as_str()
        .unwrap()
        .to_string();
    let fresh_t1 = send_turn(&session, "Fresh session turn 1", false);
    assert_eq!(fresh_t1.len(), 2, "{fresh_t1:?}");
    assert!(fresh_t1[1].contains("You are running inside Clarp."));
    assert!(fresh_t1[1].contains(&format!(
        "This turn belongs to Clarissa (Clarp session {session})."
    )));
    let fresh_t2 = send_turn(&session, "Fresh session turn 2", false);
    assert_eq!(fresh_t2, vec!["Fresh session turn 2"]);

    // 8. Restoring an archived session (bound to an existing backend_session) re-emits
    //    guidance + whose on its first turn, then drops back to 0.
    let restored = host.post(
        &format!("/agents/{session}/sessions/{history_id}/restore"),
        json!({}),
    );
    assert_eq!(restored["ok"], true, "{restored}");
    let restored_t1 = send_turn(&session, "Restored turn 1", false);
    assert_eq!(restored_t1.len(), 2, "{restored_t1:?}");
    assert!(restored_t1[1].contains("You are running inside Clarp."));
    assert!(restored_t1[1].contains(&format!(
        "This turn belongs to Clarissa (Clarp session {session})."
    )));
    let restored_t2 = send_turn(&session, "Restored turn 2", false);
    assert_eq!(restored_t2, vec!["Restored turn 2"]);
}

#[test]
fn codex_multi_turn_diet_suppresses_voice_mode_wrapper_on_primed_plain_turns() {
    let place = Place::new("prompt-diet-codex");
    let codex = place.root.join("codex");
    program(&codex, CODEX_DIET);
    let host = place.start_in("", &[], &[("CLARP_CODEX_PROGRAM", codex.to_str().unwrap())]);
    let log = place.root.join("codex_prompts.jsonl");
    let read_prompts = || -> Vec<String> {
        std::fs::read_to_string(&log)
            .unwrap_or_default()
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect()
    };
    let mut seq = 0usize;
    let mut send_turn = |session: &str, text: &str| -> String {
        seq += 1;
        let before = read_prompts().len();
        host.send(session, text, &format!("codex-diet-{seq}"));
        wait_for("codex turn to settle", || {
            read_prompts().len() > before && host.state(session) == "done"
        });
        read_prompts().last().unwrap().clone()
    };

    let made = host.post("/agents", json!({"name": "Rex", "backend": "codex"}));
    let session = made["session"].as_str().unwrap().to_string();

    // Turn 1 includes [voice-mode] wrapper with guidance + whose.
    let p1 = send_turn(&session, "Codex turn 1");
    assert!(p1.starts_with("[voice-mode] You are running inside Clarp."));
    assert!(p1.contains(&format!(
        "This turn belongs to Rex (Clarp session {session})."
    )));
    assert!(p1.ends_with("\n\n--- user message ---\nCodex turn 1"));

    // Turn 2 in the same thread sends the raw user message with zero wrapper.
    let p2 = send_turn(&session, "Codex turn 2");
    assert_eq!(p2, "Codex turn 2");
    assert!(!p2.contains("[voice-mode]"));

    // Persona rename re-emits `whose` once without repeating `guidance`.
    host.post(
        "/agent-rename",
        json!({"session": session, "name": "Reginald"}),
    );
    let p3 = send_turn(&session, "Codex turn 3");
    assert!(p3.starts_with("[voice-mode] This turn belongs to Reginald"));
    assert!(!p3.contains("You are running inside Clarp."));
    assert!(p3.ends_with("\n\n--- user message ---\nCodex turn 3"));

    // Turn 4 returns to raw unwrapped message.
    let p4 = send_turn(&session, "Codex turn 4");
    assert_eq!(p4, "Codex turn 4");
}
