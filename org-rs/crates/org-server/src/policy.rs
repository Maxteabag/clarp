use crate::routing::resolve_effective_routing_conn;
use axum::extract::{Path, Query, State};
use axum::http::header::{ETAG, IF_NONE_MATCH};
use axum::http::{HeaderMap, HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post, put};
use axum::{Json, Router};
use org_core::{
    bump_policy_revision_conn, canonical_json_bytes, classification_rank,
    current_policy_revision_conn, get_meta_conn, governance_policy_rank, is_policy_locked,
    is_valid_governance_policy, max_classification, now_ms, record_audit, set_meta_conn,
    sha256_hex, ApiError, AppState, GroupPolicy, GroupPolicyRule, McpServerPublic, OrgPolicy,
    Principal, RoutingPolicy, SkillSummary,
};
use rusqlite::{params, Connection, OptionalExtension};
use serde::Deserialize;
use serde_json::{json, Value};
use std::collections::{BTreeMap, BTreeSet};

pub fn router() -> Router<AppState> {
    Router::new()
        .route("/v1/me", get(get_me).delete(crate::account::delete_me))
        .route("/v1/users", get(list_users))
        .route("/v1/groups", post(create_group))
        .route("/v1/groups/{slug}/members", post(add_group_member))
        .route("/v1/policies/org", put(put_org_policy))
        .route("/v1/groups/{slug}/policy", put(put_group_policy))
        .route("/v1/skills", get(list_skills).post(create_skill))
        .route("/v1/skills/{id}", put(update_skill).delete(delete_skill))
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

    state.db.with_active_account(&principal, |conn| {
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

    state.db.with_active_account(&principal, |conn| {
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
    let rev = state.db.with_active_account(&principal, |conn| {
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

    let rev = state.db.with_active_account(&principal, |conn| {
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
    #[serde(default = "default_skill_version")]
    version: String,
    scope: String,
    #[serde(default)]
    description: String,
    #[serde(default = "default_approved_policy")]
    policy: String,
    #[serde(default = "default_true")]
    enabled: bool,
    #[serde(default)]
    tags: Vec<String>,
    content: String,
    #[serde(default)]
    sha256: Option<String>,
}

#[derive(Debug, Deserialize)]
struct UpdateSkillRequest {
    #[serde(default)]
    name: Option<String>,
    #[serde(default)]
    version: Option<String>,
    #[serde(default)]
    scope: Option<String>,
    #[serde(default)]
    description: Option<String>,
    #[serde(default)]
    policy: Option<String>,
    #[serde(default)]
    enabled: Option<bool>,
    #[serde(default)]
    tags: Option<Vec<String>>,
    #[serde(default)]
    content: Option<String>,
    #[serde(default)]
    sha256: Option<String>,
}

#[derive(Debug, Deserialize)]
struct ListSkillsQuery {
    scope: Option<String>,
}

fn default_skill_version() -> String {
    "1.0.0".to_string()
}

fn default_approved_policy() -> String {
    "approved".to_string()
}

fn default_true() -> bool {
    true
}

fn valid_scope(scope: &str) -> bool {
    scope == "org" || scope.strip_prefix("group:").is_some_and(|s| !s.is_empty())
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

fn check_org_skill_lock(
    conn: &Connection,
    principal: &Principal,
    scope: &str,
    name: &str,
    ignore_id: Option<&str>,
) -> Result<(), ApiError> {
    if principal.is_org_admin() || !scope.starts_with("group:") {
        return Ok(());
    }
    let locked_policy: Option<String> = conn
        .query_row(
            "SELECT policy FROM skills
             WHERE scope = 'org'
               AND enabled != 0
               AND LOWER(name) = LOWER(?1)
               AND policy IN ('required', 'denied')
               AND (?2 IS NULL OR id != ?2)
             LIMIT 1",
            params![name.trim(), ignore_id],
            |r| r.get(0),
        )
        .optional()?;
    if let Some(org_policy) = locked_policy {
        return Err(ApiError::forbidden(
            "org_skill_locked",
            format!("group admin cannot override an org-level '{org_policy}' skill"),
        ));
    }
    Ok(())
}

async fn create_skill(
    State(state): State<AppState>,
    principal: Principal,
    Json(req): Json<CreateSkillRequest>,
) -> Result<(StatusCode, Json<Value>), ApiError> {
    let name = req.name.trim().to_string();
    let version = req.version.trim().to_string();
    let scope = req.scope.trim().to_string();

    if name.is_empty() || version.is_empty() {
        return Err(ApiError::bad_request(
            "invalid_skill",
            "skill name and version must be non-empty",
        ));
    }
    if !valid_scope(&scope) {
        return Err(ApiError::bad_request(
            "invalid_scope",
            "scope must be 'org' or 'group:<slug>'",
        ));
    }
    if !is_valid_governance_policy(&req.policy) {
        return Err(ApiError::bad_request(
            "invalid_policy",
            "policy must be required, approved, or denied",
        ));
    }
    if !principal.can_manage_scope(&scope) {
        return Err(ApiError::forbidden(
            "forbidden",
            "insufficient permissions to publish skill for this scope",
        ));
    }

    let computed = sha256_hex(req.content.as_bytes());
    if let Some(ref provided_sha) = req.sha256 {
        if !computed.eq_ignore_ascii_case(provided_sha.trim()) {
            return Err(ApiError::bad_request(
                "sha256_mismatch",
                "provided sha256 does not match skill content",
            ));
        }
    }

    let now = now_ms();
    let new_skill_id = format!("skl_{}", uuid::Uuid::new_v4().simple());
    let tags_json = serde_json::to_string(&req.tags)?;

    let (skill_id, rev) = state.db.with_active_account(&principal, |conn| {
        if let Some(slug) = scope.strip_prefix("group:") {
            let exists: i64 = conn.query_row(
                "SELECT COUNT(1) FROM groups WHERE slug = ?1",
                params![slug],
                |r| r.get(0),
            )?;
            if exists == 0 {
                return Err(ApiError::not_found("group_not_found", "group not found"));
            }
        }

        check_org_skill_lock(conn, &principal, &scope, &name, None)?;

        let existing_id: Option<String> = conn
            .query_row(
                "SELECT id FROM skills WHERE name = ?1 AND version = ?2 AND scope = ?3",
                params![name, version, scope],
                |r| r.get(0),
            )
            .optional()?;
        let final_id = existing_id.unwrap_or(new_skill_id);

        conn.execute(
            "INSERT INTO skills (
                id, name, version, scope, description, policy, enabled, tags_json,
                content, sha256, created_by, created_at, updated_at
             )
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13)
             ON CONFLICT(name, version, scope) DO UPDATE SET
               description = excluded.description,
               policy = excluded.policy,
               enabled = excluded.enabled,
               tags_json = excluded.tags_json,
               content = excluded.content,
               sha256 = excluded.sha256,
               created_by = excluded.created_by,
               updated_at = excluded.updated_at",
            params![
                final_id,
                name,
                version,
                scope,
                req.description,
                req.policy,
                i64::from(req.enabled),
                tags_json,
                req.content,
                computed,
                principal.user_id,
                now,
                now
            ],
        )?;
        let rev = bump_policy_revision_conn(conn)?;
        record_audit(
            conn,
            Some(&principal.user_id),
            "skill.publish",
            &format!("{scope}:{name}@{version}"),
            "success",
            &json!({
                "skill_id": final_id,
                "policy": req.policy,
                "enabled": req.enabled,
                "sha256": computed,
                "policy_revision": rev
            }),
        )?;
        Ok((final_id, rev))
    })?;

    Ok((
        StatusCode::CREATED,
        Json(json!({
            "id": skill_id,
            "skill_id": skill_id,
            "name": name,
            "version": version,
            "scope": scope,
            "description": req.description,
            "policy": req.policy,
            "enabled": req.enabled,
            "locked": is_policy_locked(&req.policy),
            "tags": req.tags,
            "sha256": computed,
            "policy_revision": rev,
        })),
    ))
}

async fn update_skill(
    State(state): State<AppState>,
    principal: Principal,
    Path(skill_id): Path<String>,
    Json(req): Json<UpdateSkillRequest>,
) -> Result<Json<Value>, ApiError> {
    let now = now_ms();

    let (updated, rev) = state.db.with_active_account(&principal, |conn| {
        type SkillRow = (
            String,
            String,
            String,
            String,
            String,
            String,
            i64,
            String,
            String,
            String,
        );
        let existing: Option<SkillRow> = conn
            .query_row(
                "SELECT id, name, version, scope, description, policy, enabled, tags_json, content, sha256
                 FROM skills WHERE id = ?1",
                params![skill_id],
                |r| {
                    Ok((
                        r.get(0)?,
                        r.get(1)?,
                        r.get(2)?,
                        r.get(3)?,
                        r.get(4)?,
                        r.get(5)?,
                        r.get(6)?,
                        r.get(7)?,
                        r.get(8)?,
                        r.get(9)?,
                    ))
                },
            )
            .optional()?;

        let Some((
            id,
            cur_name,
            cur_version,
            cur_scope,
            cur_description,
            cur_policy,
            cur_enabled,
            cur_tags_json,
            cur_content,
            cur_sha256,
        )) = existing
        else {
            return Err(ApiError::not_found("skill_not_found", "skill not found"));
        };

        if !principal.can_manage_scope(&cur_scope) {
            return Err(ApiError::forbidden(
                "forbidden",
                "insufficient permissions to update skill in this scope",
            ));
        }

        let name = req
            .name
            .map(|s| s.trim().to_string())
            .unwrap_or(cur_name);
        let version = req
            .version
            .map(|s| s.trim().to_string())
            .unwrap_or(cur_version);
        let scope = req
            .scope
            .map(|s| s.trim().to_string())
            .unwrap_or_else(|| cur_scope.clone());

        if name.is_empty() || version.is_empty() {
            return Err(ApiError::bad_request(
                "invalid_skill",
                "skill name and version must be non-empty",
            ));
        }
        if !valid_scope(&scope) {
            return Err(ApiError::bad_request(
                "invalid_scope",
                "scope must be 'org' or 'group:<slug>'",
            ));
        }
        if scope != cur_scope && !principal.is_org_admin() {
            return Err(ApiError::forbidden(
                "forbidden_scope_change",
                "only org_owner or org_admin can change a skill's scope",
            ));
        }
        if !principal.can_manage_scope(&scope) {
            return Err(ApiError::forbidden(
                "forbidden",
                "insufficient permissions to manage skill target scope",
            ));
        }
        if let Some(slug) = scope.strip_prefix("group:") {
            let exists: i64 = conn.query_row(
                "SELECT COUNT(1) FROM groups WHERE slug = ?1",
                params![slug],
                |r| r.get(0),
            )?;
            if exists == 0 {
                return Err(ApiError::not_found("group_not_found", "group not found"));
            }
        }

        let description = req.description.unwrap_or(cur_description);
        let policy = req.policy.unwrap_or(cur_policy);
        if !is_valid_governance_policy(&policy) {
            return Err(ApiError::bad_request(
                "invalid_policy",
                "policy must be required, approved, or denied",
            ));
        }
        let enabled = req.enabled.unwrap_or(cur_enabled != 0);
        let tags: Vec<String> = match req.tags {
            Some(t) => t,
            None => serde_json::from_str(&cur_tags_json).unwrap_or_default(),
        };
        let content = req.content.unwrap_or(cur_content);
        let computed_sha = sha256_hex(content.as_bytes());
        if let Some(ref provided_sha) = req.sha256 {
            if !computed_sha.eq_ignore_ascii_case(provided_sha.trim()) {
                return Err(ApiError::bad_request(
                    "sha256_mismatch",
                    "provided sha256 does not match skill content",
                ));
            }
        }
        let sha256 = if computed_sha != cur_sha256 {
            computed_sha
        } else {
            cur_sha256
        };

        check_org_skill_lock(conn, &principal, &scope, &name, Some(&id))?;

        let tags_json = serde_json::to_string(&tags)?;
        conn.execute(
            "UPDATE skills SET
                name = ?1,
                version = ?2,
                scope = ?3,
                description = ?4,
                policy = ?5,
                enabled = ?6,
                tags_json = ?7,
                content = ?8,
                sha256 = ?9,
                updated_at = ?10
             WHERE id = ?11",
            params![
                name,
                version,
                scope,
                description,
                policy,
                i64::from(enabled),
                tags_json,
                content,
                sha256,
                now,
                id
            ],
        )?;
        let rev = bump_policy_revision_conn(conn)?;
        record_audit(
            conn,
            Some(&principal.user_id),
            "skill.update",
            &format!("{scope}:{name}@{version}"),
            "success",
            &json!({
                "skill_id": id,
                "policy": policy,
                "enabled": enabled,
                "policy_revision": rev
            }),
        )?;

        let locked = is_policy_locked(&policy);
        Ok((
            SkillSummary {
                id,
                name,
                version,
                scope,
                description,
                policy,
                enabled,
                locked,
                tags,
                content,
                sha256,
            },
            rev,
        ))
    })?;

    Ok(Json(json!({
        "id": updated.id,
        "skill_id": updated.id,
        "name": updated.name,
        "version": updated.version,
        "scope": updated.scope,
        "description": updated.description,
        "policy": updated.policy,
        "enabled": updated.enabled,
        "locked": updated.locked,
        "tags": updated.tags,
        "content": updated.content,
        "sha256": updated.sha256,
        "policy_revision": rev,
    })))
}

async fn delete_skill(
    State(state): State<AppState>,
    principal: Principal,
    Path(skill_id): Path<String>,
) -> Result<Json<Value>, ApiError> {
    let rev = state.db.with_active_account(&principal, |conn| {
        let existing_scope: Option<String> = conn
            .query_row(
                "SELECT scope FROM skills WHERE id = ?1",
                params![skill_id],
                |r| r.get(0),
            )
            .optional()?;
        let Some(existing_scope) = existing_scope else {
            return Err(ApiError::not_found("skill_not_found", "skill not found"));
        };
        if !principal.can_manage_scope(&existing_scope) {
            return Err(ApiError::forbidden(
                "forbidden",
                "insufficient permissions to delete skill in this scope",
            ));
        }

        conn.execute("DELETE FROM skills WHERE id = ?1", params![skill_id])?;
        let rev = bump_policy_revision_conn(conn)?;
        record_audit(
            conn,
            Some(&principal.user_id),
            "skill.delete",
            &format!("skill:{skill_id}"),
            "success",
            &json!({"skill_id": skill_id, "scope": existing_scope, "policy_revision": rev}),
        )?;
        Ok(rev)
    })?;

    Ok(Json(json!({
        "ok": true,
        "id": skill_id,
        "policy_revision": rev,
    })))
}

async fn list_skills(
    State(state): State<AppState>,
    principal: Principal,
    Query(query): Query<ListSkillsQuery>,
) -> Result<Json<Value>, ApiError> {
    if principal.is_external_guest() {
        return Err(ApiError::forbidden(
            "forbidden",
            "external guests cannot list organization skills",
        ));
    }

    let scope_filter = query
        .scope
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty());
    if let Some(filter) = scope_filter {
        if !valid_scope(filter) {
            return Err(ApiError::bad_request(
                "invalid_scope",
                "scope must be 'org' or 'group:<slug>'",
            ));
        }
        if !principal.can_read_scope(filter) {
            return Err(ApiError::forbidden(
                "forbidden_scope",
                "insufficient permissions to read skills for this scope",
            ));
        }
    }

    let skills = state.db.with_conn(|conn| {
        let mut stmt = conn.prepare(
            "SELECT id, name, version, scope, description, policy, enabled, tags_json, content, sha256
             FROM skills
             ORDER BY scope ASC, name ASC, version ASC",
        )?;
        let mut rows = stmt.query([])?;
        let mut out = Vec::new();
        while let Some(row) = rows.next()? {
            let scope: String = row.get(3)?;
            if !principal.can_read_scope(&scope) {
                continue;
            }
            if let Some(filter) = scope_filter {
                if scope != filter {
                    continue;
                }
            }
            let policy: String = row.get(5)?;
            let enabled: i64 = row.get(6)?;
            let tags_json: String = row.get(7)?;
            let locked = is_policy_locked(&policy);
            out.push(SkillSummary {
                id: row.get(0)?,
                name: row.get(1)?,
                version: row.get(2)?,
                scope,
                description: row.get(4)?,
                policy,
                enabled: enabled != 0,
                locked,
                tags: serde_json::from_str(&tags_json).unwrap_or_default(),
                content: row.get(8)?,
                sha256: row.get(9)?,
            });
        }
        Ok(out)
    })?;

    Ok(Json(json!({"skills": skills})))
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
        let routing = resolve_effective_routing_conn(conn, &principal.groups)?;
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

        let routing = resolve_effective_routing_conn(conn, &principal.groups)?;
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
