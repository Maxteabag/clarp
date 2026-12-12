//! Reserve the entire remaining balance of each applicable hard budget.
//! The upstream price is unknown until settlement. No database lock spans I/O.
use super::{budgets, exhausted, ledger};
use org_core::{now_ms, ApiError, Db};
use rusqlite::{params, Connection};
use std::time::Duration;

pub(crate) struct Reservation {
    db: Db,
    id: String,
}

impl Reservation {
    pub(crate) fn acquire(db: &Db, user: &str, lifetime: Duration) -> Result<Self, ApiError> {
        let id = uuid::Uuid::new_v4().to_string();
        db.write(|conn| {
            let now = now_ms();
            ledger::permitted(conn, user)?;
            conn.execute("DELETE FROM usage_inflight WHERE expires_ms <= ?1", [now])?;
            let accounts = budgets::accounts(conn, user, &budgets::month(conn, now)?)?;
            if accounts.iter().any(budgets::Account::hard_exhausted) || held(conn, user, now)? {
                return Err(exhausted());
            }
            // Include uncapped calls so a newly enabled cap sees pending bills.
            // Allow time for final ledger writes after the transport deadline.
            let expires = now
                .saturating_add(i64::try_from(lifetime.as_millis()).unwrap_or(i64::MAX))
                .saturating_add(60_000);
            conn.execute(
                "INSERT INTO usage_inflight(reservation_id,user_id,expires_ms) VALUES (?1,?2,?3)",
                params![id, user, expires],
            )?;
            Ok(())
        })?;
        Ok(Self { db: db.clone(), id })
    }
}

// Called inside the same immediate transaction as the reservation or direct
// charge. Use current membership, just as the monthly spend projection does.
pub(super) fn held(conn: &Connection, user: &str, now: i64) -> Result<bool, ApiError> {
    Ok(conn.query_row(
        "SELECT EXISTS(
            SELECT 1 FROM usage_budgets b
            JOIN usage_inflight i ON i.user_id=b.user_id
            WHERE b.user_id=?1 AND b.enforcement='hard' AND i.expires_ms>?2
            UNION ALL
            SELECT 1 FROM group_members m
            JOIN usage_budgets b ON b.group_id=m.group_id
            JOIN group_members peer ON peer.group_id=m.group_id
            JOIN usage_inflight i ON i.user_id=peer.user_id
            WHERE m.user_id=?1 AND b.enforcement='hard' AND i.expires_ms>?2
        )",
        params![user, now],
        |row| row.get(0),
    )?)
}

impl Drop for Reservation {
    fn drop(&mut self) {
        // The last call reference survives cancellation and asynchronous billing.
        // A failed cleanup or process crash leaves a conservative expiring hold.
        let release = || {
            self.db.with_conn(|conn| {
                conn.execute(
                    "DELETE FROM usage_inflight WHERE reservation_id=?1",
                    [&self.id],
                )?;
                Ok(())
            })
        };
        // SQLite may wait for another writer. Let the multi-thread runtime
        // replace this worker while preserving release-before-return ordering.
        if tokio::runtime::Handle::try_current().is_ok_and(|handle| {
            handle.runtime_flavor() == tokio::runtime::RuntimeFlavor::MultiThread
        }) {
            let _ = tokio::task::block_in_place(release);
        } else {
            let _ = release();
        }
    }
}
