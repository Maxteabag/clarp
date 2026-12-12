use crate::members::Session;
use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::routing::{delete, get, post};
use axum::{Json, Router};
use org_core::{
    bump_policy_revision_conn, issue_device_tokens, load_user_groups, now_ms, random_token_hex,
    record_audit, sha256_hex, ApiError, AppState, Role, UserProfile,
};
use rusqlite::{params, Connection, OptionalExtension};
use serde::Deserialize;
use serde_json::{json, Value};

pub(super) fn router() -> Router<AppState> {
    Router::new()
        .route("/v1/invites", get(list_invites).post(create_invite))
        .route("/v1/invites/{id}", delete(revoke_invite))
        .route("/v1/auth/join", post(join_with_invite))
}

#[derive(Deserialize)]
struct CreateInviteRequest {
    email: String,
    display_name: String,
    #[serde(default = "default_member_role")]
    role: String,
    #[serde(default)]
    groups: Vec<String>,
    #[serde(default)]
    room_ids: Vec<String>,
    #[serde(default = "default_invite_ttl")]
    ttl_seconds: i64,
}

fn default_member_role() -> String {
    "member".to_string()
}

fn default_invite_ttl() -> i64 {
    3600
}

struct Target {
    id: String,
    role: Role,
    display_name: String,
}

fn target(conn: &Connection, email: &str, joining: bool) -> Result<Option<Target>, ApiError> {
    let mut stmt = conn.prepare(
        "SELECT id, role, display_name, active FROM users WHERE email = ?1 COLLATE NOCASE LIMIT 2",
    )?;
    let mut rows = stmt.query([email])?;
    let Some(row) = rows.next()? else {
        return Ok(None);
    };
    let role = Role::from_str_role(&row.get::<_, String>(1)?)
        .ok_or_else(|| ApiError::forbidden("invalid_role", "unknown account role"))?;
    if role == Role::OrgOwner {
        return Err(ApiError::forbidden(
            if joining {
                "cannot_hijack_owner"
            } else {
                "cannot_invite_owner"
            },
            "owner accounts cannot join via invitation",
        ));
    }
    if !row.get::<_, bool>(3)? {
        return Err(ApiError::forbidden("user_inactive", "account is inactive"));
    }
    let target = Target {
        id: row.get(0)?,
        role,
        display_name: row.get(2)?,
    };
    if rows.next()?.is_some() {
        return Err(ApiError::conflict(
            "ambiguous_account",
            "multiple accounts match this email",
        ));
    }
    Ok(Some(target))
}

fn validate_groups(role: &Role, groups: &[String]) -> Result<(), ApiError> {
    if *role == Role::ExternalGuest && !groups.is_empty() {
        return Err(ApiError::bad_request(
            "invalid_member_role",
            "guests cannot join internal groups",
        ));
    }
    if groups
        .iter()
        .any(|s| s.is_empty() || s.trim() != s || s.contains(char::is_control))
    {
        return Err(ApiError::bad_request("invalid_slug", "invalid group slug"));
    }
    Ok(())
}

async fn create_invite(
    State(state): State<AppState>,
    session: Session,
    headers: axum::http::HeaderMap,
    Json(req): Json<CreateInviteRequest>,
) -> Result<(StatusCode, Json<Value>), ApiError> {
    let invite_id = format!("inv_{}", uuid::Uuid::new_v4().simple());
    let code = format!("code_{}", random_token_hex(16));
    let code_hash = sha256_hex(code.as_bytes());
    state.db.write(|conn| {
        let principal = session.admin(conn)?;
        org_core::control::check(conn, &headers)?;
        let role = Role::from_str_role(&req.role)
            .filter(|role| *role != Role::OrgOwner)
            .ok_or_else(|| ApiError::bad_request("invalid_role", "unsupported invitation role"))?;
        let email = req.email.trim();
        if email.is_empty() {
            return Err(ApiError::bad_request(
                "invalid_email",
                "email must be non-empty",
            ));
        }
        let existing = target(conn, email, false)?;
        validate_groups(&role, &req.groups)?;
        if let Some(user) = &existing {
            validate_groups(&user.role, &req.groups)?;
            if user.role == Role::OrgAdmin && !principal.is_org_owner() {
                return Err(ApiError::forbidden(
                    "owner_required",
                    "only owners may re-enroll an administrator",
                ));
            }
        }
        let now = now_ms();
        let expires_at = req
            .ttl_seconds
            .checked_mul(1000)
            .and_then(|ms| now.checked_add(ms))
            .ok_or_else(|| {
                ApiError::bad_request("invalid_ttl", "invitation lifetime out of range")
            })?;
        let superseded = conn.execute(
            "UPDATE invites SET revoked = 1 WHERE email = ?1 COLLATE NOCASE
             AND used = 0 AND revoked = 0 AND expires_at > ?2",
            params![email, now],
        )?;
        conn.execute(
            "INSERT INTO invites (id, code_hash, email, display_name, role, groups_json,
                                  room_ids_json, expires_at, created_by, created_at, target_user_id)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11)",
            params![
                invite_id,
                code_hash,
                email,
                req.display_name.trim(),
                role.as_str(),
                serde_json::to_string(&req.groups)?,
                serde_json::to_string(&req.room_ids)?,
                expires_at,
                principal.user_id,
                now,
                existing.map(|user| user.id),
            ],
        )?;
        record_audit(
            conn,
            Some(&principal.user_id),
            "auth.invite_create",
            &invite_id,
            "success",
            &json!({"role": role, "groups": req.groups, "superseded": superseded}),
        )?;
        Ok(())
    })?;

    let join_url = format!("pod://org-join?org_id={}&code={code}", state.org_id);
    Ok((
        StatusCode::CREATED,
        Json(json!({
            "invite_id": invite_id, "code": code, "join_url": join_url,
        })),
    ))
}

