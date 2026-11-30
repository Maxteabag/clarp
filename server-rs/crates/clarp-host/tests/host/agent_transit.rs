use super::*;

/// A stand-in for Claude Code: says its version, and answers each message with "Heard: <it>"
/// after looking at a file with a tool, holding the turn while a file `hold` is there.
const CLAUDE: &str = r#"#!/usr/bin/env python3
import json
import os
import pathlib
import select
import sys
import time

if "--version" in sys.argv:
    print("2.1.321 (Claude Code)")
    raise SystemExit(0)

root = pathlib.Path(__file__).resolve().parent
incoming = json.loads(sys.stdin.readline())
prompt = incoming["message"]["content"][0]["text"]
session = "00000000-0000-4000-8000-000000000001"
native = None
if (root / "recorded-hold").exists():
    dest = pathlib.Path(os.environ["CLAUDE_CONFIG_DIR"]) / "projects" / "fixture"
    dest.mkdir(parents=True, exist_ok=True)
    native = dest / (session + ".jsonl")
    native.write_text(json.dumps(incoming) + "\n")

def send(kind, **fields):
    row = json.dumps({"type": kind, "session_id": session, **fields})
    if native is not None and kind in ("assistant", "user"):
        with native.open("a") as f:
            f.write(row + "\n")
    print(row, flush=True)

if (root / "before-init").exists():
    # The tool is active but has not bound its input to a session yet.
    print("waiting for session init", file=sys.stderr, flush=True)
    (root / "source-before-init").touch()
    while (root / "before-init").exists():
        time.sleep(0.05)
send("system", subtype="init", model="claude-stand-in")
if (root / "quiet-hold").exists():
    (root / "quiet-ready").touch()
    while (root / "quiet-hold").exists():
        time.sleep(0.05)
call = "toolu_" + str(time.time_ns())
answer = "Heard: " + prompt.split("\n")[0]
blocks = [{"type": "tool_use", "id": call, "name": "Read", "input": {"file_path": "/work/word.txt"}}]
if native is not None:
    blocks.insert(0, {"type": "text", "text": answer})
send("assistant", message={"id": "msg-look", "role": "assistant", "content": blocks})
send("user", message={"role": "user", "content": [
    {"type": "tool_result", "tool_use_id": call, "content": "The word in the file is ember."}]})
if native is not None:
    # A matching result closes the assistant's text and tool call in the Host journal.
    (root / "recorded-ready").touch()
    while (root / "recorded-hold").exists():
        time.sleep(0.05)
def record_followup(timeout):
    if select.select([sys.stdin], [], [], timeout)[0]:
        line = sys.stdin.readline()
        if line:
            (root / "source-received-followup").write_text(line)

if (root / "hold").exists():
    (root / "source-held").touch()
    while (root / "hold").exists():
        if (root / "record-steering").exists():
            record_followup(0.05)
        else:
            time.sleep(0.05)
    if (root / "record-steering").exists():
        record_followup(0.2)
if native is None:
    send("assistant", message={"id": "msg-" + str(time.time_ns()), "role": "assistant",
                               "content": [{"type": "text", "text": answer}]})
if "Continue the parked work." in prompt:
    send("rate_limit_event", rate_limit_info={"status": "rejected", "rateLimitType": "five_hour"})
    send("result", subtype="success", is_error=True, result="out for now")
    sys.exit(1)
send("result", subtype="success", is_error=False, result=answer)
"#;

/// A stand-in for Codex that identifies answers and reads for a Transit summary.
const CODEX: &str = r#"#!/usr/bin/env python3
import json, sys

args = sys.argv[1:]
if args == ["--version"]:
    print("codex-cli 0.167.1")
    sys.exit(0)
if args[:1] != ["exec"]:
    sys.exit(1)
prompt = sys.stdin.read()
thread = args[args.index("resume") + 1] if "resume" in args else "00000000-0000-7000-8000-00000000c0de"
if "--output-schema" in args:
    text = json.dumps({"summary": "Summary of the older parts."})
elif "<clarp-turn-resumed>" in prompt and "Continue the parked work." in prompt:
    text = "Codex continued the parked work."
elif "<clarp-turn-resumed>" in prompt and "Continue the active work." in prompt:
    text = "Codex continued the active work."
elif "<clarp-turn-resumed>" in prompt and "Continue recorded work." in prompt:
    text = "Codex continued recorded work."
else:
    text = "Codex heard: " + prompt.strip().splitlines()[-1]
def say(**fields):
    print(json.dumps(fields), flush=True)
say(type="thread.started", thread_id=thread)
say(type="turn.started")
say(type="item.completed", item={"id": "item_0", "type": "agent_message", "text": text})
say(type="turn.completed", usage={"input_tokens": 5, "output_tokens": 2})
"#;

/// A stand-in for Muse Code in `exec` form: says its version, and answers
/// "Muse heard: <the prompt's last line>" — only for a session it finds in its store
/// (`CLAUDE_PWA_MUSE_HOME`, through the data home the Host names it) under the id it
/// is given, as the tool resumes one.
const MUSE: &str = r#"#!/usr/bin/env python3
import json, os, pathlib, sys

