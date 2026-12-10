use serde_json::json;

use crate::audio::{
    SOUND_SIGNS_MAX, decode_b64_into, encode_phone_audio_append, encode_voice_audio_delta_plain,
    is_plain_json_ascii, valid_b64_pcm, valid_phone_audio,
};
use crate::cli::{
    CallCliCommand, build_ring_request_body, parse_call_subcommand, validate_ring_cli,
};
use crate::policy::{
    ADMINISTRATOR, CLOUD_SPEECH_OFF, CallAction, CallPrincipal, FULL_ONLY_ERROR, extract_text,
    parse_android_modes, parse_json_body, parse_opening_id, resolve_caller, should_save_transcript,
    transcript_keep_days, validate_change_request, validate_live_user_call_request,
    validate_start_request,
};
use crate::state::{
    AvailabilityInput, CallAvailability, RecentCallRecord, RecentsBook, RingState,
    RingTransitionError, WAIT_KEPT_MS, WaitTracker, evaluate_availability,
};
use crate::tools::{
    LIVE_TOOL_LEDGER_TTL_SECS, auto_callback_args, classify_delegation_status,
    classify_reconcile_status, failed_ledger_receipt, is_callback_tool,
    is_recorded_tool_receipt_status, ledger_row_expired, merge_director_receipt,
};

#[test]
fn resolve_caller_enforces_full_scope_and_flags_agent_tokens() {
    let admin = resolve_caller(CallPrincipal::Administrator).unwrap();
    assert_eq!(admin.caller, ADMINISTRATOR);
    assert!(!admin.via_agent_token);

    let tools = resolve_caller(CallPrincipal::Tools).unwrap();
    assert_eq!(tools.caller, ADMINISTRATOR);
    assert!(tools.via_agent_token);

    let device = resolve_caller(CallPrincipal::FullDevice("device_abc")).unwrap();
    assert_eq!(device.caller, "device_abc");
    assert!(!device.via_agent_token);

    let limited = resolve_caller(CallPrincipal::LimitedDevice).unwrap_err();
    assert_eq!(limited.status, 401);
    assert_eq!(limited.error, FULL_ONLY_ERROR);
}

#[test]
fn call_actions_round_trip_and_classify_agent_requirement() {
    for &raw in CallAction::ALL {
        let parsed = CallAction::parse(raw).unwrap();
        assert_eq!(parsed.as_str(), raw);
        assert_eq!(parsed.requires_agent(), raw != "end");
    }
    assert!(CallAction::parse("invalid").is_none());
}

#[test]
fn start_and_change_request_validation_matches_wire_rules() {
    assert_eq!(parse_json_body(b""), json!({}));
    assert!(parse_json_body(b"not-json").is_null());

    let start_ok = validate_start_request(&json!({
        "agents": ["alpha", 42, null],
        "request_id": "req-1",
        "principal": "device_1",
        "by": "beta"
    }))
    .unwrap();
    assert_eq!(start_ok.agents, vec!["alpha", "42", ""]);
    assert_eq!(start_ok.request_id, "req-1");
    assert_eq!(start_ok.principal, "device_1");
    assert_eq!(start_ok.by_raw, "beta");

    let bad_mode = validate_start_request(&json!({"mode": "live", "agents": ["a"]})).unwrap_err();
    assert_eq!(bad_mode.status, 400);
    assert_eq!(bad_mode.error, "mode_not_supported_here");

    let bad_agents = validate_start_request(&json!({"agents": "not-list"})).unwrap_err();
    assert_eq!(bad_agents.status, 400);
    assert_eq!(bad_agents.error, "agents must be a list");

    let change_ok = validate_change_request(&json!({
        "call_id": "c-1",
        "agent": "alpha",
        "by": 7
    }))
    .unwrap();
    assert_eq!(change_ok.call_id, "c-1");
    assert_eq!(change_ok.agent, "alpha");
    assert_eq!(change_ok.by_raw, "7");
    assert_eq!(extract_text(&json!({"k": true}), "k"), "");

    let bad_change = validate_change_request(&json!(["not-object"])).unwrap_err();
    assert_eq!(bad_change.status, 400);
    assert_eq!(bad_change.error, "bad json");
}

#[test]
fn live_user_call_request_checks_auth_shape_and_cloud_speech_in_order() {
    let body = json!({"agent": "a", "request_id": "r1", "client_nonce": "n1"});
    assert!(validate_live_user_call_request("device_1", true, &body, false).is_ok());

    let unauth = validate_live_user_call_request("administrator", true, &body, false).unwrap_err();
    assert_eq!(unauth.status, 403);
    assert_eq!(unauth.error, "live_auth");

    let unpaired = validate_live_user_call_request("device_1", false, &body, false).unwrap_err();
    assert_eq!(unpaired.status, 403);

    let extra_field = json!({"agent": "a", "request_id": "r1", "client_nonce": "n1", "x": 1});
    let invalid =
        validate_live_user_call_request("device_1", true, &extra_field, false).unwrap_err();
    assert_eq!(invalid.status, 400);
    assert_eq!(invalid.error, "live_request_invalid");

    let no_cloud = validate_live_user_call_request("device_1", true, &body, true).unwrap_err();
    assert_eq!(no_cloud.status, 409);
    assert_eq!(no_cloud.error, CLOUD_SPEECH_OFF);
    assert_eq!(no_cloud.body(), json!({"ok": false, "error": CLOUD_SPEECH_OFF}));
}

