//! The initial principal preserves the pre-body permission check. At each
//! boundary, authenticate the original credential with the shared Org session.
use org_core::{auth::Session, ApiError, Db, Principal};
use rusqlite::Connection;

fn changed() -> ApiError {
    ApiError::forbidden("permissions_changed", "reload organization permissions")
}

pub(super) fn current(
    conn: &Connection,
    session: &Session,
    initial: &Principal,
) -> Result<Principal, ApiError> {
    let current = session.principal(conn)?;
    if current.user_id != initial.user_id
        || current.device_id != initial.device_id
        || current.host_id != initial.host_id
        || current.is_runner != initial.is_runner
    {
        return Err(changed());
    }
    Ok(current)
}

// A listing can take time to collect and encode. Recheck only the access
// needed for this response, so unrelated membership changes do not block it.
pub(super) fn check_listing(
    db: &Db,
    session: &Session,
    initial: &Principal,
    visible: impl FnOnce(&Principal) -> bool,
) -> Result<(), ApiError> {
    db.with_conn(|conn| {
        let tx = conn.unchecked_transaction()?;
        let current = current(&tx, session, initial)?;
        if current.is_external_guest() || !visible(&current) {
            return Err(changed());
        }
        tx.commit()?;
        Ok(())
    })
}
