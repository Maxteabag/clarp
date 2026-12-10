//! SOLID port trait and generic Axum router for `/media*` and `/tools/media`.

use axum::body::Bytes;
use axum::extract::{Extension, Path, Query, RawQuery, Request, State};
use axum::http::{HeaderMap, Method, StatusCode};
use axum::response::Response;
use axum::routing::{get, post};
use axum::{Json, Router};
use clarp_kernel::gallery;
use clarp_kernel::media;
use futures_util::future::BoxFuture;
use serde::Deserialize;
use serde_json::Value;

use crate::edge::{ApiError, App, Principal};
use crate::media_manage::{self, Denied};

use super::serve::{content as serve_content, no_id};
use super::{bad, header_text, list_for_app, publish_for_app};

/// Validated metadata extracted from a `POST /media` or `POST /tools/media` request.
#[derive(Debug, Clone)]
pub struct PublishRequest {
    pub session: String,
    pub name: String,
    pub content_type: String,
    pub caption: String,
    pub created_by: String,
    pub moved_id: String,
    pub moved_at: String,
    pub named_only: bool,
    pub blob: Bytes,
}

/// Narrow async port backing `/media`, `/tools/media`, `/media/deleted`, `/media/delete`,
/// and `/media/{*asset_id}`.
pub trait MediaPort: Clone + Send + Sync + 'static {
    fn list(
        &self,
        session: String,
        limit: usize,
        before: String,
        favorites: bool,
    ) -> BoxFuture<'_, Result<Value, Denied>>;

    fn publish(&self, request: PublishRequest) -> BoxFuture<'_, Result<Value, Denied>>;

    fn content(
        &self,
        method: Method,
        asset_id: String,
        headers: HeaderMap,
    ) -> BoxFuture<'_, Response>;

    fn deleted(&self, raw_query: Option<String>) -> BoxFuture<'_, Result<Value, Denied>>;

    fn delete_batch(
        &self,
        principal: Principal,
        headers: HeaderMap,
        body: Bytes,
    ) -> BoxFuture<'_, Result<Value, Denied>>;

    fn delete_one(
        &self,
        principal: Principal,
        asset_id: String,
        headers: HeaderMap,
    ) -> BoxFuture<'_, Result<Value, Denied>>;

    fn favorite(
        &self,
        principal: Principal,
        asset_id: String,
        headers: HeaderMap,
        wanted: bool,
    ) -> BoxFuture<'_, Result<Value, Denied>>;
}

impl MediaPort for App {
    fn list(
        &self,
        session: String,
        limit: usize,
        before: String,
        favorites: bool,
    ) -> BoxFuture<'_, Result<Value, Denied>> {
        Box::pin(async move { list_for_app(self, session, limit, before, favorites).await })
    }

    fn publish(&self, request: PublishRequest) -> BoxFuture<'_, Result<Value, Denied>> {
        Box::pin(async move { publish_for_app(self, request).await })
    }

    fn content(
        &self,
        method: Method,
        asset_id: String,
        headers: HeaderMap,
    ) -> BoxFuture<'_, Response> {
        let app = self.clone();
        Box::pin(async move {
            serve_content(State(app), method, Path(asset_id), headers).await
        })
    }

    fn deleted(&self, raw_query: Option<String>) -> BoxFuture<'_, Result<Value, Denied>> {
        let app = self.clone();
        Box::pin(async move {
            media_manage::deleted(State(app), RawQuery(raw_query))
                .await
                .map(|Json(v)| v)
        })
    }

    fn delete_batch(
        &self,
        principal: Principal,
        headers: HeaderMap,
        body: Bytes,
    ) -> BoxFuture<'_, Result<Value, Denied>> {
        let app = self.clone();
        Box::pin(async move {
            media_manage::delete_batch(State(app), Extension(principal), headers, body)
                .await
                .map(|Json(v)| v)
        })
    }

    fn delete_one(
        &self,
        principal: Principal,
        asset_id: String,
        headers: HeaderMap,
    ) -> BoxFuture<'_, Result<Value, Denied>> {
        let app = self.clone();
        Box::pin(async move {
            media_manage::delete(State(app), Extension(principal), Path(asset_id), headers)
                .await
                .map(|Json(v)| v)
        })
    }

    fn favorite(
        &self,
        principal: Principal,
        asset_id: String,
        headers: HeaderMap,
        wanted: bool,
    ) -> BoxFuture<'_, Result<Value, Denied>> {
        let app = self.clone();
        Box::pin(async move {
            media_manage::favorite_checked(&app, &principal, asset_id, &headers, wanted).await
        })
    }
}

#[derive(Debug, Deserialize)]
struct ListQuery {
    session: Option<String>,
    limit: Option<String>,
    #[serde(default)]
    before: String,
    #[serde(default)]
    favorites: String,
}

