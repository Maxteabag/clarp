//! SOLID port trait and generic Axum router for `/audio/*` and `/clips/*`.

use std::collections::HashMap;

use axum::body::Bytes;
use axum::extract::{Path, Query, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::Response;
use axum::routing::{get, post};
use axum::{Json, Router};
use clarp_kernel::python;
use clarp_kernel::spoken::{self, Meant};
use futures_util::future::BoxFuture;
use serde_json::{Map, Value};

use crate::edge::{ApiError, App};

use super::routes::{
    ack_for_app, audio_for_app, clip_complete_for_app, clip_stream_for_app, of_message_for_app,
    recoverable_for_app,
};
use super::serve::plain;

/// Narrow async port backing `/audio/*` and `/clips/*`.
pub trait VoiceClipsPort: Clone + Send + Sync + 'static {
    fn audio(&self, name: String, headers: HeaderMap) -> BoxFuture<'_, Response>;

    fn clip_stream(&self, clip: Option<u64>, headers: HeaderMap) -> BoxFuture<'_, Response>;

    fn clip_complete(&self, clip: u64, headers: HeaderMap) -> BoxFuture<'_, Response>;

    fn ack(
        &self,
        said: Map<String, Value>,
        status: String,
        meant: Meant,
        url: String,
        error: Option<String>,
    ) -> BoxFuture<'_, Result<Value, ApiError>>;

    fn recoverable(&self, session: String) -> BoxFuture<'_, Result<Value, ApiError>>;

    fn of_message(
        &self,
        session: String,
        message_id: String,
    ) -> BoxFuture<'_, Result<Value, ApiError>>;
}

impl VoiceClipsPort for App {
    fn audio(&self, name: String, headers: HeaderMap) -> BoxFuture<'_, Response> {
        Box::pin(async move { audio_for_app(self, name, headers).await })
    }

    fn clip_stream(&self, clip: Option<u64>, headers: HeaderMap) -> BoxFuture<'_, Response> {
        Box::pin(async move { clip_stream_for_app(self, clip, headers).await })
    }

    fn clip_complete(&self, clip: u64, headers: HeaderMap) -> BoxFuture<'_, Response> {
        Box::pin(async move { clip_complete_for_app(self, clip, headers).await })
    }

    fn ack(
        &self,
        said: Map<String, Value>,
        status: String,
        meant: Meant,
        url: String,
        error: Option<String>,
    ) -> BoxFuture<'_, Result<Value, ApiError>> {
        Box::pin(async move { ack_for_app(self, said, &status, meant, &url, error.as_deref()).await })
    }

    fn recoverable(&self, session: String) -> BoxFuture<'_, Result<Value, ApiError>> {
        Box::pin(async move { recoverable_for_app(self, &session).await })
    }

    fn of_message(
        &self,
        session: String,
        message_id: String,
    ) -> BoxFuture<'_, Result<Value, ApiError>> {
        Box::pin(async move { of_message_for_app(self, &session, &message_id).await })
    }
}

async fn nothing_named() -> Response {
    plain(StatusCode::FORBIDDEN, "forbidden")
}

async fn audio_for<P: VoiceClipsPort>(
    State(port): State<P>,
    Path(name): Path<String>,
    headers: HeaderMap,
) -> Response {
    if matches!(name.as_str(), "" | ".") || name.split('/').any(|part| part == "..") {
        return plain(StatusCode::FORBIDDEN, "forbidden");
    }
    if name.contains(['/', '\0']) {
        return plain(StatusCode::NOT_FOUND, "not found");
    }
    port.audio(name, headers).await
}

async fn clip_stream_for<P: VoiceClipsPort>(
    State(port): State<P>,
    Path(clip): Path<String>,
    headers: HeaderMap,
) -> Response {
    let Some(number) = python::int(&clip) else {
        return plain(StatusCode::BAD_REQUEST, "bad clip id");
    };
    let clip = u64::try_from(number).ok();
    port.clip_stream(clip, headers).await
}

async fn clip_complete_for<P: VoiceClipsPort>(
    State(port): State<P>,
    Path(clip): Path<String>,
    headers: HeaderMap,
) -> Response {
    let Some(number) = python::int(&clip) else {
        return plain(StatusCode::BAD_REQUEST, "bad clip id");
    };
    let Ok(clip) = u64::try_from(number) else {
        return plain(StatusCode::NOT_FOUND, "not found");
    };
    port.clip_complete(clip, headers).await
}

fn bad(why: &str) -> ApiError {
    ApiError::new(StatusCode::BAD_REQUEST, why)
}

async fn ack_for<P: VoiceClipsPort>(
    State(port): State<P>,
    body: Bytes,
) -> Result<Json<Value>, ApiError> {
    let said: Map<String, Value> = if body.is_empty() {
        Map::new()
    } else {
        match serde_json::from_slice(&body) {
            Ok(Value::Object(said)) => said,
            _ => return Err(bad("bad json")),
        }
    };
    let status = crate::edge::body_text(&said, "status")?.to_owned();
    let meant = spoken::clip_meant(said.get("clip_id")).map_err(|_| bad("bad clip_id"))?;
    let url = crate::edge::body_text(&said, "url")?.to_owned();
    let error = crate::edge::body_text(&said, "error")?;
    let error = (!error.is_empty()).then(|| error.to_owned());
    if !spoken::PLAYED.contains(&status.as_str()) {
        return Err(bad("bad status"));
    }
    port.ack(said, status, meant, url, error).await.map(Json)
}

async fn recoverable_for<P: VoiceClipsPort>(
    State(port): State<P>,
    Query(asked): Query<HashMap<String, String>>,
) -> Result<Json<Value>, ApiError> {
    let session = asked
        .get("session")
        .map_or("", |session| session.trim())
        .to_owned();
    port.recoverable(session).await.map(Json)
}

async fn of_message_for<P: VoiceClipsPort>(
    State(port): State<P>,
    Query(asked): Query<HashMap<String, String>>,
) -> Result<Json<Value>, ApiError> {
    let given = |name: &str| asked.get(name).map_or("", |value| value.trim());
    let (session, message) = (given("session"), given("message_id"));
    let too_long = session.chars().count() > 256 || message.chars().count() > 1024;
    if session.is_empty() || message.is_empty() || too_long {
        return Err(bad("session and message_id required"));
    }
    port.of_message(session.to_owned(), message.to_owned())
        .await
        .map(Json)
}

/// Builds the `/audio/*` and `/clips/*` router against any [`VoiceClipsPort`] implementation.
pub fn routes_for<P: VoiceClipsPort>() -> Router<P> {
    Router::new()
        .route("/audio/", get(nothing_named))
        .route("/audio/{*name}", get(audio_for::<P>))
        .route("/clips/ack", post(ack_for::<P>))
        .route("/clips/recoverable", get(recoverable_for::<P>))
        .route("/clips/message", get(of_message_for::<P>))
        .route("/clips/{clip}/stream", get(clip_stream_for::<P>))
        .route("/clips/{clip}/complete.mp3", get(clip_complete_for::<P>))
}
