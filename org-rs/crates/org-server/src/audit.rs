use axum::extract::{Query, State};
use axum::routing::get;
use axum::{Json, Router};
use org_core::{verify_audit_chain, ApiError, AppState, AuditEntry, Principal};
use rusqlite::params;
use serde::Deserialize;
use serde_json::{json, Value};

pub fn router() -> Router<AppState> {
    Router::new()
        .route("/v1/audit", get(list_audit))
        .route("/v1/audit/verify", get(verify_audit))
}

#[derive(Debug, Deserialize)]
struct AuditQuery {
    #[serde(default)]
    since_ms: i64,
    #[serde(default = "default_limit")]
    limit: i64,
}

fn default_limit() -> i64 {
    100
}

async fn list_audit(
    State(state): State<AppState>,
    principal: Principal,
    Query(query): Query<AuditQuery>,
) -> Result<Json<Value>, ApiError> {
    if !principal.is_org_admin() {
        return Err(ApiError::forbidden(
            "forbidden",
            "only org_owner or org_admin can read the audit log",
        ));
    }

    let limit = query.limit.clamp(1, 1000);
    let entries = state.db.with_conn(|conn| {
        let mut stmt = conn.prepare(
            "SELECT seq, ts_ms, actor_user_id, action, resource, outcome, metadata_json, prev_hash, entry_hash
             FROM audit_log WHERE ts_ms >= ?1 ORDER BY seq ASC LIMIT ?2",
        )?;
        let mut rows = stmt.query(params![query.since_ms, limit])?;
        let mut out = Vec::new();
        while let Some(row) = rows.next()? {
            let meta_str: String = row.get(6)?;
            out.push(AuditEntry {
                seq: row.get(0)?,
                ts_ms: row.get(1)?,
                actor_user_id: row.get(2)?,
                action: row.get(3)?,
                resource: row.get(4)?,
                outcome: row.get(5)?,
                metadata: serde_json::from_str(&meta_str).unwrap_or_else(|_| json!({})),
                prev_hash: row.get(7)?,
                entry_hash: row.get(8)?,
            });
        }
        Ok(out)
    })?;

    Ok(Json(json!({"entries": entries})))
}

async fn verify_audit(
    State(state): State<AppState>,
    principal: Principal,
) -> Result<Json<Value>, ApiError> {
    if !principal.is_org_admin() {
        return Err(ApiError::forbidden(
            "forbidden",
            "only org_owner or org_admin can verify the audit log",
        ));
    }

    let (ok, checked) = state.db.with_conn(verify_audit_chain)?;
    Ok(Json(json!({
        "ok": ok,
        "checked": checked,
    })))
}
