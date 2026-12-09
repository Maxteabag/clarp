#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::cmp::Ordering;

use serde_json::{Map, json};

use crate::*;

#[test]
fn primary_config_resolution_and_update_validation() {
    let resolved = resolve_primary_config(
        Some("  codex "),
        Some(" gpt-5 "),
        Some("HIGH"),
        |b| b,
        |b| matches!(b, "claude" | "codex"),
        |backend, effort| {
            (backend == "codex" && effort.eq_ignore_ascii_case("high")).then(|| "high".to_string())
        },
    );
    assert_eq!(
        resolved,
        PrimaryConfig {
            backend: "codex".into(),
            model: "gpt-5".into(),
            effort: "high".into(),
        }
    );

    let payload = primary_payload(&resolved);
    assert_eq!(payload["anonymous"], true);
    assert_eq!(payload["supported"], true);
    assert_eq!(payload["backend"], "codex");

    let mut bad = Map::new();
    bad.insert("backend".into(), json!("unknown-tool"));
    assert!(
        validate_primary_update(
            &resolved,
            &bad,
            |b| b,
            |b| b == "claude",
            |_, _| None
        )
        .is_err()
    );

    let mut clear_model = Map::new();
    clear_model.insert("model".into(), json!(null));
    clear_model.insert("effort".into(), json!("low"));
    let updated = validate_primary_update(
        &resolved,
        &clear_model,
        |b| b,
        |b| b == "codex",
        |_, e| (e == "low").then(|| "low".to_string()),
    )
    .unwrap();
    assert_eq!(updated.model, "");
    assert_eq!(updated.effort, "low");
}

#[test]
fn status_payload_reflects_voice_choice_and_key_availability() {
    let choice = json!({
        "provider": "gemini",
        "available": ["openai", "gemini"],
        "gemini": { "model": "gemini-4-live", "voice": "Kore" }
    });
    let payload = build_status_payload(&StatusContractInput {
        has_openai_key: true,
        live_model: "gpt-realtime-2.1",
        default_voice: "marin",
        voice_choice: &choice,
    });
    assert_eq!(payload["available"], false);
    assert_eq!(payload["v2"]["available"], true);
    assert_eq!(payload["v2"]["model"], "gemini-4-live");
    assert_eq!(payload["v2"]["voice"], "Kore");
    assert_eq!(payload["v2"]["voice_provider"], "gemini");
    assert_eq!(payload["v2_tinkered"]["available"], false);
}

#[test]
fn voice_picker_projection_keeps_legacy_clients_consistent() {
    let full = json!({
        "provider": "openai",
        "available": ["openai", "gemini", "elevenlabs"],
        "elevenlabs": { "model": "eleven_realtime_v1_mini", "voice": "brian" }
    });
    let modern = project_voice_picker(Some("1"), full.clone());
    assert!(modern.get("elevenlabs").is_some());
    assert_eq!(modern["available"], json!(["openai", "gemini", "elevenlabs"]));

    let legacy = project_voice_picker(None, full);
    assert!(legacy.get("elevenlabs").is_none());
    assert_eq!(legacy["available"], json!(["openai", "gemini"]));

    let eleven_active = json!({
        "provider": "elevenlabs",
        "available": ["openai", "elevenlabs"],
        "elevenlabs": { "model": "eleven_realtime_v1_mini", "voice": "brian" }
    });
    let legacy_eleven = project_voice_picker(None, eleven_active);
    assert_eq!(legacy_eleven["available"], json!(["elevenlabs"]));
    assert!(legacy_eleven.get("elevenlabs").is_none());
}

