use axum::extract::{Path, Query, State};
use axum::http::StatusCode;
use axum::routing::get;
use axum::{Json, Router};
use org_core::{now_ms, record_audit, sha256_hex, ApiError, AppState, Principal};
use rusqlite::{params, Connection, OptionalExtension};
use serde::Deserialize;
use serde_json::{json, Value};

pub fn router() -> Router<AppState> {
    Router::new()
        .route("/v1/artifacts", get(list_artifacts).post(create_artifact))
        .route("/v1/artifacts/{id}", get(get_artifact))
}

#[derive(Debug, Deserialize)]
struct CreateArtifactRequest {
    title: String,
    #[serde(default)]
    summary: String,
    #[serde(default = "default_content_type")]
    content_type: String,
    content: String,
    scope: String,
    source_room_id: Option<String>,
    source_agent: Option<String>,
}

fn default_content_type() -> String {
    "text/markdown".to_string()
}

fn can_write_artifact_scope(principal: &Principal, scope: &str) -> Result<(), ApiError> {
    if scope == "private" {
        return Ok(());
    }
    if scope == "org" {
        if principal.is_external_guest() {
            return Err(ApiError::forbidden(
                "forbidden",
                "external guests cannot publish org-scoped artifacts",
            ));
        }
        return Ok(());
    }
    if let Some(slug) = scope.strip_prefix("group:") {
        if slug.is_empty() {
            return Err(ApiError::bad_request(
                "invalid_scope",
                "group scope requires a slug",
            ));
        }
        if principal.is_external_guest()
            || (!principal.is_org_admin() && !principal.is_member_of(slug))
        {
            return Err(ApiError::forbidden(
                "forbidden",
                "caller is not a member of the target group",
            ));
        }
        return Ok(());
    }
    Err(ApiError::bad_request(
        "invalid_scope",
        "scope must be private, org, or group:<slug>",
    ))
}

fn can_read_artifact(
    conn: &Connection,
    principal: &Principal,
    artifact_id: &str,
    scope: &str,
    owner_user_id: &str,
) -> Result<bool, ApiError> {
    if scope == "private" {
        if owner_user_id == principal.user_id {
            return Ok(true);
        }
    } else if scope == "org" {
        if !principal.is_external_guest() {
            return Ok(true);
        }
    } else if let Some(slug) = scope.strip_prefix("group:") {
        if !principal.is_external_guest()
            && (principal.is_org_admin() || principal.is_member_of(slug))
        {
            return Ok(true);
        }
    }

    // Explicit per-artifact grant (e.g. for external_guest).
    let granted: i64 = conn.query_row(
        "SELECT COUNT(1) FROM artifact_grants WHERE artifact_id = ?1 AND user_id = ?2",
        params![artifact_id, principal.user_id],
        |r| r.get(0),
    )?;
    Ok(granted > 0)
}

async fn create_artifact(
    State(state): State<AppState>,
    principal: Principal,
    Json(req): Json<CreateArtifactRequest>,
) -> Result<(StatusCode, Json<Value>), ApiError> {
    can_write_artifact_scope(&principal, &req.scope)?;

    let now = now_ms();
    let artifact_id = format!("art_{}", uuid::Uuid::new_v4().simple());
    let sha256 = sha256_hex(req.content.as_bytes());

    state.db.with_active_account(&principal, |conn| {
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
            "INSERT INTO artifacts (id, title, summary, content_type, content, sha256, scope, owner_user_id, source_room_id, source_agent, created_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11)",
            params![
                artifact_id,
                req.title.trim(),
                req.summary,
                req.content_type,
                req.content,
                sha256,
                req.scope,
                principal.user_id,
                req.source_room_id,
                req.source_agent,
                now
            ],
        )?;

        record_audit(
            conn,
            Some(&principal.user_id),
            "artifact.create",
            &artifact_id,
            "success",
            &json!({"scope": req.scope, "sha256": sha256}),
        )?;
        Ok(())
    })?;

    Ok((
        StatusCode::CREATED,
        Json(json!({
            "artifact_id": artifact_id,
            "sha256": sha256,
            "created_at": now,
        })),
    ))
}

#[derive(Debug, Deserialize)]
struct ListArtifactsQuery {
    scope: Option<String>,
    q: Option<String>,
}

