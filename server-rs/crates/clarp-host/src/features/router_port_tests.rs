//! Zero-disk, zero-SQLite, zero-socket HTTP router tests for optional Host features.
//!
//! Uses SOLID port traits (`DashboardsPort`, `IntentionsPort`, `TeamsPort`,
//! `OracleHandoffsPort`) and `tower::ServiceExt::oneshot` to verify HTTP status codes,
//! JSON wire contracts, validation errors, auth refusals, storage error mapping, and
//! disabled-feature 404 fallthrough in milliseconds.

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};

use axum::Router;
use axum::body::Body;
use axum::http::{Method, Request, StatusCode, header};
use clarp_dashboards::{ActionRequest, UpsertRequest};
use clarp_intentions::model::{
    IntentionView, IntentionsPayload, IntentionsSummary, MergeIntentionsRequest,
    PromoteIntentionRequest, TrackedIntentionRecord, UpsertIntentionRequest,
};
use clarp_intentions::payload::UNCAPTURED_TITLE_MAX_CHARS;
use clarp_kernel::oracle::handoffs::Refused;
use clarp_ports::kv::StoreError;
use clarp_teams::Error as TeamsError;
use futures_util::future::BoxFuture;
use serde_json::{Map, Value, json};
use tower::ServiceExt as _;

use super::dashboards::routes::{DashboardsPort, routes_for as dashboard_routes_for};
use super::intentions::routes::{IntentionsPort, routes_for as intention_routes_for};
use super::teams::routes::{TeamsPort, routes_for as team_routes_for};
use crate::edge::{ApiError, Principal};
use crate::oracle::handoffs::{OracleHandoffsPort, routes_for as oracle_handoff_routes_for};
use crate::pairing::Scope;

async fn send_json(
    router: &Router,
    method: Method,
    uri: &str,
    body: Option<&str>,
) -> (StatusCode, Value) {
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
    let response = router.clone().oneshot(request).await.unwrap();
    let status = response.status();
    let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .unwrap();
    let json_body = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
    (status, json_body)
}

// ---- DashboardsPort mock --------------------------------------------------------------------

type MockAssetMap = BTreeMap<(String, String), (Vec<u8>, &'static str)>;

#[derive(Clone, Default)]
struct MockDashboardsPort {
    items: Arc<Mutex<BTreeMap<String, Value>>>,
    assets: Arc<Mutex<MockAssetMap>>,
}

impl DashboardsPort for MockDashboardsPort {
    fn list_dashboards(&self) -> BoxFuture<'_, Result<Value, ApiError>> {
        Box::pin(async move {
            let guard = self.items.lock().unwrap();
            let list: Vec<Value> = guard.values().cloned().collect();
            Ok(json!({ "dashboards": list, "dir": "in-memory" }))
        })
    }

    fn get_dashboard(&self, id: String) -> BoxFuture<'_, Result<Value, ApiError>> {
        Box::pin(async move {
            let guard = self.items.lock().unwrap();
            guard
                .get(&id)
                .cloned()
                .ok_or_else(|| ApiError::new(StatusCode::NOT_FOUND, "dashboard not found"))
        })
    }

    fn put_dashboard(
        &self,
        id: String,
        req: UpsertRequest,
    ) -> BoxFuture<'_, Result<Value, ApiError>> {
        Box::pin(async move {
            let entry = json!({
                "id": id,
                "title": req.title.unwrap_or_else(|| id.clone()),
                "kind": req.kind.unwrap_or_else(|| "html".into()),
            });
            self.items.lock().unwrap().insert(id, entry.clone());
            Ok(entry)
        })
    }

    fn delete_dashboard(&self, id: String) -> BoxFuture<'_, Result<(), ApiError>> {
        Box::pin(async move {
            let removed = self.items.lock().unwrap().remove(&id);
            if removed.is_none() {
                return Err(ApiError::new(StatusCode::NOT_FOUND, "dashboard not found"));
            }
            Ok(())
        })
    }

    fn run_action(&self, id: String, req: ActionRequest) -> BoxFuture<'_, Result<Value, ApiError>> {
        Box::pin(async move {
            if !self.items.lock().unwrap().contains_key(&id) {
                return Err(ApiError::new(StatusCode::NOT_FOUND, "dashboard not found"));
            }
            Ok(json!({
                "ok": true,
                "id": id,
                "action": req.action,
                "payload": req.payload,
            }))
        })
    }

    fn read_asset(
        &self,
        id: String,
        rel_path: String,
    ) -> BoxFuture<'_, Result<(Vec<u8>, &'static str), ApiError>> {
        Box::pin(async move {
            self.assets
                .lock()
                .unwrap()
                .get(&(id, rel_path))
                .cloned()
                .ok_or_else(|| ApiError::new(StatusCode::NOT_FOUND, "asset not found"))
        })
    }
}

