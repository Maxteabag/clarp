use serde_json::json;

use crate::catalog::{
    BUILT_PROVIDERS, build_cartesia_voice_row, cartesia_list_endpoint, env_keys_mask_from,
    extract_cartesia_names, is_built_provider, key_name_for_provider, percent_encode_query_id,
    project_engines_status, project_host_catalog,
};
use crate::herald::{
    HERALD_FILE_PREFIX, OutsideClipKind, clip_retention_evictions, legacy_preview_audio_event,
    merge_opening_tag, voice_changed_roster_event,
};
use crate::preview::{
    CARTESIA_PREVIEW_FALLBACK_NAME, CARTESIA_PREVIEW_NAME_MAX_CHARS, cartesia_preview_display_name,
    cartesia_preview_hash_input, catalogue_preview_hash_input, legacy_preview_error_is_conflict,
    preview_cache_filename, preview_etag, preview_lock_bucket, preview_prompt,
    should_try_preview_fallback,
};
use crate::profile::{
    AgentVoiceError, CLOUD_SPEECH_OFF_MESSAGE, SPEECH_OFF_MESSAGE, SpeechSettingsError,
    extract_google_error_code, format_unheard_reason, is_google_named,
    validate_agent_voice_request, validate_provider_selection,
};

#[test]
fn catalog_provider_helpers_and_key_mapping() {
    assert!(is_built_provider("cartesia"));
    assert!(is_built_provider("google"));
    assert!(!is_built_provider("local"));
    assert_eq!(key_name_for_provider("cartesia", false), "cartesia");
    assert_eq!(key_name_for_provider("gemini", false), "gemini");
    assert_eq!(key_name_for_provider("gemini", true), "vertex");
    assert_eq!(key_name_for_provider("unknown", false), "");

    assert_eq!(
        cartesia_list_endpoint("", "https://api.cartesia.ai/voices"),
        "https://api.cartesia.ai/voices"
    );
    assert_eq!(
        cartesia_list_endpoint("http://127.0.0.1:9999/tts/bytes", "https://default"),
        "http://127.0.0.1:9999/voices"
    );
}

#[test]
fn env_keys_mask_sets_expected_bits() {
    let mask = env_keys_mask_from(|name| matches!(name, "TYPESAFE_API_KEY" | "GEMINI_API_KEY"));
    assert_eq!(mask, (1 << 0) | (1 << 6));
    assert_eq!(env_keys_mask_from(|_| false), 0);
}

#[test]
fn extract_cartesia_names_and_row_projection() {
    let rows = vec![
        json!({"id": "v 1/a", "name": "Nova", "tagline": "Crisp", "gender": "female"}),
        json!({"id": "", "name": "Ignored"}),
        json!({"id": "v2"}),
    ];
    let names = extract_cartesia_names(&rows);
    assert_eq!(names.len(), 1);
    assert_eq!(names.get("v 1/a").map(String::as_str), Some("Nova"));

    assert_eq!(percent_encode_query_id("v 1/a?b"), "v%201/a%3Fb");
    let projected = build_cartesia_voice_row(&rows[0], Some("Hazel")).unwrap();
    assert_eq!(projected["id"], "v 1/a");
    assert_eq!(projected["name"], "Nova");
    assert_eq!(projected["taken_by"], "Hazel");
    assert_eq!(projected["preview_url"], "/cartesia-voice-preview?id=v%201/a");
    assert_eq!(projected["tagline"], "Crisp");
    assert_eq!(projected["description"], "");
    assert!(build_cartesia_voice_row(&rows[1], None).is_none());

    let fallback_name = build_cartesia_voice_row(&rows[2], None).unwrap();
    assert_eq!(fallback_name["name"], "v2");
}

