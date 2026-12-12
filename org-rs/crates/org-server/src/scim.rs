use crate::members::{account, require_other_owner, Session};
use axum::extract::{FromRequestParts, Path, State};
use axum::http::request::Parts;
use axum::http::StatusCode;
use axum::routing::{get, patch, post};
use axum::{Json, Router};
use org_core::{
    bump_policy_revision_conn, constant_time_eq, extract_bearer_token, get_meta_conn, now_ms,
    random_token_hex, record_audit, set_meta_conn, sha256_hex, ApiError, AppState, Role,
};
use rusqlite::{params, Connection, OptionalExtension};
use serde::Deserialize;
use serde_json::{json, Value};

pub fn router() -> Router<AppState> {
    Router::new()
        .route("/v1/auth/scim/token", post(create_scim_token))
        .route(
            "/scim/v2/Users",
            get(list_scim_users).post(create_scim_user),
        )
        .route("/scim/v2/Users/{id}", patch(patch_scim_user))
        .route("/scim/v2/Groups", post(create_scim_group))
        .route("/scim/v2/Groups/{id}", patch(patch_scim_group))
}

struct ScimAuth(String);

impl ScimAuth {
    fn check(&self, conn: &Connection) -> Result<(), ApiError> {
        let expected = get_meta_conn(conn, "scim_token_hash")?;
        let issuer_active: bool = conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM users WHERE id=(SELECT value FROM org_meta WHERE key='scim_issuer')
             AND active=1 AND role='org_owner')", [], |r| r.get(0),
        )?;
        if !issuer_active
            || !expected.is_some_and(|exp| constant_time_eq(exp.as_bytes(), self.0.as_bytes()))
        {
            return Err(ApiError::unauthorized(
                "invalid_scim_token",
                "invalid SCIM bearer token",
            ));
        }
        Ok(())
    }
}

impl FromRequestParts<AppState> for ScimAuth {
    type Rejection = ApiError;

    async fn from_request_parts(
        parts: &mut Parts,
        state: &AppState,
    ) -> Result<Self, Self::Rejection> {
        let token = extract_bearer_token(parts)?;
        let token_hash = sha256_hex(token.as_bytes());
        let auth = ScimAuth(token_hash);
        state.db.with_conn(|conn| auth.check(conn))?;
        Ok(auth)
    }
}

async fn create_scim_token(
    State(state): State<AppState>,
    session: Session,
) -> Result<(StatusCode, Json<Value>), ApiError> {
    let scim_token = format!("pod_scim_{}", random_token_hex(24));
    let hash = sha256_hex(scim_token.as_bytes());
    state.db.write(|conn| {
        let principal = session.admin(conn)?;
        if !principal.is_org_owner() {
            return Err(ApiError::forbidden(
                "forbidden",
                "only org_owner can generate SCIM tokens",
            ));
        }
        set_meta_conn(conn, "scim_token_hash", &hash)?;
        set_meta_conn(conn, "scim_issuer", &principal.user_id)?;
        record_audit(
            conn,
            Some(&principal.user_id),
            "scim.token_create",
            "scim",
            "success",
            &json!({}),
        )?;
        Ok(())
    })?;
    Ok((
        StatusCode::CREATED,
        Json(json!({
            "scim_token": scim_token,
            "token": scim_token,
        })),
    ))
}

#[derive(Debug, Deserialize)]
struct ScimEmail {
    value: String,
}

#[derive(Debug, Deserialize)]
struct ScimName {
    formatted: Option<String>,
    #[serde(rename = "givenName")]
    given_name: Option<String>,
    #[serde(rename = "familyName")]
    family_name: Option<String>,
}

#[derive(Debug, Deserialize)]
struct CreateScimUserRequest {
    #[serde(rename = "userName")]
    user_name: String,
    #[serde(rename = "displayName")]
    display_name: Option<String>,
    name: Option<ScimName>,
    #[serde(default)]
    emails: Vec<ScimEmail>,
    #[serde(rename = "externalId")]
    external_id: Option<String>,
    #[serde(default = "default_true")]
    active: bool,
    role: Option<String>,
}

fn default_true() -> bool {
    true
}

