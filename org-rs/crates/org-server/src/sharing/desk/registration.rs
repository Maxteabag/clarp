use super::{denied, member, Input};
use crate::sharing::{proposals::empty, valid_slug, MAX_CONTENT};
use axum::body::Bytes;
use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::Json;
use org_core::{auth::Session, record_audit, sha256_hex, ApiError, AppState};
use rusqlite::{params, Connection, OptionalExtension};
use serde::Deserialize;
use serde_json::{json, Value};
use std::collections::BTreeSet;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Register {
    desk_id: String,
    group_slug: String,
    owner_user_id: Option<String>,
    artifact_ids: Vec<String>,
}

pub(super) async fn register(
    State(state): State<AppState>,
    session: Session,
    Input(input): Input<Register>,
) -> Result<(StatusCode, Json<Value>), ApiError> {
    if !valid_slug(&input.desk_id)
        || input.desk_id == "approvals"
        || !valid_slug(&input.group_slug)
        || input.artifact_ids.is_empty()
        || input.artifact_ids.iter().collect::<BTreeSet<_>>().len() != input.artifact_ids.len()
    {
        return Err(ApiError::bad_request(
            "invalid_desk",
            "use distinct team publications and valid slugs",
        ));
    }
    state.db.write(|conn| {
        let p = member(session.human(conn)?)?;
        if !p.is_admin_of_group(&input.group_slug) {
            return Err(denied());
        }
        let owner = input.owner_user_id.as_deref().unwrap_or(&p.user_id);
        let group_id: String = conn
            .query_row(
                "SELECT g.id FROM groups g JOIN group_members gm ON gm.group_id=g.id
             JOIN users u ON u.id=gm.user_id WHERE g.slug=?1 AND gm.user_id=?2
             AND u.active=1 AND u.role<>'external_guest'",
                params![input.group_slug, owner],
                |r| r.get(0),
            )
            .optional()?
            .ok_or_else(denied)?;
        let accepted = owner == p.user_id;
        let changed = conn.execute(
            "INSERT INTO front_desks(id,group_id,owner_user_id,accepted)
             VALUES (?1,?2,?3,?4) ON CONFLICT(id) DO NOTHING",
            params![input.desk_id, group_id, owner, accepted],
        )?;
        if changed != 1 {
            return Err(ApiError::conflict("desk_exists", "desk ID is in use"));
        }
        let scope = format!("group:{}", input.group_slug);
        let mut bytes = 0;
        for id in &input.artifact_ids {
            bytes += publish(conn, &input.desk_id, id, &scope)?;
            if bytes > 4 * 1024 * 1024 {
                return Err(ApiError::bad_request(
                    "desk_too_large",
                    "desk publications exceed 4 MiB",
                ));
            }
        }
        record_audit(
            conn,
            Some(&p.user_id),
            "front_desk.register",
            &input.desk_id,
            "success",
            &json!({"scope":scope,"sources":input.artifact_ids.len(),"accepted":accepted}),
        )?;
        Ok((
            StatusCode::CREATED,
            Json(json!({
                "desk_id":input.desk_id, "group_slug":input.group_slug, "owner_user_id":owner,
                "artifact_ids":input.artifact_ids, "accepted":accepted
            })),
        ))
    })
}

// Grants, org-wide visibility, private ownership and room membership do
// not qualify. Never materialize a private row and filter it afterwards.
fn publish(conn: &Connection, desk: &str, artifact: &str, scope: &str) -> Result<usize, ApiError> {
    let source: Option<(String, String, String)> = conn
        .query_row(
            "SELECT title,content,sha256 FROM artifacts WHERE id=?1 AND scope=?2
         AND source_room_id IS NULL AND source_agent IS NULL
         AND content_type IN ('text/markdown','text/plain')
         AND length(CAST(content AS BLOB)) BETWEEN 1 AND ?3
         AND length(CAST(title AS BLOB)) BETWEEN 1 AND 512",
            params![artifact, scope, MAX_CONTENT],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .optional()?;
    let (title, content, digest) = source.ok_or_else(denied)?;
    if content.trim().is_empty()
        || title.trim().is_empty()
        || sha256_hex(content.as_bytes()) != digest
    {
        return Err(denied());
    }
    conn.execute(
        "INSERT INTO desk_publications(desk_id,artifact_id,title,content,sha256)
         VALUES (?1,?2,?3,?4,?5)",
        params![desk, artifact, title, content, digest],
    )?;
    Ok(title.len() + content.len())
}

pub(super) async fn list(
    State(state): State<AppState>,
    session: Session,
) -> Result<Json<Value>, ApiError> {
    state.db.with_conn(|conn| {
        let tx = conn.unchecked_transaction()?;
        let p = member(session.principal(&tx)?)?;
        let mut stmt = tx.prepare(
            "SELECT d.id,g.slug,d.owner_user_id,d.accepted,
                    (SELECT count(*) FROM desk_publications s WHERE s.desk_id=d.id)
             FROM front_desks d JOIN groups g ON d.group_id=g.id ORDER BY d.id",
        )?;
        let mut rows = stmt.query([])?;
        let mut desks = Vec::new();
        while let Some(row) = rows.next()? {
            let group: String = row.get(1)?;
            let owner: String = row.get(2)?;
            let accepted: bool = row.get(3)?;
            if (accepted && p.is_member_of(&group))
                || (p.is_human() && (p.is_admin_of_group(&group) || p.user_id == owner))
            {
                desks.push(json!({
                    "desk_id":row.get::<_,String>(0)?, "group_slug":group,
                    "owner_user_id":owner,"accepted":accepted,"sources":row.get::<_,i64>(4)?
                }));
            }
        }
        Ok(Json(json!({"desks":desks})))
    })
}

pub(super) async fn accept(
    State(state): State<AppState>,
    session: Session,
    Path(desk): Path<String>,
    body: Bytes,
) -> Result<Json<Value>, ApiError> {
    empty(&body)?;
    state.db.write(|conn| {
        let p = member(session.human(conn)?)?;
        let changed = conn.execute(
            "UPDATE front_desks SET accepted=1 WHERE id=?1 AND owner_user_id=?2 AND accepted=0",
            params![desk, p.user_id],
        )?;
        if changed != 1 {
            return Err(denied());
        }
        record_audit(
            conn,
            Some(&p.user_id),
            "front_desk.accept",
            &desk,
            "success",
            &json!({}),
        )?;
        Ok(Json(json!({"desk_id":desk,"accepted":true})))
    })
}

pub(super) async fn remove(
    State(state): State<AppState>,
    session: Session,
    Path(desk): Path<String>,
) -> Result<Json<Value>, ApiError> {
    state.db.write(|conn| {
        let p = member(session.human(conn)?)?;
        let (group, owner): (String, String) = conn
            .query_row(
                "SELECT g.slug,d.owner_user_id FROM front_desks d JOIN groups g ON g.id=d.group_id
             WHERE d.id=?1",
                [&desk],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .optional()?
            .ok_or_else(denied)?;
        if owner != p.user_id && !p.is_admin_of_group(&group) {
            return Err(denied());
        }
        conn.execute("DELETE FROM front_desks WHERE id=?1", [&desk])?;
        record_audit(
            conn,
            Some(&p.user_id),
            "front_desk.remove",
            &desk,
            "success",
            &json!({}),
        )?;
        Ok(Json(json!({"desk_id":desk,"removed":true})))
    })
}
