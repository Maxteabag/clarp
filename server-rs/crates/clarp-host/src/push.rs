//! The devices a Host tells of finished turns, as the Host serves them.
//!
//! The rules are in [`clarp_kernel::devices`], and the register is the fleet's to keep
//! ([`crate::fleet`]). Here are the routes, answered behind [`PushDevicesPort`]: a device
//! registers the token its push service gave it, takes it back, reads what the Host has of
//! it, and reports desktop presence.

use axum::extract::{Extension, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use clarp_kernel::devices::{self, Refused};
use clarp_kernel::presence::LEASE_MS;
use futures_util::future::BoxFuture;
use serde_json::{Map, Value, json};

use crate::edge::{ApiError, App, Principal};
use crate::fleet::PushRegistration;
use crate::pairing::Scope;

/// Narrow async port backing `/devices`, `/devices/push-tokens`, and `/desktop-presence`.
pub trait PushDevicesPort: Clone + Send + Sync + 'static {
    fn push_register(
        &self,
        registration: PushRegistration,
    ) -> BoxFuture<'_, Result<Result<(), Refused>, ApiError>>;

    fn matching_active_tokens(&self, prefix: String) -> BoxFuture<'_, Vec<String>>;

    fn push_disable(
        &self,
        token: String,
        device: String,
        owner: Option<String>,
    ) -> BoxFuture<'_, Result<Result<usize, Refused>, ApiError>>;

    fn list_tokens(&self, owner: Option<String>) -> BoxFuture<'_, Vec<Value>>;

    fn desktop_presence_requires_auth(&self) -> bool;

    fn update_desktop_presence(
        &self,
        reporter: String,
        instance_id: Value,
        sequence: Value,
        active: Value,
        sent_at_ms: Value,
    ) -> BoxFuture<'_, Result<bool, ApiError>>;
}

impl PushDevicesPort for App {
    fn push_register(
        &self,
        registration: PushRegistration,
    ) -> BoxFuture<'_, Result<Result<(), Refused>, ApiError>> {
        Box::pin(async move { Ok(self.fleet.push_register(registration).await?) })
    }

    fn matching_active_tokens(&self, prefix: String) -> BoxFuture<'_, Vec<String>> {
        Box::pin(async move {
            let directory = self.fleet.directory();
            directory
                .push
                .active()
                .map(|row| row.token.as_str())
                .filter(|token| token.starts_with(&prefix))
                .map(str::to_owned)
                .collect()
        })
    }

    fn push_disable(
        &self,
        token: String,
        device: String,
        owner: Option<String>,
    ) -> BoxFuture<'_, Result<Result<usize, Refused>, ApiError>> {
        Box::pin(async move { Ok(self.fleet.push_disable(token, device, owner).await?) })
    }

    fn list_tokens(&self, owner: Option<String>) -> BoxFuture<'_, Vec<Value>> {
        Box::pin(async move {
            let directory = self.fleet.directory();
            let can_receive = |owner: &str| directory.can_receive(owner);
            directory.push.shown(owner.as_deref(), &can_receive)
        })
    }

    fn desktop_presence_requires_auth(&self) -> bool {
        self.config.auth_token.is_empty()
    }

    fn update_desktop_presence(
        &self,
        reporter: String,
        instance_id: Value,
        sequence: Value,
        active: Value,
        sent_at_ms: Value,
    ) -> BoxFuture<'_, Result<bool, ApiError>> {
        Box::pin(async move {
            self.desks
                .lock()
                .map_err(|_| {
                    ApiError::new(StatusCode::INTERNAL_SERVER_ERROR, "presence is not kept")
                })?
                .update(
                    &reporter,
                    &instance_id,
                    &sequence,
                    &active,
                    &sent_at_ms,
                    self.clock.now_ms(),
                )
                .map_err(|why| ApiError::new(StatusCode::BAD_REQUEST, why))
        })
    }
}

/// A refusal the apps read by its code.
fn refused(status: StatusCode, code: &str) -> Response {
    (status, Json(json!({ "ok": false, "error": code }))).into_response()
}

fn forbidden() -> ApiError {
    ApiError::new(StatusCode::FORBIDDEN, "full device access required")
}

/// The body of a request as a JSON object. No body at all is an empty one.
fn object(body: &[u8]) -> Result<Map<String, Value>, ApiError> {
    if body.is_empty() {
        return Ok(Map::new());
    }
    match serde_json::from_slice(body) {
        Ok(Value::Object(fields)) => Ok(fields),
        _ => Err(ApiError::new(StatusCode::BAD_REQUEST, "bad json")),
    }
}

/// A field that is a text, trimmed. Anything else is no text.
fn text(data: &Map<String, Value>, key: &str) -> String {
    data.get(key)
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim()
        .to_string()
}

