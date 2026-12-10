use clarp_core::transcription::{
    ENGINE_GEMINI_SMART, ENGINE_GEMINI_VERBATIM, TranscriptionCapabilities,
};
use clarp_presenter::settings::{format_transcription_engine_detail, transcription_engine_choices};
use serde_json::json;

#[test]
fn transcription_engine_choices_surface_gemini_verbatim_and_smart_labels() {
    let caps = TranscriptionCapabilities::from_json(
        json!({
            "available": true,
            "default_model": "local:whisper-base",
            "engine": ENGINE_GEMINI_VERBATIM,
            "models": [
                { "id": "local:whisper-base", "name": "Whisper Base", "provider": "local", "weight": "local" },
                { "id": ENGINE_GEMINI_VERBATIM, "name": "Gemini Transcribe 1", "provider": "google", "weight": "cloud", "available": true },
                { "id": ENGINE_GEMINI_SMART, "name": "Gemini Transcribe 1 (Smart)", "provider": "google", "weight": "cloud", "available": true },
                { "id": "deepgram:nova-3", "name": "Deepgram Nova-3", "provider": "deepgram", "weight": "cloud", "available": false }
            ]
        })
        .as_object()
        .unwrap(),
    );

    let choices = transcription_engine_choices(&caps, true);
    let ids: Vec<&str> = choices.iter().map(|c| c.value.as_str()).collect();
    assert_eq!(
        ids,
        vec![
            "local:whisper-base",
            ENGINE_GEMINI_VERBATIM,
            ENGINE_GEMINI_SMART
        ],
        "unavailable engines are excluded from picker choices"
    );
    assert_eq!(choices[1].label, "Gemini Transcribe 1");
    assert_eq!(choices[2].label, "Gemini Transcribe 1 (Smart)");
    assert_eq!(format_transcription_engine_detail(&caps), "Gemini Transcribe 1");
}

#[test]
fn transcription_engine_choices_fallback_when_models_omitted_but_gemini_offered() {
    let caps = TranscriptionCapabilities::from_json(
        json!({
            "available": true,
            "engine": ENGINE_GEMINI_SMART
        })
        .as_object()
        .unwrap(),
    );
    let choices = transcription_engine_choices(&caps, true);
    assert_eq!(choices.len(), 2);
    assert_eq!(choices[0].value, ENGINE_GEMINI_VERBATIM);
    assert_eq!(choices[0].label, "Gemini Transcribe 1");
    assert_eq!(choices[1].value, ENGINE_GEMINI_SMART);
    assert_eq!(choices[1].label, "Gemini Transcribe 1 (Smart)");
    assert_eq!(
        format_transcription_engine_detail(&caps),
        "Gemini Transcribe 1 (Smart)"
    );
}
