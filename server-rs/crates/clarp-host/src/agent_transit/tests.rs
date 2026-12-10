#![allow(clippy::unwrap_used)]

use clarp_actor::Actor;

use crate::fleet::AgentRecord;

use super::carry::{carry_with, done_row};
use super::runner::{codex_window, plain_reason};
use super::*;

#[test]
fn a_tool_says_its_version_among_other_words() {
    assert_eq!(
        clarp_transit::version_in("2.1.321 (Claude Code)").as_deref(),
        Some("2.1.321")
    );
    assert_eq!(
        clarp_transit::version_in("codex-cli 0.167.1").as_deref(),
        Some("0.167.1")
    );
    assert_eq!(clarp_transit::version_in("unknown"), None);
}

#[test]
fn a_failure_is_told_in_a_persons_words() {
    assert_eq!(
        plain_reason("register", "opencode", "OpenCode"),
        "the conversation couldn't be imported into OpenCode"
    );
    assert_eq!(
        plain_reason("register", "codex", "Codex"),
        "the conversation couldn't be written for Codex"
    );
    assert_eq!(
        plain_reason("turn_running", "codex", "Codex"),
        "a turn started"
    );
}

#[test]
fn codex_is_held_to_the_window_its_configuration_sets_for_the_model_it_runs() {
    let config: toml::Table = "model = \"gpt-6-luna\"\nmodel_context_window = 1000000\n"
        .parse()
        .unwrap();
    assert_eq!(codex_window(&config, "gpt-6-luna"), Some(1_000_000));
    assert_eq!(
        codex_window(&config, ""),
        Some(1_000_000),
        "the tool's default"
    );
    assert_eq!(codex_window(&config, "gpt-6.2-sol"), None, "another model");
    let profiled: toml::Table = "profile = \"big\"\nmodel = \"gpt-6-luna\"\n\
        model_context_window = 1000000\n[profiles.big]\nmodel = \"gpt-6.2-sol\"\n\
        model_context_window = 400000\n"
        .parse()
        .unwrap();
    assert_eq!(codex_window(&profiled, "gpt-6.2-sol"), Some(400_000));
    assert_eq!(codex_window(&profiled, "gpt-6-luna"), None);
    let none: toml::Table = "model = \"gpt-6-luna\"\n".parse().unwrap();
    assert_eq!(codex_window(&none, "gpt-6-luna"), None);
    assert_eq!(
        transit::budget_of_tokens(1_000_000),
        1_800_000,
        "60% of a million tokens"
    );
}

#[test]
fn the_row_of_a_change_says_what_was_left_out() {
    assert_eq!(
        done_row("Codex", "GPT-5.5", 0, false),
        "Now on Codex · GPT-5.5. The conversation came along."
    );
    assert_eq!(
        done_row("Codex", "GPT-5.5", 3, false),
        "Now on Codex · GPT-5.5. The conversation came along, except its oldest 3 turns."
    );
    assert_eq!(
        done_row("Codex", "GPT-5.5", 1, false),
        "Now on Codex · GPT-5.5. The conversation came along, except its oldest turn."
    );
    assert_eq!(
        done_row("Codex", "GPT-5.5", 3, true),
        "Now on Codex · GPT-5.5. The conversation came along, its oldest 3 turns as a summary."
    );
}

