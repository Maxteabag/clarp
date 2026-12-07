//! Shared SQLite memory-hygiene pragmas, non-blocking WAL truncation checkpoints,
//! `auto_vacuum = INCREMENTAL` setup, one-time legacy freelist migration, and properly
//! drained `PRAGMA incremental_vacuum(N)` reclamation.
//!
//! SQLite yields one `SQLITE_ROW` per freed page for `PRAGMA incremental_vacuum(N)`.
//! `rusqlite::Connection::execute_batch` stops after the first row, reclaiming only 1 page
//! per call; [`drain_incremental_vacuum`] steps the prepared query to `SQLITE_DONE` so all
//! requested pages are actually reclaimed.

use rusqlite::Connection;

/// Bounded WAL journal size limit (2 MiB) applied to Host SQLite WAL connections so
/// `-wal` files never remain bloated indefinitely after write bursts.
pub const WAL_JOURNAL_SIZE_LIMIT_BYTES: i64 = 2 * 1024 * 1024;

/// WAL auto-checkpoint threshold in 4 KiB pages (~2 MiB), aligned with
/// [`WAL_JOURNAL_SIZE_LIMIT_BYTES`] so WAL files checkpoint before growing multi-megabyte.
pub const WAL_AUTOCHECKPOINT_PAGES: i64 = 512;

/// Standard busy timeout (milliseconds) applied to SQLite connections.
pub const BUSY_TIMEOUT_MS: i64 = 5_000;

/// Bounded SQLite page cache size (negative = KiB) for per-agent `log.db` connections (256 KiB).
pub const LOG_CACHE_SIZE_KIB: i64 = -256;

/// Bounded SQLite page cache size (negative = KiB) for small shared Host databases
/// (`gallery.db`, `teams.db`, `playback-receipts.sqlite`, `client-events.sqlite`: 512 KiB).
pub const SMALL_DB_CACHE_SIZE_KIB: i64 = -512;

/// Bounded SQLite page cache size (negative = KiB) for `fleet.db` (1 MiB).
pub const FLEET_CACHE_SIZE_KIB: i64 = -1024;

/// Bounded SQLite page cache size (negative = KiB) for the `search.db` writer (2 MiB;
/// additionally idle-shrunk via `PRAGMA shrink_memory` after write bursts).
pub const SEARCH_WRITER_CACHE_SIZE_KIB: i64 = -2048;

/// Bounded SQLite page cache size (negative = KiB) for pooled `search.db` readers (1 MiB;
/// shrunk via `PRAGMA shrink_memory` when returned to the pool).
pub const SEARCH_READER_CACHE_SIZE_KIB: i64 = -1024;

/// Minimum dead freelist size in bytes for the secondary >=25%-dead legacy migration threshold.
/// Large databases such as `search.db` can hold tens of megabytes of dead freelist pages below
/// the 50% mark; reclaiming them once when switching from `auto_vacuum = NONE` to `INCREMENTAL`
/// returns that disk space without rewriting small healthy databases.
pub const LEGACY_VACUUM_MIN_FREELIST_BYTES: i64 = 4 * 1024 * 1024;

/// Default page budget per bounded [`drain_incremental_vacuum`] pass (~1 MiB at 4 KiB pages).
pub const DEFAULT_INCREMENTAL_VACUUM_PAGES: u32 = 256;

/// Outcome of a SQLite `PRAGMA wal_checkpoint(TRUNCATE)` pass.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct WalCheckpointStats {
    /// `true` if another connection held a lock that prevented full truncation.
    pub busy: bool,
    /// Total frames reported by SQLite in the WAL (`-1` if not in WAL mode).
    pub log_frames: i64,
    /// Frames checkpointed into the main database file (`-1` if not in WAL mode).
    pub checkpointed_frames: i64,
}

