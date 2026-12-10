use serde_json::{Map, Value, json};

use crate::*;

#[test]
fn supported_targets_and_phase_rules_match_contract() {
    for target in ["claude", "codex", "agy-acp", "grok", "opencode", "muse"] {
        assert!(is_supported_target(target), "{target} must be supported");
    }
    assert!(!is_supported_target("deepseek"));
    assert!(!is_supported_target(""));
    assert_eq!(initial_phase(true), "switching");
    assert_eq!(initial_phase(false), "reading");
    assert!(is_terminal_phase("done"));
    assert!(is_terminal_phase("failed"));
    assert!(!is_terminal_phase("reading"));
    assert!(!is_terminal_phase("switching"));
}

#[test]
fn version_extraction_finds_first_dotted_numeric_token() {
    assert_eq!(
        version_in("2.1.321 (Claude Code)").as_deref(),
        Some("2.1.321")
    );
    assert_eq!(version_in("codex-cli 0.167.1").as_deref(), Some("0.167.1"));
    assert_eq!(version_in("unknown"), None);
    assert_eq!(version_in("v1.2.3"), None);
}

#[test]
fn codex_context_window_and_carry_budget_sizing_and_truncation() {
    let top = CodexWindowConfig {
        root_model: Some("gpt-6-luna".into()),
        root_window: Some(1_000_000),
        ..Default::default()
    };
    assert_eq!(codex_context_window(&top, "gpt-6-luna"), Some(1_000_000));
    assert_eq!(codex_context_window(&top, ""), Some(1_000_000));
    assert_eq!(codex_context_window(&top, "gpt-6.2-sol"), None);

    let profiled = CodexWindowConfig {
        profile: Some("big".into()),
        root_model: Some("gpt-6-luna".into()),
        root_window: Some(1_000_000),
        profile_model: Some("gpt-6.2-sol".into()),
        profile_window: Some(400_000),
    };
    assert_eq!(codex_context_window(&profiled, "gpt-6.2-sol"), Some(400_000));
    assert_eq!(codex_context_window(&profiled, "gpt-6-luna"), None);

    assert_eq!(budget_of_tokens(1_000_000), 1_800_000);
    assert_eq!(effective_carry_budget(Some(1_000_000), 500_000, false, 64_000), 1_800_000);
    assert_eq!(effective_carry_budget(Some(1_000_000), 500_000, true, 64_000), 64_000);
    assert_eq!(effective_carry_budget(None, 500_000, false, 64_000), 500_000);

    // UTF-8 safe summary truncation by Unicode scalar value count.
    assert_eq!(truncate_summary_markdown("  hello world  ", 5), "hello");
    assert_eq!(truncate_summary_markdown("  æøå🔥ok  ", 4), "æøå🔥");
}

#[test]
fn done_and_failure_rows_preserve_exact_copy() {
    assert_eq!(
        done_row("Codex", "GPT-5.5", 0, false),
        "Now on Codex · GPT-5.5. The conversation came along."
    );
    assert_eq!(
        done_row("Codex", "GPT-5.5", 1, false),
        "Now on Codex · GPT-5.5. The conversation came along, except its oldest turn."
    );
    assert_eq!(
        done_row("Codex", "GPT-5.5", 3, true),
        "Now on Codex · GPT-5.5. The conversation came along, its oldest 3 turns as a summary."
    );
    assert_eq!(
        same_store_done_row("Antigravity (ACP)", "default"),
        "Now on Antigravity (ACP) · default. The same conversation goes on."
    );
    assert_eq!(same_backend_done_row("Sonnet"), "Now on Sonnet.");
    assert_eq!(
        plain_reason("register", "opencode", "OpenCode"),
        "the conversation couldn't be imported into OpenCode"
    );
    assert_eq!(
        plain_reason("register", "codex", "Codex"),
        "the conversation couldn't be written for Codex"
    );
    assert_eq!(
        fail_row("Codex", "a turn started", "Claude", "Sonnet"),
        "Couldn't move to Codex: a turn started. Still on Claude · Sonnet."
    );
}

