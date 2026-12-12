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

async fn attempt(state: &AppState, user: &str, id: &str, manual: bool) -> Result<(), ApiError> {
    // A worker owns at most one call for this ID. Explicit retirement can
    // also retry immediately, including when a late creation finally returns.
    let now = now_ms();
    let claimed = state.db.write(|conn| {
        Ok(conn.execute(
            "UPDATE host_jobs SET lease_until=?4 WHERE org_id=?1 AND user_id=?2
               AND host_id=?3 AND phase='stopping' AND (?5 OR lease_until<=?6)",
            params![state.org_id, user, id, now + 45_000, manual, now],
        )? == 1)
    })?;
    if claimed && hooks::stop(state, user, id).await.is_ok() {
        state.db.write(|conn| {
            conn.execute(
                "UPDATE host_jobs SET phase='stopped',lease_until=0 WHERE host_id=?1 AND phase='stopping'",
                [id],
            )?;
            Ok(())
        })?;
    }
    Ok(())
}

// A stop that races a create is sent again by its completing request. The
// hook contract also requires stop to win over a late or timed-out create.
pub(crate) async fn flush(state: &AppState, user: &str) -> Result<usize, ApiError> {
    let (_, result) = tokio::join!(state.connectors.flush_for(user), flush_hosts(state,user));
    result
}

async fn flush_hosts(state:&AppState,user:&str)->Result<usize,ApiError> {
    let ids = jobs(state, user)?;
    if state.host_hooks.deprovision.is_none() || ids.is_empty() {
        return Ok(ids.len());
    }
    // The disable transaction is durable before we come here. Bound the
    // interactive wait, including when a user has more than one retired Host.
    if let Ok(result) = tokio::time::timeout(std::time::Duration::from_secs(5), async {
        for id in ids {
            attempt(state, user, &id, true).await?;
        }
        Ok::<_, ApiError>(())
    })
    .await
    {
        result?;
    }
    Ok(jobs(state, user)?.len())
}

fn due(state: &AppState, free: usize) -> Result<Vec<(String, String)>, ApiError> {
    state.db.with_conn(|conn| {
        let mut q = conn.prepare_cached(
            "SELECT user_id,host_id FROM host_jobs
             WHERE org_id=?1 AND phase='stopping' AND lease_until<=?2
             ORDER BY lease_until,host_id LIMIT ?3",
        )?;
        let rows = q.query_map(params![state.org_id, now_ms(), free], |r| {
            Ok((r.get(0)?, r.get(1)?))
        })?;
        Ok(rows.collect::<Result<_, _>>()?)
    })
}

/// Retry persisted stop requests after interrupted HTTP responses, slow
/// deployments or process restarts. Never start a Host on a timer.
pub(crate) async fn run(state: AppState) {
    if state.host_hooks.deprovision.is_none() {
        return std::future::pending().await;
    }
    let mut calls = tokio::task::JoinSet::new();
    let mut interval = tokio::time::interval(std::time::Duration::from_secs(5));
    interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    loop {
        interval.tick().await;
        while let Some(result) = calls.try_join_next() {
            if !matches!(result, Ok(Ok(()))) {
                eprintln!("managed Host retirement check failed");
            }
        }
        let Ok(retries) = due(&state, 8 - calls.len()) else {
            eprintln!("could not read managed Host retirements");
            continue;
        };
        for (user, id) in retries {
            let state = state.clone();
            calls.spawn(async move { attempt(&state, &user, &id, false).await });
        }
    }
}