/// Applies bounded memory and WAL hygiene pragmas to a read-write WAL connection:
/// - `busy_timeout = 5000`
/// - `synchronous = NORMAL`
/// - `cache_size = cache_size_kib` (negative value in KiB)
/// - `mmap_size = 0`
/// - `temp_store = MEMORY`
/// - `journal_size_limit = 2097152` (2 MiB)
/// - `wal_autocheckpoint = 512` (~2 MiB)
pub fn apply_wal_writer_pragmas(conn: &Connection, cache_size_kib: i64) -> rusqlite::Result<()> {
    conn.execute_batch(&format!(
        "PRAGMA busy_timeout={BUSY_TIMEOUT_MS};
         PRAGMA synchronous=NORMAL;
         PRAGMA cache_size={cache_size_kib};
         PRAGMA mmap_size=0;
         PRAGMA temp_store=MEMORY;
         PRAGMA journal_size_limit={WAL_JOURNAL_SIZE_LIMIT_BYTES};
         PRAGMA wal_autocheckpoint={WAL_AUTOCHECKPOINT_PAGES};"
    ))
}

/// Applies bounded memory pragmas to a read-only or existing-table helper connection:
/// - `busy_timeout = 5000`
/// - `cache_size = cache_size_kib` (negative value in KiB)
/// - `mmap_size = 0`
/// - `temp_store = MEMORY`
pub fn apply_reader_pragmas(conn: &Connection, cache_size_kib: i64) -> rusqlite::Result<()> {
    conn.execute_batch(&format!(
        "PRAGMA busy_timeout={BUSY_TIMEOUT_MS};
         PRAGMA cache_size={cache_size_kib};
         PRAGMA mmap_size=0;
         PRAGMA temp_store=MEMORY;"
    ))
}

/// Releases clean pages from this SQLite connection's pager cache back to the allocator.
pub fn shrink_memory(conn: &Connection) {
    let _ = conn.execute_batch("PRAGMA shrink_memory;");
}

/// Runs a non-blocking `PRAGMA wal_checkpoint(TRUNCATE)` followed by `PRAGMA shrink_memory`.
///
/// Temporarily sets `PRAGMA busy_timeout = 0` while checkpointing so active readers or
/// writers are never stalled: when no conflicting reader holds an older WAL snapshot, SQLite
/// moves all frames into the main DB and truncates the `-wal` file to 0 bytes; when a reader
/// is active, SQLite checkpoints up to that reader's mark and returns immediately with
/// `busy = true`. The connection's prior `busy_timeout` is always restored before returning.
pub fn checkpoint_wal_truncate(conn: &Connection) -> rusqlite::Result<WalCheckpointStats> {
    let prev_timeout: i64 = conn
        .query_row("PRAGMA busy_timeout", [], |row| row.get(0))
        .unwrap_or(BUSY_TIMEOUT_MS);
    let _ = conn.execute_batch("PRAGMA busy_timeout=0;");
    let result = conn.query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |row| {
        Ok(WalCheckpointStats {
            busy: row.get::<_, i64>(0)? != 0,
            log_frames: row.get(1)?,
            checkpointed_frames: row.get(2)?,
        })
    });
    let _ = conn.execute_batch(&format!("PRAGMA busy_timeout={prev_timeout};"));
    shrink_memory(conn);
    result
}

