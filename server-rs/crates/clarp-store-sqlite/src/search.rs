//! The message search index (issue 803): what agents' conversations said, for `GET /search`.
//!
//! A file of its own beside the fleet's (`search.db`), owned by one thread of the Host: nothing
//! an agent writes waits for it. It is derived from the agents' logs and can be thrown away; the
//! Host then builds it again. A row's words and how far its agent has been read are written in
//! one transaction, so after a crash the index stands where its agent's mark says it does.
//! Hence `synchronous=NORMAL`: what a power cut takes back, the next read gives again. A file
//! that will not open, or that SQLite finds damaged, is thrown away and built again.
//!
//! One connection writes ([`SearchIndex`]), on the thread that keeps the index; a search reads
//! on a connection of its own, opened read-only ([`SearchReader`]), so a search never waits for
//! a page being written and never writes.
//!
//! The words are kept in an FTS5 table, folded to lower case and without accents
//! (`unicode61 remove_diacritics 2`: "på" is found by "pa" as by "på"; ø and æ are letters of
//! their own and stay). Every word asked for must be in a row, each as the start of a word, so
//! "møte" finds "møtet" and "Oslo" finds "Oslofjorden".

use std::cmp::Reverse;
use std::collections::{BinaryHeap, HashMap};
use std::fmt;
use std::path::Path;

use rusqlite::{Connection, ErrorCode, OpenFlags, OptionalExtension, params};

const SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS hit (
    id INTEGER PRIMARY KEY,
    agent_id TEXT NOT NULL,
    row_id TEXT NOT NULL,
    role TEXT NOT NULL,
    ts_ms INTEGER NOT NULL,
    revision INTEGER NOT NULL,
    UNIQUE (agent_id, row_id)
) STRICT;
CREATE VIRTUAL TABLE IF NOT EXISTS words USING fts5(
    text, tokenize = 'unicode61 remove_diacritics 2'
);
CREATE TABLE IF NOT EXISTS agent (
    agent_id TEXT PRIMARY KEY,
    revision INTEGER NOT NULL,
    begins_after INTEGER NOT NULL,
    older_than TEXT,
    complete INTEGER NOT NULL
) STRICT;
";

/// SQLite's own files of the index, beside the index's file: what is thrown away with it.
const SIDE_FILES: [&str; 3] = ["-wal", "-shm", "-journal"];

/// A row's id is its time and a number for rows of the same millisecond: `ts_ms * SAME_MS + n`.
/// So the full-text table, whose rows it numbers, holds them in the order of their time, and a
/// search walks its matches newest first and stops at a page's end: it never sorts every row
/// that has a common word (4.4 s for "the" at 300 000 rows when it did, 25 Nov 2026).
const SAME_MS: i64 = 1 << 10;
/// How far past its millisecond a row is numbered when its millisecond is full: one second.
const SPILL: i64 = SAME_MS * 1_000;

/// What marks the start and the end of a match in a snippet as SQLite writes it. Taken out of
/// every text before it is kept, so a text cannot forge a mark.
const OPEN: char = '\u{1}';
const CLOSE: char = '\u{2}';
/// How many words a snippet shows around what matched.
const SNIPPET_WORDS: i64 = 16;
/// The most hits one page has.
pub const MOST: usize = 100;
/// The most places of matches one chat's search gives: the newest this many.
pub const MOST_POSITIONS: usize = 2000;
/// The rows of a chat that match: the chat's rows, among the matches found once. At 330 000
/// rows (`measure_an_index_of_a_large_hosts_size`, 28 Nov 2026, on a build machine others
/// used too) this took 0.4 to 1.4 s for "the", "k" and "ka", in a chat of 475 rows as in one of
/// 30 000, in both runs. Walking every match and keeping the chat's took 0.2 to 1.1 s in one
/// run and 41 s for "k" in the other; a look per row of the chat took 20 s for "the" in a
/// chat of 466 rows.
const MATCHES_IN_CHAT: &str = "SELECT h.row_id, h.revision, h.ts_ms FROM hit h \
     WHERE h.agent_id IN (SELECT value FROM json_each(?2)) \
     AND h.id IN (SELECT rowid FROM words WHERE words MATCH ?1)";

/// Single-chat fast path: uses `sqlite_autoindex_hit_1(agent_id, row_id)` + Bloom filter
/// instead of `json_each` virtual table setup.
const MATCHES_IN_SINGLE_CHAT: &str = "SELECT h.row_id, h.revision, h.ts_ms FROM hit h \
     WHERE h.agent_id = ?2 \
     AND h.id IN (SELECT rowid FROM words WHERE words MATCH ?1)";

/// Covering-index count queries for `Whole::Count`: satisfied from `sqlite_autoindex_hit_1`
/// without fetching `hit` table rows or stepping every match across FFI.
const COUNT_IN_CHAT: &str = "SELECT count(*) FROM hit h \
     WHERE h.agent_id IN (SELECT value FROM json_each(?2)) \
     AND h.id IN (SELECT rowid FROM words WHERE words MATCH ?1)";
const COUNT_IN_SINGLE_CHAT: &str = "SELECT count(*) FROM hit h \
     WHERE h.agent_id = ?2 \
     AND h.id IN (SELECT rowid FROM words WHERE words MATCH ?1)";

/// Page budget reclaimed by `PRAGMA incremental_vacuum` after purging an agent's hits.
const FORGET_VACUUM_PAGES: u32 = 512;
/// Positive FTS5 merge step used during incremental maintenance and agent purges.
/// Positive values only advance already-eligible or in-progress merges; negative values would
/// force-start a brand-new partial merge of large segments on every call and balloon `words_data`.
const FTS_MERGE_STEP_PAGES: i64 = 256;
/// Distinct FTS5 segment threshold above which scheduled deep maintenance runs full `optimize`
/// to collapse fragmented inverted-index levels and tombstones.
const COMPACT_SEGMENT_THRESHOLD: i64 = 4;
/// Freelist page budget drained during scheduled deep compaction (~256 MiB at 4 KiB pages;
/// `drain_incremental_vacuum` stops immediately once `freelist_count == 0`).
const COMPACT_VACUUM_PAGES: u32 = 65_536;

struct HeldHit {
    id: i64,
    role: String,
    ts_ms: i64,
    revision: i64,
}

/// One agent's rows and mark within a batched search-index transaction.
pub type BatchEntry<'a> = (&'a str, &'a [Row], &'a Mark);

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SearchError {
    /// What was asked cannot be searched: no word in it, or a cursor this index never gave.
    Asked(String),
    /// The file underneath failed. The text is for the operator.
    Storage(String),
    /// The file is damaged or is no database: it was thrown away and the index begins anew.
    Broken(String),
}

impl fmt::Display for SearchError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Asked(why) => write!(f, "{why}"),
            Self::Storage(why) => write!(f, "search index failed: {why}"),
            Self::Broken(why) => write!(f, "search index was damaged and begins anew: {why}"),
        }
    }
}

impl std::error::Error for SearchError {}

impl From<rusqlite::Error> for SearchError {
    fn from(error: rusqlite::Error) -> Self {
        let damaged = matches!(
            error.sqlite_error_code(),
            Some(ErrorCode::DatabaseCorrupt | ErrorCode::NotADatabase)
        );
        if damaged {
            Self::Broken(error.to_string())
        } else {
            Self::Storage(error.to_string())
        }
    }
}

/// A row of a conversation as it is kept: the id `/log` gives it, who said it, when, the
/// revision its words are of, and the words.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Row {
    pub row_id: String,
    pub role: String,
    pub ts_ms: i64,
    pub revision: u64,
    pub text: String,
}

/// How far one agent's conversation has been read into the index.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Mark {
    /// Every change up to this revision is in the index: what is newer is read after it.
    pub revision: u64,
    /// Where the conversation began when it was read: a later beginning means it started
    /// again, and what was kept of it before is gone.
    pub begins_after: u64,
    /// The oldest row read so far, from which its older history is read; `None` before the
    /// first page.
    pub older_than: Option<String>,
    /// Its whole history is in the index.
    pub complete: bool,
}

/// One row that matched, its snippet in parts: `(text, matched)`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Hit {
    pub agent_id: String,
    pub row_id: String,
    pub role: String,
    pub ts_ms: i64,
    pub revision: u64,
    pub parts: Vec<(String, bool)>,
}

/// A page of hits, and the cursor of the next where there are more.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Found {
    pub hits: Vec<Hit>,
    pub next: Option<String>,
    /// One of the agents searched is not wholly in the index yet: what is older than what was
    /// read of it may be missing.
    pub partial: bool,
    /// What it tells of all the matches beside its page, as [`Asked::whole`] asked.
    pub whole: Matched,
}

/// All the matches of the agents asked, as much of them as [`Whole`] asked.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub enum Matched {
    /// Not asked, or the index has no tables yet.
    #[default]
    Not,
    /// How many rows match.
    Count(u64),
    /// How many rows match, and where the newest [`MOST_POSITIONS`] of them stand, in chat
    /// order (oldest first).
    Positions { total: u64, newest: Vec<Position> },
}

impl Matched {
    /// How many rows match, where that was counted.
    pub fn total(&self) -> Option<u64> {
        match self {
            Self::Not => None,
            Self::Count(total) | Self::Positions { total, .. } => Some(*total),
        }
    }

    /// More rows match than the positions hold: the older ones are left out.
    pub fn truncated(&self) -> bool {
        match self {
            Self::Positions { total, newest } => {
                *total > u64::try_from(newest.len()).unwrap_or(u64::MAX)
            }
            Self::Not | Self::Count(_) => false,
        }
    }
}

/// Where a matching row stands in its chat: its id, the revision its words are of, its time.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Position {
    pub row_id: String,
    pub revision: u64,
    pub ts_ms: i64,
}

