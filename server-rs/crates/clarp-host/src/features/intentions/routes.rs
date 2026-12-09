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
    MergeIntentionsRequest, PromoteIntentionRequest, UpsertIntentionRequest,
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
use serde::Deserialize;
use serde_json::{Value, json};

use super::live::{build_intentions_payload, collect_fleet_live_state, find_intention_view};
use crate::edge::{ApiError, App};

#[derive(Debug, Default, Deserialize)]
pub(super) struct IntentionsQuery {
    pub(super) include_uncaptured: Option<String>,
}

/// `GET /intentions` — list tracked intentions, bounded uncaptured activity, and summary.
/// Pass `?include_uncaptured=false` (or `0`) to omit projected `uncaptured_activity` rows.
async fn list_intentions(
    State(app): State<App>,
    Query(query): Query<IntentionsQuery>,
) -> Result<Json<Value>, ApiError> {
    let include_uncaptured = !query
        .include_uncaptured
        .as_deref()
        .is_some_and(|v| v == "0" || v.eq_ignore_ascii_case("false"));
    let mut payload = build_intentions_payload(&app);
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
async fn get_intention(
    State(app): State<App>,
    AxumPath(id): AxumPath<String>,
) -> Result<Json<Value>, ApiError> {
    let trimmed = id.trim();
    if !valid_id(trimmed) {
        return Err(ApiError::new(
            StatusCode::BAD_REQUEST,
            "invalid intention id",
        ));
    }
    let Some(found) = find_intention_view(&app, trimmed) else {
        return Err(ApiError::new(StatusCode::NOT_FOUND, "intention not found"));
    };
    Ok(Json(json!(found)))
}

/// `PUT /intentions/{id}` — create or update a tracked intention.
async fn put_intention(
    State(app): State<App>,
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

    let now_ms = app.clock.now_ms();
    let root = super::root(&app);
    let saved_id = {
        let _guard = lock_store();
        let mut records = load_tracked_records(&root, now_ms);
        let saved_id = apply_upsert_record(&mut records, &id, req, now_ms)?;
        save_tracked_records(&root, &records)?;
        saved_id
    };

    get_intention(State(app), AxumPath(saved_id)).await
}

/// `DELETE /intentions/{id}` — delete a tracked intention.
async fn delete_intention(
    State(app): State<App>,
    AxumPath(id): AxumPath<String>,
) -> Result<Json<Value>, ApiError> {
    let trimmed = id.trim();
    if !valid_id(trimmed) {
        return Err(ApiError::new(
            StatusCode::BAD_REQUEST,
            "invalid intention id",
        ));
    }
    let now_ms = app.clock.now_ms();
    let root = super::root(&app);
    let removed_id = {
        let _guard = lock_store();
        let mut records = load_tracked_records(&root, now_ms);
        let removed_id = delete_record(&mut records, trimmed)?;
        save_tracked_records(&root, &records)?;
        removed_id
    };
    Ok(Json(json!({ "ok": true, "id": removed_id })))
}

/// `POST /intentions/merge` — merge source intention into target intention.
async fn merge_intentions(State(app): State<App>, body: Bytes) -> Result<Json<Value>, ApiError> {
    let req: MergeIntentionsRequest = serde_json::from_slice(&body)
        .map_err(|e| ApiError::new(StatusCode::BAD_REQUEST, format!("invalid JSON: {e}")))?;
    let now_ms = app.clock.now_ms();
    let root = super::root(&app);
    let target_id = {
        let _guard = lock_store();
        let mut records = load_tracked_records(&root, now_ms);
        let target_id = apply_merge_records(&mut records, &req, now_ms)?;
        save_tracked_records(&root, &records)?;
        target_id
    };
    get_intention(State(app), AxumPath(target_id)).await
}

/// `POST /intentions/promote` — promote an uncaptured live goal/plan into a tracked intention.
async fn promote_intention(State(app): State<App>, body: Bytes) -> Result<Json<Value>, ApiError> {
    let req: PromoteIntentionRequest = serde_json::from_slice(&body)
        .map_err(|e| ApiError::new(StatusCode::BAD_REQUEST, format!("invalid JSON: {e}")))?;
    let now_ms = app.clock.now_ms();
    let (_, _, live_goals) = collect_fleet_live_state(&app, now_ms);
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

    let root = super::root(&app);
    let promoted_id = {
        let _guard = lock_store();
        let mut records = load_tracked_records(&root, now_ms);
        let promoted_id = apply_promote_record(&mut records, &req, matched_goal, now_ms)?;
        save_tracked_records(&root, &records)?;
        promoted_id
    };
    get_intention(State(app), AxumPath(promoted_id)).await
}

/// `POST /intentions/import` — explicitly merge tracked intentions from canonical JSON or register JSON.
async fn import_intentions(State(app): State<App>, body: Bytes) -> Result<Json<Value>, ApiError> {
    let now_ms = app.clock.now_ms();
    let incoming = parse_import_payload(&body, now_ms)
        .map_err(|why| ApiError::new(StatusCode::BAD_REQUEST, why))?;
    let root = super::root(&app);
    {
        let _guard = lock_store();
        let existing = load_tracked_records(&root, now_ms);
        let merged = merge_imported(existing, incoming, now_ms);
        save_tracked_records(&root, &merged)?;
    }
    list_intentions(State(app), Query(IntentionsQuery::default())).await
}

pub(super) fn routes() -> Router<App> {
    Router::new()
        .route("/intentions", get(list_intentions))
        .route("/intentions/import", post(import_intentions))
        .route("/intentions/merge", post(merge_intentions))
        .route("/intentions/promote", post(promote_intention))
        .route(
            "/intentions/{id}",
            get(get_intention)
                .put(put_intention)
                .delete(delete_intention),
        )
}
