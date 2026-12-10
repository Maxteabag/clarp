//! Zero-disk, zero-SQLite, zero-socket HTTP router tests for Wave 9 SOLID ports:
//! `TransitPort`, `HeardSettingsPort`, and `ConnectorPort`.
//!
//! Executes real Axum routers via `tower::ServiceExt::oneshot` against in-memory mocks in
//! milliseconds to verify status codes, JSON wire contracts, input validation, conflict/404/503
//! error mapping, and multi-identity/settings persistence behavior.

use std::sync::{Arc, Mutex};

use axum::Router;
use axum::body::Body;
use axum::http::{Method, Request, StatusCode};
use clarp_connector::{ConnectorState, build_connection_status_wire, compose_relay_status_wire};
use clarp_transit::{TransitBook, TransitRecord};
use futures_util::future::BoxFuture;
use serde_json::{Map, Value, json};
use tower::ServiceExt as _;

use crate::agent_transit::{TransitPort, routes_for as transit_routes_for};
use crate::connector::{ConnectorPort, routes_for as connector_routes_for};
use crate::edge::ApiError;
use crate::heard::{HeardSettingsPort, settings_routes_for as heard_settings_routes_for};
use crate::roster::{Fields, Refusal};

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

// ---- 1. TransitPort mock & tests ------------------------------------------------------------

#[derive(Clone, Default)]
struct MockTransitPort {
    book: Arc<Mutex<TransitBook>>,
    next_id: Arc<Mutex<u64>>,
}

impl TransitPort for MockTransitPort {
    fn start_transit(&self, asked: Fields) -> BoxFuture<'_, Result<String, Refusal>> {
        Box::pin(async move {
            let session = asked
                .get("session")
                .and_then(Value::as_str)
                .map(str::trim)
                .unwrap_or("");
            if session.is_empty() {
                return Err(Refusal::Plain(ApiError::new(
                    StatusCode::BAD_REQUEST,
                    "session required",
                )));
            }
            let backend = asked
                .get("backend")
                .and_then(Value::as_str)
                .map(str::trim)
                .unwrap_or("");
            if !clarp_transit::is_supported_target(backend) {
                return Err(Refusal::Told(
                    StatusCode::BAD_REQUEST,
                    json!({ "error": "unknown_backend" }),
                ));
            }
            let mut book = self.book.lock().unwrap();
            let agent_id = format!("agent-{session}");
            if let Some(req_id) = asked
                .get("request_id")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                && let Some(existing) = book.find_request(&agent_id, req_id)
            {
                return Ok(existing.to_string());
            }
            if book.is_running(&agent_id) {
                return Err(Refusal::Told(
                    StatusCode::CONFLICT,
                    json!({ "error": "transit_running" }),
                ));
            }
            let mut seq = self.next_id.lock().unwrap();
            *seq += 1;
            let tid = format!("tr-{}", *seq);
            let rec = TransitRecord {
                agent_id: agent_id.clone(),
                session: session.to_string(),
                transit_id: tid.clone(),
                backend: backend.to_string(),
                model: asked
                    .get("model")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string(),
                phase: clarp_transit::initial_phase(false).to_string(),
                error: None,
                previous_backend: "claude".into(),
                previous_model: "sonnet".into(),
                carried: None,
            };
            let request_key = asked
                .get("request_id")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(|r| (agent_id, r.to_string()));
            book.begin(request_key, rec.to_state_value());
            Ok(tid)
        })
    }

    fn read_transit(
        &self,
        transit_id: String,
        session: String,
    ) -> BoxFuture<'_, Option<Value>> {
        Box::pin(async move {
            self.book
                .lock()
                .unwrap()
                .state_for_query(&transit_id, &session)
        })
    }
}

