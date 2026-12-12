//! Agents snapshot (owner and privacy-scoped), one-agent row, and background-jobs caches.

use super::*;

pub(in crate::edge) const SNAPSHOT_CACHE_MAX: usize = 8;
pub(in crate::edge) const SNAPSHOT_CACHE_TOTAL_MAX_BYTES: usize = 8 << 20;
pub(in crate::edge) const SCOPED_SNAPSHOT_CACHE_MAX: usize = 4;
pub(in crate::edge) const SCOPED_SNAPSHOT_CACHE_TOTAL_MAX_BYTES: usize = 4 << 20;
pub(in crate::edge) const SNAPSHOT_TTL_QUIET_MS: i64 = 60_000;
pub(in crate::edge) const ONE_AGENT_CACHE_MAX: usize = 32;
pub(in crate::edge) const BG_JOBS_CACHE_MAX: usize = 4;
pub(in crate::edge) const BG_JOBS_TTL_QUIET_MS: i64 = 15_000;
pub(in crate::edge) const BG_JOBS_TTL_ACTIVE_MS: i64 = 1_000;

pub(in crate::edge) struct CachedCallsProbe {
    pub(in crate::edge) root: std::path::PathBuf,
    pub(in crate::edge) dir_stamp: DirStamp,
    pub(in crate::edge) kept_epoch: u64,
    pub(in crate::edge) mutation_epoch: u64,
    pub(in crate::edge) child_stamps: Vec<(std::path::PathBuf, Option<crate::owner::FileStamp>)>,
    pub(in crate::edge) hash: u64,
}

#[derive(PartialEq, Eq)]
pub(in crate::edge) struct SnapshotCacheKey {
    pub(in crate::edge) without_archived: bool,
    pub(in crate::edge) limited: bool,
    pub(in crate::edge) directory_epoch: u64,
    pub(in crate::edge) org_generation: u64,
    pub(in crate::edge) computer_jobs_epoch: u64,
    pub(in crate::edge) janitors_kept_epoch: u64,
    pub(in crate::edge) quota_epoch: u64,
    pub(in crate::edge) seats_told: bool,
    pub(in crate::edge) teams_version: u64,
    pub(in crate::edge) calls_hash: u64,
    pub(in crate::edge) owners_stamp: Option<crate::owner::FileStamp>,
    pub(in crate::edge) forks_stamp: Option<crate::owner::FileStamp>,
    pub(in crate::edge) mcp_servers: Arc<Vec<String>>,
    pub(in crate::edge) quota_auth_stamps: QuotaAuthStamps,
    pub(in crate::edge) faces_stamps: (Option<DirStamp>, Option<DirStamp>),
    pub(in crate::edge) voice_names_sig: Option<String>,
    pub(in crate::edge) ears_profile: (String, String, String),
}

pub(in crate::edge) struct SnapshotCacheProbe {
    pub(in crate::edge) key: SnapshotCacheKey,
    pub(in crate::edge) quota_ready: bool,
    pub(in crate::edge) availability_quota: Arc<crate::quota::Rows>,
    pub(in crate::edge) cartesia_voices: Option<Arc<Vec<Value>>>,
    pub(in crate::edge) calls_taking: Option<(HashSet<String>, HashSet<String>)>,
}

pub(in crate::edge) struct CachedSnapshot {
    pub(in crate::edge) key: SnapshotCacheKey,
    pub(in crate::edge) directory: std::sync::Weak<Directory>,
    pub(in crate::edge) availability_quota: std::sync::Weak<crate::quota::Rows>,
    pub(in crate::edge) cartesia_voices: Option<std::sync::Weak<Vec<Value>>>,
    pub(in crate::edge) views: Vec<std::sync::Weak<crate::agent::View>>,
    pub(in crate::edge) alive_hash: u64,
    pub(in crate::edge) etag: Arc<str>,
    pub(in crate::edge) exact_digest: crate::tagged::ExactDigest,
    pub(in crate::edge) body: axum::body::Bytes,
    pub(in crate::edge) cached_at_ms: i64,
    pub(in crate::edge) ttl_ms: i64,
}

/// Post-`bound_privacy` cached `/agents/snapshot` entry strictly keyed by `tagged::Caller`
/// so non-owner readers (`Reader::Agent`, `Reader::Unknown`, `Reader::Elsewhere`) reuse
/// pre-serialized blanked bytes without any cross-caller privacy leakage.
pub(in crate::edge) struct ScopedCachedSnapshot {
    pub(in crate::edge) caller: crate::tagged::Caller,
    pub(in crate::edge) key: SnapshotCacheKey,
    pub(in crate::edge) directory: std::sync::Weak<Directory>,
    pub(in crate::edge) availability_quota: std::sync::Weak<crate::quota::Rows>,
    pub(in crate::edge) cartesia_voices: Option<std::sync::Weak<Vec<Value>>>,
    pub(in crate::edge) views: Vec<std::sync::Weak<crate::agent::View>>,
    pub(in crate::edge) alive_hash: u64,
    pub(in crate::edge) etag: Arc<str>,
    pub(in crate::edge) exact_digest: crate::tagged::ExactDigest,
    pub(in crate::edge) body: axum::body::Bytes,
    pub(in crate::edge) cached_at_ms: i64,
    pub(in crate::edge) ttl_ms: i64,
}

