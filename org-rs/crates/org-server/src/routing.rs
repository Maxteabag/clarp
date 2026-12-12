mod raw_models;

pub(crate) fn developer(conn: &Connection, who: &Principal) -> Result<bool, ApiError> {
    Ok(raw_models::allowed(conn, who)?
        && resolve_effective_routing_conn(conn, who)?.allow_raw_models)
}

use axum::extract::{Path, State};
use axum::routing::get;
use axum::{Json, Router};
use org_core::{
    bump_policy_revision_conn, current_policy_revision_conn, get_meta_conn, merge_routing_policies,
    now_ms, record_audit, ApiError, AppState, GroupRoutingPolicy, ModelProfile, ModelProfilePublic,
    Principal, RoutingPolicy,
};
use rusqlite::{params, Connection, OptionalExtension};
use serde_json::{json, Value};
use std::collections::BTreeSet;

pub fn router() -> Router<AppState> {
    Router::new()
        .merge(raw_models::router())
        .route("/.well-known/pod-org.json", get(org_discovery))
        .route("/v1/routing/org", get(get_org_routing).put(put_org_routing))
        .route(
            "/v1/groups/{slug}/routing",
            get(get_group_routing).put(put_group_routing),
        )
}

pub(crate) fn load_org_routing_conn(conn: &Connection) -> Result<RoutingPolicy, ApiError> {
    let raw: Option<String> = conn
        .query_row(
            "SELECT policy_json FROM routing_policies WHERE scope = 'org'",
            [],
            |r| r.get(0),
        )
        .optional()?;
    match raw {
        Some(s) => serde_json::from_str(&s)
            .map_err(|_| ApiError::internal("invalid stored routing policy")),
        None => Ok(RoutingPolicy::default()),
    }
}

pub(crate) fn load_group_routing_conn(
    conn: &Connection,
    slug: &str,
) -> Result<GroupRoutingPolicy, ApiError> {
    let scope = format!("group:{slug}");
    let raw: Option<String> = conn
        .query_row(
            "SELECT policy_json FROM routing_policies WHERE scope = ?1",
            params![scope],
            |r| r.get(0),
        )
        .optional()?;
    match raw {
        Some(s) => serde_json::from_str(&s)
            .map_err(|_| ApiError::internal("invalid stored routing policy")),
        None => Ok(GroupRoutingPolicy::default()),
    }
}

pub(crate) fn resolve_effective_routing_conn(
    conn: &Connection,
    principal: &Principal,
) -> Result<RoutingPolicy, ApiError> {
    let mut org = load_org_routing_conn(conn)?;
    let groups = &principal.groups;
    // Only the owner's separate per-membership grant may opt in. Merging
    // restrictions last still allows any of the member's groups to veto it.
    if org.managed_mode && !org.allow_raw_models && raw_models::allowed(conn, principal)? {
        org.allow_raw_models = true;
    }
    let mut group_policies = Vec::with_capacity(groups.len());
    for slug in groups {
        let scope = format!("group:{slug}");
        let raw: Option<String> = conn
            .query_row(
                "SELECT policy_json FROM routing_policies WHERE scope = ?1",
                params![scope],
                |r| r.get(0),
            )
            .optional()?;
        if let Some(s) = raw {
            let gp = serde_json::from_str::<GroupRoutingPolicy>(&s)
                .map_err(|_| ApiError::internal("invalid stored group routing policy"))?;
            group_policies.push(gp);
        }
    }
    Ok(merge_routing_policies(&org, &group_policies))
}

fn validate_gateway_url_syntax(raw: &str) -> Result<(), ApiError> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Ok(());
    }
    let parsed = reqwest::Url::parse(trimmed)
        .map_err(|_| ApiError::bad_request("invalid_gateway_url", "malformed gateway_url"))?;
    if !matches!(parsed.scheme(), "https" | "http") {
        return Err(ApiError::bad_request(
            "invalid_gateway_url",
            "gateway_url must use https or http",
        ));
    }
    if parsed.host_str().is_none_or(str::is_empty) {
        return Err(ApiError::bad_request(
            "invalid_gateway_url",
            "gateway_url must include a host",
        ));
    }
    if !parsed.username().is_empty() || parsed.password().is_some() {
        return Err(ApiError::bad_request(
            "invalid_gateway_url",
            "gateway_url must not contain credentials in userinfo",
        ));
    }
    Ok(())
}