#[tokio::test]
async fn transit_port_router_validates_starts_deduplicates_and_reads_state() {
    let port = MockTransitPort::default();
    let router = transit_routes_for::<MockTransitPort>().with_state(port.clone());

    // Malformed JSON rejected with 400.
    let (status, _) = send(&router, Method::POST, "/agent-transit", Some("{not-json")).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);

    // Unsupported backend rejected with 400 unknown_backend.
    let (status, body) = send(
        &router,
        Method::POST,
        "/agent-transit",
        Some(r#"{"session":"alpha","backend":"deepseek"}"#),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(body["error"], "unknown_backend");

    // Valid start returns 202 with transit_id.
    let (status, body) = send(
        &router,
        Method::POST,
        "/agent-transit",
        Some(r#"{"session":"alpha","backend":"codex","model":"gpt-5","request_id":"req-42"}"#),
    )
    .await;
    assert_eq!(status, StatusCode::ACCEPTED);
    assert_eq!(body["transit_id"], "tr-1");

    // Idempotent retry with same request_id returns same transit_id.
    let (status, body) = send(
        &router,
        Method::POST,
        "/agent-transit",
        Some(r#"{"session":"alpha","backend":"codex","request_id":"req-42"}"#),
    )
    .await;
    assert_eq!(status, StatusCode::ACCEPTED);
    assert_eq!(body["transit_id"], "tr-1");

    // Concurrent second transit without matching request_id conflicts with 409.
    let (status, body) = send(
        &router,
        Method::POST,
        "/agent-transit",
        Some(r#"{"session":"alpha","backend":"grok"}"#),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert_eq!(body["error"], "transit_running");

    // GET /agent-transit returns the state and honors session filter.
    let (status, body) = send(
        &router,
        Method::GET,
        "/agent-transit?transit_id=tr-1&session=alpha",
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["backend"], "codex");
    assert_eq!(body["phase"], "reading");

    // Mismatched session or unknown transit_id yields 404.
    let (status, body) = send(
        &router,
        Method::GET,
        "/agent-transit?transit_id=tr-1&session=other",
        None,
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert_eq!(body["error"], "unknown transit");
}

// ---- 2. HeardSettingsPort mock & tests ------------------------------------------------------

#[derive(Clone)]
struct MockHeardSettingsPort {
    engine: Arc<Mutex<String>>,
    turn_taking: Arc<Mutex<String>>,
    guidance_names: Arc<Mutex<bool>>,
    glossary: Arc<Mutex<String>>,
    forgotten: Arc<Mutex<Vec<String>>>,
    fail_capabilities: bool,
}

impl Default for MockHeardSettingsPort {
    fn default() -> Self {
        Self {
            engine: Arc::new(Mutex::new("local".into())),
            turn_taking: Arc::new(Mutex::new("native".into())),
            guidance_names: Arc::new(Mutex::new(true)),
            glossary: Arc::new(Mutex::new(String::new())),
            forgotten: Arc::new(Mutex::new(Vec::new())),
            fail_capabilities: false,
        }
    }
}

impl HeardSettingsPort for MockHeardSettingsPort {
    fn capabilities(&self) -> BoxFuture<'_, Result<Value, ApiError>> {
        Box::pin(async move {
            if self.fail_capabilities {
                return Err(ApiError::retryable(
                    StatusCode::SERVICE_UNAVAILABLE,
                    "inventory offline",
                ));
            }
            let engine = self.engine.lock().unwrap().clone();
            let tt = self.turn_taking.lock().unwrap().clone();
            Ok(clarp_heard::build_capabilities_wire(
                "faster-whisper:small",
                &engine,
                &tt,
                vec![json!({"id": "faster-whisper:small", "provider": "faster-whisper"})],
                json!([]),
            ))
        })
    }

    fn providers(&self) -> BoxFuture<'_, Value> {
        Box::pin(async move {
            let engine = self.engine.lock().unwrap().clone();
            let tt = self.turn_taking.lock().unwrap().clone();
            clarp_heard::build_providers_status_wire(
                &engine,
                "en",
                vec![],
                vec![],
                "",
                "",
                "",
                &tt,
                false,
                "",
                30,
                engine == clarp_heard::NOVA,
                engine == clarp_heard::NOVA,
                vec![],
                vec![],
            )
        })
    }

    fn set_providers(&self, body: Map<String, Value>) -> BoxFuture<'_, Result<Value, ApiError>> {
        Box::pin(async move {
            let bad = |why: &str| ApiError::new(StatusCode::BAD_REQUEST, why);
            let engine = clarp_heard::validate_engine_choice(
                body.get("engine").and_then(Value::as_str),
                |e| e != clarp_heard::NOVA && e != clarp_heard::SCRIBE,
            )
            .map_err(|why| bad(&why))?;
            let strategy = clarp_heard::validate_turn_taking(
                body.get("turn_taking").and_then(Value::as_str),
            )
            .map_err(|why| bad(&why))?;
            let effective_engine = engine
                .clone()
                .unwrap_or_else(|| self.engine.lock().unwrap().clone());
            let effective_tt = strategy
                .clone()
                .unwrap_or_else(|| self.turn_taking.lock().unwrap().clone());
            clarp_heard::validate_provider_turn_taking(
                &effective_tt,
                effective_engine == clarp_heard::NOVA,
            )
            .map_err(bad)?;
            if let Some(e) = engine {
                *self.engine.lock().unwrap() = e;
            }
            if let Some(tt) = strategy {
                *self.turn_taking.lock().unwrap() = tt;
            }
            let mut out = self.providers().await;
            out["ok"] = json!(true);
            Ok(out)
        })
    }

    fn vocabulary_budgets(&self) -> BoxFuture<'_, Value> {
        Box::pin(async move {
            let engine = self.engine.lock().unwrap().clone();
            clarp_heard::build_vocab_budgets_wire(json!({"default": 100}), &engine, vec![])
        })
    }

    fn get_guidance(&self) -> BoxFuture<'_, Value> {
        Box::pin(async move {
            json!({
                "names_enabled": *self.guidance_names.lock().unwrap(),
                "glossary": self.glossary.lock().unwrap().clone(),
                "active_names": ["Alpha"],
            })
        })
    }

    fn set_guidance(&self, body: Map<String, Value>) -> BoxFuture<'_, Result<Value, ApiError>> {
        Box::pin(async move {
            if let Some(flag) = body.get("names_enabled").and_then(Value::as_bool) {
                *self.guidance_names.lock().unwrap() = flag;
            }
            if let Some(text) = body.get("glossary").and_then(Value::as_str) {
                *self.glossary.lock().unwrap() = text.to_string();
            }
            let mut out = self.get_guidance().await;
            out["ok"] = json!(true);
            Ok(out)
        })
    }

    fn forget_result(&self, job: String) -> BoxFuture<'_, ()> {
        Box::pin(async move {
            self.forgotten.lock().unwrap().push(job);
        })
    }
}

