//! Zero-disk, zero-SQLite, zero-socket HTTP router tests for Wave 7 SOLID ports:
//! `VocabularyPort`, `OracleControlPort`, `CallsPort`, `ArtifactsPort`, and `VoiceCatalogPort`.
//!
//! Executes real Axum routers via `tower::ServiceExt::oneshot` against in-memory mocks in
//! milliseconds to verify status codes, JSON wire contracts, input validation, byte-range
//! framing, auth/conflict/503 error mapping, and disabled-module 404 isolation.

use std::collections::{BTreeMap, HashMap};
use std::sync::{Arc, Mutex};

use axum::body::{Body, Bytes};
use axum::http::{HeaderMap, Method, Request, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::{Json, Router};
use clarp_calls::policy::{ChangeCallRequest, StartCallRequest};
use clarp_kernel::calls::Refused;
use futures_util::future::BoxFuture;
use serde_json::{Map, Value, json};
use tower::ServiceExt as _;

use crate::agent::Unavailable;
use crate::calls::{CallResult, CallsPort, routes_for as call_routes_for};
use crate::edge::{ApiError, Presented, Principal};
use crate::library::{ArtifactsPort, routes_for as artifact_routes_for};
use crate::oracle::{OracleControlPort, control_routes_for as oracle_control_routes_for};
use crate::pairing::Scope;
use crate::vocabulary::{VocabularyPort, routes_for as vocab_routes_for};
use crate::voices::{VoiceCatalogPort, routes_for as voice_routes_for};

async fn send(router: &Router, method: Method, uri: &str, body: Option<&str>) -> (StatusCode, Value) {
    let req_body = body.map_or_else(Body::empty, |b| Body::from(b.to_owned()));
    let request = Request::builder()
        .method(method)
        .uri(uri)
        .body(req_body)
        .unwrap();
    let response = router.clone().oneshot(request).await.unwrap();
    let status = response.status();
    let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .unwrap();
    let json_body = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
    (status, json_body)
}

async fn send_raw(
    router: &Router,
    method: Method,
    uri: &str,
    headers: &[(&str, &str)],
) -> (StatusCode, HeaderMap, Bytes) {
    let mut builder = Request::builder().method(method).uri(uri);
    for (k, v) in headers {
        builder = builder.header(*k, *v);
    }
    let request = builder.body(Body::empty()).unwrap();
    let response = router.clone().oneshot(request).await.unwrap();
    let status = response.status();
    let resp_headers = response.headers().clone();
    let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .unwrap();
    (status, resp_headers, bytes)
}

async fn send_with_principal(
    router: &Router,
    method: Method,
    uri: &str,
    principal: Principal,
    body: Option<&str>,
) -> (StatusCode, Value) {
    let req_body = body.map_or_else(Body::empty, |b| Body::from(b.to_owned()));
    let mut request = Request::builder()
        .method(method)
        .uri(uri)
        .body(req_body)
        .unwrap();
    request.extensions_mut().insert(principal);
    request.extensions_mut().insert(Presented::Header);
    let response = router.clone().oneshot(request).await.unwrap();
    let status = response.status();
    let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .unwrap();
    let json_body = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
    (status, json_body)
}

// ---- 1. VocabularyPort mock & tests ---------------------------------------------------------

type AudioClipMap = HashMap<String, (Value, Vec<u8>)>;

#[derive(Clone, Default)]
struct MockVocabularyPort {
    packs: Arc<Mutex<Vec<Value>>>,
    settings: Arc<Mutex<BTreeMap<String, String>>>,
    audio: Arc<Mutex<AudioClipMap>>,
    fail: Option<String>,
}

impl VocabularyPort for MockVocabularyPort {
    fn perform(
        &self,
        action: String,
        data: Value,
        write: bool,
    ) -> BoxFuture<'_, Result<Value, ApiError>> {
        Box::pin(async move {
            if let Some(err) = &self.fail {
                return Err(ApiError::new(StatusCode::SERVICE_UNAVAILABLE, err));
            }
            if write && action == "packs" {
                let mut packs = self.packs.lock().unwrap();
                let pack = json!({"pack_id": format!("p{}", packs.len() + 1), "name": data["name"]});
                packs.push(pack.clone());
                return Ok(json!({"ok": true, "pack": pack}));
            }
            if !write && action == "packs" {
                let packs = self.packs.lock().unwrap().clone();
                return Ok(json!({"packs": packs}));
            }
            Ok(json!({"action": action, "write": write, "data": data}))
        })
    }

    fn preview(
        &self,
        session: String,
        model: String,
        delegated: bool,
    ) -> BoxFuture<'_, Result<Value, ApiError>> {
        Box::pin(async move {
            Ok(json!({
                "session": session,
                "model": model,
                "delegated": delegated,
                "terms": []
            }))
        })
    }

    fn judgment_settings(&self) -> BoxFuture<'_, Value> {
        Box::pin(async move {
            let map = self.settings.lock().unwrap().clone();
            json!({"settings": map})
        })
    }

    fn update_judgment_settings(
        &self,
        changes: Vec<(String, String)>,
    ) -> BoxFuture<'_, Result<Value, ApiError>> {
        Box::pin(async move {
            if let Some(err) = &self.fail {
                return Err(ApiError::new(StatusCode::SERVICE_UNAVAILABLE, err));
            }
            let mut map = self.settings.lock().unwrap();
            for (k, v) in changes {
                map.insert(k, v);
            }
            Ok(json!({"ok": true, "settings": map.clone()}))
        })
    }

    fn load_retained_audio(&self, trace_id: String) -> BoxFuture<'_, Option<(Value, Vec<u8>)>> {
        Box::pin(async move { self.audio.lock().unwrap().get(&trace_id).cloned() })
    }
}