if "--version" in sys.argv or "-V" in sys.argv:
    print("Muse Code 1.4.25 (1.4.25-R9361.1)")
    raise SystemExit(0)
assert sys.argv[1] == "exec", sys.argv
session = sys.argv[sys.argv.index("--session-id") + 1]
data = pathlib.Path(os.environ.get("XDG_DATA_HOME") or "no-data-home-named")
found = list(data.glob(f"muse/sessions/*/*/*/{session}/session.jsonl"))
if not found:
    print(f"session {session} not found", file=sys.stderr, flush=True)
    raise SystemExit(1)
prompt = sys.stdin.read() if "--prompt-file" in sys.argv else sys.argv[-1]
text = "Muse heard: " + prompt.strip().splitlines()[-1]
for kind, payload in (("run.lifecycle.started", {}),
                      ("run.output.delta", {"text": text}),
                      ("run.terminal.completed", {"terminal": "completed", "text": text})):
    print(json.dumps({"payload_type": kind, "payload": payload}), flush=True)
"#;

struct Setting {
    place: Place,
    home: std::path::PathBuf,
    claude: std::path::PathBuf,
    codex: std::path::PathBuf,
    muse: std::path::PathBuf,
}

impl Setting {
    fn new(name: &str) -> Self {
        let place = Place::new(name);
        let home = place.root.join("home");
        std::fs::create_dir_all(&home).unwrap();
        let claude = place.root.join("claude");
        program(&claude, CLAUDE);
        let codex = place.root.join("codex");
        program(&codex, CODEX);
        let muse = place.root.join("muse");
        program(&muse, MUSE);
        Self {
            place,
            home,
            claude,
            codex,
            muse,
        }
    }

    /// A Host whose tools keep their sessions in this test's home, never the machine's.
    fn start(&self) -> Host {
        self.start_with(&[])
    }

    /// As `start`, with Muse Code installed as the stand-in above.
    fn start_muse(&self) -> Host {
        self.launch(&[], true)
    }

    fn start_with(&self, args: &[&str]) -> Host {
        self.launch(args, false)
    }

    fn launch(&self, args: &[&str], muse: bool) -> Host {
        let claude_dir = self.home.join(".claude");
        let codex_home = self.home.join(".codex");
        std::fs::create_dir_all(&codex_home).unwrap();
        // Signed in, as far as the Host looks.
        std::fs::write(
            codex_home.join("auth.json"),
            r#"{"OPENAI_API_KEY": "made-up-key"}"#,
        )
        .unwrap();
        std::fs::create_dir_all(&claude_dir).unwrap();
        std::fs::write(
            claude_dir.join(".credentials.json"),
            r#"{"claudeAiOauth": {"accessToken": "made-up", "expiresAt": 4102444800000}}"#,
        )
        .unwrap();
        let muse_home = self.home.join(".local").join("share").join("muse");
        let mut world = vec![
            ("HOME", self.home.to_str().unwrap()),
            ("CLAUDE_CONFIG_DIR", claude_dir.to_str().unwrap()),
            ("CODEX_HOME", codex_home.to_str().unwrap()),
            ("CLARP_CLAUDE_PROGRAM", self.claude.to_str().unwrap()),
            ("CLARP_CODEX_PROGRAM", self.codex.to_str().unwrap()),
        ];
        if muse {
            world.push(("CLARP_MUSE_PROGRAM", self.muse.to_str().unwrap()));
            world.push(("CLAUDE_PWA_MUSE_HOME", muse_home.to_str().unwrap()));
        }
        self.place.start_in("", args, &world)
    }

    /// The Muse Code sessions written in this test's home.
    fn muse_sessions(&self) -> Vec<std::path::PathBuf> {
        let mut found = Vec::new();
        let mut dirs = vec![
            self.home
                .join(".local")
                .join("share")
                .join("muse")
                .join("sessions"),
        ];
        while let Some(dir) = dirs.pop() {
            for entry in std::fs::read_dir(&dir).into_iter().flatten().flatten() {
                if entry.path().is_dir() {
                    dirs.push(entry.path());
                } else if entry.file_name() == "session.jsonl" {
                    found.push(entry.path());
                }
            }
        }
        found
    }

    fn rollouts(&self) -> Vec<std::path::PathBuf> {
        let mut found = Vec::new();
        let mut dirs = vec![self.home.join(".codex").join("sessions")];
        while let Some(dir) = dirs.pop() {
            for entry in std::fs::read_dir(&dir).into_iter().flatten().flatten() {
                if entry.path().is_dir() {
                    dirs.push(entry.path());
                } else if entry.file_name().to_string_lossy().starts_with("rollout-") {
                    found.push(entry.path());
                }
            }
        }
        found
    }
}

fn row(host: &Host, session: &str) -> Value {
    host.get("/agents/snapshot")["agents"]
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["session"] == session)
        .unwrap()
        .clone()
}

