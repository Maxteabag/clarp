//! SOLID port trait and concrete `App` adapter for the Artifacts & Decisions library router.

use std::collections::HashMap;

use axum::body::Bytes;
use axum::extract::{Extension, Path, Query, RawQuery, State};
use axum::http::HeaderMap;
use axum::response::Response;
use axum::routing::{get, post};
use axum::{Json, Router};
use futures_util::future::BoxFuture;
use serde_json::Value;

use super::artifact_routes::{
    create_artifact, get_artifact, list_artifacts, pinned_artifacts, post_artifact,
};
use super::decision_routes::{attention, create_decision, post_decision, updates_page};
use crate::edge::{ApiError, App, Presented, Principal};
use crate::render_spec;

/// Narrow port backing `/artifacts*`, `/pinned-artifacts`, `/decisions*`, `/attention*`.
pub trait ArtifactsPort: Clone + Send + Sync + 'static {
    fn list_artifacts(
        &self,
        principal: Principal,
        query: HashMap<String, String>,
        headers: HeaderMap,
    ) -> BoxFuture<'_, Result<Response, ApiError>>;

    fn create_artifact(
        &self,
        raw_query: Option<String>,
        headers: HeaderMap,
        body: Bytes,
    ) -> BoxFuture<'_, Result<Response, ApiError>>;

    fn get_artifact(
        &self,
        rest: String,
        query: HashMap<String, String>,
        principal: Principal,
        presented: Presented,
        headers: HeaderMap,
    ) -> BoxFuture<'_, Result<Response, ApiError>>;

    fn post_artifact(
        &self,
        rest: String,
        principal: Principal,
        headers: HeaderMap,
        body: Bytes,
    ) -> BoxFuture<'_, Result<Json<Value>, ApiError>>;

    fn pinned_artifacts(
        &self,
        query: HashMap<String, String>,
        headers: HeaderMap,
    ) -> BoxFuture<'_, Result<Response, ApiError>>;

    fn create_decision(&self, body: Bytes) -> BoxFuture<'_, Result<Response, ApiError>>;

    fn post_decision(
        &self,
        principal: Principal,
        rest: String,
        headers: HeaderMap,
        body: Bytes,
    ) -> BoxFuture<'_, Result<Json<Value>, ApiError>>;

    fn attention(&self, query: HashMap<String, String>) -> BoxFuture<'_, Json<Value>>;

    fn updates_page(
        &self,
        principal: Principal,
        query: HashMap<String, String>,
        headers: HeaderMap,
    ) -> BoxFuture<'_, Result<Response, ApiError>>;
}

impl ArtifactsPort for App {
    fn list_artifacts(
        &self,
        principal: Principal,
        query: HashMap<String, String>,
        headers: HeaderMap,
    ) -> BoxFuture<'_, Result<Response, ApiError>> {
        Box::pin(list_artifacts(
            State(self.clone()),
            Extension(principal),
            Query(query),
            headers,
        ))
    }

    fn create_artifact(
        &self,
        raw_query: Option<String>,
        headers: HeaderMap,
        body: Bytes,
    ) -> BoxFuture<'_, Result<Response, ApiError>> {
        Box::pin(create_artifact(
            State(self.clone()),
            RawQuery(raw_query),
            headers,
            body,
        ))
    }

    fn get_artifact(
        &self,
        rest: String,
        query: HashMap<String, String>,
        principal: Principal,
        presented: Presented,
        headers: HeaderMap,
    ) -> BoxFuture<'_, Result<Response, ApiError>> {
        Box::pin(get_artifact(
            State(self.clone()),
            Path(rest),
            Query(query),
            Extension(principal),
            Extension(presented),
            headers,
        ))
    }

    fn post_artifact(
        &self,
        rest: String,
        principal: Principal,
        headers: HeaderMap,
        body: Bytes,
    ) -> BoxFuture<'_, Result<Json<Value>, ApiError>> {
        Box::pin(post_artifact(
            State(self.clone()),
            Path(rest),
            Extension(principal),
            headers,
            body,
        ))
    }

    fn pinned_artifacts(
        &self,
        query: HashMap<String, String>,
        headers: HeaderMap,
    ) -> BoxFuture<'_, Result<Response, ApiError>> {
        Box::pin(pinned_artifacts(State(self.clone()), Query(query), headers))
    }

    fn create_decision(&self, body: Bytes) -> BoxFuture<'_, Result<Response, ApiError>> {
        Box::pin(create_decision(State(self.clone()), body))
    }

    fn post_decision(
        &self,
        principal: Principal,
        rest: String,
        headers: HeaderMap,
        body: Bytes,
    ) -> BoxFuture<'_, Result<Json<Value>, ApiError>> {
        Box::pin(post_decision(
            State(self.clone()),
            Extension(principal),
            Path(rest),
            headers,
            body,
        ))
    }

    fn attention(&self, query: HashMap<String, String>) -> BoxFuture<'_, Json<Value>> {
        Box::pin(attention(State(self.clone()), Query(query)))
    }

    fn updates_page(
        &self,
        principal: Principal,
        query: HashMap<String, String>,
        headers: HeaderMap,
    ) -> BoxFuture<'_, Result<Response, ApiError>> {
        Box::pin(updates_page(
            State(self.clone()),
            Extension(principal),
            Query(query),
            headers,
        ))
    }
}

