//! Bounded background disk retention hygiene for Host data directories.
//!
//! Runs off the boot path (after [`INITIAL_DELAY`]) and once every [`SWEEP_EVERY`] (24 hours):
//! - `data/heard/`: prunes completed diagnostic `.clip` files older than [`HEARD_MAX_AGE`] or
//!   exceeding [`HEARD_MAX_BYTES`] (oldest-first), plus stale abandoned `.*.tmp` files older than
//!   [`TEMP_STALE_AGE`]. Recent or in-progress files are never removed.
//! - `data/sub-agents/`: prunes finished or stale sub-agent metadata/log groups older than
//!   [`SUB_AGENTS_MAX_AGE`] or beyond the newest [`SUB_AGENTS_MAX_GROUPS`], while never deleting
//!   active/running helpers or recently touched groups.
//! - `data/uploads/`: leaves all user chat attachments and `.upload-records/*.json` untouched;
//!   only prunes provably orphaned hidden staging temp files (`.<name>.<12hex>`) left behind by
//!   an interrupted write and older than [`TEMP_STALE_AGE`].
//! - `data/transcriptions/`: runs the existing 30-day idempotency cache cleanup daily so
//!   long-running Hosts do not accumulate stale JSON files between restarts.
//! - Shared SQLite databases (`fleet.db`, `gallery.db`, `teams.db`, `playback-receipts.sqlite`,
//!   `client-events.sqlite`, `search.db`): runs bounded off-boot and daily non-blocking
//!   `PRAGMA wal_checkpoint(TRUNCATE)`, incremental vacuum, and `PRAGMA shrink_memory` through
//!   each store's existing writer so WAL files and SQLite pager caches never stay bloated.
//! - Dormant legacy agent `log.db` files (`data/agents/*/log.db`): runs a bounded, largest-first
//!   compaction pass strictly skipping active/running agents (never racing a live actor or waking
//!   any dormant actor), reclaiming superseded keyed rows, consolidated goal delta chains,
//!   legacy `auto_vacuum = NONE` freelists, and leftover WAL files without changing `user_version`
//!   or `MAX(seq)`.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant, SystemTime};

use crate::agent::AgentHandle;
use crate::edge::App;
use crate::fleet::Directory;

/// Delay after Host startup before the first hygiene sweep so boot I/O is never contended.
const INITIAL_DELAY: Duration = Duration::from_secs(60);
/// Interval between steady-state hygiene sweeps (24 hours).
const SWEEP_EVERY: Duration = Duration::from_secs(24 * 60 * 60);
/// Safety grace window: files modified more recently than this are never pruned.
const ACTIVE_GRACE: Duration = Duration::from_secs(5 * 60);
/// Minimum age before an abandoned temporary staging file may be pruned.
const TEMP_STALE_AGE: Duration = Duration::from_secs(60 * 60);

/// Maximum retention age for completed `.clip` files under `data/heard/`.
pub const HEARD_MAX_AGE: Duration = Duration::from_secs(30 * 24 * 60 * 60);
/// Maximum total bytes kept for completed `.clip` files under `data/heard/` (128 MiB).
pub const HEARD_MAX_BYTES: u64 = 128 * 1024 * 1024;

/// Maximum retention age for finished/stale sub-agent groups under `data/sub-agents/`.
pub const SUB_AGENTS_MAX_AGE: Duration = Duration::from_secs(14 * 24 * 60 * 60);
/// Maximum number of finished/stale sub-agent groups retained under `data/sub-agents/`.
pub const SUB_AGENTS_MAX_GROUPS: usize = 200;
/// Grace window for a sub-agent group that has `.session` (not active) and no `.exit` file.
const SUB_AGENT_NO_EXIT_SESSION_GRACE: Duration = Duration::from_secs(60 * 60);
/// Grace window for a raw worker group (no `.exit` and no `.session` file).
const SUB_AGENT_RAW_WORKER_GRACE: Duration = Duration::from_secs(24 * 60 * 60);

const SUB_AGENT_SUFFIXES: [&str; 5] = [".prompt.md", ".session", ".title", ".log", ".exit"];

/// Minimum combined on-disk size (`log.db` + `log.db-wal`) before a dormant legacy agent log is
/// prioritized for background compaction (4 MiB).
pub const DORMANT_LOG_MIN_BYTES: u64 = 4 * 1024 * 1024;
/// Maximum number of dormant `log.db` files compacted in one off-boot or daily hygiene pass.
pub const DORMANT_LOG_MAX_PER_SWEEP: usize = 25;
/// Soft wall-clock budget per hygiene pass for dormant `log.db` compaction.
pub const DORMANT_LOG_TIME_BUDGET: Duration = Duration::from_secs(30);
/// Leftover `-wal` threshold on a dormant `log.db` that triggers truncation even below 4 MiB.
const DORMANT_LOG_BLOATED_WAL_BYTES: u64 = 256 * 1024;

/// Summary of dormant legacy `log.db` compaction work performed during one hygiene sweep.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct DormantLogSweepStats {
    pub compacted: usize,
    pub bytes_reclaimed: u64,
    pub superseded_removed: usize,
    pub consolidated_removed: usize,
    pub migrated_auto_vacuum: usize,
    pub reclaimed_pages: u32,
}

impl DormantLogSweepStats {
    fn is_empty(self) -> bool {
        self.compacted == 0
    }
}

/// Snapshot of running vs dormant agents gathered from the Host's in-memory fleet directory
/// before running a blocking dormant `log.db` compaction sweep.
#[derive(Default)]
pub struct DormantLogTargets {
    /// Agent IDs currently running, opening, or holding live/queued work — strictly skipped.
    pub active_agent_ids: HashSet<String>,
    /// Handles for known agents so compaction acquires each handle's maintenance barrier and
    /// re-verifies dormancy immediately before writing, without waking any dormant agent.
    pub handles: HashMap<String, AgentHandle>,
}

impl DormantLogTargets {
    pub fn from_directory(directory: &Directory) -> Self {
        let mut targets = Self::default();
        for member in directory.members.iter().chain(&directory.janitors) {
            let id = member.record.agent_id.clone();
            let view = member.agent.view();
            let active = !member.agent.is_dormant()
                || view.broken.as_deref() == Some(crate::agent::OPENING)
                || view.status.live.is_some()
                || !view.status.waiting.is_empty()
                || view.status.queue_depth > 0;
            if active {
                targets.active_agent_ids.insert(id.clone());
            }
            targets.handles.insert(id, member.agent.clone());
        }
        targets
    }
}

/// Counts of files and bytes reclaimed during a hygiene pass.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct PruneStats {
    pub files: usize,
    pub bytes: u64,
}

impl PruneStats {
    fn record_removed(&mut self, bytes: u64) {
        self.files += 1;
        self.bytes = self.bytes.saturating_add(bytes);
    }

    fn is_empty(self) -> bool {
        self.files == 0
    }
}

/// Snapshot of active helper sessions and running background sub-agent/worker names gathered
/// from the Host's in-memory fleet directory before a blocking filesystem sweep.
#[derive(Debug, Default)]
pub struct ActiveSubAgents {
    pub active_sessions: HashSet<String>,
    pub active_names: HashSet<String>,
}

impl ActiveSubAgents {
    pub fn from_directory(directory: &Directory) -> Self {
        let mut active = Self::default();
        for member in directory.members.iter().chain(&directory.janitors) {
            if member.record.archived_at_ms.is_none() && member.record.deleted_at_ms.is_none() {
                active.active_sessions.insert(member.record.session.clone());
            }
            for job in &member.agent.view().jobs {
                if job.status.is_active() {
                    if let Some(name) = job.id.strip_prefix("sub-agent-")
                        && !name.is_empty()
                    {
                        active.active_names.insert(name.to_owned());
                    }
                    if !job.detail.is_empty() {
                        active.active_names.insert(job.detail.clone());
                        active.active_sessions.insert(job.detail.clone());
                    }
                    if let Some(stem) = Path::new(&job.log_path)
                        .file_name()
                        .and_then(|n| n.to_str())
                        .and_then(|n| n.strip_suffix(".log"))
                        && !stem.is_empty()
                    {
                        active.active_names.insert(stem.to_owned());
                    }
                }
            }
        }
        active
    }
}

