use std::io::{Read, Write};
use std::net::TcpListener;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde_json::{Value, json};

use super::*;
use crate::listen::{Asked, Clip, Deaf, Listener, Observation};

fn stand_in(answers: Vec<(&'static str, String)>) -> (String, Arc<Mutex<Vec<String>>>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let address = format!(
        "http://{}/v1beta/models/gemini-transcribe-1:generateContent",
        listener.local_addr().unwrap()
    );
    let captured: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
    let keep = captured.clone();
    std::thread::spawn(move || {
        for (status, body) in answers {
            let Ok((mut stream, _)) = listener.accept() else {
                break;
            };
            let (mut seen, mut buf) = (Vec::new(), [0u8; 4096]);
            let (head_end, length) = loop {
                let read = stream.read(&mut buf).unwrap_or(0);
                seen.extend_from_slice(&buf[..read]);
                let text = String::from_utf8_lossy(&seen).to_string();
                if let Some(at) = text.find("\r\n\r\n") {
                    let length = text.lines().find_map(|line| {
                        let (name, value) = line.split_once(':')?;
                        name.eq_ignore_ascii_case("content-length")
                            .then(|| value.trim().parse::<usize>().ok())?
                    });
                    break (at + 4, length.unwrap_or(0));
                }
                if read == 0 {
                    break (seen.len(), 0);
                }
            };
            while seen.len() < head_end + length {
                let read = stream.read(&mut buf).unwrap_or(0);
                if read == 0 {
                    break;
                }
                seen.extend_from_slice(&buf[..read]);
            }
            keep.lock()
                .unwrap()
                .push(String::from_utf8_lossy(&seen).to_string());
            let reply = format!(
                "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\
                 Connection: close\r\n\r\n{body}",
                body.len()
            );
            let _ = stream.write_all(reply.as_bytes());
        }
    });
    (address, captured)
}

fn sample_wav() -> Vec<u8> {
    // 100ms of 16 kHz mono s16le silence/PCM so fast-path decoder extracts it with zero spawn.
    wav_16k_mono(&vec![0u8; 3_200])
}

fn req_json(raw: &str) -> Value {
    let body = raw.split("\r\n\r\n").nth(1).unwrap();
    serde_json::from_str(body).unwrap()
}

#[test]
fn verbatim_sends_wav_header_key_vocab_and_omits_language_codes_for_auto() {
    let reply = json!({
        "candidates": [{
            "content": {
                "parts": [{ "text": "  Hei verden!  " }]
            }
        }]
    })
    .to_string();
    let (url, seen) = stand_in(vec![("200 OK", reply)]);
    let engine = GeminiTranscribe::verbatim(Box::new(|| Some("test-gemini-secret".into()))).at(url);
    let wav = sample_wav();
    let mut obs = Observation::default();
    let heard = engine
        .hear_observed(
            Clip {
                audio: &wav,
                content_type: "audio/wav",
            },
            Asked {
                listen_for: "Maximus, Clarp\nmaximus, Pod",
                language: Some("auto"),
                wait: Duration::from_secs(5),
            },
            &mut obs,
        )
        .unwrap();

    assert!(obs.sent());
    assert_eq!(heard.segments.len(), 1);
    assert_eq!(heard.segments[0].text, "Hei verden!");
    assert!((heard.seconds - 0.1).abs() < 0.001);

    let req = seen.lock().unwrap()[0].clone();
    assert!(req.to_lowercase().contains("x-goog-api-key: test-gemini-secret"));
    let body = req_json(&req);
    assert_eq!(
        body["contents"][0]["parts"][0]["inlineData"]["mimeType"],
        "audio/wav"
    );
    let cfg = &body["generationConfig"]["audioTranscriptionConfig"];
    assert_eq!(cfg["mode"], "VERBATIM");
    assert_eq!(cfg["customVocabulary"], json!(["Maximus", "Clarp", "Pod"]));
    assert!(cfg.get("languageCodes").is_none());
}

