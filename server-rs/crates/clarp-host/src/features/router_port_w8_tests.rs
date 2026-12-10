//! Zero-disk, zero-SQLite, zero-socket HTTP router tests for Wave 8 SOLID ports:
//! `SearchPort`, `MediaPort`, `OracleDelegationsPort`, `VoiceClipsPort`, and `PushDevicesPort`.
//!
//! Executes real Axum routers via `tower::ServiceExt::oneshot` against in-memory mocks in
//! milliseconds to verify status codes, JSON wire contracts, input validation, auth/scope/conflict/
//! gone/503 error mapping, and disabled-module 404 isolation.

use std::collections::{BTreeMap, HashMap};
use std::sync::{Arc, Mutex};

use axum::body::{Body, Bytes};
use axum::http::{HeaderMap, Method, Request, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::Router;
use clarp_kernel::devices::Refused;
use clarp_kernel::spoken::Meant;
use clarp_search::{NormalizedQuery, Whole};
use futures_util::future::BoxFuture;
use serde_json::{Map, Value, json};
use tower::ServiceExt as _;

use crate::bound_privacy::Reader;
use crate::edge::{ApiError, Presented, Principal};
use crate::fleet::PushRegistration;
use crate::media::{MediaPort, PublishRequest, routes_for as media_routes_for};
use crate::media_manage::Denied;
use crate::oracle::{OracleDelegationsPort, delegation_routes_for};
use crate::pairing::Scope;
use crate::push::{PushDevicesPort, routes_for as push_routes_for};
use crate::search::{SearchPort, routes_for as search_routes_for};
use crate::voice::{VoiceClipsPort, routes_for as voice_clips_routes_for};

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

async fn send_with_principal_and_headers(
    router: &Router,
    method: Method,
    uri: &str,
    principal: Principal,
    headers: &[(&str, &str)],
    body: Option<&[u8]>,
) -> (StatusCode, Value, Bytes) {
    let req_body = body.map_or_else(Body::empty, |b| Body::from(b.to_vec()));
    let mut builder = Request::builder().method(method).uri(uri);
    for (k, v) in headers {
        builder = builder.header(*k, *v);
    }
    let mut request = builder.body(req_body).unwrap();
    request.extensions_mut().insert(principal);
    request.extensions_mut().insert(Presented::Header);
    let response = router.clone().oneshot(request).await.unwrap();
    let status = response.status();
    let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .unwrap();
    let json_body = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
    (status, json_body, bytes)
}

async fn send_with_principal(
    router: &Router,
    method: Method,
    uri: &str,
    principal: Principal,
    body: Option<&str>,
) -> (StatusCode, Value) {
    let (status, json_body, _) = send_with_principal_and_headers(
        router,
        method,
        uri,
        principal,
        &[],
        body.map(str::as_bytes),
    )
    .await;
    (status, json_body)
}

// ---- 1. SearchPort mock & tests -------------------------------------------------------------

#[derive(Clone, Default)]
struct MockSearchPort {
    last_query: Arc<Mutex<Option<NormalizedQuery>>>,
    fail: Option<String>,
}

impl SearchPort for MockSearchPort {
    fn resolve_reader(
        &self,
        _principal: Option<Principal>,
        _headers: HeaderMap,
    ) -> BoxFuture<'_, Result<Reader, ApiError>> {
        Box::pin(async { Ok(Reader::Owner) })
    }

    fn search(
        &self,
        _reader: Reader,
        query: NormalizedQuery,
    ) -> BoxFuture<'_, Result<Value, ApiError>> {
        Box::pin(async move {
            if let Some(err) = &self.fail {
                return Err(ApiError::retryable(StatusCode::SERVICE_UNAVAILABLE, err));
            }
            *self.last_query.lock().unwrap() = Some(query.clone());
            let mut out = json!({
                "q": query.words,
                "hits": [{"session": query.session.as_deref().unwrap_or("kai"), "snippet": "hello"}],
                "next_before": Value::Null,
                "partial": false,
                "limit_seen": query.limit,
            });
            if query.whole != Whole::Not {
                out["total"] = json!(1);
            }
            if query.whole == Whole::Positions {
                out["positions"] = json!([{"message_id": "m1", "revision": 2}]);
                out["positions_truncated"] = json!(false);
            }
            Ok(out)
        })
    }
}

