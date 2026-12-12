//! Safe offline backup restore and live Host data-directory lock.

use std::collections::HashSet;
use std::fs::{File, OpenOptions};
use std::io::{Read as _, Seek as _, SeekFrom, Write as _};
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use serde_json::{Value, json};

use crate::admin::ToolOutcome;
use crate::artifact_tool::parse;

use super::backup::{
    BACKUP_SUBDIRS, BackupManifest, collect_databases, ensure_private_subdir, is_sqlite_relpath,
    load_manifest, set_private_dir_mode, set_private_file_mode, verify_manifest_entries,
};

/// Exclusive advisory lock file held inside `data_dir` while `clarp-host` is running.
pub const HOST_LOCK_FILE: &str = "host.lock";

/// Guard holding the exclusive data-directory lock for a live Host or offline restore.
pub struct HostDataLock {
    #[cfg(unix)]
    _guard: nix::fcntl::Flock<File>,
    #[cfg(not(unix))]
    _guard: File,
}

/// Acquires an exclusive non-blocking lock on `data_dir/host.lock` and records the current PID.
/// Fails with a clear operator error when a live Host already holds the data directory.
pub fn acquire_host_lock(data_dir: &Path) -> Result<HostDataLock, String> {
    crate::crash_hook::ensure_private_dir(data_dir)
        .map_err(|why| format!("cannot prepare data directory {}: {why}", data_dir.display()))?;
    let lock_path = data_dir.join(HOST_LOCK_FILE);
    let mut opts = OpenOptions::new();
    opts.read(true).write(true).create(true).truncate(false);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        opts.mode(0o600);
    }
    let file = opts
        .open(&lock_path)
        .map_err(|why| format!("cannot open data-dir lock {}: {why}", lock_path.display()))?;
    set_private_file_mode(&lock_path)?;

    #[cfg(unix)]
    {
        use nix::fcntl::{Flock, FlockArg};
        match Flock::lock(file, FlockArg::LockExclusiveNonblock) {
            Ok(mut guard) => {
                let _ = guard.set_len(0);
                let _ = guard.seek(SeekFrom::Start(0));
                let _ = writeln!(&mut *guard, "{}", std::process::id());
                let _ = guard.flush();
                Ok(HostDataLock { _guard: guard })
            }
            Err((mut file, errno)) => {
                let mut pid_text = String::new();
                let _ = file.seek(SeekFrom::Start(0));
                let _ = file.take(32).read_to_string(&mut pid_text);
                let pid = pid_text.trim();
                let holder = if !pid.is_empty() && pid.bytes().all(|b| b.is_ascii_digit()) {
                    format!(" (held by PID {pid})")
                } else {
                    String::new()
                };
                Err(format!(
                    "data directory {} is locked by a running Host{holder} ({errno}). \
                     Stop clarp-host.service first (e.g. `systemctl --user stop clarp-host.service`), \
                     then re-run `pod-admin backup restore <dir>`.",
                    data_dir.display()
                ))
            }
        }
    }
    #[cfg(not(unix))]
    {
        Ok(HostDataLock { _guard: file })
    }
}

fn sqlite_sidecar_paths(base: &Path) -> [PathBuf; 3] {
    let mut wal = base.as_os_str().to_os_string();
    wal.push("-wal");
    let mut shm = base.as_os_str().to_os_string();
    shm.push("-shm");
    let mut journal = base.as_os_str().to_os_string();
    journal.push("-journal");
    [PathBuf::from(wal), PathBuf::from(shm), PathBuf::from(journal)]
}

fn remove_sqlite_sidecars(base: &Path) -> Result<(), String> {
    for sidecar in sqlite_sidecar_paths(base) {
        match std::fs::remove_file(&sidecar) {
            Ok(()) => {}
            Err(why) if why.kind() == std::io::ErrorKind::NotFound => {}
            Err(why) => {
                return Err(format!(
                    "cannot remove stale sidecar {}: {why}",
                    sidecar.display()
                ));
            }
        }
    }
    Ok(())
}

fn move_sqlite_sidecars(src_base: &Path, dst_base: &Path) -> Result<(), String> {
    let srcs = sqlite_sidecar_paths(src_base);
    let dsts = sqlite_sidecar_paths(dst_base);
    for (src, dst) in srcs.into_iter().zip(dsts) {
        if std::fs::symlink_metadata(&src).is_ok() {
            std::fs::rename(&src, &dst).map_err(|why| {
                format!(
                    "cannot move {} to {}: {why}",
                    src.display(),
                    dst.display()
                )
            })?;
        }
    }
    Ok(())
}

