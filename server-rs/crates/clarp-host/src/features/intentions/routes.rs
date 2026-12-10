//! `/intentions*`: the HTTP face of the Intentions feature, mounted only while it is registered.
//!
//! - `GET /intentions` — list tracked `items`, `uncaptured_activity`, and `summary`.
//! - `GET /intentions/{id}` — load a single intention by id.
//! - `PUT /intentions/{id}` — create or update a tracked intention (evidence-gated `done`).
//! - `DELETE /intentions/{id}` — remove a tracked intention.
//! - `POST /intentions/merge` — merge a fragment/duplicate intention into a target intention.
//! - `POST /intentions/promote` — promote an uncaptured live goal/plan into a tracked intention.
//! - `POST /intentions/import` — explicitly import tracked intentions (canonical or register JSON).

use axum::body::Bytes;
use axum::extract::{Path as AxumPath, Query, State};
use axum::http::StatusCode;
use axum::routing::{get, post};
use axum::{Json, Router};
use clarp_intentions::model::{
    IntentionView, IntentionsPayload, MergeIntentionsRequest, PromoteIntentionRequest,
    TrackedIntentionRecord, UpsertIntentionRequest,
};
use clarp_intentions::ops::{
    apply_merge_records, apply_promote_record, apply_upsert_record, delete_record, merge_imported,
};
use clarp_intentions::payload::{
    UNCAPTURED_ACTIVITY_MAX, UNCAPTURED_SNIPPET_MAX_CHARS, UNCAPTURED_TITLE_MAX_CHARS, clip_chars,
};
use clarp_intentions::record::parse_import_payload;
use clarp_intentions::store::{load_tracked_records, lock_store, save_tracked_records};
use clarp_intentions::text::valid_id;
use futures_util::future::BoxFuture;
use serde::Deserialize;
use serde_json::{Value, json};

use super::live::{build_intentions_payload, collect_fleet_live_state, find_intention_view};
use crate::edge::{ApiError, App};

#[derive(Debug, Default, Deserialize)]
pub(super) struct IntentionsQuery {
    pub(super) include_uncaptured: Option<String>,
}

/// Narrow SOLID port inverting the `/intentions*` HTTP router from concrete Host disk
/// storage and fleet live-state lookups so routes can be tested in-memory with zero disk I/O.
pub(crate) trait IntentionsPort: Clone + Send + Sync + 'static {
    fn now_ms(&self) -> i64;
    fn list_payload(&self) -> BoxFuture<'_, Result<IntentionsPayload, ApiError>>;
    fn find_intention(&self, id: String) -> BoxFuture<'_, Result<Option<IntentionView>, ApiError>>;
    fn upsert_intention(
        &self,
        id: String,
        req: UpsertIntentionRequest,
    ) -> BoxFuture<'_, Result<String, ApiError>>;
    fn delete_intention(&self, id: String) -> BoxFuture<'_, Result<String, ApiError>>;
    fn merge_intentions(
        &self,
        req: MergeIntentionsRequest,
    ) -> BoxFuture<'_, Result<String, ApiError>>;
    fn promote_intention(
        &self,
        req: PromoteIntentionRequest,
    ) -> BoxFuture<'_, Result<String, ApiError>>;
    fn import_intentions(
        &self,
        incoming: Vec<TrackedIntentionRecord>,
        now_ms: i64,
    ) -> BoxFuture<'_, Result<(), ApiError>>;
}

impl IntentionsPort for App {
    fn now_ms(&self) -> i64 {
        self.clock.now_ms()
    }

