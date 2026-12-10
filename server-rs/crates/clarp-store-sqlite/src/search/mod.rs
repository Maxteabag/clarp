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

use std::borrow::Cow;
use std::fmt::{self, Write as _};
use std::path::Path;

use rusqlite::ErrorCode;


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


mod index;
mod reader;
#[cfg(test)]
mod tests;

pub use index::SearchIndex;
pub use reader::SearchReader;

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
    let estimated: usize = 2 + texts.iter().map(|t| t.len() + 3).sum::<usize>();
    let mut list = String::with_capacity(estimated);
    list.push('[');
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
                    let _ = write!(list, "\\u{:04x}", u32::from(sign));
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
///
/// Borrows `text` with zero allocation on the common path when neither sentinel byte (`\x01`,
/// `\x02`) is present.
fn kept_text(text: &str) -> Cow<'_, str> {
    if !text.as_bytes().iter().any(|&b| b == 1 || b == 2) {
        return Cow::Borrowed(text);
    }
    Cow::Owned(text.replace([OPEN, CLOSE], " "))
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
///
/// Slices directly between `\x01`/`\x02` sentinel byte boundaries instead of pushing char-by-char.
fn parts(snippet: &str) -> Vec<(String, bool)> {
    let mut parts: Vec<(String, bool)> = Vec::new();
    let mut matched = false;
    let mut start = 0usize;
    for (idx, &byte) in snippet.as_bytes().iter().enumerate() {
        let flip = match byte {
            1 => Some(true),
            2 => Some(false),
            _ => None,
        };
        if let Some(now) = flip {
            if idx > start {
                parts.push((snippet[start..idx].to_owned(), matched));
            }
            matched = now;
            start = idx + 1;
        }
    }
    if start < snippet.len() {
        parts.push((snippet[start..].to_owned(), matched));
    }
    parts
}

