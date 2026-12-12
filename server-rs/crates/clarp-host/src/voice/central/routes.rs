use axum::body::Bytes;
use axum::extract::{Extension, State};
use axum::http::{HeaderMap, StatusCode};
use axum::routing::{get, post};
use axum::{Json, Router};
use serde::Deserialize;
use serde_json::Value;

use super::{Central, ENGINE, Error};
use crate::edge::{ApiError, App, Presented, Principal};
use crate::pairing::Scope;

pub(crate) fn routes() -> Router<App> {
    Router::new()
        .route("/audio-central/claim", post(claim))
        .route("/audio-central/status", get(status))
        .route("/audio-central/disconnect", post(disconnect))
}

pub(crate) fn allowed(principal: &Principal, presented: Presented, headers: &HeaderMap) -> bool {
    presented == Presented::Header
        && !principal.is_agent_request(headers)
        && matches!(
            principal,
            Principal::Administrator
                | Principal::Device {
                    scope: Scope::Full,
                    ..
                }
        )
}

impl Error {
    pub(crate) fn response(self) -> ApiError {
        let status = match self {
            Self::Claim | Self::Voice | Self::Origin => StatusCode::BAD_REQUEST,
            Self::Conflict | Self::Pending | Self::Revoked | Self::Duplicate => {
                StatusCode::CONFLICT
            }
            Self::Storage => StatusCode::SERVICE_UNAVAILABLE,
            Self::Busy => StatusCode::TOO_MANY_REQUESTS,
            Self::Quota => StatusCode::PAYMENT_REQUIRED,
            Self::Entitlement => StatusCode::FORBIDDEN,
            Self::Upstream => StatusCode::BAD_GATEWAY,
        };
        ApiError::new(status, self.code())
    }
}

type Reply = Result<Json<Value>, ApiError>;

async fn perform(
    app: App,
    principal: Principal,
    presented: Presented,
    headers: HeaderMap,
    work: impl FnOnce(&Central) -> super::Result<Value> + Send + 'static,
) -> Reply {
    if !allowed(&principal, presented, &headers) {
        return Err(ApiError::new(
            StatusCode::FORBIDDEN,
            "full device bearer required",
        ));
    }
    tokio::task::spawn_blocking(move || {
        let central = &app.mouth.central;
        let before = central.available();
        let result = work(central);
        if before != central.available() {
            app.hub
                .publish(crate::profile::changed_for_all(), app.clock.now_ms());
        }
        result.map(Json).map_err(Error::response)
    })
    .await
    .map_err(|_| Error::Storage.response())?
}

#[derive(Deserialize)]
struct Claim {
    claim_code: String,
    central_url: String,
}

async fn claim(
    State(app): State<App>,
    Extension(principal): Extension<Principal>,
    Extension(presented): Extension<Presented>,
    headers: HeaderMap,
    body: Bytes,
) -> Reply {
    perform(app, principal, presented, headers, move |central| {
        if body.len() > 4096 {
            return Err(Error::Claim);
        }
        let input: Claim = serde_json::from_slice(&body).map_err(|_| Error::Claim)?;
        central.claim(&input.claim_code, &input.central_url)
    })
    .await
}

async fn status(
    State(app): State<App>,
    Extension(principal): Extension<Principal>,
    Extension(presented): Extension<Presented>,
    headers: HeaderMap,
) -> Reply {
    let mouth = app.mouth.clone();
    perform(app, principal, presented, headers, move |central| {
        central.status(crate::owner::voices(&mouth.owners()).provider == ENGINE)
    })
    .await
}

async fn disconnect(
    State(app): State<App>,
    Extension(principal): Extension<Principal>,
    Extension(presented): Extension<Presented>,
    headers: HeaderMap,
) -> Reply {
    perform(app, principal, presented, headers, Central::disconnect).await
}

pub(crate) fn preview_error(code: &str) -> Option<ApiError> {
    if code == "audio_central_forbidden" {
        return Some(ApiError::new(StatusCode::FORBIDDEN, code));
    }
    [
        Error::Voice,
        Error::Storage,
        Error::Revoked,
        Error::Pending,
        Error::Conflict,
        Error::Busy,
        Error::Duplicate,
        Error::Quota,
        Error::Entitlement,
        Error::Upstream,
    ]
    .into_iter()
    .find(|e| e.code() == code)
    .map(Error::response)
}
