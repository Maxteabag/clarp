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

pub fn router() -> Router<AppState> {
    Router::new()
        .route(
            "/v1/managed-hosts",
            get(list_managed_hosts).post(create_managed_host),
        )
        .route("/v1/managed-hosts/{id}", delete(delete_managed_host))
        .route("/v1/me/host", post(provision_my_host))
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
    principal: Principal,
) -> Result<Json<Value>, ApiError> {
    if !principal.is_org_admin() {
        return Err(ApiError::forbidden(
            "forbidden",
            "only org_owner or org_admin can list managed hosts",
        ));
    }

    let hosts = state.db.with_conn(|conn| {
        let mut stmt = conn.prepare(
            "SELECT id, org_id, user_id, group_slug, host_name, host_url, host_token_enc,
                    host_mode, created_at_ms, updated_at_ms
             FROM managed_hosts
             WHERE org_id = ?1
             ORDER BY created_at_ms ASC, id ASC",
        )?;
        let mut rows = stmt.query(params![state.org_id])?;
        let mut out = Vec::new();
        while let Some(r) = rows.next()? {
            let token_enc: String = r.get(6)?;
            out.push(ManagedHostPublic {
                id: r.get(0)?,
                org_id: r.get(1)?,
                user_id: r.get(2)?,
                group_slug: r.get(3)?,
                host_name: r.get(4)?,
                host_url: r.get(5)?,
                host_mode: r.get(7)?,
                has_token: !token_enc.is_empty(),
                created_at_ms: r.get(8)?,
                updated_at_ms: r.get(9)?,
            });
        }
        Ok(out)
    })?;

    Ok(Json(json!({ "managed_hosts": hosts })))
}

async fn create_managed_host(
    State(state): State<AppState>,
    principal: Principal,
    Json(req): Json<CreateManagedHostRequest>,
) -> Result<(StatusCode, Json<ManagedHostPublic>), ApiError> {
    if !principal.is_org_admin() {
        return Err(ApiError::forbidden(
            "forbidden",
            "only org_owner or org_admin can manage managed hosts",
        ));
    }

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

    let created_at_ms = state.db.with_active_account(&principal, |conn| {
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
    principal: Principal,
    Path(id): Path<String>,
) -> Result<Json<Value>, ApiError> {
    if !principal.is_org_admin() {
        return Err(ApiError::forbidden(
            "forbidden",
            "only org_owner or org_admin can delete managed hosts",
        ));
    }

    state.db.with_active_account(&principal, |conn| {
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
        Ok(())
    })?;

    Ok(Json(json!({ "ok": true, "id": id })))
}

struct ResolvedManagedHost {
    id: String,
    host_name: String,
    host_url: String,
    host_token_enc: String,
    host_mode: String,
    match_type: &'static str,
}

async fn provision_my_host(
    State(state): State<AppState>,
    principal: Principal,
) -> Result<Json<Value>, ApiError> {
    if principal.is_external_guest() {
        return Err(ApiError::forbidden(
            "forbidden",
            "external guests cannot provision a managed host",
        ));
    }

    let (resolved, session_token) = state.db.with_active_account(&principal, |conn| {
        type RowTuple = (String, String, String, String, String);

        // 1. Exact user_id match first.
        let by_user: Option<RowTuple> = conn
            .query_row(
                "SELECT id, host_name, host_url, host_token_enc, host_mode
                 FROM managed_hosts
                 WHERE org_id = ?1 AND user_id = ?2
                 ORDER BY updated_at_ms DESC, created_at_ms DESC
                 LIMIT 1",
                params![state.org_id, principal.user_id],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)),
            )
            .optional()?;

        let mut found = by_user.map(|(id, host_name, host_url, host_token_enc, host_mode)| {
            ResolvedManagedHost {
                id,
                host_name,
                host_url,
                host_token_enc,
                host_mode,
                match_type: "user",
            }
        });

        // 2. Matching group_slug (in deterministic sorted group order).
        if found.is_none() {
            for slug in &principal.groups {
                let by_group: Option<RowTuple> = conn
                    .query_row(
                        "SELECT id, host_name, host_url, host_token_enc, host_mode
                         FROM managed_hosts
                         WHERE org_id = ?1 AND user_id IS NULL AND group_slug = ?2
                         ORDER BY updated_at_ms DESC, created_at_ms DESC
                         LIMIT 1",
                        params![state.org_id, slug],
                        |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)),
                    )
                    .optional()?;
                if let Some((id, host_name, host_url, host_token_enc, host_mode)) = by_group {
                    found = Some(ResolvedManagedHost {
                        id,
                        host_name,
                        host_url,
                        host_token_enc,
                        host_mode,
                        match_type: "group",
                    });
                    break;
                }
            }
        }

        // 3. Org default managed host (both user_id and group_slug unset).
        if found.is_none() {
            let by_org: Option<RowTuple> = conn
                .query_row(
                    "SELECT id, host_name, host_url, host_token_enc, host_mode
                     FROM managed_hosts
                     WHERE org_id = ?1
                       AND user_id IS NULL
                       AND (group_slug IS NULL OR group_slug = '')
                     ORDER BY updated_at_ms DESC, created_at_ms DESC
                     LIMIT 1",
                    params![state.org_id],
                    |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)),
                )
                .optional()?;
            if let Some((id, host_name, host_url, host_token_enc, host_mode)) = by_org {
                found = Some(ResolvedManagedHost {
                    id,
                    host_name,
                    host_url,
                    host_token_enc,
                    host_mode,
                    match_type: "org_default",
                });
            }
        }

        let Some(host) = found else {
            return Err(ApiError::not_found(
                "managed_host_not_assigned",
                "no managed host is assigned for this user, their groups, or organization default",
            ));
        };

        let session_token = if !host.host_token_enc.is_empty() {
            state.signing_key.open_secret(&host.host_token_enc)?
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
                "match_type": host.match_type,
                "host_mode": host.host_mode,
            }),
        )?;

        Ok((host, session_token))
    })?;

    Ok(Json(json!({
        "host_id": resolved.id,
        "host_url": resolved.host_url,
        "host_mode": resolved.host_mode,
        "host_name": resolved.host_name,
        "org_id": state.org_id,
        "org_name": state.org_name,
        "session_token": session_token,
        "bundle_url": "/v1/bundle",
        "org_public_key": state.signing_key.public_key_b64(),
    })))
}
