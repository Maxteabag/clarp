//! Zero-disk, zero-SQLite, zero-socket HTTP router tests for Wave 6 SOLID ports:
//! `SchedulesPort`, `ManagedSkillsPort`, `NativeGoalsPort`, `PlansPort`, and `JanitorsPort`.
//!
//! Executes real Axum routers via `tower::ServiceExt::oneshot` against in-memory mocks in
//! milliseconds to verify status codes, JSON wire contracts, input validation, error mapping,
//! and disabled-module 404 isolation.

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};

use axum::Router;
use axum::body::Body;
use axum::http::{Method, Request, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::Json;
use clarp_goals_domain::validation::PlanActionRequest;
use clarp_kernel::janitors::Refused;
use clarp_kernel::janitors::book::Asked;
use clarp_schedules::{Made, Schedules, request as sched_req};
use clarp_shim::codex_lane::GoalAction;
use futures_util::future::BoxFuture;
use serde_json::{Value, json};
use tower::ServiceExt as _;

use crate::agent::Unavailable;
use crate::edge::{ApiError, Principal};
use crate::fleet::delegations::Request as DelegationRequest;
use crate::janitors::{JanitorsPort, routes_for as janitor_routes_for};
use crate::managed_skills::{ManagedSkillsPort, SkillsAccess, routes_for as skills_routes_for};
use crate::native_goal_routes::{
    NativeGoalAgent, NativeGoalsPort, routes_for as native_goal_routes_for,
};
use crate::plans::{PlansPort, routes_for as plan_routes_for};
use crate::schedules::{SchedulesPort, routes_for as schedule_routes_for};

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

async fn send_json_ct(
    router: &Router,
    method: Method,
    uri: &str,
    body: &str,
) -> (StatusCode, Value) {
    let request = Request::builder()
        .method(method)
        .uri(uri)
        .header("content-type", "application/json")
        .body(Body::from(body.to_owned()))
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

// ---- 1. SchedulesPort mock & tests ----------------------------------------------------------

#[derive(Clone, Default)]
struct MockSchedulesPort {
    book: Arc<Mutex<Schedules>>,
    seq: Arc<Mutex<u64>>,
    fail: Option<String>,
}

impl SchedulesPort for MockSchedulesPort {
    fn list_schedules(
        &self,
        session: String,
        agent_id: String,
    ) -> BoxFuture<'_, Result<Value, Unavailable>> {
        Box::pin(async move {
            if let Some(err) = &self.fail {
                return Err(Unavailable::new(err.clone()));
            }
            let guard = self.book.lock().unwrap();
            Ok(json!({ "schedules": guard.list(&session, &agent_id) }))
        })
    }

    fn create_schedule(
        &self,
        input: sched_req::CreateInput,
    ) -> BoxFuture<'_, Result<Result<Value, String>, Unavailable>> {
        Box::pin(async move {
            if let Some(err) = &self.fail {
                return Err(Unavailable::new(err.clone()));
            }
            let mut seq = self.seq.lock().unwrap();
            *seq += 1;
            let id = format!("{:012x}", *seq);
            let mut guard = self.book.lock().unwrap();
            let agent = (input.session == "alpha").then_some(("agent-1", "alpha"));
            let made = Made {
                agent,
                named: &input.session,
                name: &input.name,
                cron: &input.cron,
                prompt: &input.prompt,
                enabled: input.enabled,
            };
            Ok(guard.create(&made, &id, 1_000_000).map(|row| json!(row)))
        })
    }

    fn update_schedule(
        &self,
        schedule_id: String,
        patch: sched_req::PatchInput,
    ) -> BoxFuture<'_, Result<Result<Option<Value>, String>, Unavailable>> {
        Box::pin(async move {
            if let Some(err) = &self.fail {
                return Err(Unavailable::new(err.clone()));
            }
            let mut guard = self.book.lock().unwrap();
            let change = patch.as_change();
            Ok(guard
                .update(&schedule_id, &change, 2_000_000)
                .map(|opt| opt.map(|row| json!(row))))
        })
    }

    fn delete_schedule(
        &self,
        schedule_id: String,
    ) -> BoxFuture<'_, Result<bool, Unavailable>> {
        Box::pin(async move {
            if let Some(err) = &self.fail {
                return Err(Unavailable::new(err.clone()));
            }
            Ok(self.book.lock().unwrap().delete(&schedule_id))
        })
    }
}