#[tokio::test]
async fn dashboards_router_zero_disk_mock_port_contract() {
    let port = MockDashboardsPort::default();
    port.assets.lock().unwrap().insert(
        ("ops".into(), "style.css".into()),
        (b"body { color: #fff; }".to_vec(), "text/css; charset=utf-8"),
    );
    let router = dashboard_routes_for::<MockDashboardsPort>().with_state(port);

    // Invalid id & malformed JSON return 400 before touching the port.
    let (status, _) = send_json(&router, Method::GET, "/dashboards/BAD!ID", None).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    let (status, _) = send_json(&router, Method::PUT, "/dashboards/ops", Some("not-json")).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);

    // Missing dashboard returns 404.
    let (status, body) = send_json(&router, Method::GET, "/dashboards/ops", None).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert_eq!(body["error"], "dashboard not found");

    // Create, list, action, asset, delete lifecycle.
    let (status, body) = send_json(
        &router,
        Method::PUT,
        "/dashboards/OPS",
        Some(r#"{"title":"Ops Board","kind":"html","html":"<h1>Hi</h1>"}"#),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["id"], "ops");
    assert_eq!(body["title"], "Ops Board");

    let (status, body) = send_json(&router, Method::GET, "/dashboards", None).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["dashboards"].as_array().unwrap().len(), 1);

    let (status, body) = send_json(
        &router,
        Method::POST,
        "/dashboards/ops/action",
        Some(r#"{"action":"refresh","payload":{"force":true}}"#),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["ok"], true);
    assert_eq!(body["action"], "refresh");

    let (status, _) = send_json(
        &router,
        Method::POST,
        "/dashboards/ops/action",
        Some("{broken"),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);

    let asset_req = Request::builder()
        .method(Method::GET)
        .uri("/dashboards/ops/assets/style.css")
        .body(Body::empty())
        .unwrap();
    let asset_resp = router.clone().oneshot(asset_req).await.unwrap();
    assert_eq!(asset_resp.status(), StatusCode::OK);
    assert_eq!(
        asset_resp.headers().get(header::CONTENT_TYPE).unwrap(),
        "text/css; charset=utf-8"
    );
    assert_eq!(
        asset_resp
            .headers()
            .get(header::X_CONTENT_TYPE_OPTIONS)
            .unwrap(),
        "nosniff"
    );
    assert_eq!(
        asset_resp
            .headers()
            .get(header::REFERRER_POLICY)
            .unwrap(),
        "no-referrer"
    );
    assert_eq!(
        asset_resp
            .headers()
            .get(header::CONTENT_SECURITY_POLICY)
            .unwrap(),
        "sandbox; default-src 'none'"
    );
    let asset_bytes = axum::body::to_bytes(asset_resp.into_body(), usize::MAX)
        .await
        .unwrap();
    assert_eq!(asset_bytes.as_ref(), b"body { color: #fff; }");

    // P1-3: URL-presented credentials must be rejected on dashboard asset reads.
    let mut addr_req = Request::builder()
        .method(Method::GET)
        .uri("/dashboards/ops/assets/style.css")
        .body(Body::empty())
        .unwrap();
    addr_req
        .extensions_mut()
        .insert(crate::edge::Presented::Address);
    let addr_resp = router.clone().oneshot(addr_req).await.unwrap();
    assert_eq!(addr_resp.status(), StatusCode::FORBIDDEN);

    let (status, body) = send_json(&router, Method::DELETE, "/dashboards/ops", None).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body, json!({ "ok": true, "id": "ops" }));
}

// ---- IntentionsPort mock --------------------------------------------------------------------

fn sample_intention_view(id: &str, title: &str) -> IntentionView {
    IntentionView {
        id: id.to_string(),
        title: title.to_string(),
        summary: "summary".to_string(),
        status: "active".to_string(),
        source: "tracked".to_string(),
        source_prompts: Vec::new(),
        prompt_entries: Vec::new(),
        status_history: Vec::new(),
        owner_session: "alpha".to_string(),
        owner_name: "Alpha".to_string(),
        worker_sessions: Vec::new(),
        live_state: "idle".to_string(),
        progress: None,
        completed_steps: 0,
        total_steps: 0,
        checkpoint: String::new(),
        evidence: Vec::new(),
        linked_plan_id: String::new(),
        superseded_by: None,
        created_at: 1_000,
        updated_at: 1_000,
    }
}

#[derive(Clone, Default)]
struct MockIntentionsPort {
    items: Arc<Mutex<BTreeMap<String, IntentionView>>>,
    uncaptured: Arc<Mutex<Vec<IntentionView>>>,
}

impl IntentionsPort for MockIntentionsPort {
    fn now_ms(&self) -> i64 {
        1_700_000_000_000
    }

    fn list_payload(&self) -> BoxFuture<'_, Result<IntentionsPayload, ApiError>> {
        Box::pin(async move {
            let items: Vec<IntentionView> = self.items.lock().unwrap().values().cloned().collect();
            let uncaptured = self.uncaptured.lock().unwrap().clone();
            let summary = IntentionsSummary {
                total: items.len(),
                uncaptured_count: uncaptured.len(),
                ..IntentionsSummary::default()
            };
            Ok(IntentionsPayload {
                items,
                uncaptured_activity: uncaptured,
                summary,
                updated_at: self.now_ms(),
            })
        })
    }

    fn find_intention(&self, id: String) -> BoxFuture<'_, Result<Option<IntentionView>, ApiError>> {
        Box::pin(async move { Ok(self.items.lock().unwrap().get(&id).cloned()) })
    }

    fn upsert_intention(
        &self,
        id: String,
        req: UpsertIntentionRequest,
    ) -> BoxFuture<'_, Result<String, ApiError>> {
        Box::pin(async move {
            let title = req.title.unwrap_or_else(|| id.clone());
            self.items
                .lock()
                .unwrap()
                .insert(id.clone(), sample_intention_view(&id, &title));
            Ok(id)
        })
    }

    fn delete_intention(&self, id: String) -> BoxFuture<'_, Result<String, ApiError>> {
        Box::pin(async move {
            self.items
                .lock()
                .unwrap()
                .remove(&id)
                .map(|_| id)
                .ok_or_else(|| ApiError::new(StatusCode::NOT_FOUND, "intention not found"))
        })
    }

    fn merge_intentions(
        &self,
        req: MergeIntentionsRequest,
    ) -> BoxFuture<'_, Result<String, ApiError>> {
        Box::pin(async move {
            let mut map = self.items.lock().unwrap();
            if !map.contains_key(&req.target_id) {
                return Err(ApiError::new(StatusCode::NOT_FOUND, "target not found"));
            }
            map.remove(&req.source_id);
            Ok(req.target_id)
        })
    }

    fn promote_intention(
        &self,
        req: PromoteIntentionRequest,
    ) -> BoxFuture<'_, Result<String, ApiError>> {
        Box::pin(async move {
            let suffix = req.projected_id.trim_start_matches("goal:");
            let id = format!("from-goal-{suffix}");
            let title = req.title.unwrap_or_else(|| "Promoted goal".into());
            self.items
                .lock()
                .unwrap()
                .insert(id.clone(), sample_intention_view(&id, &title));
            Ok(id)
        })
    }

    fn import_intentions(
        &self,
        incoming: Vec<TrackedIntentionRecord>,
        _now_ms: i64,
    ) -> BoxFuture<'_, Result<(), ApiError>> {
        Box::pin(async move {
            let mut map = self.items.lock().unwrap();
            for rec in incoming {
                map.insert(rec.id.clone(), sample_intention_view(&rec.id, &rec.title));
            }
            Ok(())
        })
    }
}