fn copy_file_atomic_private(src: &Path, dst: &Path) -> Result<(), String> {
    let parent = dst.parent().ok_or_else(|| {
        format!("destination path {} has no parent directory", dst.display())
    })?;
    let temp = parent.join(format!(
        ".restore-{}-{}.tmp",
        std::process::id(),
        crate::ids::hex(8)
    ));
    let mut reader =
        File::open(src).map_err(|why| format!("cannot open {}: {why}", src.display()))?;
    let mut opts = OpenOptions::new();
    opts.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        opts.mode(0o600);
    }
    let copied = (|| -> Result<(), String> {
        let mut writer = opts
            .open(&temp)
            .map_err(|why| format!("cannot create staging file {}: {why}", temp.display()))?;
        std::io::copy(&mut reader, &mut writer).map_err(|why| {
            format!("cannot copy {} to {}: {why}", src.display(), temp.display())
        })?;
        writer
            .sync_all()
            .map_err(|why| format!("cannot sync {}: {why}", temp.display()))?;
        drop(writer);
        set_private_file_mode(&temp)?;
        std::fs::rename(&temp, dst).map_err(|why| {
            format!("cannot place restored file {}: {why}", dst.display())
        })?;
        set_private_file_mode(dst)?;
        Ok(())
    })();
    if copied.is_err() {
        let _ = std::fs::remove_file(&temp);
    }
    copied
}

fn unique_pre_restore_dir(parent: &Path, now_ms: i64) -> PathBuf {
    let base = parent.join(format!("pre-restore-{now_ms}"));
    if !base.exists() {
        return base;
    }
    for n in 1u32..10_000 {
        let candidate = parent.join(format!("pre-restore-{now_ms}-{n}"));
        if !candidate.exists() {
            return candidate;
        }
    }
    parent.join(format!("pre-restore-{now_ms}-{}", crate::ids::hex(6)))
}

fn move_existing_file(
    data_dir: &Path,
    pre_restore: &Path,
    rel: &Path,
    with_sidecars: bool,
) -> Result<(), String> {
    let src = data_dir.join(rel);
    if std::fs::symlink_metadata(&src).is_ok() {
        if let Some(parent) = rel.parent() {
            ensure_private_subdir(pre_restore, parent)?;
        }
        let dst = pre_restore.join(rel);
        std::fs::rename(&src, &dst).map_err(|why| {
            format!("cannot move {} to {}: {why}", src.display(), dst.display())
        })?;
    }
    if with_sidecars {
        if let Some(parent) = rel.parent() {
            let has_sidecar = sqlite_sidecar_paths(&src)
                .iter()
                .any(|p| std::fs::symlink_metadata(p).is_ok());
            if has_sidecar {
                ensure_private_subdir(pre_restore, parent)?;
            }
        }
        move_sqlite_sidecars(&src, &pre_restore.join(rel))?;
    }
    Ok(())
}

fn validate_backup_for_restore(backup_dir: &Path) -> Result<BackupManifest, String> {
    if !backup_dir.is_dir() {
        return Err(format!(
            "backup directory {} does not exist or is not a directory",
            backup_dir.display()
        ));
    }
    let manifest = load_manifest(backup_dir)?;
    if manifest.databases.is_empty() && manifest.files.is_empty() {
        return Err(format!(
            "backup manifest in {} lists no databases or files to restore",
            backup_dir.display()
        ));
    }
    let (_dbs, _files, errors) = verify_manifest_entries(backup_dir, &manifest);
    if !errors.is_empty() {
        return Err(format!(
            "backup verification failed (live data was not modified): {}",
            errors.join("; ")
        ));
    }
    Ok(manifest)
}

