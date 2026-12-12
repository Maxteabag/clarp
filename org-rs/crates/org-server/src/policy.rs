use crate::members::{account, protect_owner, Session};
use org_core::Role;
mod skills;
use crate::routing::resolve_effective_routing_conn;
use axum::extract::{Path, State};
use axum::http::header::{ETAG, IF_NONE_MATCH};
use axum::http::{HeaderMap, HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post, put};
use axum::{Json, Router};
use org_core::{
    bump_policy_revision_conn, canonical_json_bytes, classification_rank,
    current_policy_revision_conn, get_meta_conn, governance_policy_rank, is_policy_locked,
    max_classification, now_ms, record_audit, set_meta_conn, sha256_hex, ApiError, AppState,
    GroupPolicy, GroupPolicyRule, McpServerPublic, OrgPolicy, Principal, RoutingPolicy,
    SkillSummary,
};
use rusqlite::{params, Connection, OptionalExtension};
use serde::Deserialize;
use serde_json::{json, Value};
use std::collections::{BTreeMap, BTreeSet};

pub fn router() -> Router<AppState> {
    Router::new()
        .route("/v1/me", get(get_me))
        .merge(crate::members::router())
        .route("/v1/groups", post(create_group).get(groups))
        .route("/v1/groups/{slug}/members", post(add_group_member))
        .route("/v1/policies/org", put(put_org_policy))
        .route("/v1/groups/{slug}/policy", put(put_group_policy))
        .merge(skills::router())
        .route("/v1/effective-catalog", get(get_effective_catalog))
        .route("/v1/bundle", get(get_bundle))
}

async fn get_me(
    State(state): State<AppState>,
    principal: Principal,
) -> Result<Json<Value>, ApiError> {
    let admin_group_ids: Vec<String> = state.db.with_conn(|conn| {
        let mut stmt = conn.prepare(
            "SELECT group_id FROM group_members WHERE user_id = ?1 AND is_group_admin = 1 ORDER BY group_id ASC",
        )?;
        let mut rows = stmt.query(params![principal.user_id])?;
        let mut ids = Vec::new();
        while let Some(row) = rows.next()? {
            ids.push(row.get(0)?);
        }
        Ok(ids)
    })?;

    Ok(Json(json!({
        "id": principal.user_id,
        "user_id": principal.user_id,
        "email": principal.email,
        "display_name": principal.display_name,
        "role": principal.role,
        "groups": principal.groups,
        "admin_groups": principal.admin_groups,
        "group_admin_group_ids": admin_group_ids,
    })))
}

#[derive(Debug, Deserialize)]
struct CreateGroupRequest {
    slug: String,
    name: String,
    #[serde(default = "default_internal_classification")]
    data_classification: String,
}

fn default_internal_classification() -> String {
    "internal".to_string()
}

async fn create_group(
    State(state): State<AppState>,
    session: Session,
    headers: axum::http::HeaderMap,
    Json(req): Json<CreateGroupRequest>,
) -> Result<(StatusCode, Json<Value>), ApiError> {
    let slug = req.slug.trim();
    if slug.is_empty() {
        return Err(ApiError::bad_request(
            "invalid_slug",
            "group slug cannot be empty",
        ));
    }
    if classification_rank(&req.data_classification).is_none() {
        return Err(ApiError::bad_request(
            "invalid_classification",
            "data_classification must be public, internal, or confidential_local",
        ));
    }

    let now = now_ms();
    let group_id = format!("grp_{}", uuid::Uuid::new_v4().simple());

    state.db.write(|conn| {
        let principal = session.admin(conn)?;
        org_core::control::check(conn, &headers)?;

        let dup: i64 = conn.query_row(
            "SELECT COUNT(1) FROM groups WHERE slug = ?1",
            params![slug],
            |r| r.get(0),
        )?;
        if dup > 0 {
            return Err(ApiError::conflict(
                "group_exists",
                "group slug already exists",
            ));
        }

        conn.execute(
            "INSERT INTO groups (id, slug, name, data_classification, policy_json, created_at)
             VALUES (?1, ?2, ?3, ?4, '{}', ?5)",
            params![
                group_id,
                slug,
                req.name.trim(),
                req.data_classification,
                now
            ],
        )?;
        record_audit(
            conn,
            Some(&principal.user_id),
            "group.create",
            &group_id,
            "success",
            &json!({"slug": slug, "data_classification": req.data_classification}),
        )?;
        Ok(())
    })?;

    Ok((
        StatusCode::CREATED,
        Json(json!({
            "id": group_id,
            "slug": slug,
            "name": req.name.trim(),
            "data_classification": req.data_classification,
        })),
    ))
}

