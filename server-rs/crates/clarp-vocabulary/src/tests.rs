use std::time::{Duration, SystemTime};

use serde_json::{Map, json};

use crate::*;

#[test]
fn provider_normalization_and_auto_resolution_preserve_order_and_aliases() {
    assert_eq!(normalize_provider(""), Some("auto"));
    assert_eq!(normalize_provider("AUTO"), Some("auto"));
    assert_eq!(normalize_provider("openai"), Some("openai"));
    assert_eq!(normalize_provider("anthropic"), Some("anthropic"));
    assert_eq!(normalize_provider("google"), Some("google"));
    assert_eq!(normalize_provider("gemini"), Some("google"));
    assert_eq!(normalize_provider("typesafe"), Some("typesafe"));
    assert_eq!(normalize_provider("jev"), Some("typesafe"));
    assert_eq!(normalize_provider("unknown-provider"), None);

    // Auto prefers TypeSafe over OpenAI when both keys are present.
    let resolved = resolve_provider("auto", "", |name| match name {
        "typesafe" => Some("ts-key".into()),
        "openai" => Some("oa-key".into()),
        _ => None,
    });
    assert_eq!(
        resolved,
        Some(Resolved {
            provider: Provider::TypeSafe,
            key: "ts-key".into(),
            model: "jev-latest".into(),
        })
    );

    // Explicit provider + custom model override.
    let resolved = resolve_provider("google", "gemini-2.5-flash", |name| {
        (name == "gemini").then(|| "g-key".into())
    });
    assert_eq!(
        resolved,
        Some(Resolved {
            provider: Provider::Google,
            key: "g-key".into(),
            model: "gemini-2.5-flash".into(),
        })
    );

    assert_eq!(
        provider_endpoint("", Provider::Google, "gemini-2.5-flash-lite"),
        format!("{GEMINI_BASE_URL}/gemini-2.5-flash-lite:generateContent")
    );
    assert_eq!(
        provider_endpoint("http://127.0.0.1:9999", Provider::OpenAi, "gpt-4.1-nano"),
        "http://127.0.0.1:9999"
    );
}

#[test]
fn judge_breaker_opens_after_three_failures_or_billing_and_resets_on_success() {
    let judge = Judge::default();
    assert_eq!(judge.remaining(), 0.0);
    judge.record(false, false);
    judge.record(false, false);
    assert_eq!(judge.remaining(), 0.0);
    judge.record(false, false);
    assert!(judge.remaining() > 100.0);
    judge.record(true, false);
    assert_eq!(judge.remaining(), 0.0);

    // Billing error opens immediately for 1 hour.
    judge.record(false, true);
    assert!(judge.remaining() > 3500.0);
}

#[test]
fn chat_request_and_response_parsers_cover_all_llm_providers() {
    let payload = json!({"state": {"transcript": "Thank you for watching!"}});
    let openai_req = build_chat_request(
        Provider::OpenAi,
        "sk-test",
        "gpt-4.1-nano",
        JUNK_SYSTEM_PROMPT,
        &payload,
    );
    assert!(openai_req.is_some());
    if let Some(spec) = openai_req {
        assert_eq!(spec.headers, vec![("Authorization".into(), "Bearer sk-test".into())]);
        assert_eq!(spec.body["model"], "gpt-4.1-nano");
        assert_eq!(spec.body["response_format"]["type"], "json_object");
    }

    let openai_resp = parse_chat_response(
        Provider::OpenAi,
        &json!({
            "choices": [{ "message": { "content": "```json\n{\"answers\":{\"junk\":{\"noul\":0.91}}}\n```" } }],
            "usage": { "prompt_tokens": 42, "completion_tokens": 11 }
        }),
    );
    assert!(openai_resp.is_some());
    if let Some((parsed, inp, out)) = openai_resp {
        assert_eq!(parse_junk_probability(&parsed), Some(0.91));
        assert_eq!((inp, out), (42, 11));
    }

    let anthropic_resp = parse_chat_response(
        Provider::Anthropic,
        &json!({
            "content": [{ "type": "text", "text": "{\"answers\":{\"l_a1\":{\"choice\":\"accurate\"}}}" }],
            "usage": { "input_tokens": 100, "output_tokens": 25 }
        }),
    );
    assert!(anthropic_resp.is_some());
    if let Some((parsed, inp, out)) = anthropic_resp {
        let normalized = normalize_batch_response(parsed, inp, out);
        assert_eq!(normalized["answers"]["l_a1"]["choice"], "accurate");
        assert_eq!(normalized["usage"]["input_tokens"], 100);
        assert_eq!(normalized["usage"]["output_tokens"], 25);
    }

    let google_resp = parse_chat_response(
        Provider::Google,
        &json!({
            "candidates": [{ "content": { "parts": [{ "text": "{\"junk\":0.8}" }] } }],
            "usageMetadata": { "promptTokenCount": 7, "candidatesTokenCount": 3 }
        }),
    );
    assert!(google_resp.is_some());
    if let Some((parsed, inp, out)) = google_resp {
        assert_eq!(parse_junk_probability(&parsed), Some(0.8));
        assert_eq!((inp, out), (7, 3));
    }

    assert!(build_chat_request(Provider::TypeSafe, "k", "m", "s", &payload).is_none());
}