#[test]
fn project_host_catalog_and_engines_status_apply_built_and_google_refusal() {
    let raw = json!({
        "providers": [
            {"id": "cartesia", "available": true, "selected": true, "fallback": false},
            {"id": "google", "available": true, "selected": false, "fallback": true},
            {"id": "local", "available": true, "selected": false, "fallback": false}
        ],
        "voice_available": false
    });
    let out = project_host_catalog(raw, &BUILT_PROVIDERS, Some("google_id_collision"));
    assert_eq!(out["voice_available"], true);
    let providers = out["providers"].as_array().unwrap();
    assert_eq!(providers[0]["available"], true);
    assert_eq!(providers[1]["available"], false);
    assert_eq!(providers[1]["error"], "google_id_collision");
    assert_eq!(providers[2]["available"], false);

    let engines = json!({
        "providers": [
            {"id": "none", "available": true},
            {"id": "google", "available": true},
            {"id": "local", "available": true}
        ]
    });
    let status = project_engines_status(engines, &BUILT_PROVIDERS, Some("google_id_unverifiable"));
    let list = status["providers"].as_array().unwrap();
    assert_eq!(list[0]["available"], true);
    assert_eq!(list[1]["available"], false);
    assert_eq!(list[1]["error"], "google_id_unverifiable");
    assert_eq!(list[2]["available"], false);
}

#[test]
fn profile_validation_and_error_formatting() {
    assert_eq!(
        extract_google_error_code("GOOGLE_ID_COLLISION: duplicate", |c| c == "google_id_collision"),
        Some("google_id_collision".into())
    );
    assert_eq!(
        extract_google_error_code("unknown: nope", |c| c == "google_id_collision"),
        None
    );

    assert_eq!(
        format_unheard_reason("cartesia", "provider_off", "Hazel", &BUILT_PROVIDERS),
        SPEECH_OFF_MESSAGE
    );
    assert_eq!(
        format_unheard_reason("local", "not_configured", "Hazel", &BUILT_PROVIDERS),
        "the engine local is not built into this Host"
    );
    assert_eq!(
        format_unheard_reason("cartesia", "not_configured", "Hazel", &BUILT_PROVIDERS),
        "the cartesia api_key is not configured"
    );
    assert_eq!(
        format_unheard_reason("cartesia", "no_voice", "Hazel", &BUILT_PROVIDERS),
        "no cartesia voice configured for Hazel"
    );

    assert!(is_google_named(
        "cartesia",
        "none",
        vec![vec![("provider", "google")]]
    ));
    assert!(!is_google_named(
        "cartesia",
        "elevenlabs",
        vec![vec![("voice", "abc")]]
    ));
}

#[test]
fn validate_provider_selection_rules() {
    let ok = validate_provider_selection(
        &json!({"provider": "Cartesia", "fallback": "elevenlabs", "voice": "kokoro"}),
        None,
        &BUILT_PROVIDERS,
    )
    .unwrap();
    assert_eq!(
        ok.into_directory_changes(),
        vec![
            ("speech.provider".into(), "cartesia".into()),
            ("speech.fallback".into(), "elevenlabs".into()),
            ("speech.local_voice".into(), "kokoro".into()),
        ]
    );

    assert_eq!(
        validate_provider_selection(
            &json!({"provider": "google", "fallback": "none"}),
            Some("google_id_collision"),
            &BUILT_PROVIDERS,
        ),
        Err(SpeechSettingsError::Conflict("google_id_collision"))
    );
    assert_eq!(
        validate_provider_selection(
            &json!({"provider": "local", "fallback": "none"}),
            None,
            &BUILT_PROVIDERS,
        ),
        Err(SpeechSettingsError::BadRequest(
            "unsupported TTS provider or fallback"
        ))
    );
}

