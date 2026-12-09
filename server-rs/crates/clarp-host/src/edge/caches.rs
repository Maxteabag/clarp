//! The caches of the read routes: a settled chat's `/log`, the agents' snapshot (whole and
//! scoped), one agent's row, the hot read routes and the model options, each keyed by what
//! makes its answer, so an unchanged poll is answered 304 or from bytes made once.

use super::*;

pub(super) const LOG_CACHE_MAX: usize = 32;
pub(super) const LOG_CACHE_MAX_BYTES: usize = 4 << 20;
pub(super) const LOG_CACHE_TOTAL_MAX_BYTES: usize = 4 << 20;
pub(super) const LOG_INLINE_DIGEST_MAX: usize = 256 << 10;

#[derive(PartialEq, Eq)]
pub(super) struct LogCacheKey {
    pub(super) agent_id: String,
    pub(super) limited: bool,
    pub(super) mutation_epoch: u64,
    pub(super) head_revision: u64,
    pub(super) after_revision: Option<u64>,
    pub(super) limit: usize,
    pub(super) before: Option<String>,
    pub(super) view_param: Option<String>,
    pub(super) include_automated: bool,
    pub(super) include_tool_details: bool,
    pub(super) budget: bool,
    pub(super) coordination: Option<String>,
    pub(super) coordination_read: Option<String>,
}

pub(super) struct CachedLogEntry {
    pub(super) key: LogCacheKey,
    pub(super) view: std::sync::Weak<crate::agent::View>,
    pub(super) directory: std::sync::Weak<crate::fleet::Directory>,
    pub(super) etag: String,
    pub(super) exact_digest: crate::tagged::ExactDigest,
    pub(super) body: axum::body::Bytes,
}

#[derive(Default)]
pub struct LogCache(pub(super) Mutex<Vec<CachedLogEntry>>);

pub(super) const SNAPSHOT_CACHE_MAX: usize = 8;
pub(super) const SNAPSHOT_CACHE_TOTAL_MAX_BYTES: usize = 8 << 20;
pub(super) const SCOPED_SNAPSHOT_CACHE_MAX: usize = 4;
pub(super) const SCOPED_SNAPSHOT_CACHE_TOTAL_MAX_BYTES: usize = 4 << 20;
pub(super) const SNAPSHOT_TTL_QUIET_MS: i64 = 60_000;
pub(super) const ONE_AGENT_CACHE_MAX: usize = 32;
pub(super) const BG_JOBS_CACHE_MAX: usize = 4;
pub(super) const BG_JOBS_TTL_QUIET_MS: i64 = 15_000;
pub(super) const BG_JOBS_TTL_ACTIVE_MS: i64 = 1_000;
pub(super) const HOT_ROUTE_CACHE_MAX: usize = 16;
pub(super) const HOT_ROUTE_CACHE_MAX_BYTES: usize = 4 << 20;
pub(super) const HOT_ROUTE_CACHE_TOTAL_MAX_BYTES: usize = 4 << 20;
pub(super) const MODEL_OPTIONS_TTL_MS: i64 = 300_000;
/// Bounded wait budget for a cold `/agent-model-options` live CLI probe when no disk cache
/// exists yet. Fast local/test probes complete in ~10-40 ms and return live discovery on the
/// first request; slow external CLIs continue in the background while the HTTP caller receives
/// an immediate file/catalogue baseline and subsequent requests hit RAM in <1 ms.
pub(super) const MODEL_OPTIONS_COLD_WAIT: Duration = Duration::from_millis(400);
pub(super) const MODEL_OPTIONS_DISK_CACHE_FILE: &str = "model-options-cache.json";
pub(super) const MODEL_OPTIONS_DISK_SCHEMA: u32 = 1;
pub(super) const HARNESS_PROVIDERS_TTL_MS: i64 = 30_000;
pub(super) const BACKEND_USAGE_TTL_MS: i64 = 10_000;

/// Tracks `crate::quota::Rows` across `quota::rows()` reads without suffering from
/// `quota::Desk::looked()` bumping `limits.version()` on read-only probes.
#[derive(Default)]
pub(super) struct QuotaTracker {
    pub(super) last_seen_version: u64,
    pub(super) content_epoch: u64,
    pub(super) rows: Option<Arc<crate::quota::Rows>>,
}

impl QuotaTracker {
    pub(super) fn current_epoch(&self, limits_version: u64) -> Option<u64> {
        (self.rows.is_some() && self.last_seen_version == limits_version)
            .then_some(self.content_epoch)
    }

    pub(super) fn content_epoch(&self) -> u64 {
        self.content_epoch
    }

    pub(super) fn matches(&self, limits_version: u64, expected_content_epoch: u64) -> bool {
        self.rows.is_some()
            && self.last_seen_version == limits_version
            && self.content_epoch == expected_content_epoch
    }

