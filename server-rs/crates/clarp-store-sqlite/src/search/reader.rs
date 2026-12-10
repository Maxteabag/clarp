use std::cmp::Reverse;
use std::collections::BinaryHeap;
use std::path::Path;

use rusqlite::{Connection, ErrorCode, OpenFlags, OptionalExtension, params};

use super::{
    Asked, COUNT_IN_CHAT, COUNT_IN_SINGLE_CHAT, Found, Hit, MATCHES_IN_CHAT,
    MATCHES_IN_SINGLE_CHAT, MOST, MOST_POSITIONS, Matched, Position, SNIPPET_WORDS, SearchError,
    Whole, cursor, fts_query, json_list, parts, unsigned,
};

/// A search's own connection to the index, read-only.
pub struct SearchReader {
    pub(super) db: Connection,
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
        let mut hits = Vec::with_capacity(limit + 1);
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
                    let snippet = row.get_ref(6)?.as_str()?;
                    Ok((
                        row.get::<_, i64>(0)?,
                        Hit {
                            agent_id: row.get(1)?,
                            row_id: row.get(2)?,
                            role: row.get(3)?,
                            ts_ms: row.get(4)?,
                            revision: unsigned(row.get(5)?),
                            parts: parts(snippet),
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
    let mut newest: BinaryHeap<Reverse<(i64, u64, String)>> =
        BinaryHeap::with_capacity(keep.min(64));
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
pub(super) fn not_yet() -> Found {
    Found {
        partial: true,
        ..Found::default()
    }
}