/// Summary of which shared Host SQLite databases completed the periodic WAL checkpoint +
/// `PRAGMA shrink_memory` maintenance pass without error.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct SharedDbHygieneReport {
    pub fleet: bool,
    pub gallery: bool,
    pub teams: bool,
    pub playback: bool,
    pub client_events: bool,
    pub search: bool,
}

/// Runs non-blocking WAL truncation checkpointing, bounded incremental vacuum, and
/// `PRAGMA shrink_memory` across the Host's shared SQLite databases through their owning
/// writers (never opening competing connections or stalling active readers/writers).
pub async fn maintain_shared_databases(app: &App) -> SharedDbHygieneReport {
    let teams = app.teams.clone();
    let teams_ok = tokio::task::spawn_blocking(move || teams.maintain())
        .await
        .ok()
        .is_some_and(|res| res.is_ok());
    SharedDbHygieneReport {
        fleet: app.fleet.maintain().await.is_ok(),
        gallery: app.gallery.maintain().await.is_ok(),
        teams: teams_ok,
        playback: app.audio.maintain_playback().await.is_ok(),
        client_events: app.client_events.maintain().await.is_ok(),
        search: app.search.maintain().await.is_ok(),
    }
}

/// Starts the off-boot + daily storage hygiene task.
pub fn run(app: &App) {
    let app = app.clone();
    tokio::spawn(async move {
        tokio::time::sleep(INITIAL_DELAY).await;
        loop {
            let data_dir = app.config.data_dir.clone();
            let ears = app.ears.clone();
            let codecs = (app.config.engine == "sqlite")
                .then(|| clarp_codec::standard_set(&app.config.codec))
                .flatten();
            let directory = app.fleet.directory();
            let active = ActiveSubAgents::from_directory(&directory);
            let dormant_targets = DormantLogTargets::from_directory(&directory);
            drop(directory);
            let swept = tokio::task::spawn_blocking(move || {
                let now = SystemTime::now();
                let heard = prune_heard(&data_dir.join("heard"), now);
                let sub_agents = prune_sub_agents(&data_dir.join("sub-agents"), &active, now);
                let uploads = prune_upload_staging(&data_dir.join("uploads"), now);
                let dormant_logs =
                    codecs
                        .as_ref()
                        .map_or_else(DormantLogSweepStats::default, |codecs| {
                            compact_dormant_logs(
                                &data_dir.join("agents"),
                                &dormant_targets,
                                codecs,
                                now,
                            )
                        });
                ears.forget_old();
                (heard, sub_agents, uploads, dormant_logs)
            })
            .await;
            let _db_report = maintain_shared_databases(&app).await;
            if let Ok((heard, sub_agents, uploads, dormant_logs)) = swept {
                if !heard.is_empty() || !sub_agents.is_empty() || !uploads.is_empty() {
                    eprintln!(
                        "clarp-host: storage hygiene pruned heard={} ({}B) sub-agents={} ({}B) upload-staging={} ({}B)",
                        heard.files,
                        heard.bytes,
                        sub_agents.files,
                        sub_agents.bytes,
                        uploads.files,
                        uploads.bytes
                    );
                }
                if !dormant_logs.is_empty() {
                    eprintln!(
                        "clarp-host: storage hygiene compacted dormant-logs={} reclaimed={}B superseded={} consolidated={} migrated_auto_vacuum={} pages={}",
                        dormant_logs.compacted,
                        dormant_logs.bytes_reclaimed,
                        dormant_logs.superseded_removed,
                        dormant_logs.consolidated_removed,
                        dormant_logs.migrated_auto_vacuum,
                        dormant_logs.reclaimed_pages
                    );
                }
            }
            tokio::time::sleep(SWEEP_EVERY).await;
        }
    });
}

/// Prunes completed `.clip` files under `dir` (`data/heard/`) exceeding [`HEARD_MAX_AGE`] or
/// [`HEARD_MAX_BYTES`] (strictly oldest-first), plus stale abandoned `.*.tmp` files older than
/// [`TEMP_STALE_AGE`]. Never deletes symlinks, unrelated files, or files modified within
/// [`ACTIVE_GRACE`].
pub fn prune_heard(dir: &Path, now: SystemTime) -> PruneStats {
    prune_heard_with_limits(dir, now, HEARD_MAX_AGE, HEARD_MAX_BYTES)
}

fn prune_heard_with_limits(
    dir: &Path,
    now: SystemTime,
    max_age: Duration,
    max_bytes: u64,
) -> PruneStats {
    let mut stats = PruneStats::default();
    let Ok(entries) = fs::read_dir(dir) else {
        return stats;
    };
    struct ClipFile {
        modified: SystemTime,
        size: u64,
        path: PathBuf,
    }
    let mut clips: Vec<ClipFile> = Vec::new();
    for entry in entries.flatten() {
        let path = entry.path();
        let Ok(meta) = fs::symlink_metadata(&path) else {
            continue;
        };
        if !meta.is_file() {
            continue;
        }
        let Ok(modified) = meta.modified() else {
            continue;
        };
        let size = meta.len();
        let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        if name.starts_with('.') && name.ends_with(".tmp") {
            let age = now.duration_since(modified).unwrap_or_default();
            if age > TEMP_STALE_AGE && fs::remove_file(&path).is_ok() {
                stats.record_removed(size);
            }
            continue;
        }
        if path.extension().is_some_and(|ext| ext == "clip") {
            clips.push(ClipFile {
                modified,
                size,
                path,
            });
        }
    }

    // Pass 1: prune expired clips older than max_age (always sparing ACTIVE_GRACE).
    let mut kept = Vec::with_capacity(clips.len());
    let mut total_bytes: u64 = 0;
    for clip in clips {
        let age = now.duration_since(clip.modified).unwrap_or_default();
        if age >= ACTIVE_GRACE && age > max_age {
            if fs::remove_file(&clip.path).is_ok() {
                stats.record_removed(clip.size);
            }
        } else {
            total_bytes = total_bytes.saturating_add(clip.size);
            kept.push(clip);
        }
    }

    // Pass 2: enforce total byte cap strictly oldest-first.
    if total_bytes > max_bytes {
        kept.sort_unstable_by(|a, b| {
            a.modified
                .cmp(&b.modified)
                .then_with(|| a.path.cmp(&b.path))
        });
        for clip in kept {
            if total_bytes <= max_bytes {
                break;
            }
            let age = now.duration_since(clip.modified).unwrap_or_default();
            if age < ACTIVE_GRACE {
                continue;
            }
            if fs::remove_file(&clip.path).is_ok() {
                total_bytes = total_bytes.saturating_sub(clip.size);
                stats.record_removed(clip.size);
            }
        }
    }
    stats
}

fn split_sub_agent_file(name: &str) -> Option<(&str, &'static str)> {
    for suffix in SUB_AGENT_SUFFIXES {
        if let Some(base) = name.strip_suffix(suffix)
            && !base.is_empty()
        {
            return Some((base, suffix));
        }
    }
    None
}

/// Prunes finished/stale sub-agent groups under `dir` (`data/sub-agents/`) that are older than
/// [`SUB_AGENTS_MAX_AGE`] or beyond the newest [`SUB_AGENTS_MAX_GROUPS`], while never deleting
/// active helpers, running jobs, or recently touched groups.
pub fn prune_sub_agents(dir: &Path, active: &ActiveSubAgents, now: SystemTime) -> PruneStats {
    prune_sub_agents_with_limits(dir, active, now, SUB_AGENTS_MAX_AGE, SUB_AGENTS_MAX_GROUPS)
}