#[test]
fn validate_agent_voice_request_rules() {
    assert_eq!(
        validate_agent_voice_request("", "v1", "", None, None, |_| true),
        Err(AgentVoiceError::BadRequest("session and voice_id required"))
    );
    let inferred = validate_agent_voice_request("s1", "v1", "", Some("cartesia"), None, |_| false)
        .unwrap();
    assert_eq!(inferred.provider, "cartesia");

    let defaulted =
        validate_agent_voice_request("s1", "v1", "", None, None, |_| false).unwrap();
    assert_eq!(defaulted.provider, "elevenlabs");

    assert_eq!(
        validate_agent_voice_request(
            "s1",
            "en-US-Chirp3-HD-Aoede",
            "google",
            None,
            Some("google_id_collision"),
            |_| true,
        ),
        Err(AgentVoiceError::Conflict("google_id_collision"))
    );
    assert_eq!(
        validate_agent_voice_request("s1", "bad-voice", "google", None, None, |_| false),
        Err(AgentVoiceError::BadRequest("unknown voice"))
    );
}

#[test]
fn preview_prompt_cache_filename_etag_and_fallback_policies() {
    assert_eq!(
        preview_prompt("Nova"),
        "Hello, I'm Nova. This is how I'll sound in Clarp."
    );
    assert_eq!(
        cartesia_preview_display_name(None),
        CARTESIA_PREVIEW_FALLBACK_NAME
    );
    let long = "a".repeat(120);
    assert_eq!(
        cartesia_preview_display_name(Some(&long)).chars().count(),
        CARTESIA_PREVIEW_NAME_MAX_CHARS
    );
    assert_eq!(
        catalogue_preview_hash_input("cartesia", "v1", "hi"),
        "v3\0cartesia\0v1\0\0hi"
    );
    assert_eq!(
        cartesia_preview_hash_input("v1", "Nova", "sonic-3", "hi"),
        "v1\0v1\0Nova\0sonic-3\0hi"
    );
    assert_eq!(
        preview_cache_filename("abc", true, "cartesia", Some("nb")),
        "narration-abc-nb.mp3"
    );
    assert_eq!(
        preview_cache_filename("abc", false, "elevenlabs", Some("nb")),
        "abc.mp3"
    );
    assert_eq!(preview_etag("abc", "cartesia", Some("en")), "abc-en");
    assert_eq!(preview_etag("abc", "gemini", Some("en")), "abc");
    assert_eq!(preview_lock_bucket("abc", 16), b'a' as usize % 16);
    assert_eq!(preview_lock_bucket("", 16), 0);
    assert_eq!(preview_lock_bucket("abc", 0), 0);

    assert!(!should_try_preview_fallback("voice_unavailable"));
    assert!(!should_try_preview_fallback("google_id_collision"));
    assert!(should_try_preview_fallback("upstream timeout"));

    assert!(legacy_preview_error_is_conflict(CLOUD_SPEECH_OFF_MESSAGE));
    assert!(legacy_preview_error_is_conflict("google_id_unverifiable"));
    assert!(!legacy_preview_error_is_conflict("bad gateway"));
}

#[test]
fn herald_events_prefixes_opening_tag_and_clip_retention() {
    assert_eq!(OutsideClipKind::Herald.file_prefix(), HERALD_FILE_PREFIX);
    assert_eq!(OutsideClipKind::RingOpening.file_prefix(), "");
    assert_eq!(OutsideClipKind::Announcement.file_prefix(), "");

    let mut ev = json!({"type": "audio"});
    merge_opening_tag(&mut ev, &json!({"tag": {"opening": true, "call_id": "c1"}}));
    assert_eq!(ev["opening"], true);
    assert_eq!(ev["call_id"], "c1");

    assert_eq!(
        voice_changed_roster_event("hazel"),
        json!({"type": "agent-roster", "kind": "voice-changed", "session": "hazel"})
    );
    assert_eq!(
        legacy_preview_audio_event("clip.mp3", "hazel"),
        json!({"type": "audio", "url": "/audio/clip.mp3", "name": "clip.mp3", "session": "hazel", "preview": true})
    );

    // Clips: idx 0 is newest (ts 1000, 60B), idx 1 is medium (ts 900, 60B -> exceeds 100B cap),
    // idx 2 is expired (ts 100, 10B -> age 950 > 500).
    let evict = clip_retention_evictions(&[(1000, 60), (900, 60), (100, 10)], 1050, 500, 100);
    assert_eq!(evict, vec![1, 2]);
}
