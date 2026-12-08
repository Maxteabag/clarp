//! The SQLite log engine: `log.db` in the agent's directory.
//!
//! One table, clustered by position, append-only. The newest page of a conversation is the end
//! of one small file, so reading it costs the same whatever the other agents have written.
//! `synchronous=NORMAL` in WAL mode is corruption-safe across power loss and crash-durable
//! across process restarts, avoiding global filesystem fsync convoys on every small append.

use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use clarp_ports::codec::{CodecSet, CodecTag};
use clarp_ports::kv::{KeyValue, KeyValueEngine, StoreError, Write};
use clarp_ports::log::{AgentLog, Item, Kinds, LogEngine, LogError, NewItem, Seq};
use rusqlite::{Connection, OpenFlags, Params, TransactionBehavior, params};

pub mod client_events;
pub mod commit_health;
pub mod search;
pub mod vacuum;

/// The name of the log file inside an agent's directory.
pub const LOG_FILE: &str = "log.db";

const SCHEMA_VERSION: i64 = 2;

const SCHEMA_V1: &str = "
CREATE TABLE IF NOT EXISTS item(
    seq   INTEGER PRIMARY KEY,
    turn  INTEGER,
    kind  INTEGER NOT NULL,
    ts    INTEGER NOT NULL,
    key   TEXT,
    codec INTEGER NOT NULL,
    body  BLOB NOT NULL
) STRICT;
CREATE INDEX IF NOT EXISTS item_key ON item(key, seq) WHERE key IS NOT NULL;
";

/// Covering secondary and partial indexes added in schema version 2.
/// - `item_kind_seq`: O(log N + K) single-kind reads (e.g. TEAM_EFFECT, MEDIA, SPEECH, ARTIFACT, SPOOL_CURSOR).
/// - `item_rows_seq`: O(log N + K) ordered chat-row pagination (`kind BETWEEN 100 AND 105`) without temp sorts.
/// - `item_conv_seq`: O(log N + K) conversation-range pagination (`kind BETWEEN 100 AND 199`) without temp sorts.
const INDEXES_V2: &str = "
CREATE INDEX IF NOT EXISTS item_kind_seq ON item(kind, seq);
CREATE INDEX IF NOT EXISTS item_rows_seq ON item(seq) WHERE kind BETWEEN 100 AND 105;
CREATE INDEX IF NOT EXISTS item_conv_seq ON item(seq) WHERE kind BETWEEN 100 AND 199;
";

/// Switches a connection to WAL mode only when it is not already in WAL mode, avoiding
/// an unnecessary write lock on warm reopens while ensuring `synchronous=NORMAL` is
/// already active before any WAL header check or recovery runs.
pub(crate) fn ensure_wal_mode(conn: &Connection) -> rusqlite::Result<()> {
    let mode: String = conn.query_row("PRAGMA journal_mode", [], |row| row.get(0))?;
    if !mode.eq_ignore_ascii_case("wal") {
        let _: String = conn.query_row("PRAGMA journal_mode=WAL", [], |row| row.get(0))?;
    }
    Ok(())
}

/// Minimum row count for eager schema v1 -> v2 index creation on `open()`.
/// Smaller idle logs keep `has_v2_indexes = false` at boot (avoiding hundreds of
/// concurrent write/fsync migrations) and lazily upgrade on their first `append()`.
const V2_EAGER_MIGRATE_SEQ: i64 = 2_000;

const SQL_MAX_SEQ: &str = "SELECT COALESCE(MAX(seq), 0) FROM item";
const SQL_INSERT_ITEM: &str =
    "INSERT INTO item(seq, turn, kind, ts, key, codec, body) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)";
const SQL_FIND_KEY: &str = "SELECT seq, turn, kind, ts, key, codec, body FROM item WHERE key = ?1 ORDER BY seq DESC LIMIT 1";
const SQL_KEY_PREFIX_BOUNDED: &str = "SELECT seq, turn, kind, ts, key, codec, body FROM item WHERE key >= ?1 AND key < ?2 AND kind BETWEEN ?3 AND ?4 ORDER BY seq";
const SQL_KEY_PREFIX_OPEN: &str = "SELECT seq, turn, kind, ts, key, codec, body FROM item WHERE key >= ?1 AND kind BETWEEN ?2 AND ?3 ORDER BY seq";

const SQL_AFTER_SINGLE_KIND: &str = "SELECT seq, turn, kind, ts, key, codec, body FROM item WHERE kind = ?2 AND seq > ?1 ORDER BY seq LIMIT ?3";
const SQL_AFTER_ROWS: &str = "SELECT seq, turn, kind, ts, key, codec, body FROM item INDEXED BY item_rows_seq WHERE seq > ?1 AND kind BETWEEN 100 AND 105 ORDER BY seq LIMIT ?2";
const SQL_AFTER_CONV: &str = "SELECT seq, turn, kind, ts, key, codec, body FROM item INDEXED BY item_conv_seq WHERE seq > ?1 AND kind BETWEEN 100 AND 199 ORDER BY seq LIMIT ?2";
const SQL_AFTER_RANGE: &str = "SELECT seq, turn, kind, ts, key, codec, body FROM item WHERE seq > ?1 AND +kind BETWEEN ?2 AND ?3 ORDER BY seq LIMIT ?4";

const SQL_BEFORE_SINGLE_KIND: &str = "SELECT seq, turn, kind, ts, key, codec, body FROM item WHERE kind = ?2 AND seq < ?1 ORDER BY seq DESC LIMIT ?3";
const SQL_BEFORE_ROWS: &str = "SELECT seq, turn, kind, ts, key, codec, body FROM item INDEXED BY item_rows_seq WHERE seq < ?1 AND kind BETWEEN 100 AND 105 ORDER BY seq DESC LIMIT ?2";
const SQL_BEFORE_CONV: &str = "SELECT seq, turn, kind, ts, key, codec, body FROM item INDEXED BY item_conv_seq WHERE seq < ?1 AND kind BETWEEN 100 AND 199 ORDER BY seq DESC LIMIT ?2";
const SQL_BEFORE_RANGE: &str = "SELECT seq, turn, kind, ts, key, codec, body FROM item WHERE seq < ?1 AND +kind BETWEEN ?2 AND ?3 ORDER BY seq DESC LIMIT ?4";

const ROWS_KINDS: Kinds = Kinds::range(100, 105);
const CONV_KINDS: Kinds = Kinds::range(100, 199);

#[derive(Debug, Default, Clone, Copy)]
pub struct SqliteEngine;

impl SqliteEngine {
    pub fn new() -> Self {
        commit_health::start();
        Self
    }
}

