//! Retention rules, filename classifiers, deterministic prune planners, and dormant-log
//! prioritization policies.

use std::collections::HashSet;
use std::time::{Duration, SystemTime};

use serde::{Deserialize, Serialize};

/// Delay after Host startup before the first hygiene sweep so boot I/O is never contended.
pub const INITIAL_DELAY: Duration = Duration::from_secs(60);
/// Interval between steady-state hygiene sweeps (24 hours).
pub const SWEEP_EVERY: Duration = Duration::from_secs(24 * 60 * 60);
/// Safety grace window: files modified more recently than this are never pruned.
pub const ACTIVE_GRACE: Duration = Duration::from_secs(5 * 60);
/// Minimum age before an abandoned temporary staging file may be pruned.
pub const TEMP_STALE_AGE: Duration = Duration::from_secs(60 * 60);

/// Maximum retention age for completed `.clip` files under `data/heard/`.
pub const HEARD_MAX_AGE: Duration = Duration::from_secs(30 * 24 * 60 * 60);
/// Maximum total bytes kept for completed `.clip` files under `data/heard/` (128 MiB).
pub const HEARD_MAX_BYTES: u64 = 128 * 1024 * 1024;

/// Maximum retention age for finished/stale sub-agent groups under `data/sub-agents/`.
pub const SUB_AGENTS_MAX_AGE: Duration = Duration::from_secs(14 * 24 * 60 * 60);
/// Maximum number of finished/stale sub-agent groups retained under `data/sub-agents/`.
pub const SUB_AGENTS_MAX_GROUPS: usize = 200;
/// Grace window for a sub-agent group that has `.session` (not active) and no `.exit` file.
pub const SUB_AGENT_NO_EXIT_SESSION_GRACE: Duration = Duration::from_secs(60 * 60);
/// Grace window for a raw worker group (no `.exit` and no `.session` file).
pub const SUB_AGENT_RAW_WORKER_GRACE: Duration = Duration::from_secs(24 * 60 * 60);

/// Recognized file suffixes belonging to a single sub-agent log/metadata group.
pub const SUB_AGENT_SUFFIXES: [&str; 5] = [".prompt.md", ".session", ".title", ".log", ".exit"];

/// Minimum combined on-disk size (`log.db` + `log.db-wal`) before a dormant legacy agent log is
/// prioritized for background compaction (4 MiB).
pub const DORMANT_LOG_MIN_BYTES: u64 = 4 * 1024 * 1024;
/// Maximum number of dormant `log.db` files compacted in one off-boot or daily hygiene pass.
pub const DORMANT_LOG_MAX_PER_SWEEP: usize = 25;
/// Soft wall-clock budget per hygiene pass for dormant `log.db` compaction.
pub const DORMANT_LOG_TIME_BUDGET: Duration = Duration::from_secs(30);
/// Leftover `-wal` threshold on a dormant `log.db` that triggers truncation even below 4 MiB.
pub const DORMANT_LOG_BLOATED_WAL_BYTES: u64 = 256 * 1024;

/// Deterministic dry-run plan of items selected for removal.
#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PrunePlan {
    pub remove_ids: Vec<String>,
    pub planned_files: usize,
    pub planned_bytes: u64,
}

impl PrunePlan {
    pub fn record(&mut self, id: String, size: u64) {
        self.remove_ids.push(id);
        self.planned_files += 1;
        self.planned_bytes = self.planned_bytes.saturating_add(size);
    }

    pub fn is_empty(&self) -> bool {
        self.remove_ids.is_empty()
    }
}

/// Returns `true` for abandoned hidden temp files (`.*.tmp`) under `data/heard/`.
pub fn is_heard_temp(name: &str) -> bool {
    name.starts_with('.') && name.ends_with(".tmp")
}

/// Returns `true` for completed diagnostic audio clip files (`*.clip`) under `data/heard/`.
pub fn is_heard_clip(name: &str) -> bool {
    name.rsplit_once('.').is_some_and(|(_, ext)| ext == "clip")
}

