use std::fs;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant, SystemTime};

use super::{
    ACTIVE_GRACE, DORMANT_LOG_BLOATED_WAL_BYTES, DORMANT_LOG_MAX_PER_SWEEP, DORMANT_LOG_MIN_BYTES,
    DORMANT_LOG_TIME_BUDGET, DormantLogSweepStats, DormantLogTargets,
};

pub(super) fn log_disk_bytes(agent_dir: &Path) -> u64 {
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

pub(super) fn compact_dormant_logs_with_limits(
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