/// What a search tells of all the matches of the agents asked, beside its page: nothing (a
/// search of every chat), how many there are, or how many and where each one stands (a search
/// of one chat, for a bar that steps from match to match in it).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum Whole {
    #[default]
    Not,
    Count,
    Positions,
}

/// What a search asks.
#[derive(Debug, Clone, Copy)]
pub struct Asked<'a> {
    /// The words as the user typed them.
    pub words: &'a str,
    /// The agents whose rows may be found: the reader's, now. None is nothing found.
    pub agents: &'a [String],
    pub limit: usize,
    /// The cursor an earlier page gave.
    pub before: Option<&'a str>,
    /// What it tells of all the matches beside its page.
    pub whole: Whole,
}

/// The index as its one writer has it.
pub struct SearchIndex {
    db: Connection,
    #[cfg(test)]
    path: std::path::PathBuf,
}

impl SearchIndex {
    /// Opens the index at `path`, creating it when it is not there. A file that does not open
    /// as the index is thrown away and made anew: what it held is read again from the logs.
    /// Answers whether it began anew.
    pub fn open(path: &Path) -> Result<(Self, bool), SearchError> {
        match Self::open_once(path) {
            Ok(index) => Ok((index, false)),
            Err(why) => {
                eprintln!("search index: {why}; it is made anew");
                discard(path);
                Ok((Self::open_once(path)?, true))
            }
        }
    }

    fn open_once(path: &Path) -> Result<Self, SearchError> {
        let db = Connection::open_with_flags(
            path,
            OpenFlags::SQLITE_OPEN_READ_WRITE
                | OpenFlags::SQLITE_OPEN_CREATE
                | OpenFlags::SQLITE_OPEN_NO_MUTEX,
        )?;
        crate::vacuum::apply_wal_writer_pragmas(&db, crate::vacuum::SEARCH_WRITER_CACHE_SIZE_KIB)?;
        let _ = crate::vacuum::ensure_incremental_auto_vacuum(&db);
        crate::ensure_wal_mode(&db)?;
        db.execute_batch(SCHEMA)?;
        // A file that is not what this index writes is found here, not at the first search.
        db.query_row("SELECT count(*) FROM agent", [], |row| row.get::<_, i64>(0))?;
        crate::vacuum::shrink_memory(&db);
        private(path);
        Ok(Self {
            db,
            #[cfg(test)]
            path: path.to_path_buf(),
        })
    }

    /// A search as a reader of this index makes it.
    #[cfg(test)]
    fn search(&self, asked: Asked<'_>) -> Result<Found, SearchError> {
        let reader = SearchReader::open(&self.path)?;
        reader
            .ok_or_else(|| SearchError::Storage("no file".into()))?
            .search(asked)
    }

    /// Every agent the index holds anything of, with its mark.
    pub fn marks(&self) -> Result<HashMap<String, Mark>, SearchError> {
        let mut statement = self.db.prepare_cached(
            "SELECT agent_id, revision, begins_after, older_than, complete FROM agent",
        )?;
        let rows = statement.query_map([], |row| {
            Ok((
                row.get::<_, String>(0)?,
                Mark {
                    revision: unsigned(row.get(1)?),
                    begins_after: unsigned(row.get(2)?),
                    older_than: row.get(3)?,
                    complete: row.get::<_, i64>(4)? != 0,
                },
            ))
        })?;
        Ok(rows.collect::<Result<_, _>>()?)
    }

    /// Keeps these rows of an agent, as newer versions of what it held of them, and its new
    /// mark, together. A row whose words are gone leaves the index; an older version than the
    /// one kept changes nothing.
    pub fn apply(&mut self, agent_id: &str, rows: &[Row], mark: &Mark) -> Result<(), SearchError> {
        self.apply_batch(&[(agent_id, rows, mark)])
    }

    /// Commits a batch of agent updates in a single SQLite transaction, skipping FTS5
    /// delete/re-insert when an updated row's indexed text is unchanged.
    pub fn apply_batch(&mut self, batch: &[BatchEntry<'_>]) -> Result<(), SearchError> {
        if batch.is_empty() {
            return Ok(());
        }
        let tx = self.db.transaction()?;
        {
            let mut select_held = tx.prepare_cached(
                "SELECT id, role, ts_ms, revision FROM hit WHERE agent_id = ?1 AND row_id = ?2",
            )?;
            let mut select_word = tx.prepare_cached("SELECT text FROM words WHERE rowid = ?1")?;
            let mut delete_word = tx.prepare_cached("DELETE FROM words WHERE rowid = ?1")?;
            let mut delete_hit = tx.prepare_cached("DELETE FROM hit WHERE id = ?1")?;
            let mut update_hit = tx.prepare_cached(
                "UPDATE hit SET role = ?2, ts_ms = ?3, revision = ?4 WHERE id = ?1",
            )?;
            let mut select_max_id =
                tx.prepare_cached("SELECT max(id) FROM hit WHERE id BETWEEN ?1 AND ?2")?;
            let mut insert_hit = tx.prepare_cached(
                "INSERT INTO hit(id, agent_id, row_id, role, ts_ms, revision) \
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
            )?;
            let mut insert_word =
                tx.prepare_cached("INSERT INTO words(rowid, text) VALUES (?1, ?2)")?;
            let mut upsert_agent = tx.prepare_cached(
                "INSERT INTO agent(agent_id, revision, begins_after, older_than, complete) \
                 VALUES (?1, ?2, ?3, ?4, ?5) \
                 ON CONFLICT(agent_id) DO UPDATE SET revision = ?2, begins_after = ?3, \
                 older_than = ?4, complete = ?5",
            )?;
            for &(agent_id, rows, mark) in batch {
                for row in rows {
                    let held: Option<HeldHit> = select_held
                        .query_row(params![agent_id, row.row_id], |found| {
                            Ok(HeldHit {
                                id: found.get(0)?,
                                role: found.get(1)?,
                                ts_ms: found.get(2)?,
                                revision: found.get(3)?,
                            })
                        })
                        .optional()?;
                    if held
                        .as_ref()
                        .is_some_and(|existing| unsigned(existing.revision) > row.revision)
                    {
                        continue;
                    }
                    let text = kept_text(&row.text);
                    if let Some(existing) = held {
                        if text.trim().is_empty() {
                            delete_word.execute([existing.id])?;
                            delete_hit.execute([existing.id])?;
                            continue;
                        }
                        let existing_text: Option<String> = select_word
                            .query_row([existing.id], |found| found.get(0))
                            .optional()?;
                        let same_text = existing_text.as_deref() == Some(text.as_str());
                        if !same_text {
                            delete_word.execute([existing.id])?;
                            insert_word.execute(params![existing.id, text])?;
                        }
                        if !same_text
                            || existing.role != row.role
                            || existing.ts_ms != row.ts_ms
                            || unsigned(existing.revision) != row.revision
                        {
                            update_hit.execute(params![
                                existing.id,
                                row.role,
                                row.ts_ms,
                                signed(row.revision)
                            ])?;
                        }
                    } else if !text.trim().is_empty() {
                        // The first number of its millisecond that no row has yet; where a thousand
                        // rows share it (a conversation brought whole, stamped with one time), the
                        // next free number within the second after it: such a row is ordered a
                        // little later than its time, and still kept.
                        let first = row.ts_ms.clamp(0, i64::MAX / SPILL - 1) * SAME_MS;
                        let mut id = None;
                        for reach in [SAME_MS, SPILL] {
                            let taken: Option<i64> = select_max_id
                                .query_row(params![first, first + reach - 1], |found| {
                                    found.get(0)
                                })?;
                            let free = taken.map_or(first, |taken| taken + 1);
                            if free < first + reach {
                                id = Some(free);
                                break;
                            }
                        }
                        // A million rows within one second: the rest of them are not kept.
                        let Some(id) = id else {
                            continue;
                        };
                        insert_hit.execute(params![
                            id,
                            agent_id,
                            row.row_id,
                            row.role,
                            row.ts_ms,
                            signed(row.revision)
                        ])?;
                        insert_word.execute(params![id, text])?;
                    }
                }
                upsert_agent.execute(params![
                    agent_id,
                    signed(mark.revision),
                    signed(mark.begins_after),
                    mark.older_than,
                    i64::from(mark.complete)
                ])?;
            }
        }
        tx.commit()?;
        Ok(())
    }

    /// Runs bounded incremental FTS5 merge, incremental vacuum, planner optimize,
    /// non-blocking WAL truncation checkpoint, and releases unused SQLite pager cache memory.
    pub fn maintain(&mut self) -> Result<(), SearchError> {
        // Positive merge count advances only eligible/in-progress FTS5 merges without spawning
        // redundant partial segments.
        let _ = self.db.execute(
            "INSERT INTO words(words, rank) VALUES('merge', ?1)",
            [FTS_MERGE_STEP_PAGES],
        );
        let _ = crate::vacuum::drain_incremental_vacuum(
            &self.db,
            crate::vacuum::DEFAULT_INCREMENTAL_VACUUM_PAGES,
        );
        self.db
            .execute_batch("PRAGMA analysis_limit=400; PRAGMA optimize;")?;
        let _ = crate::vacuum::checkpoint_wal_truncate(&self.db);
        Ok(())
    }

    /// Runs scheduled off-boot / daily compaction on `search.db`:
    /// - When FTS5 `words_data` has fragmented beyond [`COMPACT_SEGMENT_THRESHOLD`] distinct
    ///   segments, runs `INSERT INTO words(words) VALUES('optimize')` to collapse duplicate
    ///   inverted-index segments and tombstones into one compact level; otherwise advances any
    ///   eligible merge with a positive [`FTS_MERGE_STEP_PAGES`] step.
    /// - Drains the resulting SQLite freelist via `PRAGMA incremental_vacuum` so reclaimed pages
    ///   shrink the file on disk immediately.
    /// - Runs `PRAGMA analysis_limit=400; PRAGMA optimize;` and non-blocking
    ///   `PRAGMA wal_checkpoint(TRUNCATE)` + `PRAGMA shrink_memory`.
    ///
    /// Never modifies `PRAGMA user_version` and never drops indexed user rows.
    pub fn compact(&mut self) -> Result<(), SearchError> {
        let fragmented_segments: i64 = self
            .db
            .query_row(
                "SELECT count(*) FROM (SELECT DISTINCT (id >> 32) FROM words_data WHERE id > 10 LIMIT ?1)",
                [COMPACT_SEGMENT_THRESHOLD + 1],
                |row| row.get(0),
            )
            .unwrap_or(0);
        if fragmented_segments > COMPACT_SEGMENT_THRESHOLD {
            self.db
                .execute("INSERT INTO words(words) VALUES('optimize')", [])?;
        } else {
            let _ = self.db.execute(
                "INSERT INTO words(words, rank) VALUES('merge', ?1)",
                [FTS_MERGE_STEP_PAGES],
            );
        }
        let _ = crate::vacuum::drain_incremental_vacuum(&self.db, COMPACT_VACUUM_PAGES);
        self.db
            .execute_batch("PRAGMA analysis_limit=400; PRAGMA optimize;")?;
        let _ = crate::vacuum::checkpoint_wal_truncate(&self.db);
        Ok(())
    }

    /// Migrates a legacy `auto_vacuum = NONE` search index to `auto_vacuum = INCREMENTAL`
    /// when dead freelist pages exceed threshold (>50% dead, or >=4 MiB dead).
    ///
    /// Runs FTS5 `optimize` before the one-time `VACUUM` so deleted FTS5 tombstone segments
    /// collapse and return their pages to disk. Must be called off the boot/HTTP critical path
    /// (on the background `search-index` writer thread). Never modifies `PRAGMA user_version`.
    pub fn migrate_legacy_auto_vacuum(&mut self) -> Result<bool, SearchError> {
        let auto_vacuum: i64 = self
            .db
            .query_row("PRAGMA auto_vacuum", [], |row| row.get(0))?;
        if auto_vacuum != 0 {
            return Ok(false);
        }
        let page_count: i64 = self
            .db
            .query_row("PRAGMA page_count", [], |row| row.get(0))?;
        if page_count == 0 {
            self.db.execute_batch("PRAGMA auto_vacuum=INCREMENTAL;")?;
            return Ok(true);
        }
        let freelist_count: i64 = self
            .db
            .query_row("PRAGMA freelist_count", [], |row| row.get(0))?;
        if freelist_count <= 0 {
            return Ok(false);
        }
        let page_size: i64 = self
            .db
            .query_row("PRAGMA page_size", [], |row| row.get(0))?;
        let freelist_bytes = freelist_count.saturating_mul(page_size.max(0));
        let qualifies = freelist_count > page_count / 2
            || freelist_bytes >= crate::vacuum::LEGACY_VACUUM_MIN_FREELIST_BYTES;
        if !qualifies {
            return Ok(false);
        }
        // Collapse deleted FTS5 postings and tombstones before VACUUM so both words_data
        // and sparse words_content B-tree pages compact back to disk.
        self.db
            .execute("INSERT INTO words(words) VALUES('optimize')", [])?;
        crate::vacuum::vacuum_to_incremental(&self.db)?;
        Ok(true)
    }

    /// Releases clean pages from this connection's SQLite pager cache back to the allocator.
    pub fn shrink_memory(&self) {
        crate::vacuum::shrink_memory(&self.db);
    }

    /// Takes everything of an agent out of the index: it was removed, moved away, or its
    /// conversation began again. Reclaims freed FTS5 segments and pages incrementally.
    pub fn forget(&mut self, agent_id: &str) -> Result<(), SearchError> {
        let tx = self.db.transaction()?;
        tx.prepare_cached(
            "DELETE FROM words WHERE rowid IN (SELECT id FROM hit WHERE agent_id = ?1)",
        )?
        .execute([agent_id])?;
        let removed_hits = tx
            .prepare_cached("DELETE FROM hit WHERE agent_id = ?1")?
            .execute([agent_id])?;
        tx.prepare_cached("DELETE FROM agent WHERE agent_id = ?1")?
            .execute([agent_id])?;
        tx.commit()?;
        if removed_hits > 0 {
            // Positive merge count advances only eligible/in-progress FTS5 merges. A negative
            // count would force-start a brand-new partial merge of the lowest level on every
            // forget, piling up duplicate inverted-index segments.
            let _ = self.db.execute(
                "INSERT INTO words(words, rank) VALUES('merge', ?1)",
                [FTS_MERGE_STEP_PAGES],
            );
            let _ = crate::vacuum::drain_incremental_vacuum(&self.db, FORGET_VACUUM_PAGES);
            let _ = crate::vacuum::checkpoint_wal_truncate(&self.db);
        }
        Ok(())
    }
}

/// A search's own connection to the index, read-only.
pub struct SearchReader {
    db: Connection,
    /// Set once `hit`, `words`, and `agent` are observed on this reader so pooled searches skip
    /// scanning `sqlite_master` on every query.
    tables_ready: std::cell::Cell<bool>,
}

impl SearchReader {
    /// Opens the index at `path` to read; `None` while its writer has not made it yet (no file,
    /// or one SQLite cannot open yet).
    pub fn open(path: &Path) -> Result<Option<Self>, SearchError> {
        if !path.exists() {
            return Ok(None);
        }
        let flags = OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX;
        let db = match Connection::open_with_flags(path, flags) {
            Ok(db) => db,
            Err(error) if error.sqlite_error_code() == Some(ErrorCode::CannotOpen) => {
                return Ok(None);
            }
            Err(error) => return Err(error.into()),
        };
        crate::vacuum::apply_reader_pragmas(&db, crate::vacuum::SEARCH_READER_CACHE_SIZE_KIB)?;
        db.execute_batch("PRAGMA query_only=ON;")?;
        Ok(Some(Self {
            db,
            tables_ready: std::cell::Cell::new(false),
        }))
    }