#[tokio::test]
async fn search_port_validates_query_executes_search_and_isolates_when_off() {
    let port = MockSearchPort::default();
    let router = search_routes_for::<MockSearchPort>().with_state(port.clone());

    let (status, body) = send(&router, Method::GET, "/search", None).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(body["error"], "q is required");

    let (status, body) = send(&router, Method::GET, "/search?q=hi&positions=bad", None).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(body["error"], "positions must be 1 or 0");

    let (status, body) = send(&router, Method::GET, "/search?q=hi&positions=1", None).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(body["error"], "positions needs session");

    let (status, body) = send(
        &router,
        Method::GET,
        "/search?q=hello&session=kai&limit=999&positions=1",
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["q"], "hello");
    assert_eq!(body["total"], 1);
    assert_eq!(body["limit_seen"], clarp_search::MAX_LIMIT);
    assert_eq!(body["positions"][0]["message_id"], "m1");
    assert_eq!(
        port.last_query.lock().unwrap().as_ref().unwrap().whole,
        Whole::Positions
    );

    let broken = MockSearchPort {
        fail: Some("search: index unavailable".into()),
        ..Default::default()
    };
    let broken_router = search_routes_for::<MockSearchPort>().with_state(broken);
    let (status, _) = send(&broken_router, Method::GET, "/search?q=hello", None).await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);

    // Module off -> 404
    let empty: Router = Router::new();
    let (status, _) = send(&empty, Method::GET, "/search?q=hello", None).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
}

// ---- 2. MediaPort mock & tests --------------------------------------------------------------

type AssetMap = BTreeMap<String, (Vec<u8>, bool)>;

#[derive(Clone, Default)]
struct MockMediaPort {
    assets: Arc<Mutex<AssetMap>>,
    deleted: Arc<Mutex<BTreeMap<String, i64>>>,
}

