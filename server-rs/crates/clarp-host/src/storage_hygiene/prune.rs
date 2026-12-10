use std::collections::{BTreeMap, HashMap};
use std::fs;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use clarp_hygiene::{
    HeardClipItem, HeardTempItem, SubAgentGroupInput, UploadStagingItem, is_heard_clip,
    is_heard_temp, plan_heard_prune, plan_sub_agent_prune, plan_upload_staging_prune,
    split_sub_agent_file,
};

use super::{
    ActiveSubAgents, HEARD_MAX_AGE, HEARD_MAX_BYTES, PruneStats, SUB_AGENTS_MAX_AGE,
    SUB_AGENTS_MAX_GROUPS,
};

/// Prunes completed `.clip` files under `dir` (`data/heard/`) exceeding [`HEARD_MAX_AGE`] or
/// [`HEARD_MAX_BYTES`] (strictly oldest-first), plus stale abandoned `.*.tmp` files older than
/// `TEMP_STALE_AGE`. Never deletes symlinks, unrelated files, or files modified within
/// `ACTIVE_GRACE`.
pub fn prune_heard(dir: &Path, now: SystemTime) -> PruneStats {
    prune_heard_with_limits(dir, now, HEARD_MAX_AGE, HEARD_MAX_BYTES)
}

pub(super) fn prune_heard_with_limits(
    dir: &Path,
    now: SystemTime,
    max_age: Duration,
    max_bytes: u64,
) -> PruneStats {
    let mut stats = PruneStats::default();
    let Ok(entries) = fs::read_dir(dir) else {
        return stats;
    };
    let mut temps = Vec::new();
    let mut clips = Vec::new();
    let mut paths: HashMap<String, (PathBuf, u64)> = HashMap::new();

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
        let id = path.to_string_lossy().into_owned();
        if is_heard_temp(name) {
            paths.insert(id.clone(), (path, size));
            temps.push(HeardTempItem { id, modified, size });
        } else if is_heard_clip(name) {
            paths.insert(id.clone(), (path, size));
            clips.push(HeardClipItem { id, modified, size });
        }
    }

    let plan = plan_heard_prune(&temps, &clips, now, max_age, max_bytes);
    for id in plan.remove_ids {
        if let Some((path, size)) = paths.get(&id)
            && fs::remove_file(path).is_ok()
        {
            stats.record_removed(*size);
        }
    }
    stats
}

/// Prunes finished/stale sub-agent groups under `dir` (`data/sub-agents/`) that are older than
/// [`SUB_AGENTS_MAX_AGE`] or beyond the newest [`SUB_AGENTS_MAX_GROUPS`], while never deleting
/// active helpers, running jobs, or recently touched groups.
pub fn prune_sub_agents(dir: &Path, active: &ActiveSubAgents, now: SystemTime) -> PruneStats {
    prune_sub_agents_with_limits(dir, active, now, SUB_AGENTS_MAX_AGE, SUB_AGENTS_MAX_GROUPS)
}

pub(super) fn prune_sub_agents_with_limits(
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
    struct RawGroup {
        files: Vec<(String, u64)>,
        newest_mtime: SystemTime,
        has_exit: bool,
        session_path: Option<PathBuf>,
    }
    let mut groups: BTreeMap<String, RawGroup> = BTreeMap::new();
    let mut paths: HashMap<String, (PathBuf, u64)> = HashMap::new();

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
        let id = path.to_string_lossy().into_owned();
        let group = groups.entry(base.to_owned()).or_insert_with(|| RawGroup {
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
        paths.insert(id.clone(), (path, size));
        group.files.push((id, size));
    }

    let inputs: Vec<SubAgentGroupInput> = groups
        .into_iter()
        .map(|(name, group)| {
            let has_session_file = group.session_path.is_some();
            let session = group
                .session_path
                .as_deref()
                .and_then(|p| fs::read_to_string(p).ok());
            SubAgentGroupInput {
                name,
                session,
                newest_mtime: group.newest_mtime,
                has_exit: group.has_exit,
                has_session_file,
                files: group.files,
            }
        })
        .collect();

    let snapshot = active.to_snapshot();
    let plan = plan_sub_agent_prune(inputs, &snapshot, now, max_age, max_groups);
    for id in plan.remove_ids {
        if let Some((path, size)) = paths.get(&id)
            && fs::remove_file(path).is_ok()
        {
            stats.record_removed(*size);
        }
    }
    stats
}

/// Prunes only provably orphaned hidden upload staging temp files (`apps::written_whole`
/// `.<name>.<12hex>`) older than `TEMP_STALE_AGE` under `data/uploads/*/`. Never deletes user
/// chat attachments or `.upload-records/*.json`.
pub fn prune_upload_staging(root: &Path, now: SystemTime) -> PruneStats {
    let mut stats = PruneStats::default();
    let Ok(subdirs) = fs::read_dir(root) else {
        return stats;
    };
    let mut items = Vec::new();
    let mut paths: HashMap<String, (PathBuf, u64)> = HashMap::new();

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
            let Ok(modified) = meta.modified() else {
                continue;
            };
            let name = name.to_owned();
            let size = meta.len();
            let id = path.to_string_lossy().into_owned();
            paths.insert(id.clone(), (path, size));
            items.push(UploadStagingItem {
                id,
                name,
                modified,
                size,
            });
        }
    }

    let plan = plan_upload_staging_prune(&items, now);
    for id in plan.remove_ids {
        if let Some((path, size)) = paths.get(&id)
            && fs::remove_file(path).is_ok()
        {
            stats.record_removed(*size);
        }
    }
    stats
}