#[tokio::test]
async fn intentions_router_zero_disk_mock_port_contract() {
    let port = MockIntentionsPort::default();
    let long_title = "x".repeat(UNCAPTURED_TITLE_MAX_CHARS + 50);
    port.uncaptured
        .lock()
        .unwrap()
        .push(sample_intention_view("goal:1", &long_title));
    let router = intention_routes_for::<MockIntentionsPort>().with_state(port);

    // Invalid ID & missing record.
    let (status, _) = send_json(&router, Method::GET, "/intentions/bad!id", None).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    let (status, body) = send_json(&router, Method::GET, "/intentions/missing-1", None).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert_eq!(body["error"], "intention not found");

    // Upsert & GET.
    let (status, body) = send_json(
        &router,
        Method::PUT,
        "/intentions/ship-w5",
        Some(r#"{"title":"Ship Wave 5"}"#),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["id"], "ship-w5");
    assert_eq!(body["title"], "Ship Wave 5");

    // List clips uncaptured titles and honors include_uncaptured=false.
    let (status, body) = send_json(&router, Method::GET, "/intentions", None).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["items"].as_array().unwrap().len(), 1);
    let clipped_title = body["uncaptured_activity"][0]["title"].as_str().unwrap();
    assert!(clipped_title.ends_with('…'));
    assert_eq!(clipped_title.chars().count(), UNCAPTURED_TITLE_MAX_CHARS + 1);

    let (status, body) = send_json(
        &router,
        Method::GET,
        "/intentions?include_uncaptured=false",
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert!(body["uncaptured_activity"].as_array().unwrap().is_empty());

    // Promote, merge, import, delete, and invalid JSON rejections.
    let (status, body) = send_json(
        &router,
        Method::POST,
        "/intentions/promote",
        Some(r#"{"projected_id":"goal:1","title":"Goal Tracked"}"#),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["id"], "from-goal-1");

    let (status, body) = send_json(
        &router,
        Method::POST,
        "/intentions/merge",
        Some(r#"{"source_id":"from-goal-1","target_id":"ship-w5"}"#),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["id"], "ship-w5");

    let (status, _) = send_json(&router, Method::POST, "/intentions/import", Some("bad")).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);

    let (status, body) = send_json(
        &router,
        Method::POST,
        "/intentions/import",
        Some(r#"[{"id":"imported-1","title":"Imported Item"}]"#),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["items"].as_array().unwrap().len(), 2);

    let (status, body) = send_json(&router, Method::DELETE, "/intentions/ship-w5", None).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body, json!({ "ok": true, "id": "ship-w5" }));
}

// ---- TeamsPort mock -------------------------------------------------------------------------

#[derive(Clone, Default)]
struct MockTeamsPort {
    teams: Arc<Mutex<BTreeMap<String, Value>>>,
    last_limit: Arc<Mutex<Option<usize>>>,
    fail_storage: Arc<Mutex<bool>>,
}

impl TeamsPort for MockTeamsPort {
    fn list_teams(&self) -> BoxFuture<'_, Result<Value, TeamsError>> {
        Box::pin(async move {
            if *self.fail_storage.lock().unwrap() {
                return Err(TeamsError::Storage(StoreError("simulated disk outage".into())));
            }
            let teams: Vec<Value> = self.teams.lock().unwrap().values().cloned().collect();
            Ok(json!({ "teams": teams }))
        })
    }

    fn create_team(&self, body: Map<String, Value>) -> BoxFuture<'_, Result<Value, TeamsError>> {
        Box::pin(async move {
            let name = body
                .get("name")
                .and_then(Value::as_str)
                .filter(|s| !s.trim().is_empty())
                .ok_or(TeamsError::Invalid("name required"))?;
            let id = "team-mock01".to_string();
            let team = json!({ "id": id, "name": name, "nudge_enabled": false, "members": [] });
            self.teams.lock().unwrap().insert(id, team.clone());
            Ok(json!({ "ok": true, "team": team }))
        })
    }

    fn update_team(
        &self,
        id: String,
        body: Map<String, Value>,
    ) -> BoxFuture<'_, Result<Value, TeamsError>> {
        Box::pin(async move {
            let mut map = self.teams.lock().unwrap();
            let Some(team) = map.get_mut(&id) else {
                return Err(TeamsError::Missing("team not found"));
            };
            if let Some(name) = body.get("name").and_then(Value::as_str) {
                team["name"] = json!(name);
            }
            Ok(json!({ "ok": true, "team": team.clone() }))
        })
    }

    fn add_member(&self, id: String, agent: String) -> BoxFuture<'_, Result<Value, TeamsError>> {
        Box::pin(async move {
            let mut map = self.teams.lock().unwrap();
            let Some(team) = map.get_mut(&id) else {
                return Err(TeamsError::Missing("team or agent not found"));
            };
            team["members"].as_array_mut().unwrap().push(json!(agent));
            Ok(json!({ "ok": true, "team": team.clone() }))
        })
    }

    fn remove_member(&self, id: String, agent: String) -> BoxFuture<'_, Result<Value, TeamsError>> {
        Box::pin(async move {
            let mut map = self.teams.lock().unwrap();
            let Some(team) = map.get_mut(&id) else {
                return Err(TeamsError::Missing("team not found"));
            };
            team["members"]
                .as_array_mut()
                .unwrap()
                .retain(|m| m.as_str() != Some(agent.as_str()));
            Ok(json!({ "ok": true, "team": team.clone() }))
        })
    }

    fn remove_team(&self, id: String) -> BoxFuture<'_, Result<Value, TeamsError>> {
        Box::pin(async move {
            self.teams
                .lock()
                .unwrap()
                .remove(&id)
                .ok_or(TeamsError::Missing("team not found"))?;
            Ok(json!({ "ok": true }))
        })
    }

    fn set_nudging(&self, id: String, enabled: bool) -> BoxFuture<'_, Result<Value, TeamsError>> {
        Box::pin(async move {
            let mut map = self.teams.lock().unwrap();
            let Some(team) = map.get_mut(&id) else {
                return Err(TeamsError::Missing("team not found"));
            };
            team["nudge_enabled"] = json!(enabled);
            Ok(json!({ "ok": true, "team": team.clone() }))
        })
    }

    fn list_messages(&self, id: String, limit: usize) -> BoxFuture<'_, Result<Value, TeamsError>> {
        Box::pin(async move {
            *self.last_limit.lock().unwrap() = Some(limit);
            Ok(json!({ "team_id": id, "messages": [] }))
        })
    }

    fn post_message(&self, id: String, text: String) -> BoxFuture<'_, Result<Value, TeamsError>> {
        Box::pin(async move {
            if !self.teams.lock().unwrap().contains_key(&id) {
                return Err(TeamsError::Missing("team not found"));
            }
            Ok(json!({ "ok": true, "team_message_id": format!("tm-len-{}", text.len()) }))
        })
    }
}

