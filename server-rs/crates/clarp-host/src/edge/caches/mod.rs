//! The caches of the read routes: a settled chat's `/log`, the agents' snapshot (whole and
//! scoped), one agent's row, the hot read routes and the model options, each keyed by what
//! makes its answer, so an unchanged poll is answered 304 or from bytes made once.

use super::*;

mod hot_routes;
mod log;
mod models;
mod snapshot;

pub(super) use hot_routes::*;
pub use log::*;
pub(super) use models::*;
pub use snapshot::*;

/// Tracks `crate::quota::Rows` across `quota::rows()` reads without suffering from
/// `quota::Desk::looked()` bumping `limits.version()` on read-only probes.
#[derive(Default)]
pub(in crate::edge) struct QuotaTracker {
    pub(in crate::edge) last_seen_version: u64,
    pub(in crate::edge) content_epoch: u64,
    pub(in crate::edge) rows: Option<Arc<crate::quota::Rows>>,
}

impl QuotaTracker {
    pub(in crate::edge) fn current_epoch(&self, limits_version: u64) -> Option<u64> {
        (self.rows.is_some() && self.last_seen_version == limits_version)
            .then_some(self.content_epoch)
    }

    pub(in crate::edge) fn content_epoch(&self) -> u64 {
        self.content_epoch
    }

    pub(in crate::edge) fn matches(
        &self,
        limits_version: u64,
        expected_content_epoch: u64,
    ) -> bool {
        self.rows.is_some()
            && self.last_seen_version == limits_version
            && self.content_epoch == expected_content_epoch
    }

