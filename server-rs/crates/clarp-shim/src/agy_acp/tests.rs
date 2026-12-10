use super::*;

#[test]
fn only_work_on_the_prompt_takes_a_message() {
    let update = |kind: &str, more: Value| {
        let mut update = json!({"sessionUpdate": kind});
        if let (Some(update), Value::Object(more)) = (update.as_object_mut(), more) {
            update.extend(more);
        }
        json!({"jsonrpc": "2.0", "method": "session/update", "params": {"sessionId": "s", "update": update}})
    };
    let seen: BTreeSet<String> = ["t-old".to_string()].into();
    for working in [
        update("agent_message_chunk", json!({})),
        update("agent_thought_chunk", json!({})),
        update("plan", json!({})),
        update("user_message_chunk", json!({})),
        update("tool_call", json!({"toolCallId": "t-new"})),
        update("tool_call_update", json!({"toolCallId": "t-new"})),
    ] {
        assert!(works(&working, &seen), "{working}");
    }
    for by_itself in [
        update("usage_update", json!({"used": 0})),
        update("session_info_update", json!({})),
        update("available_commands_update", json!({})),
        update("config_option_update", json!({})),
        update(
            "tool_call_update",
            json!({"toolCallId": "t-old", "status": "completed"}),
        ),
        update("tool_call", json!({})),
    ] {
        assert!(!works(&by_itself, &seen), "{by_itself}");
    }
}

/// Where the first paragraph break ends in the last piece, for a message written in these.
fn first_break(pieces: &[&str]) -> Option<usize> {
    let mut written = Written::default();
    let mut last = None;
    for piece in pieces {
        last = written.take(piece);
    }
    last
}

#[test]
fn the_read_goes_after_a_paragraph_break_never_inside_a_sentence() {
    assert_eq!(first_break(&[" 4 is 9.\n\n7 times"]), Some(10));
    assert_eq!(first_break(&["a\n\n\nb"]), Some(4));
    assert_eq!(first_break(&["a\r\n\r\nb"]), Some(5));
    assert_eq!(first_break(&["done.\n\n"]), Some(7));
    // Across two pieces: the first half ended the one before.
    assert_eq!(first_break(&["9.\n", "\n7 times"]), Some(1));
    assert_eq!(first_break(&["9.\n\n", "7 times"]), Some(0));
    for none in ["5 plus", " 4 is 9", "one\ntwo", "\nthree\n", ""] {
        assert_eq!(first_break(&[none]), None, "{none:?}");
    }
    assert_eq!(first_break(&["a\n", "x\n"]), None);
}

#[test]
fn a_blank_line_in_a_code_block_is_no_paragraph_break() {
    // The blank line in the block is passed over; the one after it closes is the break.
    assert_eq!(
        first_break(&["Here:\n```rust\nlet a = 1;\n\nlet b = 2;\n```\n\nDone"]),
        Some(42)
    );
    // The block opened in a piece before, with spaces before the fence; split fences.
    assert_eq!(first_break(&["  ``", "`\nx\n", "\ny"]), None);
    assert_eq!(first_break(&["```\nx\n", "\ny\n  ```\n", "\nz"]), Some(1));
    // A block that never closes holds no break.
    assert_eq!(first_break(&["```\nx\n\ny\n\nz"]), None);
    // Backticks inside a line are no fence; a break before a block is one.
    assert_eq!(first_break(&["say ```x``` then\n\nmore"]), Some(18));
    assert_eq!(first_break(&["text\n\n```\ncode"]), Some(6));
    // A tilde fence is a fence; a fence of the other kind inside it is code.
    assert_eq!(first_break(&["~~~\nx\n\n```\n\ny\n~~~\n\nz"]), Some(19));
}

#[test]
fn a_cut_finds_a_line_end_outside_any_code_block() {
    let mut written = Written::default();
    assert_eq!(written.line_end("1. Pho\n2. Ra"), Some(7));
    let mut written = Written::default();
    assert_eq!(written.line_end("Run:"), None);
    assert!(!written.at_line_start());
    assert_eq!(written.line_end("\n"), Some(1));
    assert!(written.at_line_start());
    // Inside a block, by either fence, no line is a place to cut; the closing line is.
    let mut written = Written::default();
    assert_eq!(written.line_end("```sh\necho a\n~~~\necho b\n``"), None);
    assert!(!written.at_line_start());
    assert_eq!(written.line_end("`\nDone."), Some(2));
    let mut written = Written::default();
    assert_eq!(written.take("~~~\nx\n"), None);
    assert!(!written.at_line_start());
}

#[test]
fn a_driver_line_carries_its_own_fields() {
    assert_eq!(
        said("bound", json!({"session": "s"})),
        json!({"clarp": "bound", "session": "s"})
    );
}

#[test]
fn may_outlive_prompt_ignores_shell_commands_and_files_mentioning_swarm_or_subagent() {
    let shell_swarm = schema::ToolCall {
        tool_call_id: "c1".into(),
        title: Some("sleep 3 && echo swarm-job-done".into()),
        kind: Some("execute".into()),
        status: Some("in_progress".into()),
        raw_input: Some(json!({
            "CommandLine": "sleep 3 && echo swarm-job-done",
            "WaitMsBeforeAsync": 5000
        })),
        ..schema::ToolCall::default()
    };
    assert!(!may_outlive_prompt(&shell_swarm));

    let read_subagent_skill = schema::ToolCall {
        tool_call_id: "c2".into(),
        title: Some("Read skills/clarp-sub-agents/SKILL.md".into()),
        kind: Some("read".into()),
        status: Some("in_progress".into()),
        ..schema::ToolCall::default()
    };
    assert!(!may_outlive_prompt(&read_subagent_skill));

    let daemon_cmd = schema::ToolCall {
        tool_call_id: "c3".into(),
        title: Some("npm run dev".into()),
        kind: Some("execute".into()),
        status: Some("in_progress".into()),
        raw_input: Some(json!({"CommandLine": "npm run dev", "IsDaemon": true})),
        ..schema::ToolCall::default()
    };
    assert!(may_outlive_prompt(&daemon_cmd));

    let subagent = schema::ToolCall {
        tool_call_id: "c4".into(),
        title: Some("Research helper".into()),
        kind: Some("other".into()),
        raw_input: Some(json!({"TypeName": "research", "Prompt": "inspect repo"})),
        ..schema::ToolCall::default()
    };
    assert!(may_outlive_prompt(&subagent));

    let timer = schema::ToolCall {
        tool_call_id: "c5".into(),
        title: Some("Set timer".into()),
        kind: Some("other".into()),
        raw_input: Some(json!({"DurationSeconds": 60, "Prompt": "wake"})),
        ..schema::ToolCall::default()
    };
    assert!(may_outlive_prompt(&timer));

    let swarm_add = schema::ToolCall {
        tool_call_id: "c6".into(),
        title: Some("Spawn worker".into()),
        kind: Some("other".into()),
        raw_input: Some(json!({"action": "add", "name": "w1", "brief": "do work"})),
        ..schema::ToolCall::default()
    };
    assert!(may_outlive_prompt(&swarm_add));

    let legacy_title_only = schema::ToolCall {
        tool_call_id: "c7".into(),
        title: Some("invoke_subagent".into()),
        ..schema::ToolCall::default()
    };
    assert!(may_outlive_prompt(&legacy_title_only));
}
