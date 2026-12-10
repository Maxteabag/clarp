//! Vocabulary administration publishes the complete kernel book through the fleet.
//! Compiled clip and stream runs are separate records in the kept store.
use crate::edge::{ApiError, App};
use axum::{
    Json, Router,
    body::Bytes,
    extract::{Query, State},
    http::{HeaderMap, StatusCode, Uri},
    response::Response,
    routing::{get, post},
};
use serde_json::{Value, json};
use std::collections::HashMap;
pub(crate) mod audio;
mod compile;
pub(crate) mod judge;
mod port;
pub(crate) mod store;
pub(crate) mod workspace;
pub(crate) use compile::{compile, stream_run};
pub use port::VocabularyPort;
pub(crate) use store::Desk;

async fn view<P: VocabularyPort>(
    State(port): State<P>,
    uri: Uri,
    Query(query): Query<HashMap<String, String>>,
) -> Result<Json<Value>, ApiError> {
    if uri.path() == "/vocab/preview" {
        let word = |k: &str| query.get(k).map_or("", String::as_str);
        let delegated = clarp_kernel::heard::truthy(Some(word("delegated")));
        return port
            .preview(word("session").into(), word("model").into(), delegated)
            .await
            .map(Json);
    }
    port.perform(
        uri.path().trim_start_matches("/vocab/").into(),
        json!(query),
        false,
    )
    .await
    .map(Json)
}

async fn edit<P: VocabularyPort>(
    State(port): State<P>,
    uri: Uri,
    body: Bytes,
) -> Result<Json<Value>, ApiError> {
    let data: Value = serde_json::from_slice(&body)
        .ok()
        .filter(Value::is_object)
        .ok_or_else(|| ApiError::new(StatusCode::BAD_REQUEST, "bad json"))?;
    port.perform(uri.path().trim_start_matches("/vocab/").into(), data, true)
        .await
        .map(Json)
}

async fn get_judgment_settings<P: VocabularyPort>(State(port): State<P>) -> Json<Value> {
    Json(port.judgment_settings().await)
}

async fn set_judgment_settings<P: VocabularyPort>(
    State(port): State<P>,
    body: Bytes,
) -> Result<Json<Value>, ApiError> {
    let data: Value = serde_json::from_slice(&body)
        .ok()
        .filter(Value::is_object)
        .ok_or_else(|| ApiError::new(StatusCode::BAD_REQUEST, "bad json"))?;
    let changes = clarp_vocabulary::judge::validate_settings_patch(&data)
        .map_err(|why| ApiError::new(StatusCode::BAD_REQUEST, why))?;
    port.update_judgment_settings(changes).await.map(Json)
}

async fn get_transcription_audio<P: VocabularyPort>(
    State(port): State<P>,
    Query(query): Query<HashMap<String, String>>,
    headers: HeaderMap,
) -> Result<Response, ApiError> {
    let trace = query.get("trace_id").cloned().unwrap_or_default();
    let (meta, bytes) = port
        .load_retained_audio(trace)
        .await
        .ok_or_else(|| ApiError::new(StatusCode::NOT_FOUND, "no retained audio for that trace"))?;
    let range = crate::media::header_text(&headers, "range");
    port::audio_response(&meta, bytes, &range)
}

/// Generic SOLID router for vocabulary administration, judgment settings, and retained audio.
pub fn routes_for<P: VocabularyPort>() -> Router<P> {
    let mut routes = Router::new()
        .route(
            "/judgments/settings",
            get(get_judgment_settings::<P>).post(set_judgment_settings::<P>),
        )
        .route("/transcription-audio", get(get_transcription_audio::<P>));
    for path in ["/vocab/packs", "/vocab/terms", "/vocab/profiles"] {
        routes = routes.route(path, get(view::<P>).post(edit::<P>));
    }
    for path in [
        "/vocab/profile",
        "/vocab/assignments",
        "/vocab/runs",
        "/vocab/run",
        "/vocab/preview",
    ] {
        routes = routes.route(path, get(view::<P>));
    }
    for path in [
        "/vocab/packs/update",
        "/vocab/packs/delete",
        "/vocab/terms/update",
        "/vocab/terms/delete",
        "/vocab/profiles/delete",
        "/vocab/profiles/workspace",
        "/vocab/profiles/packs",
        "/vocab/profiles/packs/remove",
        "/vocab/assign",
        "/vocab/unassign",
    ] {
        routes = routes.route(path, post(edit::<P>));
    }
    routes
}

pub fn routes() -> Router<App> {
    routes_for::<App>()
}
