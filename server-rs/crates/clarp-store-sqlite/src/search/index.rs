use std::collections::HashMap;
use std::path::Path;

use rusqlite::{Connection, OpenFlags, OptionalExtension, params};

#[cfg(test)]
use super::{Asked, Found, SearchReader};
use super::{
    BatchEntry, COMPACT_SEGMENT_THRESHOLD, COMPACT_VACUUM_PAGES, FORGET_VACUUM_PAGES,
    FTS_MERGE_STEP_PAGES, HeldHit, Mark, Row, SAME_MS, SCHEMA, SPILL, SearchError, discard,
    kept_text, private, signed, unsigned,
};

/// The index as its one writer has it.
pub struct SearchIndex {
    pub(super) db: Connection,
    #[cfg(test)]
    pub(super) path: std::path::PathBuf,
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
    pub(super) fn search(&self, asked: Asked<'_>) -> Result<Found, SearchError> {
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
                        let same_text: bool = select_word
                            .query_row([existing.id], |found| {
                                Ok(found
                                    .get_ref(0)?
                                    .as_str()
                                    .ok()
                                    .is_some_and(|stored| stored == text.as_ref()))
                            })
                            .optional()?
                            .unwrap_or(false);
                        if !same_text {
                            delete_word.execute([existing.id])?;
                            insert_word.execute(params![existing.id, text.as_ref()])?;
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
                        insert_word.execute(params![id, text.as_ref()])?;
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
        let _ = self
            .db
            .prepare_cached("INSERT INTO words(words, rank) VALUES('merge', ?1)")
            .and_then(|mut stmt| stmt.execute([FTS_MERGE_STEP_PAGES]));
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
            .prepare_cached(
                "SELECT count(*) FROM (SELECT DISTINCT (id >> 32) FROM words_data WHERE id > 10 LIMIT ?1)",
            )
            .and_then(|mut stmt| stmt.query_row([COMPACT_SEGMENT_THRESHOLD + 1], |row| row.get(0)))
            .unwrap_or(0);
        if fragmented_segments > COMPACT_SEGMENT_THRESHOLD {
            self.db
                .prepare_cached("INSERT INTO words(words) VALUES('optimize')")?
                .execute([])?;
        } else {
            let _ = self
                .db
                .prepare_cached("INSERT INTO words(words, rank) VALUES('merge', ?1)")
                .and_then(|mut stmt| stmt.execute([FTS_MERGE_STEP_PAGES]));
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
        let _ = self.forget_many(&[agent_id])?;
        Ok(())
    }

    /// Removes every row and mark of all `agent_ids` in a single SQLite transaction, followed by
    /// one bounded FTS5 merge, incremental vacuum, and WAL truncation when any hit was removed.
    pub fn forget_many(&mut self, agent_ids: &[&str]) -> Result<usize, SearchError> {
        if agent_ids.is_empty() {
            return Ok(0);
        }
        let tx = self.db.transaction()?;
        let mut removed_hits = 0usize;
        {
            let mut del_words = tx.prepare_cached(
                "DELETE FROM words WHERE rowid IN (SELECT id FROM hit WHERE agent_id = ?1)",
            )?;
            let mut del_hits = tx.prepare_cached("DELETE FROM hit WHERE agent_id = ?1")?;
            let mut del_agent = tx.prepare_cached("DELETE FROM agent WHERE agent_id = ?1")?;
            for &agent_id in agent_ids {
                del_words.execute([agent_id])?;
                removed_hits += del_hits.execute([agent_id])?;
                del_agent.execute([agent_id])?;
            }
        }
        tx.commit()?;
        if removed_hits > 0 {
            // Positive merge count advances only eligible/in-progress FTS5 merges. A negative
            // count would force-start a brand-new partial merge of the lowest level on every
            // forget, piling up duplicate inverted-index segments.
            let _ = self
                .db
                .prepare_cached("INSERT INTO words(words, rank) VALUES('merge', ?1)")
                .and_then(|mut stmt| stmt.execute([FTS_MERGE_STEP_PAGES]));
            let _ = crate::vacuum::drain_incremental_vacuum(&self.db, FORGET_VACUUM_PAGES);
            let _ = crate::vacuum::checkpoint_wal_truncate(&self.db);
        }
        Ok(removed_hits)
    }
}

