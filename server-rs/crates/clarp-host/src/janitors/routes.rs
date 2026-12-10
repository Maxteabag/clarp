//! HTTP router for `/janitors*`, `/janitor-policy`, `/janitor-triggers*`, and `/janitor-runs/*`,
//! inverted behind [`JanitorsPort`] for zero-disk mock-port testing.

use axum::body::{Body, Bytes};
use axum::extract::{Path, Query, State};
use axum::http::{Method, Request, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use axum::{Json, Router};
use clarp_kernel::janitors::book::Asked;
use clarp_kernel::janitors::{self as rules, Refused, runs, schedule};
use clarp_kernel::python;
use futures_util::future::BoxFuture;
use serde::Deserialize;
use serde_json::{Value, json};
use tower::ServiceExt as _;

use crate::agent::Unavailable;
use crate::edge::App;

/// Narrow SOLID port inverting the Janitors HTTP router from concrete Host fleet, books, and
/// model catalogues so routes can be tested in-memory with zero disk I/O.
pub(crate) trait JanitorsPort: Clone + Send + Sync + 'static {
    fn now_ms(&self) -> i64;
    fn list_janitors(&self) -> BoxFuture<'_, Result<Vec<Value>, Unavailable>>;
    fn get_janitor(
        &self,
        key: String,
    ) -> BoxFuture<'_, Result<Result<Value, Refused>, Unavailable>>;
    fn effective_model_chain(&self, key: String) -> BoxFuture<'_, Result<Option<Value>, Unavailable>>;
    fn list_runs(
        &self,
        key: String,
        limit: i64,
    ) -> BoxFuture<'_, Result<Result<Vec<Value>, Refused>, Unavailable>>;
    fn create_janitor(&self, asked: Asked) -> BoxFuture<'_, Response>;
    fn change_janitor(
        &self,
        key: String,
        action: String,
        asked: Asked,
    ) -> BoxFuture<'_, Response>;
    fn remove_janitor(
        &self,
        key: String,
        seen: Value,
    ) -> BoxFuture<'_, Result<Result<Value, Refused>, Unavailable>>;
    fn read_run_context(
        &self,
        run_id: String,
    ) -> BoxFuture<'_, Result<Result<Value, Refused>, Unavailable>>;
    fn report_run_activity(
        &self,
        run_id: String,
        activity: String,
        summary: String,
    ) -> BoxFuture<'_, Result<Result<Value, Refused>, Unavailable>>;
    fn get_policy(&self) -> BoxFuture<'_, Result<Value, Unavailable>>;
    fn set_policy(
        &self,
        body: Asked,
    ) -> BoxFuture<'_, Result<Result<Value, Refused>, Unavailable>>;
}

/// One request of the janitors' own routes, asked inside the Host: for the agents' tool.
pub(crate) async fn asked(
    app: &App,
    method: Method,
    path: &str,
    body: Option<&Value>,
) -> (u16, Value) {
    let said = body.map_or_else(Body::empty, |body| Body::from(body.to_string()));
    let Ok(request) = Request::builder().method(method).uri(path).body(said) else {
        return (400, json!({ "error": "Janitor route not found" }));
    };
    let response = match routes().with_state(app.clone()).oneshot(request).await {
        Ok(response) => response,
        Err(never) => match never {},
    };
    let status = response.status().as_u16();
    let bytes = axum::body::to_bytes(response.into_body(), usize::MAX).await;
    let body = serde_json::from_slice(&bytes.unwrap_or_default()).unwrap_or(Value::Null);
    (status, body)
}

/// A janitor as it goes out: with both sides of its scope named.
pub(super) fn as_sent(janitor: Value) -> Value {
    clarp_janitors::normalize_scope(janitor)
}

pub(super) fn refusal(refused: &Refused) -> Response {
    let status = StatusCode::from_u16(refused.status).unwrap_or(StatusCode::BAD_REQUEST);
    (status, Json(refused.told())).into_response()
}

pub(super) fn bad(why: &str) -> Response {
    (StatusCode::BAD_REQUEST, Json(json!({ "error": why }))).into_response()
}

pub(super) fn no_route(what: &str) -> Response {
    let why = json!({ "error": format!("Janitor {what} not found") });
    (StatusCode::NOT_FOUND, Json(why)).into_response()
}

pub(super) fn unavailable(why: &Unavailable) -> Response {
    let why = json!({ "error": why.0 });
    (StatusCode::SERVICE_UNAVAILABLE, Json(why)).into_response()
}

fn object(body: &Bytes) -> Option<Asked> {
    clarp_janitors::parse_json_object(body)
}

