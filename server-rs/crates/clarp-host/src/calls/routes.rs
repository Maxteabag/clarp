use std::collections::HashMap;

use axum::body::Bytes;
use axum::extract::{Query, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Extension, Json, Router};
use clarp_calls::policy::{self as call_policy, CallAction, CallPrincipal};
use clarp_kernel::calls::{ADMINISTRATOR, Refused};
use serde_json::Value;

use super::port::CallsPort;
use super::{live, opening};
use crate::agent::Unavailable;
use crate::edge::{ApiError, App, Principal};
use crate::pairing::Scope;

fn call_api_error(refusal: call_policy::CallRefusal) -> ApiError {
    let status = StatusCode::from_u16(refusal.status).unwrap_or(StatusCode::BAD_REQUEST);
    ApiError::new(status, refusal.error)
}

/// Who asks, as the calls know a caller: a phone by its id, or the administrator. A phone
/// that may only read and send has no call.
pub fn caller(principal: &Principal) -> Result<String, ApiError> {
    let call_principal = match principal {
        Principal::Administrator => CallPrincipal::Administrator,
        Principal::Tools => CallPrincipal::Tools,
        Principal::Device {
            device_id,
            scope: Scope::Full,
        } => CallPrincipal::FullDevice(device_id),
        Principal::Device { .. } => CallPrincipal::LimitedDevice,
    };
    let resolved = call_policy::resolve_caller(call_principal).map_err(call_api_error)?;
    if resolved.via_agent_token {
        eprintln!("clarp-host: agent token accessed call route");
    }
    Ok(resolved.caller)
}

pub(super) fn answered(asked: Result<Result<Value, Refused>, Unavailable>) -> Response {
    match asked {
        Ok(Ok(answer)) => Json(answer).into_response(),
        Ok(Err(refused)) => {
            let status = StatusCode::from_u16(refused.status).unwrap_or(StatusCode::CONFLICT);
            (status, Json(refused.body)).into_response()
        }
        Err(unavailable) => ApiError::from(unavailable).into_response(),
    }
}

/// A field as the text the Python Host makes of it (`str(value or "")`).
pub(super) fn text(said: &Value, key: &str) -> String {
    call_policy::extract_text(said, key)
}

fn body(bytes: &Bytes) -> Value {
    call_policy::parse_json_body(bytes)
}

async fn snapshot<P: CallsPort>(
    State(port): State<P>,
    Extension(principal): Extension<Principal>,
    Query(asked): Query<HashMap<String, String>>,
) -> Response {
    let caller = match caller(&principal) {
        Ok(caller) => caller,
        Err(refused) => return refused.into_response(),
    };
    let named = match caller.as_str() {
        ADMINISTRATOR => asked.get("principal").cloned().unwrap_or_default(),
        _ => String::new(),
    };
    answered(port.snapshot(caller, named).await)
}

async fn start<P: CallsPort>(
    State(port): State<P>,
    Extension(principal): Extension<Principal>,
    bytes: Bytes,
) -> Response {
    let caller = match caller(&principal) {
        Ok(caller) => caller,
        Err(refused) => return refused.into_response(),
    };
    let said = body(&bytes);
    let parsed = match call_policy::validate_start_request(&said) {
        Ok(parsed) => parsed,
        Err(refusal) => return call_api_error(refusal).into_response(),
    };
    answered(port.start(caller, parsed).await)
}

async fn change<P: CallsPort>(
    State(port): State<P>,
    Extension(principal): Extension<Principal>,
    action: String,
    bytes: Bytes,
) -> Response {
    let caller = match caller(&principal) {
        Ok(caller) => caller,
        Err(refused) => return refused.into_response(),
    };
    let said = body(&bytes);
    let parsed = match call_policy::validate_change_request(&said) {
        Ok(parsed) => parsed,
        Err(refusal) => return call_api_error(refusal).into_response(),
    };
    let asked = if action == CallAction::End.as_str() {
        port.end(caller, parsed).await
    } else {
        port.change(caller, action, parsed).await
    };
    answered(asked)
}

/// Who asks about a ring, and what the request says: an object, or the refusal.
pub(super) fn ring_asked(principal: &Principal, bytes: &Bytes) -> Result<(String, Value), ApiError> {
    let caller = caller(principal)?;
    let said = body(bytes);
    if !said.is_object() {
        return Err(ApiError::new(StatusCode::BAD_REQUEST, "bad json"));
    }
    Ok((caller, said))
}