    fn list_payload(&self) -> BoxFuture<'_, Result<IntentionsPayload, ApiError>> {
        Box::pin(async move { Ok(build_intentions_payload(self)) })
    }

    fn find_intention(&self, id: String) -> BoxFuture<'_, Result<Option<IntentionView>, ApiError>> {
        Box::pin(async move { Ok(find_intention_view(self, &id)) })
    }

    fn upsert_intention(
        &self,
        id: String,
        req: UpsertIntentionRequest,
    ) -> BoxFuture<'_, Result<String, ApiError>> {
        Box::pin(async move {
            let now_ms = self.clock.now_ms();
            let root = super::root(self);
            let _guard = lock_store();
            let mut records = load_tracked_records(&root, now_ms);
            let saved_id = apply_upsert_record(&mut records, &id, req, now_ms)?;
            save_tracked_records(&root, &records)?;
            Ok(saved_id)
        })
    }

    fn delete_intention(&self, id: String) -> BoxFuture<'_, Result<String, ApiError>> {
        Box::pin(async move {
            let now_ms = self.clock.now_ms();
            let root = super::root(self);
            let _guard = lock_store();
            let mut records = load_tracked_records(&root, now_ms);
            let removed_id = delete_record(&mut records, &id)?;
            save_tracked_records(&root, &records)?;
            Ok(removed_id)
        })
    }

    fn merge_intentions(
        &self,
        req: MergeIntentionsRequest,
    ) -> BoxFuture<'_, Result<String, ApiError>> {
        Box::pin(async move {
            let now_ms = self.clock.now_ms();
            let root = super::root(self);
            let _guard = lock_store();
            let mut records = load_tracked_records(&root, now_ms);
            let target_id = apply_merge_records(&mut records, &req, now_ms)?;
            save_tracked_records(&root, &records)?;
            Ok(target_id)
        })
    }

    fn promote_intention(
        &self,
        req: PromoteIntentionRequest,
    ) -> BoxFuture<'_, Result<String, ApiError>> {
        Box::pin(async move {
            let now_ms = self.clock.now_ms();
            let (_, _, live_goals) = collect_fleet_live_state(self, now_ms);
            let projected_raw = req.projected_id.trim();
            let stripped = projected_raw.strip_prefix("goal:").unwrap_or(projected_raw);
            let matched_goal = req
                .linked_plan_id
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .and_then(|plan_id| live_goals.get(plan_id))
                .or_else(|| {
                    (!stripped.is_empty())
                        .then(|| live_goals.get(stripped))
                        .flatten()
                })
                .or_else(|| {
                    (!projected_raw.is_empty())
                        .then(|| live_goals.get(projected_raw))
                        .flatten()
                });

            let root = super::root(self);
            let _guard = lock_store();
            let mut records = load_tracked_records(&root, now_ms);
            let promoted_id = apply_promote_record(&mut records, &req, matched_goal, now_ms)?;
            save_tracked_records(&root, &records)?;
            Ok(promoted_id)
        })
    }

    fn import_intentions(
        &self,
        incoming: Vec<TrackedIntentionRecord>,
        now_ms: i64,
    ) -> BoxFuture<'_, Result<(), ApiError>> {
        Box::pin(async move {
            let root = super::root(self);
            let _guard = lock_store();
            let existing = load_tracked_records(&root, now_ms);
            let merged = merge_imported(existing, incoming, now_ms);
            save_tracked_records(&root, &merged)?;
            Ok(())
        })
    }
}

/// `GET /intentions` — list tracked intentions, bounded uncaptured activity, and summary.
/// Pass `?include_uncaptured=false` (or `0`) to omit projected `uncaptured_activity` rows.
async fn list_intentions<P: IntentionsPort>(
    State(port): State<P>,
    Query(query): Query<IntentionsQuery>,
) -> Result<Json<Value>, ApiError> {
    let include_uncaptured = !query
        .include_uncaptured
        .as_deref()
        .is_some_and(|v| v == "0" || v.eq_ignore_ascii_case("false"));
    let mut payload = port.list_payload().await?;
    if !include_uncaptured {
        payload.uncaptured_activity.clear();
    } else {
        payload
            .uncaptured_activity
            .truncate(UNCAPTURED_ACTIVITY_MAX);
        for item in &mut payload.uncaptured_activity {
            item.title = clip_chars(&item.title, UNCAPTURED_TITLE_MAX_CHARS);
            item.summary = clip_chars(&item.summary, UNCAPTURED_SNIPPET_MAX_CHARS);
            item.checkpoint = clip_chars(&item.checkpoint, UNCAPTURED_SNIPPET_MAX_CHARS);
        }
    }
    Ok(Json(json!(payload)))
}