impl MediaPort for MockMediaPort {
    fn list(
        &self,
        session: String,
        limit: usize,
        _before: String,
        favorites: bool,
    ) -> BoxFuture<'_, Result<Value, Denied>> {
        Box::pin(async move {
            let assets = self.assets.lock().unwrap();
            let rows: Vec<Value> = assets
                .iter()
                .filter(|(_, (_, fav))| !favorites || *fav)
                .take(limit)
                .map(|(id, (_, fav))| json!({"asset_id": id, "favorite": fav}))
                .collect();
            Ok(json!({
                "session": session,
                "assets": rows,
                "next_before": Value::Null,
                "total": assets.len(),
                "favorites_total": assets.values().filter(|(_, f)| *f).count()
            }))
        })
    }

    fn publish(&self, request: PublishRequest) -> BoxFuture<'_, Result<Value, Denied>> {
        Box::pin(async move {
            let id = if request.moved_id.is_empty() {
                "asset_mock_1".to_owned()
            } else {
                request.moved_id
            };
            self.assets
                .lock()
                .unwrap()
                .insert(id.clone(), (request.blob.to_vec(), false));
            Ok(json!({
                "ok": true,
                "asset_id": id,
                "session": request.session,
                "bytes": request.blob.len(),
            }))
        })
    }

    fn content(
        &self,
        _method: Method,
        asset_id: String,
        _headers: HeaderMap,
    ) -> BoxFuture<'_, Response> {
        Box::pin(async move {
            if let Some(&at) = self.deleted.lock().unwrap().get(&asset_id) {
                return Denied::Gone { id: asset_id, at }.into_response();
            }
            match self.assets.lock().unwrap().get(&asset_id) {
                Some((bytes, _)) => (StatusCode::OK, bytes.clone()).into_response(),
                None => (StatusCode::NOT_FOUND, "not found").into_response(),
            }
        })
    }

    fn deleted(&self, _raw_query: Option<String>) -> BoxFuture<'_, Result<Value, Denied>> {
        Box::pin(async move {
            let items: Vec<Value> = self
                .deleted
                .lock()
                .unwrap()
                .iter()
                .map(|(id, at)| json!({"asset_id": id, "deleted_at": at}))
                .collect();
            Ok(json!({"deleted": items}))
        })
    }

    fn delete_batch(
        &self,
        _principal: Principal,
        _headers: HeaderMap,
        body: Bytes,
    ) -> BoxFuture<'_, Result<Value, Denied>> {
        Box::pin(async move {
            let parsed: Value = serde_json::from_slice(&body)
                .map_err(|_| ApiError::new(StatusCode::BAD_REQUEST, "bad json"))?;
            let ids = parsed["asset_ids"].as_array().cloned().unwrap_or_default();
            let mut count = 0;
            for id in ids.iter().filter_map(Value::as_str) {
                if self.assets.lock().unwrap().remove(id).is_some() {
                    self.deleted.lock().unwrap().insert(id.to_owned(), 1000);
                    count += 1;
                }
            }
            Ok(json!({"deleted_count": count}))
        })
    }

    fn delete_one(
        &self,
        _principal: Principal,
        asset_id: String,
        _headers: HeaderMap,
    ) -> BoxFuture<'_, Result<Value, Denied>> {
        Box::pin(async move {
            if self.assets.lock().unwrap().remove(&asset_id).is_none() {
                return Err(ApiError::new(StatusCode::NOT_FOUND, "not found").into());
            }
            self.deleted.lock().unwrap().insert(asset_id.clone(), 1234);
            Ok(json!({"asset_id": asset_id, "deleted": true, "deleted_at": 1234}))
        })
    }

    fn favorite(
        &self,
        _principal: Principal,
        asset_id: String,
        _headers: HeaderMap,
        wanted: bool,
    ) -> BoxFuture<'_, Result<Value, Denied>> {
        Box::pin(async move {
            let mut assets = self.assets.lock().unwrap();
            let Some((_, fav)) = assets.get_mut(&asset_id) else {
                return Err(ApiError::new(StatusCode::NOT_FOUND, "not found").into());
            };
            *fav = wanted;
            Ok(json!({"asset_id": asset_id, "favorite": wanted}))
        })
    }
}

