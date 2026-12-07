use super::*;

const CLAUDE: &str = r#"#!/usr/bin/env python3
import json
import pathlib
import sys
import time

if "--version" in sys.argv:
    print("2.1.320 (Claude Code)")
    raise SystemExit(0)

root = pathlib.Path(__file__).resolve().parent
incoming = json.loads(sys.stdin.readline())
prompt = "\n\n".join(block["text"] for block in incoming["message"]["content"]
                  if block.get("type") == "text")
with (root / "prompts.jsonl").open("a") as lines:
    lines.write(json.dumps(prompt) + "\n")

def send(kind, **fields):
    print(json.dumps({"type": kind, "session_id": "view-fixture", **fields}), flush=True)

send("system", subtype="init")
send("assistant", message={"id": "msg_work", "role": "assistant", "content": [
    {"type": "text", "text": "I am reading."},
    {"type": "tool_use", "id": "toolu_view", "name": "Bash", "input": {"command": "ls"}}
]})
send("user", message={"role": "user", "content": [
    {"type": "tool_result", "tool_use_id": "toolu_view", "content": "a.txt"}
]})
send("assistant", message={"id": "msg_final", "role": "assistant", "content": [
    {"type": "text", "text": "One file."}
]})
for _ in range(500):
    if (root / "finish").exists():
        break
    time.sleep(0.02)
send("result", subtype="success", is_error=False, result="One file.")
"#;

#[test]
fn chat_views_keep_the_settled_reply_and_remember_how_the_user_reads() {
    let place = Place::new("chat-view");
    let claude = place.root.join("claude");
    program(&claude, CLAUDE);
    let world = [("CLARP_CLAUDE_PROGRAM", claude.to_str().unwrap())];
    let start = || place.start_in("", &[], &world);
    let host = start();
    let made = host.post("/agents", json!({"name": "Reader", "backend": "claude"}));
    let session = made["session"].as_str().unwrap();
    let view = |host: &Host| {
        host.get("/agents/snapshot")["agents"]
            .as_array()
            .unwrap()
            .iter()
            .find(|row| row["session"] == session)
            .unwrap()["chat_view"]
            .clone()
    };
    assert_eq!(view(&host), "session");
    let set = json!({"session": session, "chat_view": "Conversation"});
    for header in ["X-Clarp-Turn", "X-Clarp-Peer"] {
        let allowed = fetch(
            &host,
            "",
            "POST",
            "/agent-chat-view",
            &[(header, "named"), ("Content-Type", "application/json")],
            json!({"session": session, "chat_view": "session"})
                .to_string()
                .as_bytes(),
        );
        assert_eq!(allowed.status, 200);
    }
    let events = host.listen();
    assert_eq!(
        host.post("/agent-chat-view", set),
        json!({"ok": true, "session": session, "chat_view": "conversation"})
    );
    assert_eq!(view(&host), "conversation");
    wait_for("the view change on the roster", || {
        events.lock().unwrap().iter().any(|event| {
            event["type"] == "agent-roster"
                && event["kind"] == "chat_view"
                && event["session"] == session
                && event["chat_view"] == "conversation"
        })
    });

    let path = format!("/log?session={session}");
    host.send(session, "What is here?", "chat-view");
    wait_for("assistant work while the turn is open", || {
        host.turns(session)
            .iter()
            .any(|row| row["text"] == "One file.")
    });
    let running = host.get(&path);
    let shown = running["turns"].as_array().unwrap();
    assert!(
        shown
            .iter()
            .any(|row| row["text"] == "One file." && row["view"] == "session")
    );
    let rev = running["latest_revision"].as_u64().unwrap();
    std::fs::write(place.root.join("finish"), []).unwrap();
    wait_for("the finished chat turn", || host.state(session) == "done");

    let session_log = host.get(&format!("{path}&view=session"));
    let rows = session_log["turns"].as_array().unwrap();
    let omitted = rows.iter().filter(|row| row["view"] == "session").count();
    assert!(omitted > 0);
    let chat = host.get(&format!("{path}&view=conversation&limit=2"));
    assert_eq!(chat["view"], "conversation");
    let rows = chat["turns"].as_array().unwrap();
    assert_eq!(rows.len(), 2);
    assert!(
        rows.iter()
            .all(|row| row["view"] == "conversation" && row["audience"] == "user")
    );
    assert_eq!(rows[0]["text"], "What is here?");
    assert_eq!(rows[1]["text"], "One file.");
    assert_eq!(rows[1]["session_rows"], omitted);
    let delta = host.get(&format!("{path}&view=conversation&after_revision={rev}"));
    assert!(delta["turns"].as_array().unwrap().iter().any(|row| {
        row["id"] == rows[1]["id"]
            && row["view"] == "conversation"
            && row["session_rows"] == omitted
    }));
    let prompts = std::fs::read_to_string(place.root.join("prompts.jsonl")).unwrap();
    let prompt: String = serde_json::from_str(prompts.lines().next().unwrap()).unwrap();
    assert!(prompt.contains("Your final reply reaches them"));
    assert!(prompt.contains(&format!("clarp-admin tell-user --from {session}")));
    host.kill();
    let restarted = start();
    assert_eq!(view(&restarted), "conversation");
}