/// `GET /intentions/{id}` — load a single intention by id.
async fn get_intention<P: IntentionsPort>(
    State(port): State<P>,
    AxumPath(id): AxumPath<String>,
) -> Result<Json<Value>, ApiError> {
    let trimmed = id.trim();
    if !valid_id(trimmed) {
        return Err(ApiError::new(
            StatusCode::BAD_REQUEST,
            "invalid intention id",
        ));
    }
    let Some(found) = port.find_intention(trimmed.to_string()).await? else {
        return Err(ApiError::new(StatusCode::NOT_FOUND, "intention not found"));
    };
    Ok(Json(json!(found)))
}

/// `PUT /intentions/{id}` — create or update a tracked intention.
async fn put_intention<P: IntentionsPort>(
    State(port): State<P>,
    AxumPath(id): AxumPath<String>,
    body: Bytes,
) -> Result<Json<Value>, ApiError> {
    let id = id.trim().to_string();
    if !valid_id(&id) {
        return Err(ApiError::new(
            StatusCode::BAD_REQUEST,
            "invalid intention id",
        ));
    }
    let req: UpsertIntentionRequest = serde_json::from_slice(&body)
        .map_err(|e| ApiError::new(StatusCode::BAD_REQUEST, format!("invalid JSON: {e}")))?;

    let saved_id = port.upsert_intention(id, req).await?;
    get_intention(State(port), AxumPath(saved_id)).await
}

/// `DELETE /intentions/{id}` — delete a tracked intention.
async fn delete_intention<P: IntentionsPort>(
    State(port): State<P>,
    AxumPath(id): AxumPath<String>,
) -> Result<Json<Value>, ApiError> {
    let trimmed = id.trim();
    if !valid_id(trimmed) {
        return Err(ApiError::new(
            StatusCode::BAD_REQUEST,
            "invalid intention id",
        ));
    }
    let removed_id = port.delete_intention(trimmed.to_string()).await?;
    Ok(Json(json!({ "ok": true, "id": removed_id })))
}

/// `POST /intentions/merge` — merge source intention into target intention.
async fn merge_intentions<P: IntentionsPort>(
    State(port): State<P>,
    body: Bytes,
) -> Result<Json<Value>, ApiError> {
    let req: MergeIntentionsRequest = serde_json::from_slice(&body)
        .map_err(|e| ApiError::new(StatusCode::BAD_REQUEST, format!("invalid JSON: {e}")))?;
    let target_id = port.merge_intentions(req).await?;
    get_intention(State(port), AxumPath(target_id)).await
}

/// `POST /intentions/promote` — promote an uncaptured live goal/plan into a tracked intention.
async fn promote_intention<P: IntentionsPort>(
    State(port): State<P>,
    body: Bytes,
) -> Result<Json<Value>, ApiError> {
    let req: PromoteIntentionRequest = serde_json::from_slice(&body)
        .map_err(|e| ApiError::new(StatusCode::BAD_REQUEST, format!("invalid JSON: {e}")))?;
    let promoted_id = port.promote_intention(req).await?;
    get_intention(State(port), AxumPath(promoted_id)).await
}

/// `POST /intentions/import` — explicitly merge tracked intentions from canonical JSON or register JSON.
async fn import_intentions<P: IntentionsPort>(
    State(port): State<P>,
    body: Bytes,
) -> Result<Json<Value>, ApiError> {
    let now_ms = port.now_ms();
    let incoming = parse_import_payload(&body, now_ms)
        .map_err(|why| ApiError::new(StatusCode::BAD_REQUEST, why))?;
    port.import_intentions(incoming, now_ms).await?;
    list_intentions(State(port), Query(IntentionsQuery::default())).await
}

pub(crate) fn routes_for<P: IntentionsPort>() -> Router<P> {
    Router::new()
        .route("/intentions", get(list_intentions::<P>))
        .route("/intentions/import", post(import_intentions::<P>))
        .route("/intentions/merge", post(merge_intentions::<P>))
        .route("/intentions/promote", post(promote_intention::<P>))
        .route(
            "/intentions/{id}",
            get(get_intention::<P>)
                .put(put_intention::<P>)
                .delete(delete_intention::<P>),
        )
}

pub(super) fn routes() -> Router<App> {
    routes_for::<App>()
}
