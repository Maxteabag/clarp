mod enrollment;
mod hooks;
mod provision;
mod reservation;
pub(crate) mod retire;
use crate::members::Session;
use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::routing::{delete, get, post};
use axum::{Json, Router};
use org_core::{
    now_ms, random_token_hex, record_audit, sha256_hex, validate_outbound_url, ApiError, AppState,
    ManagedHostPublic, Principal, HOST_TOKEN_TTL_MS,
};
use rusqlite::{params, OptionalExtension};
use serde::Deserialize;
use serde_json::{json, Value};
use std::collections::HashMap;

pub fn router() -> Router<AppState> {
    Router::new()
        .route(
            "/v1/managed-hosts",
            get(list_managed_hosts).post(create_managed_host),
        )
        .route("/v1/managed-hosts/{id}", delete(delete_managed_host))
        .route(
            "/v1/users/{id}/host-reservation",
            post(reservation::reserve),
        )
        .route("/v1/me/host", post(provision::provision_my_host))
        .route("/v1/me/host/credential", post(enrollment::issue))
}

#[derive(Debug, Deserialize)]
struct CreateManagedHostRequest {
    #[serde(default)]
    id: Option<String>,
    #[serde(default)]
    user_id: Option<String>,
    #[serde(default)]
    group_slug: Option<String>,
    host_name: String,
    host_url: String,
    #[serde(default, alias = "host_token_enc")]
    host_token: Option<String>,
    #[serde(default = "default_managed_mode")]
    host_mode: String,
}

fn default_managed_mode() -> String {
    "managed".to_string()
}

fn valid_host_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 128
        && id != "."
        && id != ".."
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
}

fn clean_opt(opt: Option<String>) -> Option<String> {
    opt.map(|s| s.trim().to_string()).filter(|s| !s.is_empty())
}

async fn list_managed_hosts(
    State(state): State<AppState>,
    session: Session,
) -> Result<Json<Value>, ApiError> {
    let hosts = state.db.with_conn(|conn| {
        session.admin(conn)?;
        let mut stmt = conn.prepare(
            "SELECT id, org_id, user_id, group_slug, host_name, host_url, host_token_enc != '',
                    host_mode, created_at_ms, updated_at_ms
             FROM managed_hosts
             WHERE org_id = ?1 AND disabled=0
             ORDER BY created_at_ms ASC, id ASC",
        )?;
        let mut rows = stmt.query(params![state.org_id])?;
        let mut out = Vec::new();
        while let Some(r) = rows.next()? {
            out.push(ManagedHostPublic {
                id: r.get(0)?,
                org_id: r.get(1)?,
                user_id: r.get(2)?,
                group_slug: r.get(3)?,
                host_name: r.get(4)?,
                host_url: r.get(5)?,
                host_mode: r.get(7)?,
                has_token: r.get(6)?,
                created_at_ms: r.get(8)?,
                updated_at_ms: r.get(9)?,
            });
        }
        Ok(out)
    })?;

    Ok(Json(json!({ "managed_hosts": hosts })))
}

fn check_owner_assignment(
    conn: &rusqlite::Connection,
    actor: &Principal,
    host_id: &str,
    new_user: Option<&str>,
) -> Result<(), ApiError> {
    let owner: bool = conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM users WHERE role = 'org_owner'
         AND (id = ?1 OR id = (SELECT user_id FROM managed_hosts WHERE id = ?2)))",
        params![new_user, host_id],
        |row| row.get(0),
    )?;
    if owner && !actor.is_org_owner() {
        return Err(ApiError::forbidden(
            "owner_required",
            "only owners can manage an owner's assignment",
        ));
    }
    Ok(())
}