fn writer_flags() -> OpenFlags {
    OpenFlags::SQLITE_OPEN_READ_WRITE
        | OpenFlags::SQLITE_OPEN_CREATE
        | OpenFlags::SQLITE_OPEN_NO_MUTEX
}

fn storage(error: rusqlite::Error) -> LogError {
    LogError::Storage(error.to_string())
}

impl LogEngine for SqliteEngine {
    fn name(&self) -> &'static str {
        "sqlite"
    }

    fn open(&self, agent_dir: &Path, codecs: CodecSet) -> Result<Box<dyn AgentLog>, LogError> {
        std::fs::create_dir_all(agent_dir)
            .map_err(|e| LogError::Storage(format!("{}: {e}", agent_dir.display())))?;
        let conn = Connection::open_with_flags(agent_dir.join(LOG_FILE), writer_flags())
            .map_err(storage)?;
        vacuum::apply_wal_writer_pragmas(&conn, vacuum::LOG_CACHE_SIZE_KIB).map_err(storage)?;
        let _ = vacuum::ensure_incremental_auto_vacuum(&conn);
        ensure_wal_mode(&conn).map_err(storage)?;
        let version: i64 = conn
            .query_row("PRAGMA user_version", [], |row| row.get(0))
            .map_err(storage)?;
        let (last_seq, has_v2_indexes) = match version {
            0 => {
                conn.execute_batch(&format!(
                    "{SCHEMA_V1}{INDEXES_V2} PRAGMA user_version={SCHEMA_VERSION};"
                ))
                .map_err(storage)?;
                (0i64, true)
            }
            1 => {
                let last_seq: i64 = conn
                    .query_row(SQL_MAX_SEQ, [], |row| row.get(0))
                    .map_err(storage)?;
                if last_seq >= V2_EAGER_MIGRATE_SEQ {
                    // Use file-backed temp storage for one-time index sorting so large
                    // v1 -> v2 migrations do not inflate glibc thread arenas.
                    conn.execute_batch(&format!(
                        "PRAGMA temp_store=FILE; {INDEXES_V2} PRAGMA user_version={SCHEMA_VERSION}; PRAGMA temp_store=MEMORY; PRAGMA shrink_memory;"
                    ))
                    .map_err(storage)?;
                    (last_seq, true)
                } else {
                    (last_seq, false)
                }
            }
            SCHEMA_VERSION => {
                let last_seq: i64 = conn
                    .query_row(SQL_MAX_SEQ, [], |row| row.get(0))
                    .map_err(storage)?;
                (last_seq, true)
            }
            newer => {
                return Err(LogError::Storage(format!(
                    "{} has schema {newer}, this build reads schema {SCHEMA_VERSION}",
                    agent_dir.join(LOG_FILE).display()
                )));
            }
        };
        Ok(Box::new(SqliteLog {
            conn: Some(conn),
            codecs,
            file: agent_dir.join(LOG_FILE),
            has_v2_indexes,
            read_only: false,
            cached_last_seq: Some(last_seq as Seq),
        }))
    }

    /// A read-only connection that holds one read transaction for as long as it lives, so that
    /// every read through it sees the same commit (issue 935). It sets no pragma and creates no
    /// file: a log that is not there, is not in WAL mode or has another schema is refused, and
    /// its agent is read once its writer has opened it. In WAL mode the writer appends beside
    /// it and is never held by it; only a checkpoint stops short of what it still reads.
    fn read_committed(
        &self,
        agent_dir: &Path,
        codecs: CodecSet,
    ) -> Result<Box<dyn AgentLog>, LogError> {
        let file = agent_dir.join(LOG_FILE);
        if !file.is_file() {
            return Err(LogError::Storage(format!(
                "{} is not there",
                file.display()
            )));
        }
        let conn = Connection::open_with_flags(
            &file,
            OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
        )
        .map_err(storage)?;
        vacuum::apply_reader_pragmas(&conn, vacuum::LOG_CACHE_SIZE_KIB).map_err(storage)?;
        conn.execute_batch("BEGIN DEFERRED").map_err(storage)?;
        // The first read takes the moment every later read of this connection sees;
        // because this snapshot transaction never advances, `last_seq` stays fixed for its lifetime.
        let last_seq: i64 = conn
            .query_row(SQL_MAX_SEQ, [], |row| row.get(0))
            .map_err(storage)?;
        let mode: String = conn
            .query_row("PRAGMA journal_mode", [], |row| row.get(0))
            .map_err(storage)?;
        if !mode.eq_ignore_ascii_case("wal") {
            return Err(LogError::Storage(format!(
                "{} is in {mode} mode: it is read only through its writer",
                file.display()
            )));
        }
        let version: i64 = conn
            .query_row("PRAGMA user_version", [], |row| row.get(0))
            .map_err(storage)?;
        if version != 1 && version != SCHEMA_VERSION {
            return Err(LogError::Storage(format!(
                "{} has schema {version}, this build reads schema {SCHEMA_VERSION}",
                file.display()
            )));
        }
        Ok(Box::new(SqliteLog {
            conn: Some(conn),
            codecs,
            file,
            has_v2_indexes: version >= SCHEMA_VERSION,
            read_only: true,
            cached_last_seq: Some(last_seq as Seq),
        }))
    }
}

struct SqliteLog {
    conn: Option<Connection>,
    codecs: CodecSet,
    /// The log file, for what the journal says of a commit that took long.
    file: PathBuf,
    /// Whether this database has the schema v2 covering and partial indexes.
    has_v2_indexes: bool,
    /// True for read-only snapshot connections opened by `read_committed`.
    read_only: bool,
    /// Cached `MAX(seq)` for the sole writer connection or a frozen read-only snapshot.
    cached_last_seq: Option<Seq>,
}

/// How long an append may take before the journal says what its commit did (issue 848).
const SLOW_APPEND: Duration = Duration::from_secs(2);

impl SqliteLog {
    fn conn(&self) -> Result<&Connection, LogError> {
        self.conn
            .as_ref()
            .ok_or_else(|| LogError::Storage(format!("{} is closed", self.file.display())))
    }

    fn conn_mut(&mut self) -> Result<&mut Connection, LogError> {
        self.conn
            .as_mut()
            .ok_or_else(|| LogError::Storage(format!("{} is closed", self.file.display())))
    }

