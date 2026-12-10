//! Cache for settled chat `/log` responses.

use super::*;

pub(in crate::edge) const LOG_CACHE_MAX: usize = 32;
pub(in crate::edge) const LOG_CACHE_MAX_BYTES: usize = 4 << 20;
pub(in crate::edge) const LOG_CACHE_TOTAL_MAX_BYTES: usize = 4 << 20;
pub(in crate::edge) const LOG_INLINE_DIGEST_MAX: usize = 256 << 10;

#[derive(PartialEq, Eq)]
pub(in crate::edge) struct LogCacheKey {
    pub(in crate::edge) agent_id: String,
    pub(in crate::edge) limited: bool,
    pub(in crate::edge) mutation_epoch: u64,
    pub(in crate::edge) head_revision: u64,
    pub(in crate::edge) after_revision: Option<u64>,
    pub(in crate::edge) limit: usize,
    pub(in crate::edge) before: Option<String>,
    pub(in crate::edge) view_param: Option<String>,
    pub(in crate::edge) include_automated: bool,
    pub(in crate::edge) include_tool_details: bool,
    pub(in crate::edge) budget: bool,
    pub(in crate::edge) coordination: Option<String>,
    pub(in crate::edge) coordination_read: Option<String>,
}

pub(in crate::edge) struct CachedLogEntry {
    pub(in crate::edge) key: LogCacheKey,
    pub(in crate::edge) view: std::sync::Weak<crate::agent::View>,
    pub(in crate::edge) directory: std::sync::Weak<crate::fleet::Directory>,
    pub(in crate::edge) etag: Arc<str>,
    pub(in crate::edge) exact_digest: crate::tagged::ExactDigest,
    pub(in crate::edge) body: axum::body::Bytes,
}

#[derive(Default)]
pub struct LogCache(pub(in crate::edge) Mutex<Vec<CachedLogEntry>>);