fn talked(host: &Host, session: &str) {
    host.send(session, "Remember the word lantern.", "bc-1");
    wait_for("the answer", || {
        host.conversation(session)
            .iter()
            .any(|(role, text)| role == "assistant" && text.contains("lantern"))
    });
    wait_for("the agent to be done", || {
        row(host, session)["busy"] == false
    });
}

/// Begins a change and waits until it is done or failed: its last state.
fn transit(host: &Host, ask: Value) -> Value {
    let (status, began) = host.ask("POST", "/agent-transit", Some(&ask));
    assert_eq!(status, 202, "{began}");
    finished_transit(
        host,
        ask["session"].as_str().unwrap(),
        began["transit_id"].as_str().unwrap(),
    )
}

fn finished_transit(host: &Host, session: &str, id: &str) -> Value {
    let mut last = Value::Null;
    wait_for("the change to end", || {
        last = host.get(&format!("/agent-transit?session={session}&transit_id={id}"));
        matches!(last["phase"].as_str(), Some("done" | "failed"))
    });
    last
}

#[test]
fn an_agent_moves_to_codex_with_its_conversation_and_keeps_its_name() {
    let setting = Setting::new("agent-transit");
    let host = setting.start();
    let made = host.post("/agents", json!({"name": "Mover", "backend": "claude"}));
    let session = made["session"].as_str().unwrap().to_string();
    talked(&host, &session);
    let conversation = row(&host, &session)["conversation_id"].clone();
    assert!(!conversation.as_str().unwrap_or("").is_empty());
    assert!(row(&host, &session)["transit"].is_null());

    // What can be chosen: whether each tool can be moved to, and its default model.
    let options = host.get(&format!("/agent-model-options?session={session}"));
    assert_eq!(
        options["providers"]["codex"]["available"], true,
        "{options}"
    );
    assert!(options["providers"]["codex"]["unavailable_reason"].is_null());
    assert_eq!(options["providers"]["deepseek"]["available"], false);
    assert_eq!(
        options["providers"]["deepseek"]["unavailable_reason"],
        "not_supported"
    );
    let models = options["providers"]["codex"]["models"].as_array().unwrap();
    assert_eq!(
        models
            .iter()
            .filter(|model| model["default"] == true)
            .count(),
        1
    );

    let heard = host.listen();
    let ask = json!({"session": session, "backend": "codex", "model": "gpt-5.5",
                     "request_id": "move-1"});
    let done = transit(&host, ask.clone());
    assert_eq!(done["phase"], "done", "{done}");
    assert!(done["error"].is_null());
    assert_eq!(done["backend"], "codex");
    assert_eq!(done["model"], "gpt-5.5");
    assert_eq!(done["previous_backend"], "claude");
    assert_eq!(done["carried"]["user"], 1, "{done}");
    // The message in which it looked at the file, and its answer.
    assert_eq!(done["carried"]["assistant"], 2, "{done}");
    assert_eq!(done["carried"]["omitted"], 0);
    // The same request again begins nothing new.
    let (status, again) = host.ask("POST", "/agent-transit", Some(&ask));
    assert_eq!(status, 202);
    assert_eq!(again["transit_id"], done["transit_id"]);

    // The rollout is where Codex looks and holds what was said.
    let rollouts = setting.rollouts();
    assert_eq!(rollouts.len(), 1, "{rollouts:?}");
    let written = std::fs::read_to_string(&rollouts[0]).unwrap();
    assert!(written.contains("Remember the word lantern."));
    assert!(written.contains("Heard: Remember the word lantern."));
    // With the tool the agent used, as Codex keeps a call and what it gave back.
    let items: Vec<Value> = written
        .lines()
        .map(|line| serde_json::from_str::<Value>(line).unwrap()["payload"].clone())
        .collect();
    let call = items
        .iter()
        .find(|item| item["type"] == "function_call")
        .expect("the call is carried");
    assert_eq!(call["name"], "Read");
    let input: Value = serde_json::from_str(call["arguments"].as_str().unwrap()).unwrap();
    assert_eq!(input["file_path"], "/work/word.txt");
    let output = items
        .iter()
        .find(|item| item["type"] == "function_call_output")
        .expect("what it gave back is carried");
    assert_eq!(output["call_id"], call["call_id"]);
    assert_eq!(output["output"], "The word in the file is ember.");

    // The row has the new tool; the conversation keeps its name, its rows and the one row
    // every app shows of the change.
    let after = row(&host, &session);
    assert_eq!(after["backend"], "codex");
    assert_eq!(after["model"], "gpt-5.5");
    assert_eq!(after["conversation_id"], conversation);
    assert!(after["transit"].is_null());
    let said = host.conversation(&session);
    assert!(
        said.iter()
            .any(|(_, text)| text == "Remember the word lantern.")
    );
    assert!(
        said.iter().any(|(role, text)| role == "system"
            && text.starts_with("Now on Codex · ")
            && text.ends_with("The conversation came along.")),
        "{said:?}"
    );
    wait_for("the phases to be told", || {
        let heard = heard.lock().unwrap();
        let phases: Vec<&str> = heard
            .iter()
            .filter(|event| event["type"] == "agent-transit")
            .filter_map(|event| event["phase"].as_str())
            .collect();
        phases == ["reading", "translating", "registering", "switching", "done"]
    });

    // A Host started again has the same.
    drop(host);
    let host = setting.start();
    let again = row(&host, &session);
    assert_eq!(again["backend"], "codex");
    assert_eq!(again["conversation_id"], conversation);
}