#[test]
fn junk_probability_and_settings_validation_enforce_contracts() {
    assert_eq!(
        parse_junk_probability(&json!({"answers":{"junk":{"noul":0.85}}})),
        Some(0.85)
    );
    assert_eq!(
        parse_junk_probability(&json!({"answers":{"junk":{"noul":null}}})),
        Some(0.0)
    );
    assert_eq!(
        parse_junk_probability(&json!({"answers":{"junk":"0.75"}})),
        Some(0.75)
    );
    assert_eq!(parse_junk_probability(&json!({"other": 1})), None);

    let ok = validate_settings_patch(&json!({
        "enabled": true,
        "timeout_ms": 1500,
        "provider": "gemini",
        "model": " gemini-2.5-flash ",
        "sites": { "junk": true, "labels": false }
    }));
    assert!(ok.is_ok());
    if let Ok(changes) = ok {
        assert!(changes.contains(&("judgments.enabled".into(), "true".into())));
        assert!(changes.contains(&("judgments.timeout_ms".into(), "1500".into())));
        assert!(changes.contains(&("judgments.provider".into(), "google".into())));
        assert!(changes.contains(&("judgments.model".into(), "gemini-2.5-flash".into())));
        assert!(changes.contains(&("judgments.junk".into(), "true".into())));
        assert!(changes.contains(&("judgments.labels".into(), "false".into())));
    }

    assert!(validate_settings_patch(&json!(["not-object"])).is_err());
    assert!(validate_settings_patch(&json!({"timeout_ms": 50})).is_err());
    assert!(validate_settings_patch(&json!({"provider": "bogus"})).is_err());
    assert!(validate_settings_patch(&json!({"sites": {"unknown": true}})).is_err());
    assert!(validate_settings_patch(&json!({"model": "a".repeat(MAX_MODEL_LEN + 1)})).is_err());

    let status = build_status(SettingsSnapshot {
        enabled: true,
        timeout_ms: 900,
        breaker_remaining_secs: 1.24,
        provider: "auto",
        model: "",
        sites: Map::new(),
        resolved: None,
    });
    let full = build_settings_response(
        status,
        ProviderAvailability {
            openai: true,
            ..ProviderAvailability::default()
        },
    );
    assert_eq!(full["settings"]["breaker_open_seconds"], 1.2);
    assert_eq!(full["available_providers"][0]["available"], true);
    assert_eq!(full["available_providers"][1]["available"], true);
    assert_eq!(full["available_providers"][2]["available"], false);
}