/// Performs a verified offline restore of `backup_dir` into `data_dir`.
///
/// 1. Refuses if a live Host holds `data_dir/host.lock`.
/// 2. Verifies `manifest.json`, every SHA-256 checksum, path safety, and SQLite
///    `PRAGMA integrity_check` before modifying any live file.
/// 3. Moves existing live stores into a sibling `pre-restore-<ts>` directory.
/// 4. Copies verified backup files into place with `0600` permissions and removes stale
///    `-wal`/`-shm`/`-journal` sidecars.
pub(crate) fn restore_backup(
    backup_dir: &Path,
    data_dir: &Path,
    now_ms: i64,
) -> Result<Value, String> {
    // If data_dir already exists, fail fast when a live Host holds the data-dir lock.
    let existing_data = data_dir.exists();
    let _lock = if existing_data {
        Some(acquire_host_lock(data_dir)?)
    } else {
        None
    };

    let manifest = validate_backup_for_restore(backup_dir)?;
    if manifest.files.iter().any(|entry| entry.relpath == "connector.key" || entry.relpath == "connectors.sqlite") {
        return Err("connector keys are restored separately from database exports".into());
    }
    if manifest.databases.iter().any(|entry| entry.relpath == "connectors.sqlite") {
        pod_oauth::Broker::verify_restore(data_dir, &backup_dir.join("connectors.sqlite"))
            .map_err(|_| "connector backup requires its matching private connector.key".to_string())?;
    }

    let _lock = match _lock {
        Some(lock) => lock,
        None => acquire_host_lock(data_dir)?,
    };

    let canonical_backup = std::fs::canonicalize(backup_dir)
        .map_err(|why| format!("cannot resolve backup directory {}: {why}", backup_dir.display()))?;
    let canonical_data = std::fs::canonicalize(data_dir)
        .map_err(|why| format!("cannot resolve data directory {}: {why}", data_dir.display()))?;
    if canonical_backup == canonical_data {
        return Err("backup directory and target data directory must be different paths".into());
    }

    let replace_subdirs = manifest.includes_files || !manifest.files.is_empty();
    if replace_subdirs {
        for sub in BACKUP_SUBDIRS {
            let sub_path = canonical_data.join(sub);
            if canonical_backup.starts_with(&sub_path) {
                return Err(format!(
                    "backup directory {} cannot reside inside live {sub}/ directory",
                    backup_dir.display()
                ));
            }
        }
    }

    let parent = canonical_data.parent().ok_or_else(|| {
        format!(
            "data directory {} has no parent directory for pre-restore rollback snapshot",
            canonical_data.display()
        )
    })?;
    let pre_restore = unique_pre_restore_dir(parent, now_ms);
    std::fs::create_dir(&pre_restore).map_err(|why| {
        format!(
            "cannot create pre-restore rollback directory {}: {why}",
            pre_restore.display()
        )
    })?;
    set_private_dir_mode(&pre_restore)?;

    // Move existing live SQLite databases (and their WAL/SHM/journal sidecars) aside.
    let mut moved: HashSet<PathBuf> = HashSet::new();
    for rel in collect_databases(&canonical_data) {
        move_existing_file(&canonical_data, &pre_restore, &rel, true)?;
        moved.insert(rel);
    }

    // Move existing media/ and uploads/ directories aside when restoring a backup that owns them.
    if replace_subdirs {
        for sub in BACKUP_SUBDIRS {
            let src = canonical_data.join(sub);
            if let Ok(meta) = std::fs::symlink_metadata(&src) {
                let dst = pre_restore.join(sub);
                if meta.file_type().is_dir() || meta.file_type().is_file() || meta.file_type().is_symlink() {
                    std::fs::rename(&src, &dst).map_err(|why| {
                        format!(
                            "cannot move live {sub}/ to {}: {why}",
                            dst.display()
                        )
                    })?;
                }
            }
        }
    }

    // Move any remaining existing live targets named in the manifest.
    for entry in &manifest.databases {
        let rel = PathBuf::from(&entry.relpath);
        if moved.insert(rel.clone()) {
            move_existing_file(&canonical_data, &pre_restore, &rel, true)?;
        }
    }
    for entry in &manifest.files {
        let rel = PathBuf::from(&entry.relpath);
        if moved.insert(rel.clone()) {
            let sqlite = is_sqlite_relpath(&entry.relpath);
            move_existing_file(&canonical_data, &pre_restore, &rel, sqlite)?;
        }
    }

    // Copy verified databases into place, removing any stale WAL/SHM/journal sidecars.
    for entry in &manifest.databases {
        let rel = Path::new(&entry.relpath);
        if let Some(rel_parent) = rel.parent() {
            ensure_private_subdir(&canonical_data, rel_parent)?;
        }
        let dst = canonical_data.join(rel);
        remove_sqlite_sidecars(&dst)?;
        copy_file_atomic_private(&canonical_backup.join(rel), &dst)?;
    }

    // Copy verified companion files into place with 0600 permissions.
    for entry in &manifest.files {
        let rel = Path::new(&entry.relpath);
        if let Some(rel_parent) = rel.parent() {
            ensure_private_subdir(&canonical_data, rel_parent)?;
        }
        let dst = canonical_data.join(rel);
        if is_sqlite_relpath(&entry.relpath) {
            remove_sqlite_sidecars(&dst)?;
        }
        copy_file_atomic_private(&canonical_backup.join(rel), &dst)?;
    }

    let restored_dbs = manifest.databases.len();
    let restored_files = manifest.files.len();
    let total = restored_dbs + restored_files;
    Ok(json!({
        "ok": true,
        "backup": canonical_backup.display().to_string(),
        "data_dir": canonical_data.display().to_string(),
        "rollback_path": pre_restore.display().to_string(),
        "restored_databases": restored_dbs,
        "restored_files": restored_files,
        "restored_total": total,
    }))
}