    pub(in crate::edge) fn record(
        &mut self,
        rows: Arc<crate::quota::Rows>,
        limits_before: u64,
        limits_after: u64,
    ) -> Option<u64> {
        // `quota::rows()` calls `Desk::looked()` twice (Codex + Claude). Only bless the new
        // version when no concurrent external quota write raced with our read.
        if limits_after != limits_before.wrapping_add(2) {
            return None;
        }
        if self.rows.as_deref() != Some(rows.as_ref()) {
            self.content_epoch = self.content_epoch.wrapping_add(1).max(1);
            self.rows = Some(rows);
        }
        self.last_seen_version = limits_after;
        Some(self.content_epoch)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(in crate::edge) struct DirStamp {
    pub(in crate::edge) dev: u64,
    pub(in crate::edge) ino: u64,
    pub(in crate::edge) mtime_sec: i64,
    pub(in crate::edge) mtime_nsec: i64,
    pub(in crate::edge) ctime_sec: i64,
    pub(in crate::edge) ctime_nsec: i64,
}

pub(in crate::edge) fn dir_stamp_if_quiet(path: &std::path::Path) -> Option<Option<DirStamp>> {
    use std::os::unix::fs::MetadataExt as _;
    let meta = match std::fs::metadata(path) {
        Ok(meta) if meta.is_dir() => meta,
        Ok(_) => return Some(None),
        Err(err)
            if matches!(
                err.kind(),
                std::io::ErrorKind::NotFound
                    | std::io::ErrorKind::PermissionDenied
                    | std::io::ErrorKind::NotADirectory
            ) =>
        {
            return Some(None);
        }
        Err(_) => return None,
    };
    if let Ok(modified) = meta.modified()
        && let Ok(age) = SystemTime::now().duration_since(modified)
        && age < Duration::from_millis(50)
    {
        return None;
    }
    Some(Some(DirStamp {
        dev: meta.dev(),
        ino: meta.ino(),
        mtime_sec: meta.mtime(),
        mtime_nsec: meta.mtime_nsec(),
        ctime_sec: meta.ctime(),
        ctime_nsec: meta.ctime_nsec(),
    }))
}

/// ABA-safe identity comparison for live `Weak<T>` handles obtained via `Arc::downgrade`.
/// Because a live `Weak<T>` pins the `ArcInner<T>` allocation at its address until dropped,
/// pointer equality against a live `&Arc<T>` cannot suffer ABA and avoids touching the
/// control block's atomic refcount cache line.
pub(in crate::edge) fn weak_arc_eq<T>(kept: &std::sync::Weak<T>, live: &Arc<T>) -> bool {
    std::ptr::eq(kept.as_ptr(), Arc::as_ptr(live))
}

pub(in crate::edge) fn opt_weak_arc_eq<T>(
    kept: Option<&std::sync::Weak<T>>,
    live: Option<&Arc<T>>,
) -> bool {
    match (kept, live) {
        (None, None) => true,
        (Some(k), Some(l)) => weak_arc_eq(k, l),
        _ => false,
    }
}

pub(in crate::edge) fn fnv1a_u64(mut hash: u64, bytes: &[u8]) -> u64 {
    for &byte in bytes {
        hash ^= u64::from(byte);
        hash = hash.wrapping_mul(0x100000001b3);
    }
    hash
}

pub(crate) fn is_owner_reader(principal: &Principal, headers: &HeaderMap) -> bool {
    matches!(
        principal,
        Principal::Administrator | Principal::Device { .. }
    ) && headers
        .get(crate::turn_identity::HEADER)
        .and_then(|value| value.to_str().ok())
        .is_none_or(|token| token.trim().is_empty())
        && !crate::coordination::from_a_peer(headers)
}

/// Zero-allocation `If-None-Match` check across one or more header values.
pub(crate) fn if_none_match_hits(headers: &HeaderMap, tag: &str) -> bool {
    headers
        .get_all(header::IF_NONE_MATCH)
        .iter()
        .filter_map(|value| value.to_str().ok())
        .any(|held| crate::tagged::matches(held, tag))
}

pub(in crate::edge) fn header_values_match_etag(values: &[HeaderValue], tag: &str) -> bool {
    values
        .iter()
        .filter_map(|value| value.to_str().ok())
        .any(|held| crate::tagged::matches(held, tag))
}

pub(in crate::edge) fn claude_config_dir(home: &std::path::Path) -> std::path::PathBuf {
    std::env::var_os("CLAUDE_CONFIG_DIR")
        .filter(|dir| !dir.is_empty())
        .map(std::path::PathBuf::from)
        .unwrap_or_else(|| home.join(".claude"))
}

/// Stack-allocated 6-slot array of quota auth file stamps (avoids a heap `Vec` per snapshot poll).
pub(in crate::edge) type QuotaAuthStamps = [Option<crate::owner::FileStamp>; 6];

pub(in crate::edge) fn quota_auth_stamps_array(home: &std::path::Path) -> Option<QuotaAuthStamps> {
    let claude_dir = claude_config_dir(home);
    let claude_named = std::env::var_os("CLAUDE_CONFIG_FILE")
        .filter(|p| !p.is_empty())
        .map(std::path::PathBuf::from);
    let claude_parent_json = claude_dir.parent().map(|p| p.join(".claude.json"));
    let codex_dir = crate::past::codex_home(home);
    Some([
        crate::owner::FileStamp::snapshot_stamp(claude_named.as_deref())?,
        crate::owner::FileStamp::snapshot_stamp(Some(&claude_dir.join(".claude.json")))?,
        crate::owner::FileStamp::snapshot_stamp(claude_parent_json.as_deref())?,
        crate::owner::FileStamp::snapshot_stamp(Some(
            &claude_dir.join("profiles/.current_profile"),
        ))?,
        crate::owner::FileStamp::snapshot_stamp(Some(&claude_dir.join(".credentials.json")))?,
        crate::owner::FileStamp::snapshot_stamp(Some(&codex_dir.join("auth.json")))?,
    ])
}

pub(in crate::edge) fn push_quota_auth_stamps(
    home: &std::path::Path,
    stamps: &mut Vec<Option<crate::owner::FileStamp>>,
) -> Option<()> {
    stamps.extend_from_slice(&quota_auth_stamps_array(home)?);
    Some(())
}

pub(in crate::edge) fn quota_auth_stamps() -> Option<QuotaAuthStamps> {
    let home = crate::config::home();
    quota_auth_stamps_array(&home)
}

pub(in crate::edge) fn faces_dir_stamps(app: &App) -> Option<(Option<DirStamp>, Option<DirStamp>)> {
    let Some(root) = app.config.static_dir.as_deref() else {
        return Some((None, None));
    };
    let avatars = dir_stamp_if_quiet(&root.join("avatars"))?;
    let janitors = dir_stamp_if_quiet(&root.join("janitor-avatars"))?;
    Some((avatars, janitors))
}

pub(in crate::edge) fn push_stamp(
    stamps: &mut Vec<Option<crate::owner::FileStamp>>,
    path: Option<&std::path::Path>,
) -> Option<()> {
    stamps.push(crate::owner::FileStamp::snapshot_stamp(path)?);
    Some(())
}

pub(in crate::edge) fn cached_snapshot_response(
    etag: &str,
    exact_digest: crate::tagged::ExactDigest,
    body: axum::body::Bytes,
) -> Response {
    let mut response = Response::builder()
        .status(StatusCode::OK)
        .header(header::CONTENT_TYPE, "application/json")
        .header(header::CACHE_CONTROL, crate::tagged::KEEP)
        .body(axum::body::Body::from(body))
        .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response());
    if let Some(value) = crate::tagged::weak_etag_header(etag) {
        response.headers_mut().insert(header::ETAG, value);
    }
    response.extensions_mut().insert(exact_digest);
    response
}