async fn h_list_artifacts<P: ArtifactsPort>(
    State(port): State<P>,
    Extension(principal): Extension<Principal>,
    Query(query): Query<HashMap<String, String>>,
    headers: HeaderMap,
) -> Result<Response, ApiError> {
    port.list_artifacts(principal, query, headers).await
}

async fn h_create_artifact<P: ArtifactsPort>(
    State(port): State<P>,
    RawQuery(raw_query): RawQuery,
    headers: HeaderMap,
    body: Bytes,
) -> Result<Response, ApiError> {
    port.create_artifact(raw_query, headers, body).await
}

async fn h_get_artifact<P: ArtifactsPort>(
    State(port): State<P>,
    Path(rest): Path<String>,
    Query(query): Query<HashMap<String, String>>,
    Extension(principal): Extension<Principal>,
    Extension(presented): Extension<Presented>,
    headers: HeaderMap,
) -> Result<Response, ApiError> {
    port.get_artifact(rest, query, principal, presented, headers)
        .await
}

async fn h_post_artifact<P: ArtifactsPort>(
    State(port): State<P>,
    Path(rest): Path<String>,
    Extension(principal): Extension<Principal>,
    headers: HeaderMap,
    body: Bytes,
) -> Result<Json<Value>, ApiError> {
    port.post_artifact(rest, principal, headers, body).await
}

async fn h_pinned_artifacts<P: ArtifactsPort>(
    State(port): State<P>,
    Query(query): Query<HashMap<String, String>>,
    headers: HeaderMap,
) -> Result<Response, ApiError> {
    port.pinned_artifacts(query, headers).await
}

async fn h_create_decision<P: ArtifactsPort>(
    State(port): State<P>,
    body: Bytes,
) -> Result<Response, ApiError> {
    port.create_decision(body).await
}

async fn h_post_decision<P: ArtifactsPort>(
    State(port): State<P>,
    Extension(principal): Extension<Principal>,
    Path(rest): Path<String>,
    headers: HeaderMap,
    body: Bytes,
) -> Result<Json<Value>, ApiError> {
    port.post_decision(principal, rest, headers, body).await
}

async fn h_attention<P: ArtifactsPort>(
    State(port): State<P>,
    Query(query): Query<HashMap<String, String>>,
) -> Json<Value> {
    port.attention(query).await
}

async fn h_updates_page<P: ArtifactsPort>(
    State(port): State<P>,
    Extension(principal): Extension<Principal>,
    Query(query): Query<HashMap<String, String>>,
    headers: HeaderMap,
) -> Result<Response, ApiError> {
    port.updates_page(principal, query, headers).await
}

/// Generic SOLID router for the library, render-spec catalogs, decisions, and attention inbox.
pub fn routes_for<P: ArtifactsPort>() -> Router<P> {
    Router::new()
        .route(
            "/artifacts",
            get(h_list_artifacts::<P>).post(h_create_artifact::<P>),
        )
        .route(
            "/artifacts/{*rest}",
            get(h_get_artifact::<P>).post(h_post_artifact::<P>),
        )
        .route("/pinned-artifacts", get(h_pinned_artifacts::<P>))
        .route("/artifact-catalogs/clarp.form/1", get(render_spec::catalog))
        .route(
            "/artifact-catalogs/clarp.form/2",
            get(render_spec::catalog_v2),
        )
        .route("/decisions", post(h_create_decision::<P>))
        .route("/decisions/{*rest}", post(h_post_decision::<P>))
        .route("/attention", get(h_attention::<P>))
        .route("/attention/inbox", get(h_updates_page::<P>))
}
