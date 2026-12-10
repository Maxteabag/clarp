use serde_json::{Value, json};

use crate::*;

#[test]
fn settings_defaults_and_clamping_match_contract() {
    assert_eq!(resolve_default_engine(None, "local"), "local");
    assert_eq!(resolve_default_engine(Some("  "), "local"), "local");
    assert_eq!(
        resolve_default_engine(Some(" deepgram:nova-3 "), "local"),
        "deepgram:nova-3"
    );
    assert_eq!(resolve_turn_taking(None), "native");
    assert_eq!(resolve_turn_taking(Some("provider")), "provider");
    assert_eq!(resolve_turn_taking(Some("other")), "native");
    assert_eq!(clamp_long_form_threshold(None), 30);
    assert_eq!(clamp_long_form_threshold(Some("0")), 1);
    assert_eq!(clamp_long_form_threshold(Some("9999")), 3600);
    assert_eq!(clamp_long_form_threshold(Some("120")), 120);
    assert_eq!(clamp_long_form_threshold(Some("not-a-num")), 30);
}

#[test]
fn settings_body_and_field_validation_rules() {
    assert!(parse_settings_body(b"").unwrap().is_empty());
    assert!(parse_settings_body(b"{\"engine\":\"local\"}").is_ok());
    assert_eq!(parse_settings_body(b"[]").unwrap_err(), "bad json");
    assert_eq!(parse_settings_body(b"{").unwrap_err(), "bad json");

    assert_eq!(
        validate_engine_choice(Some(""), |_| false).unwrap().as_deref(),
        Some("local")
    );
    assert_eq!(
        validate_engine_choice(Some("deepgram:nova-3"), |_| false)
            .unwrap()
            .as_deref(),
        Some("deepgram:nova-3")
    );
    assert_eq!(
        validate_engine_choice(Some("bogus"), |_| true).unwrap_err(),
        "unknown transcription engine: bogus"
    );

    assert_eq!(
        validate_turn_taking(Some("")).unwrap().as_deref(),
        Some("native")
    );
    assert_eq!(
        validate_turn_taking(Some("provider")).unwrap().as_deref(),
        Some("provider")
    );
    assert_eq!(
        validate_turn_taking(Some("magic")).unwrap_err(),
        "unknown turn-taking strategy: magic"
    );
    assert!(validate_provider_turn_taking("native", false).is_ok());
    assert!(validate_provider_turn_taking("provider", true).is_ok());
    assert!(validate_provider_turn_taking("provider", false).is_err());

    assert_eq!(validate_retain_audio(Some(&json!(true))).unwrap(), Some(true));
    assert_eq!(
        validate_retain_audio(Some(&json!("yes"))).unwrap_err(),
        "retain_audio must be boolean"
    );

    assert_eq!(
        validate_long_form_threshold(Some(&json!(45))).unwrap(),
        Some(45)
    );
    assert_eq!(
        validate_long_form_threshold(Some(&json!(0))).unwrap_err(),
        "long_form_threshold_sec must be between 1 and 3600"
    );
    assert_eq!(
        validate_long_form_threshold(Some(&json!(1.5))).unwrap_err(),
        "long_form_threshold_sec must be an integer"
    );

    assert_eq!(
        validate_long_form_model(Some(&json!("  ")), |_| true)
            .unwrap()
            .as_deref(),
        Some("")
    );
    assert_eq!(
        validate_long_form_model(Some(&json!(42)), |_| false).unwrap_err(),
        "long_form_model must be a string"
    );
}

#[test]
fn local_only_routing_filter_strips_cloud_engines_and_refuses_when_empty() {
    let is_cloud = |m: &str| m.starts_with("deepgram:") || m.starts_with("elevenlabs:");

    let mut mixed = vec!["deepgram:nova-3".to_string(), "faster-whisper:small".to_string()];
    assert!(filter_local_only_order(&mut mixed, true, is_cloud).is_ok());
    assert_eq!(mixed, vec!["faster-whisper:small"]);

    let mut cloud_only = vec!["elevenlabs:scribe_v2".to_string()];
    assert_eq!(
        filter_local_only_order(&mut cloud_only, true, is_cloud).unwrap_err(),
        CLOUD_EARS_OFF
    );

    let mut local_without_own = vec!["faster-whisper:small".to_string()];
    assert_eq!(
        filter_local_only_order(&mut local_without_own, false, is_cloud).unwrap_err(),
        CLOUD_EARS_OFF
    );

    assert!(is_own_engine_alias("", None));
    assert!(is_own_engine_alias("local", None));
    assert!(is_own_engine_alias("server-default", None));
    assert!(is_own_engine_alias("faster-whisper:small", Some("faster-whisper:small")));
    assert!(!is_own_engine_alias("deepgram:nova-3", Some("faster-whisper:small")));
    assert!(is_unknown_setting_engine("bare", false, false));
    assert!(!is_unknown_setting_engine("custom:local-model", false, false));
    assert!(is_unknown_setting_engine("deepgram:unknown", false, true));
    assert!(!is_unknown_setting_engine("deepgram:nova-3", true, true));
}

