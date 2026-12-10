use std::io::{Read, Write};
use std::net::TcpListener;
use std::sync::mpsc;
use std::time::Duration;

use serde_json::json;

use super::*;

fn asked<'a>(listen_for: &'a str, language: Option<&'a str>) -> Asked<'a> {
    Asked {
        listen_for,
        language,
        wait: Duration::from_secs(1),
    }
}

fn static_key(value: &'static str) -> Key {
    Box::new(move || Some(value.to_string()))
}

fn stand_in(
    path: &'static str,
    status: &'static str,
    answer: &'static str,
) -> (String, mpsc::Receiver<String>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let address = format!("http://{}{path}", listener.local_addr().unwrap());
    let (sent, received) = mpsc::channel();
    std::thread::spawn(move || {
        let (mut stream, _) = listener.accept().unwrap();
        let mut seen = Vec::new();
        let mut buffer = [0u8; 4096];
        let (head_end, length) = loop {
            let read = stream.read(&mut buffer).unwrap();
            seen.extend_from_slice(&buffer[..read]);
            let text = String::from_utf8_lossy(&seen).to_string();
            if let Some(at) = text.find("\r\n\r\n") {
                let length = text
                    .lines()
                    .find_map(|line| {
                        let (name, value) = line.split_once(':')?;
                        name.eq_ignore_ascii_case("content-length")
                            .then(|| value.trim().parse::<usize>().ok())?
                    })
                    .unwrap_or(0);
                break (at + 4, length);
            }
            assert!(read > 0, "request ended before headers finished");
        };
        while seen.len() < head_end + length {
            let read = stream.read(&mut buffer).unwrap();
            assert!(read > 0, "request ended before body finished");
            seen.extend_from_slice(&buffer[..read]);
        }
        sent.send(String::from_utf8_lossy(&seen).to_string())
            .unwrap();
        let reply = format!(
            "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\
             Connection: close\r\n\r\n{answer}",
            answer.len()
        );
        stream.write_all(reply.as_bytes()).unwrap();
    });
    (address, received)
}

#[test]
fn presets_configure_expected_endpoints_models_and_auth() {
    let openai = OpenAiCompatibleListener::openai();
    assert_eq!(openai.provider_name(), "OpenAI");
    assert_eq!(openai.endpoint(), OPENAI_ENDPOINT);
    assert_eq!(openai.model(), "gpt-4o-transcribe");
    assert!(openai.requires_api_key());

    let groq = OpenAiCompatibleListener::groq();
    assert_eq!(groq.provider_name(), "Groq");
    assert_eq!(groq.endpoint(), GROQ_ENDPOINT);
    assert_eq!(groq.model(), "whisper-large-v3-turbo");
    assert!(groq.requires_api_key());

    let fireworks = OpenAiCompatibleListener::fireworks();
    assert_eq!(fireworks.provider_name(), "Fireworks");
    assert_eq!(fireworks.endpoint(), FIREWORKS_ENDPOINT);
    assert_eq!(fireworks.model(), "whisper-v3-turbo");
    assert!(fireworks.requires_api_key());

    let mistral = OpenAiCompatibleListener::mistral_voxtral();
    assert_eq!(mistral.provider_name(), "Mistral Voxtral");
    assert_eq!(mistral.endpoint(), MISTRAL_ENDPOINT);
    assert_eq!(mistral.model(), "voxtral-mini-latest");
    assert!(mistral.requires_api_key());

    let speaches = OpenAiCompatibleListener::local_openai_compat(
        "http://127.0.0.1:8000",
        "Systran/faster-whisper-small",
    );
    assert_eq!(
        speaches.endpoint(),
        "http://127.0.0.1:8000/v1/audio/transcriptions"
    );
    assert_eq!(speaches.model(), "Systran/faster-whisper-small");
    assert!(!speaches.requires_api_key());

    assert_eq!(
        normalize_transcription_endpoint("http://127.0.0.1:8080/v1/"),
        "http://127.0.0.1:8080/v1/audio/transcriptions"
    );
    assert_eq!(
        normalize_transcription_endpoint("http://127.0.0.1:8080/v1/audio/transcriptions"),
        "http://127.0.0.1:8080/v1/audio/transcriptions"
    );
    assert_eq!(
        normalize_transcription_endpoint("http://127.0.0.1:8080/inference"),
        "http://127.0.0.1:8080/inference"
    );
}

#[test]
fn request_fields_include_model_format_single_language_and_prompt() {
    let listener = OpenAiCompatibleListener::openai()
        .with_model("whisper-1")
        .with_response_format("verbose_json");

    let fields = listener.fields(&asked("Clarp, Maximus, Superwhisper", Some("en")));
    assert_eq!(
        fields,
        vec![
            ("model", "whisper-1".to_string()),
            ("response_format", "verbose_json".to_string()),
            ("language", "en".to_string()),
            ("prompt", "Clarp, Maximus, Superwhisper".to_string()),
        ]
    );

    // Multi-language sets or empty language are omitted so the provider auto-detects.
    for lang in [Some("en,nb"), Some(""), None] {
        let fields = listener.fields(&asked("", lang));
        assert_eq!(fields.len(), 2, "{lang:?}");
        assert!(!fields.iter().any(|(k, _)| *k == "language"));
        assert!(!fields.iter().any(|(k, _)| *k == "prompt"));
    }
}

