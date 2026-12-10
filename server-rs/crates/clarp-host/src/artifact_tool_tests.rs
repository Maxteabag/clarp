use super::*;

#[test]
fn publish_refusals_keep_error_objects_and_wrap_other_bodies() {
    let error = json!({"error": "unknown session", "retryable": true});
    assert_eq!(
        publish_refusal(StatusCode::CONFLICT, error.to_string().as_bytes()),
        error
    );
    assert_eq!(
        publish_refusal(StatusCode::SERVICE_UNAVAILABLE, b"  unavailable \n"),
        json!({"error": {"status": 503, "message": "unavailable"}})
    );
    assert_eq!(
        publish_refusal(StatusCode::BAD_REQUEST, br#"{"other":true}"#),
        json!({"error": {"status": 400, "message": r#"{"other":true}"#}})
    );
    assert_eq!(
        publish_refusal(StatusCode::CONFLICT, b""),
        json!({"error": {"status": 409, "message": "HTTP Error 409: Conflict"}})
    );
}

fn args(given: &[&str]) -> Vec<String> {
    given.iter().map(|arg| (*arg).to_string()).collect()
}

#[test]
fn a_command_line_is_read_with_its_options_anywhere() {
    let line = args(&[
        "vera",
        "--context",
        "Why",
        "Title",
        "--blocks-progress",
        "Q?",
        "--effort=short",
    ]);
    let parsed = parse(
        &line,
        &["--context", "--effort"],
        &["--blocks-progress"],
        &["session", "title", "question", "[payload]"],
    )
    .unwrap();
    assert_eq!(parsed.positional, ["vera", "Title", "Q?"]);
    assert_eq!(parsed.option("--context"), Some("Why"));
    assert_eq!(parsed.option("--effort"), Some("short"));
    assert!(parsed.flags.contains("--blocks-progress"));
    let names = ["session", "title"];
    assert_eq!(
        parse(&args(&["vera"]), &[], &[], &names).unwrap_err(),
        "the following arguments are required: title"
    );
    assert_eq!(
        parse(&args(&["a", "b", "c"]), &[], &[], &names).unwrap_err(),
        "unrecognized arguments: c"
    );
    assert_eq!(
        parse(&args(&["a", "b", "--what"]), &[], &[], &names).unwrap_err(),
        "unrecognized arguments: --what"
    );
    assert_eq!(
        parse(&args(&["a", "b", "--context"]), &["--context"], &[], &names).unwrap_err(),
        "argument --context: expected one argument"
    );
}

#[test]
fn what_is_asked_becomes_the_body_the_python_tool_sends() {
    let options = r#"[{"id":"keep","label":"Keep it","description":"Smallest"},{"id":"new","label":" New "}]"#;
    let line = args(&[
        "vera",
        "Choose",
        "Which one?",
        options,
        "--recommend",
        "keep",
        "--blocks-progress",
        "--effort",
        "short",
        "--priority-reason",
        "Nothing else can go on",
        "--expires-in",
        "60",
    ]);
    let (body, dry) = ask_body("question", &line, 1_000_000).unwrap();
    assert!(!dry);
    assert_eq!(
        Value::Object(body),
        json!({
            "session": "vera", "title": "Choose", "question": "Which one?", "payload": {},
            "context": "", "reference_id": "", "blocks_progress": true,
            "priority_reason": "Nothing else can go on", "urgency": "normal",
            "response_effort": "short", "expires_at": 1_060_000,
            "response_type": "single_choice",
            "options": [
                { "id": "keep", "label": "Keep it", "description": "Smallest" },
                { "id": "new", "label": "New", "description": "" },
            ],
            "allow_custom_text": true, "recommended_option_id": "keep",
        })
    );
    let line = args(&[
        "vera",
        "Deploy?",
        "Deploy 1.2?",
        "Deploy",
        "Hold",
        r#"{"version":"1.2"}"#,
        "--dry-run",
    ]);
    let (body, dry) = ask_body("decision", &line, 0).unwrap();
    assert!(dry);
    assert_eq!(
        (&body["yes_label"], &body["payload"]),
        (&json!("Deploy"), &json!({ "version": "1.2" }))
    );
    let line = args(&["vera", "Code", "The code?", "--hint", "one_time_code"]);
    let (body, _) = ask_body("input", &line, 0).unwrap();
    assert_eq!(
        (&body["response_type"], &body["input_hint"]),
        (&json!("text_input"), &json!("one_time_code"))
    );
}

#[test]
fn what_cannot_be_asked_is_said_before_anything_is_sent() {
    let ask = |cmd: &str, line: &[&str]| ask_body(cmd, &args(line), 1_000).unwrap_err();
    assert_eq!(
        ask("decision", &["vera", "T", "  ", "Y", "N"]),
        "question must not be blank"
    );
    assert_eq!(
        ask(
            "decision",
            &["vera", "T", "Q?", "Y", "N", "--blocks-progress"]
        ),
        "blocking or time-sensitive requests require --priority-reason"
    );
    assert_eq!(
        ask("decision", &["vera", "T", "Q?", "Y", "N", "[1]"]),
        "payload must be a JSON object"
    );
    assert_eq!(
        ask(
            "decision",
            &["vera", "T", "Q?", "Y", "N", "--urgency", "now"]
        ),
        "argument --urgency: invalid choice: 'now' (choose from 'normal', 'time_sensitive')"
    );
    assert_eq!(
        ask(
            "input",
            &["vera", "T", "Q?", "--expires-in", "5", "--expires-at", "9"]
        ),
        "use --expires-in or --expires-at, not both"
    );
    assert_eq!(
        ask("input", &["vera", "T", "Q?", "--expires-in", "0"]),
        "--expires-in must be positive seconds"
    );
    assert_eq!(
        ask(
            "question",
            &["vera", "T", "Q?", r#"[{"id":"a","label":"A"}]"#]
        ),
        "questions require two or three options"
    );
    let two = r#"[{"id":"a","label":"A"},{"id":"a","label":"B"}]"#;
    assert_eq!(
        ask("question", &["vera", "T", "Q?", two]),
        "option IDs must be unique"
    );
    let ok = r#"[{"id":"a","label":"A"},{"id":"b","label":"B"}]"#;
    assert_eq!(
        ask("question", &["vera", "T", "Q?", ok, "--recommend", "c"]),
        "--recommend must identify an existing option"
    );
    assert_eq!(
        ask("question", &["vera", "T", "Q?"]),
        "the following arguments are required: options_json"
    );
}