    /// Releases clean pages from this reader's SQLite pager cache back to the allocator while
    /// keeping the connection and prepared statement cache warm.
    pub fn shrink_memory(&self) {
        crate::vacuum::shrink_memory(&self.db);
    }

    /// The rows of these agents that have every word asked, newest first. An index whose
    /// writer has not made its tables yet (just after the Host started, or after it was thrown
    /// away) has nothing yet, and everything to come: it answers no hits and `partial`, never
    /// an error (26 Nov 2026: a search in that moment answered "no such table: words").
    pub fn search(&self, asked: Asked<'_>) -> Result<Found, SearchError> {
        let query = fts_query(asked.words)
            .ok_or_else(|| SearchError::Asked("nothing to search for in q".to_string()))?;
        let before = asked.before.map(cursor).transpose()?;
        match self.found(&query, before, asked) {
            Err(SearchError::Storage(why)) if why.contains("no such table") => Ok(not_yet()),
            found => found,
        }
    }

    fn found(
        &self,
        query: &str,
        before: Option<i64>,
        asked: Asked<'_>,
    ) -> Result<Found, SearchError> {
        let limit = asked.limit.clamp(1, MOST);
        let single = match asked.agents {
            [only] => Some(only.as_str()),
            _ => None,
        };
        let agents = if single.is_some() {
            String::new()
        } else {
            json_list(asked.agents)
        };
        let tx = self.db.unchecked_transaction()?;
        if !self.tables_ready.get() {
            // In the same snapshot as what follows: the tables are there, or nothing is yet.
            let tables: i64 = tx
                .prepare_cached(
                    "SELECT count(*) FROM sqlite_master WHERE type = 'table' \
                     AND name IN ('hit', 'words', 'agent')",
                )?
                .query_row([], |row| row.get(0))?;
            if tables < 3 {
                return Ok(not_yet());
            }
            self.tables_ready.set(true);
        }
        let mut hits = Vec::new();
        {
            let sql = if single.is_some() {
                "SELECT h.id, h.agent_id, h.row_id, h.role, h.ts_ms, h.revision, \
                 snippet(words, 0, char(1), char(2), '…', ?2) \
                 FROM words CROSS JOIN hit h ON h.id = words.rowid \
                 WHERE words MATCH ?1 AND words.rowid < ?3 \
                 AND h.agent_id = ?4 \
                 ORDER BY words.rowid DESC LIMIT ?5"
            } else {
                "SELECT h.id, h.agent_id, h.row_id, h.role, h.ts_ms, h.revision, \
                 snippet(words, 0, char(1), char(2), '…', ?2) \
                 FROM words CROSS JOIN hit h ON h.id = words.rowid \
                 WHERE words MATCH ?1 AND words.rowid < ?3 \
                 AND h.agent_id IN (SELECT value FROM json_each(?4)) \
                 ORDER BY words.rowid DESC LIMIT ?5"
            };
            let filter_param = single.unwrap_or(agents.as_str());
            let mut statement = tx.prepare_cached(sql)?;
            let rows = statement.query_map(
                params![
                    query,
                    SNIPPET_WORDS,
                    before.unwrap_or(i64::MAX),
                    filter_param,
                    i64::try_from(limit + 1).unwrap_or(i64::MAX),
                ],
                |row| {
                    Ok((
                        row.get::<_, i64>(0)?,
                        Hit {
                            agent_id: row.get(1)?,
                            row_id: row.get(2)?,
                            role: row.get(3)?,
                            ts_ms: row.get(4)?,
                            revision: unsigned(row.get(5)?),
                            parts: parts(&row.get::<_, String>(6)?),
                        },
                    ))
                },
            )?;
            for row in rows {
                hits.push(row?);
            }
        }
        // Read in the same snapshot as the hits.
        let behind: i64 = if let Some(only) = single {
            let complete: Option<i64> = tx
                .prepare_cached("SELECT complete FROM agent WHERE agent_id = ?1")?
                .query_row([only], |row| row.get(0))
                .optional()?;
            i64::from(complete != Some(1))
        } else {
            tx.prepare_cached(
                "SELECT count(*) FROM json_each(?1) a LEFT JOIN agent m ON m.agent_id = a.value \
                 WHERE m.complete IS NOT 1",
            )?
            .query_row([&agents], |row| row.get(0))?
        };
        let whole = whole(&tx, query, single, &agents, asked.whole)?;
        tx.finish()?;
        let more = hits.len() > limit;
        hits.truncate(limit);
        let next = more
            .then(|| hits.last().map(|(id, _)| id.to_string()))
            .flatten();
        Ok(Found {
            hits: hits.into_iter().map(|(_, hit)| hit).collect(),
            next,
            partial: behind > 0,
            whole,
        })
    }
}

/// How many rows of these agents match, and where the newest [`MOST_POSITIONS`] of them stand,
/// as [`Whole`] asks; in the snapshot the page was read in, and in one walk over the matches.
///
/// Chat order is the rows' time as `/log` shows it, and of rows of one millisecond their
/// revision. `/log` writes rows as they happen, so that is its order; a conversation brought
/// whole, stamped with one time, was written in its order too. The index's own numbering is
/// not enough: history is read into it newest page first, so of one millisecond it numbers
/// the older rows last. So the newest are chosen in chat order too, not by that numbering: a
/// conversation of more than [`MOST_POSITIONS`] rows of one millisecond keeps its newest.
fn whole(
    tx: &rusqlite::Transaction<'_>,
    query: &str,
    single: Option<&str>,
    agents: &str,
    whole: Whole,
) -> Result<Matched, SearchError> {
    let keep = match whole {
        Whole::Not => return Ok(Matched::Not),
        Whole::Count => {
            let (sql, filter_param) = match single {
                Some(only) => (COUNT_IN_SINGLE_CHAT, only),
                None => (COUNT_IN_CHAT, agents),
            };
            let total: i64 = tx
                .prepare_cached(sql)?
                .query_row(params![query, filter_param], |row| row.get(0))?;
            return Ok(Matched::Count(unsigned(total)));
        }
        Whole::Positions => MOST_POSITIONS,
    };
    let (sql, filter_param) = match single {
        Some(only) => (MATCHES_IN_SINGLE_CHAT, only),
        None => (MATCHES_IN_CHAT, agents),
    };
    let mut statement = tx.prepare_cached(sql)?;
    let mut rows = statement.query(params![query, filter_param])?;
    let mut total: u64 = 0;
    // The newest `keep` in chat order so far, the oldest of them on top.
    let mut newest: BinaryHeap<Reverse<(i64, u64, String)>> = BinaryHeap::new();
    while let Some(row) = rows.next()? {
        total += 1;
        let place = (row.get::<_, i64>(2)?, unsigned(row.get(1)?));
        let full = newest.len() >= keep;
        if full
            && newest
                .peek()
                .is_some_and(|Reverse(oldest)| (oldest.0, oldest.1) >= place)
        {
            continue;
        }
        newest.push(Reverse((place.0, place.1, row.get(0)?)));
        if full {
            newest.pop();
        }
    }
    // Oldest first.
    let newest = newest
        .into_sorted_vec()
        .into_iter()
        .rev()
        .map(|Reverse((ts_ms, revision, row_id))| Position {
            row_id,
            revision,
            ts_ms,
        })
        .collect();
    Ok(Matched::Positions { total, newest })
}

/// What a search answers before the index has its tables: nothing yet, all of it to come.
fn not_yet() -> Found {
    Found {
        partial: true,
        ..Found::default()
    }
}

/// Throws the index away with SQLite's files beside it: it is derived, and is built again.
pub fn discard(path: &Path) {
    let _ = std::fs::remove_file(path);
    for side in SIDE_FILES {
        let mut name = path.as_os_str().to_owned();
        name.push(side);
        let _ = std::fs::remove_file(std::path::PathBuf::from(name));
    }
}

/// Texts as a JSON array, for `json_each`.
fn json_list(texts: &[String]) -> String {
    let mut list = String::from("[");
    for (at, text) in texts.iter().enumerate() {
        if at > 0 {
            list.push(',');
        }
        list.push('"');
        for sign in text.chars() {
            match sign {
                '"' => list.push_str("\\\""),
                '\\' => list.push_str("\\\\"),
                sign if u32::from(sign) < 0x20 => {
                    list.push_str(&format!("\\u{:04x}", u32::from(sign)));
                }
                sign => list.push(sign),
            }
        }
        list.push('"');
    }
    list.push(']');
    list
}

/// The index holds what agents said: only its owner reads the file.
fn private(path: &Path) {
    use std::os::unix::fs::PermissionsExt;
    let _ = std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600));
}

