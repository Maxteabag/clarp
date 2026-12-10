use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use futures_util::{SinkExt, StreamExt};
use serde_json::{Value, json};
use tokio::net::TcpListener;
use tokio::sync::Mutex;
use tokio_tungstenite::tungstenite::Message as WsMessage;

use super::*;
use crate::line::{Heard, Line, Told};

#[allow(clippy::result_large_err)]
async fn spawn_mock_gemini<F, Fut>(handler: F) -> (String, Arc<Mutex<Vec<String>>>)
where
    F: Fn(
            tokio_tungstenite::WebSocketStream<tokio::net::TcpStream>,
            Arc<Mutex<Vec<String>>>,
        ) -> Fut
        + Send
        + Sync
        + 'static,
    Fut: std::future::Future<Output = ()> + Send + 'static,
{
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let headers_seen = Arc::new(Mutex::new(Vec::new()));
    let headers_keep = headers_seen.clone();
    let handler = Arc::new(handler);
    tokio::spawn(async move {
        if let Ok((stream, _)) = listener.accept().await {
            let headers_ref = headers_keep.clone();
            let ws = tokio_tungstenite::accept_hdr_async(
                stream,
                move |req: &tokio_tungstenite::tungstenite::handshake::server::Request,
                      resp: tokio_tungstenite::tungstenite::handshake::server::Response| {
                    if let Some(key) = req.headers().get("x-goog-api-key")
                        && let Ok(text) = key.to_str()
                    {
                        headers_ref.try_lock().unwrap().push(text.to_string());
                    }
                    Ok(resp)
                },
            )
            .await
            .unwrap();
            handler(ws, headers_keep).await;
        }
    });
    (format!("ws://{addr}/bidi"), headers_seen)
}

async fn next_json(told: &mut tokio::sync::mpsc::Receiver<Told>) -> Value {
    match tokio::time::timeout(Duration::from_secs(5), told.recv())
        .await
        .unwrap()
        .unwrap()
    {
        Told::Text(text) => serde_json::from_str(&text).unwrap(),
        other => panic!("expected text frame, got {other:?}"),
    }
}

#[test]
fn setup_frame_places_custom_vocabulary_inside_input_audio_transcription() {
    let auto = build_setup_frame(&["Maximus".into(), "Pod".into()], "");
    assert_eq!(auto["setup"]["model"], "models/gemini-transcribe-live-1");
    assert_eq!(
        auto["setup"]["generationConfig"],
        json!({ "responseModalities": ["TEXT"] })
    );
    assert!(auto["setup"]["generationConfig"].get("customVocabulary").is_none());
    assert_eq!(
        auto["setup"]["inputAudioTranscription"]["customVocabulary"],
        json!(["Maximus", "Pod"])
    );
    assert!(
        auto["setup"]["inputAudioTranscription"]
            .get("languageCodes")
            .is_none()
    );

    let explicit = build_setup_frame(&[], "no,en");
    assert_eq!(
        explicit["setup"]["inputAudioTranscription"]["languageCodes"],
        json!(["nb-NO", "en-US"])
    );
    assert!(
        explicit["setup"]["inputAudioTranscription"]
            .get("customVocabulary")
            .is_none()
    );
}

