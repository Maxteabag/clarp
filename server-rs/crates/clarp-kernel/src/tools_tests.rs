use super::*;
use serde_json::json;

#[test]
fn a_tool_call_is_said_in_the_words_an_app_shows() {
    let said = |name: &str, input: Value| {
        let described = describe(name, &input);
        headline(name, described.category, &described.label)
    };
    assert_eq!(
        said("Bash", json!({ "command": "npm test" })),
        "Running npm test"
    );
    assert_eq!(
        said(
            "Bash",
            json!({ "command": "bash -lc 'cd server-rs && rg wake crates'" })
        ),
        "Searching wake"
    );
    assert_eq!(
        said("Bash", json!({ "command": "rg -n needle src/" })),
        "Searching needle in src/"
    );
    assert_eq!(
        said(
            "Read",
            json!({ "file_path": "/home/user/project/src/main.rs" })
        ),
        "Reading src/main.rs"
    );
    assert_eq!(said("TodoWrite", json!({})), "Updating plan");
    assert_eq!(
        said("mcp__github__create_issue", json!({})),
        "Calling create_issue"
    );
    assert_eq!(said("Unknown", Value::Null), "Unknown Unknown");
}

#[test]
fn a_command_line_is_split_as_a_shell_splits_it() {
    let words = |line: &str| shell_split(line);
    assert_eq!(words("a  b\tc").unwrap(), ["a", "b", "c"]);
    assert_eq!(
        words(r#"cat 'a b' "c d" e\ f"#).unwrap(),
        ["cat", "a b", "c d", "e f"]
    );
    assert_eq!(
        words(r#"echo "a \"b\" \n" ''"#).unwrap(),
        ["echo", r#"a "b" \n"#, ""]
    );
    assert_eq!(words("echo 'open"), None);
    assert_eq!(words("echo end\\"), None);
    assert_eq!(words("").unwrap(), Vec::<String>::new());
    assert_eq!(
        quoted_wrapper_words(r#"bash -lc 'echo '"'"'x'"'"' && ls'"#).unwrap(),
        ["bash", "-lc", "echo 'x' && ls"]
    );
    assert_eq!(quoted_wrapper_words("bash -lc 'a' b"), None);
}
