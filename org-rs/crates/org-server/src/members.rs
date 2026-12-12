mod directory;
pub(crate) mod offboard;
use crate::managed_hosts::retire;
use axum::extract::{FromRequestParts, Path, State};
use axum::http::request::Parts;
use axum::routing::{get, patch, post};
use axum::{Json, Router};
use directory::directory;
use org_core::{
    authenticate_token, bump_policy_revision_conn, extract_bearer_token, record_audit, ApiError,
    AppState, Principal, Role,
};
use rusqlite::{params, Connection, OptionalExtension};
use serde::Deserialize;
use serde_json::{json, Value};

pub(crate) fn router() -> Router<AppState> {
    Router::new()
        .route("/v1/users", get(list_users))
        .route("/v1/users/{id}", patch(patch_user))
        .route("/v1/users/{id}/offboard", post(offboard_user))
}

// Authenticate inside the transaction, after receiving the entire request.
// A principal captured before a slow body arrives can already be demoted,
// disabled or have had its device revoked when the write begins.
pub(crate) struct Session(String);

impl FromRequestParts<AppState> for Session {
    type Rejection = ApiError;
    async fn from_request_parts(parts: &mut Parts, _: &AppState) -> Result<Self, ApiError> {
        Ok(Self(extract_bearer_token(parts)?))
    }
}

impl Session {
    pub(crate) fn fingerprint(&self) -> String {
        org_core::sha256_hex(self.0.as_bytes())
    }

    pub(crate) fn principal(&self, conn: &Connection) -> Result<Principal, ApiError> {
        authenticate_token(conn, &self.0)
    }

    pub(crate) fn human(&self, conn: &Connection) -> Result<Principal, ApiError> {
        let p = self.principal(conn)?;
        if !signed_in(&p) {
            return Err(ApiError::forbidden(
                "forbidden",
                "a signed-in user is required",
            ));
        }
        Ok(p)
    }

    pub(crate) fn admin(&self, conn: &Connection) -> Result<Principal, ApiError> {
        let p = self.human(conn)?;
        if !p.is_org_admin() {
            return Err(ApiError::forbidden(
                "forbidden",
                "organization administrator required",
            ));
        }
        Ok(p)
    }
}

fn signed_in(p: &Principal) -> bool {
    !p.is_runner && p.host_id.is_none() && p.device_id.is_some()
}

