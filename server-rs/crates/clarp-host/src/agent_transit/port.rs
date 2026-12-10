//! Narrow SOLID dependency-inversion port for the `/agent-transit` HTTP router.

use std::collections::HashMap;

use axum::Json;
use axum::Router;
use axum::body::Bytes;
use axum::extract::{Query, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use futures_util::future::BoxFuture;
use serde_json::{Value, json};

use crate::edge::App;
use crate::roster::{Fields, Refusal};

/// Narrow port required by the `/agent-transit` HTTP router.
pub(crate) trait TransitPort: Clone + Send + Sync + 'static {
    fn start_transit(&self, asked: Fields) -> BoxFuture<'_, Result<String, Refusal>>;

    fn read_transit(
        &self,
        transit_id: String,
        session: String,
    ) -> BoxFuture<'_, Option<Value>>;
}

impl TransitPort for App {
    fn start_transit(&self, asked: Fields) -> BoxFuture<'_, Result<String, Refusal>> {
        Box::pin(async move { super::start(self, &asked).await })
    }

    fn read_transit(
        &self,
        transit_id: String,
        session: String,
    ) -> BoxFuture<'_, Option<Value>> {
        Box::pin(async move { super::book().state_for_query(&transit_id, &session) })
    }
}

async fn post_for<P: TransitPort>(State(port): State<P>, body: Bytes) -> Response {
    let asked = match crate::roster::object(&body) {
        Ok(asked) => asked,
        Err(refusal) => return refusal.into_response(),
    };
    match port.start_transit(asked).await {
        Ok(id) => (StatusCode::ACCEPTED, Json(json!({ "transit_id": id }))).into_response(),
        Err(refusal) => refusal.into_response(),
    }
}

async fn read_for<P: TransitPort>(
    State(port): State<P>,
    Query(query): Query<HashMap<String, String>>,
) -> Response {
    let asked = |key: &str| query.get(key).map_or("", |said| said.trim()).to_string();
    match port.read_transit(asked("transit_id"), asked("session")).await {
        Some(state) => Json(state).into_response(),
        None => (
            StatusCode::NOT_FOUND,
            Json(json!({"error": "unknown transit"})),
        )
            .into_response(),
    }
}

/// Generic Axum router for `/agent-transit` against any [`TransitPort`].
pub(crate) fn routes_for<P: TransitPort>() -> Router<P> {
    Router::new().route("/agent-transit", get(read_for::<P>).post(post_for::<P>))
}

/// Production router bound to [`App`].
pub fn routes() -> Router<App> {
    routes_for::<App>()
}