#[test]
fn an_agent_moves_to_muse_with_its_conversation() {
    let setting = Setting::new("agent-transit-muse");
    let host = setting.start_muse();
    let made = host.post("/agents", json!({"name": "Mover", "backend": "claude"}));
    let session = made["session"].as_str().unwrap().to_string();
    talked(&host, &session);
    let conversation = row(&host, &session)["conversation_id"].clone();

    // Muse Code can be chosen where it is installed.
    let options = host.get(&format!("/agent-model-options?session={session}"));
    assert_eq!(options["providers"]["muse"]["available"], true, "{options}");
    assert!(options["providers"]["muse"]["unavailable_reason"].is_null());

    let done = transit(
        &host,
        json!({"session": session, "backend": "muse", "model": "",
               "request_id": "move-muse"}),
    );
    assert_eq!(done["phase"], "done", "{done}");
    assert_eq!(done["backend"], "muse");
    assert_eq!(done["carried"]["user"], 1, "{done}");
    assert_eq!(done["carried"]["assistant"], 2, "{done}");

    // The session is where Muse Code keeps its own and holds what was said, with the
    // tool the agent used and what it gave back in its committed records.
    let sessions = setting.muse_sessions();
    assert_eq!(sessions.len(), 1, "{sessions:?}");
    let written = std::fs::read_to_string(&sessions[0]).unwrap();
    assert!(written.contains("Remember the word lantern."), "{written}");
    assert!(written.contains("Heard: Remember the word lantern."));
    assert!(written.contains("assistant_tool_calls_committed"));
    assert!(written.contains("The word in the file is ember."));

    let after = row(&host, &session);
    assert_eq!(after["backend"], "muse");
    // The session the agent goes on with is the one that was written.
    let written_id = sessions[0]
        .parent()
        .unwrap()
        .file_name()
        .unwrap()
        .to_string_lossy()
        .into_owned();
    assert_eq!(
        after["backend_session_id"].as_str(),
        Some(written_id.as_str()),
        "{after}"
    );
    assert_eq!(after["conversation_id"], conversation);
    assert!(
        host.conversation(&session)
            .iter()
            .any(|(role, text)| role == "system"
                && text.starts_with("Now on Muse Code · ")
                && text.ends_with("The conversation came along.")),
        "{:?}",
        host.conversation(&session)
    );

    // And it answers on the new tool.
    host.send(&session, "Still there?", "bc-muse");
    wait_for("its answer on Muse Code", || {
        host.conversation(&session)
            .iter()
            .any(|(_, text)| text == "Muse heard: Still there?")
    });
}

fn queue_for_transit(host: &Host, session: &str, id: &str, text: &str) {
    let queued = host.post(
        "/send",
        json!({"session": session, "text": text, "client_msg_id": id,
               "queue_if_busy": true, "origin": "automation"}),
    );
    assert_eq!(queued["queued"], true, "{queued}");
}

#[test]
fn transit_finishes_the_current_turn_and_runs_the_waiting_messages_on_the_target() {
    transit_with_waiting_send(None, false);
}

#[test]
fn send_while_busy_respects_transit_fence() {
    transit_with_waiting_send(Some("steer"), false);
    transit_with_waiting_send(Some("take_over"), false);
    transit_with_waiting_send(Some("steer"), true);
}