#[tokio::test]
async fn media_port_crud_validation_gone_and_module_off_isolation() {
    let port = MockMediaPort::default();
    let router = media_routes_for::<MockMediaPort>().with_state(port);

    // /media/ with no id -> 400
    let (status, _) = send(&router, Method::GET, "/media/", None).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);

    // Non-admin cannot set x-asset-id -> 403
    let (status, body, _) = send_with_principal_and_headers(
        &router,
        Method::POST,
        "/media",
        Principal::Tools,
        &[
            ("x-asset-id", "asset_custom"),
            ("content-length", "4"),
            ("x-session", "kai"),
        ],
        Some(b"data"),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    assert_eq!(
        body["error"],
        "only the administrator says which id a file has"
    );

    // Missing session -> 400
    let (status, body, _) = send_with_principal_and_headers(
        &router,
        Method::POST,
        "/media",
        Principal::Administrator,
        &[("content-length", "4")],
        Some(b"data"),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(body["error"], "session required");

    // Publish valid asset via /tools/media
    let (status, body, _) = send_with_principal_and_headers(
        &router,
        Method::POST,
        "/tools/media",
        Principal::Administrator,
        &[
            ("content-length", "5"),
            ("x-session", "kai"),
            ("x-file-name", "hello.txt"),
        ],
        Some(b"hello"),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["asset_id"], "asset_mock_1");

    // Favorite & list favorites
    let (status, body) = send_with_principal(
        &router,
        Method::POST,
        "/media/asset_mock_1/favorite",
        Principal::Administrator,
        Some(r#"{"favorite":true}"#),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["favorite"], true);

    // Bad favorite suffix -> 404
    let (status, _) = send_with_principal(
        &router,
        Method::POST,
        "/media/asset_mock_1/bogus",
        Principal::Administrator,
        Some(r#"{"favorite":true}"#),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);

    let (status, body) = send(&router, Method::GET, "/media?favorites=1", None).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["favorites_total"], 1);

    // Fetch bytes
    let (status, _, bytes) = send_with_principal_and_headers(
        &router,
        Method::GET,
        "/media/asset_mock_1",
        Principal::Administrator,
        &[],
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(bytes.as_ref(), b"hello");

    // Delete & verify 410 Gone
    let (status, body) = send_with_principal(
        &router,
        Method::DELETE,
        "/media/asset_mock_1",
        Principal::Administrator,
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["deleted"], true);

    let (status, body, _) = send_with_principal_and_headers(
        &router,
        Method::GET,
        "/media/asset_mock_1",
        Principal::Administrator,
        &[],
        None,
    )
    .await;
    assert_eq!(status, StatusCode::GONE);
    assert_eq!(body["error"], "removed");

    let (status, body) = send(&router, Method::GET, "/media/deleted", None).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["deleted"][0]["asset_id"], "asset_mock_1");

    // Module off -> 404
    let empty: Router = Router::new();
    let (status, _) = send(&empty, Method::GET, "/media", None).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
}

// ---- 3. OracleDelegationsPort mock & tests --------------------------------------------------

type DelegationRowMap = BTreeMap<String, (String, String, bool)>;

#[derive(Clone, Default)]
struct MockOracleDelegationsPort {
    rows: Arc<Mutex<DelegationRowMap>>,
    fail: Option<String>,
}

impl OracleDelegationsPort for MockOracleDelegationsPort {
    fn list(
        &self,
        _owner: String,
        limit: i64,
        all: bool,
    ) -> BoxFuture<'_, Result<Vec<Value>, ApiError>> {
        Box::pin(async move {
            if let Some(err) = &self.fail {
                return Err(ApiError::new(StatusCode::SERVICE_UNAVAILABLE, err));
            }
            let take_n = usize::try_from(limit.max(0)).unwrap_or(0);
            let rows = self
                .rows
                .lock()
                .unwrap()
                .iter()
                .filter(|(_, (_, _, acked))| all || !*acked)
                .take(take_n)
                .map(|(id, (session, req, acked))| {
                    json!({"delegation_id": id, "session": session, "request": req, "acked": acked})
                })
                .collect();
            Ok(rows)
        })
    }

    fn hand(
        &self,
        _owner: String,
        delegation_id: String,
        session: String,
        request: String,
    ) -> BoxFuture<'_, Result<Value, ApiError>> {
        Box::pin(async move {
            if session.is_empty() {
                return Err(ApiError::new(StatusCode::BAD_REQUEST, "session required"));
            }
            self.rows
                .lock()
                .unwrap()
                .insert(delegation_id.clone(), (session.clone(), request.clone(), false));
            Ok(json!({"delegation_id": delegation_id, "session": session, "request": request}))
        })
    }

    fn acknowledge(
        &self,
        _owner: String,
        delegation_id: String,
    ) -> BoxFuture<'_, Result<bool, ApiError>> {
        Box::pin(async move {
            let mut rows = self.rows.lock().unwrap();
            if let Some((_, _, acked)) = rows.get_mut(&delegation_id) {
                *acked = true;
                return Ok(true);
            }
            Ok(false)
        })
    }

    fn cancel_session(
        &self,
        _owner: String,
        session: String,
    ) -> BoxFuture<'_, Result<Vec<Value>, ApiError>> {
        Box::pin(async move {
            let mut rows = self.rows.lock().unwrap();
            let cancelled: Vec<String> = rows
                .iter()
                .filter(|(_, (s, _, _))| *s == session)
                .map(|(id, _)| id.clone())
                .collect();
            let mut out = Vec::new();
            for id in cancelled {
                rows.remove(&id);
                out.push(json!({"delegation_id": id, "status": "cancelled"}));
            }
            Ok(out)
        })
    }

    fn cancel_id(
        &self,
        _owner: String,
        delegation_id: String,
    ) -> BoxFuture<'_, Result<Option<Value>, ApiError>> {
        Box::pin(async move {
            let removed = self.rows.lock().unwrap().remove(&delegation_id);
            Ok(removed.map(|_| json!({"delegation_id": delegation_id, "status": "cancelled"})))
        })
    }
}