fn prune_sub_agents_with_limits(
    dir: &Path,
    active: &ActiveSubAgents,
    now: SystemTime,
    max_age: Duration,
    max_groups: usize,
) -> PruneStats {
    let mut stats = PruneStats::default();
    let Ok(entries) = fs::read_dir(dir) else {
        return stats;
    };
    struct Group {
        files: Vec<(PathBuf, u64)>,
        newest_mtime: SystemTime,
        has_exit: bool,
        session_path: Option<PathBuf>,
    }
    let mut groups: BTreeMap<String, Group> = BTreeMap::new();
    for entry in entries.flatten() {
        let path = entry.path();
        let Ok(meta) = fs::symlink_metadata(&path) else {
            continue;
        };
        if !meta.is_file() {
            continue;
        }
        let Ok(modified) = meta.modified() else {
            continue;
        };
        let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        let Some((base, suffix)) = split_sub_agent_file(name) else {
            continue;
        };
        let size = meta.len();
        let group = groups.entry(base.to_owned()).or_insert_with(|| Group {
            files: Vec::new(),
            newest_mtime: modified,
            has_exit: false,
            session_path: None,
        });
        if modified > group.newest_mtime {
            group.newest_mtime = modified;
        }
        if suffix == ".exit" {
            group.has_exit = true;
        } else if suffix == ".session" {
            group.session_path = Some(path.clone());
        }
        group.files.push((path, size));
    }

    let mut eligible: Vec<(String, Group)> = Vec::new();
    for (name, group) in groups {
        let age = now.duration_since(group.newest_mtime).unwrap_or_default();
        if age < ACTIVE_GRACE
            || active.active_names.contains(&name)
            || active.active_sessions.contains(&name)
        {
            continue;
        }
        let session_active = group
            .session_path
            .as_deref()
            .and_then(|p| fs::read_to_string(p).ok())
            .is_some_and(|raw| {
                let session = raw.trim();
                !session.is_empty()
                    && (active.active_sessions.contains(session)
                        || active.active_names.contains(session))
            });
        if session_active {
            continue;
        }
        if !group.has_exit {
            let grace = if group.session_path.is_some() {
                SUB_AGENT_NO_EXIT_SESSION_GRACE
            } else {
                SUB_AGENT_RAW_WORKER_GRACE
            };
            if age < grace {
                continue;
            }
        }
        eligible.push((name, group));
    }

    // Keep the newest `max_groups` finished/stale groups that are also within `max_age`.
    eligible.sort_unstable_by(|a, b| {
        b.1.newest_mtime
            .cmp(&a.1.newest_mtime)
            .then_with(|| a.0.cmp(&b.0))
    });
    for (rank, (_name, group)) in eligible.into_iter().enumerate() {
        let age = now.duration_since(group.newest_mtime).unwrap_or_default();
        if rank >= max_groups || age > max_age {
            for (path, size) in group.files {
                if fs::remove_file(&path).is_ok() {
                    stats.record_removed(size);
                }
            }
        }
    }
    stats
}

/// Returns `true` only for hidden crash-leftover staging temp files written by
/// `apps::written_whole`: `.<name>.<12 lowercase hex chars>`. Never matches normal user
/// attachments or `.upload-records/*.json`.
fn is_upload_staging_temp(name: &str) -> bool {
    let Some(rest) = name.strip_prefix('.') else {
        return false;
    };
    let Some((prefix, suffix)) = rest.rsplit_once('.') else {
        return false;
    };
    !prefix.is_empty()
        && suffix.len() == 12
        && suffix
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

/// Prunes only provably orphaned hidden upload staging temp files (`apps::written_whole`
/// `.<name>.<12hex>`) older than [`TEMP_STALE_AGE`] under `data/uploads/*/`. Never deletes user
/// chat attachments or `.upload-records/*.json`.
pub fn prune_upload_staging(root: &Path, now: SystemTime) -> PruneStats {
    let mut stats = PruneStats::default();
    let Ok(subdirs) = fs::read_dir(root) else {
        return stats;
    };
    for subdir in subdirs.flatten() {
        let dir_path = subdir.path();
        let Ok(dir_meta) = fs::symlink_metadata(&dir_path) else {
            continue;
        };
        if !dir_meta.is_dir() {
            continue;
        }
        let Ok(entries) = fs::read_dir(&dir_path) else {
            continue;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            let Ok(meta) = fs::symlink_metadata(&path) else {
                continue;
            };
            if !meta.is_file() {
                continue;
            }
            let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
                continue;
            };
            if !is_upload_staging_temp(name) {
                continue;
            }
            let Ok(modified) = meta.modified() else {
                continue;
            };
            let age = now.duration_since(modified).unwrap_or_default();
            if age > TEMP_STALE_AGE && fs::remove_file(&path).is_ok() {
                stats.record_removed(meta.len());
            }
        }
    }
    stats
}

fn log_disk_bytes(agent_dir: &Path) -> u64 {
    let db = fs::symlink_metadata(agent_dir.join("log.db"))
        .ok()
        .filter(|meta| meta.is_file())
        .map_or(0, |meta| meta.len());
    let wal = fs::symlink_metadata(agent_dir.join("log.db-wal"))
        .ok()
        .filter(|meta| meta.is_file())
        .map_or(0, |meta| meta.len());
    db.saturating_add(wal)
}

fn compact_dormant_log_at(
    agent_dir: &Path,
    codecs: &clarp_ports::codec::CodecSet,
    expected_last_seq: clarp_ports::log::Seq,
) -> Result<clarp_store_sqlite::CompactLogReport, clarp_ports::log::LogError> {
    use clarp_ports::log::{LogEngine as _, LogError};

    let mut goal_snapshot: Option<clarp_kernel::goals::GoalBookSnapshot> = None;
    clarp_store_sqlite::compact_log(
        agent_dir,
        codecs,
        clarp_store_sqlite::CompactLogSpec {
            expected_last_seq,
            superseded_kinds: clarp_actor::log_compaction::SUPERSEDED_KEYED_KINDS,
            consolidated_kind: Some(clarp_actor::log_compaction::CONSOLIDATED_GOAL_KIND),
        },
        |key, touches_max| {
            if goal_snapshot.is_none() {
                let log =
                    clarp_store_sqlite::SqliteEngine.read_committed(agent_dir, codecs.clone())?;
                if log.last_seq()? != expected_last_seq {
                    return Err(LogError::Storage(
                        "dormant log advanced during goal replay".into(),
                    ));
                }
                let snapshot = clarp_actor::log_compaction::replay_goal_snapshot(&*log)
                    .map_err(|e| LogError::Storage(e.to_string()))?;
                drop(log);
                goal_snapshot = Some(snapshot);
            }
            let Some(goals) = goal_snapshot.as_ref() else {
                return Ok(None);
            };
            clarp_actor::log_compaction::build_goal_compaction_bodies(goals, key, touches_max)
                .map(|opt| {
                    opt.map(|bodies| clarp_store_sqlite::ConsolidatedKeyPayload {
                        consolidated_body: bodies.consolidated,
                        noop_tail_body: bodies.noop_tail,
                    })
                })
                .map_err(|e| LogError::Storage(e.to_string()))
        },
    )
}

/// Runs a bounded, largest-first compaction sweep over dormant legacy `data/agents/*/log.db`
/// files, strictly skipping active/running agents and never waking dormant actors.
pub fn compact_dormant_logs(
    agents_dir: &Path,
    targets: &DormantLogTargets,
    codecs: &clarp_ports::codec::CodecSet,
    now: SystemTime,
) -> DormantLogSweepStats {
    compact_dormant_logs_with_limits(
        agents_dir,
        targets,
        codecs,
        now,
        DORMANT_LOG_MIN_BYTES,
        DORMANT_LOG_MAX_PER_SWEEP,
        DORMANT_LOG_TIME_BUDGET,
    )
}