pub(super) fn revision(said: Option<&Value>) -> Result<Value, &'static str> {
    clarp_janitors::parse_revision_with(said, python::int)
}

pub(crate) fn changed(app: &App) {
    let told = json!({ "type": "agent-roster", "kind": "janitor-changed" });
    app.hub.publish(told, app.clock.now_ms());
}

pub(super) fn fields(asked: &Asked, keys: &[&str]) -> Asked {
    clarp_janitors::pick_fields(asked, keys)
}

/// Whether a janitor can be given another tool now.
pub(crate) fn tool_can_change(app: &App, key: &str) -> bool {
    let directory = app.fleet.directory();
    let Some(member) = directory.janitor(key) else {
        return false;
    };
    let status = &member.agent.view().status;
    clarp_janitors::can_change_tool(
        status.backend_session.is_some(),
        status.live.is_some(),
        !status.waiting.is_empty(),
    )
}

/// `GET /janitors`: the janitors of this Host, and what a Host offers.
async fn list<P: JanitorsPort>(State(port): State<P>) -> Response {
    match port.list_janitors().await {
        Ok(janitors) => Json(json!({
            "janitors": janitors,
            "templates": rules::templates(),
            "triggers": rules::triggers(),
            "runtime_available": true,
            "providers": [],
        }))
        .into_response(),
        Err(why) => unavailable(&why),
    }
}

/// `GET /janitors/<session>`.
async fn one<P: JanitorsPort>(State(port): State<P>, Path(key): Path<String>) -> Response {
    match port.get_janitor(key).await {
        Ok(Ok(janitor)) => Json(json!({ "janitor": as_sent(janitor) })).into_response(),
        Ok(Err(refused)) => refusal(&refused),
        Err(why) => unavailable(&why),
    }
}

#[derive(Debug, Deserialize)]
struct Runs {
    limit: Option<String>,
}

fn count(said: Option<&str>, otherwise: i128) -> Result<i128, String> {
    match said {
        None => Ok(otherwise),
        Some(written) => python::int(written).ok_or_else(|| {
            let written = python::text(written);
            format!("invalid literal for int() with base 10: {written}")
        }),
    }
}

/// `GET /janitors/<session>/runs?limit=N` or `/effective-model-chain`.
async fn more<P: JanitorsPort>(
    State(port): State<P>,
    Path((key, what)): Path<(String, String)>,
    Query(query): Query<Runs>,
) -> Response {
    if what == "effective-model-chain" {
        return match port.effective_model_chain(key).await {
            Ok(Some(chain)) => Json(chain).into_response(),
            Ok(None) => refusal(&Refused::new(404, "not_found", "Janitor unavailable")),
            Err(why) => unavailable(&why),
        };
    }
    match port.get_janitor(key.clone()).await {
        Ok(Ok(_)) => {}
        Ok(Err(refused)) => return refusal(&refused),
        Err(why) => return unavailable(&why),
    }
    if what != "runs" {
        return no_route("route");
    }
    let limit = match count(query.limit.as_deref(), i128::from(runs::RUNS_SHOWN)) {
        Ok(limit) => clarp_janitors::clamp_runs_limit(limit, runs::RUNS_SHOWN),
        Err(why) => return bad(&why),
    };
    match port.list_runs(key, limit).await {
        Ok(Ok(runs)) => Json(json!({ "runs": runs })).into_response(),
        Ok(Err(refused)) => refusal(&refused),
        Err(why) => unavailable(&why),
    }
}

/// `GET /janitor-triggers`.
async fn triggers() -> Json<Value> {
    Json(json!({ "triggers": rules::triggers() }))
}

#[derive(Debug, Deserialize)]
struct Preview {
    cron: Option<String>,
    timezone: Option<String>,
    count: Option<String>,
}

/// `GET /janitor-triggers/preview?cron=&timezone=&count=`.
async fn preview<P: JanitorsPort>(State(port): State<P>, Query(query): Query<Preview>) -> Response {
    let (expression, zone) = (
        query.cron.unwrap_or_default(),
        query.timezone.unwrap_or_default(),
    );
    let asked = match count(query.count.as_deref(), 3) {
        Ok(asked) => clarp_janitors::clamp_preview_count(asked, 3),
        Err(why) => return bad(&why),
    };
    match schedule::preview(&expression, &zone, port.now_ms(), asked) {
        Ok(next_runs) => Json(json!({ "next_runs": next_runs, "timezone": zone })).into_response(),
        Err(why) => bad(&why),
    }
}

/// `POST /janitors`.
async fn make<P: JanitorsPort>(State(port): State<P>, body: Bytes) -> Response {
    let Some(asked) = object(&body) else {
        return bad("Expected a JSON object");
    };
    port.create_janitor(asked).await
}

