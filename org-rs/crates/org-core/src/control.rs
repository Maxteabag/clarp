//! A single generation for administrative state, including writes via SCIM and
//! older clients. Metering traffic must not invalidate a configuration plan.
use crate::{get_meta_conn, ApiError};
use axum::http::{header::IF_MATCH, HeaderMap, StatusCode};
use rusqlite::Connection;

pub(crate) fn install(conn: &Connection) -> Result<(), ApiError> {
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS control_generation (
        singleton INTEGER PRIMARY KEY CHECK(singleton=1), revision INTEGER NOT NULL);
        INSERT OR IGNORE INTO control_generation VALUES(1,0);",
    )?;
    for table in [
        "users",
        "groups",
        "group_members",
        "invites",
        "routing_policies",
        "usage_budgets",
        "skills",
        "mcp_servers",
        "raw_model_grants",
    ] {
        for action in ["INSERT", "UPDATE", "DELETE"] {
            conn.execute_batch(&format!(
                "CREATE TRIGGER IF NOT EXISTS control_{table}_{action}
                AFTER {action} ON {table} BEGIN
                UPDATE control_generation SET revision=revision+1 WHERE singleton=1; END;"
            ))?;
        }
    }
    Ok(())
}

pub fn revision(conn: &Connection) -> Result<(i64, String), ApiError> {
    let n: i64 = conn.query_row(
        "SELECT revision FROM control_generation WHERE singleton=1",
        [],
        |r| r.get(0),
    )?;
    let org = get_meta_conn(conn, "org_id")?.ok_or_else(|| ApiError::internal("missing org id"))?;
    Ok((n, format!("\"{org}-{n}\"")))
}

/// Call after acquiring the SQLite writer and before the first mutation.
pub fn check(conn: &Connection, headers: &HeaderMap) -> Result<(), ApiError> {
    if let Some(tag) = headers.get(IF_MATCH) {
        if headers.get_all(IF_MATCH).iter().count() != 1
            || tag.as_bytes() != revision(conn)?.1.as_bytes()
        {
            return Err(ApiError::new(
                StatusCode::PRECONDITION_FAILED,
                "stale_revision",
                "reload organization configuration",
            ));
        }
    }
    Ok(())
}

pub fn recheck(
    conn: &Connection,
    headers: &HeaderMap,
    principal: &crate::Principal,
) -> Result<(), ApiError> {
    let current = crate::authenticate_token(conn, &crate::auth::bearer_from_headers(headers)?)?;
    if current.user_id != principal.user_id
        || current.role != principal.role
        || current.admin_groups != principal.admin_groups
    {
        return Err(ApiError::forbidden(
            "permissions_changed",
            "reload organization permissions",
        ));
    }
    check(conn, headers)
}
