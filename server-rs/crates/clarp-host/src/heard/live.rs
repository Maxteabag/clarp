//! Live streaming speech-to-text over WebSocket (`GET /transcribe/live`) backed by
//! Gemini Transcribe Live 1 (`models/gemini-transcribe-live-1`).
//!
//! Enforces Host bearer/query auth (via the edge middleware) and per-agent `hears_locally_only`
//! privacy before contacting Google. Streams client binary PCM16 frames upstream as
//! `realtimeInput.audio`, accumulates all `serverContent.inputTranscription` segments across
//! mid-clip pauses, flushes via `audioStreamEnd` on client `end`, and emits `final`.

use std::future::pending;
use std::time::Duration;

use axum::extract::State;
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use clarp_heard::GEMINI_TRANSCRIBE_LIVE;
use clarp_speech::gemini_transcribe::{encode_base64, language_codes};
use futures_util::{SinkExt, StreamExt};
use serde_json::{Map, Value, json};
use tokio::time::Instant;
use tokio_tungstenite::tungstenite::Message as WsMessage;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;

use crate::edge::{ApiError, App};
use crate::heard::{Ears, hears_locally_only};
use crate::line::{ENDED_WELL, Heard, Line, Socket, Told};

/// Default Gemini Live BidiGenerateContent WebSocket endpoint.
pub const DEFAULT_UPSTREAM_URL: &str = "wss://generativelanguage.googleapis.com/ws/google.ai.generativelanguage.v1beta.GenerativeService.BidiGenerateContent";

const MODEL_RESOURCE: &str = "models/gemini-transcribe-live-1";
const START_TIMEOUT: Duration = Duration::from_secs(15);
const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(15);
const POST_EOF_WAIT: Duration = Duration::from_millis(4_500);
const UPSTREAM_CLOSE_TIMEOUT: Duration = Duration::from_secs(1);

type UpstreamSocket =
    tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>>;

type KeyLookup = Box<dyn Fn() -> Option<String> + Send + Sync>;
type LocalOnlyCheck = Box<dyn Fn(&str) -> bool + Send + Sync>;
type VocabularyLookup = Box<dyn Fn(&str) -> Vec<String> + Send + Sync>;

/// Dependency hooks for `/transcribe/live`, injectable for deterministic mock-upstream tests.
pub(crate) struct LiveHooks {
    pub upstream_url: String,
    pub api_key: KeyLookup,
    pub is_local_only: LocalOnlyCheck,
    pub vocabulary: VocabularyLookup,
    pub start_timeout: Duration,
    pub handshake_timeout: Duration,
    pub post_eof_wait: Duration,
}

impl LiveHooks {
    fn from_app(app: App) -> Self {
        let upstream_url = if app.config.gemini_live_endpoint.is_empty() {
            DEFAULT_UPSTREAM_URL.to_string()
        } else {
            app.config.gemini_live_endpoint.clone()
        };
        let app_key = app.clone();
        let app_privacy = app.clone();
        let app_vocab = app;
        Self {
            upstream_url,
            api_key: Box::new(move || app_key.ears.key("gemini")),
            is_local_only: Box::new(move |session| {
                let dir = app_privacy.fleet.directory();
                let target = if session.is_empty() {
                    dir.focus.as_deref().unwrap_or("")
                } else {
                    session
                };
                !target.is_empty() && hears_locally_only(&dir, target)
            }),
            vocabulary: Box::new(move |_session| {
                let dir = app_vocab.fleet.directory();
                Ears::gemini_custom_vocabulary(&dir, "")
            }),
            start_timeout: START_TIMEOUT,
            handshake_timeout: HANDSHAKE_TIMEOUT,
            post_eof_wait: POST_EOF_WAIT,
        }
    }
}

struct StartFrame {
    sample_rate: u32,
    session: String,
    language: String,
    transcription_id: String,
}

/// `GET /transcribe/live`: WebSocket endpoint for Gemini Transcribe Live 1 streaming STT.
pub(super) async fn transcribe_live(State(app): State<App>, socket: Socket) -> Response {
    if !socket.asked() {
        return ApiError::new(
            StatusCode::UPGRADE_REQUIRED,
            "upgrade required (websocket)",
        )
        .into_response();
    }
    let hooks = LiveHooks::from_app(app);
    socket.open(move |line| serve_live(line, hooks))
}

async fn send_json(line: &Line, value: &Value) -> bool {
    line.tell(Told::Text(value.to_string())).await
}

async fn send_error_and_close(line: &Line, code: &str, message: &str) {
    let _ = send_json(
        line,
        &json!({
            "type": "error",
            "code": code,
            "message": message,
        }),
    )
    .await;
    let _ = line.tell(Told::Close(ENDED_WELL, String::new())).await;
}