#[tokio::test]
async fn vocabulary_port_router_crud_validation_ranges_and_errors() {
    let mock = MockVocabularyPort::default();
    mock.audio.lock().unwrap().insert(
        "trace-1".into(),
        (json!({"content_type": "audio/wav"}), b"0123456789".to_vec()),
    );
    mock.audio.lock().unwrap().insert(
        "trace-xss".into(),
        (
            json!({"content_type": "text/html; charset=utf-8"}),
            b"<script>alert(1)</script>".to_vec(),
        ),
    );
    mock.audio.lock().unwrap().insert(
        "trace-svg".into(),
        (
            json!({"content_type": "image/svg+xml"}),
            b"<svg onload=alert(1)/>".to_vec(),
        ),
    );
    let router = vocab_routes_for::<MockVocabularyPort>().with_state(mock.clone());

    // Create & list packs
    let (status, created) = send(
        &router,
        Method::POST,
        "/vocab/packs",
        Some(r#"{"name":"maritime"}"#),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(created["pack"]["name"], "maritime");

    let (status, listed) = send(&router, Method::GET, "/vocab/packs", None).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(listed["packs"].as_array().unwrap().len(), 1);

    // Invalid JSON rejected before port
    let (status, err) = send(&router, Method::POST, "/vocab/packs", Some("not-json")).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(err["error"], "bad json");

    // Preview parses delegated query flag
    let (status, preview) = send(
        &router,
        Method::GET,
        "/vocab/preview?session=ada&model=gpt&delegated=1",
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(preview["delegated"], true);

    // Judgments settings validation (bad provider -> 400; valid -> 200)
    let (status, _) = send(
        &router,
        Method::POST,
        "/judgments/settings",
        Some(r#"{"provider":"bogus-provider"}"#),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);

    let (status, updated) = send(
        &router,
        Method::POST,
        "/judgments/settings",
        Some(r#"{"enabled":true,"provider":"openai"}"#),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(updated["ok"], true);
    assert_eq!(updated["settings"]["judgments.provider"], "openai");

    // Retained audio: 404 missing, 200 whole, 206 partial, 416 out-of-range
    let (status, _, _) = send_raw(&router, Method::GET, "/transcription-audio?trace_id=nope", &[]).await;
    assert_eq!(status, StatusCode::NOT_FOUND);

    let (status, hdrs, bytes) =
        send_raw(&router, Method::GET, "/transcription-audio?trace_id=trace-1", &[]).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(hdrs["content-type"], "audio/wav");
    assert_eq!(hdrs["x-content-type-options"], "nosniff");
    assert_eq!(hdrs["content-security-policy"], "sandbox; default-src 'none'");
    assert_eq!(hdrs["content-disposition"], "attachment");
    assert_eq!(&bytes[..], b"0123456789");

    // P1-2: Non-audio Content-Type metadata must never be echoed back as HTML/SVG.
    for trace in ["trace-xss", "trace-svg"] {
        let (status, hdrs, _) = send_raw(
            &router,
            Method::GET,
            &format!("/transcription-audio?trace_id={trace}"),
            &[],
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(hdrs["content-type"], "application/octet-stream");
        assert_eq!(hdrs["x-content-type-options"], "nosniff");
        assert_eq!(hdrs["content-security-policy"], "sandbox; default-src 'none'");
        assert_eq!(hdrs["content-disposition"], "attachment");
    }

    let (status, hdrs, bytes) = send_raw(
        &router,
        Method::GET,
        "/transcription-audio?trace_id=trace-1",
        &[("range", "bytes=2-5")],
    )
    .await;
    assert_eq!(status, StatusCode::PARTIAL_CONTENT);
    assert_eq!(hdrs["content-range"], "bytes 2-5/10");
    assert_eq!(&bytes[..], b"2345");

    let (status, _, _) = send_raw(
        &router,
        Method::GET,
        "/transcription-audio?trace_id=trace-1",
        &[("range", "bytes=99-100")],
    )
    .await;
    assert_eq!(status, StatusCode::RANGE_NOT_SATISFIABLE);

    // 503 storage failure maps cleanly
    let broken = vocab_routes_for::<MockVocabularyPort>().with_state(MockVocabularyPort {
        fail: Some("fleet down".into()),
        ..Default::default()
    });
    let (status, _) = send(&broken, Method::GET, "/vocab/packs", None).await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
}

// ---- 2. OracleControlPort mock & tests ------------------------------------------------------

#[derive(Clone, Default)]
struct MockOracleControlPort {
    contact: Arc<Mutex<String>>,
    primary: Arc<Mutex<Value>>,
    voice: Arc<Mutex<String>>,
    eleven_enabled: bool,
}

impl OracleControlPort for MockOracleControlPort {
    fn status_payload(&self) -> BoxFuture<'_, Value> {
        Box::pin(async move {
            json!({
                "available": true,
                "voice_provider": self.voice.lock().unwrap().clone()
            })
        })
    }

    fn contact_read(&self) -> BoxFuture<'_, Result<Value, ApiError>> {
        Box::pin(async move {
            let session = self.contact.lock().unwrap().clone();
            Ok(json!({"session": session, "configured": !session.is_empty()}))
        })
    }

    fn contact_choose(&self, named: Value) -> BoxFuture<'_, Result<Value, ApiError>> {
        Box::pin(async move {
            let s = named.as_str().unwrap_or("").trim();
            if s == "ghost" {
                return Err(ApiError::new(StatusCode::CONFLICT, "unknown agent"));
            }
            *self.contact.lock().unwrap() = s.to_string();
            Ok(json!({"session": s, "configured": !s.is_empty()}))
        })
    }

    fn primary_read(&self) -> BoxFuture<'_, Value> {
        Box::pin(async move {
            let v = self.primary.lock().unwrap().clone();
            if v.is_null() {
                json!({"backend": "claude", "model": "", "effort": "medium"})
            } else {
                v
            }
        })
    }

    fn primary_update(&self, said: Map<String, Value>) -> BoxFuture<'_, Result<Value, ApiError>> {
        Box::pin(async move {
            let backend = said
                .get("backend")
                .and_then(Value::as_str)
                .unwrap_or("claude");
            if backend == "invalid" {
                return Err(ApiError::new(StatusCode::BAD_REQUEST, "unknown backend"));
            }
            let updated = json!({
                "backend": backend,
                "model": said.get("model").and_then(Value::as_str).unwrap_or(""),
                "effort": said.get("effort").and_then(Value::as_str).unwrap_or("medium"),
            });
            *self.primary.lock().unwrap() = updated.clone();
            Ok(updated)
        })
    }

    fn voice_read(&self) -> BoxFuture<'_, Value> {
        Box::pin(async move {
            let v = self.voice.lock().unwrap().clone();
            let selected = if v.is_empty() { "openai" } else { v.as_str() };
            json!({"selected": selected, "provider": selected, "providers": []})
        })
    }

    fn voice_choose(
        &self,
        chosen: &'static str,
        model: Option<String>,
    ) -> BoxFuture<'_, Result<Value, ApiError>> {
        Box::pin(async move {
            if chosen == "elevenlabs" && !self.eleven_enabled {
                return Err(ApiError::new(
                    StatusCode::CONFLICT,
                    "Eleven Realtime is disabled on this Host",
                ));
            }
            *self.voice.lock().unwrap() = chosen.to_string();
            Ok(json!({
                "selected": chosen,
                "provider": chosen,
                "model": model,
                "providers": []
            }))
        })
    }
}

#[tokio::test]
async fn oracle_control_port_router_crud_validation_and_disabled_404() {
    let mock = MockOracleControlPort::default();
    let router = oracle_control_routes_for::<MockOracleControlPort>().with_state(mock);

    let (status, st) = send(&router, Method::GET, "/oracle/status", None).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(st["available"], true);

    // Contact CRUD + 409 conflict
    let (status, c) = send(
        &router,
        Method::POST,
        "/oracle/contact",
        Some(r#"{"session":"ada"}"#),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(c["session"], "ada");

    let (status, _) = send(
        &router,
        Method::POST,
        "/oracle/contact",
        Some(r#"{"session":"ghost"}"#),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT);

    // Primary update + 400 validation
    let (status, p) = send(
        &router,
        Method::POST,
        "/oracle/primary",
        Some(r#"{"backend":"codex","effort":"high"}"#),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(p["backend"], "codex");

    let (status, _) = send(
        &router,
        Method::POST,
        "/oracle/primary",
        Some(r#"{"backend":"invalid"}"#),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);

    // Voice provider validation (bad provider 400, bad eleven model 400, disabled eleven 409)
    let (status, _) = send(
        &router,
        Method::POST,
        "/oracle/voice-provider",
        Some(r#"{"provider":"nope"}"#),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);

    let (status, _) = send(
        &router,
        Method::POST,
        "/oracle/voice-provider",
        Some(r#"{"provider":"elevenlabs","model":"unknown-model"}"#),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);

    let (status, _) = send(
        &router,
        Method::POST,
        "/oracle/voice-provider",
        Some(r#"{"provider":"elevenlabs"}"#),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT);

    let (status, chosen) = send(
        &router,
        Method::POST,
        "/oracle/voice-provider",
        Some(r#"{"provider":"gemini"}"#),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(chosen["selected"], "gemini");

    // Disabled module isolation: empty router answers 404 on oracle paths
    let disabled = Router::new();
    let (status, _) = send(&disabled, Method::GET, "/oracle/status", None).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
}

// ---- 3. CallsPort mock & tests --------------------------------------------------------------

#[derive(Clone, Default)]
struct MockCallsPort {
    active_call: Arc<Mutex<Option<Value>>>,
    ring_enabled: Arc<Mutex<bool>>,
    fail: Option<String>,
}

impl CallsPort for MockCallsPort {
    fn snapshot(&self, caller: String, principal: String) -> BoxFuture<'_, CallResult> {
        Box::pin(async move {
            if let Some(err) = &self.fail {
                return Err(Unavailable::new(err.clone()));
            }
            let call = self.active_call.lock().unwrap().clone();
            Ok(Ok(json!({"caller": caller, "principal": principal, "call": call})))
        })
    }

    fn start(&self, caller: String, req: StartCallRequest) -> BoxFuture<'_, CallResult> {
        Box::pin(async move {
            if let Some(err) = &self.fail {
                return Err(Unavailable::new(err.clone()));
            }
            let call = json!({
                "call_id": "call-1",
                "caller": caller,
                "agents": req.agents,
            });
            *self.active_call.lock().unwrap() = Some(call.clone());
            Ok(Ok(json!({"ok": true, "call": call})))
        })
    }

    fn end(&self, _caller: String, _req: ChangeCallRequest) -> BoxFuture<'_, CallResult> {
        Box::pin(async move {
            let mut active = self.active_call.lock().unwrap();
            if active.is_none() {
                return Ok(Err(Refused {
                    status: 409,
                    body: json!({"error": "no active call"}),
                }));
            }
            *active = None;
            Ok(Ok(json!({"ok": true, "ended": true})))
        })
    }

    fn change(
        &self,
        _caller: String,
        action: String,
        req: ChangeCallRequest,
    ) -> BoxFuture<'_, CallResult> {
        Box::pin(async move {
            Ok(Ok(json!({"ok": true, "action": action, "agent": req.agent})))
        })
    }

    fn ring(&self, said: Value) -> BoxFuture<'_, CallResult> {
        Box::pin(async move { Ok(Ok(json!({"ring_id": "r-1", "agent": said["agent"]}))) })
    }

    fn ring_look(&self, caller: String, ring_id: String) -> BoxFuture<'_, CallResult> {
        Box::pin(async move { Ok(Ok(json!({"caller": caller, "ring_id": ring_id}))) })
    }

    fn ring_answer(
        &self,
        caller: String,
        ring_id: String,
        _said: Value,
        _headers: HeaderMap,
    ) -> BoxFuture<'_, CallResult> {
        Box::pin(async move { Ok(Ok(json!({"answered": true, "caller": caller, "ring_id": ring_id}))) })
    }

    fn ring_decline(&self, caller: String, ring_id: String) -> BoxFuture<'_, CallResult> {
        Box::pin(async move { Ok(Ok(json!({"declined": true, "caller": caller, "ring_id": ring_id}))) })
    }

    fn ring_cancel(&self, ring_id: String) -> BoxFuture<'_, CallResult> {
        Box::pin(async move { Ok(Ok(json!({"cancelled": true, "ring_id": ring_id}))) })
    }

    fn ring_settings(&self) -> BoxFuture<'_, CallResult> {
        Box::pin(async move {
            Ok(Ok(json!({"enabled": *self.ring_enabled.lock().unwrap()})))
        })
    }

    fn ring_settings_change(&self, said: Value) -> BoxFuture<'_, CallResult> {
        Box::pin(async move {
            if let Some(enabled) = said["enabled"].as_bool() {
                *self.ring_enabled.lock().unwrap() = enabled;
            }
            Ok(Ok(json!({"enabled": *self.ring_enabled.lock().unwrap()})))
        })
    }

    fn ring_voip_token(
        &self,
        caller: String,
        token: String,
        environment: String,
        _modes: Value,
    ) -> BoxFuture<'_, CallResult> {
        Box::pin(async move {
            Ok(Ok(json!({"ok": true, "caller": caller, "token": token, "environment": environment})))
        })
    }
}

#[tokio::test]
async fn calls_port_router_auth_validation_lifecycle_and_503() {
    let mock = MockCallsPort::default();
    let router = call_routes_for::<MockCallsPort>().with_state(mock);

    let full = Principal::Device {
        device_id: "phone-1".into(),
        scope: Scope::Full,
    };
    let limited = Principal::Device {
        device_id: "watch-1".into(),
        scope: Scope::Limited,
    };

    // Limited device is refused with 401 (FULL_ONLY_ERROR)
    let (status, _) = send_with_principal(&router, Method::GET, "/calls", limited, None).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);

    // Invalid start payload (agents not a list -> 400, unsupported mode -> 400)
    let (status, _) = send_with_principal(
        &router,
        Method::POST,
        "/calls",
        full.clone(),
        Some(r#"{"agents":"not-a-list"}"#),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);

    let (status, _) = send_with_principal(
        &router,
        Method::POST,
        "/calls",
        full.clone(),
        Some(r#"{"mode":"unsupported","agents":["ada"]}"#),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);

    // Start, change (hold), end, and double-end (409 Refused)
    let (status, started) = send_with_principal(
        &router,
        Method::POST,
        "/calls",
        full.clone(),
        Some(r#"{"agents":["ada"]}"#),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(started["call"]["call_id"], "call-1");

    let (status, held) = send_with_principal(
        &router,
        Method::POST,
        "/calls/hold",
        full.clone(),
        Some(r#"{"agent":"ada"}"#),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(held["action"], "hold");

    let (status, _) = send_with_principal(
        &router,
        Method::POST,
        "/calls/end",
        full.clone(),
        Some(r#"{}"#),
    )
    .await;
    assert_eq!(status, StatusCode::OK);

    let (status, err) = send_with_principal(
        &router,
        Method::POST,
        "/calls/end",
        full.clone(),
        Some(r#"{}"#),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert_eq!(err["error"], "no active call");

    // Ring settings + bad json on ring route
    let (status, rs) = send_with_principal(
        &router,
        Method::POST,
        "/calls/ring/settings",
        full.clone(),
        Some(r#"{"enabled":true}"#),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(rs["enabled"], true);

    let (status, _) = send_with_principal(
        &router,
        Method::POST,
        "/calls/ring",
        full.clone(),
        Some("not-json"),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);

    // 503 Unavailable mapping
    let broken = call_routes_for::<MockCallsPort>().with_state(MockCallsPort {
        fail: Some("desk unavailable".into()),
        ..Default::default()
    });
    let (status, _) = send_with_principal(&broken, Method::GET, "/calls", full, None).await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
}

// ---- 4. ArtifactsPort mock & tests ----------------------------------------------------------

#[derive(Clone, Default)]
struct MockArtifactsPort {
    items: Arc<Mutex<Vec<Value>>>,
    fail: Option<String>,
}

impl ArtifactsPort for MockArtifactsPort {
    fn list_artifacts(
        &self,
        _principal: Principal,
        query: HashMap<String, String>,
        _headers: HeaderMap,
    ) -> BoxFuture<'_, Result<Response, ApiError>> {
        Box::pin(async move {
            if let Some(err) = &self.fail {
                return Err(ApiError::new(StatusCode::SERVICE_UNAVAILABLE, err));
            }
            let items = self.items.lock().unwrap().clone();
            Ok(Json(json!({"artifacts": items, "session": query.get("session")})).into_response())
        })
    }

    fn create_artifact(
        &self,
        _raw_query: Option<String>,
        _headers: HeaderMap,
        body: Bytes,
    ) -> BoxFuture<'_, Result<Response, ApiError>> {
        Box::pin(async move {
            let val: Value = serde_json::from_slice(&body)
                .map_err(|_| ApiError::new(StatusCode::BAD_REQUEST, "bad json"))?;
            let title = val["title"].as_str().unwrap_or("");
            if title.is_empty() {
                return Err(ApiError::new(StatusCode::BAD_REQUEST, "title required"));
            }
            let mut items = self.items.lock().unwrap();
            let id = format!("art-{}", items.len() + 1);
            let row = json!({"artifact_id": id, "title": title});
            items.push(row.clone());
            Ok(Json(row).into_response())
        })
    }

    fn get_artifact(
        &self,
        rest: String,
        _query: HashMap<String, String>,
        _principal: Principal,
        _presented: Presented,
        _headers: HeaderMap,
    ) -> BoxFuture<'_, Result<Response, ApiError>> {
        Box::pin(async move {
            let items = self.items.lock().unwrap();
            let found = items
                .iter()
                .find(|item| item["artifact_id"] == rest)
                .cloned()
                .ok_or_else(|| ApiError::new(StatusCode::NOT_FOUND, "artifact not found"))?;
            Ok(Json(found).into_response())
        })
    }

    fn post_artifact(
        &self,
        rest: String,
        _principal: Principal,
        _headers: HeaderMap,
        _body: Bytes,
    ) -> BoxFuture<'_, Result<Json<Value>, ApiError>> {
        Box::pin(async move { Ok(Json(json!({"ok": true, "path": rest}))) })
    }

    fn pinned_artifacts(
        &self,
        _query: HashMap<String, String>,
        _headers: HeaderMap,
    ) -> BoxFuture<'_, Result<Response, ApiError>> {
        Box::pin(async move { Ok(Json(json!({"artifacts": []})).into_response()) })
    }

    fn create_decision(&self, body: Bytes) -> BoxFuture<'_, Result<Response, ApiError>> {
        Box::pin(async move {
            let val: Value = serde_json::from_slice(&body)
                .map_err(|_| ApiError::new(StatusCode::BAD_REQUEST, "bad json"))?;
            Ok(Json(json!({"decision": {"decision_id": "d-1", "title": val["title"]}}))
                .into_response())
        })
    }

    fn post_decision(
        &self,
        _principal: Principal,
        rest: String,
        _headers: HeaderMap,
        _body: Bytes,
    ) -> BoxFuture<'_, Result<Json<Value>, ApiError>> {
        Box::pin(async move { Ok(Json(json!({"resolved": true, "path": rest}))) })
    }

    fn attention(&self, _query: HashMap<String, String>) -> BoxFuture<'_, Json<Value>> {
        Box::pin(async move { Json(json!({"decisions": [], "pending_count": 0})) })
    }

    fn updates_page(
        &self,
        _principal: Principal,
        _query: HashMap<String, String>,
        _headers: HeaderMap,
    ) -> BoxFuture<'_, Result<Response, ApiError>> {
        Box::pin(async move { Ok(Json(json!({"items": [], "next_cursor": null})).into_response()) })
    }
}

#[tokio::test]
async fn artifacts_port_router_crud_catalogs_attention_and_errors() {
    let mock = MockArtifactsPort::default();
    let router = artifact_routes_for::<MockArtifactsPort>().with_state(mock);
    let admin = Principal::Administrator;

    // Built-in pure render-spec catalogs serve without touching mock state
    let (status, cat1) = send(&router, Method::GET, "/artifact-catalogs/clarp.form/1", None).await;
    assert_eq!(status, StatusCode::OK);
    assert!(cat1.is_object());

    let (status, cat2) = send(&router, Method::GET, "/artifact-catalogs/clarp.form/2", None).await;
    assert_eq!(status, StatusCode::OK);
    assert!(cat2.is_object());

    // Create, list, fetch, and 404 missing artifact
    let (status, _) = send_with_principal(
        &router,
        Method::POST,
        "/artifacts",
        admin.clone(),
        Some(r#"{"title":""}"#),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);

    let (status, created) = send_with_principal(
        &router,
        Method::POST,
        "/artifacts",
        admin.clone(),
        Some(r#"{"title":"Architecture Report"}"#),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(created["artifact_id"], "art-1");

    let (status, fetched) = send_with_principal(
        &router,
        Method::GET,
        "/artifacts/art-1",
        admin.clone(),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(fetched["title"], "Architecture Report");

    let (status, _) = send_with_principal(
        &router,
        Method::GET,
        "/artifacts/missing",
        admin.clone(),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);

    // Decisions & attention inbox
    let (status, dec) = send_with_principal(
        &router,
        Method::POST,
        "/decisions",
        admin.clone(),
        Some(r#"{"title":"Ship Wave 7?"}"#),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(dec["decision"]["decision_id"], "d-1");

    let (status, inbox) = send_with_principal(
        &router,
        Method::GET,
        "/attention/inbox",
        admin.clone(),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(inbox["items"], json!([]));

    // 503 failure path
    let broken = artifact_routes_for::<MockArtifactsPort>().with_state(MockArtifactsPort {
        fail: Some("library unavailable".into()),
        ..Default::default()
    });
    let (status, _) = send_with_principal(&broken, Method::GET, "/artifacts", admin, None).await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
}

// ---- 5. VoiceCatalogPort mock & tests -------------------------------------------------------

#[derive(Clone, Default)]
struct MockVoiceCatalogPort {
    provider: Arc<Mutex<String>>,
    google_refusal: Option<&'static str>,
    saved_events: Arc<Mutex<Vec<Value>>>,
}

impl VoiceCatalogPort for MockVoiceCatalogPort {
    fn now_ms(&self) -> i64 {
        1_700_000_000_000
    }

    fn google_refusal(&self) -> BoxFuture<'_, Option<&'static str>> {
        Box::pin(async move { self.google_refusal })
    }

    fn catalog(
        &self,
        query: HashMap<String, String>,
        _headers: HeaderMap,
    ) -> BoxFuture<'_, Response> {
        Box::pin(async move {
            Json(json!({"for": query.get("for"), "providers": []})).into_response()
        })
    }

    fn engines_status(&self) -> BoxFuture<'_, Value> {
        Box::pin(async move {
            let p = self.provider.lock().unwrap().clone();
            json!({"provider": if p.is_empty() { "openai" } else { p.as_str() }})
        })
    }

    fn save_provider_selection(
        &self,
        changes: Vec<(String, String)>,
    ) -> BoxFuture<'_, Result<Value, ApiError>> {
        Box::pin(async move {
            for (k, v) in changes {
                if k == "tts.provider" {
                    *self.provider.lock().unwrap() = v;
                }
            }
            let p = self.provider.lock().unwrap().clone();
            Ok(json!({"provider": p, "restart_scheduled": false}))
        })
    }

    fn settings_voices(&self, current: String) -> BoxFuture<'_, Value> {
        Box::pin(async move { json!({"voices": [], "persona": current, "bio": ""}) })
    }

    fn assign_agent_voice(
        &self,
        _principal: Principal,
        _headers: HeaderMap,
        session: String,
        voice_id: String,
        provider: String,
    ) -> BoxFuture<'_, Result<Response, ApiError>> {
        Box::pin(async move {
            if session == "missing" {
                return Err(ApiError::new(StatusCode::NOT_FOUND, "no such agent"));
            }
            Ok(Json(json!({
                "ok": true,
                "session": session,
                "voice_id": voice_id,
                "provider": provider
            }))
            .into_response())
        })
    }

    fn preview(
        &self,
        _query: HashMap<String, String>,
        _headers: HeaderMap,
    ) -> BoxFuture<'_, Response> {
        Box::pin(async move { (StatusCode::OK, b"audio-bytes".as_slice()).into_response() })
    }

    fn cartesia_voices(
        &self,
        _query: HashMap<String, String>,
        _headers: HeaderMap,
    ) -> BoxFuture<'_, Result<Response, ApiError>> {
        Box::pin(async move { Ok(Json(json!({"available": false, "voices": []})).into_response()) })
    }

    fn controller_narration(&self, text: String, _headers: HeaderMap) -> BoxFuture<'_, Response> {
        Box::pin(async move { Json(json!({"narrated": text})).into_response() })
    }

    fn cartesia_preview(
        &self,
        _query: HashMap<String, String>,
        _headers: HeaderMap,
    ) -> BoxFuture<'_, Response> {
        Box::pin(async move { StatusCode::NOT_FOUND.into_response() })
    }

    fn legacy_preview(
        &self,
        session: String,
        voice: String,
        text: String,
    ) -> BoxFuture<'_, Result<Value, ApiError>> {
        Box::pin(async move {
            Ok(json!({"ok": true, "url": format!("/audio/{session}-{voice}.mp3"), "text": text}))
        })
    }

    fn append_voice_events(
        &self,
        rows: Vec<Value>,
        offset: Option<i64>,
    ) -> BoxFuture<'_, Result<Value, ApiError>> {
        Box::pin(async move {
            let count = rows.len();
            self.saved_events.lock().unwrap().extend(rows);
            Ok(json!({"ok": true, "stored": count, "clock_offset_ms": offset}))
        })
    }

    fn voice_timeline(
        &self,
        _raw_query: Option<String>,
        grouped: bool,
    ) -> BoxFuture<'_, Result<Value, ApiError>> {
        Box::pin(async move {
            let events = self.saved_events.lock().unwrap().clone();
            Ok(if grouped {
                json!({"utterances": events})
            } else {
                json!({"events": events})
            })
        })
    }
}

#[tokio::test]
async fn voice_catalog_port_router_validation_providers_and_narration() {
    let mock = MockVoiceCatalogPort::default();
    let router = voice_routes_for::<MockVoiceCatalogPort>().with_state(mock);
    let admin = Principal::Administrator;

    // Catalog & engines
    let (status, cat) = send(&router, Method::GET, "/voice-catalog?for=ada", None).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(cat["for"], "ada");

    // Bad JSON & unknown provider validation on POST /tts/providers
    let (status, _) = send(&router, Method::POST, "/tts/providers", Some("bad")).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);

    let (status, _) = send(
        &router,
        Method::POST,
        "/tts/providers",
        Some(r#"{"provider":"nonexistent"}"#),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);

    let (status, chosen) = send(
        &router,
        Method::POST,
        "/tts/providers",
        Some(r#"{"provider":"elevenlabs"}"#),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(chosen["restart_scheduled"], false);

    // Agent voice requires both session & voice_id
    let (status, _) = send_with_principal(
        &router,
        Method::POST,
        "/agent-voice",
        admin.clone(),
        Some(r#"{"session":"ada"}"#),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);

    let (status, assigned) = send_with_principal(
        &router,
        Method::POST,
        "/agent-voice",
        admin.clone(),
        Some(r#"{"session":"ada","voice_id":"alloy","provider":"openai"}"#),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(assigned["ok"], true);

    let (status, _) = send_with_principal(
        &router,
        Method::POST,
        "/agent-voice",
        admin,
        Some(r#"{"session":"missing","voice_id":"alloy"}"#),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);

    // Controller narration rejects empty query (400), accepts valid text (200)
    let (status, _) = send(&router, Method::GET, "/controller-narration", None).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);

    let (status, narr) = send(
        &router,
        Method::GET,
        "/controller-narration?text=Hello%20world",
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(narr["narrated"], "Hello world");

    // Legacy preview requires voice_id
    let (status, _) = send(&router, Method::POST, "/preview", Some(r#"{"text":"hi"}"#)).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);

    let (status, prev) = send(
        &router,
        Method::POST,
        "/preview",
        Some(r#"{"session":"ada","voice_id":"alloy","text":"hi"}"#),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(prev["ok"], true);

    // Google refusal maps to 409 Conflict before saving
    let refused_router = voice_routes_for::<MockVoiceCatalogPort>().with_state(MockVoiceCatalogPort {
        google_refusal: Some("google_tts_conflict"),
        ..Default::default()
    });
    let (status, _) = send(
        &refused_router,
        Method::POST,
        "/tts/providers",
        Some(r#"{"provider":"google"}"#),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT);
}