fn validate_profiles(
    profiles: &[ModelProfile],
    fallback: &mut Option<String>,
) -> Result<(), ApiError> {
    // A private fallback may deliberately be absent from the selectable list.
    // It still has to be a valid X-Pod-Profile header value.
    let valid_id =
        |id: &str| !id.is_empty() && id == id.trim() && !id.chars().any(char::is_control);
    *fallback = fallback
        .take()
        .map(|id| id.trim().to_owned())
        .filter(|id| !id.is_empty());
    if fallback.as_deref().is_some_and(|id| !valid_id(id)) {
        return Err(ApiError::bad_request(
            "invalid_profile",
            "invalid fallback profile id",
        ));
    }
    let mut seen = BTreeSet::new();
    for p in profiles {
        let id = p.id.trim();
        if !valid_id(&p.id) || p.label.trim().is_empty() || p.label.chars().any(char::is_control) {
            return Err(ApiError::bad_request(
                "invalid_profile",
                "invalid model profile id or label",
            ));
        }
        if !seen.insert(id.to_string()) {
            return Err(ApiError::bad_request(
                "duplicate_profile_id",
                format!("duplicate model profile id '{id}'"),
            ));
        }
    }
    Ok(())
}

async fn org_discovery(State(state): State<AppState>) -> Result<Json<Value>, ApiError> {
    let (routing, oidc_enabled) = state.db.with_conn(|conn| {
        let routing = load_org_routing_conn(conn)?;
        let oidc_enabled = get_meta_conn(conn, "oidc_config")?
            .and_then(|raw| serde_json::from_str::<Value>(&raw).ok())
            .and_then(|v| v.get("enabled").and_then(Value::as_bool))
            .unwrap_or(false);
        Ok((routing, oidc_enabled))
    })?;

    let public_profiles: Vec<ModelProfilePublic> = routing
        .profiles
        .iter()
        .map(ModelProfilePublic::from)
        .collect();

    Ok(Json(json!({
        "schema": "pod.org-discovery/1",
        "org_id": state.org_id,
        "org_name": state.org_name,
        "org_public_key": state.signing_key.public_key_b64(),
        "managed_mode": routing.managed_mode,
        "oidc_enabled": oidc_enabled,
        "oidc_start_url": "/v1/auth/oidc/start",
        "provision_url": "/v1/me/host",
        "bundle_url": "/v1/bundle",
        "routing_profiles": public_profiles,
    })))
}

async fn get_org_routing(
    State(state): State<AppState>,
    principal: Principal,
) -> Result<Json<Value>, ApiError> {
    if !principal.is_org_admin() {
        return Err(ApiError::forbidden(
            "forbidden",
            "only org_owner or org_admin can read org routing policy",
        ));
    }

    let (routing, rev) = state.db.with_conn(|conn| {
        let routing = load_org_routing_conn(conn)?;
        let rev = current_policy_revision_conn(conn)?;
        Ok((routing, rev))
    })?;

    Ok(Json(json!({
        "managed_mode": routing.managed_mode,
        "gateway_url": routing.gateway_url,
        "allow_raw_models": routing.allow_raw_models,
        "dlp_fallback_profile": routing.dlp_fallback_profile,
        "profiles": routing.profiles,
        "policy_revision": rev,
    })))
}

async fn put_org_routing(
    State(state): State<AppState>,
    principal: Principal,
    headers: axum::http::HeaderMap,
    Json(mut policy): Json<RoutingPolicy>,
) -> Result<Json<Value>, ApiError> {
    if !principal.is_org_admin() {
        return Err(ApiError::forbidden(
            "forbidden",
            "only org_owner or org_admin can update org routing policy",
        ));
    }

    policy.gateway_url = policy.gateway_url.trim().to_string();
    validate_gateway_url_syntax(&policy.gateway_url)?;
    if policy.profiles.iter().filter(|p| p.default).count() > 1 {
        return Err(ApiError::bad_request(
            "invalid_profile",
            "select only one default profile",
        ));
    }
    validate_profiles(&policy.profiles, &mut policy.dlp_fallback_profile)?;

    let policy_json = serde_json::to_string(&policy)?;
    let now = now_ms();

    let rev = state.db.write(|conn| {
        org_core::control::recheck(conn, &headers, &principal)?;
        conn.execute(
            "INSERT INTO routing_policies (scope, policy_json, updated_by, updated_at_ms)
             VALUES ('org', ?1, ?2, ?3)
             ON CONFLICT(scope) DO UPDATE SET
                policy_json = excluded.policy_json,
                updated_by = excluded.updated_by,
                updated_at_ms = excluded.updated_at_ms",
            params![policy_json, principal.user_id, now],
        )?;
        let rev = bump_policy_revision_conn(conn)?;
        record_audit(
            conn,
            Some(&principal.user_id),
            "routing.org_update",
            "org",
            "success",
            &json!({
                "policy_revision": rev,
                "managed_mode": policy.managed_mode,
                "allow_raw_models": policy.allow_raw_models,
                "profiles_count": policy.profiles.len(),
            }),
        )?;
        Ok(rev)
    })?;

    Ok(Json(json!({
        "ok": true,
        "policy_revision": rev,
        "managed_mode": policy.managed_mode,
        "gateway_url": policy.gateway_url,
        "allow_raw_models": policy.allow_raw_models,
        "dlp_fallback_profile": policy.dlp_fallback_profile,
        "profiles": policy.profiles,
        "routing": policy,
    })))
}