pub(crate) fn format_restore_summary(summary: &Value) -> String {
    let total = summary["restored_total"].as_u64().unwrap_or(0);
    let dbs = summary["restored_databases"].as_u64().unwrap_or(0);
    let files = summary["restored_files"].as_u64().unwrap_or(0);
    let data_dir = summary["data_dir"].as_str().unwrap_or("");
    let rollback = summary["rollback_path"].as_str().unwrap_or("");
    format!(
        "Restored {total} files ({dbs} databases, {files} companion files) into {data_dir}\n\
         Rollback snapshot of previous live data: {rollback}"
    )
}

fn default_data_dir() -> PathBuf {
    let env_path = |name: &str| {
        std::env::var_os(name)
            .filter(|v| !v.is_empty())
            .map(PathBuf::from)
    };
    if let Some(dir) = env_path("CLARP_DATA_DIR") {
        return dir;
    }
    if let Some(share) = env_path("CLARP_SHARE_DIR") {
        return share.join("data");
    }
    let xdg_data = env_path("XDG_DATA_HOME")
        .unwrap_or_else(|| crate::config::home().join(".local/share"));
    xdg_data.join("clarp-host").join("data")
}

fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .ok()
        .and_then(|d| i64::try_from(d.as_millis()).ok())
        .unwrap_or(0)
}

/// Offline CLI entrypoint for `pod-admin backup restore [--data DIR] [--json] <dir>`.
/// Runs directly in the invoking `clarp-host tool` process without requiring a running Host.
pub fn offline_restore_cli(args: &[String]) -> ToolOutcome {
    if args.iter().any(|arg| matches!(arg.as_str(), "-h" | "--help")) {
        return ToolOutcome {
            exit: 0,
            stdout: "usage: pod-admin backup restore [-h] [--data DIR] [--json] path\n".into(),
            stderr: String::new(),
        };
    }
    let parsed = match parse(args, &["--data"], &["--json"], &["path"]) {
        Ok(parsed) => parsed,
        Err(why) => {
            return ToolOutcome {
                exit: 2,
                stdout: String::new(),
                stderr: format!(
                    "usage: pod-admin backup restore [-h] [--data DIR] [--json] path\n\
                     pod-admin backup restore: error: {why}\n"
                ),
            };
        }
    };
    let Some(src) = parsed.positional.first().map(PathBuf::from) else {
        return ToolOutcome {
            exit: 2,
            stdout: String::new(),
            stderr: "usage: pod-admin backup restore [-h] [--data DIR] [--json] path\n\
                     pod-admin backup restore: error: the following arguments are required: path\n"
                .into(),
        };
    };
    let data_dir = parsed
        .option("--data")
        .map(PathBuf::from)
        .unwrap_or_else(default_data_dir);
    let as_json = parsed.flags.contains("--json");

    match restore_backup(&src, &data_dir, now_ms()) {
        Ok(summary) => {
            let body = if as_json {
                serde_json::to_string_pretty(&summary).unwrap_or_else(|_| summary.to_string())
            } else {
                format_restore_summary(&summary)
            };
            ToolOutcome {
                exit: 0,
                stdout: format!("{body}\n"),
                stderr: String::new(),
            }
        }
        Err(why) => ToolOutcome {
            exit: 1,
            stdout: String::new(),
            stderr: format!("pod-admin backup restore: {why}\n"),
        },
    }
}
