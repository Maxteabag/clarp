use axum::extract::{Path, Query, State};
use axum::http::StatusCode;
use axum::routing::{get, put};
use axum::{Json, Router};
use org_core::{
    bump_policy_revision_conn, is_policy_locked, is_valid_governance_policy, now_ms, record_audit,
    sha256_hex, ApiError, AppState, Principal, SkillSummary,
};
use rusqlite::{params, Connection, OptionalExtension};
use serde::Deserialize;
use serde_json::{json, Value};

pub(super) fn router() -> Router<AppState> {
    Router::new()
        .route("/v1/skills", get(list_skills).post(create_skill))
        .route("/v1/skills/{id}", put(update_skill).delete(delete_skill))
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
    headers: axum::http::HeaderMap,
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

    let (skill_id, rev) = state.db.write(|conn| {
        org_core::control::recheck(conn, &headers, &principal)?;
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

    let (updated, rev) = state.db.with_conn(|conn| {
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
    let rev = state.db.with_conn(|conn| {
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
