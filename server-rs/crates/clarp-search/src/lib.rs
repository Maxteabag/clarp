//! Pure search domain logic: query parsing & validation, FTS5 term escaping/tokenization,
//! cursor parsing, snippet sentinel stripping/splitting, indexability filters, hub signal
//! parsing, and search wire formatting.
//!
//! Zero `clarp-host`, `axum`, or `tokio` dependencies so search domain tests compile and
//! run in milliseconds.

pub mod query;
pub mod wire;

pub use query::{
    AFTER_START, Asking, BREATH, BUSY_AFTER, DEFAULT_LIMIT, EVERY, MAX_INDEXED_TEXT_BYTES,
    MAX_LIMIT, MOST_POSITIONS, NormalizedQuery, PACE, PAGE_SIZE, PURGE_CHUNK,
    QueryValidationError, SLOW_EVERY, SLOW_READ, SNIPPET_CLOSE, SNIPPET_OPEN, SNIPPET_WORDS,
    WRITER_IDLE_SHRINK, Whole, cap_indexed_text, fts_query, json_string_list, normalize_query,
    parse_cursor, strip_snippet_sentinels,
};
pub use wire::{
    HubSearchSignal, SearchAgentMeta, SearchHitInput, SearchMatchedWire, SearchPositionInput,
    SnippetPart, format_search_response, is_agent_indexable, is_agent_resting,
    matches_session_filter, parse_hub_signal, parse_snippet_parts, render_snippet_and_parts,
};

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests;
