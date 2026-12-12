//! All disable paths enter with the writer reserved and authorized. Record
//! changes before the legacy backstop triggers run, so the counts are exact.
use crate::managed_hosts::retire;
use org_core::{now_ms, record_audit, ApiError, AppState, Role};
use rusqlite::Connection;
use serde_json::{json, Value};

pub(crate) fn disable(
    conn: &Connection,
    state: &AppState,
    actor: &str,
    id: &str,
) -> Result<Value, ApiError> {
    let (role, active) = super::account(conn, id)?;
    if role == Role::OrgOwner && active {
        super::require_other_owner(conn, id)?;
    }
    let connectors = pod_oauth::offboard(conn, id)?;
    let devices = conn.execute(
        "UPDATE devices SET revoked=1 WHERE user_id=?1 AND revoked=0",
        [id],
    )?;
    let tokens = conn.execute(
        "UPDATE tokens SET revoked=1 WHERE user_id=?1 AND revoked=0",
        [id],
    )?;
    let approvals = conn.execute(
        "DELETE FROM device_auth_sessions WHERE approved_by_user_id=?1",
        [id],
    )?;
    let invites = conn.execute(
        "UPDATE invites SET revoked=1 WHERE used=0 AND revoked=0 AND expires_at>?2
         AND (created_by=?1 OR target_user_id=?1 OR email=(SELECT email FROM users WHERE id=?1) COLLATE NOCASE)",
        (id, now_ms()),
    )?;
    let grants = conn.execute("DELETE FROM raw_model_grants WHERE user_id=?1", [id])?;
    let groups = conn.execute("DELETE FROM group_members WHERE user_id=?1", [id])?;
    let rooms = conn.execute("DELETE FROM room_members WHERE user_id=?1", [id])?;
    let artifacts = conn.execute("DELETE FROM artifact_grants WHERE user_id=?1", [id])?;
    let mcp = conn.execute(
        "UPDATE mcp_approvals SET status='expired' WHERE status IN ('pending','approved')
         AND (requested_by_user_id=?1 OR resolved_by_user_id=?1)",
        [id],
    )?;
    let scim = conn.execute(
        "DELETE FROM org_meta WHERE key='scim_token_hash'
         AND (SELECT value FROM org_meta WHERE key='scim_issuer')=?1",
        [id],
    )?;
    let (hosts, pending) = retire::suspend(conn, state, id)?;
    conn.execute("UPDATE users SET active=0 WHERE id=?1", [id])?;
    let counts = json!({
        "connectors":connectors,"devices":devices,"tokens":tokens,"device_approvals":approvals,
        "invites":invites,"raw_grants":grants,"hosts":hosts,"pending_hosts":pending,
        "groups":groups,"rooms":rooms,"artifact_grants":artifacts,
        "mcp_approvals":mcp,"scim_tokens":scim,
    });
    record_audit(
        conn,
        Some(actor),
        "user_offboarded",
        id,
        "success",
        &json!({"actor":actor,"target":id,"counts":counts,"was_active":active}),
    )?;
    Ok(counts)
}