#[derive(Clone)]
pub(in crate::edge) struct SnapshotCacheHint {
    pub(in crate::edge) ttl_ms: i64,
    pub(in crate::edge) directory: Arc<Directory>,
    pub(in crate::edge) cached_at_ms: i64,
    pub(in crate::edge) quota_epoch: Option<u64>,
    pub(in crate::edge) limits_after: u64,
}

#[derive(PartialEq, Eq)]
pub(in crate::edge) struct OneAgentCacheKey {
    pub(in crate::edge) agent_id: String,
    pub(in crate::edge) limited: bool,
    pub(in crate::edge) directory_epoch: u64,
    pub(in crate::edge) org_generation: u64,
    pub(in crate::edge) computer_jobs_epoch: u64,
    pub(in crate::edge) janitors_kept_epoch: u64,
    pub(in crate::edge) alive_ms: Option<i64>,
    pub(in crate::edge) quota_epoch: u64,
    pub(in crate::edge) seats_told: bool,
    pub(in crate::edge) teams_version: u64,
    pub(in crate::edge) calls_hash: u64,
    pub(in crate::edge) owners_stamp: Option<crate::owner::FileStamp>,
    pub(in crate::edge) forks_stamp: Option<crate::owner::FileStamp>,
    pub(in crate::edge) quota_auth_stamps: QuotaAuthStamps,
    pub(in crate::edge) faces_stamps: (Option<DirStamp>, Option<DirStamp>),
    pub(in crate::edge) voice_names_sig: Option<String>,
    pub(in crate::edge) ears_profile: (String, String, String),
}

pub(in crate::edge) struct CachedOneAgent {
    pub(in crate::edge) key: OneAgentCacheKey,
    pub(in crate::edge) directory: std::sync::Weak<Directory>,
    pub(in crate::edge) availability_quota: std::sync::Weak<crate::quota::Rows>,
    pub(in crate::edge) cartesia_voices: Option<std::sync::Weak<Vec<Value>>>,
    pub(in crate::edge) view: std::sync::Weak<crate::agent::View>,
    pub(in crate::edge) descendants: Vec<(usize, std::sync::Weak<crate::agent::View>)>,
    pub(in crate::edge) etag: Arc<str>,
    pub(in crate::edge) exact_digest: crate::tagged::ExactDigest,
    pub(in crate::edge) body: axum::body::Bytes,
    pub(in crate::edge) cached_at_ms: i64,
    pub(in crate::edge) ttl_ms: i64,
}

pub(in crate::edge) struct CachedBackgroundJobs {
    pub(in crate::edge) limited: bool,
    pub(in crate::edge) snapshot_revision: u64,
    pub(in crate::edge) directory: std::sync::Weak<Directory>,
    pub(in crate::edge) etag: Arc<str>,
    pub(in crate::edge) exact_digest: crate::tagged::ExactDigest,
    pub(in crate::edge) body: axum::body::Bytes,
    pub(in crate::edge) cached_at_ms: i64,
    pub(in crate::edge) ttl_ms: i64,
}

pub(in crate::edge) type CachedMcpServers = (Option<crate::owner::FileStamp>, Arc<Vec<String>>);

#[derive(Default)]
pub struct SnapshotCache {
    pub(in crate::edge) snapshots: Mutex<Vec<CachedSnapshot>>,
    pub(in crate::edge) scoped_snapshots: Mutex<Vec<ScopedCachedSnapshot>>,
    pub(in crate::edge) one_agent: Mutex<Vec<CachedOneAgent>>,
    pub(in crate::edge) background_jobs: Mutex<Vec<CachedBackgroundJobs>>,
    pub(in crate::edge) snapshot_delta: crate::delta::KeyedDeltaLog,
    pub(in crate::edge) jobs_delta: crate::delta::KeyedDeltaLog,
    pub(in crate::edge) hot_routes: Mutex<Vec<CachedHotRoute>>,
    pub(in crate::edge) quota_tracker: Mutex<QuotaTracker>,
    pub(in crate::edge) calls_probe: Mutex<Option<CachedCallsProbe>>,
    pub(in crate::edge) mcp_cache: Mutex<Option<CachedMcpServers>>,
    pub(in crate::edge) mutation_epoch: AtomicU64,
    pub(in crate::edge) model_options_refreshing: AtomicBool,
    pub(in crate::edge) model_options_disk_loaded: AtomicBool,
    pub(in crate::edge) snapshot_fill: tokio::sync::Mutex<()>,
    pub(in crate::edge) scoped_snapshot_fill: tokio::sync::Mutex<()>,
    pub(in crate::edge) model_options_fill: tokio::sync::Mutex<()>,
    pub(in crate::edge) harness_providers_fill: tokio::sync::Mutex<()>,
    pub(in crate::edge) backend_usage_fill: tokio::sync::Mutex<()>,
}