/// Splits a recognized sub-agent artifact file name into `(group_base, suffix)`.
pub fn split_sub_agent_file(name: &str) -> Option<(&str, &'static str)> {
    for suffix in SUB_AGENT_SUFFIXES {
        if let Some(base) = name.strip_suffix(suffix)
            && !base.is_empty()
        {
            return Some((base, suffix));
        }
    }
    None
}

/// Returns `true` only for hidden crash-leftover staging temp files: `.<name>.<12 lowercase hex>`.
/// Never matches normal user attachments or `.upload-records/*.json`.
pub fn is_upload_staging_temp(name: &str) -> bool {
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

/// Metadata for a temporary file under `data/heard/`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HeardTempItem {
    pub id: String,
    pub modified: SystemTime,
    pub size: u64,
}

/// Metadata for a completed `.clip` file under `data/heard/`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HeardClipItem {
    pub id: String,
    pub modified: SystemTime,
    pub size: u64,
}

/// Computes which `data/heard/` temporary and `.clip` items should be pruned under `max_age`
/// and `max_bytes` (strictly oldest-first, sparing [`ACTIVE_GRACE`]).
pub fn plan_heard_prune(
    temps: &[HeardTempItem],
    clips: &[HeardClipItem],
    now: SystemTime,
    max_age: Duration,
    max_bytes: u64,
) -> PrunePlan {
    let mut plan = PrunePlan::default();

    for temp in temps {
        let age = now.duration_since(temp.modified).unwrap_or_default();
        if age > TEMP_STALE_AGE {
            plan.record(temp.id.clone(), temp.size);
        }
    }

    // Pass 1: prune expired clips older than max_age (always sparing ACTIVE_GRACE).
    let mut kept = Vec::with_capacity(clips.len());
    let mut total_bytes: u64 = 0;
    for clip in clips {
        let age = now.duration_since(clip.modified).unwrap_or_default();
        if age >= ACTIVE_GRACE && age > max_age {
            plan.record(clip.id.clone(), clip.size);
        } else {
            total_bytes = total_bytes.saturating_add(clip.size);
            kept.push(clip);
        }
    }

    // Pass 2: enforce total byte cap strictly oldest-first.
    if total_bytes > max_bytes {
        kept.sort_unstable_by(|a, b| a.modified.cmp(&b.modified).then_with(|| a.id.cmp(&b.id)));
        for clip in kept {
            if total_bytes <= max_bytes {
                break;
            }
            let age = now.duration_since(clip.modified).unwrap_or_default();
            if age < ACTIVE_GRACE {
                continue;
            }
            total_bytes = total_bytes.saturating_sub(clip.size);
            plan.record(clip.id.clone(), clip.size);
        }
    }

    plan
}

/// Snapshot of active helper sessions and running background sub-agent/worker names.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct ActiveSubAgentsSnapshot {
    pub active_sessions: HashSet<String>,
    pub active_names: HashSet<String>,
}

/// Aggregated metadata for one sub-agent group under `data/sub-agents/`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SubAgentGroupInput {
    pub name: String,
    pub session: Option<String>,
    pub newest_mtime: SystemTime,
    pub has_exit: bool,
    pub has_session_file: bool,
    pub files: Vec<(String, u64)>,
}

/// Computes which finished/stale sub-agent groups exceed `max_age` or `max_groups`, while
/// sparing active helpers, running jobs, recently touched groups, and in-progress grace windows.
pub fn plan_sub_agent_prune(
    groups: Vec<SubAgentGroupInput>,
    active: &ActiveSubAgentsSnapshot,
    now: SystemTime,
    max_age: Duration,
    max_groups: usize,
) -> PrunePlan {
    let mut plan = PrunePlan::default();
    let mut eligible: Vec<SubAgentGroupInput> = Vec::new();

    for group in groups {
        let age = now.duration_since(group.newest_mtime).unwrap_or_default();
        if age < ACTIVE_GRACE
            || active.active_names.contains(&group.name)
            || active.active_sessions.contains(&group.name)
        {
            continue;
        }
        let session_active = group.session.as_deref().is_some_and(|raw| {
            let session = raw.trim();
            !session.is_empty()
                && (active.active_sessions.contains(session)
                    || active.active_names.contains(session))
        });
        if session_active {
            continue;
        }
        if !group.has_exit {
            let grace = if group.has_session_file {
                SUB_AGENT_NO_EXIT_SESSION_GRACE
            } else {
                SUB_AGENT_RAW_WORKER_GRACE
            };
            if age < grace {
                continue;
            }
        }
        eligible.push(group);
    }

    // Keep the newest `max_groups` finished/stale groups that are also within `max_age`.
    eligible.sort_unstable_by(|a, b| {
        b.newest_mtime
            .cmp(&a.newest_mtime)
            .then_with(|| a.name.cmp(&b.name))
    });
    for (rank, group) in eligible.into_iter().enumerate() {
        let age = now.duration_since(group.newest_mtime).unwrap_or_default();
        if rank >= max_groups || age > max_age {
            for (file_id, size) in group.files {
                plan.record(file_id, size);
            }
        }
    }

    plan
}