#[tokio::test]
async fn heard_settings_port_router_covers_providers_capabilities_guidance_budgets_and_forget() {
    let port = MockHeardSettingsPort::default();
    let router = heard_settings_routes_for::<MockHeardSettingsPort>().with_state(port.clone());

    // Capabilities & budgets & guidance reads.
    let (status, caps) = send(&router, Method::GET, "/transcription-capabilities", None).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(caps["available"], true);
    assert_eq!(caps["engine"], "local");

    let (status, budgets) = send(&router, Method::GET, "/vocab/budgets", None).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(budgets["engine"], "local");

    let (status, guidance) = send(&router, Method::GET, "/transcription-guidance", None).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(guidance["names_enabled"], true);

    // Invalid JSON body on POST /transcription-providers returns 400.
    let (status, body) = send(
        &router,
        Method::POST,
        "/transcription-providers",
        Some("not-json"),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(body["error"], "bad json");

    // Provider turn-taking refused when engine does not detect turns.
    let (status, body) = send(
        &router,
        Method::POST,
        "/transcription-providers",
        Some(r#"{"turn_taking":"provider"}"#),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert!(
        body["error"]
            .as_str()
            .unwrap()
            .contains("provider-owned turn taking")
    );

    // Valid switch to deepgram:nova-3 + provider turn-taking persists and returns ok:true.
    let (status, updated) = send(
        &router,
        Method::POST,
        "/transcription-providers",
        Some(r#"{"engine":"deepgram:nova-3","turn_taking":"provider"}"#),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(updated["ok"], true);
    assert_eq!(updated["engine"], "deepgram:nova-3");
    assert_eq!(updated["turn_taking"], "provider");

    // Empty body POST /transcription-providers is a valid no-op save.
    let (status, noop) = send(&router, Method::POST, "/transcription-providers", Some("")).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(noop["ok"], true);

    // POST /transcription-settings accepts live_streaming toggle through the same settings port.
    let (status, live_set) = send(
        &router,
        Method::POST,
        "/transcription-settings",
        Some(r#"{"live_streaming":false}"#),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(live_set["ok"], true);

    // POST /transcription-guidance updates glossary and returns ok:true.
    let (status, updated_g) = send(
        &router,
        Method::POST,
        "/transcription-guidance",
        Some(r#"{"names_enabled":false,"glossary":"Clarp, Rust"}"#),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(updated_g["ok"], true);
    assert_eq!(updated_g["names_enabled"], false);
    assert_eq!(updated_g["glossary"], "Clarp, Rust");

    // DELETE /transcription-results/{job} validates job id and delegates forget.
    let (status, body) = send(
        &router,
        Method::DELETE,
        "/transcription-results/job-abc_123",
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["ok"], true);
    assert_eq!(*port.forgotten.lock().unwrap(), vec!["job-abc_123"]);

    let (status, _) = send(
        &router,
        Method::DELETE,
        "/transcription-results/bad%20job!id",
        None,
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);

    // 503 failure mapping on capabilities.
    let failing = MockHeardSettingsPort {
        fail_capabilities: true,
        ..MockHeardSettingsPort::default()
    };
    let failing_router = heard_settings_routes_for::<MockHeardSettingsPort>().with_state(failing);
    let (status, _) = send(&failing_router, Method::GET, "/transcription-capabilities", None).await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
}

// ---- 3. ConnectorPort mock & tests ----------------------------------------------------------

#[derive(Clone)]
struct MockConnectorPort {
    status: Value,
}

impl ConnectorPort for MockConnectorPort {
    fn relay_status(&self) -> BoxFuture<'_, Value> {
        Box::pin(async move { self.status.clone() })
    }
}

#[tokio::test]
async fn connector_port_router_serves_disabled_invalid_and_multi_identity_relay_status() {
    // Disabled state.
    let disabled = build_connection_status_wire(false, false, None, None, None, "starting", None);
    let router = connector_routes_for::<MockConnectorPort>()
        .with_state(MockConnectorPort { status: disabled });
    let (status, body) = send(&router, Method::GET, "/network/relay", None).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body, json!({"enabled": false, "state": "disabled"}));

    // Connected multi-identity relay status.
    let primary = build_connection_status_wire(
        true,
        true,
        Some("host-primary"),
        Some(json!({
            "configured": true,
            "url": "https://relay.example",
            "host_id": "host-primary",
            "pairing_url": "https://relay.example/h/host-primary",
        })),
        None,
        ConnectorState::Connected.as_str(),
        None,
    );
    let secondary = build_connection_status_wire(
        true,
        true,
        Some("host-legacy"),
        Some(json!({"configured": true, "host_id": "host-legacy"})),
        None,
        ConnectorState::Reconnecting.as_str(),
        None,
    );
    let combined = compose_relay_status_wire(primary, vec![secondary]);
    let router = connector_routes_for::<MockConnectorPort>()
        .with_state(MockConnectorPort { status: combined });
    let (status, body) = send(&router, Method::GET, "/network/relay", None).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["enabled"], true);
    assert_eq!(body["state"], "connected");
    assert_eq!(body["host_id"], "host-primary");
    assert_eq!(body["connections"].as_array().unwrap().len(), 2);
    assert_eq!(body["connections"][1]["state"], "reconnecting");

    // Unmounted routes fall through to 404.
    let (status, _) = send(&router, Method::GET, "/network/unknown", None).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
}