#[test]
fn audio_clip_framing_validation_and_retention_eviction() {
    assert!(valid_trace_id("01234567abcdef"));
    assert!(!valid_trace_id("short"));
    assert!(!valid_trace_id("01234567ABCDEF"));
    assert!(!valid_trace_id("../escape00"));

    let audio = b"OggS-mock-audio-payload";
    let meta = ClipMeta {
        trace_id: "0123456789abcdef",
        content_type: "audio/ogg",
        session: "alpha",
        run_id: 7,
        model: "whisper",
        bytes: audio.len(),
        created_at: 1_700_000_000_000,
    };
    let encoded = encode_clip_frame(&meta, audio);
    assert!(encoded.is_some());
    if let Some(frame) = encoded {
        let decoded = decode_clip_frame(&frame);
        assert!(decoded.is_some());
        if let Some((parsed_meta, parsed_audio)) = decoded {
            assert_eq!(parsed_audio, audio);
            assert_eq!(clip_content_type(&parsed_meta), "audio/ogg");
            assert_eq!(parsed_meta["run_id"], 7);
        }
        // Truncated frame must be rejected.
        assert!(decode_clip_frame(&frame[..frame.len() - 1]).is_none());
    }

    // P1-2: non-audio or active content types must fall back to application/octet-stream.
    assert_eq!(
        clip_content_type(&json!({"content_type": "text/html; charset=utf-8"})),
        "application/octet-stream"
    );
    assert_eq!(
        clip_content_type(&json!({"content_type": "image/svg+xml"})),
        "application/octet-stream"
    );
    assert_eq!(
        clip_content_type(&json!({"content_type": "audio/webm; codecs=opus"})),
        "audio/webm"
    );

    let now = SystemTime::UNIX_EPOCH + Duration::from_secs(2_000_000_000);
    let expired = select_expired_clips(
        vec![
            (now - Duration::from_secs(10), "newest"),
            (now - Duration::from_secs(20), "second"),
            (now - Duration::from_secs(30), "over_count"),
            (now - CLIP_MAX_AGE - Duration::from_secs(1), "too_old"),
        ],
        now,
        2,
        CLIP_MAX_AGE,
    );
    assert_eq!(expired, vec!["over_count", "too_old"]);
}

#[test]
fn run_indexing_provider_selection_pack_totals_and_git_parsers() {
    let mut ids = Vec::new();
    for id in [3, 1, 5, 5, 2, 4] {
        remember_id(&mut ids, id, 3);
    }
    assert_eq!(ids, vec![5, 4, 3]);
    assert_eq!(clamp_runs_limit(None), 20);
    assert_eq!(clamp_runs_limit(Some(0)), 1);
    assert_eq!(clamp_runs_limit(Some(999)), PAGE_SIZE);

    assert_eq!(
        select_provider_model("server-default", "large-v3"),
        ("faster-whisper", "large-v3")
    );
    assert_eq!(
        select_provider_model("elevenlabs:scribe_v2", "large-v3"),
        ("elevenlabs", "scribe_v2")
    );

    let audit = json!({
        "unit": "terms",
        "capacity": 100,
        "used": 2,
        "form": "terms",
        "payload": "alpha, beta",
        "included": [
            { "text": "alpha", "pack": "glossary" },
            { "text": "beta", "pack": "workspace" }
        ],
        "dropped": [
            { "text": "gamma", "pack": "glossary" }
        ]
    });
    let totals = summarize_pack_totals(&audit);
    assert_eq!(
        totals,
        vec![
            json!({ "pack": "glossary", "included": 1, "dropped": 1 }),
            json!({ "pack": "workspace", "included": 1, "dropped": 0 }),
        ]
    );

    let run = Run {
        session: "alpha".into(),
        trace: "01234567".into(),
        agent: "ag-1".into(),
        profile: Some("prof-1".into()),
        provider: "openai".into(),
        model: "gpt-4o-transcribe".into(),
        audit,
        transcript: "hello world".into(),
        latency: 45,
        now: 1234,
    };
    let row = run.row(9);
    assert_eq!(row["run_id"], 9);
    assert_eq!(row["used"], 2);
    assert_eq!(row["transcript"], "hello world");

    let stream_audit = build_stream_run_audit(&["Clarp".into(), "Axum".into()], 50);
    assert_eq!(stream_audit["used"], 2);
    assert_eq!(stream_audit["payload"], "Clarp, Axum");

    assert_eq!(
        parse_git_branches("* main\n  remotes/origin/main\n  remotes/origin/HEAD\n  feat/x\n"),
        vec!["main", "feat/x"]
    );
    assert_eq!(parse_git_subjects("fix one\n\nadd two\n"), vec!["fix one", "add two"]);
    assert_eq!(parse_git_paths("a.rs\0b.rs"), vec!["a.rs", "b.rs"]);
}