async fn list_for<P: MediaPort>(
    State(port): State<P>,
    Query(query): Query<ListQuery>,
) -> Result<Json<Value>, Denied> {
    let session = query.session.unwrap_or_default().trim().to_owned();
    let limit = media::page_size(query.limit.as_deref());
    let favorites = matches!(query.favorites.trim(), "1" | "true");
    port.list(session, limit, query.before, favorites)
        .await
        .map(Json)
}

async fn publish_for<P: MediaPort>(
    State(port): State<P>,
    Extension(principal): Extension<Principal>,
    request: Request,
) -> Result<Json<Value>, Denied> {
    let (parts, body) = request.into_parts();
    let headers = &parts.headers;
    let (moved_id, moved_at) = (
        header_text(headers, "x-asset-id"),
        header_text(headers, "x-created-at"),
    );
    let named_only = !moved_id.is_empty() && header_text(headers, "x-named-only") == "1";
    if !moved_id.is_empty() {
        if principal != Principal::Administrator {
            return Err(ApiError::new(
                StatusCode::FORBIDDEN,
                "only the administrator says which id a file has",
            )
            .into());
        }
        let plain = |byte: u8| byte.is_ascii_alphanumeric() || byte == b'_' || byte == b'-';
        if moved_id.len() > 180 || !moved_id.bytes().all(plain) {
            return Err(bad("bad asset id").into());
        }
    }
    let length = header_text(headers, "content-length")
        .parse::<usize>()
        .ok()
        .filter(|length| (1..=media::MAX_BYTES).contains(length))
        .ok_or_else(|| bad("bad size"))?;
    let blob = axum::body::to_bytes(body, length)
        .await
        .ok()
        .filter(|blob| blob.len() == length)
        .ok_or_else(|| bad("incomplete body"))?;

    let session = header_text(headers, "x-session");
    if session.is_empty() {
        return Err(bad("session required").into());
    }
    let name = media::unquoted(&header_text(headers, "x-file-name"));
    let caption = media::unquoted(&header_text(headers, "x-caption"));
    let created_by = header_text(headers, "x-created-by");
    let content_type = header_text(headers, "content-type");
    port.publish(PublishRequest {
        session,
        name,
        content_type,
        caption,
        created_by,
        moved_id,
        moved_at,
        named_only,
        blob,
    })
    .await
    .map(Json)
}

async fn content_for<P: MediaPort>(
    State(port): State<P>,
    method: Method,
    Path(asset_id): Path<String>,
    headers: HeaderMap,
) -> Response {
    port.content(method, asset_id, headers).await
}

async fn deleted_for<P: MediaPort>(
    State(port): State<P>,
    RawQuery(raw_query): RawQuery,
) -> Result<Json<Value>, Denied> {
    port.deleted(raw_query).await.map(Json)
}

async fn delete_batch_for<P: MediaPort>(
    State(port): State<P>,
    Extension(principal): Extension<Principal>,
    headers: HeaderMap,
    body: Bytes,
) -> Result<Json<Value>, Denied> {
    port.delete_batch(principal, headers, body).await.map(Json)
}

async fn delete_one_for<P: MediaPort>(
    State(port): State<P>,
    Extension(principal): Extension<Principal>,
    Path(asset_id): Path<String>,
    headers: HeaderMap,
) -> Result<Json<Value>, Denied> {
    port.delete_one(principal, asset_id, headers)
        .await
        .map(Json)
}

async fn favorite_for<P: MediaPort>(
    State(port): State<P>,
    Extension(principal): Extension<Principal>,
    Path(id): Path<String>,
    headers: HeaderMap,
    body: Bytes,
) -> Result<Json<Value>, Denied> {
    let Some(id) = id
        .strip_suffix("/favorite")
        .filter(|id| !id.is_empty() && !id.contains('/'))
        .map(str::to_owned)
    else {
        return Err(ApiError::new(StatusCode::NOT_FOUND, "not_found").into());
    };
    let parsed: Value = serde_json::from_slice(&body)
        .map_err(|_| ApiError::new(StatusCode::BAD_REQUEST, "bad json"))?;
    let wanted = gallery::wanted(&parsed).map_err(|why| media_manage::error(&id, why.into()))?;
    port.favorite(principal, id, headers, wanted)
        .await
        .map(Json)
}

/// Builds the `/media*` router against any [`MediaPort`] implementation.
pub fn routes_for<P: MediaPort>() -> Router<P> {
    Router::new()
        .route("/media", get(list_for::<P>).post(publish_for::<P>))
        .route("/tools/media", post(publish_for::<P>))
        .route("/media/", get(no_id))
        .route("/media/deleted", get(deleted_for::<P>))
        .route("/media/delete", post(delete_batch_for::<P>))
        .route(
            "/media/{*asset_id}",
            get(content_for::<P>)
                .delete(delete_one_for::<P>)
                .post(favorite_for::<P>),
        )
}
