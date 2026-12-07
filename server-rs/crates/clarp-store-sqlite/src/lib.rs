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
use rusqlite::{Connection, OpenFlags, Params, params};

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

const LOG_WRITER_PRAGMAS: &str = "
PRAGMA busy_timeout=5000;
PRAGMA synchronous=NORMAL;
PRAGMA cache_size=-256;
PRAGMA mmap_size=0;
PRAGMA temp_store=MEMORY;
PRAGMA journal_size_limit=4194304;
PRAGMA wal_autocheckpoint=2000;
";

const LOG_READER_PRAGMAS: &str = "
PRAGMA busy_timeout=5000;
PRAGMA cache_size=-256;
PRAGMA mmap_size=0;
PRAGMA temp_store=MEMORY;
";

const KV_WRITER_PRAGMAS: &str = "
PRAGMA busy_timeout=5000;
PRAGMA synchronous=NORMAL;
PRAGMA cache_size=-1024;
PRAGMA mmap_size=0;
PRAGMA temp_store=MEMORY;
PRAGMA journal_size_limit=8388608;
PRAGMA wal_autocheckpoint=2000;
";

const LOG_POST_VACUUM_MAINTENANCE_PRAGMAS: &str = "
PRAGMA wal_checkpoint(PASSIVE);
PRAGMA analysis_limit=400;
PRAGMA optimize;
PRAGMA shrink_memory;
";

/// Maintenance batch for the single-index `WITHOUT ROWID` `kv(tbl, key)` store.
/// Every `kv` query uses the primary key directly, so `PRAGMA optimize` adds 1+ second
/// of random B-tree sampling and fsync without changing any query plan.
const KV_POST_VACUUM_MAINTENANCE_PRAGMAS: &str = "
PRAGMA wal_checkpoint(PASSIVE);
PRAGMA shrink_memory;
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

const KV_EXISTING_PRAGMAS: &str = "
PRAGMA busy_timeout=5000;
PRAGMA cache_size=-1024;
PRAGMA mmap_size=0;
PRAGMA temp_store=MEMORY;
";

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
        conn.execute_batch(LOG_WRITER_PRAGMAS).map_err(storage)?;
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
        conn.execute_batch(LOG_READER_PRAGMAS).map_err(storage)?;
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
        const PRUNE_BATCH_LIMIT: i64 = 5_000;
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
            let _ =
                vacuum::drain_incremental_vacuum(conn, vacuum::DEFAULT_INCREMENTAL_VACUUM_PAGES);
            let _ = conn.execute_batch(LOG_POST_VACUUM_MAINTENANCE_PRAGMAS);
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
            let _ =
                vacuum::drain_incremental_vacuum(conn, vacuum::DEFAULT_INCREMENTAL_VACUUM_PAGES);
            let _ = conn.execute_batch(LOG_POST_VACUUM_MAINTENANCE_PRAGMAS);
        }
        Ok(removed)
    }

    fn reclaim_pending_fds(&mut self) -> Result<(), LogError> {
        if self.read_only {
            return Ok(());
        }
        // Dropping the writer drops SQLite's POSIX inode lock count to 0 so SQLite immediately
        // closes any earlier overlapping read-only descriptor parked in its pending-close list.
        self.conn = None;
        let conn = Connection::open_with_flags(&self.file, writer_flags()).map_err(storage)?;
        conn.execute_batch(LOG_WRITER_PRAGMAS).map_err(storage)?;
        ensure_wal_mode(&conn).map_err(storage)?;
        self.conn = Some(conn);
        Ok(())
    }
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

fn existing_tables(path: &Path, mode: OpenFlags) -> Result<SqliteTables, StoreError> {
    let conn = Connection::open_with_flags(path, mode | OpenFlags::SQLITE_OPEN_NO_MUTEX)
        .map_err(failed)?;
    conn.execute_batch(KV_EXISTING_PRAGMAS).map_err(failed)?;
    let version: i64 = conn
        .query_row("PRAGMA user_version", [], |row| row.get(0))
        .map_err(failed)?;
    if version != KV_SCHEMA_VERSION {
        return Err(StoreError("unexpected fleet store schema".into()));
    }
    Ok(SqliteTables { conn })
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
        conn.execute_batch(KV_WRITER_PRAGMAS).map_err(failed)?;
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
        Ok(Box::new(SqliteTables { conn }))
    }
}

struct SqliteTables {
    conn: Connection,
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
        let migrated = vacuum::migrate_legacy_auto_vacuum(&self.conn).map_err(failed)?;
        if !migrated {
            let _ = vacuum::drain_incremental_vacuum(
                &self.conn,
                vacuum::DEFAULT_INCREMENTAL_VACUUM_PAGES,
            );
            self.conn
                .execute_batch(KV_POST_VACUUM_MAINTENANCE_PRAGMAS)
                .map_err(failed)?;
        }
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