#[test]
fn transcription_language_and_elevenlabs_urls_normalize_cleanly() {
    assert_eq!(normalize_transcription_language("nb-NO").as_deref(), Some("no"));
    assert_eq!(normalize_transcription_language("nn_NO").as_deref(), Some("no"));
    assert_eq!(normalize_transcription_language("en-US").as_deref(), Some("en"));
    assert_eq!(normalize_transcription_language("123"), None);
    assert_eq!(normalize_transcription_language("x"), None);

    let default_urls = derive_elevenlabs_urls("").unwrap();
    assert_eq!(
        default_urls.mint_url,
        "https://api.elevenlabs.io/v1/convai/realtime/client_secrets"
    );
    assert_eq!(
        default_urls.socket_url,
        "wss://api.elevenlabs.io/v1/convai/realtime"
    );

    let local_urls = derive_elevenlabs_urls("http://127.0.0.1:9999").unwrap();
    assert_eq!(local_urls.socket_url, "ws://127.0.0.1:9999/v1/convai/realtime");
    assert!(derive_elevenlabs_urls("ftp://bad").is_none());

    let body = build_elevenlabs_client_secret_body(
        "eleven_realtime_v1_mini",
        "brian",
        false,
        Some("no"),
    );
    assert_eq!(body["session"]["tool_choice"], "auto");
    assert_eq!(
        body["session"]["audio"]["input"]["transcription"]["language"],
        "no"
    );
    assert_eq!(encode_query_secret("ab"), "%61%62");
}

#[test]
fn context_policies_enforce_top_level_ranking_privacy_and_contact_masking() {
    assert!(is_top_level_user_agent(false, false, false, false, None));
    assert!(!is_top_level_user_agent(true, false, false, false, None));
    assert!(!is_top_level_user_agent(false, true, false, false, None));
    assert!(!is_top_level_user_agent(false, false, true, false, None));
    assert!(!is_top_level_user_agent(false, false, false, true, None));
    assert!(!is_top_level_user_agent(
        false,
        false,
        false,
        false,
        Some("parent-1")
    ));

    assert_eq!(
        compare_roster_rank((200, false, "b"), (100, true, "a")),
        Ordering::Less
    );
    assert_eq!(
        compare_roster_rank((200, true, "b"), (200, false, "a")),
        Ordering::Less
    );

    let mut secret_text = "Sensitive corporate report".to_string();
    redact_cloud_speech(false, &mut secret_text);
    assert_eq!(secret_text, KEPT_OFF_THE_CLOUD);

    assert_eq!(
        extract_delegation_failure_reason("Turn failed.\n\nexit status 1: boom"),
        "exit status 1: boom"
    );
    assert_eq!(shown_contact_session("oracle-internal", "oracle-internal"), "");
    assert_eq!(shown_handed_session("oracle-internal", "oracle-internal"), "Oracle");

    let talk = [
        TalkMessage { role: "system", text: "ignored" },
        TalkMessage { role: "user", text: "  first  " },
        TalkMessage { role: "assistant", text: "second" },
        TalkMessage { role: "user", text: "third" },
    ];
    let snippets = format_router_recent_messages(&talk, str::trim, |s, _| s);
    assert_eq!(snippets.len(), 2);
    assert_eq!(snippets[0]["text"], "second");
    assert_eq!(snippets[1]["text"], "third");

    assert_eq!(parse_delegation_list_query(Some("15"), Some("true"), 50), (15, true));
    assert_eq!(parse_delegation_list_query(Some("bad"), None, 50), (50, false));
}

#[test]
fn call_query_contract_validates_duplicates_podcast_handoff_and_language() {
    let ok = parse_call_query(
        &[
            ("delegation_strategy".into(), "direct_contact".into()),
            ("oracle_session".into(), "nova".into()),
            ("new_conversation".into(), "1".into()),
            ("handoff".into(), "hands_free".into()),
            ("handoff_id".into(), "hof_1234".into()),
            ("transcription_language".into(), "nb-NO".into()),
        ],
        |id| id.starts_with("hof_"),
    )
    .unwrap();
    assert_eq!(ok.strategy_name.as_deref(), Some("direct_contact"));
    assert_eq!(ok.oracle_session, "nova");
    assert!(ok.fresh);
    assert!(ok.handoff);
    assert_eq!(ok.handoff_id, "hof_1234");
    assert_eq!(ok.transcription_language.as_deref(), Some("no"));

    assert!(
        parse_call_query(&[("podcast_artifact".into(), "p1".into())], |_| true).is_err()
    );
    assert!(
        parse_call_query(&[("new_conversation".into(), "yes".into())], |_| true).is_err()
    );
    assert!(
        parse_call_query(&[("handoff".into(), "manual".into())], |_| true).is_err()
    );
    assert!(
        parse_call_query(&[("handoff_id".into(), "bad".into())], |id| id.starts_with("hof_"))
            .is_err()
    );

    let q = vec![("principal".into(), "phone-42".into())];
    assert_eq!(resolve_handoff_principal("admin", "admin", &q), "phone-42");
    assert_eq!(resolve_handoff_principal("phone-7", "admin", &q), "phone-7");
}

