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

use std::collections::{BTreeMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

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
            let active = ActiveSubAgents::from_directory(&app.fleet.directory());
            let swept = tokio::task::spawn_blocking(move || {
                let now = SystemTime::now();
                let heard = prune_heard(&data_dir.join("heard"), now);
                let sub_agents = prune_sub_agents(&data_dir.join("sub-agents"), &active, now);
                let uploads = prune_upload_staging(&data_dir.join("uploads"), now);
                ears.forget_old();
                (heard, sub_agents, uploads)
            })
            .await;
            let _db_report = maintain_shared_databases(&app).await;
            if let Ok((heard, sub_agents, uploads)) = swept
                && (!heard.is_empty() || !sub_agents.is_empty() || !uploads.is_empty())
            {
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
}
