use crate::crypto::{now_ms, sha256_hex};
use crate::error::ApiError;
use rusqlite::{params, Connection, OptionalExtension};
use serde::{Deserialize, Serialize};
use serde_json::Value;

pub const GENESIS_HASH: &str = "0000000000000000000000000000000000000000000000000000000000000000";

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AuditEntry {
    pub seq: i64,
    pub ts_ms: i64,
    pub actor_user_id: Option<String>,
    pub action: String,
    pub resource: String,
    pub outcome: String,
    pub metadata: Value,
    pub prev_hash: String,
    pub entry_hash: String,
}

fn compute_entry_hash(
    prev_hash: &str,
    ts_ms: i64,
    actor_user_id: Option<&str>,
    action: &str,
    resource: &str,
    outcome: &str,
    metadata_str: &str,
) -> String {
    let actor = actor_user_id.unwrap_or("");
    let payload =
        format!("{prev_hash}|{ts_ms}|{actor}|{action}|{resource}|{outcome}|{metadata_str}");
    sha256_hex(payload.as_bytes())
}

pub fn record_audit(
    conn: &Connection,
    actor_user_id: Option<&str>,
    action: &str,
    resource: &str,
    outcome: &str,
    metadata: &Value,
) -> Result<i64, ApiError> {
    // A standalone append must acquire the writer before reading its
    // predecessor. Otherwise an offboarding transaction on a second
    // connection can commit between the SELECT and INSERT, forking the chain.
    let transaction = conn
        .is_autocommit()
        .then(|| {
            rusqlite::Transaction::new_unchecked(conn, rusqlite::TransactionBehavior::Immediate)
        })
        .transpose()?;
    let prev_hash: String = conn
        .query_row(
            "SELECT entry_hash FROM audit_log ORDER BY seq DESC LIMIT 1",
            [],
            |row| row.get(0),
        )
        .optional()?
        .unwrap_or_else(|| GENESIS_HASH.to_string());

    let ts_ms = now_ms();
    let metadata_str = serde_json::to_string(metadata)?;
    let entry_hash = compute_entry_hash(
        &prev_hash,
        ts_ms,
        actor_user_id,
        action,
        resource,
        outcome,
        &metadata_str,
    );

    conn.execute(
        "INSERT INTO audit_log (ts_ms, actor_user_id, action, resource, outcome, metadata_json, prev_hash, entry_hash)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
        params![
            ts_ms,
            actor_user_id,
            action,
            resource,
            outcome,
            metadata_str,
            prev_hash,
            entry_hash
        ],
    )?;
    let seq = conn.last_insert_rowid();
    if let Some(tx) = transaction {
        tx.commit()?;
    }
    Ok(seq)
}

pub fn verify_audit_chain(conn: &Connection) -> Result<(bool, usize), ApiError> {
    let mut stmt = conn.prepare(
        "SELECT ts_ms, actor_user_id, action, resource, outcome, metadata_json, prev_hash, entry_hash
         FROM audit_log ORDER BY seq ASC",
    )?;
    let mut rows = stmt.query([])?;
    let mut expected_prev = GENESIS_HASH.to_string();
    let mut checked = 0usize;

    while let Some(row) = rows.next()? {
        let ts_ms: i64 = row.get(0)?;
        let actor_user_id: Option<String> = row.get(1)?;
        let action: String = row.get(2)?;
        let resource: String = row.get(3)?;
        let outcome: String = row.get(4)?;
        let metadata_str: String = row.get(5)?;
        let prev_hash: String = row.get(6)?;
        let entry_hash: String = row.get(7)?;

        if prev_hash != expected_prev {
            return Ok((false, checked));
        }
        let recomputed = compute_entry_hash(
            &prev_hash,
            ts_ms,
            actor_user_id.as_deref(),
            &action,
            &resource,
            &outcome,
            &metadata_str,
        );
        if recomputed != entry_hash {
            return Ok((false, checked));
        }
        expected_prev = entry_hash;
        checked += 1;
    }

    Ok((true, checked))
}