async fn get_group_routing(
    State(state): State<AppState>,
    principal: Principal,
    Path(slug): Path<String>,
) -> Result<Json<Value>, ApiError> {
    if !principal.is_admin_of_group(&slug) {
        return Err(ApiError::forbidden(
            "forbidden",
            "only org_owner, org_admin, or group_admin of this group can read group routing policy",
        ));
    }

    let (group_policy, effective, rev) = state.db.with_conn(|conn| {
        let exists: i64 = conn.query_row(
            "SELECT COUNT(1) FROM groups WHERE slug = ?1",
            params![slug],
            |r| r.get(0),
        )?;
        if exists == 0 {
            return Err(ApiError::not_found("group_not_found", "group not found"));
        }
        let org = load_org_routing_conn(conn)?;
        let gp = load_group_routing_conn(conn, &slug)?;
        let effective = merge_routing_policies(&org, std::slice::from_ref(&gp));
        let rev = current_policy_revision_conn(conn)?;
        Ok((gp, effective, rev))
    })?;

    Ok(Json(json!({
        "group_slug": slug,
        "managed_mode": group_policy.managed_mode,
        "gateway_url": group_policy.gateway_url,
        "allow_raw_models": group_policy.allow_raw_models,
        "dlp_fallback_profile": group_policy.dlp_fallback_profile,
        "profiles": group_policy.profiles,
        "effective": effective,
        "policy_revision": rev,
    })))
}

async fn put_group_routing(
    State(state): State<AppState>,
    principal: Principal,
    headers: axum::http::HeaderMap,
    Path(slug): Path<String>,
    Json(mut policy): Json<GroupRoutingPolicy>,
) -> Result<Json<Value>, ApiError> {
    if !principal.is_admin_of_group(&slug) {
        return Err(ApiError::forbidden(
            "forbidden",
            "only org_owner, org_admin, or group_admin of this group can update group routing policy",
        ));
    }

    if let Some(ref mut gw) = policy.gateway_url {
        *gw = gw.trim().to_string();
        validate_gateway_url_syntax(gw)?;
    }
    validate_profiles(&policy.profiles, &mut policy.dlp_fallback_profile)?;

    let now = now_ms();
    let scope = format!("group:{slug}");

    let (effective, rev) = state.db.write(|conn| {
        org_core::control::recheck(conn, &headers, &principal)?;
        let group_id: Option<String> = conn
            .query_row(
                "SELECT id FROM groups WHERE slug = ?1",
                params![slug],
                |r| r.get(0),
            )
            .optional()?;
        let Some(group_id) = group_id else {
            return Err(ApiError::not_found("group_not_found", "group not found"));
        };

        let org_routing = load_org_routing_conn(conn)?;
        if org_routing.managed_mode && policy.managed_mode == Some(false) {
            return Err(ApiError::bad_request(
                "cannot_weaken_routing",
                "group routing policy cannot disable org-enforced managed_mode",
            ));
        }
        if !org_routing.allow_raw_models && policy.allow_raw_models == Some(true) {
            return Err(ApiError::bad_request(
                "cannot_weaken_routing",
                "group routing policy cannot re-enable allow_raw_models when locked off by org",
            ));
        }

        let policy_json = serde_json::to_string(&policy)?;
        conn.execute(
            "INSERT INTO routing_policies (scope, policy_json, updated_by, updated_at_ms)
             VALUES (?1, ?2, ?3, ?4)
             ON CONFLICT(scope) DO UPDATE SET
                policy_json = excluded.policy_json,
                updated_by = excluded.updated_by,
                updated_at_ms = excluded.updated_at_ms",
            params![scope, policy_json, principal.user_id, now],
        )?;
        let effective = merge_routing_policies(&org_routing, std::slice::from_ref(&policy));
        let rev = bump_policy_revision_conn(conn)?;
        record_audit(
            conn,
            Some(&principal.user_id),
            "routing.group_update",
            &group_id,
            "success",
            &json!({
                "group_slug": slug,
                "policy_revision": rev,
                "managed_mode": policy.managed_mode,
                "allow_raw_models": policy.allow_raw_models,
                "profiles_count": policy.profiles.len(),
            }),
        )?;
        Ok((effective, rev))
    })?;

    Ok(Json(json!({
        "ok": true,
        "group_slug": slug,
        "policy_revision": rev,
        "routing": policy,
        "effective": effective,
    })))
}