fn unsigned(value: i64) -> u64 {
    u64::try_from(value).unwrap_or(0)
}

fn signed(value: u64) -> i64 {
    i64::try_from(value).unwrap_or(i64::MAX)
}

/// A text as it is kept: without the signs that mark a match.
fn kept_text(text: &str) -> String {
    text.replace([OPEN, CLOSE], " ")
}

/// The words typed, as an FTS5 query: each word a quoted term, every one the start of a word
/// of the row, all of them required. What has no letter or digit is no word. `None` where
/// nothing is left.
pub fn fts_query(words: &str) -> Option<String> {
    let terms: Vec<String> = words
        .split_whitespace()
        .map(|word| word.replace('"', ""))
        .filter(|word| word.chars().any(char::is_alphanumeric))
        .map(|word| format!("\"{word}\"*"))
        .collect();
    (!terms.is_empty()).then(|| terms.join(" "))
}

/// The cursor of a page: the id of the last hit on the page before it.
fn cursor(text: &str) -> Result<i64, SearchError> {
    text.trim()
        .parse()
        .ok()
        .filter(|id: &i64| *id > 0)
        .ok_or_else(|| SearchError::Asked("unknown search cursor".to_string()))
}

/// A snippet as SQLite marks it, in parts: what matched and what stands between.
fn parts(snippet: &str) -> Vec<(String, bool)> {
    let mut parts: Vec<(String, bool)> = Vec::new();
    let mut matched = false;
    let mut part = String::new();
    for sign in snippet.chars() {
        let flip = match sign {
            OPEN => Some(true),
            CLOSE => Some(false),
            _ => None,
        };
        match flip {
            Some(now) => {
                if !part.is_empty() {
                    parts.push((std::mem::take(&mut part), matched));
                }
                matched = now;
            }
            None => part.push(sign),
        }
    }
    if !part.is_empty() {
        parts.push((part, matched));
    }
    parts
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;

    struct Scratch(std::path::PathBuf);

    impl Drop for Scratch {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn index() -> (SearchIndex, Scratch) {
        let unique = format!(
            "clarp-search-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        );
        let dir = std::env::temp_dir().join(unique);
        std::fs::create_dir_all(&dir).unwrap();
        let (index, anew) = SearchIndex::open(&dir.join("search.db")).unwrap();
        assert!(!anew);
        (index, Scratch(dir))
    }

    fn row(id: &str, ts_ms: i64, revision: u64, text: &str) -> Row {
        Row {
            row_id: id.to_string(),
            role: "user".to_string(),
            ts_ms,
            revision,
            text: text.to_string(),
        }
    }

    fn mark(revision: u64) -> Mark {
        Mark {
            revision,
            ..Mark::default()
        }
    }

    fn agents(names: &[&str]) -> Vec<String> {
        names.iter().map(|name| name.to_string()).collect()
    }

    fn ids(index: &mut SearchIndex, words: &str, allowed: &[&str]) -> Vec<String> {
        let allowed = agents(allowed);
        index
            .search(Asked {
                words,
                agents: &allowed,
                limit: 50,
                before: None,
                whole: Whole::Not,
            })
            .unwrap()
            .hits
            .into_iter()
            .map(|hit| hit.row_id)
            .collect()
    }

    #[test]
    fn a_row_is_found_by_its_words_newest_first_and_marked() {
        let (mut index, _scratch) = index();
        let rows = [
            row("m1", 1_000, 1, "Shall we meet in Oslo on Friday?"),
            row("m2", 2_000, 2, "The train to Bergen leaves at nine."),
            row("m3", 3_000, 3, "Oslo it is, then."),
        ];
        index.apply("a1", &rows, &mark(3)).unwrap();
        assert_eq!(ids(&mut index, "oslo", &["a1"]), ["m3", "m1"]);
        assert_eq!(ids(&mut index, "Oslo friday", &["a1"]), ["m1"]);
        assert!(ids(&mut index, "stockholm", &["a1"]).is_empty());
        let allowed = agents(&["a1"]);
        let found = index
            .search(Asked {
                words: "bergen",
                agents: &allowed,
                limit: 10,
                before: None,
                whole: Whole::Not,
            })
            .unwrap();
        let hit = &found.hits[0];
        assert!(hit.parts.contains(&("Bergen".to_string(), true)));
        assert!(
            hit.parts
                .iter()
                .any(|(text, on)| !on && text.contains("train"))
        );
        assert_eq!(
            (hit.agent_id.as_str(), hit.ts_ms, hit.revision),
            ("a1", 2_000, 2)
        );
    }

    #[test]
    fn norwegian_words_are_found_with_and_without_their_accents_and_by_their_start() {
        let (mut index, _scratch) = index();
        let rows = [
            row("n1", 1, 1, "Vi tar møtet på kontoret i Trondheim."),
            row("n2", 2, 2, "Blåbærsyltetøy står i kjøleskapet."),
            row("n3", 3, 3, "Café au lait, s'il vous plaît."),
        ];
        index.apply("a1", &rows, &mark(3)).unwrap();
        assert_eq!(ids(&mut index, "møte", &["a1"]), ["n1"]);
        assert_eq!(ids(&mut index, "pa kontoret", &["a1"]), ["n1"]);
        assert_eq!(ids(&mut index, "på", &["a1"]), ["n1"]);
        assert_eq!(ids(&mut index, "blåbær", &["a1"]), ["n2"]);
        assert_eq!(ids(&mut index, "KJØLESKAPET", &["a1"]), ["n2"]);
        assert_eq!(ids(&mut index, "cafe", &["a1"]), ["n3"]);
        assert_eq!(ids(&mut index, "trondheim", &["a1"]), ["n1"]);
    }

    #[test]
    fn a_newer_revision_replaces_the_words_and_an_older_one_changes_nothing() {
        let (mut index, _scratch) = index();
        index
            .apply(
                "a1",
                &[row("r1", 1, 5, "first draft about apples")],
                &mark(5),
            )
            .unwrap();
        index
            .apply(
                "a1",
                &[row("r1", 1, 9, "final answer about pears")],
                &mark(9),
            )
            .unwrap();
        assert!(ids(&mut index, "apples", &["a1"]).is_empty());
        assert_eq!(ids(&mut index, "pears", &["a1"]), ["r1"]);
        // A page read again from before (a backfill behind a live update) is older: kept out.
        index
            .apply(
                "a1",
                &[row("r1", 1, 5, "first draft about apples")],
                &mark(9),
            )
            .unwrap();
        assert!(ids(&mut index, "apples", &["a1"]).is_empty());
        assert_eq!(index.marks().unwrap()["a1"].revision, 9);
    }

    #[test]
    fn a_row_whose_words_are_gone_leaves_the_index() {
        let (mut index, _scratch) = index();
        index
            .apply("a1", &[row("w1", 1, 1, "a message about kites")], &mark(1))
            .unwrap();
        index
            .apply("a1", &[row("w1", 1, 2, "  ")], &mark(2))
            .unwrap();
        assert!(ids(&mut index, "kites", &["a1"]).is_empty());
        // And an empty row is never kept at all.
        index.apply("a1", &[row("w2", 2, 3, "")], &mark(3)).unwrap();
        let held: i64 = index
            .db
            .query_row("SELECT count(*) FROM hit", [], |row| row.get(0))
            .unwrap();
        assert_eq!(held, 0);
    }

    #[test]
    fn a_forgotten_agent_is_never_found_again_and_others_stay() {
        let (mut index, _scratch) = index();
        index
            .apply(
                "gone",
                &[row("g1", 1, 1, "secret plans for lunch")],
                &mark(1),
            )
            .unwrap();
        index
            .apply(
                "kept",
                &[row("k1", 2, 1, "public plans for lunch")],
                &mark(1),
            )
            .unwrap();
        index.forget("gone").unwrap();
        assert_eq!(ids(&mut index, "lunch", &["gone", "kept"]), ["k1"]);
        assert!(!index.marks().unwrap().contains_key("gone"));
        let words: i64 = index
            .db
            .query_row(
                "SELECT count(*) FROM words WHERE words MATCH 'secret'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(words, 0, "its words are gone from the full-text table too");
    }

    #[test]
    fn only_the_agents_asked_for_are_searched() {
        let (mut index, _scratch) = index();
        index
            .apply("open", &[row("o1", 1, 1, "the harbour at dawn")], &mark(1))
            .unwrap();
        index
            .apply("bound", &[row("b1", 2, 1, "the harbour at dusk")], &mark(1))
            .unwrap();
        assert_eq!(ids(&mut index, "harbour", &["open"]), ["o1"]);
        assert!(ids(&mut index, "harbour", &[]).is_empty());
        assert_eq!(ids(&mut index, "harbour", &["open", "bound"]), ["b1", "o1"]);
    }

    #[test]
    fn pages_follow_one_another_without_a_gap_or_a_repeat() {
        let (mut index, _scratch) = index();
        // Two rows share a time: the id orders them.
        let rows: Vec<Row> = (0..7)
            .map(|n| row(&format!("p{n}"), 1_000 + (n / 2), n as u64 + 1, "page me"))
            .collect();
        index.apply("a1", &rows, &mark(7)).unwrap();
        let allowed = agents(&["a1"]);
        let mut seen = Vec::new();
        let mut before: Option<String> = None;
        loop {
            let found = index
                .search(Asked {
                    words: "page",
                    agents: &allowed,
                    limit: 3,
                    before: before.as_deref(),
                    whole: Whole::Not,
                })
                .unwrap();
            assert!(found.hits.len() <= 3);
            seen.extend(found.hits.into_iter().map(|hit| hit.row_id));
            match found.next {
                Some(next) => before = Some(next),
                None => break,
            }
        }
        assert_eq!(seen, ["p6", "p5", "p4", "p3", "p2", "p1", "p0"]);
    }

    #[test]
    fn a_chat_is_told_how_many_rows_match_and_where_each_stands_oldest_first() {
        let (mut index, _scratch) = index();
        let rows = [
            row("c1", 1_000, 1, "Oslo first"),
            row("c2", 2_000, 2, "nothing here"),
            // Two rows of one millisecond: in the order they were kept.
            row("c3", 3_000, 3, "Oslofjorden second"),
            row("c4", 3_000, 4, "oslo third"),
        ];
        index.apply("chat", &rows, &mark(4)).unwrap();
        index
            .apply("other", &[row("x1", 2_500, 1, "Oslo elsewhere")], &mark(1))
            .unwrap();
        let allowed = agents(&["chat"]);
        let asked = Asked {
            words: "oslo",
            agents: &allowed,
            limit: 1,
            before: None,
            whole: Whole::Positions,
        };
        let found = index.search(asked).unwrap();
        // The page is as without positions: the newest hit, and a cursor.
        assert_eq!(found.hits.len(), 1);
        assert_eq!(found.hits[0].row_id, "c4");
        assert!(found.next.is_some());
        assert_eq!(found.whole.total(), Some(3));
        assert!(!found.whole.truncated());
        let Matched::Positions { newest, .. } = found.whole else {
            panic!("{:?}", found.whole);
        };
        let ids: Vec<&str> = newest.iter().map(|p| p.row_id.as_str()).collect();
        assert_eq!(ids, ["c1", "c3", "c4"]);
        assert_eq!((newest[0].revision, newest[0].ts_ms), (1, 1_000));

        let counted = index
            .search(Asked {
                whole: Whole::Count,
                ..asked
            })
            .unwrap();
        assert_eq!(counted.whole, Matched::Count(3));
        let plain = index
            .search(Asked {
                whole: Whole::Not,
                ..asked
            })
            .unwrap();
        assert_eq!(plain.whole, Matched::Not);
        let none = index
            .search(Asked {
                agents: &[],
                ..asked
            })
            .unwrap();
        assert_eq!(
            none.whole,
            Matched::Positions {
                total: 0,
                newest: Vec::new()
            }
        );
    }

    #[test]
    fn rows_of_one_millisecond_read_newest_page_first_stand_in_chat_order() {
        let (mut index, _scratch) = index();
        // A conversation brought whole, stamped with one time, read as history is: its newest
        // page first, then the page before.
        let newer = [row("b3", 7_000, 3, "kayak"), row("b4", 7_000, 4, "kayak")];
        let older = [row("b1", 7_000, 1, "kayak"), row("b2", 7_000, 2, "kayak")];
        index.apply("brought", &newer, &mark(4)).unwrap();
        index.apply("brought", &older, &mark(4)).unwrap();
        let allowed = agents(&["brought"]);
        let found = index
            .search(Asked {
                words: "kayak",
                agents: &allowed,
                limit: 5,
                before: None,
                whole: Whole::Positions,
            })
            .unwrap();
        let Matched::Positions { newest, .. } = found.whole else {
            panic!("{:?}", found.whole);
        };
        let ids: Vec<&str> = newest.iter().map(|p| p.row_id.as_str()).collect();
        assert_eq!(ids, ["b1", "b2", "b3", "b4"]);
    }

    #[test]
    fn more_rows_of_one_millisecond_than_positions_keep_the_newest_in_chat_order() {
        let (mut index, _scratch) = index();
        let count = MOST_POSITIONS + 5;
        // Brought whole with one time, read newest page first: the index numbers the oldest
        // rows last.
        let rows: Vec<Row> = (1..=count)
            .map(|n| row(&format!("w{n}"), 9_000, n as u64, "canoe"))
            .collect();
        let split = count - 1_000;
        index
            .apply("whole", &rows[split..], &mark(count as u64))
            .unwrap();
        index
            .apply("whole", &rows[..split], &mark(count as u64))
            .unwrap();
        let allowed = agents(&["whole"]);
        let found = index
            .search(Asked {
                words: "canoe",
                agents: &allowed,
                limit: 5,
                before: None,
                whole: Whole::Positions,
            })
            .unwrap();
        assert_eq!(found.whole.total(), Some(count as u64));
        assert!(found.whole.truncated());
        let Matched::Positions { newest, .. } = found.whole else {
            panic!("{:?}", found.whole);
        };
        let revisions: Vec<u64> = newest.iter().map(|at| at.revision).collect();
        let expected: Vec<u64> = (6..=count as u64).collect();
        assert_eq!(revisions, expected);
    }

    #[test]
    fn a_chat_with_more_matches_than_positions_keeps_the_newest() {
        let (mut index, _scratch) = index();
        let extra = 5;
        let rows: Vec<Row> = (0..MOST_POSITIONS + extra)
            .map(|n| row(&format!("r{n}"), 1_000 + n as i64, n as u64 + 1, "lots"))
            .collect();
        index
            .apply("busy", &rows, &mark(rows.len() as u64))
            .unwrap();
        let allowed = agents(&["busy"]);
        let found = index
            .search(Asked {
                words: "lots",
                agents: &allowed,
                limit: 5,
                before: None,
                whole: Whole::Positions,
            })
            .unwrap();
        assert_eq!(found.whole.total(), Some((MOST_POSITIONS + extra) as u64));
        assert!(found.whole.truncated());
        let Matched::Positions {
            newest: positions, ..
        } = found.whole
        else {
            panic!("{:?}", found.whole);
        };
        assert_eq!(positions.len(), MOST_POSITIONS);
        assert_eq!(positions[0].row_id, format!("r{extra}"));
        assert_eq!(
            positions.last().unwrap().row_id,
            format!("r{}", MOST_POSITIONS + extra - 1)
        );
    }

    #[test]
    fn nothing_to_search_for_and_a_strange_cursor_are_refused_in_words() {
        let (index, _scratch) = index();
        let allowed = agents(&["a1"]);
        let asked = |words, before| Asked {
            words,
            agents: &allowed,
            limit: 5,
            before,
            whole: Whole::Not,
        };
        assert!(matches!(
            index.search(asked("  \"?! ", None)),
            Err(SearchError::Asked(_))
        ));
        assert!(matches!(
            index.search(asked("oslo", Some("yesterday"))),
            Err(SearchError::Asked(_))
        ));
    }

    #[test]
    fn what_is_typed_cannot_break_out_of_its_terms() {
        assert_eq!(fts_query("oslo"), Some("\"oslo\"*".to_string()));
        assert_eq!(
            fts_query("a\"b OR NOT c*"),
            Some("\"ab\"* \"OR\"* \"NOT\"* \"c*\"*".to_string())
        );
        let (mut index, _scratch) = index();
        index
            .apply("a1", &[row("x1", 1, 1, "NEAR(one two) or not")], &mark(1))
            .unwrap();
        // Operators of FTS5 typed by a user are words like any other.
        assert_eq!(ids(&mut index, "NEAR( or not", &["a1"]), ["x1"]);
        assert_eq!(ids(&mut index, "\" OR \"", &["a1"]), ["x1"]);
    }

    #[test]
    fn a_text_cannot_forge_a_mark() {
        let (mut index, _scratch) = index();
        let forged = format!("look {OPEN}here{CLOSE} at the comet");
        index
            .apply("a1", &[row("f1", 1, 1, &forged)], &mark(1))
            .unwrap();
        let allowed = agents(&["a1"]);
        let found = index
            .search(Asked {
                words: "comet",
                agents: &allowed,
                limit: 5,
                before: None,
                whole: Whole::Not,
            })
            .unwrap();
        let marked: Vec<&str> = found.hits[0]
            .parts
            .iter()
            .filter(|(_, on)| *on)
            .map(|(text, _)| text.as_str())
            .collect();
        assert_eq!(marked, ["comet"]);
    }

    #[test]
    fn a_search_says_partial_while_an_agent_asked_for_is_not_wholly_read() {
        let (mut index, _scratch) = index();
        let partial = |index: &mut SearchIndex, allowed: &[&str]| {
            let allowed = agents(allowed);
            index
                .search(Asked {
                    words: "tea",
                    agents: &allowed,
                    limit: 5,
                    before: None,
                    whole: Whole::Not,
                })
                .unwrap()
                .partial
        };
        // Never read at all.
        assert!(partial(&mut index, &["a1"]));
        let begun = Mark {
            revision: 1,
            older_than: Some("t1".to_string()),
            ..Mark::default()
        };
        index
            .apply("a1", &[row("t1", 1, 1, "tea")], &begun)
            .unwrap();
        assert!(partial(&mut index, &["a1"]));
        let done = Mark {
            complete: true,
            ..begun
        };
        index.apply("a1", &[], &done).unwrap();
        assert!(!partial(&mut index, &["a1"]));
        assert!(partial(&mut index, &["a1", "a2"]));
        assert!(!partial(&mut index, &[]));
    }

    #[test]
    fn marks_are_kept_with_the_rows_and_read_back() {
        let (mut index, _scratch) = index();
        let kept = Mark {
            revision: 42 << 20,
            begins_after: 3 << 20,
            older_than: Some("m9".to_string()),
            complete: false,
        };
        index.apply("a1", &[], &kept).unwrap();
        assert_eq!(index.marks().unwrap()["a1"], kept);
    }

    #[test]
    fn a_damaged_file_is_thrown_away_and_the_index_begins_anew() {
        let (index, scratch) = index();
        drop(index);
        let path = scratch.0.join("search.db");
        for side in SIDE_FILES {
            let mut name = path.as_os_str().to_owned();
            name.push(side);
            let _ = std::fs::remove_file(std::path::PathBuf::from(name));
        }
        std::fs::write(
            &path,
            b"this is not what the index writes, and is long enough",
        )
        .unwrap();
        let (mut index, anew) = SearchIndex::open(&path).unwrap();
        assert!(anew);
        assert!(index.marks().unwrap().is_empty());
        index
            .apply("a1", &[row("d1", 1, 1, "fresh start")], &mark(1))
            .unwrap();
        assert_eq!(ids(&mut index, "fresh", &["a1"]), ["d1"]);
    }

    #[test]
    fn a_reader_reads_only_and_finds_nothing_before_the_index_is_made() {
        let (index, scratch) = index();
        assert!(
            SearchReader::open(&scratch.0.join("absent.db"))
                .unwrap()
                .is_none()
        );
        let reader = SearchReader::open(&scratch.0.join("search.db"))
            .unwrap()
            .unwrap();
        assert!(reader.db.execute("DELETE FROM agent", []).is_err());
        drop(index);
    }

    #[test]
    fn a_search_before_the_tables_are_made_answers_partial_and_no_error() {
        let (_index, scratch) = index();
        let allowed = agents(&["a1"]);
        let asked = Asked {
            words: "kites",
            agents: &allowed,
            limit: 5,
            before: None,
            whole: Whole::Not,
        };
        // A file with nothing in it yet, as the writer's open has just made it.
        let empty = scratch.0.join("empty.db");
        std::fs::write(&empty, b"").unwrap();
        let reader = SearchReader::open(&empty).unwrap().unwrap();
        assert_eq!(reader.search(asked).unwrap(), not_yet());
        // A database with some tables but not the index's.
        let other = scratch.0.join("other.db");
        Connection::open(&other)
            .unwrap()
            .execute_batch("CREATE TABLE hit (id INTEGER PRIMARY KEY)")
            .unwrap();
        let reader = SearchReader::open(&other).unwrap().unwrap();
        assert_eq!(reader.search(asked).unwrap(), not_yet());
        // What is asked wrongly is still refused in words.
        let wrong = Asked {
            words: "  ",
            ..asked
        };
        assert!(matches!(reader.search(wrong), Err(SearchError::Asked(_))));
    }

    #[test]
    fn agents_are_listed_for_sqlite_as_json_whatever_their_signs() {
        assert_eq!(json_list(&[]), "[]");
        let odd = vec!["a\"b".to_string(), "c\\d".to_string(), "e\u{1}".to_string()];
        assert_eq!(json_list(&odd), r#"["a\"b","c\\d","e\u0001"]"#);
    }

    /// What the index costs at the size of a real Host's history (632 agents, about 300 000
    /// rows, about 215 MB of words), on generated words only. Run by hand, in release:
    /// `cargo test --release -p clarp-store-sqlite --lib -- --ignored --nocapture measure`.
    #[test]
    #[ignore = "a measurement, run by hand"]
    fn measure_an_index_of_a_large_hosts_size() {
        const AGENTS: usize = 632;
        const ROWS: usize = 300_000;
        const BYTES: usize = 215_000_000;
        const PAGE: usize = 200;
        const PACE_MS: f64 = 250.0;
        let mut seed: u64 = 0x9e37_79b9_7f4a_7c15;
        let mut next = move || {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            seed
        };
        // A vocabulary of made-up words whose use falls off as in speech: a few very common.
        let syllables = [
            "ka", "lo", "mi", "ne", "su", "ta", "ri", "vo", "be", "ø", "på", "en",
        ];
        let mut vocabulary: Vec<String> = ["the", "and", "to", "of", "a", "er", "og", "det"]
            .iter()
            .map(|word| word.to_string())
            .collect();
        while vocabulary.len() < 20_000 {
            let length = 2 + (next() % 3) as usize;
            let word: String = (0..length)
                .map(|_| syllables[(next() % syllables.len() as u64) as usize])
                .collect();
            vocabulary.push(word);
        }
        let per_row = BYTES / ROWS;
        let (index, scratch) = index();
        let path = scratch.0.join("search.db");
        let mut index = index;
        let mut row_number = 0_usize;
        let mut slowest = std::time::Duration::ZERO;
        let mut pages = 0_usize;
        let started = std::time::Instant::now();
        for agent in 0..AGENTS {
            let agent_id = format!("agent-{agent:04}");
            let rows_here = ROWS / AGENTS + usize::from(agent < ROWS % AGENTS);
            let mut written = 0;
            while written < rows_here {
                let mut page = Vec::with_capacity(PAGE);
                for _ in 0..PAGE.min(rows_here - written) {
                    let mut text = String::with_capacity(per_row + 16);
                    while text.len() < per_row {
                        // Zipf-like: the square of a uniform draw favours the first words.
                        let draw = (next() % 1_000_000) as f64 / 1_000_000.0;
                        let at = (draw * draw * draw * vocabulary.len() as f64) as usize;
                        text.push_str(&vocabulary[at.min(vocabulary.len() - 1)]);
                        text.push(' ');
                    }
                    if row_number % 40_000 == 7 {
                        text.push_str("Zanzibarquest");
                    }
                    page.push(row(
                        &format!("r-{row_number}"),
                        1_700_000_000_000 + row_number as i64 * 1_000,
                        row_number as u64 + 1,
                        &text,
                    ));
                    row_number += 1;
                    written += 1;
                }
                let one = std::time::Instant::now();
                let mark = Mark {
                    revision: row_number as u64,
                    begins_after: 0,
                    older_than: page.first().map(|row| row.row_id.clone()),
                    complete: written >= rows_here,
                };
                index.apply(&agent_id, &page, &mark).unwrap();
                slowest = slowest.max(one.elapsed());
                pages += 1;
            }
        }
        let writing = started.elapsed();
        // One long chat besides: a tenth of the rows, the newest.
        const LONG: usize = ROWS / 10;
        let mut written = 0;
        while written < LONG {
            let page: Vec<Row> = (0..PAGE.min(LONG - written))
                .map(|_| {
                    let mut text = String::with_capacity(per_row + 16);
                    while text.len() < per_row {
                        let draw = (next() % 1_000_000) as f64 / 1_000_000.0;
                        let at = (draw * draw * draw * vocabulary.len() as f64) as usize;
                        text.push_str(&vocabulary[at.min(vocabulary.len() - 1)]);
                        text.push(' ');
                    }
                    row_number += 1;
                    written += 1;
                    row(
                        &format!("r-{row_number}"),
                        1_700_000_000_000 + row_number as i64 * 1_000,
                        row_number as u64,
                        &text,
                    )
                })
                .collect();
            let mark = Mark {
                revision: row_number as u64,
                complete: written >= LONG,
                ..Mark::default()
            };
            index.apply("agent-long", &page, &mark).unwrap();
        }
        index
            .db
            .execute_batch("PRAGMA wal_checkpoint(TRUNCATE)")
            .unwrap();
        let size = std::fs::metadata(&path).unwrap().len();
        let all: Vec<String> = (0..AGENTS)
            .map(|agent| format!("agent-{agent:04}"))
            .collect();
        let reader = SearchReader::open(&path).unwrap().unwrap();
        let time = |words: &str, all: &[String]| {
            let mut found = 0;
            let started = std::time::Instant::now();
            for _ in 0..5 {
                found = reader
                    .search(Asked {
                        words,
                        agents: all,
                        limit: 20,
                        before: None,
                        whole: Whole::Not,
                    })
                    .unwrap()
                    .hits
                    .len();
            }
            (started.elapsed() / 5, found)
        };
        let per_page = writing / pages as u32;
        let paced_s = pages as f64 * PACE_MS.max(per_page.as_secs_f64() * 1000.0) / 1000.0;
        println!(
            "rows {row_number}, agents {AGENTS}, pages {pages}, words ~{} MB",
            BYTES / 1_000_000
        );
        println!("index {:.1} MB after a checkpoint", size as f64 / 1e6);
        println!(
            "writing without pauses {:.1} s, {:.1} ms a page on average, slowest {:.1} ms",
            writing.as_secs_f64(),
            per_page.as_secs_f64() * 1000.0,
            slowest.as_secs_f64() * 1000.0
        );
        println!("backfill at one page per {PACE_MS} ms: {:.0} s", paced_s);
        for words in ["the", "og", "zanzibarquest", "the og", "ka"] {
            let (took, found) = time(words, &all);
            println!(
                "search {words:?}: {:.1} ms, {found} hits",
                took.as_secs_f64() * 1000.0
            );
        }
        // The worst case: a common word in the one chat whose rows are the oldest of all, so
        // every newer match is walked past.
        let oldest = vec!["agent-0000".to_string()];
        for words in ["the", "zanzibarquest"] {
            let (took, found) = time(words, &oldest);
            println!(
                "search {words:?} in the oldest chat alone: {:.1} ms, {found} hits",
                took.as_secs_f64() * 1000.0
            );
        }
        // One chat's matches, as its search bar asks them: walking every match and keeping
        // the chat's, against the chat's rows among the matches found once, over a short old
        // chat and the long new one, for a common word, a one-letter start, a short start of
        // many words and a rare one. (A look per row of the chat took 20 s for "the" in the
        // short chat: left out.)
        let plans = [
            (
                "every match",
                "SELECT h.row_id FROM words CROSS JOIN hit h ON h.id = words.rowid \
                 WHERE words MATCH ?1 AND h.agent_id IN (SELECT value FROM json_each(?2))",
            ),
            ("chat rows, matches once", MATCHES_IN_CHAT),
        ];
        for chat in ["agent-0000", "agent-long"] {
            let agents = json_list(&[chat.to_string()]);
            for words in ["the", "k", "ka", "zanzibarquest"] {
                let query = fts_query(words).unwrap();
                for (name, sql) in plans {
                    let started = std::time::Instant::now();
                    let mut statement = reader.db.prepare(sql).unwrap();
                    let found = statement
                        .query_map(params![query, agents], |_| Ok(()))
                        .unwrap()
                        .count();
                    println!(
                        "positions {words:?} in {chat}, {name}: {:.1} ms, {found} rows",
                        started.elapsed().as_secs_f64() * 1000.0
                    );
                }
            }
        }
        // As the reader answers it.
        for chat in ["agent-0000", "agent-long"] {
            let one = vec![chat.to_string()];
            for words in ["the", "k", "ka", "zanzibarquest"] {
                let started = std::time::Instant::now();
                let found = reader
                    .search(Asked {
                        words,
                        agents: &one,
                        limit: 20,
                        before: None,
                        whole: Whole::Positions,
                    })
                    .unwrap();
                println!(
                    "search {words:?} in {chat} with positions: {:.1} ms, total {:?}",
                    started.elapsed().as_secs_f64() * 1000.0,
                    found.whole.total()
                );
            }
        }
    }

    #[test]
    fn rows_of_one_millisecond_are_all_kept_past_a_thousand() {
        let (mut index, _scratch) = index();
        let rows: Vec<Row> = (0..1_500)
            .map(|n| row(&format!("same-{n}"), 5_000, n + 1, "brought whole"))
            .collect();
        index.apply("a1", &rows, &mark(1_500)).unwrap();
        index
            .apply(
                "a1",
                &[row("later", 6_000, 2_000, "brought later")],
                &mark(2_000),
            )
            .unwrap();
        let kept: i64 = index
            .db
            .query_row("SELECT count(*) FROM hit", [], |row| row.get(0))
            .unwrap();
        assert_eq!(kept, 1_501);
        // The newest row is still found first.
        assert_eq!(ids(&mut index, "brought", &["a1"])[0], "later");
    }

    #[test]
    fn snippets_split_into_parts() {
        assert_eq!(
            parts("…to \u{1}Oslo\u{2} on \u{1}Friday\u{2}"),
            vec![
                ("…to ".to_string(), false),
                ("Oslo".to_string(), true),
                (" on ".to_string(), false),
                ("Friday".to_string(), true),
            ]
        );
    }

    #[test]
    fn forget_drains_incremental_vacuum_and_reclaims_pages() {
        let (mut index, _scratch) = index();
        let av: i64 = index
            .db
            .query_row("PRAGMA auto_vacuum", [], |row| row.get(0))
            .unwrap();
        assert_eq!(av, 2, "new search.db must enable incremental auto_vacuum");

        let body = "ephemeral helper diagnostic log output repeated ".repeat(60);
        let rows: Vec<Row> = (0..220)
            .map(|n| row(&format!("h-{n}"), 10_000 + n as i64, n as u64 + 1, &body))
            .collect();
        index.apply("helper-gone", &rows, &mark(220)).unwrap();
        index
            .apply(
                "primary-kept",
                &[row("p-1", 20_000, 1, "important Oslo meeting notes")],
                &mark(1),
            )
            .unwrap();
        index
            .db
            .execute_batch("PRAGMA wal_checkpoint(TRUNCATE);")
            .unwrap();
        let pages_before: i64 = index
            .db
            .query_row("PRAGMA page_count", [], |row| row.get(0))
            .unwrap();
        assert!(pages_before > 120);

        index.forget("helper-gone").unwrap();
        let pages_after: i64 = index
            .db
            .query_row("PRAGMA page_count", [], |row| row.get(0))
            .unwrap();
        assert!(
            pages_after < pages_before / 2,
            "forget() must drain incremental_vacuum from {pages_before} pages, got {pages_after}"
        );
        assert_eq!(ids(&mut index, "oslo", &["primary-kept"]), ["p-1"]);
    }

    #[test]
    fn migrate_legacy_auto_vacuum_shrinks_dead_search_db_without_changing_user_version() {
        let unique = format!(
            "clarp-search-legacy-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        );
        let dir = std::env::temp_dir().join(unique);
        std::fs::create_dir_all(&dir).unwrap();
        let _scratch = Scratch(dir.clone());
        let path = dir.join("search.db");

        // Build a legacy auto_vacuum=NONE search.db with >50% dead freelist.
        {
            let db = Connection::open(&path).unwrap();
            db.execute_batch(&format!(
                "PRAGMA auto_vacuum=NONE; PRAGMA journal_mode=WAL; {SCHEMA}"
            ))
            .unwrap();
            let body = "archived janitor output payload words ".repeat(60);
            let tx = db.unchecked_transaction().unwrap();
            for n in 1..=220_i64 {
                tx.execute(
                    "INSERT INTO hit(id, agent_id, row_id, role, ts_ms, revision) VALUES (?1, 'janitor', ?2, 'assistant', ?3, ?4)",
                    params![n * SAME_MS, format!("j-{n}"), n, n],
                )
                .unwrap();
                tx.execute(
                    "INSERT INTO words(rowid, text) VALUES (?1, ?2)",
                    params![n * SAME_MS, body],
                )
                .unwrap();
            }
            tx.execute(
                "INSERT INTO hit(id, agent_id, row_id, role, ts_ms, revision) VALUES (?1, 'kept', 'k-1', 'user', 500, 1)",
                params![500 * SAME_MS],
            )
            .unwrap();
            tx.execute(
                "INSERT INTO words(rowid, text) VALUES (?1, 'bergen ferry timetable')",
                params![500 * SAME_MS],
            )
            .unwrap();
            tx.execute(
                "INSERT INTO agent(agent_id, revision, begins_after, older_than, complete) VALUES ('kept', 1, 0, 'k-1', 1)",
                [],
            )
            .unwrap();
            tx.commit().unwrap();
            db.execute(
                "DELETE FROM words WHERE rowid IN (SELECT id FROM hit WHERE agent_id = 'janitor')",
                [],
            )
            .unwrap();
            db.execute("DELETE FROM hit WHERE agent_id = 'janitor'", [])
                .unwrap();
            db.execute_batch("PRAGMA wal_checkpoint(TRUNCATE);")
                .unwrap();
        }

        let (mut index, anew) = SearchIndex::open(&path).unwrap();
        assert!(!anew);
        // open() must never run VACUUM on the boot path.
        let av_on_open: i64 = index
            .db
            .query_row("PRAGMA auto_vacuum", [], |row| row.get(0))
            .unwrap();
        assert_eq!(av_on_open, 0);
        let pages_before: i64 = index
            .db
            .query_row("PRAGMA page_count", [], |row| row.get(0))
            .unwrap();

        assert!(index.migrate_legacy_auto_vacuum().unwrap());
        let av_after: i64 = index
            .db
            .query_row("PRAGMA auto_vacuum", [], |row| row.get(0))
            .unwrap();
        let uv_after: i64 = index
            .db
            .query_row("PRAGMA user_version", [], |row| row.get(0))
            .unwrap();
        let pages_after: i64 = index
            .db
            .query_row("PRAGMA page_count", [], |row| row.get(0))
            .unwrap();
        assert_eq!(av_after, 2);
        assert_eq!(uv_after, 0);
        assert!(
            pages_after < pages_before / 3,
            "expected legacy search.db to shrink from {pages_before} pages, got {pages_after}"
        );
        assert_eq!(ids(&mut index, "bergen", &["kept"]), ["k-1"]);
        // Subsequent calls are no-ops.
        assert!(!index.migrate_legacy_auto_vacuum().unwrap());
    }

    #[test]
    fn migrate_legacy_auto_vacuum_skips_healthy_search_db() {
        let unique = format!(
            "clarp-search-healthy-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        );
        let dir = std::env::temp_dir().join(unique);
        std::fs::create_dir_all(&dir).unwrap();
        let _scratch = Scratch(dir.clone());
        let path = dir.join("search.db");
        {
            let db = Connection::open(&path).unwrap();
            db.execute_batch(&format!(
                "PRAGMA auto_vacuum=NONE; PRAGMA journal_mode=WAL; {SCHEMA}"
            ))
            .unwrap();
        }
        let (mut index, anew) = SearchIndex::open(&path).unwrap();
        assert!(!anew);
        index
            .apply(
                "a1",
                &[row("r1", 1000, 1, "healthy indexed conversation")],
                &mark(1),
            )
            .unwrap();
        assert!(!index.migrate_legacy_auto_vacuum().unwrap());
        let av: i64 = index
            .db
            .query_row("PRAGMA auto_vacuum", [], |row| row.get(0))
            .unwrap();
        assert_eq!(av, 0);
    }

    #[test]
    fn repeated_forgets_and_updates_keep_fts5_compact() {
        let (mut index, _scratch) = index();
        // Seed a realistic baseline across many distinct terms so words_data spans dozens of
        // FTS5 pages before repeated ephemeral-agent churn begins.
        let baseline: Vec<Row> = (1..=1_500_i64)
            .map(|n| {
                row(
                    &format!("b-{n}"),
                    10_000 + n,
                    u64::try_from(n).unwrap(),
                    &format!(
                        "baseline message {n} tok{} tok{} trondheim harbour oslo bergen stavanger word{n}a word{n}b ",
                        n % 503,
                        n % 701
                    )
                    .repeat(4),
                )
            })
            .collect();
        index.apply("kept", &baseline, &mark(1_500)).unwrap();
        index
            .db
            .execute("INSERT INTO words(words) VALUES('optimize')", [])
            .unwrap();
        index.compact().unwrap();

        let words_bytes_before: i64 = index
            .db
            .query_row(
                "SELECT coalesce(sum(length(block)), 0) FROM words_data",
                [],
                |r| r.get(0),
            )
            .unwrap();
        let file_bytes_before = std::fs::metadata(&index.path).unwrap().len();

        // Simulate 40 ephemeral helper agents being indexed, updated with identical text (no-op),
        // and then forgotten. With positive FTS5 merge steps, words_data must not balloon.
        for cycle in 0..40_u64 {
            let helper = format!("helper-{cycle}");
            let base_ts = 50_000 + i64::try_from(cycle * 10).unwrap();
            let helper_rows: Vec<Row> = (0..4_u64)
                .map(|j| {
                    row(
                        &format!("h-{cycle}-{j}"),
                        base_ts + i64::try_from(j).unwrap(),
                        j + 1,
                        &format!("ephemeral helper {cycle} step {j} uniq{cycle}_{j} ").repeat(6),
                    )
                })
                .collect();
            index.apply(&helper, &helper_rows, &mark(4)).unwrap();
            // Re-applying identical text at a higher revision skips FTS5 delete/re-insert.
            let unchanged: Vec<Row> = helper_rows
                .iter()
                .map(|r| Row {
                    revision: r.revision + 10,
                    ..r.clone()
                })
                .collect();
            index.apply(&helper, &unchanged, &mark(14)).unwrap();
            index.forget(&helper).unwrap();
        }
        index.maintain().unwrap();

        let words_bytes_after: i64 = index
            .db
            .query_row(
                "SELECT coalesce(sum(length(block)), 0) FROM words_data",
                [],
                |r| r.get(0),
            )
            .unwrap();
        let file_bytes_after = std::fs::metadata(&index.path).unwrap().len();
        assert!(
            words_bytes_after <= words_bytes_before + (words_bytes_before / 4) + 64 * 1024,
            "words_data ballooned after 40 forget cycles: before={words_bytes_before}B after={words_bytes_after}B"
        );
        assert!(
            file_bytes_after <= file_bytes_before + (file_bytes_before / 4) + 256 * 1024,
            "search.db ballooned after 40 forget cycles: before={file_bytes_before}B after={file_bytes_after}B"
        );
        assert_eq!(ids(&mut index, "word42a", &["kept"]), ["b-42"]);
    }

    #[test]
    fn compact_collapses_fragmented_fts5_segments_and_reclaims_freelist() {
        let (mut index, _scratch) = index();
        let baseline: Vec<Row> = (1..=1_500_i64)
            .map(|n| {
                row(
                    &format!("k-{n}"),
                    10_000 + n,
                    u64::try_from(n).unwrap(),
                    &format!(
                        "retained conversation {n} tok{} tok{} fjord harbour word{n}z ",
                        n % 503,
                        n % 701
                    )
                    .repeat(4),
                )
            })
            .collect();
        index.apply("kept", &baseline, &mark(1_500)).unwrap();
        index
            .db
            .execute("INSERT INTO words(words) VALUES('optimize')", [])
            .unwrap();
        index.compact().unwrap();
        let baseline_words: i64 = index
            .db
            .query_row(
                "SELECT coalesce(sum(length(block)), 0) FROM words_data",
                [],
                |r| r.get(0),
            )
            .unwrap();
        let baseline_pages: i64 = index
            .db
            .query_row("PRAGMA page_count", [], |r| r.get(0))
            .unwrap();

        // Reproduce legacy partial-merge fragmentation by forcing small negative merges after
        // ephemeral inserts and deletes.
        for cycle in 0..35_u64 {
            let helper = format!("frag-{cycle}");
            let base_ts = 80_000 + i64::try_from(cycle * 10).unwrap();
            let rows = [row(
                &format!("f-{cycle}"),
                base_ts,
                1,
                &format!("fragmented temp {cycle} payload uniq{cycle} ").repeat(8),
            )];
            index.apply(&helper, &rows, &mark(1)).unwrap();
            index
                .db
                .execute(
                    "DELETE FROM words WHERE rowid IN (SELECT id FROM hit WHERE agent_id = ?1)",
                    [&helper],
                )
                .unwrap();
            index
                .db
                .execute("DELETE FROM hit WHERE agent_id = ?1", [&helper])
                .unwrap();
            index
                .db
                .execute("DELETE FROM agent WHERE agent_id = ?1", [&helper])
                .unwrap();
            index
                .db
                .execute("INSERT INTO words(words, rank) VALUES('merge', -15)", [])
                .unwrap();
        }
        let bloated_words: i64 = index
            .db
            .query_row(
                "SELECT coalesce(sum(length(block)), 0) FROM words_data",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert!(
            bloated_words > baseline_words * 2,
            "expected fragmented words_data > 2x baseline: baseline={baseline_words}B bloated={bloated_words}B"
        );

        index.compact().unwrap();

        let compacted_words: i64 = index
            .db
            .query_row(
                "SELECT coalesce(sum(length(block)), 0) FROM words_data",
                [],
                |r| r.get(0),
            )
            .unwrap();
        let freelist_after: i64 = index
            .db
            .query_row("PRAGMA freelist_count", [], |r| r.get(0))
            .unwrap();
        let pages_after: i64 = index
            .db
            .query_row("PRAGMA page_count", [], |r| r.get(0))
            .unwrap();
        let uv: i64 = index
            .db
            .query_row("PRAGMA user_version", [], |r| r.get(0))
            .unwrap();
        assert!(
            compacted_words <= baseline_words + 16 * 1024,
            "compact() must collapse fragmented words_data back near baseline: baseline={baseline_words}B compacted={compacted_words}B"
        );
        assert_eq!(freelist_after, 0, "compact() must drain freelist pages");
        assert!(
            pages_after <= baseline_pages + 32,
            "compact() must shrink DB pages back near baseline: baseline={baseline_pages} after={pages_after}"
        );
        assert_eq!(uv, 0, "compact() must never alter user_version");
        assert_eq!(ids(&mut index, "word77z", &["kept"]), ["k-77"]);
    }
}