async fn list_users(
    State(state): State<AppState>,
    session: Session,
) -> Result<Json<Value>, ApiError> {
    state.db.with_conn(|conn| {
        let tx = conn.unchecked_transaction()?;
        let p = session.principal(&tx)?;
        if p.is_external_guest() {
            return Err(ApiError::forbidden(
                "forbidden",
                "external guests cannot list the organization directory",
            ));
        }
        let users = directory(&tx, &state.org_id, None, signed_in(&p) && p.is_org_admin())?;
        tx.commit()?;
        Ok(Json(json!({"users": users})))
    })
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct UserPatch {
    role: Option<String>,
    active: Option<bool>,
}

pub(crate) fn account(conn: &Connection, id: &str) -> Result<(Role, bool), ApiError> {
    let (role, active): (String, bool) = conn
        .query_row(
            "SELECT role, active FROM users WHERE id = ?1",
            [id],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional()?
        .ok_or_else(|| ApiError::not_found("user_not_found", "user not found"))?;
    let role =
        Role::from_str_role(&role).ok_or_else(|| ApiError::internal("unknown account role"))?;
    Ok((role, active))
}

pub(crate) fn protect_owner(actor: &Principal, role: &Role) -> Result<(), ApiError> {
    if *role == Role::OrgOwner && !actor.is_org_owner() {
        return Err(ApiError::forbidden(
            "owner_required",
            "only an owner can manage ownership",
        ));
    }
    Ok(())
}

pub(crate) fn require_other_owner(conn: &Connection, id: &str) -> Result<(), ApiError> {
    let other: bool = conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM users WHERE id != ?1 AND role = 'org_owner' AND active = 1)",
        [id],
        |r| r.get(0),
    )?;
    if !other {
        return Err(ApiError::conflict(
            "last_active_owner",
            "another active owner is required",
        ));
    }
    Ok(())
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Offboard {}

async fn offboard_user(
    state: State<AppState>,
    session: Session,
    id: Path<String>,
    headers: axum::http::HeaderMap,
    Json(_): Json<Offboard>,
) -> Result<Json<Value>, ApiError> {
    patch_user(
        state,
        session,
        id,
        headers,
        Json(UserPatch {
            role: None,
            active: Some(false),
        }),
    )
    .await
}

async fn patch_user(
    State(state): State<AppState>,
    session: Session,
    Path(id): Path<String>,
    headers: axum::http::HeaderMap,
    Json(req): Json<UserPatch>,
) -> Result<Json<Value>, ApiError> {
    let (mut result, flush) = state.db.write(|conn| {
        let actor = session.admin(conn)?;
        org_core::control::check(conn, &headers)?;
        let (old_role, was_active) = account(conn, &id)?;
        protect_owner(&actor, &old_role)?;
        if req.active.is_none() && req.role.is_none() {
            return Err(ApiError::bad_request(
                "empty_patch",
                "role or active is required",
            ));
        }
        let role = match req.role {
            Some(raw) => Role::from_str_role(&raw)
                .ok_or_else(|| ApiError::bad_request("invalid_role", "unsupported role"))?,
            None => old_role.clone(),
        };
        protect_owner(&actor, &role)?;
        let active = req.active.unwrap_or(was_active);
        if was_active && old_role == Role::OrgOwner && (!active || role != Role::OrgOwner) {
            require_other_owner(conn, &id)?;
        }
        let mut result = json!({});
        let guest = role != old_role && role == Role::ExternalGuest;
        if req.active == Some(false) {
            result["counts"] = offboard::disable(conn, &state, &actor.user_id, &id)?;
            result["ok"] = json!(true);
        } else if guest {
            pod_oauth::offboard(conn, &id)?;
            retire::suspend(conn, &state, &id)?;
        }
        if role != old_role {
            update_memberships(conn, &id, &role)?;
        }
        conn.execute(
            "UPDATE users SET role = ?1, active = ?2 WHERE id = ?3",
            params![role.as_str(), active, id],
        )?;
        if was_active != active || role != old_role {
            bump_policy_revision_conn(conn)?;
        }
        record_audit(
            conn,
            Some(&actor.user_id),
            "user.patch",
            &id,
            "success",
            &json!({
                "previous_role": old_role,
                "previous_active": was_active,
                "role": role,
                "active": active,
            }),
        )?;
        let user = directory(conn, &state.org_id, Some(&id), true)?
            .pop()
            .ok_or_else(|| ApiError::internal("updated user missing"))?;
        result["user"] = user;
        Ok((result, req.active == Some(false) || guest || !was_active))
    })?;
    if flush {
        result["pending_stops"] = json!(retire::flush(&state, &id).await?);
    }
    Ok(Json(result))
}

pub(crate) fn update_memberships(conn: &Connection, id: &str, role: &Role) -> Result<(), ApiError> {
    match role {
        Role::ExternalGuest => {
            conn.execute("DELETE FROM group_members WHERE user_id = ?1", [id])?;
            conn.execute(
                "DELETE FROM room_members WHERE user_id = ?1 AND is_guest = 0",
                [id],
            )?;
            conn.execute(
                "UPDATE tokens SET revoked = 1 WHERE user_id = ?1 AND kind = 'host'",
                [id],
            )?;
            conn.execute(
                "DELETE FROM device_auth_sessions WHERE approved_by_user_id = ?1",
                [id],
            )?;
        }
        Role::Member => {
            conn.execute(
                "UPDATE group_members SET is_group_admin = 0 WHERE user_id = ?1",
                [id],
            )?;
        }
        // Group administration is explicitly scoped by group membership.
        Role::GroupAdmin | Role::OrgAdmin | Role::OrgOwner => {}
    }
    Ok(())
}
