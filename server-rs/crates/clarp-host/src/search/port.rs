//! SOLID port trait and generic Axum router for `GET /search`.

use axum::extract::{Extension, Query, State};
use axum::http::{HeaderMap, StatusCode};
use axum::routing::get;
use axum::{Json, Router};
use clarp_search::{Asking, NormalizedQuery, normalize_query};
use futures_util::future::BoxFuture;
use serde_json::Value;

use crate::bound_privacy::Reader;
use crate::edge::{ApiError, App, Principal};

use super::query::find_normalized;

/// Narrow async port backing `GET /search`.
pub trait SearchPort: Clone + Send + Sync + 'static {
    fn resolve_reader(
        &self,
        principal: Option<Principal>,
        headers: HeaderMap,
    ) -> BoxFuture<'_, Result<Reader, ApiError>>;

    fn search(
        &self,
        reader: Reader,
        query: NormalizedQuery,
    ) -> BoxFuture<'_, Result<Value, ApiError>>;
}

impl SearchPort for App {
    fn resolve_reader(
        &self,
        principal: Option<Principal>,
        headers: HeaderMap,
    ) -> BoxFuture<'_, Result<Reader, ApiError>> {
        Box::pin(async move {
            crate::bound_privacy::reader_of(self, principal.as_ref(), &headers).await
        })
    }

    fn search(
        &self,
        reader: Reader,
        query: NormalizedQuery,
    ) -> BoxFuture<'_, Result<Value, ApiError>> {
        Box::pin(async move { find_normalized(self, &reader, query).await })
    }
}

async fn route_for<P: SearchPort>(
    State(port): State<P>,
    principal: Option<Extension<Principal>>,
    headers: HeaderMap,
    Query(asking): Query<Asking>,
) -> Result<Json<Value>, ApiError> {
    let normalized = normalize_query(&asking)
        .map_err(|err| ApiError::new(StatusCode::BAD_REQUEST, err.message))?;
    let reader = port
        .resolve_reader(principal.map(|Extension(p)| p), headers)
        .await?;
    port.search(reader, normalized).await.map(Json)
}

/// Builds the `/search` router against any [`SearchPort`] implementation.
pub fn routes_for<P: SearchPort>() -> Router<P> {
    Router::new().route("/search", get(route_for::<P>))
}

/// Production `/search` router wired onto [`App`].
pub fn routes() -> Router<App> {
    routes_for::<App>()
}
