//! Read-only inspection and offline compaction for per-agent SQLite `log.db` files.

use std::path::Path;

use clarp_ports::codec::CodecSet;
use clarp_ports::log::{LogError, Seq};
use rusqlite::{Connection, OpenFlags, TransactionBehavior, params};

use crate::{LOG_FILE, SCHEMA_VERSION, SQL_MAX_SEQ, as_position, ensure_wal_mode, storage, vacuum};

/// Consolidated replacement payload for one keyed delta chain (e.g. a `kind::GOAL` plan's
/// `g-<plan_id>` rows collapsed into a single full snapshot at its earliest `seq`).
#[derive(Debug, Clone)]
pub struct ConsolidatedKeyPayload {
    /// Complete consolidated body replacing the earliest row (`min_seq`) of this key.
    pub consolidated_body: Vec<u8>,
    /// Minimal no-op delta body replacing `max_seq` when this key's newest row equals the log's
    /// overall `MAX(seq)`, keeping `last_seq()` unchanged without double-applying state.
    pub noop_tail_body: Option<Vec<u8>>,
}

/// Configuration for [`compact_log`].
#[derive(Debug, Clone, Copy)]
pub struct CompactLogSpec<'a> {
    /// Expected `MAX(seq)` captured while the caller held sole ownership of the log.
    /// If the log has advanced, compaction aborts cleanly without writing.
    pub expected_last_seq: Seq,
    /// Last-write-wins keyed item kinds whose older duplicate rows (`key IS NOT NULL` with a
    /// strictly newer `seq` for the same `(kind, key)`) can be safely pruned.
    pub superseded_kinds: &'a [u16],
    /// Optional `(kind, required_key_prefix)` whose multi-row keyed delta chains can be
    /// atomically consolidated onto each key's earliest `seq` via `build_consolidated`.
    pub consolidated_kind: Option<(u16, &'a str)>,
}

/// Summary of work performed by [`compact_log`].
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct CompactLogReport {
    /// Superseded rows removed from last-write-wins keyed kinds.
    pub superseded_removed: usize,
    /// Historical delta rows removed by key consolidation.
    pub consolidated_removed: usize,
    /// Whether legacy `auto_vacuum = NONE` was migrated to `INCREMENTAL` via one-time `VACUUM`.
    pub migrated_auto_vacuum: bool,
    /// Freelist pages reclaimed via bounded `PRAGMA incremental_vacuum`.
    pub reclaimed_pages: u32,
}

/// Read-only inspection summary of whether a dormant `log.db` has reclaimable space.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct LogCompactionProbe {
    pub last_seq: Seq,
    pub auto_vacuum: i64,
    pub page_count: i64,
    pub freelist_count: i64,
    pub page_size: i64,
    pub wal_bytes: u64,
    pub has_superseded: bool,
    pub has_consolidated: bool,
}

impl LogCompactionProbe {
    /// Returns `true` when [`compact_log`] will prune/consolidate rows, migrate a legacy
    /// `auto_vacuum = NONE` database over its dead-page threshold, reclaim incremental freelist
    /// pages, or truncate a leftover WAL exceeding `bloated_wal_bytes`.
    #[must_use]
    pub fn needs_work(&self, bloated_wal_bytes: u64) -> bool {
        if self.last_seq == 0 {
            return false;
        }
        if self.has_superseded || self.has_consolidated || self.wal_bytes > bloated_wal_bytes {
            return true;
        }
        if self.auto_vacuum == 2 && self.freelist_count > 0 {
            return true;
        }
        if self.auto_vacuum == 0 && self.freelist_count > 0 {
            let freelist_bytes = self.freelist_count.saturating_mul(self.page_size.max(0));
            let over_half = self.freelist_count > self.page_count / 2;
            let over_quarter_large = freelist_bytes >= vacuum::LEGACY_VACUUM_MIN_FREELIST_BYTES
                && self.freelist_count.saturating_mul(4) >= self.page_count;
            return over_half || over_quarter_large;
        }
        false
    }
}

