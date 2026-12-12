//! Bind a pre-created, dedicated Host to its current member. Automatic
//! assignments already receive a separate credential in the lifecycle hook.
use crate::members::Session;
use axum::extract::State;
use axum::http::{header, StatusCode};
use axum::response::IntoResponse;
use axum::Json;
use org_core::{
    now_ms, random_token_hex, record_audit, sha256_hex, ApiError, AppState, HOST_TOKEN_TTL_MS,
};
use rusqlite::params;
use serde::Deserialize;
use serde_json::json;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Enrollment {
    host_id: String,
    #[serde(default)]
    rotate: bool,
}

pub(super) async fn issue(
    State(state): State<AppState>,
    session: Session,
    Json(req): Json<Enrollment>,
) -> Result<impl IntoResponse, ApiError> {
    state.db.write(|conn| {
        let who = session.human(conn)?;
        let id = &req.host_id;
        let assigned: bool = conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM managed_hosts h
             WHERE h.org_id=?1 AND h.id=?2 AND h.user_id=?3 AND h.disabled=0
             AND h.host_mode='managed' AND h.group_slug IS NULL
             AND h.host_token_enc LIKE 'enc:v1:%'
             AND NOT EXISTS(SELECT 1 FROM host_jobs j WHERE j.host_id=h.id))",
            params![state.org_id, id, who.user_id],
            |row| row.get(0),
        )?;
        if !assigned || who.is_external_guest() {
            return Err(ApiError::forbidden(
                "personal_assignment_required",
                "This device does not own the requested manual assignment",
            ));
        }
        let now = now_ms();
        let exists: bool = conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM tokens WHERE kind='host' AND host_id=?1
             AND user_id=?2 AND revoked=0 AND expires_at>?3)",
            params![id, who.user_id, now],
            |row| row.get(0),
        )?;
        if exists && !req.rotate {
            return Err(ApiError::conflict(
                "host_already_enrolled",
                "Confirm rotation of the active Host credential",
            ));
        }
        let revoked = conn.execute(
            "UPDATE tokens SET revoked=1 WHERE kind='host' AND host_id=?1 AND revoked=0",
            [id],
        )?;
        let raw = format!("pod_ht_{}", random_token_hex(24));
        let expires_at = now + HOST_TOKEN_TTL_MS;
        conn.execute(
            "INSERT INTO tokens(token_hash,kind,user_id,host_id,created_at,expires_at)
             VALUES(?1,'host',?2,?3,?4,?5)",
            params![sha256_hex(raw.as_bytes()), who.user_id, id, now, expires_at],
        )?;
        record_audit(
            conn,
            Some(&who.user_id),
            "managed_host.enroll",
            id,
            "success",
            &json!({"replaced":revoked,"expires_at":expires_at}),
        )?;
        Ok((
            StatusCode::CREATED,
            [(header::CACHE_CONTROL, "no-store")],
            Json(json!({"host_id":id,"org_token":raw,"expires_at":expires_at})),
        ))
    })
}