#[test]
fn parse_response_handles_json_verbose_json_and_missing_text() {
    let compact = parse_response("OpenAI", &json!({"text": "Hello Clarp"})).unwrap();
    assert_eq!(compact, Heard::text("Hello Clarp", 0.0));

    let verbose = parse_response(
        "Groq",
        &json!({
            "text": "First. Second.",
            "duration": 3.25,
            "segments": [
                {"text": "First.", "no_speech_prob": 0.02, "end": 1.4},
                {"text": " Second.", "no_speech_prob": 0.15, "end": 3.25}
            ]
        }),
    )
    .unwrap();
    assert_eq!(verbose.seconds, 3.25);
    assert_eq!(verbose.segments.len(), 2);
    assert_eq!(verbose.segments[0].text, "First.");
    assert!((verbose.segments[1].no_speech_prob - 0.15).abs() < 1e-9);

    let err = parse_response("OpenAI", &json!({"error": "missing"})).unwrap_err();
    assert_eq!(err, Deaf::Failed("OpenAI response had no text".to_string()));
}

#[test]
fn cloud_preset_sends_bearer_token_multipart_body_and_tracks_observation() {
    let (address, received) = stand_in(
        "/v1/audio/transcriptions",
        "200 OK",
        r#"{"text":"Ship the top-25 STT engine.","duration":1.75}"#,
    );
    let listener = OpenAiCompatibleListener::groq()
        .with_key(static_key("secret-groq-key"))
        .at(address);
    let clip = Clip {
        audio: b"fake-mp4-bytes",
        content_type: "audio/mp4",
    };
    let mut observed = Observation::default();
    let heard = listener
        .hear_observed(clip, asked("Clarp, Groq", Some("en")), &mut observed)
        .unwrap();

    assert_eq!(heard, Heard::text("Ship the top-25 STT engine.", 1.75));
    assert_eq!(observed.handed.as_deref(), Some("en"));
    assert!(observed.sent());

    let request = received.recv().unwrap();
    let lower = request.to_lowercase();
    assert!(request.starts_with("POST /v1/audio/transcriptions "));
    assert!(lower.contains("authorization: bearer secret-groq-key"));
    assert!(lower.contains("content-type: multipart/form-data; boundary=----clarp"));
    assert!(request.contains("name=\"model\"\r\n\r\nwhisper-large-v3-turbo\r\n"));
    assert!(request.contains("name=\"response_format\"\r\n\r\njson\r\n"));
    assert!(request.contains("name=\"language\"\r\n\r\nen\r\n"));
    assert!(request.contains("name=\"prompt\"\r\n\r\nClarp, Groq\r\n"));
    assert!(request.contains(
        "filename=\"audio.m4a\"\r\nContent-Type: audio/mp4\r\n\r\nfake-mp4-bytes\r\n"
    ));
}

#[test]
fn local_preset_works_without_authorization_header() {
    let (address, received) = stand_in(
        "/v1/audio/transcriptions",
        "200 OK",
        r#"{"text":"Local whisper transcript"}"#,
    );
    let base = address.trim_end_matches("/v1/audio/transcriptions");
    let listener = OpenAiCompatibleListener::local_openai_compat(base, "ggml-small.en");
    let clip = Clip {
        audio: b"RIFF-wav-bytes",
        content_type: "audio/wav",
    };
    let heard = listener.hear(clip, asked("", None)).unwrap();
    assert_eq!(heard, Heard::text("Local whisper transcript", 0.0));

    let request = received.recv().unwrap();
    let lower = request.to_lowercase();
    assert!(!lower.contains("authorization:"));
    assert!(request.contains("name=\"model\"\r\n\r\nggml-small.en\r\n"));
    assert!(request.contains("filename=\"audio.wav\"\r\nContent-Type: audio/wav\r\n\r\n"));
}

#[test]
fn missing_api_key_refuses_before_sending_and_errors_never_leak_secret() {
    let missing = OpenAiCompatibleListener::openai().with_key(Box::new(|| None));
    let clip = Clip {
        audio: b"clip",
        content_type: "audio/webm",
    };
    let mut observed = Observation::default();
    let err = missing
        .hear_observed(clip, asked("", None), &mut observed)
        .unwrap_err();
    assert_eq!(
        err,
        Deaf::Failed("OpenAI API key is not configured".to_string())
    );
    assert!(!observed.sent());

    let (address, _received) = stand_in(
        "/v1/audio/transcriptions",
        "401 Unauthorized",
        r#"{"error":{"message":"invalid api key"}}"#,
    );
    let authed = OpenAiCompatibleListener::mistral_voxtral()
        .with_key(static_key("super-secret-mistral-token"))
        .at(address);
    let err = authed.hear(clip, asked("", None)).unwrap_err();
    assert_eq!(
        err,
        Deaf::Failed(
            r#"Mistral Voxtral HTTP 401: {"error":{"message":"invalid api key"}}"#.to_string()
        )
    );

    // Connection refused must mark observed.sent() == false and never echo the API key.
    let closed = TcpListener::bind("127.0.0.1:0").unwrap();
    let dead_url = format!(
        "http://{}/v1/audio/transcriptions",
        closed.local_addr().unwrap()
    );
    drop(closed);
    let dead = OpenAiCompatibleListener::fireworks()
        .with_key(static_key("super-secret-fireworks-token"))
        .at(dead_url);
    let mut observed_dead = Observation::default();
    let Err(Deaf::Failed(why)) = dead.hear_observed(clip, asked("", None), &mut observed_dead)
    else {
        panic!("closed loopback port must fail");
    };
    assert!(!observed_dead.sent());
    assert!(why.starts_with("Fireworks request failed: "), "{why}");
    assert!(!why.contains("super-secret-fireworks-token"));
}