#[tokio::test]
async fn oracle_delegations_port_crud_validation_auth_and_isolation() {
    let port = MockOracleDelegationsPort::default();
    let router = delegation_routes_for::<MockOracleDelegationsPort>().with_state(port);

    // Limited device refused with 401
    let limited = Principal::Device {
        device_id: "dev-lim".into(),
        scope: Scope::Limited,
    };
    let (status, _) = send_with_principal(
        &router,
        Method::GET,
        "/oracle/delegations",
        limited,
        None,
    )
    .await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);

    // Hand a delegation
    let (status, body) = send_with_principal(
        &router,
        Method::POST,
        "/oracle/delegations",
        Principal::Administrator,
        Some(r#"{"delegation_id":"del-1","session":"kai","request":"check logs"}"#),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["delegation"]["delegation_id"], "del-1");

    // List undelivered
    let (status, body) = send_with_principal(
        &router,
        Method::GET,
        "/oracle/delegations",
        Principal::Administrator,
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["delegations"].as_array().unwrap().len(), 1);

    // Ack valid vs missing
    let (status, body) = send_with_principal(
        &router,
        Method::POST,
        "/oracle/delegations/ack",
        Principal::Administrator,
        Some(r#"{"delegation_id":"del-1"}"#),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["ok"], true);

    let (status, _) = send_with_principal(
        &router,
        Method::POST,
        "/oracle/delegations/ack",
        Principal::Administrator,
        Some(r#"{"delegation_id":"del-missing"}"#),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);

    // Undelivered now 0, ?all=1 returns 1
    let (_, body) = send_with_principal(
        &router,
        Method::GET,
        "/oracle/delegations",
        Principal::Administrator,
        None,
    )
    .await;
    assert_eq!(body["delegations"].as_array().unwrap().len(), 0);
    let (_, body) = send_with_principal(
        &router,
        Method::GET,
        "/oracle/delegations?all=1",
        Principal::Administrator,
        None,
    )
    .await;
    assert_eq!(body["delegations"].as_array().unwrap().len(), 1);

    // Cancel by session
    let (status, body) = send_with_principal(
        &router,
        Method::POST,
        "/oracle/delegations/cancel",
        Principal::Administrator,
        Some(r#"{"session":"kai"}"#),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["cancelled_count"], 1);

    // Cancel missing id -> 404
    let (status, _) = send_with_principal(
        &router,
        Method::POST,
        "/oracle/delegations/cancel",
        Principal::Administrator,
        Some(r#"{"delegation_id":"del-404"}"#),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);

    // 503 failure
    let broken = MockOracleDelegationsPort {
        fail: Some("store unavailable".into()),
        ..Default::default()
    };
    let broken_router = delegation_routes_for::<MockOracleDelegationsPort>().with_state(broken);
    let (status, _) = send_with_principal(
        &broken_router,
        Method::GET,
        "/oracle/delegations",
        Principal::Administrator,
        None,
    )
    .await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);

    // Module off -> 404
    let empty: Router = Router::new();
    let (status, _) = send(&empty, Method::GET, "/oracle/delegations", None).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
}

// ---- 4. VoiceClipsPort mock & tests ---------------------------------------------------------

type AckLog = Vec<(String, Option<String>)>;

#[derive(Clone, Default)]
struct MockVoiceClipsPort {
    acks: Arc<Mutex<AckLog>>,
}

impl VoiceClipsPort for MockVoiceClipsPort {
    fn audio(&self, name: String, _headers: HeaderMap) -> BoxFuture<'_, Response> {
        Box::pin(async move {
            if name == "clip-1.mp3" {
                (StatusCode::OK, b"ID3AUDIO".to_vec()).into_response()
            } else {
                (StatusCode::NOT_FOUND, "not found").into_response()
            }
        })
    }

    fn clip_stream(&self, clip: Option<u64>, _headers: HeaderMap) -> BoxFuture<'_, Response> {
        Box::pin(async move {
            match clip {
                Some(7) => (StatusCode::OK, b"STREAM7".to_vec()).into_response(),
                _ => (StatusCode::NOT_FOUND, "no such clip").into_response(),
            }
        })
    }

    fn clip_complete(&self, clip: u64, _headers: HeaderMap) -> BoxFuture<'_, Response> {
        Box::pin(async move {
            if clip == 7 {
                (StatusCode::OK, b"COMPLETE7".to_vec()).into_response()
            } else {
                (StatusCode::NOT_FOUND, "not found").into_response()
            }
        })
    }

    fn ack(
        &self,
        _said: Map<String, Value>,
        status: String,
        _meant: Meant,
        _url: String,
        error: Option<String>,
    ) -> BoxFuture<'_, Result<Value, ApiError>> {
        Box::pin(async move {
            self.acks.lock().unwrap().push((status, error));
            Ok(json!({"ok": true, "updated": true}))
        })
    }

    fn recoverable(&self, session: String) -> BoxFuture<'_, Result<Value, ApiError>> {
        Box::pin(async move {
            Ok(json!({"events": [{"session": session, "clip_id": 7}]}))
        })
    }

    fn of_message(
        &self,
        session: String,
        message_id: String,
    ) -> BoxFuture<'_, Result<Value, ApiError>> {
        Box::pin(async move {
            if message_id == "missing" {
                return Err(ApiError::new(
                    StatusCode::NOT_FOUND,
                    "Retained audio is unavailable for this message",
                ));
            }
            Ok(json!({"events": [{"session": session, "message_id": message_id}]}))
        })
    }
}

#[tokio::test]
async fn voice_clips_port_guards_paths_validates_ack_and_isolates_when_off() {
    let port = MockVoiceClipsPort::default();
    let router = voice_clips_routes_for::<MockVoiceClipsPort>().with_state(port.clone());

    // /audio/ and traversal -> 403; nested slash -> 404
    let (status, _) = send(&router, Method::GET, "/audio/", None).await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    let (status, _) = send(&router, Method::GET, "/audio/..%2Fsecret", None).await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    let (status, _) = send(&router, Method::GET, "/audio/sub/clip.mp3", None).await;
    assert_eq!(status, StatusCode::NOT_FOUND);

    // Valid audio fetch
    let resp = router
        .clone()
        .oneshot(Request::builder().uri("/audio/clip-1.mp3").body(Body::empty()).unwrap())
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX).await.unwrap();
    assert_eq!(bytes.as_ref(), b"ID3AUDIO");

    // Clip stream & complete validation
    let (status, _) = send(&router, Method::GET, "/clips/notanint/stream", None).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    let (status, _) = send(&router, Method::GET, "/clips/7/stream", None).await;
    assert_eq!(status, StatusCode::OK);
    let (status, _) = send(&router, Method::GET, "/clips/-1/complete.mp3", None).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    let (status, _) = send(&router, Method::GET, "/clips/7/complete.mp3", None).await;
    assert_eq!(status, StatusCode::OK);

    // /clips/ack validation & success
    let (status, body) = send(&router, Method::POST, "/clips/ack", Some("{bad")).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(body["error"], "bad json");

    let (status, body) = send(
        &router,
        Method::POST,
        "/clips/ack",
        Some(r#"{"clip_id":7,"status":"invalid-status"}"#),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(body["error"], "bad status");

    let (status, body) = send(
        &router,
        Method::POST,
        "/clips/ack",
        Some(r#"{"clip_id":7,"status":"play-ok"}"#),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["updated"], true);
    assert_eq!(port.acks.lock().unwrap().len(), 1);

    // /clips/recoverable & /clips/message
    let (status, body) = send(&router, Method::GET, "/clips/recoverable?session=kai", None).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["events"][0]["session"], "kai");

    let (status, body) = send(&router, Method::GET, "/clips/message?session=kai", None).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(body["error"], "session and message_id required");

    let (status, body) = send(
        &router,
        Method::GET,
        "/clips/message?session=kai&message_id=m42",
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["events"][0]["message_id"], "m42");

    // Module off -> 404
    let empty: Router = Router::new();
    let (status, _) = send(&empty, Method::GET, "/clips/recoverable", None).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
}

// ---- 5. PushDevicesPort mock & tests --------------------------------------------------------

#[derive(Clone, Default)]
struct MockPushDevicesPort {
    tokens: Arc<Mutex<HashMap<String, String>>>,
    unauthenticated_host: bool,
}

impl PushDevicesPort for MockPushDevicesPort {
    fn push_register(
        &self,
        registration: PushRegistration,
    ) -> BoxFuture<'_, Result<Result<(), Refused>, ApiError>> {
        Box::pin(async move {
            let mut map = self.tokens.lock().unwrap();
            if let Some(existing_owner) = map.get(&registration.token)
                && !existing_owner.is_empty()
                && *existing_owner != registration.owner
            {
                return Ok(Err(Refused::OwnedElsewhere));
            }
            map.insert(registration.token, registration.owner);
            Ok(Ok(()))
        })
    }

    fn matching_active_tokens(&self, prefix: String) -> BoxFuture<'_, Vec<String>> {
        Box::pin(async move {
            self.tokens
                .lock()
                .unwrap()
                .keys()
                .filter(|t| t.starts_with(&prefix))
                .cloned()
                .collect()
        })
    }

    fn push_disable(
        &self,
        token: String,
        _device: String,
        owner: Option<String>,
    ) -> BoxFuture<'_, Result<Result<usize, Refused>, ApiError>> {
        Box::pin(async move {
            let mut map = self.tokens.lock().unwrap();
            if let Some(existing) = map.get(&token)
                && owner.as_ref().is_none_or(|o| o == existing)
            {
                map.remove(&token);
                return Ok(Ok(1));
            }
            Ok(Ok(0))
        })
    }

    fn list_tokens(&self, owner: Option<String>) -> BoxFuture<'_, Vec<Value>> {
        Box::pin(async move {
            self.tokens
                .lock()
                .unwrap()
                .iter()
                .filter(|(_, o)| owner.as_ref().is_none_or(|want| want == *o))
                .map(|(tok, o)| json!({"token_prefix": &tok[..tok.len().min(8)], "owner": o}))
                .collect()
        })
    }

    fn desktop_presence_requires_auth(&self) -> bool {
        self.unauthenticated_host
    }

    fn update_desktop_presence(
        &self,
        _reporter: String,
        _instance_id: Value,
        _sequence: Value,
        active: Value,
        _sent_at_ms: Value,
    ) -> BoxFuture<'_, Result<bool, ApiError>> {
        Box::pin(async move { Ok(active.as_bool().unwrap_or(false)) })
    }
}

