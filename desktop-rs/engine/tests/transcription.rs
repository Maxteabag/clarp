use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use clarp_core::settings::Settings;
use clarp_core::transcription::{ENGINE_GEMINI_LIVE, ENGINE_GEMINI_SMART, ENGINE_GEMINI_VERBATIM};
use clarp_engine::{Config, Engine};
use serde_json::{Value, json};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

struct MockTranscriptionHost {
    base: String,
    posts: Arc<Mutex<Vec<(String, Value)>>>,
    state: Arc<Mutex<(String, bool)>>,
}

impl MockTranscriptionHost {
    fn start(rt: &tokio::runtime::Runtime) -> Self {
        let posts = Arc::new(Mutex::new(Vec::new()));
        let state = Arc::new(Mutex::new((ENGINE_GEMINI_VERBATIM.to_owned(), true)));
        let posts_srv = posts.clone();
        let state_srv = state.clone();

        let addr = rt.block_on(async {
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let addr = listener.local_addr().unwrap();
            tokio::spawn(async move {
                while let Ok((mut sock, _)) = listener.accept().await {
                    let posts = posts_srv.clone();
                    let state = state_srv.clone();
                    tokio::spawn(async move {
                        let mut buf = vec![0u8; 16_384];
                        let Ok(n) = sock.read(&mut buf).await else { return };
                        if n == 0 {
                            return;
                        }
                        let req = String::from_utf8_lossy(&buf[..n]);
                        let first = req.lines().next().unwrap_or_default();
                        let mut parts = first.split_whitespace();
                        let method = parts.next().unwrap_or_default();
                        let path = parts.next().unwrap_or_default().split('?').next().unwrap_or_default();
                        let body_text = req.split("\r\n\r\n").nth(1).unwrap_or_default();

                        let (status, json_body) = match (method, path) {
                            ("GET", "/server-info") => (
                                "200 OK",
                                json!({
                                    "server_id": "srv-gemini",
                                    "name": "Gemini Test Host",
                                    "clarp_version": "0.9.0",
                                    "capabilities": {
                                        "features": ["transcription", "transcription_gemini", "live_transcription"]
                                    },
                                    "contract": {
                                        "host": 242,
                                        "min_ios": 1,
                                        "features": {
                                            "transcription_gemini": 242,
                                            "live_transcription": 242
                                        }
                                    }
                                }),
                            ),
                            ("GET", "/transcription-capabilities") => {
                                let (engine, live_enabled) = state.lock().unwrap().clone();
                                (
                                    "200 OK",
                                    json!({
                                        "available": true,
                                        "default_model": "local:whisper-base",
                                        "engine": engine,
                                        "live_streaming_supported": true,
                                        "live_streaming_engine": ENGINE_GEMINI_LIVE,
                                        "live_streaming_enabled": live_enabled,
                                        "live_streaming_path": "/transcribe/live",
                                        "models": [
                                            { "id": ENGINE_GEMINI_VERBATIM, "name": "Gemini Transcribe 1", "provider": "google", "weight": "cloud", "available": true },
                                            { "id": ENGINE_GEMINI_SMART, "name": "Gemini Transcribe 1 (Smart)", "provider": "google", "weight": "cloud", "available": true }
                                        ]
                                    }),
                                )
                            }
                            ("POST", "/transcription-settings") => {
                                let parsed: Value = serde_json::from_str(body_text).unwrap_or(json!({}));
                                posts.lock().unwrap().push((path.to_owned(), parsed.clone()));
                                let mut guard = state.lock().unwrap();
                                if let Some(engine) = parsed.get("engine").and_then(Value::as_str) {
                                    guard.0 = engine.to_owned();
                                }
                                if let Some(live) = parsed.get("live_streaming").and_then(Value::as_bool) {
                                    guard.1 = live;
                                }
                                (
                                    "200 OK",
                                    json!({
                                        "engine": guard.0,
                                        "live_streaming_enabled": guard.1
                                    }),
                                )
                            }
                            ("GET", "/agents/snapshot") => ("200 OK", json!({ "agents": [] })),
                            ("GET", "/events") => {
                                let _ = sock.write_all(b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\n\r\n: keepalive\n\n").await;
                                tokio::time::sleep(Duration::from_secs(5)).await;
                                return;
                            }
                            _ => ("200 OK", json!({})),
                        };
                        let payload = json_body.to_string();
                        let reply = format!(
                            "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{payload}",
                            payload.len()
                        );
                        let _ = sock.write_all(reply.as_bytes()).await;
                    });
                }
            });
            addr
        });

        Self {
            base: format!("http://{addr}"),
            posts,
            state,
        }
    }
}

fn pump_until(engine: &mut Engine, timeout: Duration, mut pred: impl FnMut(&Engine) -> bool) {
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        let _ = engine.pump();
        if pred(engine) {
            return;
        }
        std::thread::sleep(Duration::from_millis(15));
    }
    let _ = engine.pump();
    assert!(pred(engine), "condition not satisfied within {timeout:?}");
}

#[test]
fn engine_parses_live_capabilities_and_updates_transcription_settings() {
    let rt = tokio::runtime::Runtime::new().unwrap();
    let host = MockTranscriptionHost::start(&rt);

    let mut engine = Engine::new(
        Config {
            base_url: host.base.clone(),
            token: "test-token".into(),
            settings: Settings::in_memory(),
            workspace_store: None,
            keyring: false,
            transcript_cache: None,
            form_events: None,
        },
        || {},
    )
    .expect("engine starts");
    engine.reconnect();

    pump_until(&mut engine, Duration::from_secs(3), |e| {
        e.transcription_features().live
            && e.transcription_features().gemini
            && e.live_transcription_active()
    });
    assert_eq!(engine.live_transcription_path(), "/transcribe/live");
    assert_eq!(
        engine.parsed_transcription_capabilities().engine,
        ENGINE_GEMINI_VERBATIM
    );

    engine.set_live_streaming_enabled(false);
    assert!(!engine.live_transcription_active(), "optimistic toggle disables live immediately");

    pump_until(&mut engine, Duration::from_secs(3), |_| {
        host.posts
            .lock()
            .unwrap()
            .iter()
            .any(|(p, b)| p == "/transcription-settings" && b["live_streaming"] == false)
    });
    assert!(!host.state.lock().unwrap().1);

    engine.set_transcription_engine(ENGINE_GEMINI_SMART);
    pump_until(&mut engine, Duration::from_secs(3), |e| {
        e.parsed_transcription_capabilities().engine == ENGINE_GEMINI_SMART
            && host
                .posts
                .lock()
                .unwrap()
                .iter()
                .any(|(p, b)| p == "/transcription-settings" && b["engine"] == ENGINE_GEMINI_SMART)
    });
    assert_eq!(host.state.lock().unwrap().0, ENGINE_GEMINI_SMART);
}