async fn create_managed_host(
    State(state): State<AppState>,
    session: Session,
    Json(req): Json<CreateManagedHostRequest>,
) -> Result<(StatusCode, Json<ManagedHostPublic>), ApiError> {
    state.db.with_conn(|conn| session.admin(conn))?;
    let host_name = req.host_name.trim().to_string();
    if host_name.is_empty() {
        return Err(ApiError::bad_request(
            "invalid_host_name",
            "host_name must be non-empty",
        ));
    }

    let host_mode = req.host_mode.trim().to_string();
    if !matches!(host_mode.as_str(), "managed" | "personal" | "runner") {
        return Err(ApiError::bad_request(
            "invalid_host_mode",
            "host_mode must be 'managed', 'personal', or 'runner'",
        ));
    }

    let validated_url = validate_outbound_url(&req.host_url, state.allow_loopback_outbound)?;
    if validated_url.query().is_some() || validated_url.fragment().is_some() {
        return Err(ApiError::bad_request(
            "invalid_host_url",
            "expected a Host base URL",
        ));
    }
    let host_url = validated_url.as_str().trim_end_matches('/').to_string();

    let user_id = clean_opt(req.user_id);
    let group_slug = clean_opt(req.group_slug);
    if user_id.is_some() && group_slug.is_some() {
        return Err(ApiError::bad_request(
            "ambiguous_assignment",
            "managed host assignment must target user_id, group_slug, or neither (org default)",
        ));
    }

    let id = match clean_opt(req.id) {
        Some(custom) => {
            if !valid_host_id(&custom) {
                return Err(ApiError::bad_request(
                    "invalid_host_id",
                    "managed host id must match ^[A-Za-z0-9._-]+$ (max 128 chars)",
                ));
            }
            custom
        }
        None => format!("mhs_{}", uuid::Uuid::new_v4().simple()),
    };

    let raw_token = clean_opt(req.host_token).unwrap_or_default();
    let token_enc = state.signing_key.seal_secret(&raw_token)?;
    let has_token = !raw_token.is_empty();
    let now = now_ms();

    let created_at_ms = state.db.write(|conn| {
        let principal = session.admin(conn)?;
        check_owner_assignment(conn, &principal, &id, user_id.as_deref())?;
        if let Some(uid) = &user_id {
            let (role, active) = crate::members::account(conn, uid)?;
            if !active || role == org_core::Role::ExternalGuest {
                return Err(ApiError::forbidden(
                    "invalid_assignment",
                    "active internal member required",
                ));
            }
        }
        let protected: bool = conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM host_jobs WHERE host_id=?1 OR owner_hash=?6)
             OR EXISTS(SELECT 1 FROM host_reservations WHERE host_id=?1)
             OR EXISTS(SELECT 1 FROM managed_hosts WHERE id=?1 AND
                 (disabled!=0 OR org_id!=?2 OR (host_token_enc!='' AND ?7=0 AND
                  (user_id IS NOT ?3 OR group_slug IS NOT ?4 OR host_url!=?5))))
             OR EXISTS(SELECT 1 FROM managed_hosts h JOIN host_jobs j ON j.host_id=h.id
                       WHERE h.host_url=?5)
             OR EXISTS(SELECT 1 FROM tokens WHERE kind='host' AND host_id=?1
                       AND NOT EXISTS(SELECT 1 FROM managed_hosts WHERE id=?1))",
            params![
                id,
                state.org_id,
                user_id,
                group_slug,
                host_url,
                sha256_hex(raw_token.as_bytes()),
                has_token
            ],
            |r| r.get(0),
        )?;
        if protected {
            return Err(ApiError::conflict(
                "protected_host",
                "cannot reuse a managed Host or credential",
            ));
        }
        let existing_created: Option<i64> = conn
            .query_row(
                "SELECT created_at_ms FROM managed_hosts WHERE id = ?1",
                params![id],
                |r| r.get(0),
            )
            .optional()?;
        let created_ts = existing_created.unwrap_or(now);

        conn.execute(
            "INSERT INTO managed_hosts (
                id, org_id, user_id, group_slug, host_name, host_url, host_token_enc,
                host_mode, created_at_ms, updated_at_ms
             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)
             ON CONFLICT(id) DO UPDATE SET
                user_id = excluded.user_id,
                group_slug = excluded.group_slug,
                host_name = excluded.host_name,
                host_url = excluded.host_url,
                host_token_enc = CASE
                    WHEN excluded.host_token_enc != '' THEN excluded.host_token_enc
                    ELSE managed_hosts.host_token_enc
                END,
                host_mode = excluded.host_mode,
                updated_at_ms = excluded.updated_at_ms",
            params![
                id,
                state.org_id,
                user_id,
                group_slug,
                host_name,
                host_url,
                token_enc,
                host_mode,
                created_ts,
                now
            ],
        )?;

        record_audit(
            conn,
            Some(&principal.user_id),
            "managed_host.register",
            &format!("managed_host:{id}"),
            "success",
            &json!({
                "host_id": id,
                "user_id": user_id,
                "group_slug": group_slug,
                "host_name": host_name,
                "host_url": host_url,
                "host_mode": host_mode,
                "has_token": has_token,
            }),
        )?;
        Ok(created_ts)
    })?;

    Ok((
        StatusCode::CREATED,
        Json(ManagedHostPublic {
            id,
            org_id: state.org_id,
            user_id,
            group_slug,
            host_name,
            host_url,
            host_mode,
            has_token,
            created_at_ms,
            updated_at_ms: now,
        }),
    ))
}