#[test]
fn agent_hearing_entry_clears_unique_persona_only_on_default() {
    assert_eq!(
        build_agent_hearing_entry("alpha", "Nova", false, "no,en"),
        json!({"alpha": "no,en"})
    );
    assert_eq!(
        build_agent_hearing_entry("alpha", "Nova", false, "default"),
        json!({"alpha": null, "nova": null})
    );
    assert_eq!(
        build_agent_hearing_entry("alpha", "Nova", true, "default"),
        json!({"alpha": null})
    );
    let view = build_heard_as_view(
        "alpha",
        "a-1",
        None,
        Some(vec![NOVA.to_string()]),
        "en",
        "local",
    );
    assert_eq!(view["language"], "en");
    assert_eq!(view["own_language"], false);
    assert_eq!(view["own_engines"], true);
    assert_eq!(view["engines"], json!([NOVA]));
}

#[test]
fn transcript_header_and_content_length_framing_rules() {
    assert_eq!(extract_utterance_id("u-1", "t-1"), "u-1");
    assert_eq!(extract_utterance_id("", "  t-2  "), "t-2");
    let long = "x".repeat(200);
    assert_eq!(extract_utterance_id(&long, "").len(), 128);

    assert_eq!(parse_client_ts("1700000000.9"), Some(1_700_000_000));
    assert_eq!(parse_client_ts("NaN"), None);
    assert_eq!(parse_client_ts("inf"), None);

    assert_eq!(
        parse_content_length("1024", 4096),
        ContentLengthOutcome::Valid(1024)
    );
    assert_eq!(
        parse_content_length("", 4096),
        ContentLengthOutcome::Invalid(AudioSizeError::OutOfRange(0))
    );
    assert_eq!(
        parse_content_length("5000", 4096),
        ContentLengthOutcome::Invalid(AudioSizeError::OutOfRange(5000))
    );
    assert_eq!(
        parse_content_length("abc", 4096),
        ContentLengthOutcome::Invalid(AudioSizeError::BadContentLength)
    );
    assert_eq!(normalize_content_type(""), "audio/webm");
    assert_eq!(normalize_content_type("audio/wav"), "audio/wav");
    assert_eq!(normalize_content_type("audio/webm; codecs=opus"), "audio/webm");
    assert_eq!(
        normalize_content_type("text/html; charset=utf-8"),
        "application/octet-stream"
    );
    assert_eq!(
        normalize_content_type("image/svg+xml"),
        "application/octet-stream"
    );
    assert_eq!(format_duration_ms(0.0), None);
    assert_eq!(format_duration_ms(1.23456), Some(1234.6));
    assert_eq!(effective_model_label("", None), "server-default");
    assert_eq!(effective_model_label(NOVA, Some(SCRIBE)), SCRIBE);
}

#[test]
fn kept_job_record_and_wire_builders_preserve_shape() {
    let ans = json!({"text": "hello", "trace_id": "tr1", "ends_terminal": false, "herald_consumed": false});
    let kept = build_kept_job_record("fp-1", &ans);
    assert_eq!(match_kept_job_record(&kept, "fp-1").unwrap(), Some(ans.clone()));
    assert_eq!(
        match_kept_job_record(&kept, "fp-2").unwrap_err(),
        KeptJobError::FingerprintMismatch
    );

    let timeline = build_transcript_timeline_payload(
        "alpha",
        "tr1",
        "u1",
        Some(100),
        Some(500.0),
        "hello",
        128,
        "audio/webm",
        true,
        &ans,
        "server-default",
    );
    assert_eq!(timeline["detail"]["model"], "server-default");
    assert_eq!(timeline["detail"]["bytes"], 128);

    let status = build_providers_status_wire(
        "local",
        "en",
        vec![("alpha".into(), "no".into())],
        vec![],
        "",
        "",
        "",
        "native",
        false,
        "",
        30,
        false,
        false,
        vec![],
        vec![],
    );
    assert_eq!(status["stream_path"], "/stt/stream");
    assert_eq!(status["long_form_threshold_range"], json!({"min": 1, "max": 3600}));
    assert_eq!(status["agent_languages"]["alpha"], "no");
    assert_eq!(status["turn_taking_options"][0]["id"], "native");
    assert_eq!(status["turn_taking_options"][1]["available"], false);

    let caps = build_capabilities_wire("faster-whisper:small", "local", "native", vec![], Value::Array(vec![]));
    assert_eq!(caps["available"], false);
    assert_eq!(caps["adapters"], json!([]));
    assert_eq!(caps["custom_adapters_supported"], json!(false));

    assert!(is_gemini_transcribe_model(GEMINI_TRANSCRIBE));
    assert!(is_gemini_transcribe_model(GEMINI_TRANSCRIBE_SMART));
    assert!(!is_gemini_transcribe_model(CHIRP));
    assert_eq!(validate_live_streaming(Some(&json!(true))).unwrap(), Some(true));
    assert_eq!(validate_live_streaming(Some(&json!(false))).unwrap(), Some(false));
    assert_eq!(
        validate_live_streaming(Some(&json!("yes"))).unwrap_err(),
        "live_streaming must be boolean"
    );
    assert!(resolve_live_streaming(None, true));
    assert!(!resolve_live_streaming(None, false));
    assert!(!resolve_live_streaming(Some("false"), true));
    assert!(resolve_live_streaming(Some("true"), true));
}
