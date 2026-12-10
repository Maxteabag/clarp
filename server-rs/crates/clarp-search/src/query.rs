//! Query parsing, filter normalization, FTS5 term escaping, cursor parsing, and text capping.

use std::borrow::Cow;
use std::fmt::{self, Write as _};
use std::time::Duration;

use serde::{Deserialize, Serialize};

/// How many hits a page has when the caller does not specify `limit`.
pub const DEFAULT_LIMIT: usize = 20;
/// Maximum hits returned in one search page.
pub const MAX_LIMIT: usize = 100;
/// Maximum match positions returned for single-chat `positions=1` queries.
pub const MOST_POSITIONS: usize = 2000;
/// How many words a snippet shows around what matched.
pub const SNIPPET_WORDS: i64 = 16;
/// Maximum UTF-8 byte length indexed per individual message row.
pub const MAX_INDEXED_TEXT_BYTES: usize = 32 * 1024;
/// Sentinel marking the start of a matched span inside an FTS5 snippet.
pub const SNIPPET_OPEN: char = '\u{1}';
/// Sentinel marking the end of a matched span inside an FTS5 snippet.
pub const SNIPPET_CLOSE: char = '\u{2}';

/// How many rows one indexer read asks of an agent.
pub const PAGE_SIZE: usize = 200;
/// Maximum removed/unindexable agents purged in one SQLite transaction.
pub const PURGE_CHUNK: usize = 16;
/// Minimum time between two reads of one agent's live changes.
pub const EVERY: Duration = Duration::from_secs(2);
/// Minimum time between two background history pages.
pub const PACE: Duration = Duration::from_millis(250);
/// Pause after reading an agent's changes or purging a chunk.
pub const BREATH: Duration = Duration::from_millis(50);
/// Delay after Host startup before background indexing begins.
pub const AFTER_START: Duration = Duration::from_secs(5);
/// Idle interval before the search writer shrinks its SQLite page cache.
pub const WRITER_IDLE_SHRINK: Duration = Duration::from_secs(30);
/// How long an agent with unread history may stay busy before slow-rate reads begin.
pub const BUSY_AFTER: Duration = Duration::from_secs(10 * 60);
/// Slow-rate history interval for continuously working agents.
pub const SLOW_EVERY: Duration = Duration::from_secs(60);
/// Page-read duration above which a working agent's next slow-rate minute is skipped.
pub const SLOW_READ: Duration = Duration::from_millis(500);

/// Raw query parameters accepted by `GET /search` and `clarp-admin search`.
#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Asking {
    pub q: Option<String>,
    pub session: Option<String>,
    pub limit: Option<usize>,
    pub before: Option<String>,
    /// `1` or `true`: with `session`, where each matching row of that chat stands.
    pub positions: Option<String>,
}

/// How much aggregate match metadata a search should compute alongside its page of hits.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum Whole {
    #[default]
    Not,
    Count,
    Positions,
}

/// Validated, normalized search query ready for index execution.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NormalizedQuery {
    pub words: String,
    pub limit: usize,
    pub session: Option<String>,
    pub before: Option<String>,
    pub whole: Whole,
}

/// Pure validation failure for a malformed search request (maps to HTTP 400).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct QueryValidationError {
    pub message: &'static str,
}

impl fmt::Display for QueryValidationError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.message)
    }
}

impl std::error::Error for QueryValidationError {}

/// Validates and normalizes `GET /search` query parameters with exact wire error messages.
pub fn normalize_query(asking: &Asking) -> Result<NormalizedQuery, QueryValidationError> {
    let words = asking.q.clone().unwrap_or_default();
    if words.trim().is_empty() {
        return Err(QueryValidationError {
            message: "q is required",
        });
    }
    let limit = asking.limit.unwrap_or(DEFAULT_LIMIT).clamp(1, MAX_LIMIT);
    let session = asking
        .session
        .as_deref()
        .map(str::trim)
        .filter(|session| !session.is_empty())
        .map(str::to_owned);
    let positions = match asking.positions.as_deref().map(str::trim) {
        None | Some("" | "0" | "false") => false,
        Some("1" | "true") => true,
        Some(_) => {
            return Err(QueryValidationError {
                message: "positions must be 1 or 0",
            });
        }
    };
    if positions && session.is_none() {
        return Err(QueryValidationError {
            message: "positions needs session",
        });
    }
    let whole = match (session.is_some(), positions) {
        (false, _) => Whole::Not,
        (true, false) => Whole::Count,
        (true, true) => Whole::Positions,
    };
    Ok(NormalizedQuery {
        words,
        limit,
        session,
        before: asking.before.clone(),
        whole,
    })
}

/// Converts user-typed search words into an FTS5 prefix-AND query (`"term1"* "term2"*`).
/// Strips embedded quotes and drops tokens with no alphanumeric characters.
/// Returns `None` when no searchable token remains.
pub fn fts_query(words: &str) -> Option<String> {
    let terms: Vec<String> = words
        .split_whitespace()
        .map(|word| word.replace('"', ""))
        .filter(|word| word.chars().any(char::is_alphanumeric))
        .map(|word| format!("\"{word}\"*"))
        .collect();
    (!terms.is_empty()).then(|| terms.join(" "))
}

/// Parses a positive integer pagination cursor from a previous search response.
pub fn parse_cursor(text: &str) -> Result<i64, &'static str> {
    text.trim()
        .parse()
        .ok()
        .filter(|id: &i64| *id > 0)
        .ok_or("unknown search cursor")
}

/// Strips snippet match sentinel characters (`\x01`, `\x02`) before indexing text.
/// Zero-allocation borrow when neither sentinel is present.
pub fn strip_snippet_sentinels(text: &str) -> Cow<'_, str> {
    if !text.as_bytes().iter().any(|&b| b == 1 || b == 2) {
        return Cow::Borrowed(text);
    }
    Cow::Owned(text.replace([SNIPPET_OPEN, SNIPPET_CLOSE], " "))
}

/// Caps a single indexed message body at [`MAX_INDEXED_TEXT_BYTES`] on a valid UTF-8 boundary.
pub fn cap_indexed_text(mut text: String) -> String {
    if text.len() <= MAX_INDEXED_TEXT_BYTES {
        return text;
    }
    let mut end = MAX_INDEXED_TEXT_BYTES;
    while end > 0 && !text.is_char_boundary(end) {
        end -= 1;
    }
    text.truncate(end);
    text
}

/// Encodes a slice of strings as a compact JSON string array (e.g. for SQLite `json_each`).
pub fn json_string_list(texts: &[String]) -> String {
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