#[derive(Debug, Deserialize)]
struct AddGroupMemberRequest {
    user_id: String,
    #[serde(default)]
    is_group_admin: bool,
}

async fn add_group_member(
    State(state): State<AppState>,
    session: Session,
    Path(slug): Path<String>,
    Json(req): Json<AddGroupMemberRequest>,
) -> Result<Json<Value>, ApiError> {
    state.db.write(|conn| {
        let principal = session.human(conn)?;
        if !principal.is_admin_of_group(&slug) {
            return Err(ApiError::forbidden(
                "forbidden",
                "only org_owner, org_admin, or group_admin of this group can add members",
            ));
        }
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

        let (user_role, active) = account(conn, &req.user_id)?;
        protect_owner(&principal, &user_role)?;
        if !active || (user_role == Role::OrgAdmin && !principal.is_org_admin()) {
            return Err(ApiError::forbidden(
                "forbidden",
                "cannot manage this account",
            ));
        }
        if user_role == Role::ExternalGuest {
            return Err(ApiError::bad_request(
                "invalid_member_role",
                "external_guest users cannot be added to internal groups",
            ));
        }

        conn.execute(
            "INSERT INTO group_members (group_id, user_id, is_group_admin)
             VALUES (?1, ?2, ?3)
             ON CONFLICT(group_id, user_id) DO UPDATE SET is_group_admin = excluded.is_group_admin",
            params![group_id, req.user_id, i64::from(req.is_group_admin)],
        )?;

        if req.is_group_admin && user_role == Role::Member {
            conn.execute(
                "UPDATE users SET role = 'group_admin' WHERE id = ?1",
                params![req.user_id],
            )?;
        }

        bump_policy_revision_conn(conn)?;
        record_audit(
            conn,
            Some(&principal.user_id),
            "group.member_add",
            &group_id,
            "success",
            &json!({"slug": slug, "user_id": req.user_id, "is_group_admin": req.is_group_admin}),
        )?;
        Ok(())
    })?;

    Ok(Json(json!({
        "ok": true,
        "group_slug": slug,
        "user_id": req.user_id,
        "is_group_admin": req.is_group_admin,
    })))
}

async fn put_org_policy(
    State(state): State<AppState>,
    principal: Principal,
    Json(policy): Json<OrgPolicy>,
) -> Result<Json<Value>, ApiError> {
    if !principal.is_org_admin() {
        return Err(ApiError::forbidden(
            "forbidden",
            "only org_owner or org_admin can update org policy",
        ));
    }
    if classification_rank(&policy.data_classification).is_none() {
        return Err(ApiError::bad_request(
            "invalid_classification",
            "invalid data_classification",
        ));
    }

    let policy_json = serde_json::to_string(&policy)?;
    let rev = state.db.with_conn(|conn| {
        set_meta_conn(conn, "org_policy", &policy_json)?;
        let rev = bump_policy_revision_conn(conn)?;
        record_audit(
            conn,
            Some(&principal.user_id),
            "policy.org_update",
            "org",
            "success",
            &json!({
                "policy_revision": rev,
                "data_classification": policy.data_classification,
                "require_local_stt": policy.require_local_stt,
                "rules_count": policy.rules.len(),
            }),
        )?;
        Ok(rev)
    })?;

    Ok(Json(json!({
        "ok": true,
        "policy_revision": rev,
        "policy": policy,
    })))
}