impl SnapshotCache {
    pub(in crate::edge) fn quota_epoch(&self, limits_version: u64) -> Option<u64> {
        self.quota_tracker
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .current_epoch(limits_version)
    }

    pub(in crate::edge) fn quota_content_epoch(&self) -> u64 {
        self.quota_tracker
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .content_epoch()
    }

    pub(in crate::edge) fn quota_matches(
        &self,
        limits_version: u64,
        expected_content_epoch: u64,
    ) -> bool {
        self.quota_tracker
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .matches(limits_version, expected_content_epoch)
    }

    pub(in crate::edge) fn record_quota_rows(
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

/// Returns `last_alive_ms` only when it actually affects the serialized availability row
/// (`state == "busy"` or `state == "unresponsive"`). Normal `"ok"` live turns omit `last_alive_ms`
/// and are bounded by `row_next_transition_ms` (`alive + UNRESPONSIVE_AFTER_MS`), so
/// streaming output tokens never bust the snapshot cache.
pub(in crate::edge) fn relevant_alive_ms(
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

pub(in crate::edge) fn views_and_alive_match(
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

pub(in crate::edge) fn collect_views_and_alive(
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
pub(in crate::edge) fn row_next_transition_ms(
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

pub(in crate::edge) fn snapshot_ttl_ms(
    agents: &[wire::WireAgentRow],
    directory: &Directory,
    now_ms: i64,
) -> i64 {
    let mut ttl = SNAPSHOT_TTL_QUIET_MS;
    for row in agents {
        let busy = row.busy.unwrap_or(false);
        let has_pending = row.pending_decision_count.unwrap_or(0) > 0;
        let member = if busy || has_pending {
            directory.by_session_any(&row.session)
        } else {
            None
        };
        let last_alive = if busy {
            member.and_then(|m| m.agent.last_alive_ms())
        } else {
            None
        };
        if let Some(until) = row.snoozed_until {
            ttl = ttl.min(until.saturating_sub(now_ms).max(0));
            if ttl == 0 {
                break;
            }
        }
        if has_pending
            && let Some(member) = member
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
pub(in crate::edge) fn snapshot_value_ttl_ms(
    agents: &[Value],
    directory: &Directory,
    now_ms: i64,
) -> i64 {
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
pub(in crate::edge) async fn resolve_mcp_servers(app: &App) -> Arc<Vec<String>> {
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

pub(in crate::edge) fn lookup_owner_snapshot(
    app: &App,
    probe: &SnapshotCacheProbe,
    directory: &Arc<Directory>,
    now_ms: i64,
) -> Option<(Arc<str>, crate::tagged::ExactDigest, axum::body::Bytes)> {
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
        .map(|entry| (Arc::clone(&entry.etag), entry.exact_digest, entry.body.clone()))
}

pub(in crate::edge) fn lookup_scoped_snapshot(
    app: &App,
    caller: &crate::tagged::Caller,
    probe: &SnapshotCacheProbe,
    directory: &Arc<Directory>,
    now_ms: i64,
) -> Option<(Arc<str>, crate::tagged::ExactDigest, axum::body::Bytes)> {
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
        .map(|entry| (Arc::clone(&entry.etag), entry.exact_digest, entry.body.clone()))
}

pub(in crate::edge) fn store_scoped_snapshot(cache: &SnapshotCache, entry: ScopedCachedSnapshot) {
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

pub(in crate::edge) fn collect_descendants(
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

pub(in crate::edge) fn descendants_match(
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

pub(in crate::edge) fn hash_calls_taking(
    defaults: &HashSet<String>,
    available: &HashSet<String>,
) -> u64 {
    let mut hash: u64 = 0xcbf29ce484222325;
    if !defaults.is_empty() {
        let mut a: Vec<&str> = defaults.iter().map(String::as_str).collect();
        a.sort_unstable();
        for s in a {
            hash = fnv1a_u64(hash, s.as_bytes());
            hash = fnv1a_u64(hash, &[1]);
        }
    }
    hash = fnv1a_u64(hash, &[0xff]);
    if !available.is_empty() {
        let mut b: Vec<&str> = available.iter().map(String::as_str).collect();
        b.sort_unstable();
        for s in b {
            hash = fnv1a_u64(hash, s.as_bytes());
            hash = fnv1a_u64(hash, &[2]);
        }
    }
    hash
}

/// Fast-path probe for live-call profiles (`agent-live/profiles`), avoiding async Mutex +
/// `spawn_blocking` directory scans when directory/profile file stamps and fleet `kept_epoch`
/// are unchanged.
pub(in crate::edge) async fn probe_calls_taking(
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

pub(in crate::edge) async fn snapshot_cache_key(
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
            org_generation: app.org.generation(),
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
