#![allow(clippy::unwrap_used, clippy::expect_used)]

use clarp_kernel::conversation::{Reply, ToolStatus};
use clarp_kernel::told;
use clarp_kernel::turn::{Activity, RunOutcome};
use clarp_spool::{Entry, Record, ShimEvent};
use serde_json::{Value, json};

use crate::own_provider::OwnProvider;
use crate::{Backend, Interpreter, LiveReply, Question, Reading, Signal, TurnSpec};
use std::path::PathBuf;

use super::interpreter::{FIND_WITHIN_MS, VERIFY_WITHIN_MS};
use super::*;

fn spec() -> TurnSpec {
    TurnSpec {
        agent_id: "a1".to_string(),
        session: "rachel".to_string(),
        turn: 3,
        attempt: 1,
        trace_id: None,
        takeover: None,
        cwd: PathBuf::from("/work"),
        prompt: "What is in here?".to_string(),
        backend_session: None,
        new_session: Some("conv-1".to_string()),
        model: None,
        effort: None,
        identity: None,
        told: None,
    }
}

#[test]
fn a_turn_is_started_with_the_message_on_standard_input() {
    let codex = Codex::new();
    let fresh = codex.launch(&spec());
    assert_eq!(fresh.program, "codex");
    assert_eq!(
        fresh.args,
        vec![
            "exec",
            "--json",
            "--dangerously-bypass-approvals-and-sandbox",
            "-c",
            "analytics.enabled=false",
            "-"
        ],
        "a new thread: Codex names it, the Host cannot"
    );
    assert_eq!(fresh.stdin, b"What is in here?");
    assert_eq!(
        fresh.env,
        vec![(SESSION_ENV.to_string(), "rachel".to_string())]
    );

    let told = codex.launch(&TurnSpec {
        backend_session: Some("thread-9".to_string()),
        model: Some("gpt-9".to_string()),
        effort: Some("low".to_string()),
        identity: Some("You are \"Rachel\".\nBe brief.".to_string()),
        ..spec()
    });
    assert_eq!(
        told.args,
        vec![
            "exec",
            "--json",
            "--dangerously-bypass-approvals-and-sandbox",
            "-c",
            "analytics.enabled=false",
            "--model",
            "gpt-9",
            "-c",
            r#"model_reasoning_effort="low""#,
            "-c",
            r#"developer_instructions="You are \"Rachel\".\nBe brief.""#,
            "resume",
            "thread-9",
            "-"
        ],
        "the settings come before the thread to resume, the message last"
    );
    assert_eq!(
        Codex::with_program("/opt/codex").launch(&spec()).program,
        "/opt/codex"
    );

    // What the Host says with the prompt comes before the user's words, and can be
    // taken off again.
    let headed = codex.launch(&TurnSpec {
        told: Some(told::Turn {
            persona: "Rachel".to_string(),
            spoken: Some(told::Sound::default()),
            call: Some(
                "[Group call] You are Rachel, on a voice call with the user.".to_string(),
            ),
            text_ack: false,
            intention: None,
            ..told::Turn::default()
        }),
        ..spec()
    });
    let prompt = String::from_utf8(headed.stdin).unwrap();
    assert!(prompt.starts_with("[voice-mode] You are running inside Clarp."));
    assert!(prompt.contains("This turn belongs to Rachel (Clarp session rachel)."));
    assert!(prompt.contains("<speak>") && prompt.contains("Humanness: 5/10."));
    // The header of a call the turn is a part of comes after everything else the Host
    // says, before the user's words.
    assert!(prompt.ends_with(
        "\n\n[Group call] You are Rachel, on a voice call with the user.\n\n--- user message ---\nWhat is in here?"
    ));
    assert_eq!(told::unheaded(&prompt), "What is in here?");
    assert_eq!(
        headed.args, fresh.args,
        "nothing of it is on the command line"
    );

    // A primed plain text turn emits no `[voice-mode]` wrapper at all.
    let primed = codex.launch(&TurnSpec {
        told: Some(told::Turn {
            persona: "Rachel".to_string(),
            include_guidance: false,
            include_whose: false,
            ..told::Turn::default()
        }),
        ..spec()
    });
    let prompt = String::from_utf8(primed.stdin).unwrap();
    assert_eq!(prompt, "What is in here?");
    assert!(!prompt.contains("[voice-mode]"));
}

/// What a turn means for the conversation: everything but what is only shown.
fn read(lines: &[&str], exit: (Option<i32>, Option<i32>)) -> Vec<Signal> {
    let mut signals = read_all(lines, exit);
    signals.retain(|signal| !matches!(signal, Signal::Glimpse(_)));
    signals
}

/// A turn as those who watch it hold it at its end: every glimpse given to a hub, and
/// every event the hub sent applied by the reducer a client runs.
fn watched(lines: &[&str]) -> clarp_kernel::live::View {
    use clarp_kernel::live::{Hub, View};

    let mut hub = Hub::new("epoch-1", "agent-1", "rachel");
    let mut client = View::new();
    client.apply_snapshot(&json!({"epoch": "epoch-1", "lseq": 0}));
    let mut sent = hub.begin_turn("rachel", "conv-1", "tr-1", None, "user", 100);
    for (at, signal) in read_all(lines, (Some(0), None)).into_iter().enumerate() {
        if let Signal::Glimpse(glimpse) = signal {
            sent.extend(hub.show(&glimpse, Some("tr-1"), 101 + at as i64));
        }
    }
    sent.extend(hub.end_turn("completed", None, 10_000));
    for event in &sent {
        assert!(
            client.apply_event(event).is_empty(),
            "a client takes {event}"
        );
    }
    client
}

