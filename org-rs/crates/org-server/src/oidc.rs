mod identity;
mod jwt;
use crate::members::Session;
use axum::extract::State;
use axum::routing::{get, post};
use axum::{Json, Router};
use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine as _};
use jwt::{verify_jwt_with_jwks, JwksDocument};
use org_core::{
    bump_policy_revision_conn, constant_time_eq, get_meta_conn, issue_device_tokens,
    load_user_groups, now_ms, random_token_hex, record_audit, resolve_and_pin_outbound_url,
    set_meta_conn, validate_outbound_url, ApiError, AppState, Principal, Role, UserProfile,
};
use rusqlite::{params, OptionalExtension};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::collections::HashMap;

pub fn router() -> Router<AppState> {
    Router::new()
        .route(
            "/v1/auth/oidc/config",
            get(get_oidc_config).put(put_oidc_config),
        )
        .route("/v1/auth/oidc/start", post(oidc_start))
        .route("/v1/auth/oidc/callback", post(oidc_callback))
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct OidcConfig {
    pub enabled: bool,
    pub issuer_url: String,
    pub client_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub client_secret: Option<String>,
    pub jwks_uri: String,
    pub authorization_endpoint: String,
    pub token_endpoint: String,
    #[serde(default = "default_group_claim")]
    pub group_claim: String,
    #[serde(default)]
    pub group_role_map: HashMap<String, String>,
}

fn default_group_claim() -> String {
    "groups".to_string()
}

fn load_oidc_config(state: &AppState) -> Result<Option<OidcConfig>, ApiError> {
    state.db.with_conn(|conn| {
        let Some(raw) = get_meta_conn(conn, "oidc_config")? else {
            return Ok(None);
        };
        let cfg: OidcConfig = serde_json::from_str(&raw)?;
        Ok(Some(cfg))
    })
}

fn check_owner(session: &Session, conn: &rusqlite::Connection) -> Result<Principal, ApiError> {
    let principal = session.admin(conn)?;
    if !principal.is_org_owner() {
        return Err(ApiError::forbidden(
            "forbidden",
            "only org_owner can configure OIDC",
        ));
    }
    Ok(principal)
}

async fn put_oidc_config(
    State(state): State<AppState>,
    session: Session,
    Json(cfg): Json<OidcConfig>,
) -> Result<Json<Value>, ApiError> {
    state.db.with_conn(|conn| check_owner(&session, conn))?;
    for (group_name, role_str) in &cfg.group_role_map {
        let Some(mapped) = Role::from_str_role(role_str) else {
            return Err(ApiError::bad_request(
                "invalid_role",
                format!("unsupported role '{role_str}' for group '{group_name}'"),
            ));
        };
        if mapped == Role::OrgOwner {
            return Err(ApiError::bad_request(
                "forbidden_role_mapping",
                "group_role_map cannot grant org_owner",
            ));
        }
    }
    if cfg.enabled || !cfg.token_endpoint.trim().is_empty() {
        validate_outbound_url(&cfg.token_endpoint, state.allow_loopback_outbound)?;
    }
    if cfg.enabled || !cfg.jwks_uri.trim().is_empty() {
        validate_outbound_url(&cfg.jwks_uri, state.allow_loopback_outbound)?;
    }
    if cfg.enabled || !cfg.authorization_endpoint.trim().is_empty() {
        validate_outbound_url(&cfg.authorization_endpoint, state.allow_loopback_outbound)?;
    }
    if cfg.enabled || !cfg.issuer_url.trim().is_empty() {
        validate_outbound_url(&cfg.issuer_url, state.allow_loopback_outbound)?;
    }
    let raw = serde_json::to_string(&cfg)?;
    state.db.write(|conn| {
        let principal = check_owner(&session, conn)?;
        // Invalidate challenges started under the previous issuer or client.
        conn.execute("DELETE FROM oidc_states", [])?;
        set_meta_conn(conn, "oidc_config", &raw)?;
        record_audit(
            conn,
            Some(&principal.user_id),
            "oidc.config_update",
            "oidc",
            "success",
            &json!({"enabled": cfg.enabled, "issuer_url": cfg.issuer_url, "client_id": cfg.client_id}),
        )?;
        Ok(())
    })?;
    Ok(Json(json!({"ok": true})))
}

async fn get_oidc_config(
    State(state): State<AppState>,
    principal: Principal,
) -> Result<Json<Value>, ApiError> {
    if !principal.is_org_admin() {
        return Err(ApiError::forbidden(
            "forbidden",
            "only org_owner or org_admin can read OIDC config",
        ));
    }
    let Some(mut cfg) = load_oidc_config(&state)? else {
        return Ok(Json(json!({"enabled": false})));
    };
    if cfg.client_secret.is_some() {
        cfg.client_secret = Some("[REDACTED]".to_string());
    }
    Ok(Json(serde_json::to_value(cfg)?))
}

#[derive(Debug, Deserialize)]
struct OidcStartRequest {
    redirect_uri: String,
    code_challenge: String,
    #[serde(default = "default_challenge_method")]
    code_challenge_method: String,
    #[serde(default = "default_device_name")]
    device_name: String,
}

fn default_challenge_method() -> String {
    "S256".to_string()
}

fn default_device_name() -> String {
    "oidc-device".to_string()
}

fn percent_encode(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    for byte in input.bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.' | b'~') {
            out.push(byte as char);
        } else {
            out.push_str(&format!("%{byte:02X}"));
        }
    }
    out
}