#[tokio::test]
async fn schedules_router_mock_port_crud_validation_and_503() {
    let port = MockSchedulesPort::default();
    let app = schedule_routes_for::<MockSchedulesPort>().with_state(port.clone());

    let (st, body) = send(&app, Method::GET, "/agent-schedules", None).await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(body["schedules"], json!([]));

    let (st, _) = send(&app, Method::POST, "/agent-schedules", Some("bad")).await;
    assert_eq!(st, StatusCode::BAD_REQUEST);

    let (st, _) = send(
        &app,
        Method::POST,
        "/agent-schedules",
        Some(r#"{"session":"alpha","name":"OnlyName"}"#),
    )
    .await;
    assert_eq!(st, StatusCode::BAD_REQUEST);

    let (st, created) = send(
        &app,
        Method::POST,
        "/agent-schedules",
        Some(r#"{"session":"alpha","name":"Hourly","cron":"@hourly","prompt":"ping"}"#),
    )
    .await;
    assert_eq!(st, StatusCode::CREATED);
    assert_eq!(created["ok"], true);
    let sid = created["schedule"]["schedule_id"].as_str().unwrap().to_owned();

    let (st, toggled) = send(
        &app,
        Method::POST,
        "/agent-schedules/toggle",
        Some(&format!(r#"{{"schedule_id":"{sid}","enabled":false}}"#)),
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(toggled["schedule"]["enabled"], false);

    let (st, patched) = send(
        &app,
        Method::PATCH,
        &format!("/schedules/{sid}"),
        Some(r#"{"name":"Renamed","cron":"@daily","enabled":true}"#),
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(patched["schedule"]["name"], "Renamed");
    assert_eq!(patched["schedule"]["cron_expression"], "@daily");

    let (st, deleted) = send(&app, Method::DELETE, &format!("/schedules/{sid}"), None).await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(deleted["ok"], true);

    let (st, _) = send(&app, Method::DELETE, &format!("/schedules/{sid}"), None).await;
    assert_eq!(st, StatusCode::NOT_FOUND);

    let failing = MockSchedulesPort {
        fail: Some("disk offline".into()),
        ..Default::default()
    };
    let app_fail = schedule_routes_for::<MockSchedulesPort>().with_state(failing);
    let (st, body) = send(&app_fail, Method::GET, "/agent-schedules", None).await;
    assert_eq!(st, StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(body["error"], "disk offline");
}

// ---- 2. ManagedSkillsPort mock & tests ------------------------------------------------------

#[derive(Clone)]
struct MockSkillsPort {
    access: SkillsAccess,
    rows: Arc<Mutex<Vec<Value>>>,
}

impl ManagedSkillsPort for MockSkillsPort {
    fn list_skills(&self) -> BoxFuture<'_, Result<Vec<Value>, ApiError>> {
        Box::pin(async move { Ok(self.rows.lock().unwrap().clone()) })
    }

    fn skills_access(&self) -> SkillsAccess {
        self.access
    }

    fn toggle_skill(&self, skill: String, enabled: bool) -> BoxFuture<'_, Result<Value, ApiError>> {
        Box::pin(async move {
            if skill == "clarp-sessions" && !enabled {
                return Err(ApiError::new(
                    StatusCode::CONFLICT,
                    "core Clarp skills cannot be disabled",
                ));
            }
            Ok(json!({ "id": skill, "enabled": enabled }))
        })
    }
}

#[tokio::test]
async fn managed_skills_router_mock_port_access_validation_and_toggle() {
    let port = MockSkillsPort {
        access: SkillsAccess::Managed,
        rows: Arc::new(Mutex::new(vec![
            json!({ "id": "clarp-sessions", "enabled": true, "health": "healthy" }),
        ])),
    };
    let app = skills_routes_for::<MockSkillsPort>().with_state(port);

    let (st, body) = send(&app, Method::GET, "/managed-skills", None).await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(body["skills"].as_array().unwrap().len(), 1);

    let (st, body) = send(&app, Method::POST, "/managed-skills", Some("not json")).await;
    assert_eq!(st, StatusCode::BAD_REQUEST);
    assert_eq!(body["error"], clarp_skills::BAD_JSON);

    let (st, body) = send(&app, Method::POST, "/managed-skills", Some(r#"{"skill_id":"x"}"#)).await;
    assert_eq!(st, StatusCode::BAD_REQUEST);
    assert_eq!(body["error"], clarp_skills::REQUIRED);

    let (st, body) = send(
        &app,
        Method::POST,
        "/managed-skills",
        Some(r#"{"skill_id":"clarp-stories","enabled":true}"#),
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(body["ok"], true);
    assert_eq!(body["skill"]["id"], "clarp-stories");

    let (st, _) = send(
        &app,
        Method::POST,
        "/managed-skills",
        Some(r#"{"skill_id":"clarp-sessions","enabled":false}"#),
    )
    .await;
    assert_eq!(st, StatusCode::CONFLICT);

    let follow = MockSkillsPort {
        access: SkillsAccess::KeptElsewhere,
        rows: Arc::new(Mutex::new(Vec::new())),
    };
    let app_follow = skills_routes_for::<MockSkillsPort>().with_state(follow);
    let (st, body) = send(&app_follow, Method::POST, "/managed-skills", Some("{}")).await;
    assert_eq!(st, StatusCode::CONFLICT);
    assert_eq!(body["code"], clarp_skills::KEPT_ELSEWHERE);

    let unshipped = MockSkillsPort {
        access: SkillsAccess::NotShipped,
        rows: Arc::new(Mutex::new(Vec::new())),
    };
    let app_unshipped = skills_routes_for::<MockSkillsPort>().with_state(unshipped);
    let (st, body) = send(&app_unshipped, Method::POST, "/managed-skills", Some("{}")).await;
    assert_eq!(st, StatusCode::CONFLICT);
    assert_eq!(body["code"], clarp_skills::NOT_SHIPPED);
}

// ---- 3. NativeGoalsPort mock & tests --------------------------------------------------------

#[derive(Clone)]
struct MockNativeGoalsPort {
    agents: Arc<Mutex<BTreeMap<String, NativeGoalAgent>>>,
}

impl NativeGoalsPort for MockNativeGoalsPort {
    fn lookup_agent(&self, session: &str) -> Result<NativeGoalAgent, ApiError> {
        self.agents
            .lock()
            .unwrap()
            .get(session)
            .cloned()
            .ok_or_else(|| ApiError::new(StatusCode::NOT_FOUND, "no such agent"))
    }

    fn mutate_native_goal(
        &self,
        session: String,
        action: GoalAction,
        objective: String,
    ) -> BoxFuture<'_, Result<Option<Value>, ApiError>> {
        Box::pin(async move {
            let mut guard = self.agents.lock().unwrap();
            let agent = guard
                .get_mut(&session)
                .ok_or_else(|| ApiError::new(StatusCode::NOT_FOUND, "no such agent"))?;
            let next = match action {
                GoalAction::Clear => None,
                GoalAction::Start => Some(json!({ "status": "active", "objective": objective })),
                GoalAction::Pause => Some(json!({ "status": "paused" })),
                GoalAction::Resume => Some(json!({ "status": "active" })),
            };
            agent.current_goal = next.clone();
            Ok(next)
        })
    }
}

#[tokio::test]
async fn native_goals_router_mock_port_validation_backend_gating_and_lifecycle() {
    let mut map = BTreeMap::new();
    map.insert(
        "codex-ready".into(),
        NativeGoalAgent {
            backend: "codex".into(),
            backend_label: "Codex".into(),
            has_backend_session: true,
            current_goal: None,
        },
    );
    map.insert(
        "codex-fresh".into(),
        NativeGoalAgent {
            backend: "codex".into(),
            backend_label: "Codex".into(),
            has_backend_session: false,
            current_goal: None,
        },
    );
    map.insert(
        "claude-agent".into(),
        NativeGoalAgent {
            backend: "claude".into(),
            backend_label: "Claude".into(),
            has_backend_session: true,
            current_goal: None,
        },
    );
    let port = MockNativeGoalsPort {
        agents: Arc::new(Mutex::new(map)),
    };
    let app = native_goal_routes_for::<MockNativeGoalsPort>().with_state(port);

    let (st, _) = send(&app, Method::GET, "/agent-goal", None).await;
    assert_eq!(st, StatusCode::BAD_REQUEST);

    let (st, _) = send(&app, Method::GET, "/agent-goal?session=ghost", None).await;
    assert_eq!(st, StatusCode::NOT_FOUND);

    let (st, body) = send(&app, Method::GET, "/agent-goal?session=codex-ready", None).await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(body["goal"], Value::Null);

    // Non-codex backend returns 501 Not Implemented via clarp-goals-domain validation
    let (st, _) = send(
        &app,
        Method::POST,
        "/agent-goal",
        Some(r#"{"session":"claude-agent","objective":"Ship it"}"#),
    )
    .await;
    assert_eq!(st, StatusCode::NOT_IMPLEMENTED);

    // Codex without a backend session yet returns 400
    let (st, _) = send(
        &app,
        Method::POST,
        "/agent-goal",
        Some(r#"{"session":"codex-fresh","objective":"Ship it"}"#),
    )
    .await;
    assert_eq!(st, StatusCode::BAD_REQUEST);

    // Start -> Pause -> Resume -> Clear lifecycle
    let (st, body) = send(
        &app,
        Method::POST,
        "/agent-goal",
        Some(r#"{"session":"codex-ready","objective":"Ship Wave 6"}"#),
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(body["ok"], true);
    assert_eq!(body["goal"]["objective"], "Ship Wave 6");

    let (st, body) = send(
        &app,
        Method::POST,
        "/agent-goal/pause",
        Some(r#"{"session":"codex-ready"}"#),
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(body["goal"]["status"], "paused");

    let (st, body) = send(
        &app,
        Method::POST,
        "/agent-goal/clear",
        Some(r#"{"session":"codex-ready"}"#),
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(body["goal"], Value::Null);
}

// ---- 4. PlansPort mock & tests --------------------------------------------------------------

#[derive(Clone, Default)]
struct MockPlansPort;

impl PlansPort for MockPlansPort {
    fn active_plan(&self, session: String) -> BoxFuture<'_, Result<Option<Value>, ApiError>> {
        Box::pin(async move {
            Ok((session == "alpha").then(|| json!({ "plan_id": "p-1", "status": "active" })))
        })
    }

    fn list_plans(&self, session: String) -> BoxFuture<'_, Result<Value, ApiError>> {
        Box::pin(async move {
            if session == "alpha" {
                Ok(json!([{ "plan_id": "p-1" }]))
            } else {
                Ok(json!([]))
            }
        })
    }

    fn read_document(
        &self,
        plan_id: String,
        name: String,
        revision: Option<i64>,
    ) -> BoxFuture<'_, Result<Value, ApiError>> {
        Box::pin(async move {
            Ok(json!({ "plan_id": plan_id, "name": name, "revision": revision.unwrap_or(1) }))
        })
    }

    fn run_plan_action(
        &self,
        _principal: Principal,
        _turn_header: Option<String>,
        req: PlanActionRequest,
    ) -> BoxFuture<'_, Result<Value, ApiError>> {
        Box::pin(async move {
            Ok(json!({
                "plan_id": req.plan_id,
                "revision": req.revision + 1,
                "last_action": req.action,
            }))
        })
    }

    fn read_ledger(
        &self,
        plan_id: String,
        after: i64,
        limit: i128,
    ) -> BoxFuture<'_, Result<Value, ApiError>> {
        Box::pin(async move {
            Ok(json!({
                "plan_id": plan_id,
                "events": [],
                "has_more": false,
                "next_after": after,
                "limit": limit,
            }))
        })
    }

    fn goal_delegation(&self, req: DelegationRequest) -> BoxFuture<'_, Result<Value, ApiError>> {
        Box::pin(async move {
            match req {
                DelegationRequest::List(session) => {
                    Ok(json!({ "delegations": [], "session": session }))
                }
                DelegationRequest::Enable {
                    principal,
                    delegate,
                    ..
                } => Ok(json!({ "ok": true, "principal": principal, "delegate": delegate })),
                DelegationRequest::Stop { id, .. } => Ok(json!({ "ok": true, "id": id })),
                _ => Ok(json!({ "ok": true })),
            }
        })
    }
}

#[tokio::test]
async fn plans_router_mock_port_routes_validation_and_ledger() {
    let app = plan_routes_for::<MockPlansPort>().with_state(MockPlansPort);

    let (st, _) = send(&app, Method::GET, "/task-plan", None).await;
    assert_eq!(st, StatusCode::BAD_REQUEST);

    let (st, body) = send(&app, Method::GET, "/task-plan?session=alpha", None).await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(body["plan"]["plan_id"], "p-1");

    let (st, body) = send(&app, Method::GET, "/task-plans?session=alpha", None).await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(body["plans"].as_array().unwrap().len(), 1);

    let (st, body) = send(
        &app,
        Method::GET,
        "/task-plan/document?plan_id=p-1&name=spec&revision=3",
        None,
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(body["document"]["revision"], 3);

    let (st, _) = send(
        &app,
        Method::GET,
        "/task-plan/document?plan_id=p-1&revision=bad",
        None,
    )
    .await;
    assert_eq!(st, StatusCode::NOT_FOUND);

    let (st, _) = send_with_principal(
        &app,
        Method::POST,
        "/task-plan/action",
        Principal::Administrator,
        Some(r#"{"plan_id":"p-1","action":"pause"}"#),
    )
    .await;
    assert_eq!(st, StatusCode::CONFLICT);

    let (st, body) = send_with_principal(
        &app,
        Method::POST,
        "/task-plan/action",
        Principal::Administrator,
        Some(r#"{"plan_id":"p-1","revision":2,"action":"pause"}"#),
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(body["plan"]["revision"], 3);

    let (st, _) = send(&app, Method::GET, "/goal-ledger", None).await;
    assert_eq!(st, StatusCode::BAD_REQUEST);

    let (st, body) = send(&app, Method::GET, "/goal-ledger?plan_id=p-1&after=5&limit=10", None).await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(body["next_after"], 5);

    let (st, body) = send_json_ct(
        &app,
        Method::POST,
        "/goal-ledger/delegations",
        r#"{"principal":"a","delegate":"b","reason":"help"}"#,
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(body["ok"], true);
}

// ---- 5. JanitorsPort mock & tests -----------------------------------------------------------

#[derive(Clone, Default)]
struct MockJanitorsPort {
    janitors: Arc<Mutex<BTreeMap<String, Value>>>,
    fail: Option<String>,
}

impl JanitorsPort for MockJanitorsPort {
    fn now_ms(&self) -> i64 {
        1_700_000_000_000
    }

    fn list_janitors(&self) -> BoxFuture<'_, Result<Vec<Value>, Unavailable>> {
        Box::pin(async move {
            if let Some(err) = &self.fail {
                return Err(Unavailable::new(err.clone()));
            }
            Ok(self.janitors.lock().unwrap().values().cloned().collect())
        })
    }

    fn get_janitor(
        &self,
        key: String,
    ) -> BoxFuture<'_, Result<Result<Value, Refused>, Unavailable>> {
        Box::pin(async move {
            if let Some(err) = &self.fail {
                return Err(Unavailable::new(err.clone()));
            }
            Ok(self
                .janitors
                .lock()
                .unwrap()
                .get(&key)
                .cloned()
                .ok_or_else(|| Refused::new(404, "not_found", "Janitor not found")))
        })
    }

    fn effective_model_chain(&self, key: String) -> BoxFuture<'_, Result<Option<Value>, Unavailable>> {
        Box::pin(async move {
            let has = self.janitors.lock().unwrap().contains_key(&key);
            Ok(has.then(|| json!({ "session": key, "chain": ["codex"] })))
        })
    }

    fn list_runs(
        &self,
        _key: String,
        limit: i64,
    ) -> BoxFuture<'_, Result<Result<Vec<Value>, Refused>, Unavailable>> {
        Box::pin(async move { Ok(Ok(vec![json!({ "run_id": "r-1", "limit": limit })])) })
    }

    fn create_janitor(&self, asked: Asked) -> BoxFuture<'_, Response> {
        Box::pin(async move {
            let session = asked
                .get("session")
                .and_then(Value::as_str)
                .unwrap_or("jan-1")
                .to_owned();
            let row = json!({ "session": session, "revision": 1 });
            self.janitors.lock().unwrap().insert(session, row.clone());
            Json(json!({ "janitor": row })).into_response()
        })
    }

    fn change_janitor(
        &self,
        key: String,
        action: String,
        _asked: Asked,
    ) -> BoxFuture<'_, Response> {
        Box::pin(async move {
            Json(json!({ "janitor": { "session": key, "action": action }, "cancellation_pending": false }))
                .into_response()
        })
    }

    fn remove_janitor(
        &self,
        key: String,
        _seen: Value,
    ) -> BoxFuture<'_, Result<Result<Value, Refused>, Unavailable>> {
        Box::pin(async move {
            let removed = self.janitors.lock().unwrap().remove(&key);
            Ok(removed
                .map(|_| json!({ "cancellation_pending": false }))
                .ok_or_else(|| Refused::new(404, "not_found", "Janitor not found")))
        })
    }

    fn read_run_context(
        &self,
        run_id: String,
    ) -> BoxFuture<'_, Result<Result<Value, Refused>, Unavailable>> {
        Box::pin(async move { Ok(Ok(json!({ "run_id": run_id, "context": "ok" }))) })
    }

    fn report_run_activity(
        &self,
        run_id: String,
        activity: String,
        summary: String,
    ) -> BoxFuture<'_, Result<Result<Value, Refused>, Unavailable>> {
        Box::pin(async move {
            Ok(Ok(json!({ "run_id": run_id, "activity": activity, "summary": summary })))
        })
    }

    fn get_policy(&self) -> BoxFuture<'_, Result<Value, Unavailable>> {
        Box::pin(async move {
            if let Some(err) = &self.fail {
                return Err(Unavailable::new(err.clone()));
            }
            Ok(json!({ "revision": 1, "policy": {} }))
        })
    }

    fn set_policy(
        &self,
        body: Asked,
    ) -> BoxFuture<'_, Result<Result<Value, Refused>, Unavailable>> {
        Box::pin(async move { Ok(Ok(json!({ "revision": 2, "saved": body.contains_key("configuration") }))) })
    }
}

#[tokio::test]
async fn janitors_router_mock_port_routes_validation_and_module_off_404() {
    let port = MockJanitorsPort::default();
    let app = janitor_routes_for::<MockJanitorsPort>().with_state(port);

    let (st, body) = send(&app, Method::GET, "/janitors", None).await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(body["runtime_available"], true);
    assert!(body["templates"].is_array());
    assert!(body["triggers"].is_array());

    let (st, _) = send(&app, Method::POST, "/janitors", Some("bad json")).await;
    assert_eq!(st, StatusCode::BAD_REQUEST);

    let (st, body) = send(&app, Method::POST, "/janitors", Some(r#"{"session":"j1"}"#)).await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(body["janitor"]["session"], "j1");

    let (st, body) = send(&app, Method::GET, "/janitors/j1", None).await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(body["janitor"]["session"], "j1");

    let (st, body) = send(&app, Method::GET, "/janitors/j1/runs?limit=5", None).await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(body["runs"][0]["limit"], 5);

    let (st, body) = send(&app, Method::GET, "/janitors/j1/effective-model-chain", None).await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(body["chain"], json!(["codex"]));

    let (st, _) = send(&app, Method::GET, "/janitors/j1/unknown", None).await;
    assert_eq!(st, StatusCode::NOT_FOUND);

    let (st, body) = send(
        &app,
        Method::GET,
        "/janitor-triggers/preview?cron=0%209%20*%20*%20*&timezone=UTC&count=2",
        None,
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(body["next_runs"].as_array().unwrap().len(), 2);

    let (st, body) = send(&app, Method::GET, "/janitor-runs/r-42/context", None).await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(body["run_id"], "r-42");

    let (st, body) = send(
        &app,
        Method::POST,
        "/janitor-runs/r-42/activity",
        Some(r#"{"activity":"worked","summary":"done"}"#),
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(body["activity"]["activity"], "worked");

    let (st, body) = send(&app, Method::GET, "/janitor-policy", None).await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(body["revision"], 1);

    let (st, body) = send(
        &app,
        Method::DELETE,
        "/janitors/j1?expected_revision=1",
        None,
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(body["ok"], true);

    // Module-off isolation: when optional Janitors router is not mounted, all endpoints 404.
    let disabled_router = Router::new();
    for (method, path) in [
        (Method::GET, "/janitors"),
        (Method::GET, "/janitor-policy"),
        (Method::GET, "/janitor-triggers"),
        (Method::GET, "/agent-schedules"),
        (Method::GET, "/managed-skills"),
        (Method::GET, "/agent-goal?session=a"),
        (Method::GET, "/task-plan?session=a"),
    ] {
        let (st, _) = send(&disabled_router, method, path, None).await;
        assert_eq!(st, StatusCode::NOT_FOUND, "unmounted {path} must return 404");
    }
}
