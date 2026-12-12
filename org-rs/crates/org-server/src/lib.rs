pub mod activity;
pub mod artifacts;
pub mod audit;
pub mod auth;
mod connectors;
mod gateway;
mod live;
pub mod managed_hosts;
mod members;
pub mod oidc;
mod operator_target;
pub mod policy;
pub mod routing;
pub mod scim;
pub mod sharing;
mod usage;

use axum::extract::State;
use axum::routing::get;
use axum::{Json, Router};
use org_core::AppState;
use serde_json::{json, Value};

pub fn build_app(state: AppState) -> Router {
    try_build_app(state).expect("initialize Org routes")
}

pub fn try_build_app(state: AppState) -> Result<Router, org_core::ApiError> {
    activity::initialize(&state)?;
    Ok(Router::new()
        .route("/healthz", get(healthz))
        .merge(auth::router())
        .merge(connectors::router())
        .merge(oidc::router())
        .merge(scim::router())
        .merge(routing::router())
        .merge(managed_hosts::router())
        .merge(activity::router())
        .merge(policy::router())
        .merge(sharing::router())
        .merge(usage::router())
        .merge(gateway::router())
        .merge(artifacts::router())
        .merge(audit::router())
        .merge(live::router())
        .merge(org_mcp::router())
        .merge(org_rooms::router())
        .merge(org_agents::router())
        .with_state(state))
}

async fn healthz(State(state): State<AppState>) -> Json<Value> {
    Json(json!({
        "ok": true,
        "org_id": state.org_id,
        "org_name": state.org_name,
        "public_key": state.signing_key.public_key_b64(),
        "version": "1",
    }))
}