async fn list_invites(
    State(state): State<AppState>,
    session: Session,
) -> Result<Json<Value>, ApiError> {
    state.db.with_conn(|conn| {
        let tx = conn.unchecked_transaction()?;
        session.admin(&tx)?;
        let mut stmt = tx.prepare(
            "SELECT id, email, display_name, role, groups_json, expires_at,
                    CASE WHEN used != 0 THEN 'accepted' WHEN revoked != 0 THEN 'revoked'
                         WHEN expires_at <= ?1 THEN 'expired' ELSE 'pending' END
             FROM invites ORDER BY created_at DESC, id",
        )?;
        let mut rows = stmt.query([now_ms()])?;
        let mut invites = Vec::new();
        while let Some(row) = rows.next()? {
            let groups: Vec<String> = serde_json::from_str(&row.get::<_, String>(4)?)?;
            invites.push(json!({
                "id": row.get::<_, String>(0)?,
                "email": row.get::<_, String>(1)?,
                "display_name": row.get::<_, String>(2)?,
                "role": row.get::<_, String>(3)?,
                "groups": groups,
                "expires_at": row.get::<_, i64>(5)?,
                "status": row.get::<_, String>(6)?,

            }));
        }
        Ok(Json(json!({"invites":invites})))
    })
}

async fn revoke_invite(
    State(state): State<AppState>,
    session: Session,
    Path(id): Path<String>,
) -> Result<StatusCode, ApiError> {
    state.db.write(|conn| {
        let principal = session.admin(conn)?;
        let row: Option<(bool, bool, i64)> = conn
            .query_row(
                "SELECT used, revoked, expires_at FROM invites WHERE id = ?1",
                [&id],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .optional()?;
        match row {
            None => return Err(ApiError::not_found("invite_not_found", "invite not found")),
            Some((true, _, _)) => {
                return Err(ApiError::conflict(
                    "invite_already_used",
                    "invite already accepted",
                ))
            }
            Some((_, true, _)) => return Ok(StatusCode::NO_CONTENT),
            Some((_, _, expires)) if expires <= now_ms() => {
                return Err(ApiError::gone("invite_expired", "invite expired"))
            }
            _ => {}
        }
        conn.execute("UPDATE invites SET revoked = 1 WHERE id = ?1", [&id])?;
        record_audit(
            conn,
            Some(&principal.user_id),
            "auth.invite_revoke",
            &id,
            "success",
            &json!({}),
        )?;
        Ok(StatusCode::NO_CONTENT)
    })
}

#[derive(Deserialize)]
struct JoinRequest {
    code: String,
    device_name: String,
    device_public_key: Option<String>,
}

struct Invite {
    id: String,
    email: String,
    name: String,
    role: String,
    groups: String,
    rooms: String,
    expires: i64,
    used: bool,
    revoked: bool,
    target_id: Option<String>,
    issuer_role: Option<String>,
}

fn lookup(conn: &Connection, code: &str) -> Result<Invite, ApiError> {
    conn.query_row(
        "SELECT i.id, i.email, i.display_name, i.role, i.groups_json, i.room_ids_json,
                i.expires_at, i.used, i.revoked, i.target_user_id, u.role
         FROM invites i LEFT JOIN users u ON u.id = i.created_by AND u.active = 1
         WHERE i.code_hash = ?1",
        [sha256_hex(code.trim().as_bytes())],
        |r| {
            Ok(Invite {
                id: r.get(0)?,
                email: r.get(1)?,
                name: r.get(2)?,
                role: r.get(3)?,
                groups: r.get(4)?,
                rooms: r.get(5)?,
                expires: r.get(6)?,
                used: r.get(7)?,
                revoked: r.get(8)?,
                target_id: r.get(9)?,
                issuer_role: r.get(10)?,
            })
        },
    )
    .optional()?
    .ok_or_else(|| ApiError::unauthorized("invalid_invite", "invite not found"))
}

fn validate_redemption(
    conn: &Connection,
    invite: &Invite,
) -> Result<(Option<Target>, Role), ApiError> {
    if invite.used {
        return Err(ApiError::conflict(
            "invite_already_used",
            "invite code has already been redeemed",
        ));
    }
    if invite.expires <= now_ms() {
        return Err(ApiError::gone("invite_expired", "invite code has expired"));
    }
    let existing = target(conn, &invite.email, true)?;
    if invite.revoked {
        return Err(ApiError::gone("invite_revoked", "invite revoked"));
    }
    if !matches!(
        invite.issuer_role.as_deref(),
        Some("org_owner" | "org_admin")
    ) || existing.as_ref().map(|u| &u.id) != invite.target_id.as_ref()
        || (existing.as_ref().is_some_and(|u| u.role == Role::OrgAdmin)
            && invite.issuer_role.as_deref() != Some("org_owner"))
    {
        return Err(ApiError::forbidden(
            "stale_invite",
            "invite no longer authorized",
        ));
    }
    let role = Role::from_str_role(&invite.role)
        .filter(|r| *r != Role::OrgOwner)
        .ok_or_else(|| ApiError::forbidden("invalid_role", "invalid invitation role"))?;
    Ok((existing, role))
}

async fn join_with_invite(
    State(state): State<AppState>,
    Json(req): Json<JoinRequest>,
) -> Result<Json<Value>, ApiError> {
    state.db.write(|conn| {
        let invite = lookup(conn, &req.code)?;
        let (existing, role) = validate_redemption(conn, &invite)?;
        let now = now_ms();
        let slugs: Vec<String> = serde_json::from_str(&invite.groups)?;
        let rooms: Vec<String> = serde_json::from_str(&invite.rooms)?;
        let new_user = existing.is_none();
        let user = existing.unwrap_or_else(|| Target {
            id: format!("usr_{}", uuid::Uuid::new_v4().simple()),
            role,
            display_name: invite.name,
        });
        validate_groups(&user.role, &slugs)?;
        let consumed = conn.execute(
            "UPDATE invites SET used = 1
             WHERE id = ?1 AND used = 0 AND revoked = 0 AND expires_at > ?2",
            params![invite.id, now_ms()],
        )?;
        if consumed != 1 {
            return Err(ApiError::gone(
                "invite_expired",
                "invite no longer redeemable",
            ));
        }
        if new_user {
            conn.execute(
                "INSERT INTO users (id, email, display_name, role, active, created_at)
                 VALUES (?1, ?2, ?3, ?4, 1, ?5)",
                params![
                    user.id,
                    invite.email,
                    user.display_name,
                    user.role.as_str(),
                    now
                ],
            )?;
        }
        apply_memberships(conn, &user, new_user, &slugs, &rooms)?;
        let device_id = format!("dev_{}", uuid::Uuid::new_v4().simple());
        conn.execute(
            "INSERT INTO devices (id, user_id, name, public_key, revoked, created_at)
             VALUES (?1, ?2, ?3, ?4, 0, ?5)",
            params![
                device_id,
                user.id,
                req.device_name.trim(),
                req.device_public_key,
                now
            ],
        )?;
        let (access_token, refresh_token) = issue_device_tokens(conn, &user.id, &device_id)?;
        let (groups, admin_groups) = load_user_groups(conn, &user.id)?;
        record_audit(
            conn,
            Some(&user.id),
            "auth.join",
            &invite.id,
            "success",
            &json!({"device_id": device_id, "role": user.role}),
        )?;
        let user = UserProfile {
            id: user.id,
            email: invite.email,
            display_name: user.display_name,
            role: user.role,
            active: true,
            groups,
            admin_groups,
        };
        Ok(Json(json!({
            "user": user,
            "device_id": device_id,
            "access_token": access_token,
            "refresh_token": refresh_token,
        })))
    })
}

fn apply_memberships(
    conn: &Connection,
    user: &Target,
    new_user: bool,
    groups: &[String],
    rooms: &[String],
) -> Result<(), ApiError> {
    for slug in groups {
        conn.execute(
            "INSERT INTO groups (id, slug, name, created_at) VALUES (?1,?2,?2,?3)
             ON CONFLICT(slug) DO NOTHING",
            params![
                format!("grp_{}", uuid::Uuid::new_v4().simple()),
                slug,
                now_ms()
            ],
        )?;
        conn.execute(
            "INSERT INTO group_members (group_id,user_id,is_group_admin)
             SELECT id,?1,?2 FROM groups WHERE slug = ?3 ON CONFLICT(group_id,user_id) DO NOTHING",
            params![user.id, new_user && user.role == Role::GroupAdmin, slug],
        )?;
    }
    if !groups.is_empty() {
        bump_policy_revision_conn(conn)?;
    }
    for room in rooms {
        conn.execute(
            "INSERT OR IGNORE INTO room_members (room_id,user_id,is_guest)
             SELECT id,?1,?2 FROM rooms WHERE id = ?3",
            params![user.id, user.role == Role::ExternalGuest, room],
        )?;
    }
    Ok(())
}
