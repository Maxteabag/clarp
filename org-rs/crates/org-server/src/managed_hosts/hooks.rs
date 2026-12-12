use axum::http::StatusCode;
use org_core::{
    resolve_and_pin_outbound_url, sha256_hex, validate_outbound_url, ApiError, AppState,
};
use serde::Deserialize;
use serde_json::{json, Value};
use std::time::Duration;

pub(super) fn slug(host: &str) -> String {
    sha256_hex(host.as_bytes())[..20].to_owned()
}

pub(super) fn failure() -> ApiError {
    ApiError::new(
        StatusCode::BAD_GATEWAY,
        "host_hook_failed",
        "Host service unavailable",
    )
}

fn identity(state: &AppState, user: &str, host: &str) -> Value {
    json!({"org_id":state.org_id,"user_id":user,"host_id":host,"slug":slug(host)})
}

async fn post(state: &AppState, url: &str, body: Value) -> Result<reqwest::Response, ApiError> {
    let token = state
        .host_hooks
        .token
        .as_deref()
        .filter(|t| !t.is_empty() && t.bytes().all(|b| b.is_ascii_graphic()))
        .ok_or_else(failure)?;
    let target = match &state.host_hooks.private_ip {
        Some(pin) => crate::operator_target::pinned(url, pin.parse().map_err(|_| failure())?)
            .ok_or_else(failure)?,
        None => resolve_and_pin_outbound_url(url, state.allow_loopback_outbound)
            .await
            .map_err(|_| failure())?,
    };
    let response = target
        .client
        .post(target.url)
        .bearer_auth(token)
        .json(&body)
        .send()
        .await
        .map_err(|_| failure())?;
    // An asynchronous receipt never grants a member access or proves a stop.
    if response.status() == StatusCode::ACCEPTED {
        return Err(ApiError::new(
            StatusCode::SERVICE_UNAVAILABLE,
            "host_preparing",
            "Your managed Host is still being prepared. Please try again shortly.",
        ));
    }
    if !response.status().is_success() {
        return Err(failure());
    }
    Ok(response)
}

pub(super) async fn stop(state: &AppState, user: &str, host: &str) -> Result<(), ApiError> {
    let url = state
        .host_hooks
        .deprovision
        .as_deref()
        .ok_or_else(failure)?;
    let reply = tokio::time::timeout(
        Duration::from_secs(30),
        post(state, url, identity(state, user, host)),
    )
    .await
    .map_err(|_| failure())??;
    // Only the two documented acknowledgements confirm the stop. Preserve
    // the retry job on ambiguous success statuses (including 201 and 206).
    match reply.status() {
        StatusCode::OK | StatusCode::NO_CONTENT => Ok(()),
        _ => Err(failure()),
    }
}

#[derive(Deserialize)]
pub(super) struct Created {
    pub host_url: String,
    pub host_token: String,
}

pub(super) async fn provision(
    state: &AppState,
    user: &str,
    host: &str,
    org_token: &str,
    developer: bool,
) -> Result<Created, ApiError> {
    let url = state.host_hooks.provision.as_deref().ok_or_else(failure)?;
    let mut body = identity(state, user, host);
    body["host_name"] = json!(format!("ca-pod-host-{}", slug(host)));
    body["org_token"] = json!(org_token);
    body["developer"] = json!(developer);
    let mut response = post(state, url, body).await?;
    let mut bytes = Vec::new();
    while let Some(chunk) = response.chunk().await.map_err(|_| failure())? {
        if bytes.len() + chunk.len() > 64 * 1024 {
            return Err(failure());
        }
        bytes.extend_from_slice(&chunk);
    }
    let mut created: Created = serde_json::from_slice(&bytes).map_err(|_| failure())?;
    let token = &created.host_token;
    let url = validate_outbound_url(&created.host_url, state.allow_loopback_outbound)
        .map_err(|_| failure())?;
    if token.is_empty()
        || !token.bytes().all(|b| b.is_ascii_graphic())
        || Some(token) == state.host_hooks.token.as_ref()
        || token == org_token
        || url.query().is_some()
        || url.fragment().is_some()
        || url.port() == Some(0)
        || created.host_url.contains(token)
        || created.host_url.contains(org_token)
    {
        return Err(failure());
    }
    created.host_url = url.as_str().trim_end_matches('/').to_owned();
    Ok(created)
}