fn scim_user_json(
    id: &str,
    email: &str,
    display_name: &str,
    active: bool,
    external_id: Option<&str>,
) -> Value {
    json!({
        "schemas": ["urn:ietf:params:scim:schemas:core:2.0:User"],
        "id": id,
        "userName": email,
        "displayName": display_name,
        "active": active,
        "externalId": external_id,
        "emails": [{"value": email, "primary": true}],
    })
}

async fn create_scim_user(
    State(state): State<AppState>,
    auth: ScimAuth,
    Json(req): Json<CreateScimUserRequest>,
) -> Result<(StatusCode, Json<Value>), ApiError> {
    let email = req
        .emails
        .first()
        .map(|e| e.value.trim().to_string())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| req.user_name.trim().to_string());
    let display_name = req
        .display_name
        .filter(|s| !s.trim().is_empty())
        .or_else(|| {
            req.name.as_ref().and_then(|n| {
                n.formatted
                    .clone()
                    .or_else(|| match (&n.given_name, &n.family_name) {
                        (Some(g), Some(f)) => Some(format!("{g} {f}")),
                        (Some(g), None) => Some(g.clone()),
                        (None, Some(f)) => Some(f.clone()),
                        (None, None) => None,
                    })
            })
        })
        .unwrap_or_else(|| email.clone());

    let role = match req.role.as_deref() {
        None => Role::Member,
        Some(raw) => {
            let parsed = Role::from_str_role(raw)
                .ok_or_else(|| ApiError::bad_request("invalid_role", "unsupported role"))?;
            if matches!(parsed, Role::OrgOwner | Role::OrgAdmin) {
                return Err(ApiError::forbidden(
                    "forbidden_role",
                    "SCIM provisioning cannot assign org_owner or org_admin roles",
                ));
            }
            parsed
        }
    };

    let now = now_ms();
    let user_id = format!("usr_{}", uuid::Uuid::new_v4().simple());

    state.db.write(|conn| {
        auth.check(conn)?;
        if email.is_empty() {
            return Err(ApiError::bad_request(
                "invalid_email",
                "email must be non-empty",
            ));
        }
        if req
            .external_id
            .as_deref()
            .is_some_and(|id| id.trim().is_empty() || id.trim() != id)
        {
            return Err(ApiError::bad_request(
                "invalid_external_id",
                "invalid SCIM externalId",
            ));
        }
        let dup: i64 = conn.query_row(
            "SELECT COUNT(1) FROM users WHERE email = ?1 COLLATE NOCASE OR external_id = ?2",
            params![email, req.external_id],
            |r| r.get(0),
        )?;
        if dup > 0 {
            return Err(ApiError::conflict("user_exists", "user already exists"));
        }

        conn.execute(
            "INSERT INTO users (id, email, display_name, role, active, external_id, created_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
            params![
                user_id,
                email,
                display_name,
                role.as_str(),
                i64::from(req.active),
                req.external_id,
                now
            ],
        )?;
        record_audit(
            conn,
            None,
            "scim.user_create",
            &user_id,
            "success",
            &json!({"email": email, "active": req.active}),
        )?;
        Ok(())
    })?;

    Ok((
        StatusCode::CREATED,
        Json(scim_user_json(
            &user_id,
            &email,
            &display_name,
            req.active,
            req.external_id.as_deref(),
        )),
    ))
}

async fn list_scim_users(
    State(state): State<AppState>,
    auth: ScimAuth,
) -> Result<Json<Value>, ApiError> {
    let resources = state.db.with_conn(|conn| {
        auth.check(conn)?;
        let mut stmt = conn.prepare(
            "SELECT id, email, display_name, active, external_id FROM users ORDER BY created_at ASC",
        )?;
        let mut rows = stmt.query([])?;
        let mut out = Vec::new();
        while let Some(row) = rows.next()? {
            let id: String = row.get(0)?;
            let email: String = row.get(1)?;
            let display_name: String = row.get(2)?;
            let active: i64 = row.get(3)?;
            let external_id: Option<String> = row.get(4)?;
            out.push(scim_user_json(
                &id,
                &email,
                &display_name,
                active != 0,
                external_id.as_deref(),
            ));
        }
        Ok(out)
    })?;

    Ok(Json(json!({
        "schemas": ["urn:ietf:params:scim:api:messages:2.0:ListResponse"],
        "totalResults": resources.len(),
        "Resources": resources,
    })))
}