/// Inspects an agent's `log.db` read-only (never creating files, never modifying `user_version`,
/// never waking an actor) to decide whether [`compact_log`] has reclaimable work.
pub fn probe_log_compaction(
    agent_dir: &Path,
    superseded_kinds: &[u16],
    consolidated_kind: Option<(u16, &str)>,
) -> Result<Option<LogCompactionProbe>, LogError> {
    let file = agent_dir.join(LOG_FILE);
    if !file.is_file() {
        return Ok(None);
    }
    let conn = Connection::open_with_flags(
        &file,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )
    .map_err(storage)?;
    vacuum::apply_reader_pragmas(&conn, vacuum::LOG_CACHE_SIZE_KIB).map_err(storage)?;
    let version: i64 = conn
        .query_row("PRAGMA user_version", [], |row| row.get(0))
        .map_err(storage)?;
    if version != 1 && version != SCHEMA_VERSION {
        vacuum::shrink_memory(&conn);
        return Ok(None);
    }
    let last_seq_i64: i64 = conn
        .query_row(SQL_MAX_SEQ, [], |row| row.get(0))
        .map_err(storage)?;
    if last_seq_i64 <= 0 {
        vacuum::shrink_memory(&conn);
        return Ok(None);
    }
    let auto_vacuum: i64 = conn
        .query_row("PRAGMA auto_vacuum", [], |row| row.get(0))
        .map_err(storage)?;
    let page_count: i64 = conn
        .query_row("PRAGMA page_count", [], |row| row.get(0))
        .map_err(storage)?;
    let freelist_count: i64 = conn
        .query_row("PRAGMA freelist_count", [], |row| row.get(0))
        .map_err(storage)?;
    let page_size: i64 = conn
        .query_row("PRAGMA page_size", [], |row| row.get(0))
        .map_err(storage)?;
    let wal_bytes = std::fs::symlink_metadata(agent_dir.join(format!("{LOG_FILE}-wal")))
        .ok()
        .filter(|meta| meta.is_file())
        .map_or(0, |meta| meta.len());

    let mut has_superseded = false;
    if !superseded_kinds.is_empty() {
        let mut count_stmt = conn
            .prepare_cached(
                "SELECT COUNT(*), COUNT(DISTINCT key) FROM item WHERE kind = ?1 AND key IS NOT NULL",
            )
            .map_err(storage)?;
        for &kind in superseded_kinds {
            let (total, distinct): (i64, i64) = count_stmt
                .query_row([i64::from(kind)], |row| Ok((row.get(0)?, row.get(1)?)))
                .map_err(storage)?;
            if total > distinct {
                has_superseded = true;
                break;
            }
        }
    }

    let mut has_consolidated = false;
    if let Some((kind, required_prefix)) = consolidated_kind {
        let kind_i64 = i64::from(kind);
        let null_keys: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM item WHERE kind = ?1 AND key IS NULL",
                [kind_i64],
                |row| row.get(0),
            )
            .map_err(storage)?;
        if null_keys == 0 {
            let mut stmt = conn
                .prepare_cached(
                    "SELECT key, COUNT(*), MAX(seq) FROM item WHERE kind = ?1 GROUP BY key",
                )
                .map_err(storage)?;
            let rows = stmt
                .query_map([kind_i64], |row| {
                    Ok((
                        row.get::<_, String>(0)?,
                        row.get::<_, i64>(1)?,
                        row.get::<_, i64>(2)?,
                    ))
                })
                .map_err(storage)?;
            let mut all_match = true;
            let mut any_chain = false;
            for row in rows {
                let (key, count, key_max) = row.map_err(storage)?;
                if !key.starts_with(required_prefix) {
                    all_match = false;
                    break;
                }
                let touches_max = key_max == last_seq_i64;
                if (!touches_max && count > 1) || (touches_max && count > 2) {
                    any_chain = true;
                }
            }
            has_consolidated = all_match && any_chain;
        }
    }

    vacuum::shrink_memory(&conn);
    Ok(Some(LogCompactionProbe {
        last_seq: last_seq_i64 as Seq,
        auto_vacuum,
        page_count,
        freelist_count,
        page_size,
        wal_bytes,
        has_superseded,
        has_consolidated,
    }))
}

