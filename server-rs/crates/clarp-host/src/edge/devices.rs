//! Devices: pairing (`/pairing/*`), the paired devices and revoking one.

use super::*;

/// The routes of this group, merged into the Host's router by `edge::router`.
pub(super) fn routes() -> Router<App> {
    Router::new()
        .route("/pairing/identity", get(pairing_identity))
        .route("/pairing/exchange", post(pairing_exchange))
        .route("/pairing/issue", post(pairing_issue))
        .route("/paired-devices", get(paired_devices))
        .route("/paired-devices/revoke", post(revoke_device))
}

/// The public bootstrap response holds only the information an app compares before pairing.
async fn pairing_identity(State(app): State<App>, Extension(asker): Extension<Asker>) -> Response {
    if let Some(wait) = app.door.identity_refused(&asker.source) {
        return wait;
    }
    Json(json!({
        "server_id": app.server_id,
        "previous_server_ids": app.previous_server_ids,
        "name": app.config.name,
        "contract": { "host": HOST_CONTRACT },
    }))
    .into_response()
}

#[derive(Debug, Deserialize)]
struct ExchangeRequest {
    #[serde(default)]
    code: String,
    #[serde(default)]
    device_name: String,
}

/// A device hands in its code and is given a token of its own. Needs no token: the code is
/// the proof.
async fn pairing_exchange(
    State(app): State<App>,
    Extension(asker): Extension<Asker>,
    Json(request): Json<ExchangeRequest>,
) -> Result<Response, ApiError> {
    if let Some(wait) = app
        .door
        .limited(|| asker.source.clone(), "too many pairing failures")
    {
        return Ok(wait);
    }
    match app
        .fleet
        .exchange(request.code, request.device_name)
        .await?
    {
        Ok(device) => {
            let body = json!({ "device": device, "server": identity(&app) });
            Ok((StatusCode::CREATED, Json(body)).into_response())
        }
        // A code that is none is a failure to say who one is, and counted as one: codes
        // are not to be guessed at.
        Err(why) => match app.door.refused(&asker.source, "too many pairing failures") {
            Some(wait) => Ok(wait),
            None => Err(ApiError::new(StatusCode::CONFLICT, why)),
        },
    }
}

#[derive(Debug, Deserialize)]
pub(crate) struct IssueRequest {
    #[serde(default)]
    pub(crate) device_name: String,
    #[serde(default)]
    pub(crate) scope: String,
    pub(crate) ttl_seconds: Option<i64>,
    /// The address the device will reach this Host at. With it the answer carries the link
    /// that pairs a device when it is opened there.
    pub(crate) url: Option<String>,
    /// The device will reach this Host through its relay: the address is the relay's for
    /// this Host.
    #[serde(default)]
    pub(crate) relay: bool,
}

/// The administrator has a code made for a device.
async fn pairing_issue(
    State(app): State<App>,
    Extension(principal): Extension<Principal>,
    headers: HeaderMap,
    Json(request): Json<IssueRequest>,
) -> Result<Json<Value>, ApiError> {
    // The issuer flag follows subsequent pairings made from this device.
    let from_agent = principal.is_agent_request(&headers) || !principal.connector_owner(&app);
    issue_for(&app, request, from_agent).await.map(Json)
}

/// The same issuance used by the owner tool and the pairing endpoint.
pub(crate) async fn issue_pairing(app: &App, request: IssueRequest) -> Result<Value, ApiError> {
    issue_for(app, request, false).await
}

async fn issue_for(app: &App, request: IssueRequest, from_agent: bool) -> Result<Value, ApiError> {
    let scope = Scope::parse(&request.scope)
        .ok_or_else(|| ApiError::new(StatusCode::BAD_REQUEST, "scope must be full or limited"))?;
    let through_the_relay = if request.relay {
        let none = "enable the managed relay before pairing through it";
        let relay = app.connector.pairing_url();
        Some(relay.ok_or_else(|| ApiError::new(StatusCode::BAD_REQUEST, none))?)
    } else {
        None
    };
    let ttl = request.ttl_seconds.unwrap_or(pairing::DEFAULT_TTL_SECONDS);
    let issued = if from_agent {
        app.fleet
            .issue_for(request.device_name, scope, ttl, true)
            .await?
    } else {
        app.fleet.issue(request.device_name, scope, ttl).await?
    }
    .map_err(|why| ApiError::new(StatusCode::BAD_REQUEST, why))?;
    let mut answer = json!({
        "code": issued.code,
        "device_name": issued.device_name,
        "scope": issued.scope,
        "created_at": issued.created_at,
        "expires_at": issued.expires_at,
    });
    let url = through_the_relay.or(request.url);
    if let Some(url) = url.filter(|url| !url.trim().is_empty()) {
        let uri = format!(
            "clarp://pair?name={}&url={}&code={}",
            ids::in_a_link(&app.config.name),
            ids::in_a_link(url.trim()),
            ids::in_a_link(&issued.code)
        );
        answer["url"] = json!(url.trim());
        answer["uri"] = json!(uri);
    }
    Ok(answer)
}

async fn paired_devices(State(app): State<App>) -> Json<Value> {
    Json(public_devices(active_devices(&app)))
}

pub(crate) fn active_devices(app: &App) -> Vec<Device> {
    app.fleet
        .directory()
        .devices
        .values()
        .map(|device| device.public())
        .collect()
}

pub(crate) fn public_devices(mut devices: Vec<Device>) -> Value {
    devices.sort_by_key(|device| std::cmp::Reverse(device.created_at));
    json!({ "devices": devices })
}

#[derive(Debug, Deserialize)]
struct RevokeRequest {
    #[serde(default)]
    device_id: String,
}

async fn revoke_device(
    State(app): State<App>,
    Extension(principal): Extension<Principal>,
    Json(request): Json<RevokeRequest>,
) -> Result<Json<Value>, ApiError> {
    let limited_id = match &principal {
        Principal::Device {
            device_id,
            scope: Scope::Limited,
        } => Some(device_id.as_str()),
        Principal::Tools => {
            eprintln!(
                "clarp-host: agent token requested device revocation for {:?}",
                request.device_id
            );
            None
        }
        _ => None,
    };
    revoke_pairing(&app, &request.device_id, limited_id).await?;
    Ok(Json(json!({ "ok": true })))
}

pub(crate) async fn revoke_pairing(
    app: &App,
    requested: &str,
    limited_id: Option<&str>,
) -> Result<(), ApiError> {
    use clarp_kernel::devices::{self, RevokeRefusal};
    let device_id = devices::revoke_target(requested, limited_id)
        .map_err(|why| match why {
            RevokeRefusal::Missing => ApiError::new(StatusCode::BAD_REQUEST, "device_id required"),
            RevokeRefusal::OtherDevice => {
                ApiError::new(StatusCode::FORBIDDEN, devices::LIMITED_REFUSAL)
            }
        })?
        .to_owned();
    if app.fleet.revoke(device_id.clone()).await? {
        // What the device still listens to ends now, not when it next asks.
        let _ = app.door.revoked.send(device_id.clone());
        app.android_chip.forget(app, &device_id).await?;
        app.calls.retire_openings(app, Some(&device_id)).await?;
        Ok(())
    } else {
        Err(ApiError::new(StatusCode::NOT_FOUND, "device not found"))
    }
}
