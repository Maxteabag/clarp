//! Native, bearer-authenticated organization gateway for regional Live sessions.
mod config;
pub(crate) use config::credentials;
mod meter;
mod oracle;
mod protocol;
mod relay;

#[cfg(test)]
mod loopback;
#[cfg(test)]
mod metering_tests;

use crate::usage::{check_live_budget, record_live_usage};
use axum::extract::{State, WebSocketUpgrade};
use axum::response::Response;
use axum::routing::get;
use axum::{Extension, Router};
use config::Config;
use http::{header, request::Parts, StatusCode};
use org_core::{authenticate_token, extract_bearer_token, ApiError, AppState};
use std::sync::Arc;
use tokio::task::spawn_blocking;

const LIMIT: usize = 1024 * 1024;

pub(crate) fn router() -> Router<AppState> {
    routes(Config::from_env())
}

fn routes(config: Option<Config>) -> Router<AppState> {
    Router::new()
        .route("/v1/live/gemini/ws", get(upgrade))
        .layer(Extension(config.map(Arc::new)))
}

fn unavailable() -> ApiError {
    ApiError::new(
        StatusCode::SERVICE_UNAVAILABLE,
        "live_unavailable",
        "Live voice unavailable",
    )
}

struct Account {
    state: AppState,
    user: String,
    token: String,
    reservation: std::sync::OnceLock<crate::usage::Reservation>,
}

fn authorized_user(state: &AppState, token: &str) -> Result<String, ApiError> {
    let principal = state.db.with_conn(|conn| authenticate_token(conn, token))?;
    if principal.is_runner || principal.is_external_guest() {
        return Err(ApiError::forbidden(
            "live_forbidden",
            "Organization member required",
        ));
    }
    check_live_budget(state, &principal.user_id)?;
    Ok(principal.user_id)
}

impl Account {
    async fn reserve(self: &Arc<Self>, duration: std::time::Duration) -> Result<(), ()> {
        let account = self.clone();
        spawn_blocking(move || {
            let hold =
                crate::usage::Reservation::acquire(&account.state.db, &account.user, duration)
                    .map_err(|_| ())?;
            account.reservation.set(hold).map_err(|_| ())
        })
        .await
        .map_err(|_| ())?
    }

    async fn check(self: &Arc<Self>) -> Result<(), ()> {
        let account = self.clone();
        spawn_blocking(move || {
            let user = authorized_user(&account.state, &account.token).map_err(|_| ())?;
            (user == account.user).then_some(()).ok_or(())
        })
        .await
        .map_err(|_| ())?
    }

    async fn record(self: &Arc<Self>, charge: meter::Charge) -> Result<(), ()> {
        let account = self.clone();
        let exhausted = spawn_blocking(move || {
            record_live_usage(
                &account.state,
                &account.user,
                &charge.event_id,
                charge.input,
                charge.output,
                charge.cached,
                charge.usd,
                charge.nok,
            )
        })
        .await
        .map_err(|_| ())?
        .map_err(|_| ())?;
        if exhausted {
            return Err(());
        }
        Ok(())
    }
}

async fn upgrade(
    State(state): State<AppState>,
    Extension(config): Extension<Option<Arc<Config>>>,
    ws: WebSocketUpgrade,
    parts: Parts,
) -> Result<Response, ApiError> {
    if parts.headers.contains_key(header::ORIGIN) || parts.uri.query().is_some() {
        return Err(ApiError::forbidden("live_origin", "Native client required"));
    }
    if parts.headers.get_all(header::AUTHORIZATION).iter().count() != 1 {
        return Err(ApiError::unauthorized(
            "live_auth",
            "One bearer token required",
        ));
    }
    let token = extract_bearer_token(&parts)?;
    let (account, config, auth) = spawn_blocking(move || {
        let user = authorized_user(&state, &token)?;
        let config = config.ok_or_else(unavailable)?;
        let auth = config.authorization().ok_or_else(unavailable)?;
        Ok::<_, ApiError>((
            Arc::new(Account {
                state,
                user,
                token,
                reservation: std::sync::OnceLock::new(),
            }),
            config,
            auth,
        ))
    })
    .await
    .map_err(|_| unavailable())??;
    Ok(ws
        .max_message_size(LIMIT)
        .max_frame_size(LIMIT)
        .on_upgrade(move |client| relay::run(client, account, config, auth)))
}