async fn patch_scim_user(
    State(state): State<AppState>,
    auth: ScimAuth,
    Path(user_id): Path<String>,
    Json(body): Json<Value>,
) -> Result<Json<Value>, ApiError> {
    let mut active_update: Option<bool> = body.get("active").and_then(Value::as_bool);
    let mut display_name_update: Option<String> = body
        .get("displayName")
        .and_then(Value::as_str)
        .map(ToString::to_string);

    if let Some(ops) = body
        .get("Operations")
        .or_else(|| body.get("operations"))
        .and_then(Value::as_array)
    {
        for op in ops {
            let path = op
                .get("path")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_ascii_lowercase();
            let val = op.get("value");
            if path == "active" {
                if let Some(b) = val.and_then(Value::as_bool) {
                    active_update = Some(b);
                }
            } else if path == "displayname" {
                if let Some(s) = val.and_then(Value::as_str) {
                    display_name_update = Some(s.to_string());
                }
            } else if path.is_empty() {
                if let Some(obj) = val.and_then(Value::as_object) {
                    if let Some(b) = obj.get("active").and_then(Value::as_bool) {
                        active_update = Some(b);
                    }
                    if let Some(s) = obj.get("displayName").and_then(Value::as_str) {
                        display_name_update = Some(s.to_string());
                    }
                }
            }
        }
    }

    let updated = state.db.write(|conn| {
        auth.check(conn)?;
        let (role, was_active) = account(conn, &user_id)?;
        if role == Role::OrgOwner {
            if was_active && active_update == Some(false) {
                require_other_owner(conn, &user_id)?;
            }
            return Err(ApiError::forbidden(
                "owner_required",
                "SCIM cannot manage owners",
            ));
        }
        let row: Option<(String, String, i64, Option<String>)> = conn
            .query_row(
                "SELECT email, display_name, active, external_id FROM users WHERE id = ?1",
                params![user_id],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
            )
            .optional()?;
        let Some((email, mut display_name, active_int, external_id)) = row else {
            return Err(ApiError::not_found("user_not_found", "user not found"));
        };
        let mut active = active_int != 0;

        if let Some(dn) = display_name_update {
            display_name = dn;
            conn.execute(
                "UPDATE users SET display_name = ?1 WHERE id = ?2",
                params![display_name, user_id],
            )?;
        }

        if let Some(new_active) = active_update {
            active = new_active;
            if active {
                conn.execute("UPDATE users SET active=1 WHERE id=?1", [&user_id])?;
            } else {
                crate::members::offboard::disable(conn, &state, "scim", &user_id)?;
            }
            if active != was_active {
                bump_policy_revision_conn(conn)?;
            }
        }

        record_audit(
            conn,
            None,
            "scim.user_patch",
            &user_id,
            "success",
            &json!({"active": active}),
        )?;

        Ok(scim_user_json(
            &user_id,
            &email,
            &display_name,
            active,
            external_id.as_deref(),
        ))
    })?;

    if active_update.is_some() {
        crate::managed_hosts::retire::flush(&state, &user_id).await?;
    }
    Ok(Json(updated))
}

#[derive(Debug, Deserialize)]
struct ScimMemberRef {
    value: String,
}

#[derive(Debug, Deserialize)]
struct CreateScimGroupRequest {
    #[serde(rename = "displayName")]
    display_name: String,
    slug: Option<String>,
    #[serde(default)]
    members: Vec<ScimMemberRef>,
}

fn slugify(name: &str) -> String {
    let mut out = String::with_capacity(name.len());
    let mut prev_dash = false;
    for ch in name.trim().chars() {
        if ch.is_ascii_alphanumeric() {
            out.push(ch.to_ascii_lowercase());
            prev_dash = false;
        } else if !prev_dash && !out.is_empty() {
            out.push('-');
            prev_dash = true;
        }
    }
    while out.ends_with('-') {
        out.pop();
    }
    if out.is_empty() {
        "group".to_string()
    } else {
        out
    }
}