#[test]
fn elevenlabs_session_handles_handshake_delegation_barge_in_and_model_mismatch() {
    let mut session = ElevenSession::new(
        "eleven_realtime_v1_mini".into(),
        "brian".into(),
        false,
    );
    let started = session.send(&json!({
        "type": "session.start",
        "session": { "instructions": "Be brief." }
    }));
    assert_eq!(started.len(), 1);
    assert!(matches!(&started[0], ElevenEffect::Send(v) if v["type"] == "session.update"));

    let ready = session.receive(
        &json!({
            "type": "session.updated",
            "session": { "model": "eleven_realtime_v1_mini" }
        }),
        10,
    );
    assert!(matches!(
        ready.as_slice(),
        [ElevenEffect::Event(v)] if v["type"] == "session.started"
    ));

    // User speaks and model invokes delegate_to_agent.
    let _ = session.receive(
        &json!({ "type": "response.created", "response": { "id": "resp-1" } }),
        20,
    );
    // Simulate automatic turn commitment before response.created so it isn't cancelled.
    let mut session2 = ElevenSession::new("eleven_realtime_v1_mini".into(), "brian".into(), false);
    let _ = session2.send(&json!({"type": "session.start", "session": {"instructions": ""}}));
    let _ = session2.receive(
        &json!({"type": "session.updated", "session": {"model": "eleven_realtime_v1_mini"}}),
        5,
    );
    let _ = session2.receive(&json!({"type": "input_audio_buffer.committed"}), 10);
    let created = session2.receive(
        &json!({"type": "response.created", "response": {"id": "r1"}}),
        12,
    );
    assert!(created.is_empty());

    let done = session2.receive(
        &json!({
            "type": "response.done",
            "response": {
                "id": "r1",
                "status": "completed",
                "output": [{
                    "type": "function_call",
                    "call_id": "call-1",
                    "name": "delegate_to_agent",
                    "arguments": "{\"request\":\"check build status\"}"
                }]
            }
        }),
        25,
    );
    assert!(matches!(
        done.as_slice(),
        [ElevenEffect::Event(v)]
            if v["type"] == "session.delegation.created"
            && v["delegation"]["id"] == "call-1"
    ));

    // Route context arrives and triggers tool output + response.create.
    let _ = session2.hook(ElevenHook::DelegationRouting("call-1".into()));
    let _ = session2.send(&json!({
        "type": "session.commentary.append",
        "content": "Build is green."
    }));
    let finished = session2.hook(ElevenHook::DelegationFinished("call-1".into()));
    assert_eq!(finished.len(), 2);
    assert!(matches!(&finished[0], ElevenEffect::Send(v) if v["type"] == "conversation.item.create"));
    assert!(matches!(&finished[1], ElevenEffect::Send(v) if v["type"] == "response.create"));

    // Model mismatch closes the session with error.
    let mut mismatch = ElevenSession::new("eleven_realtime_v1_max".into(), "brian".into(), true);
    let _ = mismatch.send(&json!({"type": "session.start", "session": {"instructions": ""}}));
    let bad = mismatch.receive(
        &json!({"type": "session.updated", "session": {"model": "wrong-model"}}),
        5,
    );
    assert_eq!(bad.len(), 2);
    assert!(matches!(&bad[1], ElevenEffect::Event(v) if v["reason"] == "model_mismatch"));
}
