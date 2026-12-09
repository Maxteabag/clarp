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

use std::collections::{HashMap, HashSet};
use std::path::Path;
use std::time::{Duration, SystemTime};

use crate::agent::AgentHandle;
use crate::edge::App;
use crate::fleet::Directory;


mod dormant_logs;
mod prune;
#[cfg(test)]
mod tests;

pub use dormant_logs::compact_dormant_logs;
pub use prune::{prune_heard, prune_sub_agents, prune_upload_staging};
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