#[test]
fn provider_judgment_handles_availability_quota_and_cli_probe_pruning() {
    let ok_probe = ProviderProbe {
        backend_exists: true,
        login_present: true,
        used_up: false,
        used_up_until_ms: None,
    };
    let mut unsupported = json!({"installed": true, "models": [{"id": "a"}]});
    judge_provider_row("deepseek", &mut unsupported, &ok_probe, None);
    assert_eq!(unsupported["available"], false);
    assert_eq!(unsupported["unavailable_reason"], "not_supported");

    let mut not_installed = json!({"installed": false, "models": []});
    judge_provider_row("agy-acp", &mut not_installed, &ok_probe, None);
    assert_eq!(not_installed["unavailable_reason"], "not_installed");

    let signed_out_probe = ProviderProbe {
        backend_exists: true,
        login_present: false,
        used_up: false,
        used_up_until_ms: None,
    };
    let mut signed_out = json!({"installed": true, "models": [{"id": "m1"}]});
    judge_provider_row("claude", &mut signed_out, &signed_out_probe, None);
    assert_eq!(signed_out["unavailable_reason"], "signed_out");

    let limited_probe = ProviderProbe {
        backend_exists: true,
        login_present: true,
        used_up: true,
        used_up_until_ms: Some(1_700_000_000_000),
    };
    let mut limited = json!({"installed": true, "models": [{"id": "m1"}]});
    judge_provider_row("codex", &mut limited, &limited_probe, None);
    assert_eq!(limited["available"], false);
    assert_eq!(limited["unavailable_reason"], "usage_limit");
    assert_eq!(limited["until_ms"], 1_700_000_000_000i64);
    assert_eq!(
        backend_unavailable_body(&limited),
        json!({
            "error": "backend_unavailable",
            "reason": "usage_limit",
            "until_ms": 1_700_000_000_000i64,
        })
    );

    // Live cli_probe prunes static_fallback entries and selects the first remaining default.
    let probed = json!({"kind": "cli_probe"});
    let fallback = json!({"kind": "static_fallback"});
    let mut row = json!({
        "installed": true,
        "source": probed,
        "models": [
            {"id": "seen-1", "label": "Seen 1", "source": probed},
            {"id": "seen-2", "label": "Seen 2", "source": probed},
            {"id": "known", "label": "Known", "source": fallback},
        ]
    });
    judge_provider_row("codex", &mut row, &ok_probe, Some("known"));
    assert_eq!(row["available"], true);
    assert_eq!(row["models"].as_array().unwrap().len(), 2);
    assert_eq!(row["models"][0]["default"], true);
    assert_eq!(model_shown(&row, ""), "Seen 1");
    assert_eq!(model_shown(&row, "seen-2"), "Seen 2");
    assert_eq!(backend_shown(&row, "codex", Some("Codex")), "Codex");
}

#[test]
fn transit_book_tracks_idempotency_mailbox_fence_and_preserves_running_on_eviction() {
    let mut book = TransitBook::new();
    let rec = TransitRecord {
        agent_id: "a-1".into(),
        session: "alpha".into(),
        transit_id: "t-1".into(),
        backend: "codex".into(),
        model: "gpt-5".into(),
        phase: "reading".into(),
        error: None,
        previous_backend: "claude".into(),
        previous_model: "sonnet".into(),
        carried: None,
    };
    book.begin(Some(("a-1".into(), "req-1".into())), rec.to_state_value());
    assert_eq!(book.find_request("a-1", "req-1"), Some("t-1"));
    assert!(book.has_running());
    assert!(book.is_running("a-1"));
    assert!(book.holds_mailbox("a-1"));
    assert_eq!(
        book.running_of("a-1"),
        json!({"transit_id": "t-1", "phase": "reading", "backend": "codex", "model": "gpt-5"})
    );
    assert!(book.state_for_query("t-1", "alpha").is_some());
    assert!(book.state_for_query("t-1", "other").is_none());

    // Same-backend transit does not fence mailbox.
    let same = TransitRecord {
        agent_id: "a-2".into(),
        session: "beta".into(),
        transit_id: "t-2".into(),
        backend: "claude".into(),
        model: "opus".into(),
        phase: "switching".into(),
        error: None,
        previous_backend: "claude".into(),
        previous_model: "sonnet".into(),
        carried: None,
    };
    book.begin(None, same.to_state_value());
    assert!(!book.holds_mailbox("a-2"));

    // Evict finished entries beyond KEPT while never evicting active transits.
    for i in 0..(KEPT + 10) {
        let tid = format!("done-{i}");
        let aid = format!("b-{i}");
        book.begin(
            None,
            json!({"transit_id": tid, "agent_id": aid, "session": format!("s-{i}"), "phase": "reading"}),
        );
        let (ev, _) = book.reach(&format!("done-{i}"), "done", &[]).unwrap();
        assert_eq!(ev["type"], "agent-transit");
        assert_eq!(ev["phase"], "done");
    }
    assert!(book.state_of("t-1").is_some());
    assert!(book.len() <= KEPT + 2);

    // Reaching terminal phase clears running state.
    let (done_ev, session) = book.reach("t-1", "done", &[]).unwrap();
    assert_eq!(done_ev["phase"], "done");
    assert_eq!(session, "alpha");
    assert!(!book.is_running("a-1"));
    assert_eq!(book.running_of("a-1"), Value::Null);
}

#[test]
fn optional_text_field_and_bound_conflict_messages() {
    let mut map = Map::new();
    map.insert("model".into(), json!("  gpt-5  "));
    map.insert("null_field".into(), Value::Null);
    map.insert("bad_field".into(), json!(123));

    assert_eq!(optional_text_field(&map, "model").unwrap().as_deref(), Some("gpt-5"));
    assert_eq!(optional_text_field(&map, "null_field").unwrap(), None);
    assert_eq!(optional_text_field(&map, "missing").unwrap(), None);
    assert_eq!(
        optional_text_field(&map, "bad_field").unwrap_err(),
        "bad_field must be string or null"
    );
    assert!(bound_provider_conflict_message(true, false).contains("agy-acp"));
    assert!(bound_provider_conflict_message(false, true).contains("Codex"));
}