async fn delete_managed_host(
    State(state): State<AppState>,
    session: Session,
    Path(id): Path<String>,
) -> Result<Json<Value>, ApiError> {
    let retired = state.db.write(|conn| {
        let principal = session.admin(conn)?;
        check_owner_assignment(conn, &principal, &id, None)?;
        let retired: Option<String> = conn.query_row(
            "UPDATE host_jobs SET phase='stopping' WHERE host_id=?1 AND org_id=?2 AND phase='ready'
             RETURNING user_id", params![id,state.org_id], |r| r.get(0),
        ).optional()?;
        let deleted = conn.execute(
            "DELETE FROM managed_hosts WHERE id = ?1 AND org_id = ?2",
            params![id, state.org_id],
        )?;
        if deleted == 0 {
            return Err(ApiError::not_found(
                "managed_host_not_found",
                "managed host not found",
            ));
        }
        record_audit(
            conn,
            Some(&principal.user_id),
            "managed_host.delete",
            &format!("managed_host:{id}"),
            "success",
            &json!({ "host_id": id }),
        )?;
        Ok(retired)
    })?;
    if let Some(user) = retired {
        retire::flush(&state, &user).await?;
    }
    Ok(Json(json!({ "ok": true, "id": id })))
}

pub(crate) struct HostLabel {
    pub id: String,
    pub name: String,
}

// The directory and provisioning share one selection rule. Only provisioning
// reads connection details, and only for the selected Host.
#[derive(Default)]
pub(crate) struct Assignments {
    users: HashMap<String, HostLabel>,
    groups: HashMap<String, HostLabel>,
    default: Option<HostLabel>,
}

impl Assignments {
    pub(crate) fn load(conn: &rusqlite::Connection, org: &str) -> Result<Self, ApiError> {
        let mut result = Self::default();
        let mut stmt = conn.prepare(
            "SELECT user_id, group_slug, id, host_name FROM managed_hosts WHERE org_id = ?1 AND disabled=0
             ORDER BY updated_at_ms DESC, created_at_ms DESC, rowid ASC",
        )?;
        let mut rows = stmt.query([org])?;
        while let Some(row) = rows.next()? {
            let user: Option<String> = row.get(0)?;
            let group: Option<String> = row.get(1)?;
            let host = HostLabel {
                id: row.get(2)?,
                name: row.get(3)?,
            };
            if let Some(id) = user {
                result.users.entry(id).or_insert(host);
            } else if let Some(slug) = group.filter(|s| !s.is_empty()) {
                result.groups.entry(slug).or_insert(host);
            } else {
                result.default.get_or_insert(host);
            }
        }
        Ok(result)
    }

    pub(crate) fn resolve(
        &self,
        user: &str,
        groups: &[String],
    ) -> Option<(&HostLabel, &'static str)> {
        self.users
            .get(user)
            .map(|h| (h, "user"))
            .or_else(|| {
                groups
                    .iter()
                    .find_map(|slug| self.groups.get(slug))
                    .map(|h| (h, "group"))
            })
            .or_else(|| self.default.as_ref().map(|h| (h, "org_default")))
    }
}

fn assignment(
    conn: &rusqlite::Connection,
    state: &AppState,
    principal: &Principal,
    host: &HostLabel,
    match_type: &str,
) -> Result<Json<Value>, ApiError> {
    let inactive: bool = conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM host_jobs j LEFT JOIN tokens t ON j.org_hash=t.token_hash
         WHERE j.host_id=?1 AND (j.phase!='ready' OR t.token_hash IS NULL OR t.revoked!=0
             OR t.expires_at<=?2 OR t.user_id IS NOT ?3 OR t.host_id IS NOT ?1 OR t.kind!='host'))",
        params![host.id, now_ms(), principal.user_id],
        |r| r.get(0),
    )?;
    if inactive {
        return Err(ApiError::forbidden(
            "host_inactive",
            "Host credential is inactive",
        ));
    }
    let (url, token, mode): (String, String, String) = conn.query_row(
            "SELECT host_url, host_token_enc, host_mode FROM managed_hosts WHERE id = ?1 AND org_id = ?2 AND disabled=0",
            params![host.id, state.org_id], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?))
        )?;
    let session_token = if !token.is_empty() {
        state.signing_key.open_secret(&token)?
    } else {
        let now = now_ms();
        let minted = format!("pod_ht_{}", random_token_hex(24));
        let hash = sha256_hex(minted.as_bytes());
        conn.execute(
                "INSERT INTO tokens (token_hash, kind, user_id, device_id, host_id, revoked, used, expires_at, created_at)
                 VALUES (?1, 'host', ?2, NULL, ?3, 0, 0, ?4, ?5)",
                params![hash, principal.user_id, host.id, now + HOST_TOKEN_TTL_MS, now],
            )?;
        minted
    };

    record_audit(
        conn,
        Some(&principal.user_id),
        "managed_host.provision",
        &format!("managed_host:{}", host.id),
        "success",
        &json!({
            "host_id": host.id,
            "match_type": match_type,
            "host_mode": mode,
        }),
    )?;

    Ok(Json(json!({
        "host_id": host.id,
        "host_url": url,
        "host_mode": mode,
        "host_name": host.name,
        "org_id": state.org_id,
        "org_name": state.org_name,
        "session_token": session_token,
        "bundle_url": "/v1/bundle",
        "org_public_key": state.signing_key.public_key_b64(),
    })))
}
