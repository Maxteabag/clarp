use clarp_core::transcription::{
    DEFAULT_LIVE_PATH, ENGINE_GEMINI_LIVE, ENGINE_GEMINI_SMART, ENGINE_GEMINI_VERBATIM,
    LIVE_CHUNK_BYTES, LiveAction, LivePhase, LiveServerFrame, LiveSessionState, LiveStart,
    Pcm16kChunker, TranscriptionCapabilities, TranscriptionFeatures, engine_display_name,
    format_live_preview, parse_server_frame, should_use_live,
};
use serde_json::{Value, json};

fn obj(value: Value) -> clarp_core::json::Object {
    value.as_object().cloned().expect("json object")
}

#[test]
fn parses_server_info_transcription_features_from_capabilities_and_contract() {
    let from_caps = TranscriptionFeatures::from_server_info(&obj(json!({
        "capabilities": { "features": ["transcription", "transcription_gemini", "live_transcription"] }
    })));
    assert!(from_caps.gemini);
    assert!(from_caps.live);

    let from_contract = TranscriptionFeatures::from_server_info(&obj(json!({
        "contract": { "host": 242, "features": { "transcription_gemini": 242, "live_transcription": 242 } }
    })));
    assert!(from_contract.gemini);
    assert!(from_contract.live);

    let legacy = TranscriptionFeatures::from_server_info(&obj(json!({
        "capabilities": { "features": ["transcription"] }
    })));
    assert!(!legacy.gemini);
    assert!(!legacy.live);
}

#[test]
fn parses_transcription_capabilities_and_live_activation_gate() {
    let caps = TranscriptionCapabilities::from_json(&obj(json!({
        "available": true,
        "default_model": "local:whisper-large-v3-turbo",
        "engine": "google:gemini-transcribe-1",
        "live_streaming_supported": true,
        "live_streaming_engine": "google:gemini-transcribe-live-1",
        "live_streaming_enabled": true,
        "live_streaming_path": "/transcribe/live",
        "models": [
            { "id": "local:whisper-large-v3-turbo", "name": "Whisper Large v3 Turbo", "provider": "local", "model": "whisper-large-v3-turbo", "weight": "local" },
            { "id": "google:gemini-transcribe-1", "name": "Gemini Transcribe 1", "provider": "google", "model": "gemini-transcribe-1", "weight": "cloud", "available": true },
            { "id": "google:gemini-transcribe-1-smart", "name": "Gemini Transcribe 1 (Smart)", "provider": "google", "model": "gemini-transcribe-1-smart", "weight": "cloud", "available": true }
        ]
    })));

    assert!(caps.available);
    assert_eq!(caps.default_model, "local:whisper-large-v3-turbo");
    assert_eq!(caps.engine, ENGINE_GEMINI_VERBATIM);
    assert!(caps.live_streaming_supported);
    assert_eq!(caps.live_streaming_engine.as_deref(), Some(ENGINE_GEMINI_LIVE));
    assert!(caps.live_streaming_enabled);
    assert_eq!(caps.live_streaming_path, DEFAULT_LIVE_PATH);
    assert_eq!(caps.models.len(), 3);
    assert!(caps.models[0].available, "local model without explicit available defaults true");
    assert_eq!(caps.models[1].name, "Gemini Transcribe 1");
    assert_eq!(caps.models[2].name, "Gemini Transcribe 1 (Smart)");

    let live_features = TranscriptionFeatures { gemini: true, live: true };
    assert!(should_use_live(live_features, &caps));

    // Disabled by user setting -> batch only.
    let mut disabled = caps.clone();
    disabled.apply_settings_reply(&obj(json!({ "live_streaming": false, "engine": ENGINE_GEMINI_SMART })));
    assert!(!disabled.live_streaming_enabled);
    assert_eq!(disabled.engine, ENGINE_GEMINI_SMART);
    assert!(!should_use_live(live_features, &disabled));

    // Legacy Host without live_transcription feature -> batch only.
    assert!(!should_use_live(TranscriptionFeatures::default(), &caps));
}

