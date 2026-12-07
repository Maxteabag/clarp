//! Shared SQLite `auto_vacuum = INCREMENTAL` setup, one-time legacy freelist migration,
//! and properly drained `PRAGMA incremental_vacuum(N)` reclamation.
//!
//! SQLite yields one `SQLITE_ROW` per freed page for `PRAGMA incremental_vacuum(N)`.
//! `rusqlite::Connection::execute_batch` stops after the first row, reclaiming only 1 page
//! per call; [`drain_incremental_vacuum`] steps the prepared query to `SQLITE_DONE` so all
//! requested pages are actually reclaimed.

use rusqlite::Connection;

/// Minimum dead freelist size in bytes for the secondary >=25%-dead legacy migration threshold.
/// Large databases such as `search.db` can hold tens of megabytes of dead freelist pages below
/// the 50% mark; reclaiming them once when switching from `auto_vacuum = NONE` to `INCREMENTAL`
/// returns that disk space without rewriting small healthy databases.
pub const LEGACY_VACUUM_MIN_FREELIST_BYTES: i64 = 4 * 1024 * 1024;

/// Default page budget per bounded [`drain_incremental_vacuum`] pass (~1 MiB at 4 KiB pages).
pub const DEFAULT_INCREMENTAL_VACUUM_PAGES: u32 = 256;

/// Ensures a brand-new empty database enables `PRAGMA auto_vacuum = INCREMENTAL` before
/// its first table is created.
///
/// Must be called before `PRAGMA journal_mode = WAL` on new files so `page_count` is still `0`
/// and no `VACUUM` is needed. If an empty database already wrote its header page (`page_count <= 2`
/// with zero schema entries in `sqlite_master`), switches it via a sub-millisecond `VACUUM`.
/// Never modifies existing non-empty databases or `PRAGMA user_version`.
pub fn ensure_incremental_auto_vacuum(conn: &Connection) -> rusqlite::Result<bool> {
    let auto_vacuum: i64 = conn.query_row("PRAGMA auto_vacuum", [], |row| row.get(0))?;
    if auto_vacuum != 0 {
        return Ok(false);
    }
    let page_count: i64 = conn.query_row("PRAGMA page_count", [], |row| row.get(0))?;
    if page_count == 0 {
        conn.execute_batch("PRAGMA auto_vacuum=INCREMENTAL;")?;
        return Ok(true);
    }
    if page_count <= 2 {
        let objects: i64 =
            conn.query_row("SELECT count(*) FROM sqlite_master", [], |row| row.get(0))?;
        if objects == 0 {
            conn.execute_batch("PRAGMA auto_vacuum=INCREMENTAL; VACUUM;")?;
            return Ok(true);
        }
    }
    Ok(false)
}

/// Switches a legacy `auto_vacuum = NONE` database to `auto_vacuum = INCREMENTAL` via a
/// one-time `VACUUM` + `wal_checkpoint(TRUNCATE)` when its dead freelist exceeds threshold:
/// - Brand-new empty database (`page_count == 0`): enables `INCREMENTAL` with zero `VACUUM`.
/// - Existing `auto_vacuum = NONE` database with `freelist_count > page_count / 2` (>50% dead),
///   OR `freelist_bytes >= 4 MiB && freelist_count * 4 >= page_count` (>=4 MiB and >=25% dead).
///
/// Never modifies `PRAGMA user_version`, keeping rollback 100% safe. Healthy databases under
/// threshold return `Ok(false)` after header-only pragma checks.
pub fn migrate_legacy_auto_vacuum(conn: &Connection) -> rusqlite::Result<bool> {
    let auto_vacuum: i64 = conn.query_row("PRAGMA auto_vacuum", [], |row| row.get(0))?;
    if auto_vacuum != 0 {
        return Ok(false);
    }
    let page_count: i64 = conn.query_row("PRAGMA page_count", [], |row| row.get(0))?;
    if page_count == 0 {
        conn.execute_batch("PRAGMA auto_vacuum=INCREMENTAL;")?;
        return Ok(true);
    }
    let freelist_count: i64 = conn.query_row("PRAGMA freelist_count", [], |row| row.get(0))?;
    if freelist_count <= 0 {
        return Ok(false);
    }
    let page_size: i64 = conn.query_row("PRAGMA page_size", [], |row| row.get(0))?;
    let freelist_bytes = freelist_count.saturating_mul(page_size.max(0));
    let over_half = freelist_count > page_count / 2;
    let over_quarter_large = freelist_bytes >= LEGACY_VACUUM_MIN_FREELIST_BYTES
        && freelist_count.saturating_mul(4) >= page_count;
    if !over_half && !over_quarter_large {
        return Ok(false);
    }
    vacuum_to_incremental(conn)?;
    Ok(true)
}

