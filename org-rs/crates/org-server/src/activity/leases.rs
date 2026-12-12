use super::{probe, target, Target};
use org_core::{now_ms, ApiError, AppState};
use rusqlite::{params, Connection, OptionalExtension};
use std::time::Duration;
use tokio::task::JoinSet;

const PERIOD: i64 = 90_000;
const LIFETIME: i64 = 3 * PERIOD;
const MAX_IN_FLIGHT: usize = 32;

pub(super) fn report(
    c: &Connection,
    host: &Target,
    active: bool,
    now: i64,
) -> Result<(), ApiError> {
    if !active {
        c.execute(
            "DELETE FROM host_activity WHERE host_id=?1 AND token_hash=?2",
            params![host.id, host.token_hash],
        )?;
        return Ok(());
    }
    // Frequent reports extend liveness but must never push the next ping back.
    c.execute(
        "INSERT INTO host_activity(host_id, token_hash, revision, due_ms, expires_ms)
         VALUES (?1, ?2, ?3, ?4, ?5)
         ON CONFLICT(host_id) DO UPDATE SET token_hash=excluded.token_hash,
         revision=excluded.revision, expires_ms=excluded.expires_ms,
         due_ms=CASE WHEN expires_ms<=?6 THEN excluded.due_ms ELSE due_ms END,
         failures=CASE WHEN expires_ms<=?6 THEN 0 ELSE failures END",
        params![
            host.id,
            host.token_hash,
            uuid::Uuid::new_v4().to_string(),
            now + PERIOD,
            now + LIFETIME,
            now
        ],
    )?;
    Ok(())
}

struct Claim {
    host: Target,
    revision: String,
    failures: u32,
}

// Claim the due slot before resolving the origin, also across concurrent
// managers. A crash can skip one slot but never makes an old lease immortal.
fn claim(state: &AppState, id: &str, now: i64) -> Result<Option<Claim>, ApiError> {
    state.db.write(|c| {
        let row: Option<(String, String, u32, i64)> = c
            .query_row(
                "SELECT token_hash, revision, failures, expires_ms FROM host_activity
             WHERE host_id=?1 AND due_ms<=?2",
                params![id, now],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
            )
            .optional()?;
        let Some((hash, revision, failures, expires)) = row else {
            return Ok(None);
        };
        if expires > now {
            match target(c, state, id, Some(&hash)) {
                Ok(host) => {
                    c.execute(
                        "UPDATE host_activity SET due_ms=?2 WHERE host_id=?1",
                        params![id, now + PERIOD],
                    )?;
                    return Ok(Some(Claim {
                        host,
                        revision,
                        failures,
                    }));
                }
                Err(e) if e.status.is_server_error() => return Err(e),
                Err(_) => {}
            }
        }
        c.execute("DELETE FROM host_activity WHERE host_id=?1", [id])?;
        Ok(None)
    })
}

pub(super) async fn check(state: AppState, id: String, now: i64) -> Result<(), ApiError> {
    let Some(Claim {
        host,
        revision,
        failures,
    }) = claim(&state, &id, now)?
    else {
        return Ok(());
    };
    let result = probe::read(&state, &host, |c| {
        let current: bool = c.query_row(
            "SELECT EXISTS(SELECT 1 FROM host_activity WHERE host_id=?1 AND revision=?2 AND expires_ms>?3)",
            params![id, revision, now_ms()], |r| r.get(0))?;
        Ok(current && target(c, &state, &id, Some(&host.token_hash))? == host)
    }).await;
    state.db.write(|c| {
        // Never let a delayed idle, failure or success undo a more recent
        // report. Revision is unique even if both writes share a millisecond.
        match result {
            Ok(a) if a.keep_awake => {
                c.execute(
                    "UPDATE host_activity SET failures=0, expires_ms=?3
                           WHERE host_id=?1 AND revision=?2",
                    params![id, revision, now + LIFETIME],
                )?;
            }
            Err(probe::Failure::Retry) if failures < 2 => {
                c.execute(
                    "UPDATE host_activity SET failures=failures+1, due_ms=?3
                           WHERE host_id=?1 AND revision=?2",
                    params![id, revision, now + 30_000 * (i64::from(failures) + 1)],
                )?;
            }
            _ => {
                c.execute(
                    "DELETE FROM host_activity WHERE host_id=?1 AND revision=?2",
                    params![id, revision],
                )?;
            }
        }
        Ok(())
    })
}

pub(super) fn due(state: &AppState, now: i64, limit: usize) -> Result<Vec<String>, ApiError> {
    state.db.with_conn(|c| {
        let mut stmt = c.prepare_cached(
            "SELECT host_id FROM host_activity WHERE due_ms<=?1 ORDER BY due_ms LIMIT ?2",
        )?;
        let rows = stmt.query_map(params![now, limit], |row| row.get(0))?;
        Ok(rows.collect::<Result<_, _>>()?)
    })
}

/// The server owns one loop. Dropping it also cancels outstanding HTTP reads.
pub async fn run(state: AppState) {
    let mut pending = JoinSet::new();
    let mut interval = tokio::time::interval(Duration::from_secs(1));
    interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    loop {
        interval.tick().await;
        while let Some(result) = pending.try_join_next() {
            if !matches!(result, Ok(Ok(()))) {
                eprintln!("managed Host activity check failed");
            }
        }
        let now = now_ms();
        let Ok(ids) = due(&state, now, MAX_IN_FLIGHT - pending.len()) else {
            eprintln!("could not read managed Host activity leases");
            tokio::time::sleep(Duration::from_secs(5)).await;
            continue;
        };
        for id in ids {
            pending.spawn(check(state.clone(), id, now));
        }
    }
}