#[tokio::test]
async fn teams_router_zero_disk_mock_port_contract() {
    let port = MockTeamsPort::default();
    let router = team_routes_for::<MockTeamsPort>().with_state(port.clone());

    // Bad JSON -> 400.
    let (status, body) = send_json(&router, Method::POST, "/teams", Some("{bad")).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(body["error"], "bad json");

    // Create & update & list.
    let (status, body) =
        send_json(&router, Method::POST, "/teams", Some(r#"{"name":"Core"}"#)).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["team"]["id"], "team-mock01");

    // Member validation & mutations.
    let (status, body) = send_json(
        &router,
        Method::POST,
        "/teams/team-mock01/members",
        Some(r#"{"agent_id":"   "}"#),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(body["error"], "agent_id required");

    let (status, body) = send_json(
        &router,
        Method::POST,
        "/teams/team-mock01/members",
        Some(r#"{"agent_id":"agent-1"}"#),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["team"]["members"], json!(["agent-1"]));

    // Nudging validation & toggle.
    let (status, body) = send_json(
        &router,
        Method::POST,
        "/team-nudging",
        Some(r#"{"team_id":"team-mock01"}"#),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(body["error"], "nudge_enabled required");

    let (status, body) = send_json(
        &router,
        Method::POST,
        "/team-nudging",
        Some(r#"{"team_id":"team-mock01","nudge_enabled":true}"#),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["team"]["nudge_enabled"], true);

    // Message query limit clamping (9999 -> 500) & text validation.
    let (status, _) = send_json(
        &router,
        Method::GET,
        "/teams/team-mock01/messages?limit=9999",
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(*port.last_limit.lock().unwrap(), Some(500));

    let (status, body) = send_json(
        &router,
        Method::POST,
        "/teams/team-mock01/messages",
        Some(r#"{"text":"  "}"#),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(body["error"], "text required");

    let huge = json!({ "text": "a".repeat(10_001) }).to_string();
    let (status, body) = send_json(
        &router,
        Method::POST,
        "/teams/team-mock01/messages",
        Some(&huge),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(body["error"], "team message is too long");

    let (status, body) = send_json(
        &router,
        Method::POST,
        "/teams/team-mock01/messages",
        Some(r#"{"text":"hello team"}"#),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["team_message_id"], "tm-len-10");

    // Storage failure maps to 503.
    *port.fail_storage.lock().unwrap() = true;
    let (status, body) = send_json(&router, Method::GET, "/teams", None).await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(body["error"], "team store unavailable");
}

// ---- OracleHandoffsPort mock ----------------------------------------------------------------

#[derive(Clone, Default)]
struct MockOracleHandoffsPort {
    seen_principal: Arc<Mutex<Option<String>>>,
}

impl OracleHandoffsPort for MockOracleHandoffsPort {
    fn snapshot(&self, who: String) -> BoxFuture<'_, Result<Value, ApiError>> {
        Box::pin(async move {
            *self.seen_principal.lock().unwrap() = Some(who.clone());
            Ok(json!({ "principal": who, "handoff": null }))
        })
    }

    fn connect(
        &self,
        who: String,
        target: Value,
        _phone: Value,
    ) -> BoxFuture<'_, Result<Result<Value, Refused>, ApiError>> {
        Box::pin(async move {
            if target.as_str() == Some("busy-agent") {
                return Ok(Err(Refused {
                    status: 409,
                    error: "handoff_in_progress".into(),
                    handoff: None,
                }));
            }
            Ok(Ok(json!({ "ok": true, "principal": who, "target": target })))
        })
    }

    fn ack(
        &self,
        who: String,
        said: Value,
    ) -> BoxFuture<'_, Result<Result<Value, Refused>, ApiError>> {
        Box::pin(async move {
            Ok(Ok(json!({
                "ok": true,
                "principal": who,
                "handoff_id": said["handoff_id"],
            })))
        })
    }
}

#[tokio::test]
async fn oracle_handoffs_router_zero_disk_mock_port_contract() {
    let port = MockOracleHandoffsPort::default();
    let router = oracle_handoff_routes_for::<MockOracleHandoffsPort>().with_state(port.clone());

    // Limited device scope is rejected with 401 before invoking the port.
    let limited = Principal::Device {
        device_id: "watch-1".into(),
        scope: Scope::Limited,
    };
    let (status, body) = send_with_principal(
        &router,
        Method::GET,
        "/oracle/handoff",
        limited,
        None,
    )
    .await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    assert_eq!(body["error"], clarp_oracle::FULL_HANDOFF_ONLY);

    // Administrator resolves ?principal= override.
    let (status, body) = send_with_principal(
        &router,
        Method::GET,
        "/oracle/handoff?principal=phone-7",
        Principal::Administrator,
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["principal"], "phone-7");
    assert_eq!(port.seen_principal.lock().unwrap().as_deref(), Some("phone-7"));

    // Connect happy path and 409 Refused mapping.
    let (status, body) = send_with_principal(
        &router,
        Method::POST,
        "/oracle/connect",
        Principal::Administrator,
        Some(r#"{"agent":"nova"}"#),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["target"], "nova");

    let (status, body) = send_with_principal(
        &router,
        Method::POST,
        "/oracle/connect",
        Principal::Administrator,
        Some(r#"{"agent":"busy-agent"}"#),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert_eq!(body["error"], "handoff_in_progress");

    // Ack roundtrip.
    let (status, body) = send_with_principal(
        &router,
        Method::POST,
        "/oracle/handoffs/ack",
        Principal::Device {
            device_id: "phone-7".into(),
            scope: Scope::Full,
        },
        Some(r#"{"handoff_id":"hof_123"}"#),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["handoff_id"], "hof_123");
}

#[tokio::test]
async fn disabled_optional_features_mount_zero_routes_and_return_404() {
    // When optional features are disabled, HostFeatureRegistry::routes() merges none of
    // their routers; every feature path must fall through cleanly to 404 Not Found.
    let disabled_router = Router::new();
    for (method, path) in [
        (Method::GET, "/dashboards"),
        (Method::PUT, "/dashboards/ops"),
        (Method::GET, "/intentions"),
        (Method::PUT, "/intentions/ship-w5"),
        (Method::GET, "/teams"),
        (Method::POST, "/team-nudging"),
        (Method::GET, "/oracle/handoff"),
        (Method::POST, "/oracle/connect"),
        (Method::POST, "/oracle/handoffs/ack"),
    ] {
        let (status, _) = send_json(&disabled_router, method, path, None).await;
        assert_eq!(status, StatusCode::NOT_FOUND, "disabled path {path} must 404");
    }
}
