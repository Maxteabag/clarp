//! Stop requests target immutable Host IDs. No retry can touch a replacement
//! assignment or grant access, including after an account is re-enabled.
use super::hooks;
use org_core::{now_ms, ApiError, AppState};
use rusqlite::{params, Connection};

pub(crate) fn suspend(
    conn: &Connection,
    state: &AppState,
    user: &str,
) -> Result<(usize, usize), ApiError> {
    let args = params![state.org_id, user];
    let pending = conn.execute(
        "UPDATE host_jobs SET phase='stopping', pending_secret=NULL
         WHERE org_id=?1 AND user_id=?2 AND phase='pending'",
        args,
    )?;
    // Never ask a hook to stop an endpoint shared by another assignment.
    // Existing direct rows may predate the automatic provisioner.
    if state.host_hooks.deprovision.is_some() {
        conn.execute(
            "INSERT OR IGNORE INTO host_jobs(host_id,org_id,user_id,phase)
             SELECT h.id,h.org_id,h.user_id,'stopping' FROM managed_hosts h
             WHERE h.org_id=?1 AND h.user_id=?2 AND h.group_slug IS NULL AND h.disabled=0
             AND NOT EXISTS(SELECT 1 FROM managed_hosts other WHERE other.id!=h.id
                 AND other.disabled=0 AND other.host_url=h.host_url
                 AND (other.user_id IS NOT h.user_id OR other.group_slug IS NOT NULL))",
            args,
        )?;
    }
    conn.execute(
        "UPDATE host_jobs SET phase='stopping'
         WHERE org_id=?1 AND user_id=?2 AND phase='ready'",
        args,
    )?;
    let hosts = conn.execute(
        "UPDATE managed_hosts SET disabled=1,host_token_enc='',updated_at_ms=?3
         WHERE org_id=?1 AND user_id=?2 AND group_slug IS NULL AND disabled=0",
        params![state.org_id, user, now_ms()],
    )?;
    Ok((hosts, pending))
}

fn jobs(state: &AppState, user: &str) -> Result<Vec<String>, ApiError> {
    state.db.with_conn(|conn| {
        let mut q = conn.prepare(
            "SELECT host_id FROM host_jobs WHERE org_id=?1 AND user_id=?2 AND phase='stopping'",
        )?;
        let ids = q
            .query_map(params![state.org_id, user], |r| r.get(0))?
            .collect::<Result<_, _>>()?;
        Ok(ids)
    })
}

// A stop that races a create is sent again by its completing request. The
// hook contract also requires stop to win over a late or timed-out create.
pub(crate) async fn flush(state: &AppState, user: &str) -> Result<usize, ApiError> {
    let ids = jobs(state, user)?;
    if state.host_hooks.deprovision.is_none() {
        return Ok(ids.len());
    }
    for id in ids {
        if hooks::stop(state, user, &id).await.is_ok() {
            state.db.write(|conn| {
                conn.execute(
                    "UPDATE host_jobs SET phase='stopped' WHERE host_id=?1 AND phase='stopping'",
                    [id],
                )?;
                Ok(())
            })?;
        }
    }
    Ok(jobs(state, user)?.len())
}