    /// Decodes a SQLite row by borrowing its raw body blob directly from SQLite's page buffer,
    /// avoiding an intermediate `Vec<u8>` copy before codec decompression.
    fn decode_row(&self, row: &rusqlite::Row<'_>) -> Result<Item, LogError> {
        let seq: i64 = row.get(0).map_err(storage)?;
        let turn: Option<i64> = row.get(1).map_err(storage)?;
        let kind: i64 = row.get(2).map_err(storage)?;
        let ts_ms: i64 = row.get(3).map_err(storage)?;
        let key: Option<String> = row.get(4).map_err(storage)?;
        let codec: i64 = row.get(5).map_err(storage)?;
        let raw = match row.get_ref(6).map_err(storage)? {
            rusqlite::types::ValueRef::Blob(bytes) => bytes,
            other => {
                return Err(LogError::Storage(format!(
                    "item {seq} has non-blob body ({:?})",
                    other.data_type()
                )));
            }
        };
        let tag = CodecTag(
            u16::try_from(codec)
                .map_err(|_| LogError::Storage(format!("item {seq} has codec {codec}")))?,
        );
        Ok(Item {
            seq: seq as Seq,
            turn: turn.map(|turn| turn as u64),
            kind: u16::try_from(kind)
                .map_err(|_| LogError::Storage(format!("item {seq} has kind {kind}")))?,
            ts_ms,
            key,
            body: self.codecs.decode(tag, raw)?,
        })
    }

    fn select(
        &self,
        sql: &str,
        params: impl Params,
        cap_hint: usize,
    ) -> Result<Vec<Item>, LogError> {
        let mut statement = self.conn()?.prepare_cached(sql).map_err(storage)?;
        let mut rows = statement.query(params).map_err(storage)?;
        let mut items = Vec::new();
        while let Some(row) = rows.next().map_err(storage)? {
            if items.is_empty() && cap_hint > 0 {
                items.reserve(cap_hint.min(64));
            }
            items.push(self.decode_row(row)?);
        }
        Ok(items)
    }
    fn select_filtered(
        &self,
        sql: &str,
        params: impl Params,
        need_body: &mut dyn FnMut(Option<&str>) -> bool,
    ) -> Result<(Vec<Item>, usize, Option<Seq>), LogError> {
        let mut statement = self.conn()?.prepare_cached(sql).map_err(storage)?;
        let mut rows = statement.query(params).map_err(storage)?;
        let mut items = Vec::new();
        let mut scanned = 0usize;
        let mut oldest = None;
        while let Some(row) = rows.next().map_err(storage)? {
            let seq: i64 = row.get(0).map_err(storage)?;
            scanned += 1;
            oldest = Some(seq as Seq);
            let key_ref = match row.get_ref(4).map_err(storage)? {
                rusqlite::types::ValueRef::Text(bytes) => std::str::from_utf8(bytes).ok(),
                _ => None,
            };
            if need_body(key_ref) {
                items.push(self.decode_row(row)?);
            }
        }
        Ok((items, scanned, oldest))
    }

    fn upgrade_to_v2(&mut self) -> Result<(), LogError> {
        let conn = self.conn_mut()?;
        conn.execute_batch(&format!(
            "PRAGMA temp_store=FILE; {INDEXES_V2} PRAGMA user_version={SCHEMA_VERSION}; PRAGMA temp_store=MEMORY; PRAGMA shrink_memory;"
        ))
        .map_err(storage)?;
        self.has_v2_indexes = true;
        Ok(())
    }
}

fn as_limit(limit: usize) -> i64 {
    i64::try_from(limit).unwrap_or(i64::MAX)
}

fn as_position(seq: Seq) -> i64 {
    i64::try_from(seq).unwrap_or(i64::MAX)
}

impl AgentLog for SqliteLog {
    fn append(&mut self, items: &[NewItem]) -> Result<Seq, LogError> {
        if items.is_empty() && !self.read_only {
            return self.last_seq();
        }
        if !self.read_only && !self.has_v2_indexes {
            self.upgrade_to_v2()?;
        }
        let began = Instant::now();
        let cached = self.cached_last_seq;
        let codecs = &self.codecs;
        let conn = self
            .conn
            .as_mut()
            .ok_or_else(|| LogError::Storage(format!("{} is closed", self.file.display())))?;
        let transaction = conn.transaction().map_err(storage)?;
        let mut seq: i64 = match cached {
            Some(last) => as_position(last),
            None => transaction
                .prepare_cached(SQL_MAX_SEQ)
                .map_err(storage)?
                .query_row([], |row| row.get(0))
                .map_err(storage)?,
        };
        {
            let mut insert = transaction
                .prepare_cached(SQL_INSERT_ITEM)
                .map_err(storage)?;
            for item in items {
                seq += 1;
                let (tag, stored) = codecs.encode_compact(&item.body)?;
                let turn = item.turn.map(|turn| turn as i64);
                insert
                    .execute(params![
                        seq,
                        turn,
                        i64::from(item.kind),
                        item.ts_ms,
                        item.key,
                        i64::from(tag.0),
                        stored.as_ref()
                    ])
                    .map_err(storage)?;
            }
        }
        let committing = Instant::now();
        transaction.commit().map_err(storage)?;
        if !self.read_only && cached.is_some() {
            self.cached_last_seq = Some(seq as Seq);
        }
        let commit_elapsed = committing.elapsed();
        commit_health::record(commit_elapsed);
        // A commit that took long says how long, and reads nothing more. It never opens the
        // WAL's index (the -shm file) itself: closing any descriptor of a file drops every POSIX
        // lock this process holds on it, SQLite's own included, and another connection then
        // truncates the index under this one's mapping (SIGBUS in walIndexAppend, 25 Nov).
        let took = began.elapsed();
        if took >= SLOW_APPEND {
            eprintln!(
                "clarp-host: an append of {} items to {} took {} ms, its commit {} ms",
                items.len(),
                self.file.display(),
                took.as_millis(),
                commit_elapsed.as_millis(),
            );
        }
        Ok(seq as Seq)
    }

    fn last_seq(&self) -> Result<Seq, LogError> {
        if let Some(seq) = self.cached_last_seq {
            return Ok(seq);
        }
        let seq: i64 = self
            .conn()?
            .prepare_cached(SQL_MAX_SEQ)
            .map_err(storage)?
            .query_row([], |row| row.get(0))
            .map_err(storage)?;
        Ok(seq as Seq)
    }

    fn read_after(&self, after: Seq, kinds: Kinds, limit: usize) -> Result<Vec<Item>, LogError> {
        let cap = limit.min(512);
        if self.has_v2_indexes {
            if kinds.min == kinds.max {
                return self.select(
                    SQL_AFTER_SINGLE_KIND,
                    params![as_position(after), i64::from(kinds.min), as_limit(limit)],
                    cap,
                );
            }
            if kinds == ROWS_KINDS {
                return self.select(
                    SQL_AFTER_ROWS,
                    params![as_position(after), as_limit(limit)],
                    cap,
                );
            }
            if kinds == CONV_KINDS {
                return self.select(
                    SQL_AFTER_CONV,
                    params![as_position(after), as_limit(limit)],
                    cap,
                );
            }
        }
        self.select(
            SQL_AFTER_RANGE,
            params![
                as_position(after),
                i64::from(kinds.min),
                i64::from(kinds.max),
                as_limit(limit)
            ],
            cap,
        )
    }

