use axum::extract::{Path, State};
use axum::http::header::{ETAG, IF_NONE_MATCH};
use axum::http::{HeaderMap, HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post, put};
use axum::{Json, Router};
use org_core::{
    bump_policy_revision_conn, canonical_json_bytes, classification_rank,
    current_policy_revision_conn, get_meta_conn, max_classification, now_ms, record_audit,
    set_meta_conn, sha256_hex, ApiError, AppState, GroupPolicy, GroupPolicyRule, McpServerPublic,
    OrgPolicy, Principal, SkillSummary,
};
use rusqlite::{params, OptionalExtension};
use serde::Deserialize;
use serde_json::{json, Value};
use std::collections::BTreeSet;

pub fn router() -> Router<AppState> {
    Router::new()
        .route("/v1/me", get(get_me))
        .route("/v1/users", get(list_users))
        .route("/v1/groups", post(create_group))
        .route("/v1/groups/{slug}/members", post(add_group_member))
        .route("/v1/policies/org", put(put_org_policy))
        .route("/v1/groups/{slug}/policy", put(put_group_policy))
        .route("/v1/skills", get(list_skills).post(create_skill))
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

async fn list_users(
    State(state): State<AppState>,
    principal: Principal,
) -> Result<Json<Value>, ApiError> {
    if principal.is_external_guest() {
        return Err(ApiError::forbidden(
            "forbidden",
            "external guests cannot list the organization directory",
        ));
    }

    let users = state.db.with_conn(|conn| {
        let mut stmt = conn.prepare(
            "SELECT id, email, display_name, role, active FROM users ORDER BY created_at ASC",
        )?;
        let mut rows = stmt.query([])?;
        let mut out = Vec::new();
        while let Some(row) = rows.next()? {
            let id: String = row.get(0)?;
            let email: String = row.get(1)?;
            let display_name: String = row.get(2)?;
            let role: String = row.get(3)?;
            let active: i64 = row.get(4)?;
            out.push(json!({
                "id": id,
                "email": email,
                "display_name": display_name,
                "role": role,
                "active": active != 0,
            }));
        }
        Ok(out)
    })?;

    Ok(Json(json!({"users": users})))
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
    principal: Principal,
    Json(req): Json<CreateGroupRequest>,
) -> Result<(StatusCode, Json<Value>), ApiError> {
    if !principal.is_org_admin() {
        return Err(ApiError::forbidden(
            "forbidden",
            "only org_owner or org_admin can create groups",
        ));
    }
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

    state.db.with_conn(|conn| {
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
    principal: Principal,
    Path(slug): Path<String>,
    Json(req): Json<AddGroupMemberRequest>,
) -> Result<Json<Value>, ApiError> {
    if !principal.is_admin_of_group(&slug) {
        return Err(ApiError::forbidden(
            "forbidden",
            "only org_owner, org_admin, or group_admin of this group can add members",
        ));
    }

    state.db.with_conn(|conn| {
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

        let user_role: Option<String> = conn
            .query_row(
                "SELECT role FROM users WHERE id = ?1",
                params![req.user_id],
                |r| r.get(0),
            )
            .optional()?;
        let Some(user_role) = user_role else {
            return Err(ApiError::not_found("user_not_found", "user not found"));
        };
        if user_role == "external_guest" {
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

        if req.is_group_admin && user_role == "member" {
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

#[derive(Debug, Deserialize)]
struct CreateSkillRequest {
    name: String,
    version: String,
    scope: String,
    content: String,
    sha256: String,
}

async fn create_skill(
    State(state): State<AppState>,
    principal: Principal,
    Json(req): Json<CreateSkillRequest>,
) -> Result<(StatusCode, Json<Value>), ApiError> {
    if !principal.can_manage_scope(&req.scope) {
        return Err(ApiError::forbidden(
            "forbidden",
            "insufficient permissions to publish skill for this scope",
        ));
    }

    let computed = sha256_hex(req.content.as_bytes());
    if !computed.eq_ignore_ascii_case(req.sha256.trim()) {
        return Err(ApiError::bad_request(
            "sha256_mismatch",
            "provided sha256 does not match skill content",
        ));
    }

    let now = now_ms();
    let skill_id = format!("skl_{}", uuid::Uuid::new_v4().simple());

    let rev = state.db.with_conn(|conn| {
        if let Some(slug) = req.scope.strip_prefix("group:") {
            let exists: i64 = conn.query_row(
                "SELECT COUNT(1) FROM groups WHERE slug = ?1",
                params![slug],
                |r| r.get(0),
            )?;
            if exists == 0 {
                return Err(ApiError::not_found("group_not_found", "group not found"));
            }
        }

        conn.execute(
            "INSERT INTO skills (id, name, version, scope, content, sha256, created_by, created_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)
             ON CONFLICT(name, version, scope) DO UPDATE SET
               content = excluded.content,
               sha256 = excluded.sha256,
               created_by = excluded.created_by,
               created_at = excluded.created_at",
            params![
                skill_id,
                req.name.trim(),
                req.version.trim(),
                req.scope.trim(),
                req.content,
                computed,
                principal.user_id,
                now
            ],
        )?;
        let rev = bump_policy_revision_conn(conn)?;
        record_audit(
            conn,
            Some(&principal.user_id),
            "skill.publish",
            &format!("{}:{}@{}", req.scope, req.name, req.version),
            "success",
            &json!({"sha256": computed, "policy_revision": rev}),
        )?;
        Ok(rev)
    })?;

    Ok((
        StatusCode::CREATED,
        Json(json!({
            "skill_id": skill_id,
            "name": req.name.trim(),
            "version": req.version.trim(),
            "scope": req.scope.trim(),
            "sha256": computed,
            "policy_revision": rev,
        })),
    ))
}

async fn list_skills(
    State(state): State<AppState>,
    principal: Principal,
) -> Result<Json<Value>, ApiError> {
    if principal.is_external_guest() {
        return Err(ApiError::forbidden(
            "forbidden",
            "external guests cannot list organization skills",
        ));
    }

    let skills = state.db.with_conn(|conn| {
        let mut stmt = conn.prepare(
            "SELECT name, version, scope, content, sha256 FROM skills ORDER BY scope ASC, name ASC, version ASC",
        )?;
        let mut rows = stmt.query([])?;
        let mut out = Vec::new();
        while let Some(row) = rows.next()? {
            let scope: String = row.get(2)?;
            if principal.can_read_scope(&scope) {
                out.push(SkillSummary {
                    name: row.get(0)?,
                    version: row.get(1)?,
                    scope,
                    content: row.get(3)?,
                    sha256: row.get(4)?,
                });
            }
        }
        Ok(out)
    })?;

    Ok(Json(json!({"skills": skills})))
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

        // Visible skills
        let mut skill_stmt = conn.prepare(
            "SELECT name, version, scope, content, sha256
             FROM skills ORDER BY scope ASC, name ASC, version ASC",
        )?;
        let mut skill_rows = skill_stmt.query([])?;
        let mut skills = Vec::new();
        while let Some(row) = skill_rows.next()? {
            let scope: String = row.get(2)?;
            if principal.can_read_scope(&scope) {
                skills.push(SkillSummary {
                    name: row.get(0)?,
                    version: row.get(1)?,
                    scope,
                    content: row.get(3)?,
                    sha256: row.get(4)?,
                });
            }
        }

        // Visible MCP servers (strictly excluding upstream_headers_json!)
        let mut mcp_stmt = conn.prepare(
            "SELECT id, name, transport, url, command, args_json, scope, policy, requires_approval_tools_json
             FROM mcp_servers ORDER BY id ASC",
        )?;
        let mut mcp_rows = mcp_stmt.query([])?;
        let mut mcp_servers = Vec::new();
        while let Some(row) = mcp_rows.next()? {
            let scope: String = row.get(6)?;
            if principal.can_read_scope(&scope) {
                let args_json: String = row.get(5)?;
                let req_app_json: String = row.get(8)?;
                mcp_servers.push(McpServerPublic {
                    id: row.get(0)?,
                    name: row.get(1)?,
                    transport: row.get(2)?,
                    url: row.get(3)?,
                    command: row.get(4)?,
                    args: serde_json::from_str(&args_json).unwrap_or_default(),
                    scope,
                    policy: row.get(7)?,
                    requires_approval_tools: serde_json::from_str(&req_app_json)
                        .unwrap_or_default(),
                });
            }
        }

        Ok(BundleData {
            revision,
            effective_classification: effective_class,
            require_local_stt,
            org_rules: org_policy.rules,
            group_rules,
            denied_tools: denied_tools.into_iter().collect(),
            denied_domains: denied_domains.into_iter().collect(),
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