#[test]
fn opening_id_android_modes_and_transcript_policies_work() {
    assert_eq!(
        parse_opening_id("call-open:ring-99:attempt-1"),
        Some(("ring-99", "attempt-1"))
    );
    assert_eq!(parse_opening_id("other:ring-99:1"), None);
    assert_eq!(parse_opening_id("call-open:no-colon"), None);

    assert_eq!(
        parse_android_modes("fcm", r#"["agent_live_v1"]"#),
        Some(vec!["agent_live_v1".to_string()])
    );
    assert_eq!(parse_android_modes("apns", r#"["agent_live_v1"]"#), None);
    assert_eq!(parse_android_modes("fcm", "[]"), None);

    let cfg = json!({"save_transcript": true, "transcript_keep_days": 30});
    assert!(should_save_transcript(&cfg));
    assert_eq!(transcript_keep_days(&cfg), Some(30));
    assert_eq!(
        transcript_keep_days(&json!({"transcript_keep_days": 0})),
        None
    );
    assert_eq!(
        transcript_keep_days(&json!({"transcript_keep_days": 400})),
        None
    );
}

#[test]
fn ring_state_machine_and_availability_policies_enforce_invariants() {
    assert_eq!(RingState::parse("ringing"), Some(RingState::Ringing));
    assert!(!RingState::Ringing.is_terminal());
    assert!(RingState::Answered.is_terminal());
    assert_eq!(
        RingState::Ringing.transition(RingState::Answered),
        Ok(RingState::Answered)
    );
    assert_eq!(
        RingState::Ringing.transition(RingState::Ringing),
        Err(RingTransitionError::NoOp)
    );
    assert_eq!(
        RingState::Declined.transition(RingState::Answered),
        Err(RingTransitionError::AlreadyTerminal(RingState::Declined))
    );

    let base = AvailabilityInput {
        rings_enabled: true,
        device_paired: true,
        device_receives_rings: true,
        agent_cloud_speech: true,
        live_voice_requested: true,
        active_ring_present: false,
    };
    assert!(evaluate_availability(base).is_available());
    assert_eq!(
        evaluate_availability(AvailabilityInput {
            device_paired: false,
            ..base
        }),
        CallAvailability::DeviceNotPaired
    );
    assert_eq!(
        evaluate_availability(AvailabilityInput {
            agent_cloud_speech: false,
            ..base
        }),
        CallAvailability::CloudSpeechOff
    );
    assert_eq!(
        evaluate_availability(AvailabilityInput {
            rings_enabled: false,
            ..base
        }),
        CallAvailability::RingsDisabled
    );
    assert_eq!(
        evaluate_availability(AvailabilityInput {
            device_receives_rings: false,
            ..base
        }),
        CallAvailability::DeviceOptedOut
    );
    assert_eq!(
        evaluate_availability(AvailabilityInput {
            active_ring_present: true,
            ..base
        }),
        CallAvailability::RingAlreadyActive
    );
}

#[test]
fn recents_book_deduplicates_bounds_and_wait_tracker_evicts_expired() {
    let mut book = RecentsBook::with_limit(2);
    for (idx, id) in ["c1", "c2", "c3"].iter().enumerate() {
        book.record(RecentCallRecord {
            call_id: (*id).to_string(),
            principal: "device_1".to_string(),
            agent_session: "alpha".to_string(),
            outcome: RingState::Answered,
            started_at_ms: idx as i64 * 1000,
            ended_at_ms: idx as i64 * 1000 + 500,
        });
    }
    assert_eq!(book.len(), 2);
    let recent = book.for_principal("device_1", 10);
    assert_eq!(recent[0].call_id, "c3");
    assert_eq!(recent[1].call_id, "c2");

    let mut tracker = WaitTracker::default();
    tracker.insert("1:100".into(), "ring-1".into(), 100);
    assert_eq!(tracker.get("1:100").as_deref(), Some("ring-1"));
    tracker.insert("2:200".into(), "ring-2".into(), 100 + WAIT_KEPT_MS + 1);
    assert_eq!(tracker.get("1:100"), None);
    assert_eq!(tracker.get("2:200").as_deref(), Some("ring-2"));
    tracker.remove("2:200");
    assert!(tracker.is_empty());
}

#[test]
fn audio_b64_validation_decoding_and_wire_encoding_match_contract() {
    // 2 PCM bytes -> "AQI=" (4 base64 chars, 1 pad -> 2 decoded bytes, even)
    assert!(valid_b64_pcm("AQI=", SOUND_SIGNS_MAX));
    // 1 byte -> "AQ==" (odd decoded length -> invalid 16-bit PCM)
    assert!(!valid_b64_pcm("AQ==", SOUND_SIGNS_MAX));
    assert!(!valid_b64_pcm("", SOUND_SIGNS_MAX));
    assert!(!valid_b64_pcm("bad!", SOUND_SIGNS_MAX));
    assert!(valid_phone_audio(&json!({"audio": "AQI="}), SOUND_SIGNS_MAX));

    let mut buf = Vec::new();
    assert!(decode_b64_into("AQI=", &mut buf));
    assert_eq!(buf, vec![1, 2]);
    assert!(!decode_b64_into("$$$", &mut buf));
    assert!(buf.is_empty());

    assert!(is_plain_json_ascii("AQI="));
    assert!(!is_plain_json_ascii("bad\"quote"));
    assert_eq!(
        encode_voice_audio_delta_plain("AQI=").as_deref(),
        Some(r#"{"type":"session.output_audio.delta","delta":"AQI="}"#)
    );
    assert!(encode_voice_audio_delta_plain("a\\b").is_none());
    assert_eq!(
        encode_phone_audio_append("AQI="),
        r#"{"type": "session.input_audio.append", "audio": "AQI="}"#
    );
}

#[test]
fn live_tool_policies_classify_receipts_reconciliation_and_auto_callback() {
    assert!(!ledger_row_expired(Some(1000.0), 1000.0 + LIVE_TOOL_LEDGER_TTL_SECS - 1.0));
    assert!(ledger_row_expired(Some(1000.0), 1000.0 + LIVE_TOOL_LEDGER_TTL_SECS));
    assert_eq!(
        failed_ledger_receipt("delegate_to_agent")["error"],
        "ledger unavailable"
    );
    assert_eq!(classify_delegation_status(Some("refused")), "not_done");
    assert_eq!(classify_delegation_status(Some("unknown_delivery")), "unconfirmed");
    assert_eq!(classify_delegation_status(Some("forwarded")), "done");

    assert_eq!(classify_reconcile_status(Some("sendt"), true), "forwarded");
    assert_eq!(classify_reconcile_status(Some("sendt"), false), "unknown_delivery");
    assert_eq!(classify_reconcile_status(Some("sender"), false), "queued_at_regi");
    assert_eq!(classify_reconcile_status(Some("feil"), false), "not_forwarded");

    assert!(is_recorded_tool_receipt_status(Some("forwarded")));
    assert!(!is_recorded_tool_receipt_status(Some("failed")));
    assert!(is_callback_tool(Some("schedule_callback")));
    assert!(!is_callback_tool(Some("delegate_to_agent")));

    let receipts = vec![json!({"tool": "delegate_to_agent", "status": "queued_at_regi"})];
    let auto = auto_callback_args(&json!({"minutes": 15}), false, &receipts).unwrap();
    assert_eq!(auto["minutes"], 15);
    assert!(auto_callback_args(&json!({"minutes": 15}), true, &receipts).is_none());
    assert!(auto_callback_args(&json!(null), false, &receipts).is_none());

    let merged = merge_director_receipt(
        "delegate_to_agent",
        "Alpha",
        "rq-1",
        &json!({"state": "ignored", "status": "forwarded", "intent": "i1", "empty": null}),
    );
    assert_eq!(merged["status"], "forwarded");
    assert_eq!(merged["intent"], "i1");
    assert!(merged.get("state").is_none());
    assert!(merged.get("empty").is_none());
}

#[test]
fn cli_subcommands_and_ring_validation_work() {
    assert_eq!(parse_call_subcommand("status"), Some(CallCliCommand::Status));
    assert_eq!(parse_call_subcommand("transfer"), Some(CallCliCommand::Change("transfer")));
    assert_eq!(parse_call_subcommand("ring"), Some(CallCliCommand::Ring("ring")));
    assert_eq!(parse_call_subcommand("unknown"), None);

    assert!(validate_ring_cli(Some("why"), Some("hi"), false, None).is_ok());
    assert!(validate_ring_cli(None, Some("hi"), false, None).is_err());
    assert!(validate_ring_cli(Some("why"), Some("hi"), true, None).is_err());
    assert!(validate_ring_cli(Some("why"), Some("hi"), false, Some("ctx.json")).is_err());
    assert!(validate_ring_cli(Some("why"), Some("hi"), true, Some("ctx.json")).is_ok());

    let body = build_ring_request_body(
        Some("urgent"),
        Some("hello"),
        Some("alpha"),
        Some(json!({"topic": "deploy"})),
        true,
    );
    assert_eq!(body["reason"], "urgent");
    assert_eq!(body["opening_line"], "hello");
    assert_eq!(body["agent"], "alpha");
    assert_eq!(body["conversation_mode"], "agent_live_v1");
    assert_eq!(body["opening_mode"], "listen_first");
}