    fn read_before(&self, before: Seq, kinds: Kinds, limit: usize) -> Result<Vec<Item>, LogError> {
        let cap = limit.min(512);
        // Read newest first without an outer SQLite temp B-tree sort, then reverse in memory.
        let mut items = if self.has_v2_indexes {
            if kinds.min == kinds.max {
                self.select(
                    SQL_BEFORE_SINGLE_KIND,
                    params![as_position(before), i64::from(kinds.min), as_limit(limit)],
                    cap,
                )?
            } else if kinds == ROWS_KINDS {
                self.select(
                    SQL_BEFORE_ROWS,
                    params![as_position(before), as_limit(limit)],
                    cap,
                )?
            } else if kinds == CONV_KINDS {
                self.select(
                    SQL_BEFORE_CONV,
                    params![as_position(before), as_limit(limit)],
                    cap,
                )?
            } else {
                self.select(
                    SQL_BEFORE_RANGE,
                    params![
                        as_position(before),
                        i64::from(kinds.min),
                        i64::from(kinds.max),
                        as_limit(limit)
                    ],
                    cap,
                )?
            }
        } else {
            self.select(
                SQL_BEFORE_RANGE,
                params![
                    as_position(before),
                    i64::from(kinds.min),
                    i64::from(kinds.max),
                    as_limit(limit)
                ],
                cap,
            )?
        };
        items.reverse();
        Ok(items)
    }

    fn read_before_filtered(
        &self,
        before: Seq,
        kind: u16,
        limit: usize,
        need_body: &mut dyn FnMut(Option<&str>) -> bool,
    ) -> Result<(Vec<Item>, usize, Option<Seq>), LogError> {
        if self.has_v2_indexes {
            self.select_filtered(
                SQL_BEFORE_SINGLE_KIND,
                params![as_position(before), i64::from(kind), as_limit(limit)],
                need_body,
            )
        } else {
            self.select_filtered(
                SQL_BEFORE_RANGE,
                params![
                    as_position(before),
                    i64::from(kind),
                    i64::from(kind),
                    as_limit(limit)
                ],
                need_body,
            )
        }
    }

    fn find(&self, key: &str) -> Result<Option<Item>, LogError> {
        let mut statement = self.conn()?.prepare_cached(SQL_FIND_KEY).map_err(storage)?;
        let mut rows = statement.query(params![key]).map_err(storage)?;
        match rows.next().map_err(storage)? {
            Some(row) => Ok(Some(self.decode_row(row)?)),
            None => Ok(None),
        }
    }

    fn with_key_prefix(&self, prefix: &str, kinds: Kinds) -> Result<Vec<Item>, LogError> {
        // The keys that begin with the prefix are one stretch of the key index.
        let (min, max) = (i64::from(kinds.min), i64::from(kinds.max));
        match above(prefix) {
            Some(above) => self.select(SQL_KEY_PREFIX_BOUNDED, params![prefix, above, min, max], 0),
            None => self.select(SQL_KEY_PREFIX_OPEN, params![prefix, min, max], 0),
        }
    }

    fn prune_kind(&mut self, kind: u16, keep_latest: usize) -> Result<usize, LogError> {
        const PRUNE_BATCH_LIMIT: i64 = 50_000;
        if self.read_only || keep_latest == 0 {
            return Ok(0);
        }
        let kind_i64 = i64::from(kind);
        let keep_i64 = i64::try_from(keep_latest).unwrap_or(i64::MAX);
        let conn = self.conn_mut()?;
        let count: i64 = conn
            .prepare_cached("SELECT COUNT(*) FROM item WHERE kind = ?1")
            .map_err(storage)?
            .query_row([kind_i64], |row| row.get(0))
            .map_err(storage)?;
        if count <= keep_i64.saturating_add(64) {
            return Ok(0);
        }
        let tx = conn.transaction().map_err(storage)?;
        let removed = {
            let mut del = tx
                .prepare_cached(
                    "DELETE FROM item WHERE seq IN ( \
                        SELECT seq FROM item WHERE kind = ?1 \
                        AND seq < (SELECT seq FROM item WHERE kind = ?1 ORDER BY seq DESC LIMIT 1 OFFSET ?2) \
                        ORDER BY seq ASC LIMIT ?3 \
                     )",
                )
                .map_err(storage)?;
            del.execute(params![kind_i64, keep_i64 - 1, PRUNE_BATCH_LIMIT])
                .map_err(storage)?
        };
        tx.commit().map_err(storage)?;
        if removed > 0 {
            let _ = reclaim_log_space(conn);
        }
        Ok(removed)
    }

    fn prune_seqs(&mut self, seqs: &[Seq]) -> Result<usize, LogError> {
        if self.read_only || seqs.is_empty() {
            return Ok(0);
        }
        let Some(max_seq) = self.cached_last_seq else {
            return Ok(0);
        };
        let conn = self.conn_mut()?;
        let tx = conn.transaction().map_err(storage)?;
        let mut removed = 0usize;
        {
            let mut del = tx
                .prepare_cached("DELETE FROM item WHERE seq = ?1")
                .map_err(storage)?;
            for &seq in seqs {
                // Never delete the log's newest item so `MAX(seq)` on reopen cannot regress.
                if seq == 0 || seq >= max_seq {
                    continue;
                }
                removed += del.execute([as_position(seq)]).map_err(storage)?;
            }
        }
        tx.commit().map_err(storage)?;
        if removed > 0 {
            let _ = reclaim_log_space(conn);
        }
        Ok(removed)
    }

    fn reclaim_pending_fds(&mut self) -> Result<(), LogError> {
        if self.read_only {
            return Ok(());
        }
        if let Some(conn) = self.conn.as_ref() {
            let _ = vacuum::checkpoint_wal_truncate(conn);
        }
        // Dropping the writer drops SQLite's POSIX inode lock count to 0 so SQLite immediately
        // closes any earlier overlapping read-only descriptor parked in its pending-close list.
        self.conn = None;
        let conn = Connection::open_with_flags(&self.file, writer_flags()).map_err(storage)?;
        vacuum::apply_wal_writer_pragmas(&conn, vacuum::LOG_CACHE_SIZE_KIB).map_err(storage)?;
        ensure_wal_mode(&conn).map_err(storage)?;
        self.conn = Some(conn);
        Ok(())
    }
}

impl Drop for SqliteLog {
    fn drop(&mut self) {
        if !self.read_only
            && let Some(conn) = self.conn.as_ref()
        {
            let _ = vacuum::checkpoint_wal_truncate(conn);
        }
    }
}