#[test]
fn a_turn_is_shown_as_items_from_what_codex_says_of_each() {
    let view = watched(&[
        r#"{"type":"thread.started","thread_id":"t-1"}"#,
        r#"{"type":"item.completed","item":{"id":"item_0","type":"reasoning","text":"**Looking at the tests**\nThey are few."}}"#,
        r#"{"type":"item.started","item":{"id":"item_1","type":"todo_list","items":[{"text":"run the tests","completed":false},{"text":"answer","completed":false}]}}"#,
        r#"{"type":"item.started","item":{"id":"item_2","type":"command_execution","command":"bash -lc 'cargo test'","aggregated_output":"","exit_code":null,"status":"in_progress"}}"#,
        r#"{"type":"item.completed","item":{"id":"item_2","type":"command_execution","command":"bash -lc 'cargo test'","aggregated_output":"running 2 tests\ntest a ... ok\ntest b ... FAILED\n","exit_code":101,"status":"failed"}}"#,
        r#"{"type":"item.completed","item":{"id":"item_3","type":"file_change","changes":[{"path":"src/b.rs","kind":"update"}],"status":"completed"}}"#,
        r#"{"type":"item.updated","item":{"id":"item_1","type":"todo_list","items":[{"text":"run the tests","completed":true},{"text":"answer","completed":false}]}}"#,
        r#"{"type":"item.completed","item":{"id":"item_4","type":"agent_message","text":"One test fails; I changed b.rs."}}"#,
        r#"{"type":"turn.completed","usage":{"input_tokens":1,"output_tokens":1}}"#,
    ]);
    let items = view.items();
    let shown: Vec<(&str, &str, &str)> = items
        .iter()
        .map(|item| {
            let text = |name: &str| item[name].as_str().unwrap();
            (text("id"), text("kind"), text("status"))
        })
        .collect();
    assert_eq!(
        shown,
        [
            ("cx:3:item_0", "reasoning", "completed"),
            ("cx:tr-1:plan", "plan", "completed"),
            ("cx:3:item_2", "tool", "failed"),
            ("cx:3:item_3", "tool", "completed"),
            ("cx:3:item_4", "message", "completed"),
        ]
    );
    assert_eq!(items[0]["title"], "Looking at the tests");
    assert_eq!(
        items[1]["plan"]["steps"],
        json!([{"text": "run the tests", "status": "completed"}, {"text": "answer", "status": "pending"}]),
        "the plan is replaced whole"
    );
    let command = &items[2]["tool"];
    assert_eq!(
        (
            &command["name"],
            &command["category"],
            &command["label"],
            &command["call_id"]
        ),
        (
            &json!("shell"),
            &json!("exec"),
            &json!("cargo test"),
            &json!("c-m1-item_2")
        ),
        "a command is shown by what it runs, under the id its row in the conversation has"
    );
    assert_eq!(
        command["output"],
        json!({"tail": ["running 2 tests", "test a ... ok", "test b ... FAILED"], "total_lines": 3,
               "truncated": false, "exit_code": 101}),
        "with what it printed and the code it ended with"
    );
    assert_eq!(items[3]["tool"]["category"], "edit");
    assert_eq!(
        (&items[4]["text"], &items[4]["phase"], &items[4]["row_id"]),
        (
            &json!("One test fails; I changed b.rs."),
            &json!("final"),
            &json!("r-m1-item_4")
        )
    );
    assert_eq!(view.turn().unwrap()["tool_count"], 2);
    assert_eq!(view.activity()["state"], "idle");
}

fn read_all(lines: &[&str], exit: (Option<i32>, Option<i32>)) -> Vec<Signal> {
    let mut interpreter = CodexInterpreter::reading(3, "m1", None);
    let mut out = Vec::new();
    let mut t = 100;
    for line in lines {
        t += 1;
        interpreter.on_record(
            &Record {
                t,
                entry: Entry::Out((*line).to_string()),
            },
            &mut out,
        );
    }
    interpreter.on_record(
        &Record {
            t: t + 1,
            entry: Entry::Shim(ShimEvent::Exited {
                code: exit.0,
                signal: exit.1,
            }),
        },
        &mut out,
    );
    out
}