fn parse_start_frame(raw: &str) -> Result<Option<StartFrame>, (&'static str, &'static str)> {
    let msg: Value = serde_json::from_str(raw)
        .map_err(|_| ("invalid_start", "Invalid JSON in start frame"))?;
    match msg.get("type").and_then(Value::as_str) {
        Some("cancel") => Ok(None),
        Some("start") => {
            let sample_rate = msg
                .get("sample_rate")
                .and_then(Value::as_u64)
                .and_then(|r| u32::try_from(r).ok())
                .filter(|&r| r > 0)
                .unwrap_or(16_000);
            let session = msg
                .get("session")
                .and_then(Value::as_str)
                .unwrap_or("")
                .trim()
                .to_string();
            let language = msg
                .get("language")
                .and_then(Value::as_str)
                .unwrap_or("")
                .trim()
                .to_string();
            let transcription_id = msg
                .get("transcription_id")
                .and_then(Value::as_str)
                .unwrap_or("")
                .trim()
                .to_string();
            Ok(Some(StartFrame {
                sample_rate,
                session,
                language,
                transcription_id,
            }))
        }
        _ => Err(("invalid_start", "First message must be a start frame")),
    }
}

/// Builds the Gemini Live setup frame.
/// CRITICAL: `customVocabulary` and `languageCodes` MUST live inside
/// `setup.inputAudioTranscription`, never under `generationConfig`.
pub(crate) fn build_setup_frame(vocab: &[String], language: &str) -> Value {
    let mut input_transcription = Map::new();
    if !vocab.is_empty() {
        input_transcription.insert("customVocabulary".to_string(), json!(vocab));
    }
    if let Some(codes) = language_codes(Some(language)) {
        input_transcription.insert("languageCodes".to_string(), json!(codes));
    }
    json!({
        "setup": {
            "model": MODEL_RESOURCE,
            "generationConfig": { "responseModalities": ["TEXT"] },
            "inputAudioTranscription": Value::Object(input_transcription),
        }
    })
}

async fn dial_upstream(
    url: &str,
    api_key: &str,
    timeout: Duration,
) -> Result<UpstreamSocket, String> {
    let mut request = url
        .into_client_request()
        .map_err(|_| "invalid upstream endpoint".to_string())?;
    let header_value = api_key
        .parse()
        .map_err(|_| "invalid Gemini API key header".to_string())?;
    request.headers_mut().insert("x-goog-api-key", header_value);
    let trust = crate::connector::trust_of_the_web();
    let dial = tokio_tungstenite::connect_async_tls_with_config(request, None, true, trust);
    match tokio::time::timeout(timeout, dial).await {
        Ok(Ok((socket, _))) => Ok(socket),
        Ok(Err(err)) => Err(safe_ws_error(&err)),
        Err(_) => Err("upstream connection timed out".to_string()),
    }
}

fn safe_ws_error(err: &tokio_tungstenite::tungstenite::Error) -> String {
    use tokio_tungstenite::tungstenite::Error;
    match err {
        Error::Http(resp) => format!("upstream returned HTTP {}", resp.status().as_u16()),
        Error::Io(io_err) => format!("upstream I/O error: {}", io_err.kind()),
        _ => "could not open upstream WebSocket".to_string(),
    }
}

fn decode_upstream_json(msg: WsMessage) -> Option<Result<Value, ()>> {
    match msg {
        WsMessage::Text(text) => Some(serde_json::from_str::<Value>(text.as_str()).map_err(|_| ())),
        WsMessage::Binary(bytes) => Some(serde_json::from_slice::<Value>(&bytes).map_err(|_| ())),
        WsMessage::Ping(_) | WsMessage::Pong(_) => None,
        WsMessage::Close(_) | WsMessage::Frame(_) => Some(Err(())),
    }
}

async fn wait_deadline(deadline: Option<Instant>) {
    match deadline {
        Some(at) => tokio::time::sleep_until(at).await,
        None => pending().await,
    }
}

fn append_segment(accumulated: &mut String, segment: &str) {
    if !accumulated.is_empty() {
        accumulated.push(' ');
    }
    accumulated.push_str(segment);
}

fn format_interim(accumulated: &str, delta: &str) -> String {
    if accumulated.is_empty() {
        delta.to_string()
    } else {
        format!("{accumulated} {delta}")
    }
}

