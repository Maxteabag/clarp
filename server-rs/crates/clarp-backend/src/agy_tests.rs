use std::path::PathBuf;

use super::*;

#[test]
fn a_conversation_is_kept_while_its_file_is_in_the_store() {
    let root = std::env::temp_dir().join(format!("clarp-agy-store-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    let base = root.join(OWN);
    let kept = |session: &str| crate::past::agy_kept(&base, session);
    // No store on this machine: nothing is known, and nothing counts as let go of.
    assert!(kept("c-1"));
    std::fs::create_dir_all(base.join("conversations")).unwrap();
    // A store without the conversation: Antigravity let go of it. What it leaves behind
    // elsewhere (its notes on the conversation) is no conversation.
    assert!(!kept("c-1"));
    std::fs::create_dir_all(base.join("brain/c-1")).unwrap();
    assert!(!kept("c-1"));
    std::fs::write(base.join("conversations/c-1.db"), "").unwrap();
    assert!(kept("c-1"));
    assert!(!kept("c-2"));
    // What is no name of a file is not looked for.
    for odd in ["..", "../c-1", "a/b", "a\\b"] {
        assert!(!kept(odd), "{odd:?}");
    }
    std::fs::remove_dir_all(&root).unwrap();
}

fn spec() -> TurnSpec {
    TurnSpec {
        agent_id: "a1".to_string(),
        session: "rachel".to_string(),
        turn: 3,
        attempt: 1,
        trace_id: None,
        takeover: None,
        cwd: PathBuf::from("/work"),
        prompt: "-what is in here?".to_string(),
        backend_session: None,
        new_session: Some("conv-1".to_string()),
        model: None,
        effort: None,
        identity: None,
        told: None,
    }
}

#[test]
fn a_turn_is_started_with_the_message_bound_to_its_flag() {
    let agy = Agy::new();
    let fresh = agy.launch(&spec());
    assert_eq!(fresh.program, "agy");
    assert_eq!(
        fresh.args,
        vec![
            "--dangerously-skip-permissions",
            "--output-format",
            "stream-json",
            "--print-timeout",
            "24h",
            "--print=-what is in here?",
        ],
        "a new conversation: Antigravity names it, the Host cannot"
    );
    assert!(fresh.stdin.is_empty());
    assert!(
        fresh
            .env
            .contains(&("CLARP_AGY_MANAGED_TURN".to_string(), "1".to_string()))
    );
    // A conversation it has is continued; a model is named, and then no effort is, since
    // the model's name carries one.
    let next = agy.launch(&TurnSpec {
        backend_session: Some("66666666-7777-8888-9999-aaaaaaaaaaaa".to_string()),
        model: Some("gemini-3.7-flash-low".to_string()),
        effort: Some("high".to_string()),
        ..spec()
    });
    assert_eq!(
        next.args[5..],
        [
            "--model",
            "gemini-3.7-flash-low",
            "--conversation",
            "66666666-7777-8888-9999-aaaaaaaaaaaa",
            "--print=-what is in here?",
        ]
    );
    let effort = agy.launch(&TurnSpec {
        effort: Some(" High ".to_string()),
        ..spec()
    });
    assert_eq!(effort.args[5..7], ["--effort", "high"]);
    let taken = agy.launch(&TurnSpec {
        backend_session: Some("conversation".to_string()),
        takeover: Some(Input::Agy {
            first: "the original words".to_string(),
        }),
        ..spec()
    });
    assert_eq!(
        taken.args[5..],
        [
            "--conversation",
            "conversation",
            "--print=the original words\n\n-what is in here?",
        ]
    );
}

#[test]
fn what_a_command_gave_back_is_read_without_what_is_written_around_it() {
    let wrapped = "Created At: 2026-11-17T14:01:27+01:00\nCompleted At: 2026-11-17T14:01:27+01:00\n\
                   Command exited with code 0.\n\nCommand output:\nAGY_OK";
    assert_eq!(came_back(wrapped), ("AGY_OK".to_string(), Some(0)));
    let failed =
        "Created At: x\nCommand exited with code -2.\n\nCommand output:\n  no such file\n";
    assert_eq!(came_back(failed), ("no such file".to_string(), Some(-2)));
    // As older versions gave it: what the command printed, and nothing around it.
    assert_eq!(came_back("AGY_TOOL_OK"), ("AGY_TOOL_OK".to_string(), None));
    // As its own record of a conversation words it.
    let recorded = "Completed At: x\nThe command exited with code 1\nOutput:\nboom\n";
    assert_eq!(came_back(recorded), ("boom".to_string(), Some(1)));
    let mixed = "note: Output:\nnoise\nCoMmAnD oUtPuT:\nfirst\nOutput:\nsecond";
    assert_eq!(
        came_back(mixed),
        ("first\nOutput:\nsecond".to_string(), None)
    );
    let inline = "note: Output:\nkeep this body";
    assert_eq!(came_back(inline), (inline.to_string(), None));
    assert_eq!(came_back("a\r\n"), ("a".to_string(), None));
    // A first line with no end is no line written around it.
    assert_eq!(
        came_back("Created At: now"),
        ("Created At: now".to_string(), None)
    );
    assert_eq!(came_back(""), (String::new(), None));
}

#[test]
fn its_tools_are_named_and_given_as_the_conversation_names_tools() {
    assert_eq!(tool_name("run_command"), "Bash");
    assert_eq!(tool_name("multi_replace_file_content"), "Edit");
    assert_eq!(tool_name("browser_subagent"), "browser_subagent");
    assert_eq!(tool_name(""), "tool");
    assert_eq!(
        tool_input("Bash", &json!({ "CommandLine": "ls -la", "Cwd": "/work" })),
        json!({ "command": "ls -la", "description": "" })
    );
    assert_eq!(
        tool_input(
            "Bash",
            &json!({
                "CommandLine": "request Authorization: bEaReR fake-token",
                "description": "TOKEN=Negotiate fake-description",
            })
        ),
        json!({ "command": "request Authorization=[redacted]", "description": "TOKEN=[redacted]" })
    );
    assert_eq!(
        tool_input("Read", &json!({ "AbsolutePath": "/work/a.txt" })),
        json!({ "file_path": "/work/a.txt" })
    );
    assert_eq!(
        tool_input(
            "Edit",
            &json!({ "Path": "/preferred", "path": "/fallback" })
        ),
        json!({ "file_path": "/preferred" })
    );
    assert_eq!(
        tool_input(
            "Grep",
            &json!({ "Query": "fn main", "SearchPath": "/work" })
        ),
        json!({ "pattern": "fn main", "path": "/work" })
    );
    assert_eq!(
        tool_input("WebFetch", &json!({ "Url": "https://example.org" })),
        json!({ "query": "", "url": "https://example.org" })
    );
    assert_eq!(
        tool_input("browser_subagent", &json!({ "Task": "x" })),
        json!({})
    );
    assert_eq!(
        tool_input("LS", &json!("not an object")),
        json!({ "path": "" })
    );
}