async fn oidc_start(
    State(state): State<AppState>,
    Json(req): Json<OidcStartRequest>,
) -> Result<Json<Value>, ApiError> {
    let cfg = load_oidc_config(&state)?
        .filter(|c| c.enabled)
        .ok_or_else(|| ApiError::bad_request("oidc_not_enabled", "OIDC is not enabled"))?;

    if req.code_challenge_method != "S256" {
        return Err(ApiError::bad_request(
            "invalid_pkce_method",
            "only S256 PKCE code_challenge_method is supported",
        ));
    }

    let state_param = random_token_hex(20);
    let now = now_ms();
    let expires_at = now + 10 * 60 * 1000;

    state.db.write(|conn| {
        identity::current(conn, &cfg)?;
        conn.execute(
            "INSERT INTO oidc_states (state, redirect_uri, code_challenge, code_challenge_method, device_name, expires_at, used)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, 0)",
            params![
                state_param,
                req.redirect_uri,
                req.code_challenge,
                req.code_challenge_method,
                req.device_name,
                expires_at
            ],
        )?;
        Ok(())
    })?;

    let sep = if cfg.authorization_endpoint.contains('?') {
        "&"
    } else {
        "?"
    };
    let authorization_url = format!(
        "{}{sep}response_type=code&client_id={}&redirect_uri={}&scope=openid%20profile%20email&state={}&code_challenge={}&code_challenge_method=S256",
        cfg.authorization_endpoint,
        percent_encode(&cfg.client_id),
        percent_encode(&req.redirect_uri),
        percent_encode(&state_param),
        percent_encode(&req.code_challenge),
    );

    Ok(Json(json!({
        "state": state_param,
        "authorization_url": authorization_url,
    })))
}

#[derive(Debug, Deserialize)]
struct OidcCallbackRequest {
    state: String,
    code: String,
    code_verifier: String,
}

#[derive(Debug, Deserialize)]
struct TokenEndpointResponse {
    id_token: String,
}

fn mapped_role(groups: &[String], mapping: &HashMap<String, String>) -> Role {
    // Member is the fallback only when there is no valid mapping. Starting
    // the precedence comparison at Member would silently upgrade guests.
    groups
        .iter()
        .filter_map(|name| mapping.get(name))
        .filter_map(|value| Role::from_str_role(value))
        .filter(|role| *role != Role::OrgOwner)
        .max_by_key(role_precedence)
        .unwrap_or(Role::Member)
}