#[tokio::test]
async fn push_devices_port_registration_conflicts_prefix_unregister_and_presence() {
    let port = MockPushDevicesPort::default();
    let router = push_routes_for::<MockPushDevicesPort>().with_state(port);

    // Missing token -> 400
    let (status, body) = send_with_principal(
        &router,
        Method::POST,
        "/devices",
        Principal::Administrator,
        Some(r#"{"platform":"ios"}"#),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(body["error"], "token required");

    // Register token owned by dev-1
    let dev1 = Principal::Device {
        device_id: "dev-1".into(),
        scope: Scope::Full,
    };
    let dev2 = Principal::Device {
        device_id: "dev-2".into(),
        scope: Scope::Full,
    };
    let (status, body) = send_with_principal(
        &router,
        Method::POST,
        "/devices",
        dev1.clone(),
        Some(r#"{"token":"abcdef1234567890_one","platform":"ios"}"#),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["ok"], true);

    // Different device registering same token -> 409 conflict
    let (status, body) = send_with_principal(
        &router,
        Method::POST,
        "/devices",
        dev2,
        Some(r#"{"token":"abcdef1234567890_one","platform":"ios"}"#),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert_eq!(body["error"], "device_token_owned_elsewhere");

    // Register second token sharing 16-char prefix for ambiguity check
    let (status, _) = send_with_principal(
        &router,
        Method::POST,
        "/devices",
        dev1.clone(),
        Some(r#"{"token":"abcdef1234567890_two","platform":"ios"}"#),
    )
    .await;
    assert_eq!(status, StatusCode::OK);

    // Limited device blocked from GET /devices/push-tokens -> 403
    let limited = Principal::Device {
        device_id: "dev-lim".into(),
        scope: Scope::Limited,
    };
    let (status, _) = send_with_principal(
        &router,
        Method::GET,
        "/devices/push-tokens",
        limited,
        None,
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN);

    // Admin sees both tokens
    let (status, body) = send_with_principal(
        &router,
        Method::GET,
        "/devices/push-tokens",
        Principal::Administrator,
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["tokens"].as_array().unwrap().len(), 2);

    // Short prefix -> 400
    let (status, body) = send_with_principal(
        &router,
        Method::DELETE,
        "/devices",
        Principal::Administrator,
        Some(r#"{"token_prefix":"abcdef"}"#),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(body["error"], "token_prefix_too_short");

    // Ambiguous prefix -> 409
    let (status, body) = send_with_principal(
        &router,
        Method::DELETE,
        "/devices",
        Principal::Administrator,
        Some(r#"{"token_prefix":"abcdef1234567890"}"#),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert_eq!(body["error"], "token_prefix_ambiguous");

    // Exact prefix -> 200 disabled 1
    let (status, body) = send_with_principal(
        &router,
        Method::DELETE,
        "/devices",
        Principal::Administrator,
        Some(r#"{"token_prefix":"abcdef1234567890_one"}"#),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["disabled"], 1);

    // Desktop presence accepted
    let (status, body) = send_with_principal(
        &router,
        Method::POST,
        "/desktop-presence",
        Principal::Administrator,
        Some(r#"{"instance_id":"d1","sequence":1,"active":true,"sent_at_ms":1000}"#),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["accepted"], true);

    // Unauthenticated host refuses desktop presence -> 401
    let unauth_port = MockPushDevicesPort {
        unauthenticated_host: true,
        ..Default::default()
    };
    let unauth_router = push_routes_for::<MockPushDevicesPort>().with_state(unauth_port);
    let (status, _) = send_with_principal(
        &unauth_router,
        Method::POST,
        "/desktop-presence",
        Principal::Administrator,
        Some(r#"{"active":true}"#),
    )
    .await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);

    // Module off -> 404
    let empty: Router = Router::new();
    let (status, _) = send(&empty, Method::GET, "/devices/push-tokens", None).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
}
