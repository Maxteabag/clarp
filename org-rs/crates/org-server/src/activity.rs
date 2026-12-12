//! Managed Hosts announce work. The Org never discovers work by polling its directory.
mod leases;
mod probe;
#[cfg(test)]
mod tests;

use crate::members::{protect_owner, Session};
use axum::extract::{FromRequestParts, Path, State};
use axum::http::{request::Parts, StatusCode};
use axum::routing::post;
use axum::{Json, Router};
use org_core::{
    authenticate_token, extract_bearer_token, now_ms, record_audit, sha256_hex,
    validate_outbound_url, ApiError, AppState, Role,
};
use rusqlite::{params, Connection, OptionalExtension};
use serde::{Deserialize, Serialize};
use serde_json::json;

/// The service owns both tasks. Shutdown cancels outstanding requests.
/// Keep retirement work independent of the active-work probe schedule.
pub async fn run(state: AppState) {
    tokio::select! {
        () = leases::run(state.clone()) => (),
        () = crate::managed_hosts::retire::run(state) => (),
    }
}

pub(crate) fn initialize(state: &AppState) -> Result<(), ApiError> {
    // The organization database creates the directory and lifecycle
    // schema first, including hosts upgraded from prior versions.
    state.db.write(|conn| {
        conn.execute_batch(include_str!("activity/schema.sql"))?;
        Ok(())
    })
}

pub(crate) fn router() -> Router<AppState> {
    Router::new()
        .route("/v1/me/host/activity", post(report))
        .route("/v1/managed-hosts/{id}/wake", post(wake))
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Activity {
    active_turns: u64,
    active_jobs: u64,
    keep_awake: bool,
}

impl Activity {
    fn consistent(&self) -> bool {
        self.keep_awake == (self.active_turns != 0 || self.active_jobs != 0)
    }
}

struct HostBearer(String);

impl FromRequestParts<AppState> for HostBearer {
    type Rejection = ApiError;
    async fn from_request_parts(parts: &mut Parts, _: &AppState) -> Result<Self, ApiError> {
        Ok(Self(extract_bearer_token(parts)?))
    }
}

fn denied() -> ApiError {
    ApiError::forbidden(
        "managed_host_required",
        "active user-bound managed Host required",
    )
}

// Capture the precise binding for revalidation after DNS, without decrypting
// the owner credential until immediately before the request.
#[derive(PartialEq)]
struct Target {
    id: String,
    user: String,
    role: Role,
    origin: String,
    encrypted: String,
    token_hash: String,
}

fn target(
    conn: &Connection,
    state: &AppState,
    id: &str,
    token_hash: Option<&str>,
) -> Result<Target, ApiError> {
    let (user, role, origin, encrypted, hash): (String, String, String, String, String) = conn
        .query_row(
            "SELECT h.user_id, u.role, h.host_url, h.host_token_enc, t.token_hash
         FROM managed_hosts h JOIN users u ON u.id = h.user_id
         JOIN tokens t ON t.host_id = h.id AND t.user_id = h.user_id
         WHERE h.id = ?1 AND h.org_id = ?2 AND h.disabled = 0
           AND h.group_slug IS NULL AND h.host_mode = 'managed'
           AND u.active = 1 AND u.role != 'external_guest'
           AND t.kind = 'host' AND t.device_id IS NULL AND t.revoked = 0 AND t.expires_at > ?3
           AND (?4 IS NULL OR t.token_hash = ?4)
         ORDER BY t.created_at DESC, t.token_hash LIMIT 1",
            params![id, state.org_id, now_ms(), token_hash],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)),
        )
        .optional()?
        .ok_or_else(denied)?;
    if !encrypted.starts_with("enc:v1:") {
        return Err(denied());
    }
    let url = validate_outbound_url(&origin, state.allow_loopback_outbound)?;
    if url.path() != "/" || url.query().is_some() || url.fragment().is_some() {
        return Err(denied());
    }
    Ok(Target {
        id: id.to_owned(),
        user,
        role: Role::from_str_role(&role).ok_or_else(denied)?,
        origin,
        encrypted,
        token_hash: hash,
    })
}