fn role_precedence(role: &Role) -> u8 {
    match role {
        Role::ExternalGuest => 0,
        Role::Member => 1,
        Role::GroupAdmin => 2,
        Role::OrgAdmin => 3,
        Role::OrgOwner => 4,
    }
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

struct OidcStateRow {
    redirect_uri: String,
    code_challenge: String,
    device_name: String,
    expires_at: i64,
    used: i64,
}

async fn oidc_callback(
    State(state): State<AppState>,
    Json(req): Json<OidcCallbackRequest>,
) -> Result<Json<Value>, ApiError> {
    let cfg = load_oidc_config(&state)?
        .filter(|c| c.enabled)
        .ok_or_else(|| ApiError::bad_request("oidc_not_enabled", "OIDC is not enabled"))?;

    let (redirect_uri, code_challenge, device_name) = state.db.write(|conn| {
        identity::current(conn, &cfg)?;
        let row: Option<OidcStateRow> = conn
            .query_row(
                "SELECT redirect_uri, code_challenge, device_name, expires_at, used
                 FROM oidc_states WHERE state = ?1",
                params![req.state],
                |r| {
                    Ok(OidcStateRow {
                        redirect_uri: r.get(0)?,
                        code_challenge: r.get(1)?,
                        device_name: r.get(2)?,
                        expires_at: r.get(3)?,
                        used: r.get(4)?,
                    })
                },
            )
            .optional()?;

        let Some(OidcStateRow {
            redirect_uri,
            code_challenge,
            device_name,
            expires_at,
            used,
        }) = row
        else {
            return Err(ApiError::unauthorized(
                "invalid_state",
                "unknown OIDC state",
            ));
        };
        if used != 0 || expires_at <= now_ms() {
            return Err(ApiError::unauthorized(
                "expired_state",
                "OIDC state is used or expired",
            ));
        }

        let computed = URL_SAFE_NO_PAD.encode(Sha256::digest(req.code_verifier.as_bytes()));
        if !constant_time_eq(computed.as_bytes(), code_challenge.as_bytes()) {
            return Err(ApiError::unauthorized(
                "pkce_verification_failed",
                "PKCE code_verifier does not match code_challenge",
            ));
        }

        conn.execute(
            "UPDATE oidc_states SET used = 1 WHERE state = ?1",
            params![req.state],
        )?;
        Ok((redirect_uri, code_challenge, device_name))
    })?;
    let _ = code_challenge;

    let mut form_params: Vec<(&str, String)> = vec![
        ("grant_type", "authorization_code".to_string()),
        ("code", req.code.clone()),
        ("redirect_uri", redirect_uri),
        ("client_id", cfg.client_id.clone()),
        ("code_verifier", req.code_verifier.clone()),
    ];
    if let Some(ref secret) = cfg.client_secret {
        form_params.push(("client_secret", secret.clone()));
    }

    let token_target =
        resolve_and_pin_outbound_url(&cfg.token_endpoint, state.allow_loopback_outbound).await?;
    let token_resp = token_target
        .client
        .post(token_target.url)
        .form(&form_params)
        .send()
        .await
        .map_err(|_| {
            ApiError::unauthorized(
                "oidc_token_exchange_failed",
                "failed to reach OIDC token endpoint",
            )
        })?;
    if token_resp.status().is_redirection() {
        return Err(ApiError::unauthorized(
            "oidc_redirect_blocked",
            "OIDC token endpoint attempted a redirect",
        ));
    }
    if !token_resp.status().is_success() {
        return Err(ApiError::unauthorized(
            "oidc_token_exchange_failed",
            "OIDC token endpoint rejected the exchange",
        ));
    }
    let token_body: TokenEndpointResponse = token_resp.json().await.map_err(|_| {
        ApiError::unauthorized(
            "oidc_token_parse_failed",
            "failed to parse OIDC token response",
        )
    })?;

    let jwks_target =
        resolve_and_pin_outbound_url(&cfg.jwks_uri, state.allow_loopback_outbound).await?;
    let jwks_resp = jwks_target
        .client
        .get(jwks_target.url)
        .send()
        .await
        .map_err(|_| {
            ApiError::unauthorized(
                "oidc_jwks_fetch_failed",
                "failed to reach OIDC JWKS endpoint",
            )
        })?;
    if jwks_resp.status().is_redirection() {
        return Err(ApiError::unauthorized(
            "oidc_redirect_blocked",
            "OIDC JWKS endpoint attempted a redirect",
        ));
    }
    if !jwks_resp.status().is_success() {
        return Err(ApiError::unauthorized(
            "oidc_jwks_fetch_failed",
            "OIDC JWKS endpoint returned an error",
        ));
    }
    let jwks: JwksDocument = jwks_resp.json().await.map_err(|_| {
        ApiError::unauthorized(
            "oidc_jwks_parse_failed",
            "failed to parse OIDC JWKS response",
        )
    })?;

    let claims =
        verify_jwt_with_jwks(&token_body.id_token, &jwks, &cfg.issuer_url, &cfg.client_id)?;

    let sub = claims
        .get("sub")
        .and_then(Value::as_str)
        .filter(|s| !s.trim().is_empty())
        .ok_or_else(|| ApiError::unauthorized("missing_sub", "ID token missing sub claim"))?
        .to_string();
    let claimed_email = claims
        .get("email")
        .or_else(|| claims.get("preferred_username"))
        .or_else(|| claims.get("upn"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToString::to_string);
    let email_verified = claims.get("email").and_then(Value::as_str).is_some()
        && claims.get("email_verified").and_then(Value::as_bool) == Some(true);
    let email = claimed_email.unwrap_or_else(|| format!("{sub}@oidc.local"));
    let display_name = claims
        .get("name")
        .or_else(|| claims.get("display_name"))
        .and_then(Value::as_str)
        .map(ToString::to_string)
        .unwrap_or_else(|| email.clone());

    let raw_groups: Vec<String> = claims
        .get(&cfg.group_claim)
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(Value::as_str)
                .map(ToString::to_string)
                .collect()
        })
        .unwrap_or_default();

    let assigned_role = mapped_role(&raw_groups, &cfg.group_role_map);

    let result = state.db.write(|conn| {
        let now = now_ms();
        // Do not issue a device after a concurrent account or identity change.
        let collision: bool = conn.query_row(
            "SELECT (SELECT count(*) FROM users WHERE external_id = ?1) > 1
             OR (SELECT count(*) FROM users WHERE email = ?2 COLLATE NOCASE) > 1
             OR (?3 AND EXISTS(SELECT 1 FROM users a JOIN users b ON a.id != b.id
                 WHERE a.external_id = ?1 AND b.email = ?2 COLLATE NOCASE))",
            params![sub, email, email_verified], |r| r.get(0),
        )?;
        if collision {
            return Err(ApiError::conflict("ambiguous_account", "ambiguous login identity"));
        }
        type UserRow = (String, String, String, i64, Option<String>);
        let by_sub: Option<UserRow> = conn
            .query_row(
                "SELECT id, email, role, active, external_id FROM users WHERE external_id = ?1 LIMIT 1",
                params![sub],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)),
            )
            .optional()?;

        let (user_id, final_email, final_role) = if let Some((
            uid,
            existing_email,
            existing_role_str,
            active,
            _,
        )) = by_sub
        {
            if active == 0 {
                record_audit(
                    conn,
                    Some(&uid),
                    "oidc.login",
                    &uid,
                    "denied",
                    &json!({"reason": "user_inactive"}),
                )?;
                return Ok(Err(ApiError::unauthorized(
                    "user_inactive",
                    "user account is deactivated",
                )));
            }
            let final_role = match existing_role_str.as_str() {
                "org_owner" => Role::OrgOwner,
                "external_guest" => Role::ExternalGuest,
                _ => assigned_role.clone(),
            };
            let next_email = if email_verified {
                email.clone()
            } else {
                existing_email
            };
            conn.execute(
                "UPDATE users SET email = ?1, display_name = ?2, role = ?3 WHERE id = ?4",
                params![next_email, display_name, final_role.as_str(), uid],
            )?;
            (uid, next_email, final_role)
        } else {
            let by_email: Option<UserRow> = conn
                .query_row(
                    "SELECT id, email, role, active, external_id FROM users WHERE LOWER(email) = LOWER(?1) LIMIT 1",
                    params![email],
                    |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)),
                )
                .optional()?;

            if let Some((uid, existing_email, existing_role_str, active, existing_external_id)) =
                by_email
            {
                if active == 0 {
                    record_audit(
                        conn,
                        Some(&uid),
                        "oidc.login",
                        &uid,
                        "denied",
                        &json!({"reason": "user_inactive"}),
                    )?;
                    return Ok(Err(ApiError::unauthorized(
                        "user_inactive",
                        "user account is deactivated",
                    )));
                }
                if !email_verified {
                    record_audit(
                        conn,
                        Some(&uid),
                        "oidc.login",
                        &uid,
                        "denied",
                        &json!({"reason": "email_not_verified"}),
                    )?;
                    return Ok(Err(ApiError::unauthorized(
                        "email_not_verified",
                        "verified email claim is required to link an existing account",
                    )));
                }
                if existing_external_id
                    .as_deref()
                    .is_some_and(|bound| !bound.is_empty() && bound != sub)
                {
                    record_audit(
                        conn,
                        Some(&uid),
                        "oidc.login",
                        &uid,
                        "denied",
                        &json!({"reason": "external_id_mismatch"}),
                    )?;
                    return Ok(Err(ApiError::unauthorized(
                        "external_id_mismatch",
                        "account is already linked to a different OIDC subject",
                    )));
                }
                let final_role = match existing_role_str.as_str() {
                    "org_owner" => Role::OrgOwner,
                    "external_guest" => Role::ExternalGuest,
                    _ => assigned_role.clone(),
                };
                conn.execute(
                    "UPDATE users SET display_name = ?1, role = ?2, external_id = ?3 WHERE id = ?4",
                    params![display_name, final_role.as_str(), sub, uid],
                )?;
                (uid, existing_email, final_role)
            } else {
                let uid = format!("usr_{}", uuid::Uuid::new_v4().simple());
                conn.execute(
                    "INSERT INTO users (id, email, display_name, role, active, external_id, created_at)
                     VALUES (?1, ?2, ?3, ?4, 1, ?5, ?6)",
                    params![uid, email, display_name, assigned_role.as_str(), sub, now],
                )?;
                (uid, email.clone(), assigned_role.clone())
            }
        };

        identity::bind(conn, &cfg, &req.state, &user_id)?;

        // Synchronize group memberships from IdP group_claim (never for external_guest).
        if final_role == Role::ExternalGuest {
            crate::managed_hosts::retire::suspend(conn, &state, &user_id)?;
            crate::members::update_memberships(conn, &user_id, &final_role)?;
        } else {
            // Preserve grants attached to memberships that did not change.
            let mut retained = Vec::new();
            conn.execute(
                "UPDATE group_members SET is_group_admin=0 WHERE user_id=?1", [&user_id],
            )?;
            for raw_g in &raw_groups {
                let slug = slugify(raw_g);
                let group_id: String = match conn
                    .query_row(
                        "SELECT id FROM groups WHERE slug = ?1 OR LOWER(name) = LOWER(?2) LIMIT 1",
                        params![slug, raw_g],
                        |r| r.get(0),
                    )
                    .optional()?
                {
                    Some(id) => id,
                    None => {
                        let id = format!("grp_{}", uuid::Uuid::new_v4().simple());
                        conn.execute(
                            "INSERT INTO groups (id, slug, name, data_classification, policy_json, created_at)
                             VALUES (?1, ?2, ?3, 'internal', '{}', ?4)",
                            params![id, slug, raw_g, now],
                        )?;
                        id
                    }
                };
                let is_group_admin = i64::from(
                    cfg.group_role_map
                        .get(raw_g)
                        .map(|r| r == "group_admin")
                        .unwrap_or(false),
                );
                conn.execute(
                    "INSERT INTO group_members (group_id, user_id, is_group_admin)
                     VALUES (?1, ?2, ?3)
                     ON CONFLICT(group_id, user_id) DO UPDATE SET is_group_admin = MAX(is_group_admin, excluded.is_group_admin)",
                    params![group_id, user_id, is_group_admin],
                )?;
                retained.push(group_id);
            }
            conn.execute(
                "DELETE FROM group_members WHERE user_id=?1 AND group_id NOT IN (SELECT value FROM json_each(?2))",
                params![user_id,serde_json::to_string(&retained)?],
            )?;
            bump_policy_revision_conn(conn)?;
        }

        let device_id = format!("dev_{}", uuid::Uuid::new_v4().simple());
        conn.execute(
            "INSERT INTO devices (id, user_id, name, revoked, created_at)
             VALUES (?1, ?2, ?3, 0, ?4)",
            params![device_id, user_id, device_name, now],
        )?;
        let (access_token, refresh_token) = issue_device_tokens(conn, &user_id, &device_id)?;
        let (groups, admin_groups) = load_user_groups(conn, &user_id)?;

        record_audit(
            conn,
            Some(&user_id),
            "oidc.login",
            &user_id,
            "success",
            &json!({"device_id": device_id, "groups": groups, "role": final_role.as_str()}),
        )?;

        let user = UserProfile {
            id: user_id,
            email: final_email,
            display_name,
            role: final_role,
            active: true,
            groups,
            admin_groups,
        };

        Ok(Ok(json!({
            "user": user,
            "device_id": device_id,
            "access_token": access_token,
            "refresh_token": refresh_token,
        })))
    })??;

    if result["user"]["role"] == "external_guest" {
        if let Some(id) = result["user"]["id"].as_str() {
            crate::managed_hosts::retire::flush(&state, id).await?;
        }
    }
    Ok(Json(result))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn guest_mapping_is_not_overridden_by_the_default_member_role() {
        let mapping = HashMap::from([
            ("team".into(), "group_admin".into()),
            ("guests".into(), "external_guest".into()),
            ("invalid".into(), "org_owner".into()),
        ]);
        assert_eq!(
            mapped_role(&["guests".into(), "invalid".into()], &mapping),
            Role::ExternalGuest
        );
        assert_eq!(
            mapped_role(&["team".into(), "guests".into()], &mapping),
            Role::GroupAdmin
        );
        assert_eq!(mapped_role(&["invalid".into()], &mapping), Role::Member);
    }
}