#[tokio::test]
async fn live_stream_handles_interim_multi_turn_accumulation_and_audio_stream_end() {
    let seen_setup = Arc::new(Mutex::new(None::<Value>));
    let seen_audio = Arc::new(Mutex::new(Vec::<Value>::new()));
    let seen_eof = Arc::new(AtomicBool::new(false));
    let setup_capture = seen_setup.clone();
    let audio_capture = seen_audio.clone();
    let eof_capture = seen_eof.clone();

    let (upstream_url, headers_seen) = spawn_mock_gemini(move |mut ws, _| {
        let setup_capture = setup_capture.clone();
        let audio_capture = audio_capture.clone();
        let eof_capture = eof_capture.clone();
        async move {
            // 1. Expect setup frame and reply with setupComplete (as Binary JSON like Gemini does).
            let first = ws.next().await.unwrap().unwrap();
            let setup: Value = serde_json::from_str(first.to_text().unwrap()).unwrap();
            *setup_capture.lock().await = Some(setup);
            ws.send(WsMessage::Binary(br#"{"setupComplete":{}}"#.to_vec().into()))
                .await
                .unwrap();

            // 2. Receive first audio chunk, send interim + turn 1 segment + turnComplete (mid-clip pause).
            let chunk1 = ws.next().await.unwrap().unwrap();
            let chunk1_json: Value = serde_json::from_str(chunk1.to_text().unwrap()).unwrap();
            audio_capture.lock().await.push(chunk1_json);
            ws.send(WsMessage::Text(
                json!({
                    "serverContent": {
                        "interimInputTranscription": { "text": "Hello" }
                    }
                })
                .to_string()
                .into(),
            ))
            .await
            .unwrap();
            ws.send(WsMessage::Text(
                json!({
                    "serverContent": {
                        "inputTranscription": { "text": "Hello Maximus.", "languageCode": "en-US" },
                        "turnComplete": true
                    }
                })
                .to_string()
                .into(),
            ))
            .await
            .unwrap();

            // 3. Receive second audio chunk after mid-clip pause, emit interim then wait for audioStreamEnd.
            let chunk2 = ws.next().await.unwrap().unwrap();
            let chunk2_json: Value = serde_json::from_str(chunk2.to_text().unwrap()).unwrap();
            audio_capture.lock().await.push(chunk2_json);
            ws.send(WsMessage::Text(
                json!({
                    "serverContent": {
                        "interimInputTranscription": { "text": "status" }
                    }
                })
                .to_string()
                .into(),
            ))
            .await
            .unwrap();

            // 4. Expect audioStreamEnd, then emit turn 2 segment + generationComplete.
            let end_msg = ws.next().await.unwrap().unwrap();
            let end_json: Value = serde_json::from_str(end_msg.to_text().unwrap()).unwrap();
            if end_json["realtimeInput"]["audioStreamEnd"] == json!(true) {
                eof_capture.store(true, Ordering::SeqCst);
            }
            ws.send(WsMessage::Text(
                json!({
                    "serverContent": {
                        "inputTranscription": { "text": "Status check.", "languageCode": "nb-NO" },
                        "generationComplete": true
                    }
                })
                .to_string()
                .into(),
            ))
            .await
            .unwrap();
        }
    })
    .await;

    let hooks = LiveHooks {
        upstream_url,
        api_key: Box::new(|| Some("secret-live-key".into())),
        is_local_only: Box::new(|_| false),
        vocabulary: Box::new(|_| vec!["Maximus".into(), "Clarp".into()]),
        start_timeout: Duration::from_secs(5),
        handshake_timeout: Duration::from_secs(5),
        post_eof_wait: Duration::from_secs(2),
    };

    let (line, mut carrier) = Line::new();
    let task = tokio::spawn(serve_live(line, hooks));

    carrier
        .heard
        .said(Heard::Text(
            json!({
                "type": "start",
                "sample_rate": 16000,
                "channels": 1,
                "session": "maximus",
                "language": "",
                "transcription_id": "job-live-42",
                "hands_free": false
            })
            .to_string(),
        ))
        .unwrap();

    let ready = next_json(&mut carrier.told).await;
    assert_eq!(ready["type"], "ready");
    assert_eq!(ready["engine"], "google:gemini-transcribe-live-1");
    let trace_id = ready["trace_id"].as_str().unwrap().to_string();
    assert!(!trace_id.is_empty());

    // Send first binary PCM16 chunk.
    carrier
        .heard
        .said(Heard::Bytes(vec![1, 2, 3, 4]))
        .unwrap();

    let interim1 = next_json(&mut carrier.told).await;
    assert_eq!(interim1, json!({"type": "interim", "text": "Hello", "delta": "Hello"}));

    let seg1 = next_json(&mut carrier.told).await;
    assert_eq!(
        seg1,
        json!({
            "type": "segment",
            "text": "Hello Maximus.",
            "full_text": "Hello Maximus.",
            "language": "en-US"
        })
    );

    // Send second binary PCM16 chunk after mid-clip pause.
    carrier
        .heard
        .said(Heard::Bytes(vec![5, 6, 7, 8]))
        .unwrap();

    let interim2 = next_json(&mut carrier.told).await;
    assert_eq!(
        interim2,
        json!({
            "type": "interim",
            "text": "Hello Maximus. status",
            "delta": "status"
        })
    );

    // Send end control frame -> Host sends audioStreamEnd and emits final with accumulated turns.
    carrier
        .heard
        .said(Heard::Text(json!({"type": "end"}).to_string()))
        .unwrap();

    let seg2 = next_json(&mut carrier.told).await;
    assert_eq!(
        seg2,
        json!({
            "type": "segment",
            "text": "Status check.",
            "full_text": "Hello Maximus. Status check.",
            "language": "nb-NO"
        })
    );

    let final_msg = next_json(&mut carrier.told).await;
    assert_eq!(
        final_msg,
        json!({
            "type": "final",
            "text": "Hello Maximus. Status check.",
            "language": "nb-NO",
            "engine": "google:gemini-transcribe-live-1",
            "trace_id": trace_id,
            "transcription_id": "job-live-42"
        })
    );

    let close = carrier.told.recv().await.unwrap();
    assert!(matches!(close, Told::Close(ENDED_WELL, _)));
    task.await.unwrap();

    // Verify upstream saw exact API key header, setup structure, audio frames, and audioStreamEnd.
    assert_eq!(*headers_seen.lock().await, vec!["secret-live-key".to_string()]);
    let setup = seen_setup.lock().await.clone().unwrap();
    assert_eq!(
        setup["setup"]["inputAudioTranscription"]["customVocabulary"],
        json!(["Maximus", "Clarp"])
    );
    assert!(setup["setup"]["generationConfig"].get("customVocabulary").is_none());
    assert_eq!(seen_audio.lock().await.len(), 2);
    assert_eq!(
        seen_audio.lock().await[0]["realtimeInput"]["audio"]["mimeType"],
        "audio/pcm;rate=16000"
    );
    assert!(seen_eof.load(Ordering::SeqCst));
}

#[tokio::test]
async fn live_stream_refuses_hears_locally_only_without_contacting_upstream() {
    let contacted = Arc::new(AtomicBool::new(false));
    let contacted_clone = contacted.clone();
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        if listener.accept().await.is_ok() {
            contacted_clone.store(true, Ordering::SeqCst);
        }
    });

    let hooks = LiveHooks {
        upstream_url: format!("ws://{addr}/bidi"),
        api_key: Box::new(|| Some("secret-key".into())),
        is_local_only: Box::new(|session| session == "private-agent"),
        vocabulary: Box::new(|_| Vec::new()),
        start_timeout: Duration::from_secs(5),
        handshake_timeout: Duration::from_secs(5),
        post_eof_wait: Duration::from_secs(1),
    };

    let (line, mut carrier) = Line::new();
    let task = tokio::spawn(serve_live(line, hooks));

    carrier
        .heard
        .said(Heard::Text(
            json!({
                "type": "start",
                "sample_rate": 16000,
                "channels": 1,
                "session": "private-agent"
            })
            .to_string(),
        ))
        .unwrap();

    let err = next_json(&mut carrier.told).await;
    assert_eq!(err["type"], "error");
    assert_eq!(err["code"], "cloud_speech_disabled");
    let close = carrier.told.recv().await.unwrap();
    assert!(matches!(close, Told::Close(ENDED_WELL, _)));
    task.await.unwrap();
    assert!(!contacted.load(Ordering::SeqCst));
}