#[test]
fn the_owner_controls_the_optional_text_acknowledgment() {
    let place = Place::new("text-ack-settings");
    let token = "text-ack-administrator";
    let host = place.start_with_token(token);
    let path = "/text-turn-ack/settings";
    let (full, _) = pair(&host, "Full", "full");
    let (limited, _) = pair(&host, "Limited", "limited");
    let tools = clarp_host::tool_token(token);
    assert_eq!(
        host.get("/server-info")["contract"]["features"]["text_turn_ack"],
        214
    );
    assert_eq!(
        host.ask_as(&full, "GET", path, None),
        (200, json!({"enabled": false}))
    );
    let on = json!({"enabled": true});
    let off = json!({"enabled": false});
    assert_eq!(host.ask_as(&limited, "GET", path, None).0, 403);
    assert_eq!(host.ask_as(&limited, "POST", path, Some(&on)).0, 403);
    assert_eq!(host.ask_as(&tools, "GET", path, None).0, 200);
    assert_eq!(host.ask_as(&tools, "POST", path, Some(&on)).0, 200);
    assert_eq!(
        host.ask_as(&full, "POST", path, Some(&json!({"enabled": "true"})))
            .0,
        400
    );
    assert_eq!(host.get(path), on);
    host.kill();
    let host = place.start_with_token(token);
    assert_eq!(host.get(path), on);
    assert_eq!(
        host.ask_as(&full, "POST", path, Some(&off)),
        (200, off.clone())
    );
    host.kill();
    let host = place.start_with_token(token);
    assert_eq!(host.get(path), off);
}

#[test]
fn only_new_user_text_turns_get_the_enabled_instruction() {
    let place = Place::new("text-ack-prompt");
    let claude = place.root.join("claude");
    program(&claude, CLAUDE);
    std::fs::write(place.root.join("finish"), []).unwrap();
    let voice = cartesia_stand_in(vec![23; 2000]);
    let owners = place.root.join("synthetic-voice.toml");
    std::fs::write(
        &owners,
        "[tts]\nprovider='cartesia'\nfallback='none'\n[cartesia]\napi_key='fixture'\nmodel='sonic-3'\n",
    )
    .unwrap();
    let host = place.start_in(
        "",
        &["--speech-keys", owners.to_str().unwrap()],
        &[
            ("CLARP_CLAUDE_PROGRAM", claude.to_str().unwrap()),
            ("CLARP_CARTESIA_ENDPOINT", voice.address.as_str()),
        ],
    );
    let made = host.post(
        "/agents",
        json!({"name": "Reader", "backend": "claude",
            "voice_id": json!({"cartesia": "fixture-ack-voice"}).to_string()}),
    );
    let session = made["session"].as_str().unwrap();
    let prompts = place.root.join("prompts.jsonl");
    let marker =
        format!("Otherwise, before any other tool, use `clarp-admin tell-user --from {session}");
    // Default is opt-in (false): a plain text turn before any toggle gets 0 text_turn_ack reminders.
    assert_eq!(
        host.get("/text-turn-ack/settings"),
        json!({"enabled": false})
    );
    let cases = [
        (
            None,
            "Default off text",
            json!({"input_kind": "text"}),
            false,
            false,
        ),
        (
            Some(false),
            "Off text",
            json!({"input_kind": "text"}),
            false,
            false,
        ),
        (
            Some(true),
            "On text",
            json!({"input_kind": "text", "synthesize_audio": false}),
            true,
            false,
        ),
        (
            Some(true),
            "Typed with spoken reply",
            json!({
                "input_kind": "text", "synthesize_audio": true, "hands_free": false,
                "unheard_audio_sessions": [], "force_session": false,
                "orchestrator_fallback": false, "queue_if_busy": false
            }),
            true,
            true,
        ),
        (
            Some(true),
            "Legacy send with text reply",
            json!({}),
            false,
            false,
        ),
        (
            Some(true),
            "Legacy send with spoken reply",
            json!({"synthesize_audio": true}),
            false,
            true,
        ),
        (
            Some(true),
            "Voice with text reply",
            json!({"input_kind": "voice", "synthesize_audio": false}),
            false,
            false,
        ),
        (
            Some(true),
            "Voice marked as text",
            json!({"input_kind": "text", "transcription_id": "voice"}),
            false,
            false,
        ),
        (
            Some(true),
            "Scheduled words",
            json!({"input_kind": "text", "origin": "schedule"}),
            false,
            false,
        ),
        (
            Some(false),
            "Off again",
            json!({"input_kind": "text"}),
            false,
            false,
        ),
    ];
    for (index, (enabled, text, extra, acknowledgment, spoken)) in cases.into_iter().enumerate() {
        if let Some(enabled) = enabled {
            host.post("/text-turn-ack/settings", json!({"enabled": enabled}));
        }
        let mut body =
            json!({"session": session, "text": text, "client_msg_id": format!("ack-{index}")});
        let body = body.as_object_mut().unwrap();
        body.extend(extra.as_object().unwrap().clone());
        host.post("/send", json!(body));
        wait_for("the test backend to finish its turn", || {
            std::fs::read_to_string(&prompts).is_ok_and(|lines| lines.lines().count() == index + 1)
                && host.state(session) == "done"
        });
        let lines = std::fs::read_to_string(&prompts).unwrap();
        let prompt: String = serde_json::from_str(lines.lines().nth(index).unwrap()).unwrap();
        assert!(prompt.contains(text));
        assert_eq!(
            prompt.matches(marker.as_str()).count(),
            usize::from(acknowledgment),
            "{prompt}"
        );
        assert_eq!(
            prompt.contains("wrapped in <speak>...</speak> tags"),
            spoken,
            "{prompt}"
        );
        assert_eq!(
            prompt.contains("Your VERY FIRST output"),
            spoken && !acknowledgment,
            "{prompt}"
        );
        assert!(host.turns(session).iter().any(|row| row["text"] == text));
    }
}
