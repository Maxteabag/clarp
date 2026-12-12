//! Self-service deletion on the current organization. An account owns
//! its device sessions and contributions. The organization owns its rooms,
//! transferred agents and administrative configuration.

use axum::extract::{Request, State};
use axum::http::StatusCode;
use org_core::{authenticate_token, extract_bearer_token, record_audit, ApiError, AppState};
use rusqlite::Transaction;
use serde_json::json;

pub(crate) async fn delete_me(
    State(state): State<AppState>,
    request: Request,
) -> Result<StatusCode, ApiError> {
    let (parts, _) = request.into_parts();
    let token = extract_bearer_token(&parts)?;
    state.db.with_conn(|conn| {
        let tx = conn.unchecked_transaction()?;
        // Resolve the caller inside the transaction. There is deliberately
        // no user ID in the request body or path to select another account.
        let member = authenticate_token(&tx, &token)?;
        if member.is_runner || member.host_id.is_some() || member.device_id.is_none() {
            return Err(ApiError::forbidden(
                "device_sign_in_required",
                "Sign in on a personal device to delete your account.",
            ));
        }
        if member.is_org_owner() {
            let successor: bool = tx.query_row(
                "SELECT EXISTS(SELECT 1 FROM users
                 WHERE role = 'org_owner' AND active = 1 AND id != ?1)",
                [&member.user_id],
                |row| row.get(0),
            )?;
            if !successor {
                return Err(ApiError::conflict(
                    "last_owner",
                    "Your account is the last owner. The organization needs another active owner before you can delete this account.",
                ));
            }
        }

        remove_personal_data(&tx, &member.user_id, &member.email)?;
        // Device tokens, devices, room/group membership and artifact grants
        // reference the user with ON DELETE CASCADE.
        tx.execute("DELETE FROM users WHERE id = ?1", [&member.user_id])?;
        record_audit(&tx, None, "account.delete", "account", "success", &json!({}))?;
        tx.commit()?;
        state.room_events.account_removed();
        Ok(StatusCode::NO_CONTENT)
    })
}

fn remove_personal_data(tx: &Transaction<'_>, user: &str, email: &str) -> Result<(), ApiError> {
    tx.execute(
        "DELETE FROM invites WHERE lower(email) = lower(?1)",
        [email],
    )?;
    for statement in [
        "DELETE FROM device_auth_sessions WHERE approved_by_user_id = ?1",
        "DELETE FROM managed_hosts WHERE user_id = ?1",
        "DELETE FROM room_messages WHERE from_user_id = ?1",
        "DELETE FROM agent_turns WHERE from_user_id = ?1",
        "DELETE FROM artifacts WHERE owner_user_id = ?1",
        "DELETE FROM mcp_approvals WHERE requested_by_user_id = ?1",
        "UPDATE mcp_approvals SET resolved_by_user_id = NULL WHERE resolved_by_user_id = ?1",
        "UPDATE routing_policies SET updated_by = NULL WHERE updated_by = ?1",
        "UPDATE invites SET created_by = NULL WHERE created_by = ?1",
        "UPDATE rooms SET created_by = NULL WHERE created_by = ?1",
        "UPDATE skills SET created_by = NULL WHERE created_by = ?1",
        "UPDATE mcp_servers SET created_by = NULL WHERE created_by = ?1",
        // This column is non-nullable. Removing a shared agent would also
        // delete other members' turns, so detach just its creator.
        "UPDATE shared_agents SET created_by = '' WHERE created_by = ?1",
    ] {
        tx.execute(statement, [user])?;
    }
    Ok(())
}