/// Executes the one-time `PRAGMA auto_vacuum = INCREMENTAL; VACUUM; PRAGMA wal_checkpoint(TRUNCATE);`
/// rewrite using file-backed temp storage so large databases do not inflate glibc arenas.
/// Preserves `PRAGMA user_version` unchanged.
pub(crate) fn vacuum_to_incremental(conn: &Connection) -> rusqlite::Result<()> {
    let vacuum_result = conn.execute_batch(
        "PRAGMA temp_store=FILE;
         PRAGMA auto_vacuum=INCREMENTAL;
         VACUUM;
         PRAGMA wal_checkpoint(TRUNCATE);",
    );
    let _ = conn.execute_batch("PRAGMA temp_store=MEMORY; PRAGMA shrink_memory;");
    vacuum_result
}

/// Steps `PRAGMA incremental_vacuum(pages)` to `SQLITE_DONE` when `auto_vacuum = INCREMENTAL`
/// and freelist pages exist, returning the exact count of reclaimed pages.
///
/// Draining `Statement::query` avoids the `execute_batch` single-step trap that only reclaims
/// one page per call.
pub fn drain_incremental_vacuum(conn: &Connection, pages: u32) -> rusqlite::Result<u32> {
    if pages == 0 {
        return Ok(0);
    }
    let auto_vacuum: i64 = conn.query_row("PRAGMA auto_vacuum", [], |row| row.get(0))?;
    if auto_vacuum != 2 {
        return Ok(0);
    }
    let freelist_count: i64 = conn.query_row("PRAGMA freelist_count", [], |row| row.get(0))?;
    if freelist_count <= 0 {
        return Ok(0);
    }
    let sql = format!("PRAGMA incremental_vacuum({pages})");
    let mut stmt = conn.prepare(&sql)?;
    let mut rows = stmt.query([])?;
    let mut freed: u32 = 0;
    while rows.next()?.is_some() {
        freed = freed.saturating_add(1);
    }
    Ok(freed)
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicU64, Ordering};

    use clarp_ports::kv::KeyValueEngine;
    use rusqlite::{Connection, params};

    use super::*;
    use crate::{SqliteKeyValue, ensure_wal_mode};

    static COUNTER: AtomicU64 = AtomicU64::new(0);

    struct Scratch(PathBuf);

    impl Scratch {
        fn new(label: &str) -> Self {
            let n = COUNTER.fetch_add(1, Ordering::Relaxed);
            let dir = std::env::temp_dir()
                .join(format!("clarp-vacuum-{label}-{}-{n}", std::process::id()));
            let _ = std::fs::remove_dir_all(&dir);
            std::fs::create_dir_all(&dir).unwrap();
            Self(dir)
        }

        fn file(&self, name: &str) -> PathBuf {
            self.0.join(name)
        }
    }

    impl Drop for Scratch {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn pragma(conn: &Connection, name: &str) -> i64 {
        conn.query_row(&format!("PRAGMA {name}"), [], |row| row.get(0))
            .unwrap()
    }

    #[test]
    fn drain_incremental_vacuum_frees_all_requested_pages_not_just_one() {
        let scratch = Scratch::new("drain-all");
        let path = scratch.file("inc.db");
        let conn = Connection::open(&path).unwrap();
        assert!(ensure_incremental_auto_vacuum(&conn).unwrap());
        ensure_wal_mode(&conn).unwrap();
        conn.execute_batch("CREATE TABLE blob_store(id INTEGER PRIMARY KEY, body BLOB NOT NULL);")
            .unwrap();
        let payload = vec![b'a'; 4000];
        let tx = conn.unchecked_transaction().unwrap();
        for id in 0..180_i64 {
            tx.execute(
                "INSERT INTO blob_store(id, body) VALUES (?1, ?2)",
                params![id, payload],
            )
            .unwrap();
        }
        tx.commit().unwrap();
        conn.execute_batch("PRAGMA wal_checkpoint(TRUNCATE);")
            .unwrap();

        conn.execute("DELETE FROM blob_store", []).unwrap();
        let pages_before = pragma(&conn, "page_count");
        let free_before = pragma(&conn, "freelist_count");
        assert!(
            free_before >= 150,
            "expected at least 150 freelist pages, got {free_before}"
        );

        let freed_first = drain_incremental_vacuum(&conn, 64).unwrap();
        assert_eq!(
            freed_first, 64,
            "must free all 64 requested pages rather than stopping after 1"
        );
        let pages_after_first = pragma(&conn, "page_count");
        assert_eq!(pages_before - pages_after_first, 64);

        let freed_rest = drain_incremental_vacuum(&conn, 512).unwrap();
        assert_eq!(i64::from(freed_rest), free_before - 64);
        assert_eq!(pragma(&conn, "freelist_count"), 0);
        assert_eq!(drain_incremental_vacuum(&conn, 256).unwrap(), 0);
    }

    #[test]
    fn migrate_legacy_auto_vacuum_shrinks_over_half_dead_fleet_db_without_changing_user_version() {
        let scratch = Scratch::new("legacy-fleet");
        let path = scratch.file("fleet.db");
        let conn = Connection::open(&path).unwrap();
        conn.execute_batch(
            "PRAGMA auto_vacuum=NONE;
             PRAGMA journal_mode=WAL;
             CREATE TABLE kv(
                 tbl TEXT NOT NULL,
                 key TEXT NOT NULL,
                 value BLOB NOT NULL,
                 PRIMARY KEY(tbl, key)
             ) STRICT, WITHOUT ROWID;
             PRAGMA user_version=1;",
        )
        .unwrap();
        let payload = vec![b'r'; 4000];
        let tx = conn.unchecked_transaction().unwrap();
        for i in 0..200_i64 {
            tx.execute(
                "INSERT INTO kv(tbl, key, value) VALUES ('kept.keeper-receipts', ?1, ?2)",
                params![format!("receipt-{i:04}"), payload],
            )
            .unwrap();
        }
        tx.commit().unwrap();
        conn.execute(
            "DELETE FROM kv WHERE tbl = 'kept.keeper-receipts' AND key >= 'receipt-0005'",
            [],
        )
        .unwrap();
        conn.execute_batch("PRAGMA wal_checkpoint(TRUNCATE);")
            .unwrap();

        let pages_before = pragma(&conn, "page_count");
        let free_before = pragma(&conn, "freelist_count");
        assert_eq!(pragma(&conn, "auto_vacuum"), 0);
        assert_eq!(pragma(&conn, "user_version"), 1);
        assert!(free_before > pages_before / 2);

        assert!(migrate_legacy_auto_vacuum(&conn).unwrap());
        assert_eq!(pragma(&conn, "auto_vacuum"), 2);
        assert_eq!(
            pragma(&conn, "user_version"),
            1,
            "migration must never alter user_version"
        );
        assert_eq!(pragma(&conn, "freelist_count"), 0);
        let pages_after = pragma(&conn, "page_count");
        assert!(
            pages_after < pages_before / 4,
            "expected >75% shrink from {pages_before} pages, got {pages_after}"
        );
        let kept: i64 = conn
            .query_row("SELECT count(*) FROM kv", [], |row| row.get(0))
            .unwrap();
        assert_eq!(kept, 5);
        // Second call is an immediate no-op.
        assert!(!migrate_legacy_auto_vacuum(&conn).unwrap());
    }

    #[test]
    fn migrate_legacy_auto_vacuum_shrinks_large_over_quarter_dead_db() {
        let scratch = Scratch::new("legacy-quarter");
        let path = scratch.file("search-like.db");
        let conn = Connection::open(&path).unwrap();
        conn.execute_batch(
            "PRAGMA auto_vacuum=NONE;
             PRAGMA journal_mode=WAL;
             CREATE TABLE docs(id INTEGER PRIMARY KEY, body BLOB NOT NULL);
             PRAGMA user_version=0;",
        )
        .unwrap();
        // ~14 MiB live across 3,500 pages, then delete ~35% (~5 MiB dead >= 4 MiB & >= 25%, < 50%).
        let payload = vec![b's'; 4000];
        let tx = conn.unchecked_transaction().unwrap();
        for i in 0..3500_i64 {
            tx.execute(
                "INSERT INTO docs(id, body) VALUES (?1, ?2)",
                params![i, payload],
            )
            .unwrap();
        }
        tx.commit().unwrap();
        conn.execute("DELETE FROM docs WHERE id < 1250", [])
            .unwrap();
        conn.execute_batch("PRAGMA wal_checkpoint(TRUNCATE);")
            .unwrap();

        let pages_before = pragma(&conn, "page_count");
        let free_before = pragma(&conn, "freelist_count");
        let page_size = pragma(&conn, "page_size");
        assert!(free_before <= pages_before / 2, "must test the <50% path");
        assert!(free_before * page_size >= LEGACY_VACUUM_MIN_FREELIST_BYTES);
        assert!(free_before * 4 >= pages_before);

        assert!(migrate_legacy_auto_vacuum(&conn).unwrap());
        assert_eq!(pragma(&conn, "auto_vacuum"), 2);
        assert_eq!(pragma(&conn, "user_version"), 0);
        assert_eq!(pragma(&conn, "freelist_count"), 0);
        let pages_after = pragma(&conn, "page_count");
        assert!(
            pages_after < pages_before - 1000,
            "expected >1000 pages reclaimed from {pages_before}, got {pages_after}"
        );
    }

    #[test]
    fn migrate_legacy_auto_vacuum_skips_healthy_db_under_threshold() {
        let scratch = Scratch::new("legacy-healthy");
        let path = scratch.file("healthy.db");
        let conn = Connection::open(&path).unwrap();
        conn.execute_batch(
            "PRAGMA auto_vacuum=NONE;
             PRAGMA journal_mode=WAL;
             CREATE TABLE items(id INTEGER PRIMARY KEY, body BLOB NOT NULL);
             PRAGMA user_version=1;",
        )
        .unwrap();
        let payload = vec![b'h'; 4000];
        let tx = conn.unchecked_transaction().unwrap();
        for i in 0..50_i64 {
            tx.execute(
                "INSERT INTO items(id, body) VALUES (?1, ?2)",
                params![i, payload],
            )
            .unwrap();
        }
        tx.commit().unwrap();
        conn.execute("DELETE FROM items WHERE id < 5", []).unwrap();

        assert!(!migrate_legacy_auto_vacuum(&conn).unwrap());
        assert_eq!(pragma(&conn, "auto_vacuum"), 0);
        assert_eq!(pragma(&conn, "user_version"), 1);
    }

    #[test]
    fn sqlite_kv_enables_incremental_on_new_db_and_migrates_legacy_on_maintain() {
        let scratch = Scratch::new("kv-e2e");

        // 1. Fresh DB opened via SqliteKeyValue gets auto_vacuum=INCREMENTAL from page 0.
        let fresh_path = scratch.file("fresh-fleet.db");
        {
            let mut kv = SqliteKeyValue::new().open(&fresh_path).unwrap();
            let payload = vec![b'z'; 4000];
            let writes: Vec<_> = (0..120)
                .map(|i| ("t".to_string(), format!("k{i:04}"), Some(payload.clone())))
                .collect();
            kv.put_together(&writes).unwrap();
            let deletes: Vec<_> = (0..110)
                .map(|i| ("t".to_string(), format!("k{i:04}"), None))
                .collect();
            kv.put_together(&deletes).unwrap();
            kv.maintain().unwrap();
        }
        let fresh_conn = Connection::open(&fresh_path).unwrap();
        assert_eq!(pragma(&fresh_conn, "auto_vacuum"), 2);
        assert_eq!(pragma(&fresh_conn, "user_version"), 1);
        assert_eq!(pragma(&fresh_conn, "freelist_count"), 0);
        assert!(
            pragma(&fresh_conn, "page_count") < 40,
            "fresh KV maintain must drain incremental_vacuum and shrink pages"
        );
        drop(fresh_conn);

        // 2. Legacy auto_vacuum=0 >50%-dead fleet.db skips VACUUM during open() (fast boot)
        //    and migrates cleanly on maintain() without touching user_version.
        let legacy_path = scratch.file("legacy-fleet.db");
        {
            let conn = Connection::open(&legacy_path).unwrap();
            conn.execute_batch(
                "PRAGMA auto_vacuum=NONE;
                 PRAGMA journal_mode=WAL;
                 CREATE TABLE kv(
                     tbl TEXT NOT NULL,
                     key TEXT NOT NULL,
                     value BLOB NOT NULL,
                     PRIMARY KEY(tbl, key)
                 ) STRICT, WITHOUT ROWID;
                 PRAGMA user_version=1;",
            )
            .unwrap();
            let payload = vec![b'l'; 4000];
            let tx = conn.unchecked_transaction().unwrap();
            for i in 0..160_i64 {
                tx.execute(
                    "INSERT INTO kv(tbl, key, value) VALUES ('kept.keeper-receipts', ?1, ?2)",
                    params![format!("r-{i:04}"), payload],
                )
                .unwrap();
            }
            tx.commit().unwrap();
            conn.execute("DELETE FROM kv WHERE key >= 'r-0005'", [])
                .unwrap();
            conn.execute_batch("PRAGMA wal_checkpoint(TRUNCATE);")
                .unwrap();
        }
        let pages_before = pragma(&Connection::open(&legacy_path).unwrap(), "page_count");
        let mut kv = SqliteKeyValue::new().open(&legacy_path).unwrap();
        // open() must stay off-VACUUM for fast boot.
        assert_eq!(
            pragma(&Connection::open(&legacy_path).unwrap(), "auto_vacuum"),
            0
        );
        kv.maintain().unwrap();
        drop(kv);
        let after_conn = Connection::open(&legacy_path).unwrap();
        assert_eq!(pragma(&after_conn, "auto_vacuum"), 2);
        assert_eq!(pragma(&after_conn, "user_version"), 1);
        assert_eq!(pragma(&after_conn, "freelist_count"), 0);
        assert!(pragma(&after_conn, "page_count") < pages_before / 4);
    }
}
