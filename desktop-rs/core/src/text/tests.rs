use super::*;

#[test]
fn derives_title_and_summary_from_markdown() {
    let md = "## Architecture Overview\n\nHere is a **clean** summary of the `wry` lifecycle.\n\n```rust\nfn main() {}\n```";
    assert_eq!(derive_artifact_title(md, "Saved answer"), "Architecture Overview");
    assert_eq!(
        derive_artifact_summary(md),
        "Architecture Overview Here is a clean summary of the wry lifecycle."
    );
}

#[test]
fn falls_back_when_markdown_is_blank() {
    assert_eq!(derive_artifact_title("   \n\n", "Saved answer"), "Saved answer");
    assert_eq!(derive_artifact_summary("   \n\n"), "");
}

#[test]
fn builds_research_artifact_payload() {
    let body = save_answer_artifact_payload("builder-agent", "# Plan\n\nShip it.", "Saved answer");
    assert_eq!(body["session"], "builder-agent");
    assert_eq!(body["type"], "document");
    assert_eq!(body["title"], "Plan");
    assert_eq!(body["summary"], "Plan Ship it.");
    assert_eq!(body["status"], "ready");
    assert_eq!(body["payload"]["content"], "# Plan\n\nShip it.");
}