fn transit_with_waiting_send(mode: Option<&str>, deferred: bool) {
    let setting = Setting::new("agent-transit-mailbox");
    let host = setting.start();
    let made = host.post("/agents", json!({"name": "Switcher", "backend": "claude"}));
    let session = made["session"].as_str().unwrap();
    let hold = setting.place.root.join("hold");
    std::fs::write(&hold, "").unwrap();
    let before_init = setting.place.root.join("before-init");
    if deferred {
        std::fs::write(&before_init, "").unwrap();
    }
    let waiting_send = || {
        let mut body = json!({"session": session, "text": "Waiting user message.",
                              "client_msg_id": "switch-3"});
        if let Some(mode) = mode {
            body["while_busy"] = json!(mode);
        }
        host.post("/send", body)
    };
    let steerable = || host.get(&format!("/turn-queue?session={session}"))["steerable"] == true;
    host.send(session, "Finish this on Claude.", "switch-1");
    wait_for("the turn to run", || row(&host, session)["busy"] == true);
    if deferred {
        wait_for("the source waiting before session init", || {
            setting.place.root.join("source-before-init").exists()
        });
        assert!(!steerable());
        let send = waiting_send();
        assert_eq!(send["queued"], true, "{send}");
        assert_eq!(send["while_busy"], "steer", "{send}");
    } else {
        wait_for("the source accepting steers", steerable);
    }
    queue_for_transit(&host, session, "switch-2", "Waiting automation message.");
    let ask = json!({"session": session, "backend": "codex", "model": "gpt-5.5",
                     "request_id": "switch-with-queue"});
    let (status, began) = host.ask("POST", "/agent-transit", Some(&ask));
    assert_eq!(status, 202, "{began}");
    std::fs::write(setting.place.root.join("record-steering"), "").unwrap();
    if deferred {
        std::fs::remove_file(before_init).unwrap();
        wait_for("the source becoming steerable during Transit", steerable);
    } else {
        let send = waiting_send();
        assert_eq!(send["queued"], true, "{send}");
        assert!(send.get("while_busy").is_none(), "{send}");
        assert!(send.get("fallback").is_none(), "{send}");
    }
    wait_for("the source reaching its tool hold", || {
        setting.place.root.join("source-held").exists()
    });
    assert_eq!(row(&host, session)["backend"], "claude");
    let waiting = host.get(&format!("/turn-queue?session={session}"));
    assert!(
        waiting["items"]
            .as_array()
            .unwrap()
            .iter()
            .any(|item| { item["id"] == "switch-3" && item["status"] == "queued" }),
        "the user's send must still be queued on the source ({mode:?}, deferred={deferred}): {waiting}"
    );
    assert!(!setting.place.root.join("source-received-followup").exists());
    std::fs::remove_file(hold).unwrap();

    let done = finished_transit(&host, session, began["transit_id"].as_str().unwrap());
    assert_eq!(done["phase"], "done", "{done}");
    assert!(!setting.place.root.join("source-received-followup").exists());
    wait_for("the Codex queue to drain", || {
        let row = row(&host, session);
        row["backend"] == "codex" && row["busy"] == false && row["queued_turn_count"] == 0
    });
    let answers: Vec<_> = host
        .conversation(session)
        .into_iter()
        .filter_map(|(role, text)| (role == "assistant" && !text.is_empty()).then_some(text))
        .collect();
    assert_eq!(
        answers,
        [
            "Heard: Finish this on Claude.",
            // An ordinary user send keeps its priority over queued automation across Transit.
            "Codex heard: Waiting user message.",
            "Codex heard: Waiting automation message.",
        ]
    );
}

#[test]
fn transit_checkpoints_an_active_quiet_attempt_before_resuming_on_the_target() {
    let setting = Setting::new("agent-transit-active-quiet");
    let host = setting.start();
    let made = host.post("/agents", json!({"name": "Active", "backend": "claude"}));
    let session = made["session"].as_str().unwrap();
    let hold = setting.place.root.join("quiet-hold");
    std::fs::write(&hold, "").unwrap();
    host.send(session, "Continue the active work.", "active-1");
    wait_for("the active Claude process", || {
        setting.place.root.join("quiet-ready").exists()
    });
    queue_for_transit(&host, session, "active-2", "After active work.");
    let done = transit(
        &host,
        json!({"session": session, "backend": "codex", "model": "gpt-5.5",
                                    "request_id": "switch-active"}),
    );
    assert_eq!(done["phase"], "done", "{done}");
    assert!(
        hold.exists(),
        "the original attempt did not finish the fixture on its own"
    );
    wait_for("the target work and queue", || {
        let a = row(&host, session);
        a["backend"] == "codex" && a["busy"] == false && a["queued_turn_count"] == 0
    });
    let words = host.conversation(session);
    assert_eq!(
        words
            .iter()
            .filter(|(role, text)| role == "user" && text == "Continue the active work.")
            .count(),
        1
    );
    let answers: Vec<_> = words
        .iter()
        .filter_map(|(role, text)| {
            (role == "assistant" && !text.is_empty()).then_some(text.as_str())
        })
        .collect();
    assert_eq!(
        answers,
        [
            "Codex continued the active work.",
            "Codex heard: After active work."
        ]
    );
}

#[test]
fn transit_checkpoints_after_recorded_read_results_and_output() {
    let setting = Setting::new("agent-transit-recorded-work");
    let host = setting.start();
    let made = host.post("/agents", json!({"name": "Recorded", "backend": "claude"}));
    let session = made["session"].as_str().unwrap();
    let hold = setting.place.root.join("recorded-hold");
    std::fs::write(&hold, "").unwrap();
    host.send(session, "Continue recorded work.", "recorded-1");
    wait_for(
        "the output to be recorded while its source is still running",
        || {
            setting.place.root.join("recorded-ready").exists()
                && host
                    .conversation(session)
                    .iter()
                    .any(|(_, text)| text == "Heard: Continue recorded work.")
        },
    );
    queue_for_transit(&host, session, "recorded-2", "After recorded work.");
    let done = transit(
        &host,
        json!({"session": session, "backend": "codex", "model": "gpt-5.5",
                                    "request_id": "switch-recorded"}),
    );
    assert_eq!(done["phase"], "done", "{done}");
    assert!(hold.exists(), "the source did not finish on its own");
    wait_for("the target work and queue", || {
        let a = row(&host, session);
        a["backend"] == "codex" && a["busy"] == false && a["queued_turn_count"] == 0
    });
    let words = host.conversation(session);
    let answers: Vec<_> = words
        .iter()
        .filter_map(|(role, text)| {
            (role == "assistant" && !text.is_empty()).then_some(text.as_str())
        })
        .collect();
    assert_eq!(
        answers,
        [
            "Heard: Continue recorded work.",
            "Codex continued recorded work.",
            "Codex heard: After recorded work.",
        ]
    );
    let rollouts = setting.rollouts();
    assert_eq!(rollouts.len(), 1);
    let carried = std::fs::read_to_string(&rollouts[0]).unwrap();
    assert!(carried.contains("The word in the file is ember."));
}