async fn put_group_policy(
    State(state): State<AppState>,
    principal: Principal,
    Path(slug): Path<String>,
    Json(policy): Json<GroupPolicy>,
) -> Result<Json<Value>, ApiError> {
    if !principal.is_admin_of_group(&slug) {
        return Err(ApiError::forbidden(
            "forbidden",
            "only org_owner, org_admin, or group_admin of this group can update group policy",
        ));
    }

    let rev = state.db.with_conn(|conn| {
        let group_row: Option<(String, String)> = conn
            .query_row(
                "SELECT id, data_classification FROM groups WHERE slug = ?1",
                params![slug],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()?;
        let Some((group_id, current_group_class)) = group_row else {
            return Err(ApiError::not_found("group_not_found", "group not found"));
        };

        let org_policy: OrgPolicy = get_meta_conn(conn, "org_policy")?
            .and_then(|s| serde_json::from_str(&s).ok())
            .unwrap_or_default();

        let mut next_group_class = current_group_class;
        if let Some(ref requested_class) = policy.data_classification {
            let Some(req_rank) = classification_rank(requested_class) else {
                return Err(ApiError::bad_request(
                    "invalid_classification",
                    "invalid data_classification",
                ));
            };
            let org_rank = classification_rank(&org_policy.data_classification).unwrap_or(1);
            if req_rank < org_rank {
                return Err(ApiError::bad_request(
                    "cannot_weaken_classification",
                    "group policy cannot weaken org data_classification",
                ));
            }
            next_group_class = requested_class.clone();
        }

        let policy_json = serde_json::to_string(&policy)?;
        conn.execute(
            "UPDATE groups SET policy_json = ?1, data_classification = ?2 WHERE id = ?3",
            params![policy_json, next_group_class, group_id],
        )?;
        let rev = bump_policy_revision_conn(conn)?;
        record_audit(
            conn,
            Some(&principal.user_id),
            "policy.group_update",
            &group_id,
            "success",
            &json!({"slug": slug, "policy_revision": rev, "rules_count": policy.rules.len()}),
        )?;
        Ok(rev)
    })?;

    Ok(Json(json!({
        "ok": true,
        "policy_revision": rev,
        "group_slug": slug,
    })))
}

fn scope_applies_to_principal(principal: &Principal, scope: &str) -> bool {
    if principal.is_external_guest() {
        return false;
    }
    if scope == "org" {
        return true;
    }
    scope
        .strip_prefix("group:")
        .is_some_and(|slug| !slug.is_empty() && principal.is_member_of(slug))
}

fn pick_strictest_skill(candidates: Vec<SkillSummary>) -> Option<SkillSummary> {
    candidates
        .into_iter()
        .max_by_key(|s| governance_policy_rank(&s.policy))
}

fn resolve_effective_skills_conn(
    conn: &Connection,
    principal: &Principal,
) -> Result<Vec<SkillSummary>, ApiError> {
    let mut stmt = conn.prepare(
        "SELECT id, name, version, scope, description, policy, enabled, tags_json, content, sha256
         FROM skills
         WHERE enabled != 0
         ORDER BY scope ASC, name ASC, version DESC, created_at DESC, id ASC",
    )?;
    let mut rows = stmt.query([])?;
    let mut grouped: BTreeMap<String, (Vec<SkillSummary>, Vec<SkillSummary>)> = BTreeMap::new();

    while let Some(row) = rows.next()? {
        let scope: String = row.get(3)?;
        if !scope_applies_to_principal(principal, &scope) {
            continue;
        }
        let policy: String = row.get(5)?;
        let tags_json: String = row.get(7)?;
        let skill = SkillSummary {
            id: row.get(0)?,
            name: row.get(1)?,
            version: row.get(2)?,
            scope: scope.clone(),
            description: row.get(4)?,
            policy: policy.clone(),
            enabled: true,
            locked: is_policy_locked(&policy),
            tags: serde_json::from_str(&tags_json).unwrap_or_default(),
            content: row.get(8)?,
            sha256: row.get(9)?,
        };
        let key = skill.name.to_ascii_lowercase();
        let entry = grouped.entry(key).or_default();
        if scope == "org" {
            entry.0.push(skill);
        } else {
            entry.1.push(skill);
        }
    }

    let mut resolved = Vec::with_capacity(grouped.len());
    for (_key, (org_list, group_list)) in grouped {
        let best_org = pick_strictest_skill(org_list);
        let best_group = pick_strictest_skill(group_list);
        let chosen = match (best_org, best_group) {
            (Some(mut org_s), Some(mut grp_s)) => {
                if org_s.policy == "denied" || org_s.policy == "required" {
                    org_s.locked = true;
                    org_s
                } else if grp_s.policy == "denied" || grp_s.policy == "required" {
                    grp_s.locked = true;
                    grp_s
                } else {
                    org_s.locked = false;
                    org_s
                }
            }
            (Some(mut org_s), None) => {
                org_s.locked = is_policy_locked(&org_s.policy);
                org_s
            }
            (None, Some(mut grp_s)) => {
                grp_s.locked = is_policy_locked(&grp_s.policy);
                grp_s
            }
            (None, None) => continue,
        };
        resolved.push(chosen);
    }

    Ok(resolved)
}

fn pick_strictest_mcp(candidates: Vec<McpServerPublic>) -> Option<McpServerPublic> {
    candidates
        .into_iter()
        .max_by_key(|s| governance_policy_rank(&s.policy))
}

fn resolve_effective_mcp_servers_conn(
    conn: &Connection,
    principal: &Principal,
) -> Result<Vec<McpServerPublic>, ApiError> {
    // Strictly excluding upstream_headers_json!
    let mut stmt = conn.prepare(
        "SELECT id, name, description, transport, url, command, args_json, scope, policy,
                auth_mode, enabled, allowed_tools_json, requires_approval_tools_json
         FROM mcp_servers
         WHERE enabled != 0
         ORDER BY scope ASC, name ASC, created_at ASC, id ASC",
    )?;
    let mut rows = stmt.query([])?;
    let mut grouped: BTreeMap<String, (Vec<McpServerPublic>, Vec<McpServerPublic>)> =
        BTreeMap::new();

    while let Some(row) = rows.next()? {
        let scope: String = row.get(7)?;
        if !scope_applies_to_principal(principal, &scope) {
            continue;
        }
        let args_json: String = row.get(6)?;
        let policy: String = row.get(8)?;
        let allowed_tools_json: String = row.get(11)?;
        let req_app_json: String = row.get(12)?;
        let server = McpServerPublic {
            id: row.get(0)?,
            name: row.get(1)?,
            description: row.get(2)?,
            transport: row.get(3)?,
            url: row.get(4)?,
            command: row.get(5)?,
            args: serde_json::from_str(&args_json).unwrap_or_default(),
            scope: scope.clone(),
            policy: policy.clone(),
            locked: is_policy_locked(&policy),
            auth_mode: row.get(9)?,
            enabled: true,
            allowed_tools: serde_json::from_str(&allowed_tools_json).unwrap_or_default(),
            requires_approval_tools: serde_json::from_str(&req_app_json).unwrap_or_default(),
        };
        let key = server.name.to_ascii_lowercase();
        let entry = grouped.entry(key).or_default();
        if scope == "org" {
            entry.0.push(server);
        } else {
            entry.1.push(server);
        }
    }

    let mut resolved = Vec::with_capacity(grouped.len());
    for (_key, (org_list, group_list)) in grouped {
        let best_org = pick_strictest_mcp(org_list);
        let best_group = pick_strictest_mcp(group_list);
        let chosen = match (best_org, best_group) {
            (Some(mut org_m), Some(mut grp_m)) => {
                if org_m.policy == "denied" || org_m.policy == "required" {
                    org_m.locked = true;
                    org_m
                } else if grp_m.policy == "denied" || grp_m.policy == "required" {
                    grp_m.locked = true;
                    grp_m
                } else {
                    org_m.locked = false;
                    org_m
                }
            }
            (Some(mut org_m), None) => {
                org_m.locked = is_policy_locked(&org_m.policy);
                org_m
            }
            (None, Some(mut grp_m)) => {
                grp_m.locked = is_policy_locked(&grp_m.policy);
                grp_m
            }
            (None, None) => continue,
        };
        resolved.push(chosen);
    }

    Ok(resolved)
}

async fn get_effective_catalog(
    State(state): State<AppState>,
    principal: Principal,
) -> Result<Json<Value>, ApiError> {
    if principal.is_external_guest() {
        return Err(ApiError::forbidden(
            "forbidden",
            "external guests cannot fetch the effective organization catalog",
        ));
    }

    let (revision, routing, skills, mcp_servers) = state.db.with_conn(|conn| {
        let revision = current_policy_revision_conn(conn)?;
        let routing = resolve_effective_routing_conn(conn, &principal)?;
        let skills = resolve_effective_skills_conn(conn, &principal)?;
        let mcp_servers = resolve_effective_mcp_servers_conn(conn, &principal)?;
        Ok((revision, routing, skills, mcp_servers))
    })?;

    Ok(Json(json!({
        "org_id": state.org_id,
        "org_name": state.org_name,
        "user_id": principal.user_id,
        "groups": principal.groups,
        "revision": revision,
        "managed_mode": routing.managed_mode,
        "routing": routing,
        "skills": skills,
        "mcp_servers": mcp_servers,
    })))
}

fn normalize_etag(s: &str) -> &str {
    let s = s.trim();
    let s = s.strip_prefix("W/").unwrap_or(s);
    s.trim_matches('"')
}

fn etag_matches(if_none_match: &str, etag: &str) -> bool {
    let target = normalize_etag(etag);
    if_none_match
        .split(',')
        .any(|part| part.trim() == "*" || normalize_etag(part) == target)
}

struct BundleData {
    revision: u64,
    effective_classification: String,
    require_local_stt: bool,
    org_rules: Vec<org_core::PolicyRule>,
    group_rules: Vec<GroupPolicyRule>,
    denied_tools: Vec<String>,
    denied_domains: Vec<String>,
    routing: RoutingPolicy,
    skills: Vec<SkillSummary>,
    mcp_servers: Vec<McpServerPublic>,
}

async fn get_bundle(
    State(state): State<AppState>,
    principal: Principal,
    headers: HeaderMap,
) -> Result<Response, ApiError> {
    if principal.is_external_guest() {
        return Err(ApiError::forbidden(
            "forbidden",
            "external guests cannot fetch organization policy bundles",
        ));
    }

    let BundleData {
        revision,
        effective_classification,
        require_local_stt,
        org_rules,
        group_rules,
        denied_tools,
        denied_domains,
        routing,
        skills,
        mcp_servers,
    } = state.db.with_conn(|conn| {
        let revision = current_policy_revision_conn(conn)?;
        let org_policy: OrgPolicy = get_meta_conn(conn, "org_policy")?
            .and_then(|s| serde_json::from_str(&s).ok())
            .unwrap_or_default();

        let mut effective_class = org_policy.data_classification.clone();
        let mut require_local_stt = org_policy.require_local_stt;
        let mut group_rules: Vec<GroupPolicyRule> = Vec::new();
        let mut denied_tools: BTreeSet<String> = org_policy.denied_tools.into_iter().collect();
        let mut denied_domains: BTreeSet<String> = org_policy.denied_domains.into_iter().collect();

        for slug in &principal.groups {
            let row: Option<(String, String)> = conn
                .query_row(
                    "SELECT data_classification, policy_json FROM groups WHERE slug = ?1",
                    params![slug],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                )
                .optional()?;
            if let Some((g_class, policy_json)) = row {
                effective_class = max_classification(&effective_class, &g_class);
                let g_policy: GroupPolicy = serde_json::from_str(&policy_json).unwrap_or_default();
                if let Some(ref pc) = g_policy.data_classification {
                    effective_class = max_classification(&effective_class, pc);
                }
                if g_policy.require_local_stt == Some(true) {
                    require_local_stt = true;
                }
                for rule in g_policy.rules {
                    group_rules.push(GroupPolicyRule {
                        group_slug: slug.clone(),
                        id: rule.id,
                        text: rule.text,
                        enforcement: rule.enforcement,
                    });
                }
                denied_tools.extend(g_policy.denied_tools);
                denied_domains.extend(g_policy.denied_domains);
            }
        }

        if effective_class == "confidential_local" {
            require_local_stt = true;
        }

        let routing = resolve_effective_routing_conn(conn, &principal)?;
        let skills = resolve_effective_skills_conn(conn, &principal)?;
        let mcp_servers = resolve_effective_mcp_servers_conn(conn, &principal)?;

        Ok(BundleData {
            revision,
            effective_classification: effective_class,
            require_local_stt,
            org_rules: org_policy.rules,
            group_rules,
            denied_tools: denied_tools.into_iter().collect(),
            denied_domains: denied_domains.into_iter().collect(),
            routing,
            skills,
            mcp_servers,
        })
    })?;

    // Compute deterministic ETag over the stable bundle content (excluding issued_at).
    let stable_for_etag = json!({
        "org_id": state.org_id,
        "revision": revision,
        "user_id": principal.user_id,
        "groups": principal.groups,
        "effective_classification": effective_classification,
        "require_local_stt": require_local_stt,
        "managed_mode": routing.managed_mode,
        "routing": routing,
        "org_rules": org_rules,
        "group_rules": group_rules,
        "denied_tools": denied_tools,
        "denied_domains": denied_domains,
        "skills": skills,
        "mcp_servers": mcp_servers,
    });
    let etag_hash = sha256_hex(&canonical_json_bytes(&stable_for_etag));
    let etag_value = format!("\"{}\"", &etag_hash[..24]);

    if let Some(inm) = headers.get(IF_NONE_MATCH).and_then(|v| v.to_str().ok()) {
        if etag_matches(inm, &etag_value) {
            let mut resp = StatusCode::NOT_MODIFIED.into_response();
            if let Ok(hv) = HeaderValue::from_str(&etag_value) {
                resp.headers_mut().insert(ETAG, hv);
            }
            return Ok(resp);
        }
    }

    let mut payload = stable_for_etag;
    if let Some(obj) = payload.as_object_mut() {
        obj.insert("issued_at".to_string(), json!(now_ms()));
    }
    let canonical = canonical_json_bytes(&payload);
    let signature = state.signing_key.sign_b64(&canonical);
    if let Some(obj) = payload.as_object_mut() {
        obj.insert("signature".to_string(), json!(signature));
    }

    let mut resp = (StatusCode::OK, Json(payload)).into_response();
    if let Ok(hv) = HeaderValue::from_str(&etag_value) {
        resp.headers_mut().insert(ETAG, hv);
    }
    Ok(resp)
}

async fn groups(State(state): State<AppState>, session: Session) -> Result<Response, ApiError> {
    state.db.with_conn(|conn| {
        let tx = conn.unchecked_transaction()?;
        session.admin(&tx)?;
        let (revision, tag) = org_core::control::revision(&tx)?;
        let mut stmt =
            tx.prepare("SELECT slug,name,data_classification FROM groups ORDER BY slug")?;
        let groups = stmt
            .query_map([], |r| {
                Ok(
                    json!({"slug":r.get::<_,String>(0)?,"name":r.get::<_,String>(1)?,
            "data_classification":r.get::<_,String>(2)?}),
                )
            })?
            .collect::<Result<Vec<_>, _>>()?;
        Ok((
            [
                (ETAG, tag),
                (axum::http::header::CACHE_CONTROL, "no-store".into()),
            ],
            Json(json!({"groups":groups,"revision":revision,"org_id":state.org_id})),
        )
            .into_response())
    })
}