async fn list_artifacts(
    State(state): State<AppState>,
    principal: Principal,
    Query(query): Query<ListArtifactsQuery>,
) -> Result<Json<Value>, ApiError> {
    let q_lower = query
        .q
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_lowercase);
    let scope_filter = query
        .scope
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToString::to_string);

    let artifacts = state.db.with_conn(|conn| {
        let mut stmt = conn.prepare(
            "SELECT id, title, summary, content_type, content, sha256, scope, owner_user_id, source_room_id, source_agent, created_at
             FROM artifacts ORDER BY created_at DESC",
        )?;
        let mut rows = stmt.query([])?;
        let mut out = Vec::new();
        while let Some(row) = rows.next()? {
            let id: String = row.get(0)?;
            let title: String = row.get(1)?;
            let summary: String = row.get(2)?;
            let content_type: String = row.get(3)?;
            let content: String = row.get(4)?;
            let sha256: String = row.get(5)?;
            let scope: String = row.get(6)?;
            let owner_user_id: String = row.get(7)?;
            let source_room_id: Option<String> = row.get(8)?;
            let source_agent: Option<String> = row.get(9)?;
            let created_at: i64 = row.get(10)?;

            if !can_read_artifact(conn, &principal, &id, &scope, &owner_user_id)? {
                continue;
            }
            if let Some(ref sf) = scope_filter {
                if &scope != sf {
                    continue;
                }
            }
            if let Some(ref q) = q_lower {
                let hay = format!("{title}\n{summary}\n{content}").to_lowercase();
                if !hay.contains(q.as_str()) {
                    continue;
                }
            }

            out.push(json!({
                "artifact_id": id,
                "id": id,
                "title": title,
                "summary": summary,
                "content_type": content_type,
                "sha256": sha256,
                "scope": scope,
                "owner_user_id": owner_user_id,
                "source_room_id": source_room_id,
                "source_agent": source_agent,
                "created_at": created_at,
            }));
        }
        Ok(out)
    })?;

    Ok(Json(json!({"artifacts": artifacts})))
}

struct ArtifactRow {
    id: String,
    title: String,
    summary: String,
    content_type: String,
    content: String,
    sha256: String,
    scope: String,
    owner_user_id: String,
    source_room_id: Option<String>,
    source_agent: Option<String>,
    created_at: i64,
}

async fn get_artifact(
    State(state): State<AppState>,
    principal: Principal,
    Path(id): Path<String>,
) -> Result<Json<Value>, ApiError> {
    let artifact = state.db.with_conn(|conn| {
        let row: Option<ArtifactRow> = conn
            .query_row(
                "SELECT id, title, summary, content_type, content, sha256, scope, owner_user_id, source_room_id, source_agent, created_at
                 FROM artifacts WHERE id = ?1",
                params![id],
                |r| {
                    Ok(ArtifactRow {
                        id: r.get(0)?,
                        title: r.get(1)?,
                        summary: r.get(2)?,
                        content_type: r.get(3)?,
                        content: r.get(4)?,
                        sha256: r.get(5)?,
                        scope: r.get(6)?,
                        owner_user_id: r.get(7)?,
                        source_room_id: r.get(8)?,
                        source_agent: r.get(9)?,
                        created_at: r.get(10)?,
                    })
                },
            )
            .optional()?;

        let Some(ArtifactRow {
            id,
            title,
            summary,
            content_type,
            content,
            sha256,
            scope,
            owner_user_id,
            source_room_id,
            source_agent,
            created_at,
        }) = row
        else {
            return Err(ApiError::not_found(
                "artifact_not_found",
                "artifact not found",
            ));
        };

        if !can_read_artifact(conn, &principal, &id, &scope, &owner_user_id)? {
            return Err(ApiError::forbidden(
                "forbidden",
                "caller does not have access to this artifact",
            ));
        }

        Ok(json!({
            "artifact_id": id,
            "id": id,
            "title": title,
            "summary": summary,
            "content_type": content_type,
            "content": content,
            "sha256": sha256,
            "scope": scope,
            "owner_user_id": owner_user_id,
            "source_room_id": source_room_id,
            "source_agent": source_agent,
            "created_at": created_at,
        }))
    })?;

    Ok(Json(artifact))
}