#[test]
fn smart_mode_maps_explicit_language_codes_and_sets_smart() {
    let reply = json!({
        "candidates": [{
            "content": {
                "parts": [{ "text": "Clean text." }]
            }
        }]
    })
    .to_string();
    let (url, seen) = stand_in(vec![("200 OK", reply)]);
    let engine = GeminiTranscribe::smart(Box::new(|| Some("test-key".into()))).at(url);
    let wav = sample_wav();
    let heard = engine
        .hear(
            Clip {
                audio: &wav,
                content_type: "audio/wav",
            },
            Asked {
                listen_for: "",
                language: Some("no,en"),
                wait: Duration::from_secs(5),
            },
        )
        .unwrap();

    assert_eq!(heard.segments[0].text, "Clean text.");
    let body = req_json(&seen.lock().unwrap()[0]);
    let cfg = &body["generationConfig"]["audioTranscriptionConfig"];
    assert_eq!(cfg["mode"], "SMART");
    assert_eq!(cfg["languageCodes"], json!(["nb-NO", "en-US"]));
    assert!(cfg.get("customVocabulary").is_none());
}

#[test]
fn silence_returns_empty_text_with_zero_error() {
    for reply in [
        json!({ "candidates": [{}] }).to_string(),
        json!({ "candidates": [{ "content": {} }] }).to_string(),
        json!({ "candidates": [{ "content": { "parts": [] } }] }).to_string(),
        json!({ "candidates": [] }).to_string(),
    ] {
        let (url, _) = stand_in(vec![("200 OK", reply)]);
        let engine = GeminiTranscribe::verbatim(Box::new(|| Some("k".into()))).at(url);
        let wav = sample_wav();
        let heard = engine
            .hear(
                Clip {
                    audio: &wav,
                    content_type: "audio/wav",
                },
                Asked {
                    listen_for: "",
                    language: None,
                    wait: Duration::from_secs(5),
                },
            )
            .unwrap();
        assert_eq!(heard.segments[0].text, "");
    }
}

#[test]
fn custom_vocabulary_deduplicates_and_caps_at_1000_terms() {
    let mut raw = String::from("Alpha, alpha, BETA\nBeta\r\n");
    for i in 0..1_250 {
        raw.push_str(&format!("term-{i},"));
    }
    let vocab = parse_custom_vocabulary(&raw);
    assert_eq!(vocab.len(), MAX_CUSTOM_VOCABULARY);
    assert_eq!(vocab[0], "Alpha");
    assert_eq!(vocab[1], "BETA");
    assert_eq!(vocab[2], "term-0");
    assert_eq!(vocab[999], "term-997");
}

#[test]
fn missing_api_key_fails_before_contacting_upstream() {
    let (url, seen) = stand_in(vec![("200 OK", "{}".into())]);
    let engine = GeminiTranscribe::verbatim(Box::new(|| None)).at(url);
    let wav = sample_wav();
    let mut obs = Observation::default();
    let err = engine
        .hear_observed(
            Clip {
                audio: &wav,
                content_type: "audio/wav",
            },
            Asked {
                listen_for: "",
                language: None,
                wait: Duration::from_secs(5),
            },
            &mut obs,
        )
        .unwrap_err();
    assert!(!obs.sent());
    assert!(seen.lock().unwrap().is_empty());
    assert_eq!(
        err,
        Deaf::Failed("gemini API key is not configured".to_string())
    );
}

#[test]
fn http_error_retries_transient_503_and_never_leaks_api_key() {
    let (url, seen) = stand_in(vec![
        ("503 Service Unavailable", "overloaded".into()),
        (
            "200 OK",
            json!({"candidates":[{"content":{"parts":[{"text":"recovered"}]}}]}).to_string(),
        ),
    ]);
    let engine = GeminiTranscribe::verbatim(Box::new(|| Some("SECRET-KEY-999".into()))).at(url);
    let wav = sample_wav();
    let heard = engine
        .hear(
            Clip {
                audio: &wav,
                content_type: "audio/wav",
            },
            Asked {
                listen_for: "",
                language: None,
                wait: Duration::from_secs(5),
            },
        )
        .unwrap();
    assert_eq!(heard.segments[0].text, "recovered");
    assert_eq!(seen.lock().unwrap().len(), 2);

    let (url_err, _) = stand_in(vec![("401 Unauthorized", "bad credentials".into())]);
    let engine = GeminiTranscribe::verbatim(Box::new(|| Some("SECRET-KEY-999".into()))).at(url_err);
    let err = engine
        .hear(
            Clip {
                audio: &wav,
                content_type: "audio/wav",
            },
            Asked {
                listen_for: "",
                language: None,
                wait: Duration::from_secs(5),
            },
        )
        .unwrap_err();
    match err {
        Deaf::Failed(msg) => {
            assert!(msg.contains("HTTP 401"), "{msg}");
            assert!(!msg.contains("SECRET-KEY-999"), "{msg}");
        }
        other => panic!("unexpected {other:?}"),
    }
}