#[test]
fn a_tool_that_cannot_be_moved_to_says_why() {
    let used_up = crate::quota::UsedUp::new();
    let mut row = json!({"installed": true, "models": [{"id": "a"}, {"id": "b"}]});
    judge("deepseek", &mut row, &used_up, None);
    assert_eq!(row["available"], false);
    assert_eq!(row["unavailable_reason"], "not_supported");
    // Muse Code can be moved to: installed, with no login of its own to check.
    let mut row = json!({"installed": true, "models": [{"id": "a"}, {"id": "b"}]});
    judge("muse", &mut row, &used_up, None);
    assert_eq!(row["available"], true);
    assert!(row["unavailable_reason"].is_null());
    let mut row = json!({"installed": false, "models": []});
    judge("agy-acp", &mut row, &used_up, None);
    assert_eq!(row["unavailable_reason"], "not_installed");
    let mut row = json!({"installed": true, "models": [{"id": "a"}, {"id": "b"}]});
    judge("muse", &mut row, &used_up, Some("b"));
    assert_eq!(row["models"][0]["default"], false);
    assert_eq!(row["models"][1]["default"], true);
    // The tool was asked: a model it did not name is not offered, even as the default.
    let probed = json!({"kind": "cli_probe"});
    let known = json!({"kind": "static_fallback"});
    let mut row = json!({"installed": true, "source": probed, "models": [
        {"id": "seen-1", "source": probed}, {"id": "seen-2", "source": probed},
        {"id": "known", "source": known}]});
    judge("codex", &mut row, &used_up, Some("known"));
    let ids: Vec<&str> = row["models"]
        .as_array()
        .unwrap()
        .iter()
        .map(|model| model["id"].as_str().unwrap())
        .collect();
    assert_eq!(ids, ["seen-1", "seen-2"]);
    assert_eq!(row["models"][0]["default"], true);
    // Not asked (no answer): the bundled catalogue is all there is, and it is offered.
    let mut row = json!({"installed": true, "source": known, "models": [
        {"id": "known", "source": known}]});
    judge("codex", &mut row, &used_up, None);
    assert_eq!(row["models"][0]["id"], "known");
    // Seen running one model (Claude Code's cache): that lists nothing, and the
    // catalogue's models stay beside it.
    let cached = json!({"kind": "cli_cache"});
    let mut row = json!({"installed": true, "source": cached, "models": [
        {"id": "seen", "source": cached}, {"id": "opus", "source": known},
        {"id": "sonnet", "source": known}]});
    judge("claude", &mut row, &used_up, None);
    assert_eq!(row["models"].as_array().unwrap().len(), 3);
    assert_eq!(row["models"][0]["default"], true);
}

#[test]
fn a_change_is_found_by_the_request_that_began_it_and_runs_once() {
    let mut book = TransitBook::new();
    let state = json!({"transit_id": "t-1", "agent_id": "a-1", "phase": "reading"});
    book.begin(Some(("a-1".into(), "r-1".into())), state);
    assert_eq!(book.find_request("a-1", "r-1"), Some("t-1"));
    assert!(book.is_running("a-1"));
    // Far more finished ones than are kept: the one that runs stays.
    for at in 0..(KEPT + 10) {
        let id = format!("old-{at}");
        book.begin(
            None,
            json!({"transit_id": id, "agent_id": format!("b-{at}")}),
        );
        book.mark_finished(&format!("b-{at}"));
    }
    assert!(book.state_of("t-1").is_some());
    assert!(book.len() <= KEPT + 1);
}

