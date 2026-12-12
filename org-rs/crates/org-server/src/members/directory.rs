use crate::managed_hosts::Assignments;
use org_core::ApiError;
use rusqlite::Connection;
use serde_json::{json, Value};
use std::collections::HashMap;

pub(super) fn directory(
    conn: &Connection,
    org_id: &str,
    id: Option<&str>,
    admin: bool,
) -> Result<Vec<Value>, ApiError> {
    let hosts = admin.then(|| Assignments::load(conn, org_id)).transpose()?;
    let mut by_user = HashMap::<String, Vec<String>>::new();
    if admin {
        let mut memberships = conn.prepare(
            "SELECT gm.user_id, g.slug FROM group_members gm JOIN groups g ON g.id = gm.group_id
             WHERE ?1 IS NULL OR gm.user_id = ?1 ORDER BY g.slug",
        )?;
        let mut rows = memberships.query([id])?;
        while let Some(row) = rows.next()? {
            by_user.entry(row.get(0)?).or_default().push(row.get(1)?);
        }
    }
    let mut statement = conn.prepare(
        "SELECT id, email, display_name, role, active, created_at FROM users
         WHERE (?1 IS NULL OR id = ?1) AND (?2 OR active = 1) ORDER BY created_at, id",
    )?;
    let mut rows = statement.query((id, admin))?;
    let mut users = Vec::new();
    while let Some(row) = rows.next()? {
        let id: String = row.get(0)?;
        let role: String = row.get(3)?;
        let mut user = json!({
            "id":id, "email":row.get::<_,String>(1)?, "display_name":row.get::<_,String>(2)?,
            "role":role, "active":row.get::<_,bool>(4)?,
        });
        if let Some(assignments) = &hosts {
            let groups = by_user.remove(&id).unwrap_or_default();
            let host = assignments
                .resolve(&id, &groups)
                .filter(|_| role != "external_guest" && user["active"] == true);
            user["groups"] = json!(groups);
            user["created_at"] = json!(row.get::<_, i64>(5)?);
            user["managed_host_id"] = json!(host.map(|(h, _)| &h.id));
            user["managed_host_name"] = json!(host.map(|(h, _)| &h.name));
        }
        users.push(user);
    }
    Ok(users)
}