#[tokio::test]
async fn live_stream_silence_emits_empty_final_text_cleanly() {
    let (upstream_url, _) = spawn_mock_gemini(|mut ws, _| async move {
        let _ = ws.next().await;
        ws.send(WsMessage::Text(r#"{"setupComplete":{}}"#.into()))
            .await
            .unwrap();
        let _ = ws.next().await; // audioStreamEnd
        ws.send(WsMessage::Text(
            json!({"serverContent": {"turnComplete": true}})
                .to_string()
                .into(),
        ))
        .await
        .unwrap();
    })
    .await;

    let hooks = LiveHooks {
        upstream_url,
        api_key: Box::new(|| Some("secret-key".into())),
        is_local_only: Box::new(|_| false),
        vocabulary: Box::new(|_| Vec::new()),
        start_timeout: Duration::from_secs(5),
        handshake_timeout: Duration::from_secs(5),
        post_eof_wait: Duration::from_secs(1),
    };

    let (line, mut carrier) = Line::new();
    let task = tokio::spawn(serve_live(line, hooks));

    carrier
        .heard
        .said(Heard::Text(
            json!({"type": "start", "transcription_id": "silent-1"}).to_string(),
        ))
        .unwrap();
    let ready = next_json(&mut carrier.told).await;
    assert_eq!(ready["type"], "ready");

    carrier
        .heard
        .said(Heard::Text(json!({"type": "end"}).to_string()))
        .unwrap();
    let final_msg = next_json(&mut carrier.told).await;
    assert_eq!(final_msg["type"], "final");
    assert_eq!(final_msg["text"], "");
    assert_eq!(final_msg["transcription_id"], "silent-1");
    task.await.unwrap();
}