async fn report(
    State(state): State<AppState>,
    HostBearer(bearer): HostBearer,
    Json(activity): Json<Activity>,
) -> Result<StatusCode, ApiError> {
    state.db.write(|conn| {
        // A provisioner can start the Host before it publishes its URL.
        // Its credential cannot authenticate yet. Tell only that exact,
        // active pending assignment to retry. Never create an early lease.
        let hash = sha256_hex(bearer.as_bytes());
        let starting: bool = conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM tokens t
             JOIN host_jobs j ON j.host_id=t.host_id AND j.user_id=t.user_id AND j.org_hash=t.token_hash
             JOIN users u ON u.id=t.user_id
             WHERE t.token_hash=?1 AND t.kind='host' AND t.device_id IS NULL
               AND t.revoked=0 AND t.expires_at>?2 AND u.active=1 AND u.role!='external_guest'
               AND j.org_id=?3 AND j.phase='pending')",
            params![hash, now_ms(), state.org_id],
            |row| row.get(0),
        )?;
        let incomplete = || ApiError::conflict("host_pending", "Host assignment is incomplete");
        if starting {
            return Err(incomplete());
        }
        let p = authenticate_token(conn, &bearer)?;
        let id = p.host_id.as_deref().ok_or_else(denied)?;
        if p.is_runner || p.device_id.is_some() || p.is_external_guest() {
            return Err(denied());
        }
        // A manual assignment may still be missing the owner credential.
        let pending: bool = conn.query_row(
            "SELECT NOT EXISTS(SELECT 1 FROM managed_hosts WHERE id=?1)
             OR EXISTS(SELECT 1 FROM managed_hosts WHERE id=?1 AND org_id=?2
               AND user_id=?3 AND disabled=0 AND host_mode='managed'
               AND group_slug IS NULL AND host_token_enc='')",
            params![id, state.org_id, p.user_id],
            |row| row.get(0),
        )?;
        if pending {
            return Err(incomplete());
        }
        let host = target(conn, &state, id, Some(&hash))?;
        if p.user_id != host.user {
            return Err(denied());
        }
        if !activity.consistent() {
            return Err(ApiError::bad_request(
                "invalid_activity",
                "inconsistent activity counts",
            ));
        }
        leases::report(conn, &host, activity.keep_awake, now_ms())?;
        Ok(StatusCode::NO_CONTENT)
    })
}

fn authorize_wake(
    conn: &Connection,
    state: &AppState,
    session: &Session,
    id: &str,
) -> Result<(Target, String), ApiError> {
    let actor = session.human(conn)?;
    let host = target(conn, state, id, None)?;
    if actor.is_external_guest() || (actor.user_id != host.user && !actor.is_org_admin()) {
        return Err(denied());
    }
    protect_owner(&actor, &host.role)?;
    Ok((host, actor.user_id))
}

async fn wake(
    State(state): State<AppState>,
    session: Session,
    Path(id): Path<String>,
) -> Result<Json<Activity>, ApiError> {
    let (host, actor) = state
        .db
        .with_conn(|c| authorize_wake(c, &state, &session, &id))?;
    let result = probe::read(&state, &host, |conn| {
        let (current, user) = authorize_wake(conn, &state, &session, &id)?;
        Ok(current == host && actor == user)
    })
    .await;
    state.db.write(|conn| {
        let (current, user) = authorize_wake(conn, &state, &session, &id)?;
        if current != host || actor != user {
            return Err(denied());
        }
        record_audit(
            conn,
            Some(&actor),
            "managed_host.wake",
            &format!("managed_host:{id}"),
            if result.is_ok() { "success" } else { "failure" },
            &json!({}),
        )?;
        Ok(())
    })?;
    // A manual read may overlap a report. Only the Host enrolls itself.
    result.map(Json).map_err(|_| {
        ApiError::new(
            StatusCode::BAD_GATEWAY,
            "host_unavailable",
            "managed Host did not confirm activity",
        )
    })
}
