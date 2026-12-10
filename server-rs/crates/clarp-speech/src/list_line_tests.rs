use super::*;

#[test]
fn the_shared_vectors_hold() {
    let path = concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../../contract/fixtures/chat-preview.json"
    );
    let text = std::fs::read_to_string(path).unwrap();
    let fixture: Value = serde_json::from_str(&text).unwrap();
    let mut failed = Vec::new();
    for case in fixture["cases"].as_array().unwrap() {
        let input = case["text"].as_str().unwrap();
        let part = read(input);
        let part = match case["max"].as_u64() {
            Some(max) => part.map(|part| part.cut(usize::try_from(max).unwrap())),
            None => part,
        };
        let line = part.as_ref().map(Part::english).unwrap_or_default();
        let made = part.as_ref().map_or(Value::Null, Part::json);
        if line != case["en"] || made != case["part"] {
            failed.push(format!(
                "{}: want {} {}, made {line:?} {made}",
                case["name"], case["en"], case["part"]
            ));
        }
    }
    assert!(failed.is_empty(), "{}", failed.join("\n"));
}

#[test]
fn a_resolved_decision_is_its_question_and_ending() {
    let receipt = |sentence: &str| {
        format!(
            "[Clarp decision resolved]\nDecision ID: d-1\nArtifact ID: a-1\nResolved by: user\n\
             Question: Ship build 42?\nContext: \nReference: \nPayload: {{}}\n{sentence}"
        )
    };
    let approved = read(&receipt(
        "The user approved this exact action: Ship build 42? Proceed.",
    ))
    .unwrap();
    assert_eq!(approved.english(), "Ship build 42? · Approved");
    assert_eq!(
        approved.json(),
        json!({"kind": "decision", "question": "Ship build 42?", "outcome": "approved", "answer": ""})
    );
    let answered = receipt(
        "The user, through agent nori answered this clarification: \
         {\"option_id\": \"b\", \"label\": \"Review first\"}. Continue using this answer.",
    );
    assert_eq!(
        decision_receipt(&answered).unwrap().1,
        Resolved::Answered("Review first".into())
    );
    let expired = receipt("The request expired without an answer or approval.");
    assert_eq!(decision_receipt(&expired).unwrap().1, Resolved::Expired);
    assert_eq!(decision_receipt("[Clarp decision resolved]"), None);
    assert_eq!(decision_receipt("Ship it"), None);
}

#[test]
fn every_pattern_compiles_and_inline_code_pairs_its_backticks() {
    assert_eq!(read("plain words").unwrap().english(), "plain words");
    assert_eq!(
        read("a `x` b ``y ` z`` c ` d").unwrap().english(),
        "a x b y ` z c ` d"
    );
    assert_eq!(
        read("x \\`y `a\\*b` \\\\`c`").unwrap().english(),
        "x `y a\\*b \\c"
    );
    assert_eq!(
        read("**bold** and __strong__ and `**kept**`")
            .unwrap()
            .english(),
        "bold and strong and **kept**"
    );
}

#[test]
fn a_tool_is_said_shortly() {
    let said = |category, name, label| Part::tool(category, name, label).english();
    assert_eq!(said("exec", "Bash", "cargo build"), "Ran cargo build");
    assert_eq!(said("read", "Read", "main.rs"), "Read main.rs");
    assert_eq!(said("todo", "TodoWrite", ""), "Updated the plan");
    assert_eq!(
        said("other", "image_generation", ""),
        "Used image_generation"
    );
    assert_eq!(
        Part::tool("exec", "Bash", "ls").json(),
        json!({"kind": "tool", "category": "exec", "name": "Bash", "label": "ls"})
    );
}
