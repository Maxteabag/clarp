//! Optional preallocation for infrastructure that needs a stable identity
//! before the member's first sign-in. Never issue credentials from this API.
use super::{hooks, Assignments};
use crate::members::{account, Session};
use axum::{
    extract::{Path, State},
    Json,
};
use org_core::{load_user_groups, record_audit, ApiError, AppState, Role};
use rusqlite::{Connection, OptionalExtension};
use serde::Deserialize;
use serde_json::{json, Value};

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Empty {}

fn fresh() -> String {
    format!("mhs_{}", uuid::Uuid::new_v4().simple())
}

pub(super) async fn reserve(
    State(state): State<AppState>,
    session: Session,
    Path(user): Path<String>,
    Json(_): Json<Empty>,
) -> Result<Json<Value>, ApiError> {
    state.db.write(|conn| {
        let actor = session.admin(conn)?;
        if !actor.is_org_owner() {
            return Err(ApiError::forbidden("owner_required", "only the owner can prepare a Host"));
        }
        if state.host_hooks.provision.is_none() {
            return Err(ApiError::conflict("no_provisioner", "automatic Host creation is disabled"));
        }
        let (role, active) = account(conn, &user)?;
        if !active || role == Role::ExternalGuest {
            return Err(ApiError::forbidden("invalid_assignment", "active internal member required"));
        }
        let (groups, _) = load_user_groups(conn, &user)?;
        if Assignments::load(conn, &state.org_id)?.resolve(&user, &groups).is_some() {
            return Err(ApiError::conflict("host_assigned", "member already has a Host"));
        }
        let pending: Option<String> = conn.query_row(
            "SELECT host_id FROM host_jobs WHERE org_id=?1 AND user_id=?2 AND phase='pending'
             UNION ALL SELECT host_id FROM host_reservations WHERE org_id=?1 AND user_id=?2",
            (&state.org_id, &user), |row| row.get(0)
        ).optional()?;
        let host = if let Some(id) = pending { id } else {
            let id = fresh();
            conn.execute(
                "INSERT INTO host_reservations(org_id,user_id,host_id) VALUES(?1,?2,?3)",
                (&state.org_id, &user, &id)
            )?;
            record_audit(conn, Some(&actor.user_id), "managed_host.reserve", &user, "success",
                &json!({"host_id":id}))?;
            id
        };
        Ok(Json(json!({"org_id":state.org_id, "user_id":user, "host_id":host, "slug":hooks::slug(&host)})))
    })
}

pub(super) fn take(conn: &Connection, org: &str, user: &str) -> Result<String, ApiError> {
    let slot: Option<String> = conn
        .query_row(
            "DELETE FROM host_reservations WHERE org_id=?1 AND user_id=?2 RETURNING host_id",
            (org, user),
            |row| row.get(0),
        )
        .optional()?;
    Ok(slot.unwrap_or_else(fresh))
}