    pub(super) fn record(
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
pub(super) struct DirStamp {
    pub(super) dev: u64,
    pub(super) ino: u64,
    pub(super) mtime_sec: i64,
    pub(super) mtime_nsec: i64,
    pub(super) ctime_sec: i64,
    pub(super) ctime_nsec: i64,
}

pub(super) fn dir_stamp_if_quiet(path: &std::path::Path) -> Option<Option<DirStamp>> {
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

pub(super) struct CachedCallsProbe {
    pub(super) root: std::path::PathBuf,
    pub(super) dir_stamp: DirStamp,
    pub(super) kept_epoch: u64,
    pub(super) mutation_epoch: u64,
    pub(super) child_stamps: Vec<(std::path::PathBuf, Option<crate::owner::FileStamp>)>,
    pub(super) hash: u64,
}

#[derive(PartialEq, Eq)]
pub(super) struct SnapshotCacheKey {
    pub(super) without_archived: bool,
    pub(super) limited: bool,
    pub(super) directory_epoch: u64,
    pub(super) computer_jobs_epoch: u64,
    pub(super) janitors_kept_epoch: u64,
    pub(super) quota_epoch: u64,
    pub(super) seats_told: bool,
    pub(super) teams_version: u64,
    pub(super) calls_hash: u64,
    pub(super) owners_stamp: Option<crate::owner::FileStamp>,
    pub(super) forks_stamp: Option<crate::owner::FileStamp>,
    pub(super) mcp_servers: Arc<Vec<String>>,
    pub(super) quota_auth_stamps: Vec<Option<crate::owner::FileStamp>>,
    pub(super) faces_stamps: (Option<DirStamp>, Option<DirStamp>),
    pub(super) voice_names_sig: Option<String>,
    pub(super) ears_profile: (String, String, String),
}

pub(super) struct SnapshotCacheProbe {
    pub(super) key: SnapshotCacheKey,
    pub(super) quota_ready: bool,
    pub(super) availability_quota: Arc<crate::quota::Rows>,
    pub(super) cartesia_voices: Option<Arc<Vec<Value>>>,
    pub(super) calls_taking: Option<(HashSet<String>, HashSet<String>)>,
}

pub(super) struct CachedSnapshot {
    pub(super) key: SnapshotCacheKey,
    pub(super) directory: std::sync::Weak<Directory>,
    pub(super) availability_quota: std::sync::Weak<crate::quota::Rows>,
    pub(super) cartesia_voices: Option<std::sync::Weak<Vec<Value>>>,
    pub(super) views: Vec<std::sync::Weak<crate::agent::View>>,
    pub(super) alive_hash: u64,
    pub(super) etag: String,
    pub(super) exact_digest: crate::tagged::ExactDigest,
    pub(super) body: axum::body::Bytes,
    pub(super) cached_at_ms: i64,
    pub(super) ttl_ms: i64,
}

/// Post-`bound_privacy` cached `/agents/snapshot` entry strictly keyed by `tagged::Caller`
/// so non-owner readers (`Reader::Agent`, `Reader::Unknown`, `Reader::Elsewhere`) reuse
/// pre-serialized blanked bytes without any cross-caller privacy leakage.
pub(super) struct ScopedCachedSnapshot {
    pub(super) caller: crate::tagged::Caller,
    pub(super) key: SnapshotCacheKey,
    pub(super) directory: std::sync::Weak<Directory>,
    pub(super) availability_quota: std::sync::Weak<crate::quota::Rows>,
    pub(super) cartesia_voices: Option<std::sync::Weak<Vec<Value>>>,
    pub(super) views: Vec<std::sync::Weak<crate::agent::View>>,
    pub(super) alive_hash: u64,
    pub(super) etag: String,
    pub(super) exact_digest: crate::tagged::ExactDigest,
    pub(super) body: axum::body::Bytes,
    pub(super) cached_at_ms: i64,
    pub(super) ttl_ms: i64,
}

#[derive(Clone)]
pub(super) struct SnapshotCacheHint {
    pub(super) ttl_ms: i64,
    pub(super) directory: Arc<Directory>,
    pub(super) cached_at_ms: i64,
    pub(super) quota_epoch: Option<u64>,
    pub(super) limits_after: u64,
}

#[derive(PartialEq, Eq)]
pub(super) struct OneAgentCacheKey {
    pub(super) agent_id: String,
    pub(super) limited: bool,
    pub(super) directory_epoch: u64,
    pub(super) computer_jobs_epoch: u64,
    pub(super) janitors_kept_epoch: u64,
    pub(super) alive_ms: Option<i64>,
    pub(super) quota_epoch: u64,
    pub(super) seats_told: bool,
    pub(super) teams_version: u64,
    pub(super) calls_hash: u64,
    pub(super) owners_stamp: Option<crate::owner::FileStamp>,
    pub(super) forks_stamp: Option<crate::owner::FileStamp>,
    pub(super) quota_auth_stamps: Vec<Option<crate::owner::FileStamp>>,
    pub(super) faces_stamps: (Option<DirStamp>, Option<DirStamp>),
    pub(super) voice_names_sig: Option<String>,
    pub(super) ears_profile: (String, String, String),
}

pub(super) struct CachedOneAgent {
    pub(super) key: OneAgentCacheKey,
    pub(super) directory: std::sync::Weak<Directory>,
    pub(super) availability_quota: std::sync::Weak<crate::quota::Rows>,
    pub(super) cartesia_voices: Option<std::sync::Weak<Vec<Value>>>,
    pub(super) view: std::sync::Weak<crate::agent::View>,
    pub(super) descendants: Vec<(usize, std::sync::Weak<crate::agent::View>)>,
    pub(super) etag: String,
    pub(super) exact_digest: crate::tagged::ExactDigest,
    pub(super) body: axum::body::Bytes,
    pub(super) cached_at_ms: i64,
    pub(super) ttl_ms: i64,
}

pub(super) struct CachedBackgroundJobs {
    pub(super) limited: bool,
    pub(super) snapshot_revision: u64,
    pub(super) directory: std::sync::Weak<Directory>,
    pub(super) etag: String,
    pub(super) exact_digest: crate::tagged::ExactDigest,
    pub(super) body: axum::body::Bytes,
    pub(super) cached_at_ms: i64,
    pub(super) ttl_ms: i64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum HotRouteKind {
    ModelOptions,
    HarnessProviders,
    BackendUsage,
}

#[derive(Clone, PartialEq, Eq)]
pub(super) struct HotRouteKey {
    pub(super) kind: HotRouteKind,
    pub(super) query: String,
    pub(super) accounts: bool,
    pub(super) mutation_epoch: u64,
    pub(super) directory_epoch: u64,
    pub(super) seats_told: bool,
    pub(super) models_generation: u64,
    pub(super) usage_epoch: u64,
    pub(super) kept_epoch: u64,
    pub(super) stamps: Vec<Option<crate::owner::FileStamp>>,
}

pub(super) struct CachedHotRoute {
    pub(super) key: HotRouteKey,
    pub(super) limits_version: u64,
    pub(super) quota_content_epoch: u64,
    pub(super) from_disk: bool,
    pub(super) directory: std::sync::Weak<Directory>,
    pub(super) availability_quota: std::sync::Weak<crate::quota::Rows>,
    pub(super) etag: String,
    pub(super) exact_digest: crate::tagged::ExactDigest,
    pub(super) body: axum::body::Bytes,
    pub(super) cached_at_ms: i64,
    pub(super) ttl_ms: i64,
}

#[derive(Serialize, Deserialize)]
pub(super) struct PersistedModelOptions {
    pub(super) schema_version: u32,
    pub(super) host_contract: u64,
    pub(super) deployed_version: String,
    pub(super) seats_told: bool,
    pub(super) keeps_sign_in: bool,
    pub(super) stamps_sig: String,
    pub(super) saved_at_ms: i64,
    pub(super) body_json: String,
}

pub(super) type CachedMcpServers = (Option<crate::owner::FileStamp>, Arc<Vec<String>>);

#[derive(Default)]
pub struct SnapshotCache {
    pub(super) snapshots: Mutex<Vec<CachedSnapshot>>,
    pub(super) scoped_snapshots: Mutex<Vec<ScopedCachedSnapshot>>,
    pub(super) one_agent: Mutex<Vec<CachedOneAgent>>,
    pub(super) background_jobs: Mutex<Vec<CachedBackgroundJobs>>,
    pub(super) snapshot_delta: crate::delta::KeyedDeltaLog,
    pub(super) jobs_delta: crate::delta::KeyedDeltaLog,
    pub(super) hot_routes: Mutex<Vec<CachedHotRoute>>,
    pub(super) quota_tracker: Mutex<QuotaTracker>,
    pub(super) calls_probe: Mutex<Option<CachedCallsProbe>>,
    pub(super) mcp_cache: Mutex<Option<CachedMcpServers>>,
    pub(super) mutation_epoch: AtomicU64,
    pub(super) model_options_refreshing: AtomicBool,
    pub(super) model_options_disk_loaded: AtomicBool,
    pub(super) snapshot_fill: tokio::sync::Mutex<()>,
    pub(super) scoped_snapshot_fill: tokio::sync::Mutex<()>,
    pub(super) model_options_fill: tokio::sync::Mutex<()>,
    pub(super) harness_providers_fill: tokio::sync::Mutex<()>,
    pub(super) backend_usage_fill: tokio::sync::Mutex<()>,
}

impl SnapshotCache {
    pub(super) fn quota_epoch(&self, limits_version: u64) -> Option<u64> {
        self.quota_tracker
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .current_epoch(limits_version)
    }

    pub(super) fn quota_content_epoch(&self) -> u64 {
        self.quota_tracker
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .content_epoch()
    }

    pub(super) fn quota_matches(&self, limits_version: u64, expected_content_epoch: u64) -> bool {
        self.quota_tracker
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .matches(limits_version, expected_content_epoch)
    }

    pub(super) fn record_quota_rows(
        &self,
        rows: Arc<crate::quota::Rows>,
        limits_before: u64,
        limits_after: u64,
    ) -> Option<u64> {
        self.quota_tracker
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .record(rows, limits_before, limits_after)
    }
}

/// ABA-safe identity comparison for live `Weak<T>` handles obtained via `Arc::downgrade`.
/// Because a live `Weak<T>` pins the `ArcInner<T>` allocation at its address until dropped,
/// pointer equality against a live `&Arc<T>` cannot suffer ABA and avoids touching the
/// control block's atomic refcount cache line.
pub(super) fn weak_arc_eq<T>(kept: &std::sync::Weak<T>, live: &Arc<T>) -> bool {
    std::ptr::eq(kept.as_ptr(), Arc::as_ptr(live))
}

pub(super) fn opt_weak_arc_eq<T>(kept: Option<&std::sync::Weak<T>>, live: Option<&Arc<T>>) -> bool {
    match (kept, live) {
        (None, None) => true,
        (Some(k), Some(l)) => weak_arc_eq(k, l),
        _ => false,
    }
}

/// Returns `last_alive_ms` only when it actually affects the serialized availability row
/// (`state == "busy"` or `state == "unresponsive"`). Normal `"ok"` live turns omit `last_alive_ms`
/// and are bounded by `row_next_transition_ms` (`alive + UNRESPONSIVE_AFTER_MS`), so
/// streaming output tokens never bust the snapshot cache.
pub(super) fn relevant_alive_ms(
    member: &Member,
    view: &crate::agent::View,
    now_ms: i64,
) -> Option<i64> {
    let live = view.status.live.as_ref()?;
    let alive = member.agent.last_alive_ms()?;
    let waits = view.owner_waits.steer.is_some()
        || view.owner_waits.after_turn.is_some()
        || view.owner_waits.take_over.is_some();
    let unresponsive = !live.stopping
        && now_ms.saturating_sub(alive) >= crate::availability::UNRESPONSIVE_AFTER_MS;
    (waits || unresponsive).then_some(alive)
}

pub(super) fn views_and_alive_match(
    kept: &[std::sync::Weak<crate::agent::View>],
    kept_alive_hash: u64,
    directory: &Directory,
    now_ms: i64,
) -> bool {
    let total = directory.members.len() + directory.janitors.len();
    if kept.len() != total {
        return false;
    }
    let mut alive_hash: u64 = 0xcbf29ce484222325;
    for (idx, (weak, member)) in kept
        .iter()
        .zip(directory.members.iter().chain(&directory.janitors))
        .enumerate()
    {
        let current = member.agent.view();
        if !weak_arc_eq(weak, &current) {
            return false;
        }
        if current.status.live.is_some()
            && let Some(alive) = relevant_alive_ms(member, &current, now_ms)
        {
            alive_hash = fnv1a_u64(alive_hash, &(idx as u64).to_le_bytes());
            alive_hash = fnv1a_u64(alive_hash, &alive.to_le_bytes());
        }
    }
    alive_hash == kept_alive_hash
}

pub(super) fn collect_views_and_alive(
    directory: &Directory,
    now_ms: i64,
) -> (Vec<std::sync::Weak<crate::agent::View>>, u64) {
    let mut views = Vec::with_capacity(directory.members.len() + directory.janitors.len());
    let mut alive_hash: u64 = 0xcbf29ce484222325;
    for (idx, member) in directory
        .members
        .iter()
        .chain(&directory.janitors)
        .enumerate()
    {
        let current = member.agent.view();
        if current.status.live.is_some()
            && let Some(alive) = relevant_alive_ms(member, &current, now_ms)
        {
            alive_hash = fnv1a_u64(alive_hash, &(idx as u64).to_le_bytes());
            alive_hash = fnv1a_u64(alive_hash, &alive.to_le_bytes());
        }
        views.push(Arc::downgrade(&current));
    }
    (views, alive_hash)
}

/// Earliest strictly-future timestamp (`> now_ms`) when an agent's availability row can change
/// solely from wall-clock progression. Past deadlines have already settled and stay constant
/// until state or quota changes, so they never clamp cache TTL to 0.
pub(super) fn row_next_transition_ms(
    row: &crate::availability::Availability,
    busy: bool,
    last_alive_ms: Option<i64>,
    now_ms: i64,
) -> Option<i64> {
    let mut earliest: Option<i64> = None;
    let mut consider = |at: i64| {
        if at > now_ms {
            earliest = Some(match earliest {
                Some(prev) => prev.min(at),
                None => at,
            });
        }
    };
    if let Some(back) = row.back_at_ms {
        consider(back);
    }
    match row.state {
        "switching_account" => {
            consider(
                row.since_ms
                    .saturating_add(crate::availability::SWITCH_SHOWN_MS),
            );
        }
        "usage_limit" => {
            consider(
                row.since_ms
                    .saturating_add(crate::availability::REFUSAL_SHOWN_MS),
            );
        }
        _ => {}
    }
    if busy
        && row.state != "unresponsive"
        && let Some(alive) = last_alive_ms
    {
        consider(alive.saturating_add(crate::availability::UNRESPONSIVE_AFTER_MS));
    }
    earliest
}

pub(super) fn snapshot_ttl_ms(
    agents: &[wire::WireAgentRow],
    directory: &Directory,
    now_ms: i64,
) -> i64 {
    let mut ttl = SNAPSHOT_TTL_QUIET_MS;
    for row in agents {
        let busy = row.busy.unwrap_or(false);
        let last_alive = if busy {
            directory
                .by_session_any(&row.session)
                .and_then(|member| member.agent.last_alive_ms())
        } else {
            None
        };
        if let Some(until) = row.snoozed_until {
            ttl = ttl.min(until.saturating_sub(now_ms).max(0));
            if ttl == 0 {
                break;
            }
        }
        if row.pending_decision_count.unwrap_or(0) > 0
            && let Some(member) = directory.by_session_any(&row.session)
            && let Some(expires_at) = member
                .agent
                .view()
                .books
                .artifacts
                .earliest_pending_decision_expiry(now_ms)
        {
            ttl = ttl.min(expires_at.saturating_sub(now_ms).max(0));
            if ttl == 0 {
                break;
            }
        }
        if let Some(availability) = row.availability.as_ref()
            && let Some(next_at) = row_next_transition_ms(availability, busy, last_alive, now_ms)
        {
            ttl = ttl.min(next_at.saturating_sub(now_ms));
            if ttl == 0 {
                break;
            }
        }
    }
    ttl
}

/// Equivalent of [`snapshot_ttl_ms`] for JSON-value agent rows built on the non-owner path.
pub(super) fn snapshot_value_ttl_ms(agents: &[Value], directory: &Directory, now_ms: i64) -> i64 {
    let mut ttl = SNAPSHOT_TTL_QUIET_MS;
    for row in agents {
        let busy = row["busy"].as_bool().unwrap_or(false);
        let session = row["session"].as_str().unwrap_or("");
        let last_alive = if busy {
            directory
                .by_session_any(session)
                .and_then(|member| member.agent.last_alive_ms())
        } else {
            None
        };
        if let Some(until) = row.get("snoozed_until").and_then(Value::as_i64) {
            ttl = ttl.min(until.saturating_sub(now_ms).max(0));
            if ttl == 0 {
                break;
            }
        }
        let Some(avail) = row.get("availability").and_then(Value::as_object) else {
            continue;
        };
        let state = match avail.get("state").and_then(Value::as_str) {
            Some("switching_account") => "switching_account",
            Some("usage_limit") => "usage_limit",
            Some("unresponsive") => "unresponsive",
            Some("restarting") => "restarting",
            Some("busy") => "busy",
            _ => "ok",
        };
        let availability = crate::availability::Availability {
            state,
            text: String::new(),
            since_ms: avail.get("since_ms").and_then(Value::as_i64).unwrap_or(0),
            back_at_ms: avail.get("back_at_ms").and_then(Value::as_i64),
            queue_ahead: 0,
            last_alive_ms: None,
        };
        if let Some(next_at) = row_next_transition_ms(&availability, busy, last_alive, now_ms) {
            ttl = ttl.min(next_at.saturating_sub(now_ms));
            if ttl == 0 {
                break;
            }
        }
    }
    ttl
}

/// Resolves `available_mcp_servers` with a `FileStamp` fast path so Claude CLI writes to
/// `~/.claude.json` do not bust the snapshot cache when the MCP server list is unchanged.
pub(super) async fn resolve_mcp_servers(app: &App) -> Arc<Vec<String>> {
    let claude_json = crate::config::home().join(".claude.json");
    let stamp = crate::owner::FileStamp::snapshot_stamp(Some(&claude_json));
    if let Some(stamp) = stamp {
        let guard = app
            .snapshot_cache
            .mcp_cache
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some((cached_stamp, servers)) = guard.as_ref()
            && *cached_stamp == stamp
        {
            return Arc::clone(servers);
        }
    }
    let servers = Arc::new(
        crate::packed::run_heavy(crate::mcp::available)
            .await
            .unwrap_or_default(),
    );
    if let Some(stamp) = stamp {
        *app.snapshot_cache
            .mcp_cache
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) =
            Some((stamp, Arc::clone(&servers)));
    }
    servers
}

pub(super) fn lookup_owner_snapshot(
    app: &App,
    probe: &SnapshotCacheProbe,
    directory: &Arc<Directory>,
    now_ms: i64,
) -> Option<(String, crate::tagged::ExactDigest, axum::body::Bytes)> {
    let entries = app
        .snapshot_cache
        .snapshots
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    entries
        .iter()
        .find(|entry| {
            entry.key == probe.key
                && now_ms >= entry.cached_at_ms
                && now_ms - entry.cached_at_ms < entry.ttl_ms
                && weak_arc_eq(&entry.directory, directory)
                && weak_arc_eq(&entry.availability_quota, &probe.availability_quota)
                && opt_weak_arc_eq(
                    entry.cartesia_voices.as_ref(),
                    probe.cartesia_voices.as_ref(),
                )
                && views_and_alive_match(&entry.views, entry.alive_hash, directory, now_ms)
        })
        .map(|entry| (entry.etag.clone(), entry.exact_digest, entry.body.clone()))
}

pub(super) fn lookup_scoped_snapshot(
    app: &App,
    caller: &crate::tagged::Caller,
    probe: &SnapshotCacheProbe,
    directory: &Arc<Directory>,
    now_ms: i64,
) -> Option<(String, crate::tagged::ExactDigest, axum::body::Bytes)> {
    let entries = app
        .snapshot_cache
        .scoped_snapshots
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    entries
        .iter()
        .find(|entry| {
            entry.caller == *caller
                && entry.key == probe.key
                && now_ms >= entry.cached_at_ms
                && now_ms - entry.cached_at_ms < entry.ttl_ms
                && weak_arc_eq(&entry.directory, directory)
                && weak_arc_eq(&entry.availability_quota, &probe.availability_quota)
                && opt_weak_arc_eq(
                    entry.cartesia_voices.as_ref(),
                    probe.cartesia_voices.as_ref(),
                )
                && views_and_alive_match(&entry.views, entry.alive_hash, directory, now_ms)
        })
        .map(|entry| (entry.etag.clone(), entry.exact_digest, entry.body.clone()))
}

pub(super) fn store_scoped_snapshot(cache: &SnapshotCache, entry: ScopedCachedSnapshot) {
    if entry.body.len() > SCOPED_SNAPSHOT_CACHE_TOTAL_MAX_BYTES {
        return;
    }
    let mut entries = cache
        .scoped_snapshots
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    entries.retain(|existing| {
        !(existing.caller == entry.caller
            && existing.key.without_archived == entry.key.without_archived)
    });
    let mut total_bytes: usize = entries.iter().map(|existing| existing.body.len()).sum();
    while entries.len() >= SCOPED_SNAPSHOT_CACHE_MAX
        || total_bytes.saturating_add(entry.body.len()) > SCOPED_SNAPSHOT_CACHE_TOTAL_MAX_BYTES
    {
        if entries.is_empty() {
            break;
        }
        let evicted = entries.remove(0);
        total_bytes = total_bytes.saturating_sub(evicted.body.len());
    }
    entries.push(entry);
}

pub(super) fn collect_descendants(
    directory: &Directory,
    root_agent_id: &str,
) -> Vec<(usize, std::sync::Weak<crate::agent::View>)> {
    let mut result = Vec::new();
    let mut stack = vec![root_agent_id];
    let mut visited = HashSet::new();
    visited.insert(root_agent_id);
    while let Some(parent_id) = stack.pop() {
        for (idx, member) in directory.members.iter().enumerate() {
            if member.record.parent_agent_id.as_deref() == Some(parent_id)
                && visited.insert(member.record.agent_id.as_str())
            {
                result.push((idx, Arc::downgrade(&member.agent.view())));
                stack.push(member.record.agent_id.as_str());
            }
        }
    }
    result
}

pub(super) fn descendants_match(
    kept: &[(usize, std::sync::Weak<crate::agent::View>)],
    directory: &Directory,
) -> bool {
    kept.iter().all(|(idx, weak)| {
        directory
            .members
            .get(*idx)
            .is_some_and(|member| weak_arc_eq(weak, &member.agent.view()))
    })
}

pub(super) fn fnv1a_u64(mut hash: u64, bytes: &[u8]) -> u64 {
    for &byte in bytes {
        hash ^= u64::from(byte);
        hash = hash.wrapping_mul(0x100000001b3);
    }
    hash
}

pub(super) fn hash_calls_taking(defaults: &HashSet<String>, available: &HashSet<String>) -> u64 {
    let mut a: Vec<&str> = defaults.iter().map(String::as_str).collect();
    a.sort_unstable();
    let mut b: Vec<&str> = available.iter().map(String::as_str).collect();
    b.sort_unstable();
    let mut hash: u64 = 0xcbf29ce484222325;
    for s in a {
        hash = fnv1a_u64(hash, s.as_bytes());
        hash = fnv1a_u64(hash, &[1]);
    }
    hash = fnv1a_u64(hash, &[0xff]);
    for s in b {
        hash = fnv1a_u64(hash, s.as_bytes());
        hash = fnv1a_u64(hash, &[2]);
    }
    hash
}

/// Fast-path probe for live-call profiles (`agent-live/profiles`), avoiding async Mutex +
/// `spawn_blocking` directory scans when directory/profile file stamps and fleet `kept_epoch`
/// are unchanged.
pub(super) async fn probe_calls_taking(
    app: &App,
    kept_epoch: u64,
    mutation_epoch: u64,
) -> (u64, Option<(HashSet<String>, HashSet<String>)>) {
    let profiles_dir = app.config.data_dir.join("agent-live").join("profiles");
    let dir_stamp = dir_stamp_if_quiet(&profiles_dir);
    if matches!(dir_stamp, Some(None)) {
        return (0, None);
    }
    if let Some(Some(stamp)) = dir_stamp {
        let cached_hash = {
            let guard = app
                .snapshot_cache
                .calls_probe
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            guard.as_ref().and_then(|entry| {
                (entry.root == profiles_dir
                    && entry.dir_stamp == stamp
                    && entry.kept_epoch == kept_epoch
                    && entry.mutation_epoch == mutation_epoch
                    && entry.child_stamps.iter().all(|(path, expected)| {
                        crate::owner::FileStamp::snapshot_stamp(Some(path.as_path()))
                            == Some(*expected)
                    }))
                .then_some(entry.hash)
            })
        };
        if let Some(hash) = cached_hash {
            return (hash, None);
        }
    }
    let taking = app.calls.taking(app).await;
    let hash = hash_calls_taking(&taking.0, &taking.1);
    if let Some(Some(stamp)) = dir_stamp
        && let Ok(entries) = std::fs::read_dir(&profiles_dir)
    {
        let mut child_stamps = Vec::new();
        let mut ok = true;
        for entry in entries.take(65) {
            if child_stamps.len() >= 64 {
                ok = false;
                break;
            }
            let Ok(entry) = entry else {
                ok = false;
                break;
            };
            if entry.file_type().is_ok_and(|ft| ft.is_dir()) {
                let path = entry.path().join("profile.json");
                let Some(file_stamp) = crate::owner::FileStamp::snapshot_stamp(Some(&path)) else {
                    ok = false;
                    break;
                };
                child_stamps.push((path, file_stamp));
            }
        }
        if ok
            && app.fleet.kept_epoch() == kept_epoch
            && app.snapshot_cache.mutation_epoch.load(Ordering::Acquire) == mutation_epoch
        {
            *app.snapshot_cache
                .calls_probe
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(CachedCallsProbe {
                root: profiles_dir,
                dir_stamp: stamp,
                kept_epoch,
                mutation_epoch,
                child_stamps,
                hash,
            });
        }
    }
    (hash, Some(taking))
}

pub(super) async fn snapshot_cache_key(
    app: &App,
    directory: &Arc<Directory>,
    without_archived: bool,
    limited: bool,
) -> Option<SnapshotCacheProbe> {
    if crate::agent_transit::has_running() {
        return None;
    }
    let owners_stamp = crate::owner::FileStamp::snapshot_stamp(app.config.speech_keys.as_deref())?;
    let host_cfg = crate::config::host_config_file();
    let forks_stamp = crate::owner::FileStamp::snapshot_stamp(host_cfg.as_deref())?;
    let mcp_servers = resolve_mcp_servers(app).await;
    let quota_auth_stamps = quota_auth_stamps()?;
    let faces_stamps = faces_dir_stamps(app)?;
    let directory_epoch = app.fleet.directory_epoch();
    let computer_jobs_epoch = if app.config.contact_pictures {
        app.fleet.computer_jobs_epoch()
    } else {
        0
    };
    let janitors_kept_epoch = if directory.janitors.is_empty() {
        0
    } else {
        app.fleet.janitors_kept_epoch()
    };
    let kept_epoch = app.fleet.kept_epoch();
    let mutation_epoch = app.snapshot_cache.mutation_epoch.load(Ordering::Acquire);
    let (calls_hash, calls_taking) = probe_calls_taking(app, kept_epoch, mutation_epoch).await;
    let quota_epoch_opt = app.snapshot_cache.quota_epoch(app.limits.version());
    let availability_quota = Arc::clone(&app.hub.availability_quota.borrow());
    let voice_names_sig = app.mouth.cached_voice_names_sig();
    let cartesia_voices = app.mouth.cartesia_voices_ref();
    let ears_profile = app.ears.as_profiled(directory);
    Some(SnapshotCacheProbe {
        key: SnapshotCacheKey {
            without_archived,
            limited,
            directory_epoch,
            computer_jobs_epoch,
            janitors_kept_epoch,
            quota_epoch: quota_epoch_opt.unwrap_or(0),
            seats_told: app.seats.told(),
            teams_version: app.teams.version(),
            calls_hash,
            owners_stamp,
            forks_stamp,
            mcp_servers,
            quota_auth_stamps,
            faces_stamps,
            voice_names_sig,
            ears_profile,
        },
        quota_ready: quota_epoch_opt.is_some(),
        availability_quota,
        cartesia_voices,
        calls_taking,
    })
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

pub(super) fn tag_ignoring_json_fields(
    caller: &crate::tagged::Caller,
    body: &[u8],
    keys: &[&[u8]],
) -> String {
    use sha2::{Digest as _, Sha256};
    let mut digest = Sha256::new();
    digest.update(if caller.limited {
        b"limited"
    } else {
        b"full\0\0\0"
    });
    digest.update(b"owner\0");
    let mut rest = body;
    while let Some((pos, key_len)) = find_next_json_key(rest, keys) {
        let after_key = pos + key_len;
        digest.update(&rest[..after_key]);
        rest = &rest[after_key..];
        let ws = rest.iter().take_while(|b| b.is_ascii_whitespace()).count();
        let after_ws = &rest[ws..];
        if after_ws.first() == Some(&b'"')
            && let Some(end_quote) = after_ws[1..].iter().position(|&b| b == b'"')
        {
            digest.update(b"\"*\"");
            rest = &after_ws[end_quote + 2..];
            continue;
        }
        let has_minus = after_ws.first() == Some(&b'-');
        let mut num_len = usize::from(has_minus);
        num_len += after_ws[num_len..]
            .iter()
            .take_while(|b| b.is_ascii_digit())
            .count();
        if num_len > usize::from(has_minus) {
            digest.update(b"*");
            rest = &after_ws[num_len..];
        }
    }
    if !rest.is_empty() {
        digest.update(rest);
    }
    let finalized = digest.finalize();
    let mut out = [0u8; 16];
    out.copy_from_slice(&finalized[..16]);
    crate::tagged::hex16(&out)
}

pub(super) fn find_subslice(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    if needle.is_empty() || haystack.len() < needle.len() {
        return None;
    }
    let first = needle[0];
    let limit = haystack.len() - needle.len();
    let mut offset = 0;
    while offset <= limit {
        let rel = haystack[offset..=limit].iter().position(|&b| b == first)?;
        let pos = offset + rel;
        if &haystack[pos..pos + needle.len()] == needle {
            return Some(pos);
        }
        offset = pos + 1;
    }
    None
}

pub(super) fn find_next_json_key(bytes: &[u8], keys: &[&[u8]]) -> Option<(usize, usize)> {
    let mut best: Option<(usize, usize)> = None;
    for &key in keys {
        if bytes.len() < key.len() {
            continue;
        }
        let limit = best.map_or(bytes.len(), |(pos, _)| (pos + key.len()).min(bytes.len()));
        let haystack = &bytes[..limit];
        if let Some(pos) = find_subslice(haystack, key) {
            best = match best {
                Some((prev, _)) if prev <= pos => best,
                _ => Some((pos, key.len())),
            };
        }
    }
    best
}

pub(super) fn has_empty_limit_events(bytes: &[u8]) -> bool {
    find_subslice(bytes, b"\"limit_events\":[]").is_some()
}

/// Bounds `/backend-usage` cache TTL to the earliest strictly-future `resets_at` timestamp in the
/// response so quota window rollovers invalidate on time without ever clamping past resets to 0.
pub(super) fn backend_usage_ttl_ms(bytes: &[u8], now_ms: i64) -> i64 {
    const KEY: &[u8] = b"\"resets_at\":";
    let mut ttl = BACKEND_USAGE_TTL_MS;
    let mut rest = bytes;
    while let Some(pos) = find_subslice(rest, KEY) {
        rest = &rest[pos + KEY.len()..];
        let ws = rest.iter().take_while(|b| b.is_ascii_whitespace()).count();
        let after_ws = &rest[ws..];
        if after_ws.first() == Some(&b'"')
            && let Some(end) = after_ws[1..].iter().position(|&b| b == b'"')
        {
            if let Ok(text) = std::str::from_utf8(&after_ws[1..1 + end])
                && let Some(reset_ms) = clarp_kernel::quota::from_text(text)
                && reset_ms > now_ms
            {
                ttl = ttl.min(reset_ms.saturating_sub(now_ms));
            }
            rest = &after_ws[end + 2..];
        }
    }
    ttl
}

pub(super) fn store_hot_route(cache: &SnapshotCache, entry: CachedHotRoute) {
    let mut entries = cache
        .hot_routes
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    entries.retain(|existing| {
        !(existing.key.kind == entry.key.kind
            && existing.key.query == entry.key.query
            && existing.key.accounts == entry.key.accounts)
    });
    let mut total_bytes: usize = entries.iter().map(|existing| existing.body.len()).sum();
    while entries.len() >= HOT_ROUTE_CACHE_MAX
        || total_bytes.saturating_add(entry.body.len()) > HOT_ROUTE_CACHE_TOTAL_MAX_BYTES
    {
        if entries.is_empty() {
            break;
        }
        let evicted = entries.remove(0);
        total_bytes = total_bytes.saturating_sub(evicted.body.len());
    }
    entries.push(entry);
}

pub(super) struct ResetModelOptionsRefresh(pub(super) Arc<SnapshotCache>);

impl Drop for ResetModelOptionsRefresh {
    fn drop(&mut self) {
        self.0
            .model_options_refreshing
            .store(false, Ordering::Release);
    }
}

pub(super) fn model_options_disk_path(app: &App) -> Option<std::path::PathBuf> {
    if std::env::var_os("CLARP_SEALED").is_some_and(|v| !v.is_empty()) {
        return None;
    }
    let dir = &app.config.data_dir;
    (!dir.as_os_str().is_empty() && dir.is_dir()).then(|| dir.join(MODEL_OPTIONS_DISK_CACHE_FILE))
}

pub(super) fn model_options_disk_sig(stamps: &[Option<crate::owner::FileStamp>]) -> String {
    use sha2::{Digest as _, Sha256};
    let mut digest = Sha256::new();
    let debug_stamps = format!("{stamps:?}");
    digest.update((debug_stamps.len() as u64).to_le_bytes());
    digest.update(debug_stamps.as_bytes());
    for var in [
        "HOME",
        "PATH",
        "CLAUDE_CONFIG_DIR",
        "CLAUDE_CONFIG_FILE",
        "CODEX_HOME",
        "ANTHROPIC_MODEL",
    ] {
        let val = std::env::var(var).unwrap_or_default();
        digest.update((val.len() as u64).to_le_bytes());
        digest.update(val.as_bytes());
    }
    for tool in [
        "claude", "codex", "agy-acp", "grok", "opencode", "deepseek", "muse",
    ] {
        let prog = clarp_backend::program(tool).unwrap_or_default();
        digest.update((prog.len() as u64).to_le_bytes());
        digest.update(prog.as_bytes());
    }
    let finalized = digest.finalize();
    let mut out = [0u8; 16];
    out.copy_from_slice(&finalized[..16]);
    crate::tagged::hex16(&out)
}

pub(super) fn write_model_options_disk(path: &std::path::Path, record: &PersistedModelOptions) {
    static TMP_SEQ: AtomicU64 = AtomicU64::new(0);
    let Some(parent) = path.parent() else {
        return;
    };
    let Ok(payload) = serde_json::to_vec(record) else {
        return;
    };
    let seq = TMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let tmp = parent.join(format!(
        ".model-options-cache.{}.{seq}.tmp",
        std::process::id()
    ));
    if std::fs::write(&tmp, payload).is_err() {
        let _ = std::fs::remove_file(&tmp);
        return;
    }
    if std::fs::rename(&tmp, path).is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
}

pub(super) fn read_model_options_disk(
    path: &std::path::Path,
    expected_contract: u64,
    expected_version: &str,
    expected_seats: bool,
    expected_keeps_sign_in: bool,
    expected_sig: &str,
) -> Option<(axum::body::Bytes, i64)> {
    let meta = std::fs::metadata(path).ok()?;
    if !meta.is_file() || meta.len() > (HOT_ROUTE_CACHE_MAX_BYTES + 8192) as u64 {
        return None;
    }
    let raw = std::fs::read(path).ok()?;
    let record: PersistedModelOptions = serde_json::from_slice(&raw).ok()?;
    if record.schema_version != MODEL_OPTIONS_DISK_SCHEMA
        || record.host_contract != expected_contract
        || record.deployed_version != expected_version
        || record.seats_told != expected_seats
        || record.keeps_sign_in != expected_keeps_sign_in
        || record.stamps_sig != expected_sig
        || record.body_json.is_empty()
        || record.body_json.len() > HOT_ROUTE_CACHE_MAX_BYTES
    {
        return None;
    }
    if !serde_json::from_str::<Value>(&record.body_json)
        .ok()
        .is_some_and(|v| v.is_object())
    {
        return None;
    }
    Some((
        axum::body::Bytes::from(record.body_json.into_bytes()),
        record.saved_at_ms,
    ))
}

pub(super) fn spawn_persist_model_options_disk(
    app: &App,
    key: &HotRouteKey,
    saved_at_ms: i64,
    bytes: &axum::body::Bytes,
) {
    if key.kind != HotRouteKind::ModelOptions
        || !key.query.is_empty()
        || bytes.len() > HOT_ROUTE_CACHE_MAX_BYTES
    {
        return;
    }
    let Some(path) = model_options_disk_path(app) else {
        return;
    };
    let Ok(body_json) = std::str::from_utf8(bytes) else {
        return;
    };
    let record = PersistedModelOptions {
        schema_version: MODEL_OPTIONS_DISK_SCHEMA,
        host_contract: HOST_CONTRACT,
        deployed_version: app.config.deployed_version.clone(),
        seats_told: key.seats_told,
        keeps_sign_in: crate::logins::sign_in::keeps(app),
        stamps_sig: model_options_disk_sig(&key.stamps),
        saved_at_ms,
        body_json: body_json.to_owned(),
    };
    tokio::task::spawn_blocking(move || write_model_options_disk(&path, &record));
}

/// Deduplicated background stale-while-revalidate refresh for `/agent-model-options` so HTTP
/// callers never block indefinitely waiting on slow external CLI subprocesses.
pub(super) fn spawn_model_options_refresh(
    app: App,
    key: HotRouteKey,
    directory: Arc<Directory>,
    availability_quota: Arc<crate::quota::Rows>,
) {
    let _ = spawn_model_options_refresh_notify(app, key, directory, availability_quota);
}

pub(super) fn spawn_model_options_refresh_notify(
    app: App,
    key: HotRouteKey,
    directory: Arc<Directory>,
    availability_quota: Arc<crate::quota::Rows>,
) -> Option<tokio::sync::oneshot::Receiver<(String, crate::tagged::ExactDigest, axum::body::Bytes)>>
{
    if app
        .snapshot_cache
        .model_options_refreshing
        .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
        .is_err()
    {
        return None;
    }
    let (notify_tx, notify_rx) = tokio::sync::oneshot::channel();
    tokio::spawn(async move {
        use axum::body::HttpBody as _;
        use tower::ServiceExt as _;
        let _reset = ResetModelOptionsRefresh(Arc::clone(&app.snapshot_cache));
        let uri = if key.query.is_empty() {
            "/agent-model-options".to_owned()
        } else {
            format!("/agent-model-options?{}", key.query)
        };
        let Ok(req) = Request::builder().uri(&uri).body(axum::body::Body::empty()) else {
            return;
        };
        let Ok(response) = crate::models::routes()
            .with_state(app.clone())
            .oneshot(req)
            .await;
        if response.status() != StatusCode::OK {
            return;
        }
        let Some(size) = response.body().size_hint().exact() else {
            return;
        };
        if size > HOT_ROUTE_CACHE_MAX_BYTES as u64 {
            return;
        }
        let Ok(bytes) = axum::body::to_bytes(response.into_body(), HOT_ROUTE_CACHE_MAX_BYTES).await
        else {
            return;
        };
        let caller = crate::tagged::Caller {
            reader: crate::bound_privacy::Reader::Owner,
            limited: false,
        };
        let raw = crate::tagged::tag_raw(&caller, &bytes);
        let etag = crate::tagged::hex16(&raw);
        let exact_digest = crate::tagged::ExactDigest(raw);
        let after_limits = app.limits.version();
        let quota_content_epoch = app.snapshot_cache.quota_content_epoch();
        let filled_at_ms = app.clock.now_ms();
        if app.snapshot_cache.mutation_epoch.load(Ordering::Acquire) == key.mutation_epoch
            && app.fleet.directory_epoch() == key.directory_epoch
            && app.models.generation() == key.models_generation
        {
            spawn_persist_model_options_disk(&app, &key, filled_at_ms, &bytes);
            store_hot_route(
                &app.snapshot_cache,
                CachedHotRoute {
                    key,
                    limits_version: after_limits,
                    quota_content_epoch,
                    from_disk: false,
                    directory: Arc::downgrade(&directory),
                    availability_quota: Arc::downgrade(&availability_quota),
                    etag: etag.clone(),
                    exact_digest,
                    body: bytes.clone(),
                    cached_at_ms: filled_at_ms,
                    ttl_ms: MODEL_OPTIONS_TTL_MS,
                },
            );
        }
        let _ = notify_tx.send((etag, exact_digest, bytes));
    });
    Some(notify_rx)
}

pub(super) fn claude_config_dir(home: &std::path::Path) -> std::path::PathBuf {
    std::env::var_os("CLAUDE_CONFIG_DIR")
        .filter(|dir| !dir.is_empty())
        .map(std::path::PathBuf::from)
        .unwrap_or_else(|| home.join(".claude"))
}

pub(super) fn push_quota_auth_stamps(
    home: &std::path::Path,
    stamps: &mut Vec<Option<crate::owner::FileStamp>>,
) -> Option<()> {
    let mut push = |path: Option<&std::path::Path>| -> Option<()> {
        stamps.push(crate::owner::FileStamp::snapshot_stamp(path)?);
        Some(())
    };
    let claude_dir = claude_config_dir(home);
    let claude_named = std::env::var_os("CLAUDE_CONFIG_FILE")
        .filter(|p| !p.is_empty())
        .map(std::path::PathBuf::from);
    push(claude_named.as_deref())?;
    push(Some(&claude_dir.join(".claude.json")))?;
    let claude_parent_json = claude_dir.parent().map(|p| p.join(".claude.json"));
    push(claude_parent_json.as_deref())?;
    push(Some(&claude_dir.join("profiles/.current_profile")))?;
    push(Some(&claude_dir.join(".credentials.json")))?;
    let codex_dir = crate::past::codex_home(home);
    push(Some(&codex_dir.join("auth.json")))?;
    Some(())
}

pub(super) fn quota_auth_stamps() -> Option<Vec<Option<crate::owner::FileStamp>>> {
    let home = crate::config::home();
    let mut stamps = Vec::with_capacity(6);
    push_quota_auth_stamps(&home, &mut stamps)?;
    Some(stamps)
}

pub(super) fn faces_dir_stamps(app: &App) -> Option<(Option<DirStamp>, Option<DirStamp>)> {
    let Some(root) = app.config.static_dir.as_deref() else {
        return Some((None, None));
    };
    let avatars = dir_stamp_if_quiet(&root.join("avatars"))?;
    let janitors = dir_stamp_if_quiet(&root.join("janitor-avatars"))?;
    Some((avatars, janitors))
}

pub(super) fn push_stamp(
    stamps: &mut Vec<Option<crate::owner::FileStamp>>,
    path: Option<&std::path::Path>,
) -> Option<()> {
    stamps.push(crate::owner::FileStamp::snapshot_stamp(path)?);
    Some(())
}

pub(super) fn hot_route_stamps(
    app: &App,
    kind: HotRouteKind,
) -> Option<Vec<Option<crate::owner::FileStamp>>> {
    let home = crate::config::home();
    let mut stamps = Vec::with_capacity(12);
    let opencode_auth = home.join(".local/share/opencode/auth.json");
    let opencode_models = home.join(".cache/opencode/models.json");
    let opencode_cfg = home.join(".config/opencode/opencode.json");
    match kind {
        HotRouteKind::ModelOptions => {
            let codex_cfg = crate::past::codex_home(&home).join("config.toml");
            let host_cfg = crate::config::host_config_file();
            push_quota_auth_stamps(&home, &mut stamps)?;
            push_stamp(&mut stamps, Some(&codex_cfg))?;
            push_stamp(&mut stamps, Some(&opencode_auth))?;
            push_stamp(&mut stamps, Some(&opencode_models))?;
            push_stamp(&mut stamps, Some(&opencode_cfg))?;
            push_stamp(&mut stamps, host_cfg.as_deref())?;
            push_stamp(&mut stamps, app.config.speech_keys.as_deref())?;
        }
        HotRouteKind::HarnessProviders => {
            let host_cfg = crate::config::host_config_file();
            push_stamp(&mut stamps, Some(&opencode_auth))?;
            push_stamp(&mut stamps, Some(&opencode_models))?;
            push_stamp(&mut stamps, Some(&opencode_cfg))?;
            push_stamp(&mut stamps, host_cfg.as_deref())?;
        }
        HotRouteKind::BackendUsage => {
            push_stamp(&mut stamps, Some(&opencode_auth))?;
            push_quota_auth_stamps(&home, &mut stamps)?;
        }
    }
    Some(stamps)
}

pub(super) fn query_asks_refresh(query: &str) -> bool {
    url::form_urlencoded::parse(query.as_bytes()).any(|(k, v)| {
        k == "refresh" && matches!(v.to_ascii_lowercase().as_str(), "1" | "yes" | "true")
    })
}

pub(super) fn header_values_match_etag(values: &[HeaderValue], tag: &str) -> bool {
    values
        .iter()
        .filter_map(|value| value.to_str().ok())
        .any(|held| crate::tagged::matches(held, tag))
}

pub(super) async fn scoped_snapshot_cache(
    app: App,
    principal: Principal,
    request: Request,
    next: Next,
) -> Response {
    let limited = matches!(
        principal,
        Principal::Device {
            scope: Scope::Limited,
            ..
        }
    );
    let Ok(reader) =
        crate::bound_privacy::reader_of(&app, Some(&principal), request.headers()).await
    else {
        return next.run(request).await;
    };
    if reader == crate::bound_privacy::Reader::Owner {
        return next.run(request).await;
    }
    let caller = crate::tagged::Caller { reader, limited };
    let without_archived = request.uri().query().is_some_and(|query| {
        url::form_urlencoded::parse(query.as_bytes())
            .any(|(k, v)| k == "include_archived" && (v == "0" || v.eq_ignore_ascii_case("false")))
    });
    let held_etags: Vec<HeaderValue> = request
        .headers()
        .get_all(header::IF_NONE_MATCH)
        .iter()
        .cloned()
        .collect();
    let now_ms = app.clock.now_ms();
    let directory = app.fleet.directory();
    if let Some(probe) = snapshot_cache_key(&app, &directory, without_archived, limited).await
        && probe.quota_ready
        && let Some((etag, exact_digest, body)) =
            lookup_scoped_snapshot(&app, &caller, &probe, &directory, now_ms)
    {
        if header_values_match_etag(&held_etags, &etag) {
            return crate::tagged::not_modified(&etag);
        }
        return cached_snapshot_response(&etag, exact_digest, body);
    }
    let _fill = app.snapshot_cache.scoped_snapshot_fill.lock().await;
    let now_ms = app.clock.now_ms();
    let directory = app.fleet.directory();
    let mut cache_probe = snapshot_cache_key(&app, &directory, without_archived, limited).await;
    if let Some(probe) = &mut cache_probe {
        if !probe.quota_ready {
            let limits_before = app.limits.version();
            let quota = Arc::new(crate::quota::rows(&app).await);
            let limits_after = app.limits.version();
            if let Some(ep) =
                app.snapshot_cache
                    .record_quota_rows(quota, limits_before, limits_after)
            {
                probe.key.quota_epoch = ep;
                probe.quota_ready = true;
            }
        }
        if probe.quota_ready
            && let Some((etag, exact_digest, body)) =
                lookup_scoped_snapshot(&app, &caller, probe, &directory, now_ms)
        {
            if header_values_match_etag(&held_etags, &etag) {
                return crate::tagged::not_modified(&etag);
            }
            return cached_snapshot_response(&etag, exact_digest, body);
        }
    }
    let miss_views_and_alive = cache_probe
        .is_some()
        .then(|| collect_views_and_alive(&directory, now_ms));
    let mut response = next.run(request).await;
    let hint = response.extensions_mut().remove::<SnapshotCacheHint>();
    if response.status() != StatusCode::OK
        || response.headers().contains_key(header::ETAG)
        || response.extensions().get::<crate::tagged::Caller>() != Some(&caller)
    {
        return response;
    }
    let (Some(mut probe), Some((views, alive_hash)), Some(hint)) =
        (cache_probe, miss_views_and_alive, hint)
    else {
        return response;
    };
    let (parts, body) = response.into_parts();
    let Ok(bytes) = axum::body::to_bytes(body, usize::MAX).await else {
        return StatusCode::INTERNAL_SERVER_ERROR.into_response();
    };
    let hashed = bytes.clone();
    let caller_for_hash = caller.clone();
    let Some((etag, exact_digest)) = crate::packed::run_heavy(move || {
        let raw = crate::tagged::tag_raw(&caller_for_hash, &hashed);
        (crate::tagged::hex16(&raw), crate::tagged::ExactDigest(raw))
    })
    .await
    else {
        return Response::from_parts(parts, axum::body::Body::from(bytes));
    };
    if hint.ttl_ms > 0
        && let Some(quota_epoch) = hint.quota_epoch
        && Arc::ptr_eq(&hint.directory, &directory)
        && app.limits.version() == hint.limits_after
        && app.fleet.directory_epoch() == probe.key.directory_epoch
        && (!app.config.contact_pictures
            || app.fleet.computer_jobs_epoch() == probe.key.computer_jobs_epoch)
        && (directory.janitors.is_empty()
            || app.fleet.janitors_kept_epoch() == probe.key.janitors_kept_epoch)
    {
        probe.key.quota_epoch = quota_epoch;
        store_scoped_snapshot(
            &app.snapshot_cache,
            ScopedCachedSnapshot {
                caller,
                key: probe.key,
                directory: Arc::downgrade(&directory),
                availability_quota: Arc::downgrade(&probe.availability_quota),
                cartesia_voices: probe.cartesia_voices.as_ref().map(Arc::downgrade),
                views,
                alive_hash,
                etag: etag.clone(),
                exact_digest,
                body: bytes.clone(),
                cached_at_ms: hint.cached_at_ms,
                ttl_ms: hint.ttl_ms,
            },
        );
    }
    if header_values_match_etag(&held_etags, &etag) {
        return crate::tagged::not_modified(&etag);
    }
    cached_snapshot_response(&etag, exact_digest, bytes)
}

pub(super) async fn scoped_artifacts_cache(
    app: App,
    principal: Principal,
    request: Request,
    next: Next,
) -> Response {
    let limited = matches!(
        principal,
        Principal::Device {
            scope: Scope::Limited,
            ..
        }
    );
    let Ok(reader) =
        crate::bound_privacy::reader_of(&app, Some(&principal), request.headers()).await
    else {
        return next.run(request).await;
    };
    if reader == crate::bound_privacy::Reader::Owner {
        return next.run(request).await;
    }
    let query_str = request.uri().query().unwrap_or("");
    let Some(key) = library::parse_artifacts_cache_key(query_str, &app, request.headers(), limited)
    else {
        return next.run(request).await;
    };
    let caller = crate::tagged::Caller { reader, limited };
    let now_ms = app.clock.now_ms();
    let directory = app.fleet.directory();
    if let Some(response) =
        library::lookup_scoped_artifacts(&app, &caller, &key, &directory, request.headers(), now_ms)
    {
        return response;
    }
    let held_etags: Vec<HeaderValue> = request
        .headers()
        .get_all(header::IF_NONE_MATCH)
        .iter()
        .cloned()
        .collect();
    let _fill = app.library_cache.scoped_artifacts_fill.lock().await;
    let now_ms = app.clock.now_ms();
    let directory = app.fleet.directory();
    if let Some(response) =
        library::lookup_scoped_artifacts(&app, &caller, &key, &directory, request.headers(), now_ms)
    {
        return response;
    }
    let mut response = next.run(request).await;
    let hint = response
        .extensions_mut()
        .remove::<library::ArtifactsCacheHint>();
    if response.status() != StatusCode::OK
        || response.headers().contains_key(header::ETAG)
        || response.extensions().get::<crate::tagged::Caller>() != Some(&caller)
    {
        return response;
    }
    let Some(hint) = hint else {
        return response;
    };
    let (parts, body) = response.into_parts();
    let Ok(bytes) = axum::body::to_bytes(body, usize::MAX).await else {
        return StatusCode::INTERNAL_SERVER_ERROR.into_response();
    };
    let hashed = bytes.clone();
    let caller_for_hash = caller.clone();
    let Some((etag, exact_digest)) = crate::packed::run_heavy(move || {
        crate::tagged::tag_and_exact_ignoring_clock(&caller_for_hash, &hashed)
    })
    .await
    else {
        return Response::from_parts(parts, axum::body::Body::from(bytes));
    };
    library::store_scoped_artifacts(
        &app,
        caller,
        key,
        hint,
        etag.clone(),
        exact_digest,
        bytes.clone(),
    );
    if header_values_match_etag(&held_etags, &etag) {
        return crate::tagged::not_modified(&etag);
    }
    library::cached_library_response(Some(&etag), exact_digest, bytes)
}

/// Response cache + weak `ETag` `304` + `ExactDigest` layer for expensive, frequently-polled
/// metadata endpoints (`/agent-model-options`, `/harness-providers`, `/backend-usage`), plus
/// privacy-scoped post-`bound_privacy` caching for non-owner `/agents/snapshot` and `/artifacts`.
/// Invalidates immediately on any state mutation, config/auth file change, `Directory` swap,
/// quota/seat update, or turn usage persistence.
pub(super) async fn hot_route_cache(
    State(app): State<App>,
    request: Request,
    next: Next,
) -> Response {
    use axum::body::HttpBody as _;
    let method = request.method().clone();
    let path = request.uri().path().to_owned();
    if method != Method::GET && method != Method::HEAD {
        // `/send` never alters model options or harness providers; `/backend-usage` tracks turns
        // directly via `usage::epoch()` and `fleet.kept_epoch()`.
        let mutates_hot_state = !matches!(path.as_str(), "/send" | "/chat-read" | "/select")
            && !path.starts_with("/events/");
        if mutates_hot_state {
            app.snapshot_cache
                .mutation_epoch
                .fetch_add(1, Ordering::Release);
        }
        let response = next.run(request).await;
        if mutates_hot_state {
            app.snapshot_cache
                .mutation_epoch
                .fetch_add(1, Ordering::Release);
        }
        return response;
    }
    if method != Method::GET {
        return next.run(request).await;
    }
    if matches!(path.as_str(), "/agents/snapshot" | "/artifacts") {
        let Some(principal) = request.extensions().get::<Principal>().cloned() else {
            return next.run(request).await;
        };
        if is_owner_reader(&principal, request.headers()) {
            return next.run(request).await;
        }
        return if path == "/agents/snapshot" {
            scoped_snapshot_cache(app, principal, request, next).await
        } else {
            scoped_artifacts_cache(app, principal, request, next).await
        };
    }
    let kind = match path.as_str() {
        "/agent-model-options" => HotRouteKind::ModelOptions,
        "/harness-providers" => HotRouteKind::HarnessProviders,
        "/backend-usage" => HotRouteKind::BackendUsage,
        _ => return next.run(request).await,
    };
    let query = request.uri().query().unwrap_or("").to_owned();
    let forced_refresh = kind == HotRouteKind::BackendUsage && query_asks_refresh(&query);
    if forced_refresh {
        app.snapshot_cache
            .hot_routes
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .retain(|entry| entry.key.kind != HotRouteKind::BackendUsage);
    }
    let principal = request.extensions().get::<Principal>().cloned();
    let accounts = matches!(
        principal,
        Some(
            Principal::Administrator
                | Principal::Device {
                    scope: Scope::Full,
                    ..
                }
        )
    );
    let transit_running = kind == HotRouteKind::ModelOptions && crate::agent_transit::has_running();
    let stamps = if forced_refresh || transit_running {
        None
    } else {
        hot_route_stamps(&app, kind)
    };
    let directory = app.fleet.directory();
    let availability_quota = Arc::clone(&app.hub.availability_quota.borrow());
    let mutation_epoch = app.snapshot_cache.mutation_epoch.load(Ordering::Acquire);
    let directory_epoch = app.fleet.directory_epoch();
    let usage_epoch = if kind == HotRouteKind::BackendUsage {
        crate::usage::epoch()
    } else {
        0
    };
    let kept_epoch = if kind == HotRouteKind::BackendUsage {
        app.fleet.kept_epoch()
    } else {
        0
    };
    let cache_key = stamps.map(|stamps| HotRouteKey {
        kind,
        query,
        accounts: kind == HotRouteKind::BackendUsage && accounts,
        mutation_epoch,
        directory_epoch,
        seats_told: if kind == HotRouteKind::HarnessProviders {
            false
        } else {
            app.seats.told()
        },
        models_generation: if kind == HotRouteKind::ModelOptions {
            app.models.generation()
        } else {
            0
        },
        usage_epoch,
        kept_epoch,
        stamps,
    });
    enum HotLookup {
        Fresh(String, crate::tagged::ExactDigest, axum::body::Bytes),
        StaleModelOptions(String, crate::tagged::ExactDigest, axum::body::Bytes),
        Miss,
    }
    let lookup = |key: &HotRouteKey,
                  directory: &Arc<Directory>,
                  availability_quota: &Arc<crate::quota::Rows>,
                  current_limits: u64,
                  now_ms: i64|
     -> HotLookup {
        let entries = app
            .snapshot_cache
            .hot_routes
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let mut stale: Option<(String, crate::tagged::ExactDigest, axum::body::Bytes)> = None;
        for entry in entries.iter() {
            if entry.key != *key || !weak_arc_eq(&entry.directory, directory) {
                continue;
            }
            if kind == HotRouteKind::BackendUsage
                && !weak_arc_eq(&entry.availability_quota, availability_quota)
            {
                continue;
            }
            let limits_match = match kind {
                HotRouteKind::HarnessProviders => true,
                HotRouteKind::ModelOptions => {
                    entry.limits_version == current_limits
                        || app
                            .snapshot_cache
                            .quota_matches(current_limits, entry.quota_content_epoch)
                }
                HotRouteKind::BackendUsage => entry.limits_version == current_limits,
            };
            if !limits_match {
                if kind == HotRouteKind::ModelOptions && entry.from_disk && stale.is_none() {
                    stale = Some((entry.etag.clone(), entry.exact_digest, entry.body.clone()));
                }
                continue;
            }
            if now_ms >= entry.cached_at_ms && now_ms - entry.cached_at_ms < entry.ttl_ms {
                return HotLookup::Fresh(
                    entry.etag.clone(),
                    entry.exact_digest,
                    entry.body.clone(),
                );
            }
            if kind == HotRouteKind::ModelOptions && stale.is_none() {
                stale = Some((entry.etag.clone(), entry.exact_digest, entry.body.clone()));
            }
        }
        match stale {
            Some((etag, exact_digest, body)) => {
                HotLookup::StaleModelOptions(etag, exact_digest, body)
            }
            None => HotLookup::Miss,
        }
    };
    if let Some(key) = &cache_key {
        let now_ms = app.clock.now_ms();
        let current_limits = app.limits.version();
        match lookup(key, &directory, &availability_quota, current_limits, now_ms) {
            HotLookup::Fresh(etag, exact_digest, body) => {
                if if_none_match_hits(request.headers(), &etag) {
                    return crate::tagged::not_modified(&etag);
                }
                return cached_snapshot_response(&etag, exact_digest, body);
            }
            HotLookup::StaleModelOptions(etag, exact_digest, body) => {
                spawn_model_options_refresh(
                    app.clone(),
                    key.clone(),
                    Arc::clone(&directory),
                    Arc::clone(&availability_quota),
                );
                if if_none_match_hits(request.headers(), &etag) {
                    return crate::tagged::not_modified(&etag);
                }
                return cached_snapshot_response(&etag, exact_digest, body);
            }
            HotLookup::Miss => {}
        }
    }
    // Singleflight per hot route kind so concurrent cold callers coalesce instead of stampeding.
    let fill_lock = match kind {
        HotRouteKind::ModelOptions => &app.snapshot_cache.model_options_fill,
        HotRouteKind::HarnessProviders => &app.snapshot_cache.harness_providers_fill,
        HotRouteKind::BackendUsage => &app.snapshot_cache.backend_usage_fill,
    };
    let fill_guard = fill_lock.lock().await;
    if let Some(key) = &cache_key {
        let now_ms = app.clock.now_ms();
        let current_limits = app.limits.version();
        match lookup(key, &directory, &availability_quota, current_limits, now_ms) {
            HotLookup::Fresh(etag, exact_digest, body) => {
                drop(fill_guard);
                if if_none_match_hits(request.headers(), &etag) {
                    return crate::tagged::not_modified(&etag);
                }
                return cached_snapshot_response(&etag, exact_digest, body);
            }
            HotLookup::StaleModelOptions(etag, exact_digest, body) => {
                drop(fill_guard);
                spawn_model_options_refresh(
                    app.clone(),
                    key.clone(),
                    Arc::clone(&directory),
                    Arc::clone(&availability_quota),
                );
                if if_none_match_hits(request.headers(), &etag) {
                    return crate::tagged::not_modified(&etag);
                }
                return cached_snapshot_response(&etag, exact_digest, body);
            }
            HotLookup::Miss => {}
        }
        // Cold-boot persistent disk cache for default `/agent-model-options`: serve immediately
        // when all auth/config/env/contract stamps match and revalidate in the background if aged.
        if kind == HotRouteKind::ModelOptions
            && !forced_refresh
            && key.query.is_empty()
            && !app
                .snapshot_cache
                .model_options_disk_loaded
                .swap(true, Ordering::AcqRel)
            && let Some(path) = model_options_disk_path(&app)
        {
            let expected_version = app.config.deployed_version.clone();
            let expected_seats = key.seats_told;
            let expected_keeps_sign_in = crate::logins::sign_in::keeps(&app);
            let expected_sig = model_options_disk_sig(&key.stamps);
            let loaded = crate::packed::run_heavy(move || {
                read_model_options_disk(
                    &path,
                    HOST_CONTRACT,
                    &expected_version,
                    expected_seats,
                    expected_keeps_sign_in,
                    &expected_sig,
                )
            })
            .await
            .flatten();
            if let Some((bytes, saved_at_ms)) = loaded {
                let caller = crate::tagged::Caller {
                    reader: crate::bound_privacy::Reader::Owner,
                    limited: false,
                };
                let raw = crate::tagged::tag_raw(&caller, &bytes);
                let etag = crate::tagged::hex16(&raw);
                let exact_digest = crate::tagged::ExactDigest(raw);
                let current_limits = app.limits.version();
                let quota_content_epoch = app.snapshot_cache.quota_content_epoch();
                store_hot_route(
                    &app.snapshot_cache,
                    CachedHotRoute {
                        key: key.clone(),
                        limits_version: current_limits,
                        quota_content_epoch,
                        from_disk: true,
                        directory: Arc::downgrade(&directory),
                        availability_quota: Arc::downgrade(&availability_quota),
                        etag: etag.clone(),
                        exact_digest,
                        body: bytes.clone(),
                        cached_at_ms: saved_at_ms,
                        ttl_ms: MODEL_OPTIONS_TTL_MS,
                    },
                );
                drop(fill_guard);
                let is_fresh = now_ms >= saved_at_ms && now_ms - saved_at_ms < MODEL_OPTIONS_TTL_MS;
                if !is_fresh {
                    spawn_model_options_refresh(
                        app.clone(),
                        key.clone(),
                        Arc::clone(&directory),
                        Arc::clone(&availability_quota),
                    );
                }
                if if_none_match_hits(request.headers(), &etag) {
                    return crate::tagged::not_modified(&etag);
                }
                return cached_snapshot_response(&etag, exact_digest, bytes);
            }
        }
        // Cold miss with no disk cache yet for default `/agent-model-options`: kick off full live
        // CLI discovery in the background and wait up to `MODEL_OPTIONS_COLD_WAIT`. Fast local/test
        // probes finish well within the window and return live discovery immediately; slow external
        // CLIs continue in the background while we return an immediate baseline catalogue.
        if kind == HotRouteKind::ModelOptions && !forced_refresh && key.query.is_empty() {
            if let Some(rx) = spawn_model_options_refresh_notify(
                app.clone(),
                key.clone(),
                Arc::clone(&directory),
                Arc::clone(&availability_quota),
            ) && let Ok(Ok((etag, exact_digest, bytes))) =
                tokio::time::timeout(MODEL_OPTIONS_COLD_WAIT, rx).await
            {
                drop(fill_guard);
                if if_none_match_hits(request.headers(), &etag) {
                    return crate::tagged::not_modified(&etag);
                }
                return cached_snapshot_response(&etag, exact_digest, bytes);
            }
            let fallback = crate::models::told_fast_fallback(&app).await;
            if let Ok(serialized) = serde_json::to_vec(&fallback)
                && serialized.len() <= HOT_ROUTE_CACHE_MAX_BYTES
            {
                let bytes = axum::body::Bytes::from(serialized);
                let caller = crate::tagged::Caller {
                    reader: crate::bound_privacy::Reader::Owner,
                    limited: false,
                };
                let raw = crate::tagged::tag_raw(&caller, &bytes);
                let etag = crate::tagged::hex16(&raw);
                let exact_digest = crate::tagged::ExactDigest(raw);
                let current_limits = app.limits.version();
                let quota_content_epoch = app.snapshot_cache.quota_content_epoch();
                let filled_at_ms = app.clock.now_ms();
                if app.snapshot_cache.mutation_epoch.load(Ordering::Acquire) == key.mutation_epoch
                    && app.fleet.directory_epoch() == key.directory_epoch
                    && app.models.generation() == key.models_generation
                {
                    // Store with `ttl_ms: 0` and `from_disk: true` (never persisted to disk) so
                    // follow-up requests hit RAM immediately via `StaleModelOptions` while the
                    // background live probe finishes and replaces this entry with full CLI results.
                    store_hot_route(
                        &app.snapshot_cache,
                        CachedHotRoute {
                            key: key.clone(),
                            limits_version: current_limits,
                            quota_content_epoch,
                            from_disk: true,
                            directory: Arc::downgrade(&directory),
                            availability_quota: Arc::downgrade(&availability_quota),
                            etag: etag.clone(),
                            exact_digest,
                            body: bytes.clone(),
                            cached_at_ms: filled_at_ms,
                            ttl_ms: 0,
                        },
                    );
                }
                drop(fill_guard);
                if if_none_match_hits(request.headers(), &etag) {
                    return crate::tagged::not_modified(&etag);
                }
                return cached_snapshot_response(&etag, exact_digest, bytes);
            }
        }
    }
    let _fill_guard = fill_guard;
    let held_if_none_match: Vec<String> = request
        .headers()
        .get_all(header::IF_NONE_MATCH)
        .iter()
        .filter_map(|value| value.to_str().ok().map(str::to_owned))
        .collect();
    let response = next.run(request).await;
    if response.status() != StatusCode::OK {
        return response;
    }
    let Some(size) = response.body().size_hint().exact() else {
        return response;
    };
    if size > HOT_ROUTE_CACHE_MAX_BYTES as u64 {
        return response;
    }
    let (parts, body) = response.into_parts();
    let Ok(bytes) = axum::body::to_bytes(body, HOT_ROUTE_CACHE_MAX_BYTES).await else {
        return StatusCode::INTERNAL_SERVER_ERROR.into_response();
    };
    // Never freeze an active OAuth sign-in polling response.
    if kind == HotRouteKind::HarnessProviders
        && find_subslice(&bytes, b"\"status\":\"running\"").is_some()
    {
        return Response::from_parts(parts, axum::body::Body::from(bytes));
    }
    let caller = crate::tagged::Caller {
        reader: crate::bound_privacy::Reader::Owner,
        limited: kind == HotRouteKind::BackendUsage && !accounts,
    };
    let (etag, exact_digest) = if kind == HotRouteKind::BackendUsage {
        let tag = tag_ignoring_json_fields(&caller, &bytes, &[b"\"observed_at\":"]);
        (tag, crate::tagged::body_exact_digest(&bytes))
    } else {
        let raw = crate::tagged::tag_raw(&caller, &bytes);
        (crate::tagged::hex16(&raw), crate::tagged::ExactDigest(raw))
    };
    let filled_at_ms = app.clock.now_ms();
    let after_limits = app.limits.version();
    let quota_content_epoch = app.snapshot_cache.quota_content_epoch();
    if let Some(key) = cache_key {
        let ttl_ms = match kind {
            HotRouteKind::ModelOptions => MODEL_OPTIONS_TTL_MS,
            HotRouteKind::HarnessProviders => HARNESS_PROVIDERS_TTL_MS,
            HotRouteKind::BackendUsage => backend_usage_ttl_ms(&bytes, filled_at_ms),
        };
        let still_clean = ttl_ms > 0
            && app.snapshot_cache.mutation_epoch.load(Ordering::Acquire) == mutation_epoch
            && app.fleet.directory_epoch() == directory_epoch
            && (kind != HotRouteKind::ModelOptions
                || app.models.generation() == key.models_generation)
            && (kind != HotRouteKind::BackendUsage
                || (crate::usage::epoch() == usage_epoch
                    && app.fleet.kept_epoch() == kept_epoch
                    && has_empty_limit_events(&bytes)));
        if still_clean {
            if kind == HotRouteKind::ModelOptions {
                spawn_persist_model_options_disk(&app, &key, filled_at_ms, &bytes);
            }
            store_hot_route(
                &app.snapshot_cache,
                CachedHotRoute {
                    key,
                    limits_version: after_limits,
                    quota_content_epoch,
                    from_disk: false,
                    directory: Arc::downgrade(&directory),
                    availability_quota: Arc::downgrade(&availability_quota),
                    etag: etag.clone(),
                    exact_digest,
                    body: bytes.clone(),
                    cached_at_ms: filled_at_ms,
                    ttl_ms,
                },
            );
        }
    }
    if held_if_none_match
        .iter()
        .any(|held| crate::tagged::matches(held, &etag))
    {
        return crate::tagged::not_modified(&etag);
    }
    cached_snapshot_response(&etag, exact_digest, bytes)
}

pub(super) fn cached_snapshot_response(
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
    if let Ok(value) = HeaderValue::from_str(&format!("W/\"{etag}\"")) {
        response.headers_mut().insert(header::ETAG, value);
    }
    response.extensions_mut().insert(exact_digest);
    response
}