/// Compacts one agent's SQLite `log.db` off-locks when no other writer connection is open:
/// 1. Prunes superseded rows (older `seq` sharing `(kind, key)` where `key IS NOT NULL`) for
///    every kind in `spec.superseded_kinds`, preserving the newest row for every key and never
///    touching unique keys or `MAX(seq)`.
/// 2. Atomically consolidates multi-row delta chains for `spec.consolidated_kind` onto each
///    key's earliest `seq` (`min_seq`, preserving insertion order) and deletes redundant newer rows
///    while never deleting the log's overall `MAX(seq)`.
/// 3. Reclaims freed disk pages via [`vacuum::migrate_legacy_auto_vacuum`] (one-time rewrite when
///    over 50% dead or >=4 MiB & >=25% dead, preserving `PRAGMA user_version`) or bounded
///    [`vacuum::drain_incremental_vacuum`].
///
/// Never modifies `PRAGMA user_version`, never creates missing files, and never changes
/// `MAX(seq)`.
pub fn compact_log<F>(
    agent_dir: &Path,
    codecs: &CodecSet,
    spec: CompactLogSpec<'_>,
    mut build_consolidated: F,
) -> Result<CompactLogReport, LogError>
where
    F: FnMut(&str, bool) -> Result<Option<ConsolidatedKeyPayload>, LogError>,
{
    const MAX_SUPERSEDED_PER_KIND: i64 = 50_000;
    let file = agent_dir.join(LOG_FILE);
    if spec.expected_last_seq == 0 || !file.is_file() {
        return Ok(CompactLogReport::default());
    }
    let expected_i64 = as_position(spec.expected_last_seq);
    let mut conn = Connection::open_with_flags(
        &file,
        OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )
    .map_err(storage)?;
    vacuum::apply_wal_writer_pragmas(&conn, vacuum::LOG_CACHE_SIZE_KIB).map_err(storage)?;
    ensure_wal_mode(&conn).map_err(storage)?;
    let version: i64 = conn
        .query_row("PRAGMA user_version", [], |row| row.get(0))
        .map_err(storage)?;
    if version != 1 && version != SCHEMA_VERSION {
        return Err(LogError::Storage(format!(
            "{} has schema {version}, this build reads schema {SCHEMA_VERSION}",
            file.display()
        )));
    }
    let current_max: i64 = conn
        .query_row(SQL_MAX_SEQ, [], |row| row.get(0))
        .map_err(storage)?;
    if current_max != expected_i64 {
        return Ok(CompactLogReport::default());
    }

    let mut report = CompactLogReport::default();

    for &kind in spec.superseded_kinds {
        let kind_i64 = i64::from(kind);
        let (total, distinct): (i64, i64) = conn
            .prepare_cached(
                "SELECT COUNT(*), COUNT(DISTINCT key) FROM item WHERE kind = ?1 AND key IS NOT NULL",
            )
            .map_err(storage)?
            .query_row([kind_i64], |row| Ok((row.get(0)?, row.get(1)?)))
            .map_err(storage)?;
        if total <= distinct {
            continue;
        }
        let seqs: Vec<i64> = {
            let mut stmt = conn
                .prepare_cached(
                    "SELECT seq FROM ( \
                        SELECT seq, ROW_NUMBER() OVER (PARTITION BY key ORDER BY seq DESC) AS rn \
                        FROM item \
                        WHERE kind = ?1 AND key IS NOT NULL \
                     ) \
                     WHERE rn > 1 AND seq < ?2 \
                     LIMIT ?3",
                )
                .map_err(storage)?;
            let rows = stmt
                .query_map(
                    params![kind_i64, expected_i64, MAX_SUPERSEDED_PER_KIND],
                    |row| row.get(0),
                )
                .map_err(storage)?;
            let mut out = Vec::new();
            for row in rows {
                out.push(row.map_err(storage)?);
            }
            out
        };
        if seqs.is_empty() {
            continue;
        }
        let tx = conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(storage)?;
        let tx_max: i64 = tx
            .prepare_cached(SQL_MAX_SEQ)
            .map_err(storage)?
            .query_row([], |row| row.get(0))
            .map_err(storage)?;
        if tx_max != expected_i64 {
            return Ok(report);
        }
        let mut removed = 0usize;
        {
            let mut del = tx
                .prepare_cached("DELETE FROM item WHERE seq = ?1")
                .map_err(storage)?;
            for seq in seqs {
                if seq > 0 && seq < expected_i64 {
                    removed += del.execute([seq]).map_err(storage)?;
                }
            }
        }
        tx.commit().map_err(storage)?;
        report.superseded_removed += removed;
    }

    if let Some((kind, required_prefix)) = spec.consolidated_kind {
        let kind_i64 = i64::from(kind);
        let null_keys: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM item WHERE kind = ?1 AND key IS NULL",
                [kind_i64],
                |row| row.get(0),
            )
            .map_err(storage)?;
        if null_keys == 0 {
            let groups: Vec<(String, i64, i64, i64)> = {
                let mut stmt = conn
                    .prepare_cached(
                        "SELECT key, COUNT(*), MIN(seq), MAX(seq) \
                         FROM item \
                         WHERE kind = ?1 \
                         GROUP BY key",
                    )
                    .map_err(storage)?;
                let rows = stmt
                    .query_map([kind_i64], |row| {
                        Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?))
                    })
                    .map_err(storage)?;
                let mut out = Vec::new();
                for row in rows {
                    out.push(row.map_err(storage)?);
                }
                out
            };
            let all_match_prefix = groups
                .iter()
                .all(|(key, _, _, _)| key.starts_with(required_prefix));
            if all_match_prefix {
                struct Prepared {
                    key: String,
                    min_seq: i64,
                    max_seq: i64,
                    cons_tag: i64,
                    cons_body: Vec<u8>,
                    noop_tail: Option<(i64, Vec<u8>)>,
                }
                let mut prepared = Vec::new();
                for (key, count, min_seq, key_max) in groups {
                    let touches_max = key_max == expected_i64;
                    let needs_compaction =
                        (!touches_max && count > 1) || (touches_max && count > 2);
                    if !needs_compaction {
                        continue;
                    }
                    let Some(payload) = build_consolidated(&key, touches_max)? else {
                        continue;
                    };
                    let (cons_tag, cons_stored) =
                        codecs.encode_compact(&payload.consolidated_body)?;
                    let noop_tail = if touches_max {
                        let Some(noop_body) = payload.noop_tail_body else {
                            continue;
                        };
                        let (noop_tag, noop_stored) = codecs.encode_compact(&noop_body)?;
                        Some((i64::from(noop_tag.0), noop_stored.into_owned()))
                    } else {
                        None
                    };
                    prepared.push(Prepared {
                        key,
                        min_seq,
                        max_seq: key_max,
                        cons_tag: i64::from(cons_tag.0),
                        cons_body: cons_stored.into_owned(),
                        noop_tail,
                    });
                }
                if !prepared.is_empty() {
                    let tx = conn
                        .transaction_with_behavior(TransactionBehavior::Immediate)
                        .map_err(storage)?;
                    let tx_max: i64 = tx
                        .prepare_cached(SQL_MAX_SEQ)
                        .map_err(storage)?
                        .query_row([], |row| row.get(0))
                        .map_err(storage)?;
                    if tx_max != expected_i64 {
                        return Ok(report);
                    }
                    let mut removed = 0usize;
                    {
                        let mut upd = tx
                            .prepare_cached(
                                "UPDATE item SET codec = ?1, body = ?2 \
                                 WHERE seq = ?3 AND kind = ?4 AND key = ?5",
                            )
                            .map_err(storage)?;
                        let mut del_mid = tx
                            .prepare_cached(
                                "DELETE FROM item \
                                 WHERE kind = ?1 AND key = ?2 AND seq > ?3 AND seq < ?4",
                            )
                            .map_err(storage)?;
                        let mut del_after = tx
                            .prepare_cached(
                                "DELETE FROM item \
                                 WHERE kind = ?1 AND key = ?2 AND seq > ?3",
                            )
                            .map_err(storage)?;
                        for entry in &prepared {
                            let updated = upd
                                .execute(params![
                                    entry.cons_tag,
                                    entry.cons_body.as_slice(),
                                    entry.min_seq,
                                    kind_i64,
                                    entry.key.as_str()
                                ])
                                .map_err(storage)?;
                            if updated != 1 {
                                return Err(LogError::Storage(format!(
                                    "goal compaction expected 1 row at seq {}, updated {updated}",
                                    entry.min_seq
                                )));
                            }
                            if let Some((noop_tag, noop_body)) = &entry.noop_tail {
                                let tail_updated = upd
                                    .execute(params![
                                        *noop_tag,
                                        noop_body.as_slice(),
                                        entry.max_seq,
                                        kind_i64,
                                        entry.key.as_str()
                                    ])
                                    .map_err(storage)?;
                                if tail_updated != 1 {
                                    return Err(LogError::Storage(format!(
                                        "goal compaction expected 1 tail row at seq {}, updated {tail_updated}",
                                        entry.max_seq
                                    )));
                                }
                                removed += del_mid
                                    .execute(params![
                                        kind_i64,
                                        entry.key.as_str(),
                                        entry.min_seq,
                                        entry.max_seq
                                    ])
                                    .map_err(storage)?;
                            } else {
                                removed += del_after
                                    .execute(params![kind_i64, entry.key.as_str(), entry.min_seq])
                                    .map_err(storage)?;
                            }
                        }
                    }
                    tx.commit().map_err(storage)?;
                    report.consolidated_removed += removed;
                }
            }
        }
    }

    let migrated = vacuum::migrate_legacy_auto_vacuum(&conn).map_err(storage)?;
    if migrated {
        report.migrated_auto_vacuum = true;
    } else {
        let freed =
            vacuum::drain_incremental_vacuum(&conn, vacuum::DEFAULT_INCREMENTAL_VACUUM_PAGES)
                .map_err(storage)?;
        report.reclaimed_pages = freed;
        if report.superseded_removed > 0 || report.consolidated_removed > 0 || freed > 0 {
            let _ = conn.execute_batch("PRAGMA analysis_limit=400; PRAGMA optimize;");
        }
        let _ = vacuum::checkpoint_wal_truncate(&conn);
    }
    Ok(report)
}
