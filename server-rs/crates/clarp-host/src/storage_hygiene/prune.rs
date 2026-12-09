use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use super::{
    ACTIVE_GRACE, ActiveSubAgents, HEARD_MAX_AGE, HEARD_MAX_BYTES, PruneStats,
    SUB_AGENT_NO_EXIT_SESSION_GRACE, SUB_AGENT_RAW_WORKER_GRACE, SUB_AGENT_SUFFIXES,
    SUB_AGENTS_MAX_AGE, SUB_AGENTS_MAX_GROUPS, TEMP_STALE_AGE,
};

/// Prunes completed `.clip` files under `dir` (`data/heard/`) exceeding [`HEARD_MAX_AGE`] or
/// [`HEARD_MAX_BYTES`] (strictly oldest-first), plus stale abandoned `.*.tmp` files older than
/// [`TEMP_STALE_AGE`]. Never deletes symlinks, unrelated files, or files modified within
/// [`ACTIVE_GRACE`].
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

