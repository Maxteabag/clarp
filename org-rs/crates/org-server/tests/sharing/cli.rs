use super::*;
use std::io::Write;
use std::process::{Command, Stdio};

async fn cli(base: &str, who: &str, args: &[&str], input: &str, success: bool) -> Value {
    let mut command = Command::new(env!("CARGO_BIN_EXE_pod-org-host"));
    command
        .args(args)
        .arg("--json")
        .env_clear()
        .env("POD_ORG_URL", base)
        .env("POD_ORG_TOKEN", who)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let data = input.to_owned();
    let output = tokio::task::spawn_blocking(move || {
        let mut child = command.spawn().unwrap();
        child
            .stdin
            .take()
            .unwrap()
            .write_all(data.as_bytes())
            .unwrap();
        child.wait_with_output().unwrap()
    })
    .await
    .unwrap();
    assert!(
        output.stderr.is_empty(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let text = String::from_utf8(output.stdout).unwrap();
    assert_eq!(text.lines().count(), 1);
    assert_eq!(output.status.success(), success, "{text}");
    if !who.is_empty() {
        assert!(!text.contains(who));
    }
    serde_json::from_str(&text).unwrap()
}

#[tokio::test]
async fn cli_redacts_locally_and_refuses_before_any_network_access() {
    let input = "Contact alice@example.test with pod_at_sensitive";
    let preview = cli(
        "",
        "",
        &["skill-draft", "redact", "--file", "-"],
        input,
        true,
    )
    .await;
    assert_eq!(preview["local_only"], true);
    assert_eq!(preview["changed"], true);
    assert!(!preview.to_string().contains("alice"));
    assert!(!preview.to_string().contains("sensitive"));
    let args = [
        "skill-draft",
        "--scope",
        "org",
        "--name",
        "check",
        "--file",
        "-",
        "--consent",
    ];
    let refusal = cli("", "", &args, input, false).await;
    assert_eq!(refusal["error"], "redaction_required");
    assert!(!refusal.to_string().contains("alice"));
    let no = cli("", "", &args[..7], "", false).await;
    assert_eq!(no["error"], "consent_required");
}

#[tokio::test]
async fn installed_command_submits_lists_reviews_and_controls_the_member_bundle() {
    let s = Server::memory().await;
    let (_, member) = s.person("caller", "ops", false);
    let (_, admin) = s.person("admin", "ops", true);
    let args = [
        "skill-draft",
        "--scope",
        "group:ops",
        "--name",
        "check",
        "--file",
        "-",
        "--version",
        "2.0.0",
        "--consent",
    ];
    let input = "---\nname: check\ndescription: Review logs\n---\nCheck the release log.";
    let proposed = cli(&s.base, &member, &args, input, true).await;
    assert_eq!(proposed["version"], "2.0.0");
    assert_eq!(proposed["content"], input);
    let id = proposed["id"].as_str().unwrap();
    assert_eq!(
        cli(&s.base, &admin, &["skill-draft", "list"], "", true).await["proposals"][0],
        proposed
    );
    let approve = ["skill-draft", "approve", id];
    assert_eq!(
        cli(&s.base, &member, &approve, "", false).await["status"],
        403
    );
    assert_eq!(
        cli(&s.base, &admin, &approve, "", true).await["status"],
        "approved"
    );
    for (choice, expected) in [("subscribe", 1), ("unsubscribe", 0)] {
        cli(
            &s.base,
            &member,
            &["skill-draft", choice, "--scope", "group:ops"],
            "",
            true,
        )
        .await;
        assert_eq!(
            s.bundle(&member).await["skills"].as_array().unwrap().len(),
            expected
        );
    }
    let other = cli(&s.base, &member, &args, "Check the next release.", true).await;
    let id = other["id"].as_str().unwrap();
    assert_eq!(
        cli(&s.base, &admin, &["skill-draft", "reject", id], "", true).await["status"],
        "rejected"
    );
}

#[tokio::test]
async fn cli_handoff_reaches_the_owner_and_returns_the_actual_outcome() {
    let s = Server::memory().await;
    let (_, curator) = s.person("curator", "ops", true);
    let (uid, owner) = s.person("owner", "ops", false);
    let (_, member) = s.person("member", "ops", false);
    let (_, other) = s.person("other", "other", false);
    let source = s
        .publication(&curator, "group:ops", "Check the build.")
        .await;
    let register = [
        "front-desk",
        "register",
        "help",
        "--group",
        "ops",
        "--owner",
        &uid,
        "--source",
        &source,
    ];
    let pending = cli(&s.base, &curator, &register, "", true).await;
    assert_eq!(pending["accepted"], false);
    cli(&s.base, &owner, &["front-desk", "accept", "help"], "", true).await;
    let list = cli(&s.base, &member, &["front-desk", "list"], "", true).await;
    assert_eq!(list["desks"][0]["desk_id"], "help");
    let ask = [
        "front-desk",
        "ask",
        "help",
        "--question",
        "Release checklist?",
    ];
    assert_eq!(
        cli(&s.base, &member, &ask, "", true).await["answer"],
        "Check the build."
    );
    assert_eq!(cli(&s.base, &other, &ask, "", false).await["status"], 403);
    let question = "Proceed with the release?";
    let ask_owner = ["front-desk", "ask", "help", "--escalate", "--question", "-"];
    let result = cli(&s.base, &member, &ask_owner, question, true).await;
    let id = result["escalation"]["approval_id"].as_str().unwrap();
    let inbox = cli(&s.base, &owner, &["front-desk", "inbox"], "", true).await;
    assert_eq!(inbox["approvals"][0]["question"], question);
    let decision = cli(&s.base, &owner, &["front-desk", "reject", id], "", true).await;
    assert_eq!(decision["status"], "rejected");
    let outcome = cli(
        &s.base,
        &member,
        &["front-desk", "status", "help", id],
        "",
        true,
    )
    .await;
    assert_eq!(outcome["status"], "rejected");
    cli(&s.base, &owner, &["front-desk", "remove", "help"], "", true).await;
    assert_eq!(cli(&s.base, &member, &ask, "", false).await["status"], 403);
}

#[tokio::test]
async fn pending_consent_can_be_withdrawn_only_by_the_proposer() {
    let s = Server::memory().await;
    let (_, member) = s.person("member", "ops", false);
    let (_, admin) = s.person("reviewer", "ops", true);
    let before = s.state.current_policy_revision().unwrap();
    let pending = s.post(PROPOSALS, &member, draft("group:ops"), 201).await;
    let withdraw = ["skill-draft", "withdraw", pending["id"].as_str().unwrap()];
    assert_eq!(
        cli(&s.base, &admin, &withdraw, "", false).await["status"],
        403
    );
    assert_eq!(
        cli(&s.base, &member, &withdraw, "", true).await["status"],
        "withdrawn"
    );
    let receipt = &s.get(PROPOSALS, &admin).await["proposals"][0];
    for field in ["name", "version", "description", "content", "sha256"] {
        assert_eq!(receipt[field], "");
    }
    s.post(&review(&pending, "approve"), &admin, json!({}), 409)
        .await;
    assert_eq!(s.count("SELECT count(*) FROM skills"), 0);
    assert_eq!(s.state.current_policy_revision().unwrap(), before);
    s.audit();
}