async fn ring<P: CallsPort>(
    State(port): State<P>,
    Extension(principal): Extension<Principal>,
    bytes: Bytes,
) -> Response {
    let said = match ring_asked(&principal, &bytes) {
        Ok((_, said)) => said,
        Err(refused) => return refused.into_response(),
    };
    answered(port.ring(said).await)
}

async fn ring_look<P: CallsPort>(
    State(port): State<P>,
    Extension(principal): Extension<Principal>,
    Query(asked): Query<HashMap<String, String>>,
) -> Response {
    let caller = match caller(&principal) {
        Ok(caller) => caller,
        Err(refused) => return refused.into_response(),
    };
    let ring_id = asked.get("ring_id").cloned().unwrap_or_default();
    answered(port.ring_look(caller, ring_id).await)
}

async fn ring_answer<P: CallsPort>(
    State(port): State<P>,
    Extension(principal): Extension<Principal>,
    headers: axum::http::HeaderMap,
    bytes: Bytes,
) -> Response {
    let (caller, said) = match ring_asked(&principal, &bytes) {
        Ok(asked) => asked,
        Err(refused) => return refused.into_response(),
    };
    let ring_id = text(&said, "ring_id");
    answered(port.ring_answer(caller, ring_id, said, headers).await)
}

async fn ring_decline<P: CallsPort>(
    State(port): State<P>,
    Extension(principal): Extension<Principal>,
    bytes: Bytes,
) -> Response {
    let (caller, said) = match ring_asked(&principal, &bytes) {
        Ok(asked) => asked,
        Err(refused) => return refused.into_response(),
    };
    let ring_id = text(&said, "ring_id");
    answered(port.ring_decline(caller, ring_id).await)
}

async fn ring_cancel<P: CallsPort>(
    State(port): State<P>,
    Extension(principal): Extension<Principal>,
    bytes: Bytes,
) -> Response {
    let said = match ring_asked(&principal, &bytes) {
        Ok((_, said)) => said,
        Err(refused) => return refused.into_response(),
    };
    let ring_id = text(&said, "ring_id");
    answered(port.ring_cancel(ring_id).await)
}

async fn ring_settings<P: CallsPort>(
    State(port): State<P>,
    Extension(principal): Extension<Principal>,
) -> Response {
    if let Err(refused) = caller(&principal) {
        return refused.into_response();
    }
    answered(port.ring_settings().await)
}

async fn ring_settings_change<P: CallsPort>(
    State(port): State<P>,
    Extension(principal): Extension<Principal>,
    bytes: Bytes,
) -> Response {
    let said = match ring_asked(&principal, &bytes) {
        Ok((_, said)) => said,
        Err(refused) => return refused.into_response(),
    };
    answered(port.ring_settings_change(said).await)
}

async fn ring_voip_token<P: CallsPort>(
    State(port): State<P>,
    Extension(principal): Extension<Principal>,
    bytes: Bytes,
) -> Response {
    let (caller, said) = match ring_asked(&principal, &bytes) {
        Ok(asked) => asked,
        Err(refused) => return refused.into_response(),
    };
    let (token, environment) = (text(&said, "token"), text(&said, "environment"));
    let modes = said["supported_conversation_modes"].clone();
    answered(port.ring_voip_token(caller, token, environment, modes).await)
}

/// Generic SOLID router for group-call and ring control routes.
pub fn routes_for<P: CallsPort>() -> Router<P> {
    let changes = CallAction::ALL;
    let router = Router::new()
        .route("/calls", get(snapshot::<P>).post(start::<P>))
        .route("/calls/ring", get(ring_look::<P>).post(ring::<P>))
        .route("/calls/ring/answer", post(ring_answer::<P>))
        .route("/calls/ring/decline", post(ring_decline::<P>))
        .route("/calls/ring/cancel", post(ring_cancel::<P>))
        .route(
            "/calls/ring/settings",
            get(ring_settings::<P>).post(ring_settings_change::<P>),
        )
        .route("/calls/ring/voip-token", post(ring_voip_token::<P>));
    changes.iter().fold(router, |router, action| {
        let (path, action) = (format!("/calls/{action}"), (*action).to_string());
        let change = move |port: State<P>, principal: Extension<Principal>, bytes: Bytes| {
            change(port, principal, action.clone(), bytes)
        };
        router.route(&path, post(change))
    })
}

pub fn routes() -> Router<App> {
    let router = routes_for::<App>().route("/calls/ring/opening", post(opening::claim));
    live::routes(router)
}