fn compact_dormant_logs_with_limits(
    agents_dir: &Path,
    targets: &DormantLogTargets,
    codecs: &clarp_ports::codec::CodecSet,
    now: SystemTime,
    min_bytes: u64,
    max_per_sweep: usize,
    time_budget: Duration,
) -> DormantLogSweepStats {
    let mut stats = DormantLogSweepStats::default();
    if max_per_sweep == 0 {
        return stats;
    }
    let Ok(entries) = fs::read_dir(agents_dir) else {
        return stats;
    };

    let mut candidates: Vec<(u64, String, PathBuf)> = Vec::new();
    for entry in entries.flatten() {
        let dir = entry.path();
        let Ok(dir_meta) = fs::symlink_metadata(&dir) else {
            continue;
        };
        if !dir_meta.is_dir() {
            continue;
        }
        let Some(agent_id) = dir.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        if targets.active_agent_ids.contains(agent_id) {
            continue;
        }
        let db_path = dir.join("log.db");
        let Ok(db_meta) = fs::symlink_metadata(&db_path) else {
            continue;
        };
        if !db_meta.is_file() {
            continue;
        }
        let wal_meta = fs::symlink_metadata(dir.join("log.db-wal"))
            .ok()
            .filter(|meta| meta.is_file());
        let db_bytes = db_meta.len();
        let wal_bytes = wal_meta.as_ref().map_or(0, fs::Metadata::len);
        let total_bytes = db_bytes.saturating_add(wal_bytes);
        if total_bytes < min_bytes && wal_bytes <= DORMANT_LOG_BLOATED_WAL_BYTES {
            continue;
        }
        if !targets.handles.contains_key(agent_id) {
            let newest_mtime = [
                db_meta.modified().ok(),
                wal_meta.and_then(|meta| meta.modified().ok()),
            ]
            .into_iter()
            .flatten()
            .max();
            if newest_mtime.is_none_or(|modified| {
                now.duration_since(modified).unwrap_or_default() < ACTIVE_GRACE
            }) {
                continue;
            }
        }
        candidates.push((total_bytes, agent_id.to_owned(), dir));
    }

    candidates.sort_unstable_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.cmp(&b.1)));

    let started = Instant::now();
    for (_, agent_id, dir) in candidates {
        if stats.compacted >= max_per_sweep || started.elapsed() >= time_budget {
            break;
        }
        let Ok(Some(probe)) = clarp_store_sqlite::probe_log_compaction(
            &dir,
            clarp_actor::log_compaction::SUPERSEDED_KEYED_KINDS,
            Some(clarp_actor::log_compaction::CONSOLIDATED_GOAL_KIND),
        ) else {
            continue;
        };
        if !probe.needs_work(DORMANT_LOG_BLOATED_WAL_BYTES) {
            continue;
        }
        let before_bytes = log_disk_bytes(&dir);
        let report = if let Some(handle) = targets.handles.get(&agent_id) {
            match handle.compact_if_dormant(|agent_dir, agent_codecs| {
                compact_dormant_log_at(agent_dir, agent_codecs, probe.last_seq)
            }) {
                Some(Ok(report)) => report,
                None | Some(Err(_)) => continue,
            }
        } else {
            match compact_dormant_log_at(&dir, codecs, probe.last_seq) {
                Ok(report) => report,
                Err(_) => continue,
            }
        };
        let after_bytes = log_disk_bytes(&dir);
        let reclaimed = before_bytes.saturating_sub(after_bytes);
        if report.superseded_removed > 0
            || report.consolidated_removed > 0
            || report.migrated_auto_vacuum
            || report.reclaimed_pages > 0
            || reclaimed > 0
        {
            stats.compacted += 1;
            stats.bytes_reclaimed = stats.bytes_reclaimed.saturating_add(reclaimed);
            stats.superseded_removed += report.superseded_removed;
            stats.consolidated_removed += report.consolidated_removed;
            stats.migrated_auto_vacuum += usize::from(report.migrated_auto_vacuum);
            stats.reclaimed_pages = stats.reclaimed_pages.saturating_add(report.reclaimed_pages);
        }
    }
    stats
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;
    use std::fs::File;
    use std::io::Write as _;

    struct TempDir(PathBuf);

    impl TempDir {
        fn new(label: &str) -> Self {
            let path = std::env::temp_dir().join(format!(
                "clarp-storage-hygiene-{label}-{}",
                crate::ids::hex(6)
            ));
            let _ = fs::remove_dir_all(&path);
            fs::create_dir_all(&path).unwrap();
            Self(path)
        }

        fn path(&self) -> &Path {
            &self.0
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn write_sized(path: &Path, bytes: usize, modified: SystemTime) {
        let mut f = File::create(path).unwrap();
        f.write_all(&vec![b'x'; bytes]).unwrap();
        f.set_modified(modified).unwrap();
    }

    #[test]
    fn heard_prunes_expired_and_oversized_clips_oldest_first_while_protecting_active() {
        let dir = TempDir::new("heard");
        let now = SystemTime::UNIX_EPOCH + Duration::from_secs(2_000_000_000);
        let day = Duration::from_secs(86_400);

        // Expired clip (> 30d old): must be pruned.
        let expired = dir.path().join("00000001.clip");
        write_sized(&expired, 100, now - day * 31);

        // Three completed clips within 30d: 60B (oldest), 60B (middle), 60B (recent).
        // With a 130B cap, the oldest (10d) must be pruned, keeping middle (5d) + recent (10m) = 120B.
        let oldest = dir.path().join("00000002.clip");
        write_sized(&oldest, 60, now - day * 10);
        let middle = dir.path().join("00000003.clip");
        write_sized(&middle, 60, now - day * 5);
        let recent = dir.path().join("00000004.clip");
        write_sized(&recent, 60, now - Duration::from_secs(600));

        // Brand-new clip within ACTIVE_GRACE (1m old): always protected even if cap is tight.
        let active_clip = dir.path().join("00000005.clip");
        write_sized(&active_clip, 10, now - Duration::from_secs(60));

        // In-progress .tmp (30s old) must be preserved; stale .tmp (2h old) must be pruned.
        let fresh_tmp = dir.path().join(".abcdef012345.tmp");
        write_sized(&fresh_tmp, 50, now - Duration::from_secs(30));
        let stale_tmp = dir.path().join(".fedcba987654.tmp");
        write_sized(&stale_tmp, 50, now - Duration::from_secs(7_200));

        // Unrelated file must never be touched.
        let unrelated = dir.path().join("notes.txt");
        write_sized(&unrelated, 40, now - day * 100);

        let stats = prune_heard_with_limits(dir.path(), now, HEARD_MAX_AGE, 130);
        assert_eq!(stats.files, 3); // expired + oldest + stale_tmp
        assert_eq!(stats.bytes, 100 + 60 + 50);
        assert!(!expired.exists());
        assert!(!oldest.exists());
        assert!(!stale_tmp.exists());
        assert!(middle.exists());
        assert!(recent.exists());
        assert!(active_clip.exists());
        assert!(fresh_tmp.exists());
        assert!(unrelated.exists());
    }

    #[test]
    fn sub_agents_prunes_stale_and_excess_groups_while_preserving_active_and_latest_cap() {
        let dir = TempDir::new("sub-agents");
        let now = SystemTime::UNIX_EPOCH + Duration::from_secs(2_000_000_000);
        let day = Duration::from_secs(86_400);

        let make_group = |name: &str, age: Duration, with_exit: bool, session: Option<&str>| {
            let ts = now - age;
            write_sized(&dir.path().join(format!("{name}.prompt.md")), 20, ts);
            write_sized(&dir.path().join(format!("{name}.title")), 10, ts);
            write_sized(&dir.path().join(format!("{name}.log")), 30, ts);
            if let Some(sess) = session {
                let p = dir.path().join(format!("{name}.session"));
                let mut f = File::create(&p).unwrap();
                f.write_all(format!("{sess}\n").as_bytes()).unwrap();
                f.set_modified(ts).unwrap();
            }
            if with_exit {
                write_sized(&dir.path().join(format!("{name}.exit")), 2, ts);
            }
        };

        // 1. Active helper (even if old) -> MUST be preserved.
        make_group("active-helper", day * 20, false, Some("live-session-1"));
        // 2. Active background job by name -> MUST be preserved.
        make_group("active-job", day * 20, false, None);
        // 3. Running raw worker (no .exit, no .session, 2h old < 24h grace) -> MUST be preserved.
        make_group("raw-worker-live", Duration::from_secs(7_200), false, None);
        // 4. Stale archived helper without .exit (2d old, session not active) -> eligible, pruned when > cap.
        make_group("stale-no-exit", day * 2, false, Some("archived-sess"));
        // 5. Old finished helper (20d old > 14d max age) -> MUST be pruned even if within cap.
        make_group("expired-done", day * 20, true, Some("old-sess"));
        // 6. Three recent finished helpers (1h, 2h, 3h old); with max_groups=2, keep 1h & 2h, prune 3h + stale-no-exit.
        make_group("done-newest", Duration::from_secs(3_600), true, Some("s1"));
        make_group("done-second", Duration::from_secs(7_200), true, Some("s2"));
        make_group("done-third", Duration::from_secs(10_800), true, Some("s3"));

        let mut active = ActiveSubAgents::default();
        active.active_sessions.insert("live-session-1".into());
        active.active_names.insert("active-job".into());

        let stats = prune_sub_agents_with_limits(dir.path(), &active, now, SUB_AGENTS_MAX_AGE, 2);

        // Protected groups remain intact.
        assert!(dir.path().join("active-helper.prompt.md").exists());
        assert!(dir.path().join("active-job.prompt.md").exists());
        assert!(dir.path().join("raw-worker-live.prompt.md").exists());
        // Top 2 recent finished groups remain intact.
        assert!(dir.path().join("done-newest.prompt.md").exists());
        assert!(dir.path().join("done-second.prompt.md").exists());
        // Excess and expired finished/stale groups are completely removed.
        assert!(!dir.path().join("done-third.prompt.md").exists());
        assert!(!dir.path().join("done-third.exit").exists());
        assert!(!dir.path().join("stale-no-exit.prompt.md").exists());
        assert!(!dir.path().join("expired-done.prompt.md").exists());
        assert_eq!(stats.files, 5 + 4 + 5); // done-third(5) + stale-no-exit(4) + expired-done(5)
    }

    #[test]
    fn upload_staging_prunes_only_stale_hidden_temp_files_and_preserves_attachments() {
        let dir = TempDir::new("uploads");
        let now = SystemTime::UNIX_EPOCH + Duration::from_secs(2_000_000_000);
        let session_dir = dir.path().join("neon-fixer");
        let records_dir = dir.path().join(".upload-records");
        fs::create_dir_all(&session_dir).unwrap();
        fs::create_dir_all(&records_dir).unwrap();

        let attachment = session_dir.join("u-062d60feebd46303711c2ac9-clipboard.jpg");
        write_sized(&attachment, 500, now - Duration::from_secs(86_400 * 60));
        let record = records_dir
            .join("03b7d2a3b298efbe75705eebee7091c184c302c06807ca5400064c00fe5dd03c.json");
        write_sized(&record, 200, now - Duration::from_secs(86_400 * 60));

        let fresh_staging = session_dir.join(".u-abc.0123456789ab");
        write_sized(&fresh_staging, 100, now - Duration::from_secs(60));
        let stale_staging = session_dir.join(".u-abc.abcdef012345");
        write_sized(&stale_staging, 120, now - Duration::from_secs(7_200));
        let stale_rec_staging = records_dir.join(".record.json.fedcba987654");
        write_sized(&stale_rec_staging, 80, now - Duration::from_secs(7_200));

        let stats = prune_upload_staging(dir.path(), now);
        assert_eq!(stats.files, 2);
        assert_eq!(stats.bytes, 200);
        assert!(attachment.exists());
        assert!(record.exists());
        assert!(fresh_staging.exists());
        assert!(!stale_staging.exists());
        assert!(!stale_rec_staging.exists());
    }

    #[tokio::test]
    async fn shared_db_hygiene_truncates_bloated_wals_across_host_stores() {
        use clarp_ports::blobs::BlobEngine as _;
        use clarp_ports::kv::KeyValueEngine as _;

        let dir = TempDir::new("shared-db-wal");
        let root = dir.path();

        // Disabled / unopened desks must be clean no-ops that never create database files.
        crate::teams::Desk::disabled().maintain().unwrap();
        crate::audio::Desk::default()
            .maintain_playback()
            .await
            .unwrap();
        let missing_ce = root.join("unopened-client-events.sqlite");
        crate::client_events::Desk::new(missing_ce.clone())
            .maintain()
            .await
            .unwrap();
        assert!(!missing_ce.exists());
        let missing_search = root.join("unopened-search.db");
        crate::search::Desk::disabled(missing_search.clone())
            .maintain()
            .await
            .unwrap();
        assert!(!missing_search.exists());

        let seed_kv_bloated_wal = |path: &Path, table: &str, count: usize| {
            let mut kv = clarp_store_sqlite::SqliteKeyValue::new()
                .open(path)
                .unwrap();
            // Pin WAL briefly with a read-only connection so closing kv leaves the bloated WAL on disk.
            let reader = rusqlite::Connection::open_with_flags(
                path,
                rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY
                    | rusqlite::OpenFlags::SQLITE_OPEN_NO_MUTEX,
            )
            .unwrap();
            reader.execute_batch("BEGIN DEFERRED;").unwrap();
            let _: i64 = reader
                .query_row("SELECT count(*) FROM kv", [], |row| row.get(0))
                .unwrap();
            let payload = vec![b'z'; 4000];
            let writes: Vec<_> = (0..count)
                .map(|i| (table.to_owned(), format!("k-{i:04}"), Some(payload.clone())))
                .collect();
            kv.put_together(&writes).unwrap();
            drop(kv);
            drop(reader);
        };

        // 1. fleet.db via SqliteKeyValue::maintain()
        let fleet_path = root.join("fleet.db");
        let fleet_wal = root.join("fleet.db-wal");
        seed_kv_bloated_wal(&fleet_path, "kept.test", 40);
        assert!(fs::metadata(&fleet_wal).map_or(0, |m| m.len()) > 64 * 1024);
        let mut fleet_kv = clarp_store_sqlite::SqliteKeyValue::new()
            .open(&fleet_path)
            .unwrap();
        fleet_kv.maintain().unwrap();
        assert_eq!(fs::metadata(&fleet_wal).map_or(0, |m| m.len()), 0);
        assert_eq!(fleet_kv.list("kept.test").unwrap().len(), 40);
        drop(fleet_kv);

        // 2. teams.db via teams::Desk::maintain()
        let teams_path = root.join("teams.db");
        let teams_wal = root.join("teams.db-wal");
        seed_kv_bloated_wal(&teams_path, "hygiene-pad", 40);
        assert!(fs::metadata(&teams_wal).map_or(0, |m| m.len()) > 64 * 1024);
        let teams_kv = clarp_store_sqlite::SqliteKeyValue::new()
            .open(&teams_path)
            .unwrap();
        let teams_desk = crate::teams::Desk::open(teams_kv).unwrap();
        teams_desk.maintain().unwrap();
        assert_eq!(fs::metadata(&teams_wal).map_or(0, |m| m.len()), 0);
        drop(teams_desk);

        // 3. playback-receipts.sqlite via audio::Receipts::maintain()
        let pb_path = root.join("playback-receipts.sqlite");
        let pb_wal = root.join("playback-receipts.sqlite-wal");
        seed_kv_bloated_wal(&pb_path, "hygiene-pad", 40);
        assert!(fs::metadata(&pb_wal).map_or(0, |m| m.len()) > 64 * 1024);
        let receipts = crate::audio::Receipts::open(&pb_path, true).unwrap();
        receipts.maintain().await.unwrap();
        assert_eq!(fs::metadata(&pb_wal).map_or(0, |m| m.len()), 0);
        drop(receipts);

        // 4. gallery.db via gallery::Writer::maintain()
        let gallery_path = root.join("gallery.db");
        let gallery_wal = root.join("gallery.db-wal");
        seed_kv_bloated_wal(&gallery_path, "hygiene-pad", 40);
        assert!(fs::metadata(&gallery_wal).map_or(0, |m| m.len()) > 64 * 1024);
        let gallery_kv = clarp_store_sqlite::SqliteKeyValue::new()
            .open(&gallery_path)
            .unwrap();
        let blobs = clarp_store_files::FileBlobs
            .open(&root.join("media"))
            .unwrap();
        let gallery_store = crate::gallery::Store::open(gallery_kv, blobs).unwrap();
        let gallery_writer = crate::gallery::Writer::start(gallery_store).unwrap();
        gallery_writer.maintain().await.unwrap();
        assert_eq!(fs::metadata(&gallery_wal).map_or(0, |m| m.len()), 0);
        drop(gallery_writer);

        // 5. client-events.sqlite via client_events::Desk::maintain()
        let ce_path = root.join("client-events.sqlite");
        let ce_wal = root.join("client-events.sqlite-wal");
        let base_ms = 1_700_000_000_000_i64;
        {
            let mut store = clarp_store_sqlite::client_events::Store::open(&ce_path).unwrap();
            let reader = rusqlite::Connection::open_with_flags(
                &ce_path,
                rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY
                    | rusqlite::OpenFlags::SQLITE_OPEN_NO_MUTEX,
            )
            .unwrap();
            reader.execute_batch("BEGIN DEFERRED;").unwrap();
            let _: i64 = reader
                .query_row("SELECT count(*) FROM client_events", [], |row| row.get(0))
                .unwrap();
            let detail = "e".repeat(3000);
            let rows: Vec<_> = (0..40_i64)
                .map(|i| clarp_store_sqlite::client_events::Event {
                    received_at: base_ms + i,
                    device: "phone".into(),
                    client: "ios".into(),
                    client_build: "1".into(),
                    client_contract: Some(233),
                    server_id: "srv".into(),
                    event: "error".into(),
                    level: "error".into(),
                    detail: Some(detail.clone()),
                    trace_id: None,
                    kept: true,
                })
                .collect();
            store.record(&rows, "phone", base_ms + 100).unwrap();
            drop(store);
            drop(reader);
        }
        assert!(fs::metadata(&ce_wal).map_or(0, |m| m.len()) > 64 * 1024);
        let ce_desk = crate::client_events::Desk::new(ce_path.clone());
        // Open the Desk's connection with a non-expiring prune, then run hygiene maintain().
        ce_desk.prune(base_ms + 200).await.unwrap();
        ce_desk.maintain().await.unwrap();
        assert_eq!(fs::metadata(&ce_wal).map_or(0, |m| m.len()), 0);

        // Verify user_version remained untouched across every database.
        for (path, expected_uv) in [
            (&fleet_path, 1_i64),
            (&teams_path, 1_i64),
            (&pb_path, 1_i64),
            (&gallery_path, 1_i64),
            (&ce_path, 0_i64),
        ] {
            let conn = rusqlite::Connection::open(path).unwrap();
            let uv: i64 = conn
                .query_row("PRAGMA user_version", [], |row| row.get(0))
                .unwrap();
            assert_eq!(
                uv,
                expected_uv,
                "{} user_version must not change",
                path.display()
            );
        }
    }

    struct SeededLegacyLog {
        last_seq: clarp_ports::log::Seq,
        goals: clarp_kernel::goals::GoalBook,
        artifacts: clarp_kernel::artifacts::ArtifactBook,
        plan1_id: String,
        doc_v1: serde_json::Value,
        doc_latest: serde_json::Value,
        ledger: (Vec<clarp_kernel::goals::ledger::Event>, bool),
        next_event: i64,
        bytes_before: u64,
    }

    fn incompressible_pad(seed: u64, words: usize) -> String {
        let mut state = seed.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut out = String::with_capacity(words * 16);
        for _ in 0..words {
            state = state
                .wrapping_mul(6_364_136_223_846_793_005)
                .wrapping_add(1_442_695_040_888_963_407);
            use std::fmt::Write as _;
            let _ = write!(out, "{state:016x}");
        }
        out
    }

    fn seed_legacy_bloated_log(
        root: &Path,
        agent_id: &str,
        checkpoints: i64,
        artifact_revs: i64,
        modified: SystemTime,
    ) -> SeededLegacyLog {
        use clarp_actor::{Actor, Kept, Profile};
        use clarp_backend::scripted::Scripted;
        use clarp_kernel::artifacts::{Artifact, Ctx as ArtifactCtx, Maker, New as NewArt};
        use clarp_kernel::goals::{Owner, World};
        use clarp_ports::log::LogEngine as _;
        use serde_json::json;
        use std::sync::Arc;

        let agent_dir = root.join("agents").join(agent_id);
        fs::create_dir_all(&agent_dir).unwrap();
        let db_path = agent_dir.join("log.db");
        {
            // Pre-create a legacy auto_vacuum = NONE (0) v2 schema so SqliteEngine::open keeps
            // auto_vacuum = 0 (reproducing pre-Wave-5 workstation-a legacy log.db files).
            let conn = rusqlite::Connection::open(&db_path).unwrap();
            conn.execute_batch(
                "PRAGMA auto_vacuum=NONE;
                 PRAGMA journal_mode=WAL;
                 CREATE TABLE item (
                     seq   INTEGER PRIMARY KEY,
                     turn  INTEGER,
                     kind  INTEGER NOT NULL,
                     ts    INTEGER NOT NULL,
                     key   TEXT,
                     codec INTEGER NOT NULL,
                     body  BLOB    NOT NULL
                 );
                 CREATE INDEX item_kind_seq ON item(kind, seq);
                 CREATE INDEX item_key_seq  ON item(key, seq) WHERE key IS NOT NULL;
                 CREATE INDEX item_rows_seq ON item(seq) WHERE kind BETWEEN 100 AND 105;
                 CREATE INDEX item_conv_seq ON item(seq) WHERE kind BETWEEN 100 AND 199;
                 PRAGMA user_version=2;",
            )
            .unwrap();
        }

        let codecs = clarp_codec::standard_set("zstd").unwrap();
        let engine = clarp_store_sqlite::SqliteEngine::new();
        let backend = Arc::new(Scripted::echo());
        let profile = Profile {
            agent_id: agent_id.to_owned(),
            session: format!("sess-{agent_id}"),
            conversation_id: format!("conv-{agent_id}"),
            dir: agent_dir.clone(),
            run_dir: root.join("run"),
            cwd: root.join("work"),
            model: None,
            effort: None,
            told: None,
            tool_env: vec![("CLARP_HOST_ADDR".into(), "127.0.0.1:1".into())],
            stop_grace_ms: 3_000,
            keep_spools: false,
            accounts: clarp_kernel::recovery::Accounts::None,
            epoch: "epoch-hygiene".into(),
            hides_coordination: true,
        };
        let log = engine.open(&agent_dir, codecs).unwrap();
        let (mut actor, _) = Actor::open(profile, backend, log, 1_000).unwrap();

        let owner = Owner {
            agent_id,
            session: &format!("sess-{agent_id}"),
        };
        let mut seq_hex = 0u64;
        let mut next_hex = |bytes: usize| {
            seq_hex += 1;
            format!("{seq_hex:0width$x}", width = bytes * 2)
        };
        let mut now = 2_000_i64;
        let goal_change = {
            let mut world = World {
                now_ms: now,
                native_session: "native-1",
                queue_revision: 0,
                token_hex: &mut next_hex,
                has_job: &|_, _| false,
            };
            actor
                .goals()
                .create(
                    owner,
                    "primary",
                    "Legacy Dormant Goal",
                    &json!([{"title": "Step One"}, {"title": "Step Two"}]),
                    Some(&json!({
                        "outcome": "Compact dormant legacy logs safely",
                        "limits": "Zero data loss",
                        "criteria": ["Replay parity preserved"],
                        "enroll": true
                    })),
                    &mut world,
                )
                .unwrap()
        };
        let plan1_id = goal_change.plan.plan_id.clone();
        actor
            .keep(
                &Kept {
                    goal: Some(&goal_change),
                    ..Default::default()
                },
                now,
            )
            .unwrap();

        for doc_rev in 0..2_i64 {
            now += 100;
            let rev = actor.goals().plan(&plan1_id).unwrap().revision;
            let doc_change = {
                let mut world = World {
                    now_ms: now,
                    native_session: "native-1",
                    queue_revision: 0,
                    token_hex: &mut next_hex,
                    has_job: &|_, _| false,
                };
                actor
                    .goals()
                    .act(
                        &plan1_id,
                        rev,
                        "document",
                        &json!({
                            "name": "notes",
                            "format": "markdown",
                            "content": format!("Doc rev {doc_rev}: {}", "body ".repeat(300)),
                            "reason": format!("rev {doc_rev}"),
                            "document_revision": doc_rev
                        }),
                        &mut world,
                    )
                    .unwrap()
            };
            actor
                .keep(
                    &Kept {
                        goal: Some(&doc_change),
                        ..Default::default()
                    },
                    now,
                )
                .unwrap();
        }

        for i in 0..checkpoints {
            now += 100;
            let rev = actor.goals().plan(&plan1_id).unwrap().revision;
            let ckpt = {
                let mut world = World {
                    now_ms: now,
                    native_session: "native-1",
                    queue_revision: 0,
                    token_hex: &mut next_hex,
                    has_job: &|_, _| false,
                };
                actor
                    .goals()
                    .act(
                        &plan1_id,
                        rev,
                        "checkpoint",
                        &json!({
                            "progress": format!("Checkpoint {i}: progress update"),
                            "next_work": format!("Next after {i}"),
                        }),
                        &mut world,
                    )
                    .unwrap()
            };
            actor
                .keep(
                    &Kept {
                        goal: Some(&ckpt),
                        ..Default::default()
                    },
                    now,
                )
                .unwrap();
        }

        let maker = Maker {
            agent_id,
            session: &format!("sess-{agent_id}"),
            persona: "Legacy",
        };
        let mut art_id = String::new();
        for i in 0..artifact_revs {
            now += 10;
            let media = actor.media().clone();
            let mut tok = |bytes: usize| next_hex(bytes);
            let mut ctx = ArtifactCtx {
                now_ms: now,
                token_hex: &mut tok,
                taken: &|_| false,
                published: &media,
                elsewhere: &|_| false,
                page: &|_| None,
            };
            let made: Artifact = if i == 0 {
                let made = actor
                    .artifacts()
                    .create(
                        maker,
                        &NewArt {
                            kind: "document".into(),
                            title: "Report".into(),
                            summary: "v0".into(),
                            status: "ready".into(),
                            payload: Some(json!({
                                "content": format!("v0 {}", incompressible_pad(999, 384))
                            })),
                            ..Default::default()
                        },
                        &mut ctx,
                    )
                    .unwrap();
                art_id = made.artifact.artifact_id.clone();
                made.artifact
            } else {
                let mut existing = actor.artifacts().any(&art_id).unwrap().clone();
                existing.summary = format!("v{i}");
                existing.payload.insert(
                    "content".into(),
                    json!(format!("v{i} {}", incompressible_pad(1000 + i as u64, 384))),
                );
                existing.updated_at = now;
                existing
            };
            actor
                .keep(
                    &Kept {
                        artifacts: &[made],
                        ..Default::default()
                    },
                    now,
                )
                .unwrap();
        }

        // Second plan ending at MAX(seq) so the noop_tail path is exercised too.
        let plan2 = {
            let mut world = World {
                now_ms: now + 50,
                native_session: "native-1",
                queue_revision: 0,
                token_hex: &mut next_hex,
                has_job: &|_, _| false,
            };
            actor
                .goals()
                .create(
                    owner,
                    "tail-plan",
                    "Tail Plan",
                    &json!([{"title": "Tail Step"}]),
                    None,
                    &mut world,
                )
                .unwrap()
        };
        let plan2_id = plan2.plan.plan_id.clone();
        now += 50;
        actor
            .keep(
                &Kept {
                    goal: Some(&plan2),
                    ..Default::default()
                },
                now,
            )
            .unwrap();
        let step_id = actor.goals().plan(&plan2_id).unwrap().items[0]
            .item_id
            .clone();
        for status in ["in_progress", "pending", "in_progress"] {
            now += 50;
            let step_change = actor
                .goals()
                .step(&step_id, None, status, None, now)
                .unwrap();
            actor
                .keep(
                    &Kept {
                        goal: Some(&step_change),
                        ..Default::default()
                    },
                    now,
                )
                .unwrap();
        }

        let last_seq = actor.last_seq();
        let goals = actor.goals().clone();
        let artifacts = actor.artifacts().clone();
        let doc_v1 = goals.read(&plan1_id, "notes", Some(1)).unwrap();
        let doc_latest = goals.read(&plan1_id, "notes", None).unwrap();
        let ledger = actor.goal_events(&plan1_id, 0, 500).unwrap();
        let next_event = actor.next_goal_event_id().unwrap();
        drop(actor);

        for name in ["log.db", "log.db-wal"] {
            let path = agent_dir.join(name);
            if path.is_file() {
                File::options()
                    .write(true)
                    .open(&path)
                    .unwrap()
                    .set_modified(modified)
                    .unwrap();
            }
        }
        let bytes_before = log_disk_bytes(&agent_dir);
        SeededLegacyLog {
            last_seq,
            goals,
            artifacts,
            plan1_id,
            doc_v1,
            doc_latest,
            ledger,
            next_event,
            bytes_before,
        }
    }

    #[test]
    fn dormant_legacy_log_hygiene_shrinks_dormant_skips_active_and_preserves_replay() {
        use clarp_actor::{Actor, Profile};
        use clarp_backend::scripted::Scripted;
        use clarp_kernel::artifacts::{ArtifactBook, ArtifactRecord};
        use clarp_kernel::goals::{GoalBook, GoalRecord};
        use clarp_kernel::journal::kind;
        use clarp_ports::log::{Kinds, LogEngine as _};
        use std::sync::Arc;

        let dir = TempDir::new("dormant-legacy-logs");
        let root = dir.path();
        let agents_dir = root.join("agents");
        let now = SystemTime::now();
        let old = now - Duration::from_secs(3_600);

        // 1. Dormant legacy bloated agent (auto_vacuum=0, >200 checkpoints so history_offset > 0).
        let dormant = seed_legacy_bloated_log(root, "dormant-a1", 215, 100, old);
        // 2. Active/running agent with identical bloat — MUST be strictly skipped.
        let active = seed_legacy_bloated_log(root, "active-a2", 215, 100, old);
        // 3. Recently touched untracked directory (within ACTIVE_GRACE) — MUST be skipped.
        let fresh =
            seed_legacy_bloated_log(root, "fresh-a3", 40, 30, now - Duration::from_secs(30));

        for id in ["dormant-a1", "active-a2", "fresh-a3"] {
            let conn = rusqlite::Connection::open(agents_dir.join(id).join("log.db")).unwrap();
            let av: i64 = conn
                .query_row("PRAGMA auto_vacuum", [], |row| row.get(0))
                .unwrap();
            assert_eq!(av, 0, "{id} must start as legacy auto_vacuum=0");
        }

        let mut targets = DormantLogTargets::default();
        targets.active_agent_ids.insert("active-a2".into());
        let codecs = clarp_codec::standard_set("zstd").unwrap();

        let stats = compact_dormant_logs_with_limits(
            &agents_dir,
            &targets,
            &codecs,
            now,
            64 * 1024,
            10,
            Duration::from_secs(30),
        );
        assert_eq!(stats.compacted, 1, "only dormant-a1 should be compacted");
        assert_eq!(stats.migrated_auto_vacuum, 1);
        assert!(stats.superseded_removed > 400);
        assert!(stats.consolidated_removed > 215);
        assert!(stats.bytes_reclaimed > 0);

        // Verify dormant-a1 shrank dramatically, migrated auto_vacuum=2, kept user_version=2,
        // truncated WAL, and preserved MAX(seq) strictly.
        let dormant_dir = agents_dir.join("dormant-a1");
        let dormant_after = log_disk_bytes(&dormant_dir);
        assert!(
            dormant_after * 2 < dormant.bytes_before,
            "expected >50% disk shrink for dormant-a1: before={} after={dormant_after}",
            dormant.bytes_before
        );
        assert_eq!(
            fs::metadata(dormant_dir.join("log.db-wal")).map_or(0, |m| m.len()),
            0
        );
        {
            let conn = rusqlite::Connection::open(dormant_dir.join("log.db")).unwrap();
            let av: i64 = conn
                .query_row("PRAGMA auto_vacuum", [], |row| row.get(0))
                .unwrap();
            let uv: i64 = conn
                .query_row("PRAGMA user_version", [], |row| row.get(0))
                .unwrap();
            assert_eq!(av, 2);
            assert_eq!(uv, 2, "hygiene compaction must never bump user_version");
        }

        // Verify active-a2 and fresh-a3 were completely untouched.
        for (id, expected_bytes) in [
            ("active-a2", active.bytes_before),
            ("fresh-a3", fresh.bytes_before),
        ] {
            let agent_dir = agents_dir.join(id);
            let conn = rusqlite::Connection::open(agent_dir.join("log.db")).unwrap();
            let av: i64 = conn
                .query_row("PRAGMA auto_vacuum", [], |row| row.get(0))
                .unwrap();
            assert_eq!(av, 0, "{id} must remain untouched");
            assert_eq!(log_disk_bytes(&agent_dir), expected_bytes);
        }

        // Verify exact reverse (Actor::open) and forward (GoalBook/ArtifactBook) replay parity.
        let engine = clarp_store_sqlite::SqliteEngine::new();
        let log = engine.open(&dormant_dir, codecs.clone()).unwrap();
        assert_eq!(
            log.last_seq().unwrap(),
            dormant.last_seq,
            "MAX(seq) must remain identical after dormant compaction"
        );
        let profile = Profile {
            agent_id: "dormant-a1".into(),
            session: "sess-dormant-a1".into(),
            conversation_id: "conv-dormant-a1".into(),
            dir: dormant_dir.clone(),
            run_dir: root.join("run"),
            cwd: root.join("work"),
            model: None,
            effort: None,
            told: None,
            tool_env: vec![("CLARP_HOST_ADDR".into(), "127.0.0.1:1".into())],
            stop_grace_ms: 3_000,
            keep_spools: false,
            accounts: clarp_kernel::recovery::Accounts::None,
            epoch: "epoch-hygiene".into(),
            hides_coordination: true,
        };
        let (reopened, _) = Actor::open(profile, Arc::new(Scripted::echo()), log, 90_000).unwrap();
        assert_eq!(reopened.goals(), &dormant.goals);
        assert_eq!(reopened.artifacts(), &dormant.artifacts);
        assert_eq!(
            reopened
                .goals()
                .read(&dormant.plan1_id, "notes", Some(1))
                .unwrap(),
            dormant.doc_v1
        );
        assert_eq!(
            reopened
                .goals()
                .read(&dormant.plan1_id, "notes", None)
                .unwrap(),
            dormant.doc_latest
        );
        assert_eq!(
            reopened.goal_events(&dormant.plan1_id, 0, 500).unwrap(),
            dormant.ledger
        );
        assert_eq!(reopened.next_goal_event_id().unwrap(), dormant.next_event);
        drop(reopened);

        let disk = engine.open(&dormant_dir, codecs.clone()).unwrap();
        let mut forward_goals = GoalBook::new();
        for item in disk.read_after(0, Kinds::only(kind::GOAL), 1_000).unwrap() {
            let record: GoalRecord = serde_json::from_slice(&item.body).unwrap();
            forward_goals.apply(&record);
        }
        assert_eq!(forward_goals, dormant.goals);
        let mut forward_artifacts = ArtifactBook::new();
        for item in disk
            .read_after(0, Kinds::only(kind::ARTIFACT), 1_000)
            .unwrap()
        {
            let record: ArtifactRecord = serde_json::from_slice(&item.body).unwrap();
            forward_artifacts.apply(&record);
        }
        assert_eq!(forward_artifacts, dormant.artifacts);
        drop(disk);

        // Second hygiene pass is an immediate idempotent no-op.
        let second = compact_dormant_logs_with_limits(
            &agents_dir,
            &targets,
            &codecs,
            now,
            64 * 1024,
            10,
            Duration::from_secs(30),
        );
        assert_eq!(second.compacted, 0);
    }

    #[test]
    fn dormant_legacy_log_hygiene_prioritizes_largest_and_respects_sweep_cap() {
        let dir = TempDir::new("dormant-priority");
        let root = dir.path();
        let agents_dir = root.join("agents");
        let now = SystemTime::now();
        let old = now - Duration::from_secs(3_600);

        let small = seed_legacy_bloated_log(root, "small-a", 20, 20, old);
        let medium = seed_legacy_bloated_log(root, "medium-b", 40, 45, old);
        let large = seed_legacy_bloated_log(root, "large-c", 60, 80, old);
        assert!(large.bytes_before > medium.bytes_before);
        assert!(medium.bytes_before > small.bytes_before);

        let targets = DormantLogTargets::default();
        let codecs = clarp_codec::standard_set("zstd").unwrap();
        let auto_vacuum_of = |id: &str| -> i64 {
            let conn = rusqlite::Connection::open(agents_dir.join(id).join("log.db")).unwrap();
            conn.query_row("PRAGMA auto_vacuum", [], |row| row.get(0))
                .unwrap()
        };

        // Sweep 1 (cap = 1): compacts ONLY the largest DB (`large-c`).
        let first = compact_dormant_logs_with_limits(
            &agents_dir,
            &targets,
            &codecs,
            now,
            32 * 1024,
            1,
            Duration::from_secs(30),
        );
        assert_eq!(first.compacted, 1);
        assert_eq!(auto_vacuum_of("large-c"), 2);
        assert_eq!(auto_vacuum_of("medium-b"), 0);
        assert_eq!(auto_vacuum_of("small-a"), 0);

        // Sweep 2 (cap = 1): compacts ONLY the next largest DB (`medium-b`).
        let second = compact_dormant_logs_with_limits(
            &agents_dir,
            &targets,
            &codecs,
            now,
            32 * 1024,
            1,
            Duration::from_secs(30),
        );
        assert_eq!(second.compacted, 1);
        assert_eq!(auto_vacuum_of("medium-b"), 2);
        assert_eq!(auto_vacuum_of("small-a"), 0);

        // Sweep 3 (cap = 1): compacts the remaining DB (`small-a`).
        let third = compact_dormant_logs_with_limits(
            &agents_dir,
            &targets,
            &codecs,
            now,
            32 * 1024,
            1,
            Duration::from_secs(30),
        );
        assert_eq!(third.compacted, 1);
        assert_eq!(auto_vacuum_of("small-a"), 2);
    }
}