/// `POST /janitors/<session>/<action>`.
async fn change<P: JanitorsPort>(
    State(port): State<P>,
    Path((key, action)): Path<(String, String)>,
    body: Bytes,
) -> Response {
    let Some(asked) = object(&body) else {
        return bad("Expected a JSON object");
    };
    port.change_janitor(key, action, asked).await
}

#[derive(Debug, Deserialize)]
struct Seen {
    expected_revision: Option<String>,
}

/// `DELETE /janitors/<session>?expected_revision=N`.
async fn remove<P: JanitorsPort>(
    State(port): State<P>,
    Path(key): Path<String>,
    Query(query): Query<Seen>,
) -> Response {
    let said = query.expected_revision.map(Value::String);
    let seen = match revision(said.as_ref()) {
        Ok(seen) => seen,
        Err(why) => return bad(why),
    };
    match port.remove_janitor(key, seen).await {
        Ok(Ok(janitor)) => {
            let pending = janitor["cancellation_pending"] == true;
            Json(json!({ "ok": true, "cancellation_pending": pending })).into_response()
        }
        Ok(Err(refused)) => refusal(&refused),
        Err(why) => unavailable(&why),
    }
}

/// `GET /janitor-runs/<run>/context`.
async fn run_read<P: JanitorsPort>(State(port): State<P>, Path(rest): Path<String>) -> Response {
    let Some(clarp_janitors::RunRouteTarget::Context(run_id)) =
        clarp_janitors::parse_run_route(&rest)
    else {
        return no_route("route");
    };
    match port.read_run_context(run_id.to_owned()).await {
        Ok(Ok(context)) => Json(context).into_response(),
        Ok(Err(refused)) => refusal(&refused),
        Err(why) => unavailable(&why),
    }
}

fn text_of(asked: &Asked, key: &str) -> String {
    match asked.get(key) {
        Some(Value::String(text)) => text.clone(),
        None | Some(Value::Null | Value::Bool(false)) => String::new(),
        Some(Value::Number(number)) if number.as_f64() == Some(0.0) => String::new(),
        Some(Value::Array(items)) if items.is_empty() => String::new(),
        Some(Value::Object(fields)) if fields.is_empty() => String::new(),
        Some(other) => python::repr(other),
    }
}

/// `POST /janitor-runs/<run>/activity`.
async fn run_said<P: JanitorsPort>(
    State(port): State<P>,
    Path(rest): Path<String>,
    body: Bytes,
) -> Response {
    let Some(asked) = object(&body) else {
        return bad("Expected a JSON object");
    };
    let Some(clarp_janitors::RunRouteTarget::Activity(run_id)) =
        clarp_janitors::parse_run_route(&rest)
    else {
        return no_route("route");
    };
    let (activity, summary) = (text_of(&asked, "activity"), text_of(&asked, "summary"));
    match port
        .report_run_activity(run_id.to_owned(), activity, summary)
        .await
    {
        Ok(Ok(activity)) => Json(json!({ "activity": activity })).into_response(),
        Ok(Err(refused)) => refusal(&refused),
        Err(why) => unavailable(&why),
    }
}

async fn policy<P: JanitorsPort>(State(port): State<P>) -> Response {
    match port.get_policy().await {
        Ok(value) => Json(value).into_response(),
        Err(why) => unavailable(&why),
    }
}

async fn set_policy<P: JanitorsPort>(State(port): State<P>, body: Bytes) -> Response {
    let Some(body) = object(&body) else {
        return bad("Expected a JSON object");
    };
    match port.set_policy(body).await {
        Ok(Ok(value)) => Json(value).into_response(),
        Ok(Err(why)) if why.code.is_empty() => bad(&why.message),
        Ok(Err(why)) => refusal(&why),
        Err(why) => unavailable(&why),
    }
}

pub(crate) fn routes_for<P: JanitorsPort>() -> Router<P> {
    Router::new()
        .route("/janitor-policy", get(policy::<P>).post(set_policy::<P>))
        .route("/janitors", get(list::<P>).post(make::<P>))
        .route("/janitors/{session}", get(one::<P>).delete(remove::<P>))
        .route(
            "/janitors/{session}/{action}",
            get(more::<P>).post(change::<P>),
        )
        .route("/janitor-triggers", get(triggers))
        .route("/janitor-triggers/preview", get(preview::<P>))
        .route(
            "/janitor-runs/{*rest}",
            get(run_read::<P>).post(run_said::<P>),
        )
}

pub fn routes() -> Router<App> {
    routes_for::<App>()
}