#[test]
fn transit_resumes_account_parked_work_and_then_the_queue() {
    let setting = Setting::new("agent-transit-account-parked");
    let host = setting.start_with(&["--accounts", "follow"]);
    let made = host.post("/agents", json!({"name": "Parked", "backend": "claude"}));
    let session = made["session"].as_str().unwrap();
    host.send(session, "Continue the parked work.", "parked-1");
    wait_for("the source account wait", || {
        row(&host, session)["live_activity"]["state"] == "limited"
    });
    queue_for_transit(&host, session, "parked-2", "After the parked work.");
    let done = transit(
        &host,
        json!({"session": session, "backend": "codex", "model": "gpt-5.5",
                                    "request_id": "switch-account-wait"}),
    );
    assert_eq!(done["phase"], "done", "{done}");
    wait_for("the target work and queue", || {
        let a = row(&host, session);
        a["backend"] == "codex" && a["busy"] == false && a["queued_turn_count"] == 0
    });
    let words = host.conversation(session);
    assert_eq!(
        words
            .iter()
            .filter(|(role, text)| role == "user" && text == "Continue the parked work.")
            .count(),
        1,
        "the original request remains one user message"
    );
    let codex_answers: Vec<_> = words
        .iter()
        .filter_map(|(role, text)| {
            (role == "assistant" && text.starts_with("Codex ")).then_some(text.as_str())
        })
        .collect();
    assert_eq!(
        codex_answers,
        [
            "Codex continued the parked work.",
            "Codex heard: After the parked work."
        ]
    );
    let rollouts = setting.rollouts();
    assert_eq!(rollouts.len(), 1);
    let carried = std::fs::read_to_string(&rollouts[0]).unwrap();
    assert!(carried.contains("The word in the file is ember."));
}

#[test]
fn a_long_conversation_moves_under_a_summary_without_using_the_source_mailbox() {
    let setting = Setting::new("agent-transit-long");
    let host = setting.start();
    let made = host.post("/agents", json!({"name": "Long", "backend": "claude"}));
    let session = made["session"].as_str().unwrap().to_string();
    // Four messages and their answers of 150,000 signs each: more than Codex is given.
    for part in 0..4 {
        let text = format!("Long part {part}: {}", "x".repeat(150_000));
        host.send(&session, &text, &format!("long-{part}"));
        wait_for("the answer", || {
            host.conversation(&session).iter().any(|(role, text)| {
                role == "assistant" && text.starts_with(&format!("Heard: Long part {part}:"))
            })
        });
        wait_for("the agent to be done", || {
            row(&host, &session)["busy"] == false
        });
    }
    let ask = json!({"session": session, "backend": "codex", "model": "gpt-5.5",
                     "request_id": "move-long"});
    let done = transit(&host, ask);
    assert_eq!(done["phase"], "done", "{done}");
    assert_eq!(done["carried"]["summary"], "model", "{done}");
    let omitted = done["carried"]["omitted"].as_u64().unwrap();
    assert!(omitted > 0, "{done}");

    // The rollout opens with a separate reading of the older turns, then the newest part.
    let rollouts = setting.rollouts();
    assert_eq!(rollouts.len(), 1, "{rollouts:?}");
    let items: Vec<Value> = std::fs::read_to_string(&rollouts[0])
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str::<Value>(line).unwrap()["payload"].clone())
        .collect();
    let head = items[1]["content"][0]["text"].as_str().unwrap();
    assert_eq!(items[1]["role"], "user");
    assert!(
        head.starts_with("[Clarp: this conversation moved from Claude to Codex."),
        "{}",
        &head[..200.min(head.len())]
    );
    assert!(head.contains("from Clarp's record:]"));
    assert!(head.contains("Summary of the older parts."));
    let written = std::fs::read_to_string(&rollouts[0]).unwrap();
    assert!(
        written.contains("Long part 3: "),
        "the newest goes as it was"
    );
    assert!(
        !written.contains("Long part 0: "),
        "the oldest is in the summary"
    );
    assert_eq!(
        written.matches("You are about to move").count(),
        0,
        "the separate reading does not write a turn into the conversation"
    );
    assert!(
        host.conversation(&session)
            .iter()
            .any(|(role, text)| role == "system"
                && text.ends_with(&format!("its oldest {omitted} turns as a summary.")))
    );
}