fn load_scim_group_json(conn: &Connection, group_id: &str) -> Result<Value, ApiError> {
    let (id, slug, name): (String, String, String) = conn.query_row(
        "SELECT id, slug, name FROM groups WHERE id = ?1",
        params![group_id],
        |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
    )?;
    let mut stmt = conn.prepare(
        "SELECT u.id, u.display_name FROM group_members gm
         JOIN users u ON u.id = gm.user_id
         WHERE gm.group_id = ?1 ORDER BY u.id ASC",
    )?;
    let mut rows = stmt.query(params![id])?;
    let mut members = Vec::new();
    while let Some(row) = rows.next()? {
        let uid: String = row.get(0)?;
        let dn: String = row.get(1)?;
        members.push(json!({"value": uid, "display": dn}));
    }
    Ok(json!({
        "schemas": ["urn:ietf:params:scim:schemas:core:2.0:Group"],
        "id": id,
        "slug": slug,
        "displayName": name,
        "members": members,
    }))
}

async fn create_scim_group(
    State(state): State<AppState>,
    auth: ScimAuth,
    Json(req): Json<CreateScimGroupRequest>,
) -> Result<(StatusCode, Json<Value>), ApiError> {
    let slug = req
        .slug
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| slugify(&req.display_name));
    let now = now_ms();
    let group_id = format!("grp_{}", uuid::Uuid::new_v4().simple());

    let res = state.db.write(|conn| {
        auth.check(conn)?;
        let existing: Option<String> = conn
            .query_row(
                "SELECT id FROM groups WHERE slug = ?1",
                params![slug],
                |r| r.get(0),
            )
            .optional()?;
        if existing.is_some() {
            return Err(ApiError::conflict("group_exists", "group already exists"));
        }

        conn.execute(
            "INSERT INTO groups (id, slug, name, data_classification, policy_json, created_at)
             VALUES (?1, ?2, ?3, 'internal', '{}', ?4)",
            params![group_id, slug, req.display_name.trim(), now],
        )?;
        for m in &req.members {
            check_scim_member(conn, &m.value, true)?;
            conn.execute(
                "INSERT OR IGNORE INTO group_members (group_id, user_id, is_group_admin)
                 VALUES (?1, ?2, 0)",
                params![group_id, m.value],
            )?;
        }
        bump_policy_revision_conn(conn)?;
        record_audit(
            conn,
            None,
            "scim.group_create",
            &group_id,
            "success",
            &json!({"slug": slug, "member_count": req.members.len()}),
        )?;
        load_scim_group_json(conn, &group_id)
    })?;

    Ok((StatusCode::CREATED, Json(res)))
}

fn extract_member_ids(val: Option<&Value>) -> Vec<String> {
    let Some(val) = val else {
        return Vec::new();
    };
    match val {
        Value::Array(arr) => arr
            .iter()
            .filter_map(|item| {
                item.get("value")
                    .and_then(Value::as_str)
                    .or_else(|| item.as_str())
                    .map(ToString::to_string)
            })
            .collect(),
        Value::Object(obj) => obj
            .get("value")
            .and_then(Value::as_str)
            .map(|s| vec![s.to_string()])
            .unwrap_or_default(),
        Value::String(s) => vec![s.clone()],
        _ => Vec::new(),
    }
}

fn parse_remove_member_path(path: &str) -> Option<String> {
    // Matches e.g. members[value eq "usr_123"]
    let lower = path.to_ascii_lowercase();
    if !lower.starts_with("members[") {
        return None;
    }
    let start = path.find('"')? + 1;
    let rest = &path[start..];
    let end = rest.find('"')?;
    Some(rest[..end].to_string())
}

fn check_scim_member(conn: &Connection, id: &str, adding: bool) -> Result<(), ApiError> {
    let (role, active) = account(conn, id)?;
    if role == Role::OrgOwner {
        return Err(ApiError::forbidden(
            "owner_required",
            "SCIM cannot manage owners",
        ));
    }
    if adding && (!active || role == Role::ExternalGuest) {
        return Err(ApiError::bad_request(
            "invalid_member_role",
            "invalid group member",
        ));
    }
    Ok(())
}