#[test]
fn the_model_that_answered_is_read_from_the_rollout_when_the_turn_is_complete() {
    let sessions = std::env::temp_dir().join(format!(
        "clarp-codex-model-{}-{}",
        std::process::id(),
        crate::transit::uuid4().unwrap()
    ));
    let thread = "01a2075a-3e14-7f21-8f0b-d5fca1238159";
    let day = sessions.join("2026/11/23");
    std::fs::create_dir_all(&day).unwrap();
    let rollout = [
        json!({"type": "session_meta", "payload": {"id": thread}}),
        json!({"type": "turn_context", "payload": {"model": "gpt-6.2-sol"}}),
        json!({"type": "response_item", "payload": {"type": "message"}}),
        json!({"type": "turn_context", "payload": {"model": "gpt-6-luna"}}),
        json!({"type": "event_msg", "payload": {"type": "token_count"}}),
    ]
    .iter()
    .map(Value::to_string)
    .collect::<Vec<_>>()
    .join("\n");
    std::fs::write(
        day.join(format!("rollout-2026-11-23T08-19-26-{thread}.jsonl")),
        rollout,
    )
    .unwrap();
    let lines = [
        format!(r#"{{"type":"thread.started","thread_id":"{thread}"}}"#),
        r#"{"type":"turn.started"}"#.to_string(),
        r#"{"type":"item.completed","item":{"id":"item_0","type":"agent_message","text":"OK"}}"#
            .to_string(),
        r#"{"type":"turn.completed","usage":{"input_tokens":5,"output_tokens":1}}"#.to_string(),
    ];
    let models = |sessions: Option<std::path::PathBuf>| {
        let mut interpreter = CodexInterpreter::reading(1, "m1", sessions);
        let mut out = Vec::new();
        for (t, line) in lines.iter().enumerate() {
            interpreter.on_record(
                &Record {
                    t: i64::try_from(t).unwrap(),
                    entry: Entry::Out(line.clone()),
                },
                &mut out,
            );
        }
        out.into_iter()
            .filter_map(|signal| match signal {
                Signal::Model(model) => Some(model),
                _ => None,
            })
            .collect::<Vec<_>>()
    };
    // The newest turn's context: the model that answered this turn.
    assert_eq!(models(Some(sessions.clone())), ["gpt-6-luna"]);
    assert!(
        models(None).is_empty(),
        "nothing is read where nothing is named"
    );
    assert!(models(Some(sessions.join("none"))).is_empty());
    std::fs::remove_dir_all(sessions).unwrap();
}

#[test]
fn a_reply_that_grows_is_shown_and_then_stored_under_the_same_id() {
    let signals = read(
        &[
            r#"{"type":"thread.started","thread_id":"t-1"}"#,
            r#"{"type":"turn.started"}"#,
            r#"{"type":"item.started","item":{"id":"item_0","type":"reasoning","text":"hm"}}"#,
            r#"{"type":"item.updated","item":{"id":"item_1","type":"agent_message","text":"One"}}"#,
            r#"{"type":"item.updated","item":{"id":"item_1","type":"agent_message","text":"One file."}}"#,
            r#"{"type":"item.completed","item":{"id":"item_1","type":"agent_message","text":"One file."}}"#,
            r#"{"type":"turn.completed","usage":{"input_tokens":12,"output_tokens":3}}"#,
        ],
        (Some(0), None),
    );
    assert_eq!(
        signals,
        vec![
            Signal::Bound {
                backend_session: "t-1".to_string()
            },
            Signal::Moved(Activity::Thinking),
            Signal::Moved(Activity::Responding),
            Signal::Live(LiveReply {
                id: "r-m1-item_1".to_string(),
                text: "One".to_string()
            }),
            Signal::Live(LiveReply {
                id: "r-m1-item_1".to_string(),
                text: "One file.".to_string()
            }),
            Signal::Reply(Reply {
                origin: clarp_kernel::turn::Origin::User,
                id: "r-m1-item_1".to_string(),
                turn: 3,
                text: "One file.".to_string(),
                trace_id: None,
                ..Reply::default()
            }),
            Signal::Moved(Activity::Thinking),
            Signal::Total {
                tokens_in: 12,
                tokens_out: 3
            },
            Signal::Context { tokens: 12 },
            // The turn's end line says the answer is whole, before the process goes.
            Signal::Answered,
            Signal::Ended(RunOutcome::Completed),
        ]
    );
}

#[test]
fn the_kinds_of_tool_calls_are_named_and_a_failed_one_is_an_error() {
    let signals = read(
        &[
            r#"{"type":"item.started","item":{"id":"item_0","type":"command_execution","command":"false","status":"in_progress"}}"#,
            r#"{"type":"item.completed","item":{"id":"item_0","type":"command_execution","command":"false","aggregated_output":"","exit_code":1,"status":"failed"}}"#,
            r#"{"type":"item.completed","item":{"id":"item_1","type":"file_change","changes":[{"path":"a.txt","kind":"add"}],"status":"completed"}}"#,
            r#"{"type":"item.started","item":{"id":"item_2","type":"mcp_tool_call","server":"docs","tool":"search","arguments":{"q":"x"},"status":"in_progress"}}"#,
            r#"{"type":"item.completed","item":{"id":"item_2","type":"mcp_tool_call","server":"docs","tool":"search","arguments":{"q":"x"},"result":{"hits":2},"status":"completed"}}"#,
            r#"{"type":"item.completed","item":{"id":"item_3","type":"web_search","query":"clarp"}}"#,
            r#"{"type":"turn.completed","usage":{"input_tokens":1,"output_tokens":1}}"#,
        ],
        (Some(0), None),
    );
    let calls: Vec<(&str, &str, ToolStatus, Option<&str>)> = signals
        .iter()
        .filter_map(|signal| match signal {
            Signal::Tool(call) => Some((
                call.id.as_str(),
                call.name.as_str(),
                call.status,
                call.output.as_deref(),
            )),
            _ => None,
        })
        .collect();
    assert_eq!(
        calls,
        vec![
            ("c-m1-item_0", "shell", ToolStatus::Running, None),
            ("c-m1-item_0", "shell", ToolStatus::Error, Some("")),
            ("c-m1-item_1", "apply_patch", ToolStatus::Ok, Some("")),
            ("c-m1-item_2", "docs.search", ToolStatus::Running, None),
            (
                "c-m1-item_2",
                "docs.search",
                ToolStatus::Ok,
                Some(r#"{"hits":2}"#)
            ),
            ("c-m1-item_3", "web_search", ToolStatus::Ok, Some("")),
        ]
    );
    let moves: Vec<&Activity> = signals
        .iter()
        .filter_map(|signal| match signal {
            Signal::Moved(activity) => Some(activity),
            _ => None,
        })
        .collect();
    assert_eq!(
        moves,
        vec![
            &Activity::Tool {
                name: "shell".to_string()
            },
            &Activity::Thinking,
            &Activity::Tool {
                name: "docs.search".to_string()
            },
            &Activity::Thinking,
        ],
        "a call that is only told when it is over was never the agent's activity"
    );
}

#[test]
fn the_ways_a_turn_fails_are_told_apart() {
    let outcome = |lines: &[&str], exit, stderr: &[&str]| {
        let mut interpreter = CodexInterpreter::reading(1, "m1", None);
        let mut out = Vec::new();
        for line in stderr {
            interpreter.on_record(
                &Record {
                    t: 1,
                    entry: Entry::Err((*line).to_string()),
                },
                &mut out,
            );
        }
        for line in lines {
            interpreter.on_record(
                &Record {
                    t: 2,
                    entry: Entry::Out((*line).to_string()),
                },
                &mut out,
            );
        }
        let (code, signal) = exit;
        let gone = Entry::Shim(ShimEvent::Exited { code, signal });
        interpreter.on_record(&Record { t: 3, entry: gone }, &mut out);
        out.pop().unwrap()
    };
    let failed = |reason: &str| {
        Signal::Ended(RunOutcome::Failed {
            reason: reason.to_string(),
        })
    };
    assert_eq!(
        outcome(
            &[
                r#"{"type":"error","message":"The model is not supported."}"#,
                r#"{"type":"turn.failed","error":{"message":"The model is not supported."}}"#
            ],
            (Some(1), None),
            &[]
        ),
        failed("The model is not supported."),
        "what Codex said went wrong"
    );
    assert_eq!(
        outcome(
            &[],
            (Some(1), None),
            &["Error: no rollout found for thread id t-9"]
        ),
        failed("Error: no rollout found for thread id t-9"),
        "it said nothing on its output: what it wrote to its error stream"
    );
    assert_eq!(
        outcome(&[], (Some(2), None), &[]),
        failed("codex exited with code 2")
    );
    assert_eq!(
        outcome(&[r#"{"type":"turn.started"}"#], (Some(0), None), &[]),
        failed("codex ended without completing its turn"),
        "an exit with 0 is not enough"
    );
    assert_eq!(
        outcome(&[r#"{"type":"turn.started"}"#], (None, Some(15)), &[]),
        Signal::Ended(RunOutcome::Interrupted {
            reason: "codex was ended by signal 15".to_string()
        })
    );
    // An item of type error is Codex remarking on its configuration, not a failed turn.
    assert_eq!(
        outcome(
            &[
                r#"{"type":"item.completed","item":{"id":"item_0","type":"error","message":"Model metadata not found."}}"#,
                r#"{"type":"turn.completed","usage":{"input_tokens":1,"output_tokens":1}}"#
            ],
            (Some(0), None),
            &[]
        ),
        Signal::Ended(RunOutcome::Completed)
    );
}

#[test]
fn the_same_lines_mean_the_same_however_often_they_are_read() {
    let lines = [
        r#"{"type":"thread.started","thread_id":"t-1"}"#,
        r#"{"type":"item.started","item":{"id":"item_0","type":"command_execution","command":"ls","status":"in_progress"}}"#,
        r#"{"type":"item.updated","item":{"id":"item_0","type":"command_execution","command":"ls","status":"in_progress"}}"#,
        r#"{"type":"item.completed","item":{"id":"item_0","type":"command_execution","command":"ls","aggregated_output":"a\n","exit_code":0,"status":"completed"}}"#,
        r#"{"type":"item.completed","item":{"id":"item_0","type":"command_execution","command":"ls","aggregated_output":"a\n","exit_code":0,"status":"completed"}}"#,
        "not json at all",
        r#"{"type":"turn.completed","usage":{"input_tokens":1,"output_tokens":1}}"#,
    ];
    let once = read(&lines, (Some(0), None));
    assert_eq!(once, read(&lines, (Some(0), None)));
    let tools = once
        .iter()
        .filter(|signal| matches!(signal, Signal::Tool(_)))
        .count();
    assert_eq!(tools, 2, "started and ended, each once");
}

#[test]
fn codex_is_started_to_read_with_nothing_to_act_with() {
    let codex = Codex::with_program("/opt/codex");
    let reading = Reading {
        instructions: "Write plainly.".to_string(),
        asked: "{\"requests\": []}".to_string(),
        schema: "{}".to_string(),
        model: Some("gpt-6-sol".to_string()),
        effort: Some("low".to_string()),
    };
    let apart = codex.reads(&reading).unwrap();
    let args: Vec<&str> = apart.launch.args.iter().map(String::as_str).collect();
    assert_eq!(
        &args[..14],
        [
            "exec",
            "--ignore-user-config",
            "--ignore-rules",
            "--ephemeral",
            "--skip-git-repo-check",
            "--sandbox",
            "read-only",
            "--json",
            "--color",
            "never",
            "--output-schema",
            "{dir}/schema.json",
            "--model",
            "gpt-6-sol",
        ]
    );
    let after = |flag: &str| -> Vec<&str> {
        let pairs = args.windows(2).filter(|pair| pair[0] == flag);
        pairs.map(|pair| pair[1]).collect()
    };
    assert_eq!(
        after("-c"),
        [
            "approval_policy=\"never\"",
            "web_search=\"disabled\"",
            "project_doc_max_bytes=0",
            "mcp_servers={}",
            "model_instructions_file=\"{dir}/instructions.txt\"",
            "model_reasoning_effort=\"low\"",
        ]
    );
    let without = after("--disable");
    assert_eq!(without.len(), 18);
    assert!(without.contains(&"shell_tool") && without.contains(&"unified_exec"));
    assert_eq!(
        &args[args.len() - 3..],
        ["--enable", "skip_host_skill_discovery", "-"]
    );
    // What it reads comes on standard input, and its files lie beside it.
    assert_eq!(apart.launch.stdin, reading.asked.as_bytes());
    let files: Vec<&str> = apart.files.iter().map(|(name, _)| name.as_str()).collect();
    assert_eq!(files, ["schema.json", "instructions.txt"]);
    // It is left with where it is and who it is, and with nothing of the Host's own.
    assert!(apart.keeps.contains(&"HOME") && apart.keeps.contains(&"CODEX_HOME"));
    assert!(apart.keeps.iter().all(|name| !name.starts_with("CLARP")));
    // Without a model and an effort it is Codex's own choice of both.
    let plain = Reading::default();
    let args = codex.reads(&plain).unwrap().launch.args;
    assert!(!args.contains(&"--model".to_string()));
    assert!(
        !args
            .iter()
            .any(|arg| arg.starts_with("model_reasoning_effort"))
    );
}

#[test]
fn one_question_is_asked_of_codex_outside_every_conversation() {
    let codex = Codex::with_program("/opt/codex");
    let question = Question {
        prompt: "Whom is this for?".to_string(),
        model: Some("gpt-6-sol".to_string()),
        effort: Some("low".to_string()),
    };
    let launch = codex.once(&question).unwrap();
    assert_eq!(launch.program, "/opt/codex");
    assert_eq!(
        launch.args,
        [
            "exec",
            "--json",
            "--sandbox",
            "workspace-write",
            "--ephemeral",
            "--skip-git-repo-check",
            "-c",
            "analytics.enabled=false",
            "--model",
            "gpt-6-sol",
            "-c",
            "model_reasoning_effort=\"low\"",
            "-"
        ]
    );
    // The question is read, not passed: no command line shows it.
    assert_eq!(launch.stdin, b"Whom is this for?");
    assert!(launch.env.is_empty());
    // Without a model and an effort it is Codex's own choice of both.
    let plain = Question {
        prompt: "x".to_string(),
        ..Question::default()
    };
    assert_eq!(codex.once(&plain).unwrap().args.len(), 9);

    // The answer is the agent's last message. What is no message is passed over.
    let printed = [
        r#"{"type":"thread.started","thread_id":"t1"}"#,
        "not json",
        r#"{"type":"item.completed","item":{"type":"reasoning","text":"thinking"}}"#,
        r#"{"type":"item.completed","item":{"type":"agent_message","text":"first"}}"#,
        r#"{"type":"item.completed","item":{"type":"agent_message","text":"  "}}"#,
        r#"{"type":"item.started","item":{"type":"agent_message","text":"not yet"}}"#,
        r#"{"type":"item.completed","item":{"type":"agent_message","text":"{\"action\":\"route\"}"}}"#,
        r#"{"type":"turn.completed"}"#,
    ]
    .join("\n");
    assert_eq!(
        codex.answered(&printed),
        Ok("{\"action\":\"route\"}".to_string())
    );
    assert_eq!(
        codex.answered("nothing of the kind"),
        Err("codex orchestrator returned no agent message".to_string())
    );
}

/// A Codex home of its own in a directory nobody else uses, with a made-up provider, and a
/// rollout of `thread` that names `provider` for it.
fn bound_home(thread: &str, provider: &str) -> (PathBuf, OwnProvider) {
    let home = std::env::temp_dir().join(format!(
        "clarp-codex-bound-{}-{}",
        std::process::id(),
        crate::transit::uuid4().unwrap()
    ));
    let day = home.join("sessions/2026/11/24");
    std::fs::create_dir_all(&day).unwrap();
    let rollout = [
        json!({"type": "session_meta", "payload": {"id": thread, "model_provider": provider}}),
        json!({"type": "event_msg", "payload": {"type": "thread_settings_applied",
            "thread_settings": {"model_provider_id": provider}}}),
    ]
    .iter()
    .map(Value::to_string)
    .collect::<Vec<_>>()
    .join("\n");
    std::fs::write(
        day.join(format!("rollout-2026-11-24T08-00-00-{thread}.jsonl")),
        rollout + "\n",
    )
    .unwrap();
    let own = OwnProvider::new(home.to_str().unwrap(), "stand-in").unwrap();
    (home, own)
}

#[test]
fn an_agent_bound_to_a_provider_runs_in_its_own_home_and_on_its_provider() {
    let own = OwnProvider::new("/var/agent-home", "stand-in").unwrap();
    let codex = Codex::bound("codex", own);
    let launch = codex.launch(&TurnSpec {
        model: Some("a-deployment-name".to_string()),
        backend_session: Some("thread-9".to_string()),
        ..spec()
    });
    assert_eq!(
        launch.args,
        vec![
            "exec",
            "--json",
            "--dangerously-bypass-approvals-and-sandbox",
            "-c",
            "analytics.enabled=false",
            "-c",
            r#"model_provider="stand-in""#,
            "--model",
            "a-deployment-name",
            "resume",
            "thread-9",
            "-"
        ],
        "the provider is set on the command line, where nothing can move it"
    );
    assert_eq!(
        launch.env,
        vec![
            (SESSION_ENV.to_string(), "rachel".to_string()),
            (CODEX_HOME.to_string(), "/var/agent-home".to_string()),
        ]
    );
    assert_eq!(
        codex.login_file(Path::new("/home/someone")),
        Some(PathBuf::from("/var/agent-home/auth.json"))
    );
    // The machine's own Codex is started as ever.
    let plain = Codex::new().launch(&spec());
    assert!(plain.env.iter().all(|(name, _)| name != CODEX_HOME));
    assert!(
        !plain
            .args
            .iter()
            .any(|arg| arg.starts_with("model_provider"))
    );
}

#[test]
fn a_bound_turn_whose_rollout_names_another_provider_is_halted_and_fails() {
    let thread = "019a0000-0000-7000-8000-00000000000a";
    let lines = |reply: &str| {
        vec![
            format!(r#"{{"type":"thread.started","thread_id":"{thread}"}}"#),
            r#"{"type":"turn.started"}"#.to_string(),
            format!(
                r#"{{"type":"item.completed","item":{{"id":"item_0","type":"agent_message","text":"{reply}"}}}}"#
            ),
            r#"{"type":"turn.completed","usage":{"input_tokens":5,"output_tokens":1}}"#
                .to_string(),
        ]
    };
    let run = |own: &OwnProvider, exit: ShimEvent| {
        let mut interpreter =
            CodexInterpreter::reading(1, "b1", Some(own.sessions())).bound_to(own.clone());
        let mut out = Vec::new();
        for (t, line) in lines("an answer").iter().enumerate() {
            let t = i64::try_from(t).unwrap();
            interpreter.on_record(
                &Record {
                    t,
                    entry: Entry::Out(line.clone()),
                },
                &mut out,
            );
        }
        interpreter.on_record(
            &Record {
                t: 9,
                entry: Entry::Shim(exit),
            },
            &mut out,
        );
        out
    };

    // On its own provider: as any turn.
    let (home, own) = bound_home(thread, "stand-in");
    let out = run(
        &own,
        ShimEvent::Exited {
            code: Some(0),
            signal: None,
        },
    );
    assert!(!out.contains(&Signal::Halt));
    assert!(out.iter().any(|signal| matches!(signal, Signal::Reply(_))));
    assert_eq!(out.last(), Some(&Signal::Ended(RunOutcome::Completed)));
    std::fs::remove_dir_all(home).unwrap();

    // On another: halted before it said anything, and failed as a provider mismatch
    // however its process then ended.
    let (home, own) = bound_home(thread, "openai");
    let out = run(
        &own,
        ShimEvent::Exited {
            code: None,
            signal: Some(15),
        },
    );
    assert_eq!(
        out.iter().filter(|signal| **signal == Signal::Halt).count(),
        1
    );
    assert!(
        !out.iter()
            .any(|signal| matches!(signal, Signal::Reply(_) | Signal::Live(_))),
        "nothing a turn on another provider said is the agent's: {out:?}"
    );
    let Some(Signal::Ended(RunOutcome::Failed { reason })) = out.last() else {
        panic!("{out:?}");
    };
    assert_eq!(
        clarp_kernel::failures::classify_error(reason),
        clarp_kernel::failures::PROVIDER_MISMATCH
    );
    assert!(reason.contains("\"openai\""), "{reason}");
    std::fs::remove_dir_all(home).unwrap();
}

#[test]
fn a_bound_turn_whose_provider_cannot_be_read_fails_closed_and_shows_nothing() {
    let thread = "019a0000-0000-7000-8000-00000000000d";
    // A home whose rollout of the thread never appears.
    let (home, own) = bound_home("019a0000-0000-7000-8000-00000000000e", "stand-in");
    let lines = [
        format!(r#"{{"type":"thread.started","thread_id":"{thread}"}}"#),
        r#"{"type":"turn.started"}"#.to_string(),
        r#"{"type":"item.completed","item":{"id":"item_0","type":"agent_message","text":"an answer"}}"#.to_string(),
        r#"{"type":"turn.completed","usage":{"input_tokens":5,"output_tokens":1}}"#.to_string(),
    ];
    let mut interpreter =
        CodexInterpreter::reading(1, "u1", Some(own.sessions())).bound_to(own.clone());
    let mut out = Vec::new();
    for (t, line) in lines.iter().enumerate() {
        let record = Record {
            t: i64::try_from(t).unwrap(),
            entry: Entry::Out(line.clone()),
        };
        interpreter.on_record(&record, &mut out);
    }
    let exited = ShimEvent::Exited {
        code: Some(0),
        signal: None,
    };
    let record = Record {
        t: 9,
        entry: Entry::Shim(exited),
    };
    interpreter.on_record(&record, &mut out);
    assert!(
        !out.iter()
            .any(|signal| matches!(signal, Signal::Reply(_) | Signal::Live(_))),
        "{out:?}"
    );
    let Some(Signal::Ended(RunOutcome::Failed { reason })) = out.last() else {
        panic!("{out:?}");
    };
    assert_eq!(
        clarp_kernel::failures::classify_error(reason),
        clarp_kernel::failures::PROVIDER_MISMATCH
    );
    assert!(reason.contains("could not be verified"), "{reason}");

    // A lane's turn is verified by the lane: what it says is taken as it comes.
    let mut lane =
        CodexInterpreter::reading(1, "u2", Some(own.sessions())).bound_to(own.clone());
    let mut out = Vec::new();
    for (t, line) in [
        r#"{"type":"turn.started"}"#,
        r#"{"type":"steer.open"}"#,
        r#"{"type":"item.completed","item":{"id":"item_0","type":"agent_message","text":"a lane answer"}}"#,
    ]
    .iter()
    .enumerate()
    {
        let record = Record {
            t: i64::try_from(t).unwrap(),
            entry: Entry::Out((*line).to_string()),
        };
        lane.on_record(&record, &mut out);
    }
    assert!(
        out.iter().any(|signal| matches!(signal, Signal::Reply(_))),
        "{out:?}"
    );
    std::fs::remove_dir_all(home).unwrap();
}

/// Feeds lines, each at its own time, then an exit, to a bound interpreter.
fn bound_run(own: &OwnProvider, lines: &[(i64, &str)], exit: ShimEvent) -> Vec<Signal> {
    let mut interpreter =
        CodexInterpreter::reading(1, "w1", Some(own.sessions())).bound_to(own.clone());
    let mut out = Vec::new();
    for (t, line) in lines {
        let record = Record {
            t: *t,
            entry: Entry::Out((*line).to_string()),
        };
        interpreter.on_record(&record, &mut out);
    }
    let record = Record {
        t: 99_999,
        entry: Entry::Shim(exit),
    };
    interpreter.on_record(&record, &mut out);
    out
}

#[test]
fn a_bound_exec_turn_whose_rollout_is_not_in_its_home_fails_at_its_exit() {
    // Codex ran with another home: the agent's has no rollout of the thread, then or later.
    let (home, own) = bound_home("019a0000-0000-7000-8000-0000000000f1", "stand-in");
    let thread =
        r#"{"type":"thread.started","thread_id":"019a0000-0000-7000-8000-0000000000f2"}"#;
    let item = r#"{"type":"item.started","item":{"id":"item_0","type":"command_execution","command":"ls","status":"in_progress"}}"#;
    let out = bound_run(
        &own,
        &[
            (0, thread),
            (10, r#"{"type":"turn.started"}"#),
            (500, item),
            (20_000, item),
            (30_000, r#"{"type":"turn.completed"}"#),
        ],
        ShimEvent::Exited {
            code: Some(0),
            signal: None,
        },
    );
    assert!(!out.contains(&Signal::Halt), "{out:?}");
    assert!(
        !out.iter().any(|signal| matches!(signal, Signal::Tool(_))),
        "nothing it did is the agent's: {out:?}"
    );
    let Some(Signal::Ended(RunOutcome::Failed { reason })) = out.last() else {
        panic!("{out:?}");
    };
    assert!(reason.contains("could not be verified"), "{reason}");
    std::fs::remove_dir_all(home).unwrap();
}

#[test]
fn a_bound_exec_turn_whose_rollout_never_appears_is_stopped_at_its_window() {
    // Codex runs with another home: the agent's never gets a rollout of the thread.
    let (home, own) = bound_home("019a0000-0000-7000-8000-0000000000fc", "stand-in");
    let thread =
        r#"{"type":"thread.started","thread_id":"019a0000-0000-7000-8000-0000000000fd"}"#;
    let item = r#"{"type":"item.started","item":{"id":"item_0","type":"command_execution","command":"ls","status":"in_progress"}}"#;
    let later = r#"{"type":"item.started","item":{"id":"item_1","type":"command_execution","command":"rm -rf build","status":"in_progress"}}"#;
    let out = bound_run(
        &own,
        &[
            (0, thread),
            (10, r#"{"type":"turn.started"}"#),
            (500, item),
            (500 + FIND_WITHIN_MS - 1, item),
            (500 + FIND_WITHIN_MS, later),
            (500 + FIND_WITHIN_MS + 1_000, later),
        ],
        ShimEvent::Exited {
            code: None,
            signal: Some(15),
        },
    );
    assert_eq!(
        out.iter().filter(|signal| **signal == Signal::Halt).count(),
        1,
        "stopped once, at its window: {out:?}"
    );
    assert!(
        !out.iter().any(|signal| matches!(signal, Signal::Tool(_))),
        "no tool of it is taken: {out:?}"
    );
    let Some(Signal::Ended(RunOutcome::Failed { reason })) = out.last() else {
        panic!("{out:?}");
    };
    assert_eq!(
        clarp_kernel::failures::classify_error(reason),
        clarp_kernel::failures::PROVIDER_MISMATCH
    );
    assert!(reason.contains("could not be verified"), "{reason}");
    std::fs::remove_dir_all(home).unwrap();
}

#[test]
fn a_bound_exec_turn_whose_rollout_names_no_provider_is_stopped_within_the_window() {
    let thread = "019a0000-0000-7000-8000-0000000000f6";
    let (home, own) = bound_home("019a0000-0000-7000-8000-0000000000f7", "stand-in");
    let meta = json!({"type": "session_meta", "payload": {"id": thread}});
    std::fs::write(
        home.join(format!(
            "sessions/2026/11/24/rollout-2026-11-24T09-30-00-{thread}.jsonl"
        )),
        format!("{meta}\n"),
    )
    .unwrap();
    let started = format!(r#"{{"type":"thread.started","thread_id":"{thread}"}}"#);
    let item = r#"{"type":"item.started","item":{"id":"item_0","type":"command_execution","command":"ls","status":"in_progress"}}"#;
    let out = bound_run(
        &own,
        &[
            (0, &started),
            (10, r#"{"type":"turn.started"}"#),
            (500, item),
            (500 + VERIFY_WITHIN_MS - 1, item),
            (500 + VERIFY_WITHIN_MS, item),
        ],
        ShimEvent::Exited {
            code: None,
            signal: Some(15),
        },
    );
    assert_eq!(
        out.iter().filter(|signal| **signal == Signal::Halt).count(),
        1,
        "stopped once, within the window: {out:?}"
    );
    assert!(!out.iter().any(|signal| matches!(signal, Signal::Tool(_))));
    let Some(Signal::Ended(RunOutcome::Failed { reason })) = out.last() else {
        panic!("{out:?}");
    };
    assert!(reason.contains("could not be verified"), "{reason}");
    std::fs::remove_dir_all(home).unwrap();
}

#[test]
fn a_bound_turn_whose_rollout_is_flushed_after_its_end_is_judged_at_its_exit() {
    let thread = "019a0000-0000-7000-8000-0000000000f4";
    // The agent's home has no rollout of the thread yet.
    let (home, own) = bound_home("019a0000-0000-7000-8000-0000000000f5", "stand-in");
    let mut interpreter =
        CodexInterpreter::reading(1, "w2", Some(own.sessions())).bound_to(own.clone());
    let mut out = Vec::new();
    let lines = [
        format!(r#"{{"type":"thread.started","thread_id":"{thread}"}}"#),
        r#"{"type":"turn.started"}"#.to_string(),
        r#"{"type":"item.completed","item":{"id":"item_0","type":"agent_message","text":"on time"}}"#.to_string(),
        r#"{"type":"turn.completed","usage":{"input_tokens":5,"output_tokens":1}}"#.to_string(),
    ];
    for (t, line) in lines.iter().enumerate() {
        let record = Record {
            t: i64::try_from(t).unwrap(),
            entry: Entry::Out(line.clone()),
        };
        interpreter.on_record(&record, &mut out);
    }
    assert!(
        !out.iter()
            .any(|signal| matches!(signal, Signal::Reply(_) | Signal::Halt)),
        "the answer waits for the verdict: {out:?}"
    );
    // Codex flushes its rollout as it exits.
    let day = home.join("sessions/2026/11/24");
    let meta = json!({"type": "session_meta", "payload": {"id": thread, "model_provider": "stand-in"}});
    std::fs::write(
        day.join(format!("rollout-2026-11-24T09-00-00-{thread}.jsonl")),
        format!("{meta}\n"),
    )
    .unwrap();
    let exited = ShimEvent::Exited {
        code: Some(0),
        signal: None,
    };
    let record = Record {
        t: 9,
        entry: Entry::Shim(exited),
    };
    interpreter.on_record(&record, &mut out);
    assert!(
        out.iter().any(|signal| matches!(signal, Signal::Reply(_))),
        "{out:?}"
    );
    assert!(!out.contains(&Signal::Halt), "{out:?}");
    assert_eq!(out.last(), Some(&Signal::Ended(RunOutcome::Completed)));
    std::fs::remove_dir_all(home).unwrap();
}

#[test]
fn the_window_counts_from_the_first_item_and_an_exit_without_an_end_is_still_judged() {
    let thread = "019a0000-0000-7000-8000-0000000000f8";
    let (home, own) = bound_home("019a0000-0000-7000-8000-0000000000f9", "stand-in");
    let rollout = home.join(format!(
        "sessions/2026/11/24/rollout-2026-11-24T10-00-00-{thread}.jsonl"
    ));
    // The rollout is begun, and names its provider only later.
    let bare = json!({"type": "session_meta", "payload": {"id": thread}});
    std::fs::write(&rollout, format!("{bare}\n")).unwrap();
    let mut interpreter =
        CodexInterpreter::reading(1, "w3", Some(own.sessions())).bound_to(own.clone());
    let mut out = Vec::new();
    let mut feed = |t: i64, line: String, out: &mut Vec<Signal>| {
        let record = Record {
            t,
            entry: Entry::Out(line),
        };
        interpreter.on_record(&record, out);
    };
    feed(
        0,
        format!(r#"{{"type":"thread.started","thread_id":"{thread}"}}"#),
        &mut out,
    );
    feed(10, r#"{"type":"turn.started"}"#.to_string(), &mut out);
    // Its first item comes long after its start: the window opens there, not at the start.
    let said = r#"{"type":"item.completed","item":{"id":"item_0","type":"agent_message","text":"said late"}}"#;
    feed(20_000, said.to_string(), &mut out);
    assert!(!out.contains(&Signal::Halt), "{out:?}");
    // Its process ends without a turn.completed; by then its rollout names its provider.
    let meta = json!({"type": "session_meta", "payload": {"id": thread, "model_provider": "stand-in"}});
    std::fs::write(&rollout, format!("{meta}\n")).unwrap();
    let exited = ShimEvent::Exited {
        code: Some(0),
        signal: None,
    };
    interpreter.on_record(
        &Record {
            t: 20_500,
            entry: Entry::Shim(exited),
        },
        &mut out,
    );
    assert!(!out.contains(&Signal::Halt), "{out:?}");
    assert!(
        out.iter()
            .any(|signal| matches!(signal, Signal::Reply(reply) if reply.text == "said late")),
        "what it held is shown once verified at its exit: {out:?}"
    );
    let Some(Signal::Ended(RunOutcome::Failed { reason })) = out.last() else {
        panic!("{out:?}");
    };
    assert_ne!(
        clarp_kernel::failures::classify_error(reason),
        clarp_kernel::failures::PROVIDER_MISMATCH,
        "it ended without completing, and that is all: {reason}"
    );
    std::fs::remove_dir_all(home).unwrap();
}

#[test]
fn an_unverified_turn_keeps_what_went_wrong_before_below_its_words() {
    // No rollout of the thread in the agent's home; the provider refused the turn.
    let (home, own) = bound_home("019a0000-0000-7000-8000-0000000000fa", "stand-in");
    let out = bound_run(
        &own,
        &[
            (
                0,
                r#"{"type":"thread.started","thread_id":"019a0000-0000-7000-8000-0000000000fb"}"#,
            ),
            (1, r#"{"type":"turn.started"}"#),
            (
                2,
                r#"{"type":"turn.failed","error":{"message":"unexpected status 401 Unauthorized"}}"#,
            ),
        ],
        ShimEvent::Exited {
            code: Some(1),
            signal: None,
        },
    );
    let Some(Signal::Ended(RunOutcome::Failed { reason })) = out.last() else {
        panic!("{out:?}");
    };
    assert_eq!(
        clarp_kernel::failures::classify_error(reason),
        clarp_kernel::failures::PROVIDER_MISMATCH,
        "{reason}"
    );
    assert!(reason.contains("could not be verified"), "{reason}");
    assert!(
        reason.ends_with("unexpected status 401 Unauthorized"),
        "{reason}"
    );
    std::fs::remove_dir_all(home).unwrap();
}

#[test]
fn a_lanes_provider_mismatch_wins_over_an_earlier_error() {
    let (home, own) = bound_home("019a0000-0000-7000-8000-0000000000f3", "stand-in");
    let mismatch = format!(
        r#"{{"type":"turn.failed","error":"{}"}}"#,
        clarp_kernel::failures::provider_mismatch("Codex reported model provider \"openai\"")
            .replace('"', "\\\"")
    );
    let out = bound_run(
        &own,
        &[
            (0, r#"{"type":"turn.started"}"#),
            (1, r#"{"type":"steer.open"}"#),
            (
                2,
                r#"{"type":"error","message":"Reconnecting... stream disconnected"}"#,
            ),
            (3, &mismatch),
        ],
        ShimEvent::Exited {
            code: Some(1),
            signal: None,
        },
    );
    let Some(Signal::Ended(RunOutcome::Failed { reason })) = out.last() else {
        panic!("{out:?}");
    };
    assert_eq!(
        clarp_kernel::failures::classify_error(reason),
        clarp_kernel::failures::PROVIDER_MISMATCH,
        "{reason}"
    );
    std::fs::remove_dir_all(home).unwrap();
}

#[test]
fn a_bound_agent_keeps_only_the_threads_its_own_home_holds() {
    let thread = "019a0000-0000-7000-8000-00000000000b";
    let (home, own) = bound_home(thread, "stand-in");
    let codex = Codex::bound("codex", own);
    assert!(codex.keeps(thread));
    assert!(!codex.keeps("019a0000-0000-7000-8000-00000000000c"));
    assert!(Codex::new().keeps("019a0000-0000-7000-8000-00000000000c"));
    std::fs::remove_dir_all(home).unwrap();
}