#[test]
fn a_move_forgets_which_model_answered_on_the_tool_it_left() {
    let setting = Setting::new("agent-transit-answered");
    let host = setting.start();
    // Set to no model: the row shows the model that answered last.
    let made = host.post("/agents", json!({"name": "Shown", "backend": "claude"}));
    let session = made["session"].as_str().unwrap().to_string();
    talked(&host, &session);
    wait_for("the model that answered", || {
        row(&host, &session)["model"] == "claude-stand-in"
    });
    let ask = json!({"session": session, "backend": "codex", "model": "",
                     "request_id": "move-answered"});
    let done = transit(&host, ask);
    assert_eq!(done["phase"], "done", "{done}");
    // Nothing has answered on Codex yet: the row names no model, not Claude's.
    let after = row(&host, &session);
    assert_eq!(after["backend"], "codex");
    assert_eq!(after["model"], "", "{after}");
    // Nor once the Host is started again and reads the turns' ends from the log.
    drop(host);
    let host = setting.start();
    let again = row(&host, &session);
    assert_eq!(again["backend"], "codex");
    assert_eq!(again["model"], "", "{again}");
}

#[test]
fn a_failed_transit_returns_waiting_messages_to_the_source_backend() {
    let setting = Setting::new("agent-transit-refused");
    let host = setting.start();
    let made = host.post("/agents", json!({"name": "Stayer", "backend": "claude"}));
    let session = made["session"].as_str().unwrap().to_string();
    talked(&host, &session);
    let conversation = row(&host, &session)["conversation_id"].clone();

    // Codex's index has a column this Host cannot fill: the carry fails and takes back what
    // it wrote; the agent stays on its tool, under its name, and the chat says why.
    let index = setting.home.join(".codex").join("state_5.sqlite");
    let db = rusqlite::Connection::open(&index).unwrap();
    db.execute_batch(
        "CREATE TABLE threads (id TEXT PRIMARY KEY, rollout_path TEXT NOT NULL,
         created_at INTEGER NOT NULL, updated_at INTEGER NOT NULL, source TEXT NOT NULL,
         model_provider TEXT NOT NULL, cwd TEXT NOT NULL, title TEXT NOT NULL,
         sandbox_policy TEXT NOT NULL, approval_mode TEXT NOT NULL, unknown_now TEXT NOT NULL);",
    )
    .unwrap();
    drop(db);
    let hold = setting.place.root.join("hold");
    std::fs::write(&hold, "").unwrap();
    host.send(&session, "Take your time.", "bc-2");
    wait_for("the turn to run", || row(&host, &session)["busy"] == true);
    wait_for("source tool work before Transit", || {
        setting.place.root.join("source-held").exists()
    });
    queue_for_transit(
        &host,
        &session,
        "bc-later",
        "Waiting through a failed switch.",
    );
    let ask = json!({"session": session, "backend": "codex", "model": "gpt-5.5",
                     "request_id": "stay-1"});
    let (status, began) = host.ask("POST", "/agent-transit", Some(&ask));
    assert_eq!(status, 202, "{began}");
    std::fs::remove_file(hold).unwrap();
    let failed = finished_transit(&host, &session, began["transit_id"].as_str().unwrap());
    assert_eq!(failed["phase"], "failed", "{failed}");
    assert!(failed["error"].as_str().unwrap().contains("unknown_now"));
    assert!(setting.rollouts().is_empty());
    let after = row(&host, &session);
    assert_eq!(after["backend"], "claude");
    assert_eq!(after["conversation_id"], conversation);
    assert!(
        host.conversation(&session)
            .iter()
            .any(|(role, text)| role == "system"
                && text.starts_with(
                    "Couldn't move to Codex: the conversation couldn't be written for Codex. \
                     Still on Claude"
                )),
        "{:?}",
        host.conversation(&session)
    );

    wait_for("the queue to run on the source", || {
        host.conversation(&session).iter().any(|(role, text)| {
            role == "assistant" && text == "Heard: Waiting through a failed switch."
        })
    });
    wait_for("the source to return to idle", || {
        row(&host, &session)["busy"] == false
    });

    // Asked wrongly: refused before anything is done.
    let refusal = |ask: Value| {
        let (status, said) = host.ask("POST", "/agent-transit", Some(&ask));
        (status, said["error"].as_str().unwrap_or("").to_string())
    };
    let other = |more: Value| {
        let mut ask = json!({"session": session, "request_id": "x"});
        for (key, value) in more.as_object().unwrap() {
            ask[key] = value.clone();
        }
        ask
    };
    assert_eq!(
        refusal(other(json!({"backend": "nothing"}))),
        (400, "unknown_backend".into())
    );
    assert_eq!(
        refusal(other(json!({"backend": "codex", "model": "no-such-model"}))),
        (400, "unknown_model".into())
    );
    assert_eq!(
        refusal(other(json!({"backend": "muse", "model": ""}))),
        (400, "backend_unavailable".into())
    );
    assert_eq!(
        refusal(other(json!({"backend": "claude", "model": ""}))),
        (400, "same_backend_and_model".into())
    );
    let (status, _) = host.ask("GET", "/agent-transit?transit_id=nothing", None);
    assert_eq!(status, 404);
    // And the agent still answers on its own tool.
    host.send(&session, "Still there?", "bc-3");
    wait_for("its answer", || {
        host.conversation(&session)
            .iter()
            .any(|(_, text)| text == "Heard: Still there?")
    });
}

