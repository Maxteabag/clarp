//! Narrow SOLID dependency-inversion port for the `/network/relay` HTTP router.

use axum::extract::State;
use axum::routing::get;
use axum::{Json, Router};
use futures_util::future::BoxFuture;
use serde_json::Value;

use crate::edge::App;

/// Narrow port required by the relay connector status HTTP router.
pub trait ConnectorPort: Clone + Send + Sync + 'static {
    fn relay_status(&self) -> BoxFuture<'_, Value>;
}

impl ConnectorPort for App {
    fn relay_status(&self) -> BoxFuture<'_, Value> {
        Box::pin(async move { self.connector.status() })
    }
}

async fn status_for<P: ConnectorPort>(State(port): State<P>) -> Json<Value> {
    Json(port.relay_status().await)
}

/// Generic Axum router for `/network/relay` against any [`ConnectorPort`].
pub fn routes_for<P: ConnectorPort>() -> Router<P> {
    Router::new().route("/network/relay", get(status_for::<P>))
}

/// Production router bound to [`App`].
pub fn routes() -> Router<App> {
    routes_for::<App>()
}
