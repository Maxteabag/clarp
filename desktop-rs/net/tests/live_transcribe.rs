use std::sync::{Arc, Mutex};
use std::time::Duration;

use clarp_core::transcription::{
    ENGINE_GEMINI_LIVE, LiveServerFrame, LiveStart,
};
use clarp_net::live_transcribe::{LiveEvent, LiveTranscribeHandle, live_url};
use futures_util::{SinkExt, StreamExt};
use serde_json::{Value, json};
use tokio::net::TcpListener;
use tokio::sync::mpsc;
use tokio_tungstenite::tungstenite::handshake::server::{Request, Response};
use tokio_tungstenite::tungstenite::protocol::Message;
use url::Url;

#[test]
fn live_url_maps_http_and_https_and_preserves_prefix() {
    let local = Url::parse("http://127.0.0.1:7690").unwrap();
    assert_eq!(
        live_url(&local, "/transcribe/live").unwrap().as_str(),
        "ws://127.0.0.1:7690/transcribe/live"
    );

    let prefixed = Url::parse("https://relay.example/h/abc/?x=1#y").unwrap();
    assert_eq!(
        live_url(&prefixed, "/transcribe/live").unwrap().as_str(),
        "wss://relay.example/h/abc/transcribe/live"
    );
}

#[allow(clippy::result_large_err)]
#[tokio::test]
async fn live_transcribe_client_streams_pcm_and_receives_final() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let seen_auth = Arc::new(Mutex::new(String::new()));
    let seen_path = Arc::new(Mutex::new(String::new()));
    let seen_start = Arc::new(Mutex::new(Value::Null));
    let seen_audio_bytes = Arc::new(Mutex::new(0usize));

    let auth_out = seen_auth.clone();
    let path_out = seen_path.clone();
    let start_out = seen_start.clone();
    let audio_out = seen_audio_bytes.clone();

    let server = tokio::spawn(async move {
        let (stream, _) = listener.accept().await.unwrap();
        let mut ws = tokio_tungstenite::accept_hdr_async(
            stream,
            move |req: &Request, resp: Response| {
                *path_out.lock().unwrap() = req.uri().path().to_owned();
                if let Some(auth) = req.headers().get("authorization") {
                    *auth_out.lock().unwrap() = auth.to_str().unwrap_or_default().to_owned();
                }
                Ok(resp)
            },
        )
        .await
        .unwrap();

        let start_msg = ws.next().await.unwrap().unwrap();
        let Message::Text(start_text) = start_msg else {
            panic!("expected start text frame");
        };
        *start_out.lock().unwrap() = serde_json::from_str(start_text.as_str()).unwrap();

        ws.send(Message::Text(
            json!({
                "type": "ready",
                "engine": ENGINE_GEMINI_LIVE,
                "trace_id": "trace-live-1"
            })
            .to_string()
            .into(),
        ))
        .await
        .unwrap();

        while let Some(Ok(msg)) = ws.next().await {
            match msg {
                Message::Binary(bytes) => {
                    *audio_out.lock().unwrap() += bytes.len();
                    ws.send(Message::Text(
                        json!({"type": "interim", "text": "hello wor", "delta": "hello wor"})
                            .to_string()
                            .into(),
                    ))
                    .await
                    .unwrap();
                    ws.send(Message::Text(
                        json!({"type": "segment", "text": "hello world", "full_text": "hello world", "language": "en"})
                            .to_string()
                            .into(),
                    ))
                    .await
                    .unwrap();
                }
                Message::Text(text) => {
                    let parsed: Value = serde_json::from_str(text.as_str()).unwrap();
                    if parsed["type"] == "end" {
                        ws.send(Message::Text(
                            json!({
                                "type": "final",
                                "text": "hello world",
                                "language": "en",
                                "engine": ENGINE_GEMINI_LIVE,
                                "trace_id": "trace-live-1",
                                "transcription_id": "tx-live-1"
                            })
                            .to_string()
                            .into(),
                        ))
                        .await
                        .unwrap();
                        break;
                    }
                }
                _ => {}
            }
        }
    });

    let (ev_tx, mut ev_rx) = mpsc::unbounded_channel();
    let base = Url::parse(&format!("http://{addr}")).unwrap();
    let handle = LiveTranscribeHandle::start(
        &tokio::runtime::Handle::current(),
        base,
        "secret-token".into(),
        "/transcribe/live".into(),
        LiveStart::for_dictation("mike", "tx-live-1"),
        move |event| {
            let _ = ev_tx.send(event);
        },
    );

    let first = tokio::time::timeout(Duration::from_secs(3), ev_rx.recv())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        first,
        LiveEvent::Frame(LiveServerFrame::Ready {
            engine: ENGINE_GEMINI_LIVE.into(),
            trace_id: "trace-live-1".into(),
        })
    );

    handle.send_audio(vec![0u8; 3_200]);
    let second = tokio::time::timeout(Duration::from_secs(3), ev_rx.recv())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        second,
        LiveEvent::Frame(LiveServerFrame::Interim {
            text: "hello wor".into(),
            delta: "hello wor".into(),
        })
    );
    let third = tokio::time::timeout(Duration::from_secs(3), ev_rx.recv())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        third,
        LiveEvent::Frame(LiveServerFrame::Segment {
            text: "hello world".into(),
            full_text: "hello world".into(),
            language: "en".into(),
        })
    );

    handle.send_end();
    let fourth = tokio::time::timeout(Duration::from_secs(3), ev_rx.recv())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        fourth,
        LiveEvent::Frame(LiveServerFrame::Final {
            text: "hello world".into(),
            language: "en".into(),
            engine: ENGINE_GEMINI_LIVE.into(),
            trace_id: "trace-live-1".into(),
            transcription_id: "tx-live-1".into(),
        })
    );

    server.await.unwrap();
    assert_eq!(seen_path.lock().unwrap().as_str(), "/transcribe/live");
    assert_eq!(seen_auth.lock().unwrap().as_str(), "Bearer secret-token");
    assert_eq!(seen_start.lock().unwrap()["sample_rate"], 16_000);
    assert_eq!(seen_start.lock().unwrap()["session"], "mike");
    assert_eq!(*seen_audio_bytes.lock().unwrap(), 3_200);
}

#[tokio::test]
async fn live_transcribe_client_surfaces_cloud_speech_disabled_and_disconnect() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();

    let server = tokio::spawn(async move {
        let (stream, _) = listener.accept().await.unwrap();
        let mut ws = tokio_tungstenite::accept_async(stream).await.unwrap();
        let _ = ws.next().await;
        ws.send(Message::Text(
            json!({
                "type": "error",
                "code": "cloud_speech_disabled",
                "message": "Cloud speech is disabled for this agent"
            })
            .to_string()
            .into(),
        ))
        .await
        .unwrap();
        let _ = ws.close(None).await;
    });

    let (ev_tx, mut ev_rx) = mpsc::unbounded_channel();
    let base = Url::parse(&format!("http://{addr}")).unwrap();
    let _handle = LiveTranscribeHandle::start(
        &tokio::runtime::Handle::current(),
        base,
        "tok".into(),
        "/transcribe/live".into(),
        LiveStart::for_dictation("private-agent", "tx-priv"),
        move |event| {
            let _ = ev_tx.send(event);
        },
    );

    let ev = tokio::time::timeout(Duration::from_secs(3), ev_rx.recv())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        ev,
        LiveEvent::Frame(LiveServerFrame::Error {
            code: "cloud_speech_disabled".into(),
            message: "Cloud speech is disabled for this agent".into(),
        })
    );
    server.await.unwrap();
}