async fn patch_scim_group(
    State(state): State<AppState>,
    auth: ScimAuth,
    Path(id_or_slug): Path<String>,
    Json(body): Json<Value>,
) -> Result<Json<Value>, ApiError> {
    let res = state.db.write(|conn| {
        auth.check(conn)?;
        let group_id: Option<String> = conn
            .query_row(
                "SELECT id FROM groups WHERE id = ?1 OR slug = ?1 LIMIT 1",
                params![id_or_slug],
                |r| r.get(0),
            )
            .optional()?;
        let Some(group_id) = group_id else {
            return Err(ApiError::not_found("group_not_found", "group not found"));
        };

        if let Some(ops) = body
            .get("Operations")
            .or_else(|| body.get("operations"))
            .and_then(Value::as_array)
        {
            for op in ops {
                let op_name = op
                    .get("op")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_ascii_lowercase();
                let path = op.get("path").and_then(Value::as_str).unwrap_or("");
                let val = op.get("value");

                match op_name.as_str() {
                    "add" => {
                        let ids = if path.eq_ignore_ascii_case("members") {
                            extract_member_ids(val)
                        } else if path.is_empty() {
                            extract_member_ids(val.and_then(|v| v.get("members")))
                        } else {
                            Vec::new()
                        };
                        for uid in ids {
                            check_scim_member(conn, &uid, true)?;
                            conn.execute(
                                "INSERT OR IGNORE INTO group_members (group_id, user_id, is_group_admin)
                                 VALUES (?1, ?2, 0)",
                                params![group_id, uid],
                            )?;
                        }
                    }
                    "remove" => {
                        if let Some(uid) = parse_remove_member_path(path) {
                            check_scim_member(conn, &uid, false)?;
                            conn.execute(
                                "DELETE FROM group_members WHERE group_id = ?1 AND user_id = ?2",
                                params![group_id, uid],
                            )?;
                        } else {
                            let ids = extract_member_ids(val);
                            for uid in ids {
                                check_scim_member(conn, &uid, false)?;
                                conn.execute(
                                    "DELETE FROM group_members WHERE group_id = ?1 AND user_id = ?2",
                                    params![group_id, uid],
                                )?;
                            }
                        }
                    }
                    "replace" => {
                        let ids = if path.eq_ignore_ascii_case("members") {
                            Some(extract_member_ids(val))
                        } else if path.is_empty() {
                            val.and_then(|v| v.get("members"))
                                .map(|m| extract_member_ids(Some(m)))
                        } else {
                            None
                        };
                        if let Some(ids) = ids {
                            let has_owner: bool = conn.query_row(
                                "SELECT EXISTS(SELECT 1 FROM group_members gm JOIN users u ON u.id = gm.user_id
                                 WHERE group_id = ?1 AND u.role = 'org_owner')", [&group_id], |r| r.get(0),
                            )?;
                            if has_owner {
                                return Err(ApiError::forbidden("owner_required", "SCIM cannot replace owner memberships"));
                            }
                            conn.execute(
                                "DELETE FROM group_members WHERE group_id=?1
                                 AND user_id NOT IN (SELECT value FROM json_each(?2))",
                                params![group_id,serde_json::to_string(&ids)?],
                            )?;
                            for uid in ids {
                                check_scim_member(conn, &uid, true)?;
                                conn.execute(
                                    "INSERT OR IGNORE INTO group_members (group_id, user_id, is_group_admin)
                                     VALUES (?1, ?2, 0)",
                                    params![group_id, uid],
                                )?;
                            }
                        }
                    }
                    _ => {}
                }
            }
        }

        if let Some(add_ids) = body.get("add_members") {
            for uid in extract_member_ids(Some(add_ids)) {
                check_scim_member(conn, &uid, true)?;
                conn.execute(
                    "INSERT OR IGNORE INTO group_members (group_id, user_id, is_group_admin)
                     VALUES (?1, ?2, 0)",
                    params![group_id, uid],
                )?;
            }
        }
        if let Some(rem_ids) = body.get("remove_members") {
            for uid in extract_member_ids(Some(rem_ids)) {
                check_scim_member(conn, &uid, false)?;
                conn.execute(
                    "DELETE FROM group_members WHERE group_id = ?1 AND user_id = ?2",
                    params![group_id, uid],
                )?;
            }
        }

        bump_policy_revision_conn(conn)?;
        record_audit(
            conn,
            None,
            "scim.group_patch",
            &group_id,
            "success",
            &json!({}),
        )?;

        load_scim_group_json(conn, &group_id)
    })?;

    Ok(Json(res))
}
