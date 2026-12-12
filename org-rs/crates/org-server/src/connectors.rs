//! Recheck the bearer inside each writer transaction, including after
//! discovery, code exchange, refresh and upstream execution.
use crate::members::Session;
use axum::{
    body::Bytes,
    extract::{OriginalUri, State},
    http::Method,
    response::Response,
    routing::get,
    Router,
};
use org_core::AppState;
use pod_oauth::{Access, Error, Identity, Result};
use rusqlite::Connection;

impl Access for Session {
    fn identify(&self, db: &Connection) -> Result<Identity> {
        let user = self.principal(db).map_err(|_| Error::Unauthorized)?;
        if user.is_external_guest() || user.is_runner {
            return Err(Error::Forbidden);
        }
        let manage = user.is_org_admin() && user.device_id.is_some() && user.host_id.is_none();
        Ok(Identity {
            origin: match (&user.host_id, &user.device_id) {
                (Some(host), _) => format!("host:{host}"),
                (_, Some(device)) => format!("device:{device}"),
                _ => return Err(Error::Forbidden),
            },
            user: user.user_id,
            manage,
            agent: user.host_id,
            org: true,
        })
    }
}
async fn dispatch(
    State(state): State<AppState>,
    session: Session,
    method: Method,
    OriginalUri(uri): OriginalUri,
    body: Bytes,
) -> Response {
    let path = uri
        .path()
        .strip_prefix("/v1/connectors")
        .unwrap_or("")
        .trim_start_matches('/');
    state
        .connectors
        .respond(&session, method.as_str(), path, &body)
        .await
}
pub(crate) fn router() -> Router<AppState> {
    Router::new()
        .route("/v1/connectors", get(dispatch))
        .route(
            "/v1/connectors/{id}",
            get(dispatch).put(dispatch).delete(dispatch).post(dispatch),
        )
        .route("/v1/connectors/{id}/{action}", get(dispatch).post(dispatch))
}