#[test]
fn failed_destination_validation_undoes_written_session_and_keeps_source_usable() {
    // Issue #938: if validation of the prepared Claude destination fails, the Host removes
    // the written destination, keeps the source backend/session/conversation intact, and
    // allows subsequent messages to continue on the source backend.
    let root = std::env::temp_dir().join(format!(
        "clarp-transit-validate-938-{}-{}",
        std::process::id(),
        crate::ids::hex(8)
    ));
    let agent_dir = root.join("agent");
    let run_dir = root.join("run");
    std::fs::create_dir_all(&agent_dir).unwrap();
    std::fs::create_dir_all(&run_dir).unwrap();
    let profile = clarp_actor::Profile {
        agent_id: "a-938".into(),
        session: "codex-src".into(),
        conversation_id: "conv-938".into(),
        dir: agent_dir,
        run_dir,
        cwd: root.clone(),
        model: Some("gpt-5".into()),
        effort: None,
        told: None,
        tool_env: Vec::new(),
        stop_grace_ms: 3_000,
        keep_spools: false,
        accounts: clarp_kernel::recovery::Accounts::None,
        epoch: "e1".into(),
        hides_coordination: false,
    };
    use clarp_ports::log::LogEngine;
    let engine = clarp_store_mem::MemEngine::new();
    let log = engine
        .open(&profile.dir, clarp_codec::standard_set("zstd").unwrap())
        .unwrap();
    let backend = clarp_backend::by_id("codex").unwrap();
    let (mut actor, _) = Actor::open(profile, backend, log, 1_000).unwrap();
    let msg = clarp_kernel::conversation::Message {
        id: "u-1".into(),
        text: "check status".into(),
        origin: clarp_kernel::turn::Origin::User,
        ..clarp_kernel::conversation::Message::default()
    };
    let (sent, out) = actor
        .send(&msg, clarp_kernel::turn::Admission::Queue, 1_010)
        .unwrap();
    assert!(!sent.queued);
    let spool = match &out.actions[0] {
        clarp_actor::Action::Launch(order) => order.spool.clone(),
        other => panic!("expected launch, got {other:?}"),
    };
    if let Some(parent) = spool.parent() {
        std::fs::create_dir_all(parent).unwrap();
    }
    let mut writer = clarp_spool::SpoolWriter::create(&spool).unwrap();
    for entry in [
        clarp_spool::Entry::Shim(clarp_spool::ShimEvent::Session {
            id: "codex-thread-938".into(),
        }),
        clarp_spool::Entry::Out(
            json!({"type": "thread.started", "thread_id": "codex-thread-938"}).to_string(),
        ),
        clarp_spool::Entry::Out(
            json!({"type": "item.completed", "item": {"id": "i1", "type": "agent_message", "text": "all green"}})
                .to_string(),
        ),
        clarp_spool::Entry::Out(json!({"type": "turn.completed"}).to_string()),
        clarp_spool::Entry::Shim(clarp_spool::ShimEvent::Exited {
            code: Some(0),
            signal: None,
        }),
    ] {
        writer
            .append(&clarp_spool::Record { t: 1_020, entry })
            .unwrap();
    }
    writer.sync().unwrap();
    let _ = actor.spool_changed(1_030).unwrap();
    assert_eq!(
        actor.status().backend_session.as_deref(),
        Some("codex-thread-938")
    );

    let record = AgentRecord {
        agent_id: "a-938".into(),
        session: "codex-src".into(),
        persona: "Codex Src".into(),
        backend: "codex".into(),
        cwd: root.to_string_lossy().into_owned(),
        ..AgentRecord::default()
    };
    let change = Change {
        from: "codex".into(),
        backend: "claude".into(),
        model: "claude-sonnet-4-6".into(),
        effort: "medium".into(),
        preserve_selection: false,
        tool_version: Some("2.1.321".into()),
        shown_as: ("Claude".into(), "Sonnet".into()),
        shown_from: "Codex".into(),
        budget: transit::budget("claude", "claude-sonnet-4-6"),
        summary: None,
        same_store: false,
        progress: Progress(Arc::new(|_| {})),
    };
    let mut prepared_files = Vec::new();
    let (result, out) = carry_with(
        &mut actor,
        &record,
        &change,
        1_100,
        Some(root.join("claude-home")),
        |_, written| {
            prepared_files.extend(written.files().iter().cloned());
            Err(transit::Failed::Translate(
                "invalid tool_result block".into(),
            ))
        },
    )
    .unwrap();
    assert!(matches!(
        result,
        Err(Refused::Failed { stage: "translate", ref why }) if why.contains("invalid tool_result")
    ));
    assert!(out.actions.is_empty());
    assert!(!prepared_files.is_empty());
    for path in &prepared_files {
        assert!(!path.exists(), "failed validation must undo {path:?}");
    }
    // Source backend session and conversation remain intact and usable.
    assert_eq!(actor.backend_id(), "codex");
    assert_eq!(
        actor.status().backend_session.as_deref(),
        Some("codex-thread-938")
    );
    let follow = clarp_kernel::conversation::Message {
        id: "u-2".into(),
        text: "continue on codex".into(),
        origin: clarp_kernel::turn::Origin::User,
        ..clarp_kernel::conversation::Message::default()
    };
    let (sent_after, out_after) = actor
        .send(&follow, clarp_kernel::turn::Admission::Queue, 1_200)
        .unwrap();
    assert!(!sent_after.queued);
    assert!(matches!(
        out_after.actions.as_slice(),
        [clarp_actor::Action::Launch(_)]
    ));
    let _ = std::fs::remove_dir_all(&root);
}