async fn register<P: PushDevicesPort>(
    State(port): State<P>,
    Extension(principal): Extension<Principal>,
    body: axum::body::Bytes,
) -> Result<Response, ApiError> {
    let data = object(&body)?;
    let token = crate::edge::body_text(&data, "token")?;
    if token.is_empty() {
        return Err(ApiError::new(StatusCode::BAD_REQUEST, "token required"));
    }
    let owner = match &principal {
        Principal::Device {
            device_id,
            scope: Scope::Full,
        } => device_id.clone(),
        _ => String::new(),
    };
    let platform = crate::edge::body_text(&data, "platform")?;
    let platform = if platform.is_empty() { "ios" } else { platform };
    let provider = text(&data, "provider");
    let android = platform == "android" && devices::provider_for(platform, &provider) == "fcm";
    let modes = match data.get("supported_conversation_modes") {
        Some(said) if android => match clarp_kernel::rings::declared_modes(said) {
            Ok(modes) => modes.into_iter().map(str::to_string).collect(),
            Err(_) => return Ok(refused(StatusCode::BAD_REQUEST, "live_mode_invalid")),
        },
        _ => Vec::new(),
    };
    let registration = PushRegistration {
        token: token.to_owned(),
        session: crate::edge::body_text(&data, "session")?.to_owned(),
        environment: crate::edge::body_text(&data, "environment")?.to_owned(),
        platform: platform.to_owned(),
        base_url: crate::edge::body_text(&data, "base_url")?.to_owned(),
        push_grant: text(&data, "push_grant"),
        owner,
        provider,
        modes,
    };
    Ok(match port.push_register(registration).await? {
        Ok(()) => Json(json!({ "ok": true })).into_response(),
        Err(Refused::OwnedElsewhere) => {
            refused(StatusCode::CONFLICT, "device_token_owned_elsewhere")
        }
        Err(Refused::Invalid(_)) => refused(StatusCode::BAD_REQUEST, "device_token_invalid"),
        Err(Refused::Value(_)) => {
            return Err(ApiError::new(
                StatusCode::INTERNAL_SERVER_ERROR,
                "register failed",
            ));
        }
    })
}

async fn unregister<P: PushDevicesPort>(
    State(port): State<P>,
    Extension(principal): Extension<Principal>,
    body: axum::body::Bytes,
) -> Result<Response, ApiError> {
    let data = object(&body)?;
    let (token, prefix, device) = (
        text(&data, "token"),
        text(&data, "token_prefix"),
        text(&data, "device_id"),
    );
    let stopped = match &principal {
        Principal::Device {
            scope: Scope::Limited,
            ..
        } => return Err(forbidden()),
        Principal::Device { device_id, .. } => {
            if token.is_empty() || !prefix.is_empty() || !device.is_empty() {
                return Ok(refused(StatusCode::BAD_REQUEST, "token_required"));
            }
            port.push_disable(token, String::new(), Some(device_id.clone()))
                .await?
        }
        Principal::Administrator | Principal::Tools => {
            if principal == Principal::Tools {
                eprintln!("clarp-host: agent token requested push token unregister");
            }
            let named = [&token, &prefix, &device]
                .iter()
                .filter(|given| !given.is_empty())
                .count();
            if named != 1 {
                return Ok(refused(
                    StatusCode::BAD_REQUEST,
                    "one_of_token_token_prefix_device_id",
                ));
            }
            let token = if prefix.is_empty() {
                token
            } else {
                if prefix.chars().count() < 12 {
                    return Ok(refused(StatusCode::BAD_REQUEST, "token_prefix_too_short"));
                }
                let begun = port.matching_active_tokens(prefix).await;
                match begun.as_slice() {
                    [] => return Ok(refused(StatusCode::NOT_FOUND, "device_token_not_found")),
                    [one] => one.clone(),
                    _ => return Ok(refused(StatusCode::CONFLICT, "token_prefix_ambiguous")),
                }
            };
            port.push_disable(token, device, None).await?
        }
    };
    Ok(match stopped {
        Ok(count) if count > 0 => Json(json!({ "ok": true, "disabled": count })).into_response(),
        _ => refused(StatusCode::NOT_FOUND, "device_token_not_found"),
    })
}

async fn tokens<P: PushDevicesPort>(
    State(port): State<P>,
    Extension(principal): Extension<Principal>,
) -> Result<Json<Value>, ApiError> {
    let owner = match &principal {
        Principal::Administrator => None,
        Principal::Tools => {
            eprintln!("clarp-host: agent token read GET /devices/push-tokens");
            None
        }
        Principal::Device {
            device_id,
            scope: Scope::Full,
        } => Some(device_id.clone()),
        Principal::Device { .. } => return Err(forbidden()),
    };
    let rows = port.list_tokens(owner).await;
    Ok(Json(json!({ "ok": true, "tokens": rows })))
}

async fn desktop_presence<P: PushDevicesPort>(
    State(port): State<P>,
    Extension(principal): Extension<Principal>,
    body: axum::body::Bytes,
) -> Result<Json<Value>, ApiError> {
    if port.desktop_presence_requires_auth() {
        return Err(ApiError::new(
            StatusCode::UNAUTHORIZED,
            "authenticated desktop required",
        ));
    }
    let reporter = match &principal {
        Principal::Administrator => "administrator",
        Principal::Tools => {
            eprintln!("clarp-host: agent token posted /desktop-presence");
            "agent"
        }
        Principal::Device {
            device_id,
            scope: Scope::Full,
        } => device_id.as_str(),
        Principal::Device { .. } => return Err(forbidden()),
    };
    let data = if body.is_empty() {
        Map::new()
    } else {
        match serde_json::from_slice(&body) {
            Ok(Value::Object(fields)) => fields,
            _ => return Err(ApiError::new(StatusCode::BAD_REQUEST, "object required")),
        }
    };
    let field = |key: &str| data.get(key).cloned().unwrap_or(Value::Null);
    let accepted = port
        .update_desktop_presence(
            reporter.to_owned(),
            field("instance_id"),
            field("sequence"),
            field("active"),
            field("sent_at_ms"),
        )
        .await?;
    Ok(Json(json!({ "accepted": accepted, "lease_ms": LEASE_MS })))
}

/// Builds the `/devices`, `/devices/push-tokens`, and `/desktop-presence` router against any
/// [`PushDevicesPort`] implementation.
pub fn routes_for<P: PushDevicesPort>() -> Router<P> {
    Router::new()
        .route("/devices", post(register::<P>).delete(unregister::<P>))
        .route("/devices/push-tokens", get(tokens::<P>))
        .route("/desktop-presence", post(desktop_presence::<P>))
}

pub fn routes() -> Router<App> {
    routes_for::<App>()
}