/// Run inside the isolated Docker replay (no route to an installed Host).
#[test]
#[ignore = "disposable Docker Host replay"]
fn transit_preserves_chat_list_promotion() {
    assert!(std::path::Path::new("/.dockerenv").exists());
    assert_eq!(std::fs::read_dir("/sys/class/net").unwrap().count(), 1);
    assert!(std::path::Path::new("/sys/class/net/lo").exists());
    let setting = Setting::new("transit-preview");
    let start = || {
        let host = setting.start();
        let addr: std::net::SocketAddr = host.address.parse().unwrap();
        assert!(addr.ip().is_loopback() && addr.port() != 7690);
        host
    };
    let host = start();
    let create = |name| {
        host.post("/agents", json!({"name":name,"backend":"claude"}))["session"]
            .as_str()
            .unwrap()
            .to_owned()
    };
    let a = create("Fixture A");
    let b = create("Fixture B");
    let audit = create("Fixture Audit");
    let fields = |r: &Value| {
        json!({
            "last_message_id": r["last_message_id"], "last_message": r["last_message"],
            "last_message_preview": r["last_message_preview"], "last_activity": r["last_activity"]
        })
    };
    let move_agent = |s: &str| {
        let done = transit(
            &host,
            json!({"session":s,"backend":"codex","model":"gpt-5.5","request_id":format!("move-{s}")}),
        );
        assert_eq!(done["phase"], "done", "{done}");
    };
    let empty = fields(&row(&host, &audit));
    assert_eq!(empty["last_message_id"], "");
    assert!(empty["last_message_preview"].is_null());
    move_agent(&audit);
    assert_eq!(fields(&row(&host, &audit)), empty);
    let heard = host.listen_at("/events?live=&visible=&live_change=1&chat_previews=1");
    wait_for("preview stream", || {
        heard
            .lock()
            .unwrap()
            .iter()
            .any(|e| e["type"] == "agent-roster")
    });
    talked(&host, &a);
    let before = row(&host, &a);
    let a1 = fields(&before);
    talked(&host, &b);
    let b2 = fields(&row(&host, &b));
    assert!(b2["last_activity"].as_i64().unwrap() > a1["last_activity"].as_i64().unwrap());
    move_agent(&a);
    let after = row(&host, &a);
    assert_eq!(fields(&after), a1);
    assert!(after["head_revision"].as_u64() > before["head_revision"].as_u64());
    let log = host.turns(&a);
    let notice = log.iter().find(|r| r["kind"] == "agent-transit").unwrap();
    let at_revision = |revision: &Value| {
        heard
            .lock()
            .unwrap()
            .iter()
            .rev()
            .find(|e| {
                e["session"] == a
                    && e["kind"] == "preview"
                    && &e["fields"]["head_revision"] == revision
            })
            .map(|e| fields(&e["fields"]))
    };
    wait_for("audit invalidation with stable SSE preview", || {
        at_revision(&after["head_revision"]) == Some(a1.clone())
    });
    eprintln!(
        "A@t1={a1} B@t2={b2} transit@t3={notice} revisions={} -> {} SSE={a1}",
        before["head_revision"], after["head_revision"]
    );
    drop(host);
    let host = start();
    wait_for("cold snapshot", || {
        fields(&row(&host, &a)) == a1 && fields(&row(&host, &b)) == b2
    });
    assert_eq!(fields(&row(&host, &audit)), empty);
    // Keep the answer pending so we observe the owner's actual row.
    program(
        &setting.codex,
        "#!/bin/sh\nif [ \"$1\" = --version ]; then echo 'codex-cli 0.167.1'; else exec sleep 60; fi\n",
    );
    let heard = host.listen_at("/events?live=&visible=&live_change=1&chat_previews=1");
    wait_for("second stream", || {
        heard
            .lock()
            .unwrap()
            .iter()
            .any(|e| e["type"] == "agent-roster")
    });
    host.send(&a, "Now on the literal owner line", "owner-literal");
    wait_for("real owner send", || {
        row(&host, &a)["last_message_preview"]["own"] == true
    });
    let a4 = fields(&row(&host, &a));
    assert_eq!(
        a4["last_message_preview"]["text"],
        "Now on the literal owner line"
    );
    assert!(a4["last_activity"].as_i64().unwrap() > b2["last_activity"].as_i64().unwrap());
    wait_for("SSE owner send", || {
        heard
            .lock()
            .unwrap()
            .iter()
            .any(|e| e["session"] == a && e["kind"] == "preview" && fields(&e["fields"]) == a4)
    });
    eprintln!("cold A={a1} cold B={b2} audit-only={empty} A@t4={a4}");
}