fn reclaim_log_space(conn: &Connection) -> (bool, u32) {
    let migrated = vacuum::migrate_legacy_auto_vacuum(conn).unwrap_or(false);
    if migrated {
        return (true, 0);
    }
    let freed = vacuum::drain_incremental_vacuum(conn, vacuum::DEFAULT_INCREMENTAL_VACUUM_PAGES)
        .unwrap_or(0);
    let _ = conn.execute_batch("PRAGMA analysis_limit=400; PRAGMA optimize;");
    let _ = vacuum::checkpoint_wal_truncate(conn);
    (false, freed)
}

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
    for &kind in superseded_kinds {
        let (total, distinct): (i64, i64) = conn
            .query_row(
                "SELECT COUNT(*), COUNT(DISTINCT key) FROM item WHERE kind = ?1 AND key IS NOT NULL",
                [i64::from(kind)],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .map_err(storage)?;
        if total > distinct {
            has_superseded = true;
            break;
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
            .query_row(
                "SELECT COUNT(*), COUNT(DISTINCT key) FROM item WHERE kind = ?1 AND key IS NOT NULL",
                [kind_i64],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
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
            .query_row(SQL_MAX_SEQ, [], |row| row.get(0))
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
                        .query_row(SQL_MAX_SEQ, [], |row| row.get(0))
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

/// The least key above every key that begins with `prefix`: the prefix with its last character
/// one higher, since keys compare byte by byte and UTF-8 keeps the order of the characters.
/// `None` when no key is above them all: the empty prefix, or one of the highest characters.
fn above(prefix: &str) -> Option<String> {
    let mut chars: Vec<char> = prefix.chars().collect();
    while let Some(last) = chars.pop() {
        if let Some(next) = (u32::from(last) + 1..=u32::from(char::MAX)).find_map(char::from_u32) {
            chars.push(next);
            return Some(chars.into_iter().collect());
        }
    }
    None
}

const KV_SCHEMA_VERSION: i64 = 1;

const KV_SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS kv(
    tbl   TEXT NOT NULL,
    key   TEXT NOT NULL,
    value BLOB NOT NULL,
    PRIMARY KEY(tbl, key)
) STRICT, WITHOUT ROWID;
";

/// The fleet's tables in one SQLite file. Durable as the log is: a `put` that returned is on disk.
#[derive(Debug, Default, Clone, Copy)]
pub struct SqliteKeyValue;

impl SqliteKeyValue {
    pub fn new() -> Self {
        Self
    }

    /// Reads and updates an existing fleet store under the same write transaction.
    /// The update is prepared from the store's current rows and is kept all at once.
    pub fn update_existing<T>(
        path: &Path,
        update: impl FnOnce(&dyn KeyValue) -> Result<(Vec<Write>, T), StoreError>,
    ) -> Result<T, StoreError> {
        let tables = existing_tables(path, OpenFlags::SQLITE_OPEN_READ_WRITE)?;
        // On any error, closing this connection rolls the transaction back.
        tables
            .conn
            .execute_batch("PRAGMA synchronous=NORMAL; BEGIN IMMEDIATE;")
            .map_err(failed)?;
        let (writes, result) = update(&tables)?;
        apply_writes(&tables.conn, &writes)?;
        tables.conn.execute_batch("COMMIT;").map_err(failed)?;
        Ok(result)
    }

    /// Read one snapshot of an existing fleet store without permitting row updates.
    pub fn read_existing<T>(
        path: &Path,
        read: impl FnOnce(&dyn KeyValue) -> Result<T, StoreError>,
    ) -> Result<T, StoreError> {
        let tables = existing_tables(path, OpenFlags::SQLITE_OPEN_READ_ONLY)?;
        tables
            .conn
            .execute_batch("PRAGMA query_only=ON; BEGIN;")
            .map_err(failed)?;
        read(&tables)
    }
}

fn kv_cache_size_kib(path: &Path) -> i64 {
    if path.file_name().and_then(|name| name.to_str()) == Some("fleet.db") {
        vacuum::FLEET_CACHE_SIZE_KIB
    } else {
        vacuum::SMALL_DB_CACHE_SIZE_KIB
    }
}

fn existing_tables(path: &Path, mode: OpenFlags) -> Result<SqliteTables, StoreError> {
    let conn = Connection::open_with_flags(path, mode | OpenFlags::SQLITE_OPEN_NO_MUTEX)
        .map_err(failed)?;
    vacuum::apply_reader_pragmas(&conn, kv_cache_size_kib(path)).map_err(failed)?;
    let version: i64 = conn
        .query_row("PRAGMA user_version", [], |row| row.get(0))
        .map_err(failed)?;
    if version != KV_SCHEMA_VERSION {
        return Err(StoreError("unexpected fleet store schema".into()));
    }
    Ok(SqliteTables {
        conn,
        read_only: !mode.contains(OpenFlags::SQLITE_OPEN_READ_WRITE),
    })
}

fn failed(error: rusqlite::Error) -> StoreError {
    StoreError(error.to_string())
}

impl KeyValueEngine for SqliteKeyValue {
    fn name(&self) -> &'static str {
        "sqlite"
    }

    fn open(&self, path: &Path) -> Result<Box<dyn KeyValue>, StoreError> {
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir)
                .map_err(|e| StoreError(format!("{}: {e}", dir.display())))?;
        }
        let conn = Connection::open_with_flags(path, writer_flags()).map_err(failed)?;
        vacuum::apply_wal_writer_pragmas(&conn, kv_cache_size_kib(path)).map_err(failed)?;
        let _ = vacuum::ensure_incremental_auto_vacuum(&conn);
        ensure_wal_mode(&conn).map_err(failed)?;
        let version: i64 = conn
            .query_row("PRAGMA user_version", [], |row| row.get(0))
            .map_err(failed)?;
        match version {
            0 => conn
                .execute_batch(&format!(
                    "{KV_SCHEMA} PRAGMA user_version={KV_SCHEMA_VERSION};"
                ))
                .map_err(failed)?,
            KV_SCHEMA_VERSION => {}
            newer => {
                return Err(StoreError(format!(
                    "{} has schema {newer}, this build reads schema {KV_SCHEMA_VERSION}",
                    path.display()
                )));
            }
        }
        Ok(Box::new(SqliteTables {
            conn,
            read_only: false,
        }))
    }
}

struct SqliteTables {
    conn: Connection,
    read_only: bool,
}

impl Drop for SqliteTables {
    fn drop(&mut self) {
        if !self.read_only {
            let _ = vacuum::checkpoint_wal_truncate(&self.conn);
        }
    }
}

impl KeyValue for SqliteTables {
    fn get(&self, table: &str, key: &str) -> Result<Option<Vec<u8>>, StoreError> {
        let mut statement = self
            .conn
            .prepare_cached("SELECT value FROM kv WHERE tbl = ?1 AND key = ?2")
            .map_err(failed)?;
        let mut rows = statement.query(params![table, key]).map_err(failed)?;
        match rows.next().map_err(failed)? {
            Some(row) => Ok(Some(row.get(0).map_err(failed)?)),
            None => Ok(None),
        }
    }

    fn put(&mut self, table: &str, key: &str, value: &[u8]) -> Result<(), StoreError> {
        self.conn
            .prepare_cached("INSERT INTO kv(tbl, key, value) VALUES (?1, ?2, ?3) ON CONFLICT(tbl, key) DO UPDATE SET value = excluded.value")
            .map_err(failed)?
            .execute(params![table, key, value])
            .map_err(failed)?;
        Ok(())
    }

    fn put_together(&mut self, writes: &[Write]) -> Result<(), StoreError> {
        if writes.is_empty() {
            return Ok(());
        }
        let tx = self.conn.transaction().map_err(failed)?;
        apply_writes(&tx, writes)?;
        tx.commit().map_err(failed)
    }

    fn delete(&mut self, table: &str, key: &str) -> Result<bool, StoreError> {
        let removed = self
            .conn
            .prepare_cached("DELETE FROM kv WHERE tbl = ?1 AND key = ?2")
            .map_err(failed)?
            .execute(params![table, key])
            .map_err(failed)?;
        Ok(removed > 0)
    }

    fn list(&self, table: &str) -> Result<Vec<(String, Vec<u8>)>, StoreError> {
        let mut statement = self
            .conn
            .prepare_cached("SELECT key, value FROM kv WHERE tbl = ?1 ORDER BY key")
            .map_err(failed)?;
        let rows = statement
            .query_map(params![table], |row| Ok((row.get(0)?, row.get(1)?)))
            .map_err(failed)?;
        let mut found = Vec::new();
        for row in rows {
            found.push(row.map_err(failed)?);
        }
        Ok(found)
    }

    fn maintain(&mut self) -> Result<(), StoreError> {
        // Every `kv` query uses the primary key (`tbl, key`) directly, so `PRAGMA optimize`
        // adds random B-tree sampling and fsync without changing any query plan.
        vacuum::maintain_wal_connection(&self.conn, false).map_err(failed)?;
        Ok(())
    }
}

fn apply_writes(conn: &Connection, writes: &[Write]) -> Result<(), StoreError> {
    let mut put = conn
        .prepare_cached("INSERT INTO kv(tbl,key,value) VALUES (?1,?2,?3) ON CONFLICT(tbl,key) DO UPDATE SET value=excluded.value")
        .map_err(failed)?;
    let mut delete = conn
        .prepare_cached("DELETE FROM kv WHERE tbl=?1 AND key=?2")
        .map_err(failed)?;
    for (table, key, value) in writes {
        if let Some(value) = value {
            put.execute(params![table, key, value]).map_err(failed)?;
        } else {
            delete.execute(params![table, key]).map_err(failed)?;
        }
    }
    Ok(())
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use std::sync::atomic::{AtomicU64, Ordering};

    use clarp_codec::standard_set;

    use super::*;

    static COUNTER: AtomicU64 = AtomicU64::new(0);

    struct Scratch(PathBuf);

    impl Scratch {
        fn new(label: &str) -> Self {
            let n = COUNTER.fetch_add(1, Ordering::Relaxed);
            let dir = std::env::temp_dir().join(format!(
                "clarp-log-compact-{label}-{}-{n}",
                std::process::id()
            ));
            let _ = std::fs::remove_dir_all(&dir);
            std::fs::create_dir_all(&dir).unwrap();
            Self(dir)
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
    fn compact_log_prunes_superseded_keys_consolidates_deltas_and_migrates_legacy_db() {
        for initial_user_version in [1_i64, SCHEMA_VERSION] {
            let scratch = Scratch::new(&format!("legacy-v{initial_user_version}"));
            let db_path = scratch.0.join(LOG_FILE);
            let codecs = standard_set("none").unwrap();

            // Seed a legacy auto_vacuum=NONE database with the requested user_version.
            let conn = Connection::open(&db_path).unwrap();
            conn.execute_batch(&format!(
                "PRAGMA auto_vacuum=NONE;
                 PRAGMA journal_mode=WAL;
                 {SCHEMA_V1}
                 {}
                 PRAGMA user_version={initial_user_version};",
                if initial_user_version >= SCHEMA_VERSION {
                    INDEXES_V2
                } else {
                    ""
                }
            ))
            .unwrap();

            let mut seq = 0_i64;
            let mut push = |kind: i64, key: Option<&str>, body: &[u8]| -> i64 {
                seq += 1;
                conn.execute(
                    SQL_INSERT_ITEM,
                    params![seq, Option::<i64>::None, kind, seq * 10, key, 0_i64, body],
                )
                .unwrap();
                seq
            };

            // Conversation rows must stay untouched.
            let msg_seq = push(100, Some("m-1"), b"{\"text\":\"hello\"}");
            let reply_seq = push(101, Some("r-1"), b"{\"text\":\"world\"}");

            // Plan 1 (`g-p1`): 120 bloated deltas ending before max_seq.
            let p1_min_seq = push(400, Some("g-p1"), &vec![b'a'; 4000]);
            for _ in 1..120 {
                push(400, Some("g-p1"), &vec![b'a'; 4000]);
            }

            // Artifacts (`kind = 500`): 60 versions of `a-1` + 1 version of `a-2`.
            for i in 0..60 {
                push(500, Some("a-1"), format!("artifact-v{i}").as_bytes());
            }
            push(500, Some("a-2"), b"artifact-only");

            // Goal ledger (`kind = 800`): 80 superseded counters/tails + 5 unique events & locators.
            for i in 1..=80 {
                push(800, Some("ledger/next"), format!("{i}").as_bytes());
                push(800, Some("ledger/tail/p1"), format!("{i}").as_bytes());
            }
            for i in 1..=5 {
                push(
                    800,
                    Some(&format!("ledger/event/p1/{i}")),
                    format!("ev-{i}").as_bytes(),
                );
                push(
                    800,
                    Some(&format!("ledger/id/{i}")),
                    format!("loc-{i}").as_bytes(),
                );
            }

            // Plan 2 (`g-p2`): 40 bloated deltas ending AT max_seq.
            let p2_min_seq = push(400, Some("g-p2"), &vec![b'b'; 4000]);
            for _ in 1..40 {
                push(400, Some("g-p2"), &vec![b'b'; 4000]);
            }
            let max_seq = seq;
            conn.execute_batch("PRAGMA wal_checkpoint(TRUNCATE);")
                .unwrap();
            let pages_before = pragma(&conn, "page_count");
            let size_before = std::fs::metadata(&db_path).unwrap().len();
            assert_eq!(pragma(&conn, "auto_vacuum"), 0);
            assert_eq!(pragma(&conn, "user_version"), initial_user_version);
            drop(conn);

            let report = compact_log(
                &scratch.0,
                &codecs,
                CompactLogSpec {
                    expected_last_seq: max_seq as Seq,
                    superseded_kinds: &[500, 800],
                    consolidated_kind: Some((400, "g-")),
                },
                |key, touches_max| {
                    Ok(Some(ConsolidatedKeyPayload {
                        consolidated_body: format!("consolidated:{key}").into_bytes(),
                        noop_tail_body: touches_max.then(|| format!("noop:{key}").into_bytes()),
                    }))
                },
            )
            .unwrap();

            assert_eq!(report.superseded_removed, 59 + 79 + 79);
            assert_eq!(report.consolidated_removed, 119 + 38);
            assert!(report.migrated_auto_vacuum);

            let after = Connection::open(&db_path).unwrap();
            assert_eq!(pragma(&after, "auto_vacuum"), 2);
            assert_eq!(
                pragma(&after, "user_version"),
                initial_user_version,
                "compaction must never modify PRAGMA user_version"
            );
            assert_eq!(pragma(&after, "freelist_count"), 0);
            let pages_after = pragma(&after, "page_count");
            let size_after = std::fs::metadata(&db_path).unwrap().len();
            assert!(
                pages_after < pages_before / 3,
                "expected >66% page shrink from {pages_before}, got {pages_after}"
            );
            assert!(
                size_after < size_before / 3,
                "expected >66% file shrink from {size_before} B, got {size_after} B"
            );
            drop(after);

            // Reopen via SqliteEngine and verify exact contents and unchanged last_seq.
            let log = SqliteEngine::new()
                .open(&scratch.0, codecs.clone())
                .unwrap();
            assert_eq!(log.last_seq().unwrap(), max_seq as Seq);
            assert_eq!(
                log.find("m-1").unwrap().map(|i| i.seq),
                Some(msg_seq as Seq)
            );
            assert_eq!(
                log.find("r-1").unwrap().map(|i| i.seq),
                Some(reply_seq as Seq)
            );
            assert_eq!(log.find("a-1").unwrap().unwrap().body, b"artifact-v59");
            assert_eq!(log.find("a-2").unwrap().unwrap().body, b"artifact-only");
            assert_eq!(log.read_after(0, Kinds::only(500), 100).unwrap().len(), 2);

            assert_eq!(log.find("ledger/next").unwrap().unwrap().body, b"80");
            assert_eq!(log.find("ledger/tail/p1").unwrap().unwrap().body, b"80");
            for i in 1..=5 {
                assert_eq!(
                    log.find(&format!("ledger/event/p1/{i}"))
                        .unwrap()
                        .unwrap()
                        .body,
                    format!("ev-{i}").as_bytes()
                );
                assert_eq!(
                    log.find(&format!("ledger/id/{i}")).unwrap().unwrap().body,
                    format!("loc-{i}").as_bytes()
                );
            }

            let goals = log.read_after(0, Kinds::only(400), 100).unwrap();
            assert_eq!(goals.len(), 3);
            assert_eq!(goals[0].seq, p1_min_seq as Seq);
            assert_eq!(goals[0].key.as_deref(), Some("g-p1"));
            assert_eq!(goals[0].body, b"consolidated:g-p1");
            assert_eq!(goals[1].seq, p2_min_seq as Seq);
            assert_eq!(goals[1].key.as_deref(), Some("g-p2"));
            assert_eq!(goals[1].body, b"consolidated:g-p2");
            assert_eq!(goals[2].seq, max_seq as Seq);
            assert_eq!(goals[2].key.as_deref(), Some("g-p2"));
            assert_eq!(goals[2].body, b"noop:g-p2");
            drop(log);

            // Second compaction pass is a complete idempotent no-op.
            let second = compact_log(
                &scratch.0,
                &codecs,
                CompactLogSpec {
                    expected_last_seq: max_seq as Seq,
                    superseded_kinds: &[500, 800],
                    consolidated_kind: Some((400, "g-")),
                },
                |_, _| panic!("second pass must not rebuild already-compacted plans"),
            )
            .unwrap();
            assert_eq!(second, CompactLogReport::default());
        }
    }

    #[test]
    fn compact_log_drains_incremental_vacuum_on_fresh_log_db() {
        let scratch = Scratch::new("fresh-inc");
        let codecs = standard_set("none").unwrap();
        let mut log = SqliteEngine::new()
            .open(&scratch.0, codecs.clone())
            .unwrap();
        let payload = vec![b'x'; 4000];
        let mut batch = Vec::new();
        for _ in 0..160 {
            batch.push(NewItem::new(500, 1, payload.clone()).keyed("a-big"));
        }
        batch.push(NewItem::new(100, 2, b"tail".to_vec()).keyed("m-tail"));
        let last = log.append(&batch).unwrap();
        drop(log);

        let conn = Connection::open(scratch.0.join(LOG_FILE)).unwrap();
        conn.execute_batch("PRAGMA wal_checkpoint(TRUNCATE);")
            .unwrap();
        let pages_before = pragma(&conn, "page_count");
        assert_eq!(pragma(&conn, "auto_vacuum"), 2);
        drop(conn);

        let report = compact_log(
            &scratch.0,
            &codecs,
            CompactLogSpec {
                expected_last_seq: last,
                superseded_kinds: &[500],
                consolidated_kind: None,
            },
            |_, _| Ok(None),
        )
        .unwrap();
        assert_eq!(report.superseded_removed, 159);
        assert!(!report.migrated_auto_vacuum);
        assert!(report.reclaimed_pages >= 100);

        let conn = Connection::open(scratch.0.join(LOG_FILE)).unwrap();
        assert_eq!(pragma(&conn, "user_version"), SCHEMA_VERSION);
        assert!(pragma(&conn, "page_count") < pages_before / 3);
    }

    #[test]
    fn compact_log_skips_when_expected_last_seq_drifted() {
        let scratch = Scratch::new("drifted");
        let codecs = standard_set("none").unwrap();
        let mut log = SqliteEngine::new()
            .open(&scratch.0, codecs.clone())
            .unwrap();
        let last = log
            .append(&[
                NewItem::new(500, 1, b"v1".to_vec()).keyed("a-1"),
                NewItem::new(500, 2, b"v2".to_vec()).keyed("a-1"),
            ])
            .unwrap();
        drop(log);

        let report = compact_log(
            &scratch.0,
            &codecs,
            CompactLogSpec {
                expected_last_seq: last - 1,
                superseded_kinds: &[500],
                consolidated_kind: None,
            },
            |_, _| Ok(None),
        )
        .unwrap();
        assert_eq!(report, CompactLogReport::default());

        let log = SqliteEngine::new().open(&scratch.0, codecs).unwrap();
        assert_eq!(log.read_after(0, Kinds::only(500), 10).unwrap().len(), 2);
    }

    #[test]
    fn sqlite_log_drop_and_compact_truncate_wal_and_kv_uses_bounded_cache_tiers() {
        assert_eq!(
            kv_cache_size_kib(Path::new("/tmp/fleet.db")),
            vacuum::FLEET_CACHE_SIZE_KIB
        );
        assert_eq!(
            kv_cache_size_kib(Path::new("/tmp/gallery.db")),
            vacuum::SMALL_DB_CACHE_SIZE_KIB
        );
        assert_eq!(
            kv_cache_size_kib(Path::new("/tmp/teams.db")),
            vacuum::SMALL_DB_CACHE_SIZE_KIB
        );
        assert_eq!(
            kv_cache_size_kib(Path::new("/tmp/playback-receipts.sqlite")),
            vacuum::SMALL_DB_CACHE_SIZE_KIB
        );

        let scratch = Scratch::new("wal-truncate");
        let codecs = standard_set("none").unwrap();
        let wal_path = scratch.0.join("log.db-wal");

        // 1. Dropping a SqliteLog writer checkpoints & truncates/removes its WAL cleanly.
        let mut log = SqliteEngine::new()
            .open(&scratch.0, codecs.clone())
            .unwrap();
        let payload = vec![b'p'; 4000];
        let batch: Vec<_> = (0..60)
            .map(|i| NewItem::new(100, i + 1, payload.clone()).keyed(format!("m-{i}")))
            .collect();
        let last = log.append(&batch).unwrap();
        let wal_while_open = std::fs::metadata(&wal_path).map_or(0, |m| m.len());
        assert!(
            wal_while_open > 64 * 1024,
            "expected non-empty WAL while writer is open, got {wal_while_open}"
        );
        drop(log);
        let wal_after_drop = std::fs::metadata(&wal_path).map_or(0, |m| m.len());
        assert_eq!(
            wal_after_drop, 0,
            "dropping SqliteLog writer must checkpoint and truncate/remove log.db-wal"
        );

        // 2. compact_log truncates a leftover bloated WAL on a dormant log even with 0 rows pruned.
        {
            let conn = Connection::open(scratch.0.join(LOG_FILE)).unwrap();
            conn.execute_batch("PRAGMA wal_autocheckpoint=0;").unwrap();
            // Pin WAL with a reader while writing so closing writer leaves the bloated WAL on disk.
            let reader = Connection::open_with_flags(
                scratch.0.join(LOG_FILE),
                OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
            )
            .unwrap();
            reader.execute_batch("BEGIN DEFERRED;").unwrap();
            let _: i64 = reader.query_row(SQL_MAX_SEQ, [], |row| row.get(0)).unwrap();
            let tx = conn.unchecked_transaction().unwrap();
            for i in 1..=40_i64 {
                tx.execute(
                    SQL_INSERT_ITEM,
                    params![
                        last as i64 + i,
                        Option::<i64>::None,
                        100_i64,
                        1000 + i,
                        format!("extra-{i}"),
                        0_i64,
                        payload
                    ],
                )
                .unwrap();
            }
            tx.commit().unwrap();
            drop(conn);
            drop(reader);
        }
        let dormant_last = last + 40;
        let wal_before_compact = std::fs::metadata(&wal_path).map_or(0, |m| m.len());
        assert!(
            wal_before_compact > 64 * 1024,
            "expected leftover dormant WAL before compact_log, got {wal_before_compact}"
        );
        let report = compact_log(
            &scratch.0,
            &codecs,
            CompactLogSpec {
                expected_last_seq: dormant_last,
                superseded_kinds: &[],
                consolidated_kind: None,
            },
            |_, _| Ok(None),
        )
        .unwrap();
        assert_eq!(report, CompactLogReport::default());
        assert_eq!(
            std::fs::metadata(&wal_path).map_or(0, |m| m.len()),
            0,
            "compact_log must truncate leftover dormant WAL even when 0 rows were pruned"
        );

        let reopened = SqliteEngine::new().open(&scratch.0, codecs).unwrap();
        assert_eq!(reopened.last_seq().unwrap(), dormant_last);
        assert_eq!(
            reopened.read_after(0, Kinds::only(100), 200).unwrap().len(),
            100
        );
        drop(reopened);

        // 3. SqliteKeyValue::maintain truncates a legacy auto_vacuum=NONE bloated WAL
        //    (such as gallery.db-wal) without altering user_version or losing rows.
        let gallery_path = scratch.0.join("gallery.db");
        let gallery_wal = scratch.0.join("gallery.db-wal");
        {
            let conn = Connection::open(&gallery_path).unwrap();
            conn.execute_batch(&format!(
                "PRAGMA auto_vacuum=NONE;
                 PRAGMA journal_mode=WAL;
                 PRAGMA wal_autocheckpoint=0;
                 {KV_SCHEMA}
                 PRAGMA user_version={KV_SCHEMA_VERSION};"
            ))
            .unwrap();
            let reader = Connection::open_with_flags(
                &gallery_path,
                OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
            )
            .unwrap();
            reader.execute_batch("BEGIN DEFERRED;").unwrap();
            let _: i64 = reader
                .query_row("SELECT count(*) FROM kv", [], |row| row.get(0))
                .unwrap();
            let tx = conn.unchecked_transaction().unwrap();
            for i in 0..80_i64 {
                tx.execute(
                    "INSERT INTO kv(tbl, key, value) VALUES ('media', ?1, ?2)",
                    params![format!("asset-{i:04}"), payload],
                )
                .unwrap();
            }
            tx.commit().unwrap();
            drop(conn);
            drop(reader);
        }
        assert!(
            std::fs::metadata(&gallery_wal).map_or(0, |m| m.len()) > 128 * 1024,
            "expected bloated gallery.db-wal before maintain()"
        );
        let mut kv = SqliteKeyValue::new().open(&gallery_path).unwrap();
        kv.maintain().unwrap();
        assert_eq!(
            std::fs::metadata(&gallery_wal).map_or(0, |m| m.len()),
            0,
            "SqliteKeyValue::maintain() must truncate bloated gallery.db-wal to 0 bytes"
        );
        assert_eq!(kv.list("media").unwrap().len(), 80);
        drop(kv);
        let check_conn = Connection::open(&gallery_path).unwrap();
        assert_eq!(pragma(&check_conn, "user_version"), KV_SCHEMA_VERSION);
        assert_eq!(pragma(&check_conn, "auto_vacuum"), 0);
    }
}
