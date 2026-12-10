//! Narrow SOLID dependency-inversion port for transcription settings, guidance, capabilities,
//! vocabulary budgets, and idempotent result-forgetting HTTP routes.

use axum::body::Bytes;
use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::routing::{delete, get, post};
use axum::{Json, Router};
use clarp_kernel::heard;
use futures_util::future::BoxFuture;
use serde_json::{Map, Value, json};

use crate::edge::{ApiError, App};

/// Narrow port required by the heard/transcription settings & management HTTP router.
pub trait HeardSettingsPort: Clone + Send + Sync + 'static {
    fn capabilities(&self) -> BoxFuture<'_, Result<Value, ApiError>>;

    fn providers(&self) -> BoxFuture<'_, Value>;

    fn set_providers(&self, body: Map<String, Value>) -> BoxFuture<'_, Result<Value, ApiError>>;

    fn vocabulary_budgets(&self) -> BoxFuture<'_, Value>;

    fn get_guidance(&self) -> BoxFuture<'_, Value>;

    fn set_guidance(&self, body: Map<String, Value>) -> BoxFuture<'_, Result<Value, ApiError>>;

    fn forget_result(&self, job: String) -> BoxFuture<'_, ()>;
}

impl HeardSettingsPort for App {
    fn capabilities(&self) -> BoxFuture<'_, Result<Value, ApiError>> {
        Box::pin(async move { super::routes::capabilities_value(self).await })
    }

    fn providers(&self) -> BoxFuture<'_, Value> {
        Box::pin(async move { super::routes::status_value(self) })
    }

    fn set_providers(&self, body: Map<String, Value>) -> BoxFuture<'_, Result<Value, ApiError>> {
        Box::pin(async move { super::routes::set_providers_map(self, body).await })
    }

    fn vocabulary_budgets(&self) -> BoxFuture<'_, Value> {
        Box::pin(async move { super::routes::vocabulary_budgets_value(self) })
    }

    fn get_guidance(&self) -> BoxFuture<'_, Value> {
        Box::pin(async move { super::guidance::guidance_value(self) })
    }

    fn set_guidance(&self, body: Map<String, Value>) -> BoxFuture<'_, Result<Value, ApiError>> {
        Box::pin(async move { super::guidance::set_guidance_map(self, body).await })
    }

    fn forget_result(&self, job: String) -> BoxFuture<'_, ()> {
        Box::pin(async move { super::routes::forget_job(self, job).await })
    }
}

async fn capabilities_for<P: HeardSettingsPort>(
    State(port): State<P>,
) -> Result<Json<Value>, ApiError> {
    port.capabilities().await.map(Json)
}

async fn providers_for<P: HeardSettingsPort>(State(port): State<P>) -> Json<Value> {
    Json(port.providers().await)
}

async fn set_providers_for<P: HeardSettingsPort>(
    State(port): State<P>,
    body: Bytes,
) -> Result<Json<Value>, ApiError> {
    let data = clarp_heard::parse_settings_body(&body)
        .map_err(|why| ApiError::new(StatusCode::BAD_REQUEST, why))?;
    port.set_providers(data).await.map(Json)
}

async fn vocabulary_budgets_for<P: HeardSettingsPort>(State(port): State<P>) -> Json<Value> {
    Json(port.vocabulary_budgets().await)
}

async fn get_guidance_for<P: HeardSettingsPort>(State(port): State<P>) -> Json<Value> {
    Json(port.get_guidance().await)
}

async fn set_guidance_for<P: HeardSettingsPort>(
    State(port): State<P>,
    body: Bytes,
) -> Result<Json<Value>, ApiError> {
    let data = crate::personas::object(&body)?;
    port.set_guidance(data).await.map(Json)
}

async fn forget_for<P: HeardSettingsPort>(
    State(port): State<P>,
    Path(job): Path<String>,
) -> Response {
    let job = match heard::job_id(Some(&job)) {
        Ok(job) => job,
        Err(why) => {
            return (StatusCode::BAD_REQUEST, Json(json!({ "error": why }))).into_response();
        }
    };
    port.forget_result(job).await;
    Json(json!({ "ok": true })).into_response()
}

/// Generic Axum router for heard settings, guidance, capabilities, budgets, and result-forgetting
/// against any [`HeardSettingsPort`].
pub fn settings_routes_for<P: HeardSettingsPort>() -> Router<P> {
    Router::new()
        .route(
            "/transcription-guidance",
            get(get_guidance_for::<P>).post(set_guidance_for::<P>),
        )
        .route("/transcription-results/{job}", delete(forget_for::<P>))
        .route("/transcription-capabilities", get(capabilities_for::<P>))
        .route("/vocab/budgets", get(vocabulary_budgets_for::<P>))
        .route(
            "/transcription-providers",
            get(providers_for::<P>).post(set_providers_for::<P>),
        )
        .route("/transcription-settings", post(set_providers_for::<P>))
}