/// Runs bounded SQLite storage and memory maintenance on a WAL writer connection:
/// 1. One-time legacy `auto_vacuum = NONE` -> `INCREMENTAL` migration when dead freelist
///    exceeds threshold (which itself runs `VACUUM`, `wal_checkpoint(TRUNCATE)`, and
///    `shrink_memory`).
/// 2. Otherwise drains up to [`DEFAULT_INCREMENTAL_VACUUM_PAGES`] freelist pages, optionally
///    runs `PRAGMA analysis_limit=400; PRAGMA optimize;` (for multi-index tables), and runs
///    non-blocking [`checkpoint_wal_truncate`] + [`shrink_memory`].
///
/// Never modifies `PRAGMA user_version` and never blocks active readers.
pub fn maintain_wal_connection(conn: &Connection, optimize: bool) -> rusqlite::Result<bool> {
    if migrate_legacy_auto_vacuum(conn)? {
        return Ok(true);
    }
    let _ = drain_incremental_vacuum(conn, DEFAULT_INCREMENTAL_VACUUM_PAGES);
    if optimize {
        let _ = conn.execute_batch("PRAGMA analysis_limit=400; PRAGMA optimize;");
    }
    let _ = checkpoint_wal_truncate(conn);
    Ok(false)
}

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

    #[test]
    fn apply_wal_writer_pragmas_and_checkpoint_wal_truncate_reclaim_wal_without_blocking_readers() {
        let scratch = Scratch::new("wal-hygiene");
        let path = scratch.file("gallery.db");
        let wal_path = scratch.file("gallery.db-wal");

        let conn = Connection::open(&path).unwrap();
        apply_wal_writer_pragmas(&conn, SMALL_DB_CACHE_SIZE_KIB).unwrap();
        ensure_wal_mode(&conn).unwrap();
        assert_eq!(pragma(&conn, "cache_size"), SMALL_DB_CACHE_SIZE_KIB);
        assert_eq!(
            pragma(&conn, "journal_size_limit"),
            WAL_JOURNAL_SIZE_LIMIT_BYTES
        );
        assert_eq!(
            pragma(&conn, "wal_autocheckpoint"),
            WAL_AUTOCHECKPOINT_PAGES
        );
        assert_eq!(pragma(&conn, "mmap_size"), 0);
        assert_eq!(pragma(&conn, "temp_store"), 2);
        assert_eq!(pragma(&conn, "busy_timeout"), BUSY_TIMEOUT_MS);

        conn.execute_batch(
            "PRAGMA user_version=1;
             CREATE TABLE kv(k TEXT PRIMARY KEY, v BLOB NOT NULL);
             PRAGMA wal_autocheckpoint=0;",
        )
        .unwrap();
        let payload = vec![b'w'; 4000];
        let tx = conn.unchecked_transaction().unwrap();
        for i in 0..80_i64 {
            tx.execute(
                "INSERT INTO kv(k, v) VALUES (?1, ?2)",
                params![format!("k-{i:04}"), payload],
            )
            .unwrap();
        }
        tx.commit().unwrap();
        conn.execute_batch(&format!(
            "PRAGMA wal_autocheckpoint={WAL_AUTOCHECKPOINT_PAGES};"
        ))
        .unwrap();

        let wal_before = std::fs::metadata(&wal_path).unwrap().len();
        assert!(
            wal_before > 128 * 1024,
            "expected bloated WAL before checkpoint, got {wal_before} bytes"
        );

        // Hold an active read snapshot on a second connection: checkpoint must return
        // immediately (non-blocking) with busy=true and restore busy_timeout.
        let reader = Connection::open_with_flags(
            &path,
            rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY | rusqlite::OpenFlags::SQLITE_OPEN_NO_MUTEX,
        )
        .unwrap();
        apply_reader_pragmas(&reader, LOG_CACHE_SIZE_KIB).unwrap();
        assert_eq!(pragma(&reader, "cache_size"), LOG_CACHE_SIZE_KIB);
        reader.execute_batch("BEGIN DEFERRED;").unwrap();
        let reader_count: i64 = reader
            .query_row("SELECT count(*) FROM kv", [], |row| row.get(0))
            .unwrap();
        assert_eq!(reader_count, 80);

        let blocked = checkpoint_wal_truncate(&conn).unwrap();
        assert!(
            blocked.busy,
            "checkpoint must report busy while an active read snapshot holds the WAL"
        );
        assert_eq!(
            pragma(&conn, "busy_timeout"),
            BUSY_TIMEOUT_MS,
            "busy_timeout must be restored after non-blocking checkpoint"
        );
        drop(reader);

        // Once the reader finishes, checkpoint_wal_truncate truncates the WAL to 0 bytes
        // without altering user_version or losing rows.
        let flushed = checkpoint_wal_truncate(&conn).unwrap();
        assert!(!flushed.busy);
        assert_eq!(pragma(&conn, "busy_timeout"), BUSY_TIMEOUT_MS);
        assert_eq!(pragma(&conn, "user_version"), 1);
        assert_eq!(
            std::fs::metadata(&wal_path).map_or(0, |m| m.len()),
            0,
            "WAL file must be truncated to 0 bytes"
        );
        let kept: i64 = conn
            .query_row("SELECT count(*) FROM kv", [], |row| row.get(0))
            .unwrap();
        assert_eq!(kept, 80);
    }
}
