//! Native Codex goal controls, backed by the agent worker's lane.

use std::collections::HashMap;

use axum::body::Bytes;
use axum::extract::{Query, State};
use axum::http::StatusCode;
use axum::routing::{get, post};
use axum::{Json, Router};
use clarp_kernel::agent_goal::Goal;
use clarp_kernel::python;
use clarp_shim::codex_lane::GoalAction;
use futures_util::future::BoxFuture;
use serde_json::{Value, json};

use crate::edge::{ApiError, App, body_text};

/// Projected agent metadata required by native goal routes.
#[derive(Debug, Clone)]
pub(crate) struct NativeGoalAgent {
    pub backend: String,
    pub backend_label: String,
    pub has_backend_session: bool,
    pub current_goal: Option<Value>,
}

/// Narrow SOLID port inverting `/agent-goal*` from concrete fleet actors and worker lanes so
/// routes can be tested in-memory with zero disk I/O.
pub(crate) trait NativeGoalsPort: Clone + Send + Sync + 'static {
    fn lookup_agent(&self, session: &str) -> Result<NativeGoalAgent, ApiError>;

    fn mutate_native_goal(
        &self,
        session: String,
        action: GoalAction,
        objective: String,
    ) -> BoxFuture<'_, Result<Option<Value>, ApiError>>;
}

impl NativeGoalsPort for App {
    fn lookup_agent(&self, session: &str) -> Result<NativeGoalAgent, ApiError> {
        let member = member(self, session)?;
        let backend = member.record.backend.clone();
        let declared = clarp_backend::catalogue::declared(&backend);
        let backend_label = declared["shown"]["label"]
            .as_str()
            .unwrap_or(&backend)
            .to_owned();
        let view = member.agent.view();
        Ok(NativeGoalAgent {
            backend,
            backend_label,
            has_backend_session: view.status.backend_session.is_some(),
            current_goal: view.native_goal.as_ref().map(Goal::public),
        })
    }

    fn mutate_native_goal(
        &self,
        session: String,
        action: GoalAction,
        objective: String,
    ) -> BoxFuture<'_, Result<Option<Value>, ApiError>> {
        Box::pin(async move {
            let member = member(self, &session)?;
            let goal = member
                .agent
                .native_goal(action, objective)
                .await?
                .map_err(|error| ApiError::new(StatusCode::BAD_GATEWAY, error))?;
            Ok(goal.as_ref().map(Goal::public))
        })
    }
}

pub(crate) fn routes_for<P: NativeGoalsPort>() -> Router<P> {
    Router::new()
        .route("/agent-goal", get(read::<P>).post(start::<P>))
        .route("/agent-goal/pause", post(pause::<P>))
        .route("/agent-goal/resume", post(resume::<P>))
        .route("/agent-goal/clear", post(clear::<P>))
}

pub(crate) fn routes() -> Router<App> {
    routes_for::<App>()
}

async fn read<P: NativeGoalsPort>(
    State(port): State<P>,
    Query(params): Query<HashMap<String, String>>,
) -> Result<Json<Value>, ApiError> {
    let session = params.get("session").map_or("", |s| python::strip(s));
    if session.is_empty() {
        return Err(ApiError::new(StatusCode::BAD_REQUEST, "session required"));
    }
    let agent = port.lookup_agent(session)?;
    Ok(Json(json!({
        "session": session,
        "goal": agent.current_goal,
    })))
}

async fn start<P: NativeGoalsPort>(State(port): State<P>, body: Bytes) -> Result<Json<Value>, ApiError> {
    mutate(port, &body, GoalAction::Start).await
}

async fn pause<P: NativeGoalsPort>(State(port): State<P>, body: Bytes) -> Result<Json<Value>, ApiError> {
    mutate(port, &body, GoalAction::Pause).await
}

async fn resume<P: NativeGoalsPort>(State(port): State<P>, body: Bytes) -> Result<Json<Value>, ApiError> {
    mutate(port, &body, GoalAction::Resume).await
}

async fn clear<P: NativeGoalsPort>(State(port): State<P>, body: Bytes) -> Result<Json<Value>, ApiError> {
    mutate(port, &body, GoalAction::Clear).await
}

async fn mutate<P: NativeGoalsPort>(
    port: P,
    body: &[u8],
    action: GoalAction,
) -> Result<Json<Value>, ApiError> {
    let bad = |error| ApiError::new(StatusCode::BAD_REQUEST, error);
    let given: Value = serde_json::from_slice(body).map_err(|_| bad("bad json"))?;
    let given = given.as_object().ok_or_else(|| bad("bad json"))?;
    let session = body_text(given, "session")?;
    if session.is_empty() {
        return Err(bad("session required"));
    }
    let objective = given
        .get("objective")
        .filter(|value| python::truthy(value))
        .map(|value| match value {
            Value::String(text) => python::strip(text).to_owned(),
            other => python::repr(other),
        })
        .unwrap_or_default();
    if action == GoalAction::Start && objective.is_empty() {
        return Err(bad("objective required"));
    }
    let agent = port.lookup_agent(session)?;
    clarp_goals_domain::validation::validate_native_goal_action(
        session,
        &objective,
        action == GoalAction::Start,
        &agent.backend,
        &agent.backend_label,
        agent.has_backend_session,
    )
    .map_err(|err| match err {
        clarp_goals_domain::validation::NativeGoalError::BadRequest(msg) => {
            ApiError::new(StatusCode::BAD_REQUEST, &msg)
        }
        clarp_goals_domain::validation::NativeGoalError::NotImplemented(msg) => {
            ApiError::new(StatusCode::NOT_IMPLEMENTED, &msg)
        }
    })?;
    let goal = port
        .mutate_native_goal(session.to_owned(), action, objective)
        .await?;
    Ok(Json(json!({
        "ok": true,
        "session": session,
        "action": action,
        "goal": goal,
    })))
}

fn member(app: &App, session: &str) -> Result<std::sync::Arc<crate::fleet::Member>, ApiError> {
    if session.is_empty() {
        return Err(ApiError::new(StatusCode::BAD_REQUEST, "session required"));
    }
    app.member(session)
        .ok_or_else(|| ApiError::new(StatusCode::NOT_FOUND, "no such agent"))
}