#[test]
fn canonical_gemini_engine_display_names() {
    assert_eq!(engine_display_name(ENGINE_GEMINI_VERBATIM, ""), "Gemini Transcribe 1");
    assert_eq!(engine_display_name(ENGINE_GEMINI_SMART, ""), "Gemini Transcribe 1 (Smart)");
    assert_eq!(engine_display_name(ENGINE_GEMINI_LIVE, ""), "Gemini Transcribe Live 1");
    assert_eq!(engine_display_name("local:base", "Whisper Base"), "Whisper Base");
    assert_eq!(engine_display_name("local:base", ""), "local:base");
}

#[test]
fn live_start_frame_matches_wire_contract() {
    let start = LiveStart::for_dictation("mike", "tx-123");
    let parsed: Value = serde_json::from_str(&start.to_json_text()).expect("valid start json");
    assert_eq!(parsed["type"], "start");
    assert_eq!(parsed["sample_rate"], 16_000);
    assert_eq!(parsed["channels"], 1);
    assert_eq!(parsed["session"], "mike");
    assert_eq!(parsed["transcription_id"], "tx-123");
    assert_eq!(parsed["hands_free"], false);
    assert!(parsed.get("language").is_none(), "empty language omitted for auto 88-language LID");
}

#[test]
fn parses_all_server_frames() {
    assert_eq!(
        parse_server_frame(r#"{"type":"ready","engine":"google:gemini-transcribe-live-1","trace_id":"tr-1"}"#).unwrap(),
        LiveServerFrame::Ready {
            engine: ENGINE_GEMINI_LIVE.into(),
            trace_id: "tr-1".into(),
        }
    );
    assert_eq!(
        parse_server_frame(r#"{"type":"interim","text":"hello wor","delta":"wor"}"#).unwrap(),
        LiveServerFrame::Interim { text: "hello wor".into(), delta: "wor".into() }
    );
    assert_eq!(
        parse_server_frame(r#"{"type":"segment","text":"hello world","full_text":"hello world","language":"en"}"#).unwrap(),
        LiveServerFrame::Segment { text: "hello world".into(), full_text: "hello world".into(), language: "en".into() }
    );
    assert_eq!(
        parse_server_frame(r#"{"type":"final","text":"hello world","language":"en","engine":"google:gemini-transcribe-live-1","trace_id":"tr-1","transcription_id":"tx-1"}"#).unwrap(),
        LiveServerFrame::Final {
            text: "hello world".into(),
            language: "en".into(),
            engine: ENGINE_GEMINI_LIVE.into(),
            trace_id: "tr-1".into(),
            transcription_id: "tx-1".into(),
        }
    );
    assert_eq!(
        parse_server_frame(r#"{"type":"error","code":"cloud_speech_disabled","message":"Cloud speech is disabled for this agent"}"#).unwrap(),
        LiveServerFrame::Error {
            code: "cloud_speech_disabled".into(),
            message: "Cloud speech is disabled for this agent".into(),
        }
    );
    assert!(parse_server_frame("not json").is_err());
}

#[test]
fn live_state_machine_buffers_pre_ready_audio_accumulates_segments_and_commits_final() {
    let mut state = LiveSessionState::new("tx-42");
    assert_eq!(state.phase(), LivePhase::Connecting);

    // Chunks captured during handshake are buffered until `ready`.
    assert_eq!(state.on_audio_chunk(vec![1, 2, 3, 4]), None);
    assert_eq!(state.on_audio_chunk(vec![5, 6, 7, 8]), None);

    let flush = state.on_server_frame(LiveServerFrame::Ready {
        engine: ENGINE_GEMINI_LIVE.into(),
        trace_id: "trace-99".into(),
    });
    assert_eq!(state.phase(), LivePhase::Streaming);
    assert_eq!(
        flush,
        vec![
            LiveAction::SendAudio(vec![1, 2, 3, 4]),
            LiveAction::SendAudio(vec![5, 6, 7, 8]),
        ]
    );

    // Streaming chunk sends immediately.
    assert_eq!(
        state.on_audio_chunk(vec![9, 10]),
        Some(LiveAction::SendAudio(vec![9, 10]))
    );

    // Interim -> Segment -> Pause -> Second interim -> Second segment.
    assert_eq!(
        state.on_server_frame(LiveServerFrame::Interim {
            text: "First sen".into(),
            delta: "First sen".into(),
        }),
        vec![LiveAction::PreviewChanged("First sen".into())]
    );
    assert_eq!(
        state.on_server_frame(LiveServerFrame::Segment {
            text: "First sentence.".into(),
            full_text: "First sentence.".into(),
            language: "en".into(),
        }),
        vec![LiveAction::PreviewChanged("First sentence.".into())]
    );
    assert_eq!(state.accumulated(), "First sentence.");

    // Interim with empty `text` composes delta onto accumulated segments.
    assert_eq!(
        state.on_server_frame(LiveServerFrame::Interim {
            text: String::new(),
            delta: "Second part".into(),
        }),
        vec![LiveAction::PreviewChanged("First sentence. Second part".into())]
    );
    assert_eq!(
        state.on_server_frame(LiveServerFrame::Segment {
            text: "Second part.".into(),
            full_text: String::new(),
            language: "nb".into(),
        }),
        vec![LiveAction::PreviewChanged("First sentence. Second part.".into())]
    );
    assert_eq!(state.accumulated(), "First sentence. Second part.");

    // Stop sends `end` and clears live preview while waiting for `final`.
    let stop_actions = state.on_stop_recording();
    assert_eq!(state.phase(), LivePhase::Ending);
    assert_eq!(
        stop_actions,
        vec![LiveAction::PreviewChanged(String::new()), LiveAction::SendEnd]
    );

    // Final commits directly, inheriting ready trace_id / client transcription_id if omitted.
    let commit = state.on_server_frame(LiveServerFrame::Final {
        text: "  First sentence. Second part.  ".into(),
        language: String::new(),
        engine: String::new(),
        trace_id: String::new(),
        transcription_id: String::new(),
    });
    assert_eq!(state.phase(), LivePhase::Completed);
    assert_eq!(commit.len(), 1);
    match &commit[0] {
        LiveAction::Commit(final_res) => {
            assert_eq!(final_res.text, "First sentence. Second part.");
            assert_eq!(final_res.language, "nb");
            assert_eq!(final_res.engine, ENGINE_GEMINI_LIVE);
            assert_eq!(final_res.trace_id, "trace-99");
            assert_eq!(final_res.transcription_id, "tx-42");
        }
        other => panic!("expected Commit, got {other:?}"),
    }
}

#[test]
fn live_state_machine_handles_silence_final_without_fallback() {
    let mut state = LiveSessionState::new("tx-silent");
    state.on_server_frame(LiveServerFrame::Ready {
        engine: ENGINE_GEMINI_LIVE.into(),
        trace_id: "tr-s".into(),
    });
    state.on_stop_recording();
    let actions = state.on_server_frame(LiveServerFrame::Final {
        text: String::new(),
        language: String::new(),
        engine: ENGINE_GEMINI_LIVE.into(),
        trace_id: "tr-s".into(),
        transcription_id: "tx-silent".into(),
    });
    assert_eq!(state.phase(), LivePhase::Completed);
    assert!(matches!(
        actions.as_slice(),
        [LiveAction::Commit(res)] if res.text.is_empty()
    ));
}

#[test]
fn live_state_machine_falls_back_to_batch_on_cloud_speech_disabled_mid_recording() {
    let mut state = LiveSessionState::new("tx-local-only");
    let actions = state.on_server_frame(LiveServerFrame::Error {
        code: "cloud_speech_disabled".into(),
        message: "Cloud speech is disabled for this agent".into(),
    });
    // Still recording: do NOT emit FallbackToBatch yet; keep recording locally!
    assert_eq!(state.phase(), LivePhase::Fallback);
    assert!(actions.is_empty());
    assert_eq!(state.on_audio_chunk(vec![1, 2, 3, 4]), None);

    // When user stops recording, immediately fall back to POST /transcribe.
    let stop_actions = state.on_stop_recording();
    assert!(matches!(
        stop_actions.as_slice(),
        [LiveAction::FallbackToBatch { reason }] if reason.contains("cloud_speech_disabled")
    ));
}

#[test]
fn live_state_machine_falls_back_to_batch_on_disconnect_and_timeout_while_ending() {
    // 1) Disconnect while waiting for `final` triggers immediate batch fallback.
    let mut state = LiveSessionState::new("tx-drop");
    state.on_server_frame(LiveServerFrame::Ready {
        engine: ENGINE_GEMINI_LIVE.into(),
        trace_id: "tr-d".into(),
    });
    state.on_server_frame(LiveServerFrame::Interim {
        text: "partial".into(),
        delta: "partial".into(),
    });
    state.on_stop_recording();
    assert_eq!(state.phase(), LivePhase::Ending);
    let actions = state.on_disconnect("connection reset");
    assert_eq!(state.phase(), LivePhase::Fallback);
    assert!(matches!(
        actions.as_slice(),
        [LiveAction::FallbackToBatch { reason }] if reason == "connection reset"
    ));

    // 2) Timeout while waiting for `final` cancels WS and triggers batch fallback.
    let mut timed = LiveSessionState::new("tx-timeout");
    timed.on_server_frame(LiveServerFrame::Ready {
        engine: ENGINE_GEMINI_LIVE.into(),
        trace_id: "tr-t".into(),
    });
    timed.on_stop_recording();
    let timeout_actions = timed.on_final_timeout();
    assert_eq!(timed.phase(), LivePhase::Fallback);
    assert_eq!(timeout_actions.len(), 2);
    assert_eq!(timeout_actions[0], LiveAction::SendCancel);
    assert!(matches!(timeout_actions[1], LiveAction::FallbackToBatch { .. }));

    // 3) Stopping before `ready` cancels WS and immediately falls back to batch.
    let mut early = LiveSessionState::new("tx-early");
    let early_actions = early.on_stop_recording();
    assert_eq!(early.phase(), LivePhase::Fallback);
    assert_eq!(early_actions.len(), 2);
    assert_eq!(early_actions[0], LiveAction::SendCancel);
    assert!(matches!(early_actions[1], LiveAction::FallbackToBatch { .. }));
}

#[test]
fn live_state_machine_cancel_prevents_batch_fallback() {
    let mut state = LiveSessionState::new("tx-cancel");
    state.on_server_frame(LiveServerFrame::Ready {
        engine: ENGINE_GEMINI_LIVE.into(),
        trace_id: "tr-c".into(),
    });
    state.on_server_frame(LiveServerFrame::Interim {
        text: "hello".into(),
        delta: "hello".into(),
    });
    let cancel_actions = state.on_cancel();
    assert_eq!(state.phase(), LivePhase::Cancelled);
    assert_eq!(
        cancel_actions,
        vec![LiveAction::PreviewChanged(String::new()), LiveAction::SendCancel]
    );
    assert!(state.on_disconnect("closed").is_empty());
    assert!(state.on_stop_recording().is_empty());
}

#[test]
fn live_preview_formatter_collapses_whitespace_and_keeps_latest_words() {
    assert_eq!(format_live_preview("  hello\n\tworld  ", 60), "hello world");
    let long = "one two three four five six seven eight nine ten eleven twelve";
    let formatted = format_live_preview(long, 28);
    assert!(formatted.starts_with('…'));
    assert!(formatted.ends_with("eleven twelve"));
    assert!(formatted.chars().count() <= 28);
}

#[test]
fn pcm16k_chunker_emits_3200_byte_chunks_for_16k_mono_and_48k_stereo() {
    // 16 kHz mono: 3,200 samples = 6,400 bytes -> 2 full 3,200-byte chunks.
    let mut chunker = Pcm16kChunker::new(16_000, 1);
    let mut chunks = Vec::new();
    let samples = vec![0.25f32; 3_300];
    chunker.push_f32(&samples, &mut |c| chunks.push(c));
    assert_eq!(chunks.len(), 2);
    assert!(chunks.iter().all(|c| c.len() == LIVE_CHUNK_BYTES));
    chunker.flush(&mut |c| chunks.push(c));
    assert_eq!(chunks.len(), 3);
    assert_eq!(chunks[2].len(), 200);

    // 48 kHz stereo: 1 second = 48,000 frames * 2 channels = 96,000 samples -> 16,000 mono samples = 32,000 bytes = 10 chunks.
    let mut stereo = Pcm16kChunker::new(48_000, 2);
    let mut stereo_chunks = Vec::new();
    let interleaved = vec![0.5f32; 48_000 * 2];
    stereo.push_f32(&interleaved, &mut |c| stereo_chunks.push(c));
    stereo.flush(&mut |c| stereo_chunks.push(c));
    let total_bytes: usize = stereo_chunks.iter().map(Vec::len).sum();
    assert_eq!(total_bytes, 32_000);
    assert_eq!(stereo_chunks[0].len(), LIVE_CHUNK_BYTES);
}