pub(crate) async fn serve_live(mut line: Line, hooks: LiveHooks) {
    let start_msg = match tokio::time::timeout(hooks.start_timeout, line.heard()).await {
        Ok(Some(Heard::Text(raw))) => raw,
        Ok(Some(Heard::Bytes(_))) => {
            send_error_and_close(&line, "invalid_start", "First frame must be JSON start").await;
            return;
        }
        Ok(None) => return,
        Err(_) => {
            send_error_and_close(&line, "start_timeout", "Timed out waiting for start frame").await;
            return;
        }
    };
    let start = match parse_start_frame(&start_msg) {
        Ok(Some(start)) => start,
        Ok(None) => {
            let _ = line.tell(Told::Close(ENDED_WELL, String::new())).await;
            return;
        }
        Err((code, message)) => {
            send_error_and_close(&line, code, message).await;
            return;
        }
    };

    if (hooks.is_local_only)(&start.session) {
        send_error_and_close(
            &line,
            "cloud_speech_disabled",
            "Cloud speech is disabled for this agent",
        )
        .await;
        return;
    }

    let Some(api_key) = (hooks.api_key)().filter(|k| !k.trim().is_empty()) else {
        send_error_and_close(
            &line,
            "missing_api_key",
            "Gemini API key is not configured",
        )
        .await;
        return;
    };

    let upstream = match dial_upstream(&hooks.upstream_url, &api_key, hooks.handshake_timeout).await
    {
        Ok(socket) => socket,
        Err(why) => {
            send_error_and_close(&line, "upstream_connect_failed", &why).await;
            return;
        }
    };
    let (mut up, mut down) = upstream.split();

    let vocab = (hooks.vocabulary)(&start.session);
    let setup = build_setup_frame(&vocab, &start.language);
    if up
        .send(WsMessage::Text(setup.to_string().into()))
        .await
        .is_err()
    {
        send_error_and_close(
            &line,
            "upstream_setup_failed",
            "Failed to send Gemini Live setup frame",
        )
        .await;
        return;
    }

    if !await_setup_complete(&mut line, &mut down, hooks.handshake_timeout).await {
        let _ = tokio::time::timeout(UPSTREAM_CLOSE_TIMEOUT, up.close()).await;
        return;
    }

    let trace_id = crate::ids::hex(8);
    if !send_json(
        &line,
        &json!({
            "type": "ready",
            "engine": GEMINI_TRANSCRIBE_LIVE,
            "trace_id": trace_id,
        }),
    )
    .await
    {
        let _ = tokio::time::timeout(UPSTREAM_CLOSE_TIMEOUT, up.close()).await;
        return;
    }

    let mime_type = format!("audio/pcm;rate={}", start.sample_rate);
    let mut accumulated_finals = String::new();
    let mut detected_language = String::new();
    let mut eof_sent = false;
    let mut eof_deadline: Option<Instant> = None;
    let mut cancelled = false;
    let mut upstream_failed: Option<(&'static str, String)> = None;

    loop {
        tokio::select! {
            from_gemini = down.next() => {
                match from_gemini {
                    Some(Ok(msg)) => {
                        let Some(parsed) = decode_upstream_json(msg) else { continue };
                        let Ok(value) = parsed else {
                            if eof_sent {
                                break;
                            }
                            upstream_failed = Some((
                                "upstream_closed",
                                "Gemini Live stream closed unexpectedly".to_string(),
                            ));
                            break;
                        };
                        if value.get("error").is_some() {
                            upstream_failed = Some((
                                "upstream_error",
                                "Gemini Live returned an upstream error".to_string(),
                            ));
                            break;
                        }
                        if let Some(sc) = value.get("serverContent") {
                            if let Some(it) = sc.get("inputTranscription") {
                                let lang = it
                                    .get("languageCode")
                                    .or_else(|| it.get("language"))
                                    .and_then(Value::as_str)
                                    .unwrap_or("")
                                    .trim();
                                if !lang.is_empty() {
                                    detected_language = lang.to_string();
                                }
                                let seg = it
                                    .get("text")
                                    .and_then(Value::as_str)
                                    .unwrap_or("")
                                    .trim();
                                if !seg.is_empty() {
                                    append_segment(&mut accumulated_finals, seg);
                                    let sent = send_json(
                                        &line,
                                        &json!({
                                            "type": "segment",
                                            "text": seg,
                                            "full_text": accumulated_finals,
                                            "language": detected_language,
                                        }),
                                    )
                                    .await;
                                    if !sent {
                                        cancelled = true;
                                        break;
                                    }
                                }
                            }
                            if let Some(interim) = sc.get("interimInputTranscription") {
                                let delta = interim
                                    .get("text")
                                    .and_then(Value::as_str)
                                    .unwrap_or("")
                                    .trim();
                                if !delta.is_empty() {
                                    let combined = format_interim(&accumulated_finals, delta);
                                    let sent = send_json(
                                        &line,
                                        &json!({
                                            "type": "interim",
                                            "text": combined,
                                            "delta": delta,
                                        }),
                                    )
                                    .await;
                                    if !sent {
                                        cancelled = true;
                                        break;
                                    }
                                }
                            }
                            let gen_done = sc
                                .get("generationComplete")
                                .and_then(Value::as_bool)
                                .unwrap_or(false);
                            let turn_done = sc
                                .get("turnComplete")
                                .and_then(Value::as_bool)
                                .unwrap_or(false);
                            if eof_sent && (gen_done || turn_done) {
                                break;
                            }
                        }
                    }
                    Some(Err(_)) | None => {
                        if !eof_sent {
                            upstream_failed = Some((
                                "upstream_closed",
                                "Gemini Live stream disconnected unexpectedly".to_string(),
                            ));
                        }
                        break;
                    }
                }
            }
            heard = line.heard() => {
                match heard {
                    Some(Heard::Bytes(pcm)) => {
                        if eof_sent || pcm.is_empty() {
                            continue;
                        }
                        let frame = json!({
                            "realtimeInput": {
                                "audio": {
                                    "mimeType": mime_type,
                                    "data": encode_base64(&pcm),
                                }
                            }
                        });
                        if up.send(WsMessage::Text(frame.to_string().into())).await.is_err() {
                            upstream_failed = Some((
                                "upstream_closed",
                                "Failed to forward audio to Gemini Live".to_string(),
                            ));
                            break;
                        }
                    }
                    Some(Heard::Text(raw)) => {
                        let msg = serde_json::from_str::<Value>(&raw).unwrap_or(Value::Null);
                        match msg.get("type").and_then(Value::as_str) {
                            Some("end") if !eof_sent => {
                                eof_sent = true;
                                eof_deadline = Some(Instant::now() + hooks.post_eof_wait);
                                let end_frame = json!({
                                    "realtimeInput": { "audioStreamEnd": true }
                                });
                                if up
                                    .send(WsMessage::Text(end_frame.to_string().into()))
                                    .await
                                    .is_err()
                                {
                                    break;
                                }
                            }
                            Some("cancel") => {
                                cancelled = true;
                                break;
                            }
                            _ => {}
                        }
                    }
                    None => {
                        cancelled = true;
                        break;
                    }
                }
            }
            () = wait_deadline(eof_deadline) => {
                break;
            }
        }
    }

    let _ = tokio::time::timeout(UPSTREAM_CLOSE_TIMEOUT, up.close()).await;
    if cancelled {
        let _ = line.tell(Told::Close(ENDED_WELL, String::new())).await;
        return;
    }
    if let Some((code, message)) = upstream_failed {
        send_error_and_close(&line, code, &message).await;
        return;
    }
    let _ = send_json(
        &line,
        &json!({
            "type": "final",
            "text": accumulated_finals,
            "language": detected_language,
            "engine": GEMINI_TRANSCRIBE_LIVE,
            "trace_id": trace_id,
            "transcription_id": start.transcription_id,
        }),
    )
    .await;
    let _ = line.tell(Told::Close(ENDED_WELL, String::new())).await;
}

async fn await_setup_complete<S>(line: &mut Line, down: &mut S, timeout: Duration) -> bool
where
    S: futures_util::Stream<
            Item = Result<WsMessage, tokio_tungstenite::tungstenite::Error>,
        > + Unpin,
{
    let deadline = Instant::now() + timeout;
    loop {
        tokio::select! {
            () = tokio::time::sleep_until(deadline) => {
                send_error_and_close(line, "upstream_setup_timeout", "Gemini Live setup timed out").await;
                return false;
            }
            heard = line.heard() => {
                match heard {
                    Some(Heard::Text(raw)) => {
                        let msg = serde_json::from_str::<Value>(&raw).unwrap_or(Value::Null);
                        if msg.get("type").and_then(Value::as_str) == Some("cancel") {
                            let _ = line.tell(Told::Close(ENDED_WELL, String::new())).await;
                            return false;
                        }
                    }
                    Some(Heard::Bytes(_)) => {}
                    None => return false,
                }
            }
            from_gemini = down.next() => {
                match from_gemini {
                    Some(Ok(msg)) => {
                        let Some(parsed) = decode_upstream_json(msg) else { continue };
                        match parsed {
                            Ok(val) if val.get("setupComplete").is_some() => return true,
                            Ok(val) if val.get("error").is_some() => {
                                send_error_and_close(
                                    line,
                                    "upstream_setup_failed",
                                    "Gemini Live rejected setup",
                                )
                                .await;
                                return false;
                            }
                            Ok(_) => continue,
                            Err(()) => {
                                send_error_and_close(
                                    line,
                                    "upstream_setup_failed",
                                    "Gemini Live closed during setup",
                                )
                                .await;
                                return false;
                            }
                        }
                    }
                    Some(Err(_)) | None => {
                        send_error_and_close(
                            line,
                            "upstream_setup_failed",
                            "Gemini Live disconnected during setup",
                        )
                        .await;
                        return false;
                    }
                }
            }
        }
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
#[path = "live_tests.rs"]
mod tests;