/// Metadata for a candidate file under `data/uploads/*/`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UploadStagingItem {
    pub id: String,
    pub name: String,
    pub modified: SystemTime,
    pub size: u64,
}

/// Computes which hidden upload staging temp files are stale beyond [`TEMP_STALE_AGE`].
pub fn plan_upload_staging_prune(items: &[UploadStagingItem], now: SystemTime) -> PrunePlan {
    let mut plan = PrunePlan::default();
    for item in items {
        if !is_upload_staging_temp(&item.name) {
            continue;
        }
        let age = now.duration_since(item.modified).unwrap_or_default();
        if age > TEMP_STALE_AGE {
            plan.record(item.id.clone(), item.size);
        }
    }
    plan
}

/// Metadata describing a candidate agent `log.db` directory for dormant log compaction.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DormantLogCandidate {
    pub agent_id: String,
    pub db_bytes: u64,
    pub wal_bytes: u64,
    pub is_active: bool,
    pub has_handle: bool,
    pub newest_mtime: Option<SystemTime>,
}

/// Outcome of classifying a single dormant `log.db` candidate against safety and size policies.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DormantClassification {
    SkipActive,
    SkipBelowThreshold,
    SkipActiveGrace,
    Eligible { total_bytes: u64 },
}

/// Classifies one agent directory for dormant log compaction.
pub fn classify_dormant_log(
    candidate: &DormantLogCandidate,
    now: SystemTime,
    min_bytes: u64,
) -> DormantClassification {
    if candidate.is_active {
        return DormantClassification::SkipActive;
    }
    let total_bytes = candidate.db_bytes.saturating_add(candidate.wal_bytes);
    if total_bytes < min_bytes && candidate.wal_bytes <= DORMANT_LOG_BLOATED_WAL_BYTES {
        return DormantClassification::SkipBelowThreshold;
    }
    if !candidate.has_handle
        && candidate.newest_mtime.is_none_or(|modified| {
            now.duration_since(modified).unwrap_or_default() < ACTIVE_GRACE
        })
    {
        return DormantClassification::SkipActiveGrace;
    }
    DormantClassification::Eligible { total_bytes }
}

/// Filters and prioritizes eligible dormant agent logs strictly largest-first (tie-breaking by
/// `agent_id` ascending).
pub fn plan_dormant_logs(
    candidates: &[DormantLogCandidate],
    now: SystemTime,
    min_bytes: u64,
) -> Vec<(u64, String)> {
    let mut eligible = Vec::new();
    for candidate in candidates {
        if let DormantClassification::Eligible { total_bytes } =
            classify_dormant_log(candidate, now, min_bytes)
        {
            eligible.push((total_bytes, candidate.agent_id.clone()));
        }
    }
    eligible.sort_unstable_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.cmp(&b.1)));
    eligible
}

/// Returns `true` when a dormant log compaction actually reclaimed space or migrated schema state.
pub fn should_record_compaction(
    superseded_removed: usize,
    consolidated_removed: usize,
    migrated_auto_vacuum: bool,
    reclaimed_pages: u32,
    bytes_reclaimed: u64,
) -> bool {
    superseded_removed > 0
        || consolidated_removed > 0
        || migrated_auto_vacuum
        || reclaimed_pages > 0
        || bytes_reclaimed > 0
}
