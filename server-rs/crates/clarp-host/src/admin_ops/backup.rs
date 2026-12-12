//! Consistent SQLite & companion file backup creation and verification.

use std::collections::HashSet;
use std::fs::OpenOptions;
use std::io::Read as _;
use std::path::{Component, Path, PathBuf};

use rusqlite::{Connection, OpenFlags};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use crate::VERSION;

pub(crate) const BACKUP_FORMAT: u32 = 2;
pub(crate) const MANIFEST_FILE: &str = "manifest.json";
pub(crate) const BACKUP_SUBDIRS: &[&str] = &["media", "uploads"];

#[derive(Debug, Serialize, Deserialize)]
pub(crate) struct BackupManifest {
    pub format: u32,
    pub created_at_ms: i64,
    pub server_id: String,
    pub host_version: String,
    pub databases: Vec<BackupDbEntry>,
    #[serde(default)]
    pub files: Vec<BackupFileEntry>,
    #[serde(default)]
    pub includes_files: bool,
}

#[derive(Debug, Serialize, Deserialize)]
pub(crate) struct BackupDbEntry {
    pub relpath: String,
    pub bytes: u64,
    pub sha256: String,
    pub integrity: String,
}

#[derive(Debug, Serialize, Deserialize)]
pub(crate) struct BackupFileEntry {
    pub relpath: String,
    pub bytes: u64,
    pub sha256: String,
}

pub(crate) fn set_private_dir_mode(path: &Path) -> Result<(), String> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o700))
            .map_err(|why| format!("cannot set 0700 permissions on {}: {why}", path.display()))?;
    }
    #[cfg(not(unix))]
    let _ = path;
    Ok(())
}

pub(crate) fn set_private_file_mode(path: &Path) -> Result<(), String> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))
            .map_err(|why| format!("cannot set 0600 permissions on {}: {why}", path.display()))?;
    }
    #[cfg(not(unix))]
    let _ = path;
    Ok(())
}

/// Ensures `rel_dir` exists beneath `base`, enforcing `0700` on every directory at or below `base`.
pub(crate) fn ensure_private_subdir(base: &Path, rel_dir: &Path) -> Result<(), String> {
    let mut current = base.to_path_buf();
    for comp in rel_dir.components() {
        if let Component::Normal(part) = comp {
            current.push(part);
            if !current.exists() {
                std::fs::create_dir(&current)
                    .map_err(|why| format!("cannot create {}: {why}", current.display()))?;
            }
            set_private_dir_mode(&current)?;
        }
    }
    Ok(())
}

/// Checks whether a path inside `data_dir` is a regular file (or symlink resolving inside
/// `canonical_data` to a regular file). Symlinks escaping `canonical_data` return `false`.
fn is_regular_file_within(canonical_data: &Path, path: &Path) -> bool {
    let Ok(meta) = std::fs::symlink_metadata(path) else {
        return false;
    };
    if meta.file_type().is_symlink() {
        std::fs::canonicalize(path)
            .ok()
            .is_some_and(|resolved| resolved.starts_with(canonical_data) && resolved.is_file())
    } else {
        meta.is_file()
    }
}

pub(crate) fn collect_databases(data_dir: &Path) -> Vec<PathBuf> {
    let canonical_data = std::fs::canonicalize(data_dir).unwrap_or_else(|_| data_dir.to_path_buf());
    let mut rels = Vec::new();
    for top in [
        "fleet.db",
        "gallery.db",
        "teams.db",
        "client-events.sqlite",
        // OAuth data and pending revocations are encrypted. The key
        // remains separate and is never part of a database export.
        "connectors.sqlite",
        "playback-receipts.sqlite",
        "accepted.db",
    ] {
        let candidate = data_dir.join(top);
        if is_regular_file_within(&canonical_data, &candidate) {
            rels.push(PathBuf::from(top));
        }
    }
    let agents_dir = data_dir.join("agents");
    if let Ok(entries) = std::fs::read_dir(&agents_dir) {
        let mut agent_dbs = Vec::new();
        for entry in entries.flatten() {
            let entry_path = entry.path();
            let Ok(meta) = std::fs::symlink_metadata(&entry_path) else {
                continue;
            };
            if meta.file_type().is_symlink() {
                continue;
            }
            let log_db = entry_path.join("log.db");
            if is_regular_file_within(&canonical_data, &log_db)
                && let Some(name) = entry.file_name().to_str()
            {
                agent_dbs.push(PathBuf::from("agents").join(name).join("log.db"));
            }
        }
        agent_dbs.sort();
        rels.extend(agent_dbs);
    }
    rels
}

pub(crate) fn is_sqlite_relpath(rel: &str) -> bool {
    let lower = rel.to_ascii_lowercase();
    lower.ends_with(".db") || lower.ends_with(".sqlite") || lower.ends_with(".sqlite3")
}

pub(crate) fn collect_subdir_files(data_dir: &Path) -> Result<Vec<PathBuf>, String> {
    let canonical_data = std::fs::canonicalize(data_dir)
        .map_err(|why| format!("cannot canonicalize {}: {why}", data_dir.display()))?;
    let mut rels = Vec::new();
    for sub in BACKUP_SUBDIRS {
        let sub_path = data_dir.join(sub);
        let meta = match std::fs::symlink_metadata(&sub_path) {
            Ok(meta) => meta,
            Err(why) if why.kind() == std::io::ErrorKind::NotFound => continue,
            Err(why) => {
                return Err(format!("cannot inspect {}: {why}", sub_path.display()));
            }
        };
        if meta.file_type().is_symlink() {
            let Ok(resolved) = std::fs::canonicalize(&sub_path) else {
                continue;
            };
            if !resolved.starts_with(&canonical_data) || !resolved.is_dir() {
                continue;
            }
        } else if !meta.is_dir() {
            continue;
        }
        walk_subdir(&canonical_data, &sub_path, Path::new(sub), &mut rels)?;
    }
    rels.sort();
    Ok(rels)
}

fn walk_subdir(
    canonical_data: &Path,
    dir: &Path,
    rel_prefix: &Path,
    out: &mut Vec<PathBuf>,
) -> Result<(), String> {
    let read_dir = std::fs::read_dir(dir)
        .map_err(|why| format!("cannot read directory {}: {why}", dir.display()))?;
    let mut entries: Vec<(std::ffi::OsString, PathBuf)> = read_dir
        .flatten()
        .map(|entry| (entry.file_name(), entry.path()))
        .collect();
    entries.sort_by(|a, b| a.0.cmp(&b.0));

    for (name, path) in entries {
        let Ok(meta) = std::fs::symlink_metadata(&path) else {
            continue;
        };
        let rel = rel_prefix.join(&name);
        if meta.file_type().is_symlink() {
            let Ok(resolved) = std::fs::canonicalize(&path) else {
                continue;
            };
            if !resolved.starts_with(canonical_data) {
                continue;
            }
            if resolved.is_file() {
                out.push(rel);
            }
        } else if meta.is_dir() {
            walk_subdir(canonical_data, &path, &rel, out)?;
        } else if meta.is_file() {
            out.push(rel);
        }
    }
    Ok(())
}

pub(crate) fn sha256_file(path: &Path) -> Result<(u64, String), String> {
    let mut file = std::fs::File::open(path)
        .map_err(|why| format!("cannot read {}: {why}", path.display()))?;
    let mut hasher = Sha256::new();
    let mut buf = [0u8; 64 * 1024];
    let mut total = 0u64;
    loop {
        let n = file
            .read(&mut buf)
            .map_err(|why| format!("cannot read {}: {why}", path.display()))?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
        total = total.saturating_add(n as u64);
    }
    let digest = hasher.finalize();
    let mut hex = String::with_capacity(digest.len() * 2);
    for byte in digest {
        use std::fmt::Write as _;
        let _ = write!(&mut hex, "{byte:02x}");
    }
    Ok((total, hex))
}

pub(crate) fn sqlite_integrity_check(path: &Path) -> Result<String, String> {
    let conn = Connection::open_with_flags(
        path,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )
    .map_err(|why| format!("cannot open {} for integrity check: {why}", path.display()))?;
    let result: String = conn
        .query_row("PRAGMA integrity_check", [], |row| row.get(0))
        .map_err(|why| format!("integrity_check failed on {}: {why}", path.display()))?;
    Ok(result)
}

fn vacuum_into(src: &Path, dst: &Path) -> Result<(), String> {
    let conn = Connection::open_with_flags(
        src,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )
    .map_err(|why| format!("cannot open {}: {why}", src.display()))?;
    let _ = conn.busy_timeout(std::time::Duration::from_secs(5));
    let dst_str = dst
        .to_str()
        .ok_or_else(|| format!("non-UTF-8 backup destination path: {}", dst.display()))?;
    conn.execute("VACUUM INTO ?1", rusqlite::params![dst_str])
        .map_err(|why| format!("VACUUM INTO {} failed: {why}", dst.display()))?;
    set_private_file_mode(dst)?;
    Ok(())
}

pub(crate) fn copy_file_private(src: &Path, dst: &Path) -> Result<(), String> {
    let mut reader = std::fs::File::open(src)
        .map_err(|why| format!("cannot open {}: {why}", src.display()))?;
    let mut opts = OpenOptions::new();
    opts.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        opts.mode(0o600);
    }
    let mut writer = opts
        .open(dst)
        .map_err(|why| format!("cannot create {}: {why}", dst.display()))?;
    std::io::copy(&mut reader, &mut writer)
        .map_err(|why| format!("cannot copy {} to {}: {why}", src.display(), dst.display()))?;
    set_private_file_mode(dst)?;
    Ok(())
}

fn write_private_bytes(path: &Path, bytes: &[u8]) -> Result<(), String> {
    use std::io::Write as _;
    let mut opts = OpenOptions::new();
    opts.write(true).create(true).truncate(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        opts.mode(0o600);
    }
    let mut file = opts
        .open(path)
        .map_err(|why| format!("cannot write {}: {why}", path.display()))?;
    file.write_all(bytes)
        .map_err(|why| format!("cannot write {}: {why}", path.display()))?;
    set_private_file_mode(path)?;
    Ok(())
}

#[cfg(test)]
pub(crate) fn create_backup(
    data_dir: &Path,
    dest: &Path,
    server_id: &str,
    now_ms: i64,
) -> Result<Value, String> {
    create_backup_with_options(data_dir, dest, server_id, now_ms, true)
}

pub(crate) fn create_backup_with_options(
    data_dir: &Path,
    dest: &Path,
    server_id: &str,
    now_ms: i64,
    include_files: bool,
) -> Result<Value, String> {
    if dest.exists() {
        let non_empty = std::fs::read_dir(dest)
            .map(|mut it| it.next().is_some())
            .unwrap_or(true);
        if non_empty {
            return Err(format!(
                "destination {} already exists and is not empty",
                dest.display()
            ));
        }
    }
    std::fs::create_dir_all(dest)
        .map_err(|why| format!("cannot create {}: {why}", dest.display()))?;
    set_private_dir_mode(dest)?;

    let dbs = collect_databases(data_dir);
    let mut db_entries = Vec::with_capacity(dbs.len());
    for rel in dbs {
        let rel_str = rel.to_string_lossy().into_owned();
        if !is_safe_relpath(&rel_str) {
            return Err(format!("refusing unsafe backup database path: {rel_str}"));
        }
        if let Some(parent) = rel.parent() {
            ensure_private_subdir(dest, parent)?;
        }
        let src = data_dir.join(&rel);
        let dst = dest.join(&rel);
        vacuum_into(&src, &dst)?;
        let integrity = sqlite_integrity_check(&dst)?;
        if integrity != "ok" {
            return Err(format!(
                "backed-up database {} failed integrity_check: {integrity}",
                rel.display()
            ));
        }
        let (bytes, sha256) = sha256_file(&dst)?;
        db_entries.push(BackupDbEntry {
            relpath: rel_str,
            bytes,
            sha256,
            integrity,
        });
    }

    let mut file_entries = Vec::new();
    if include_files {
        let files = collect_subdir_files(data_dir)?;
        file_entries.reserve(files.len());
        for rel in files {
            let rel_str = rel.to_string_lossy().into_owned();
            if !is_safe_relpath(&rel_str) {
                return Err(format!("refusing unsafe backup file path: {rel_str}"));
            }
            if let Some(parent) = rel.parent() {
                ensure_private_subdir(dest, parent)?;
            }
            let src = data_dir.join(&rel);
            let dst = dest.join(&rel);
            copy_file_private(&src, &dst)?;
            let (bytes, sha256) = sha256_file(&dst)?;
            file_entries.push(BackupFileEntry {
                relpath: rel_str,
                bytes,
                sha256,
            });
        }
    }

    let manifest = BackupManifest {
        format: BACKUP_FORMAT,
        created_at_ms: now_ms,
        server_id: server_id.to_string(),
        host_version: VERSION.to_string(),
        databases: db_entries,
        files: file_entries,
        includes_files: include_files,
    };
    let manifest_bytes = serde_json::to_vec_pretty(&manifest)
        .map_err(|why| format!("cannot serialize manifest: {why}"))?;
    write_private_bytes(&dest.join(MANIFEST_FILE), &manifest_bytes)?;

    let total_bytes: u64 = manifest.databases.iter().map(|d| d.bytes).sum::<u64>()
        + manifest.files.iter().map(|f| f.bytes).sum::<u64>();
    Ok(json!({
        "ok": true,
        "path": dest.display().to_string(),
        "format": manifest.format,
        "databases": manifest.databases.len(),
        "files": manifest.files.len(),
        "bytes": total_bytes,
    }))
}

pub(crate) fn is_safe_relpath(rel: &str) -> bool {
    if rel.is_empty()
        || rel.contains('\0')
        || rel.contains('\\')
        || rel.starts_with('/')
        || rel == super::restore::HOST_LOCK_FILE
    {
        return false;
    }
    let path = Path::new(rel);
    !path.is_absolute()
        && path
            .components()
            .all(|comp| matches!(comp, Component::Normal(_)))
}

pub(crate) fn load_manifest(src: &Path) -> Result<BackupManifest, String> {
    let manifest_path = src.join(MANIFEST_FILE);
    let raw = std::fs::read(&manifest_path)
        .map_err(|why| format!("cannot read {}: {why}", manifest_path.display()))?;
    let manifest: BackupManifest = serde_json::from_slice(&raw)
        .map_err(|why| format!("invalid {}: {why}", manifest_path.display()))?;
    if !matches!(manifest.format, 1 | BACKUP_FORMAT) {
        return Err(format!(
            "unsupported backup manifest format {}",
            manifest.format
        ));
    }
    Ok(manifest)
}

pub(crate) fn verify_manifest_entries(
    src: &Path,
    manifest: &BackupManifest,
) -> (usize, usize, Vec<String>) {
    let canonical_src = std::fs::canonicalize(src).ok();
    let mut errors = Vec::new();
    let mut seen = HashSet::new();
    let mut verified_dbs = 0usize;
    let mut verified_files = 0usize;

    let check_entry = |relpath: &str,
                       expected_bytes: u64,
                       expected_sha: &str,
                       require_sqlite: bool,
                       seen: &mut HashSet<String>,
                       errors: &mut Vec<String>|
     -> bool {
        if !is_safe_relpath(relpath) {
            errors.push(format!("unsafe path in manifest: {relpath}"));
            return false;
        }
        if !seen.insert(relpath.to_string()) {
            errors.push(format!("duplicate path in manifest: {relpath}"));
            return false;
        }
        let path = src.join(relpath);
        let Ok(meta) = std::fs::symlink_metadata(&path) else {
            errors.push(format!("missing file: {relpath}"));
            return false;
        };
        if meta.file_type().is_symlink() || !meta.is_file() {
            errors.push(format!("not a regular file: {relpath}"));
            return false;
        }
        if let Some(root) = &canonical_src {
            match std::fs::canonicalize(&path) {
                Ok(resolved) if resolved.starts_with(root) => {}
                _ => {
                    errors.push(format!("path escapes backup directory: {relpath}"));
                    return false;
                }
            }
        }
        match sha256_file(&path) {
            Ok((bytes, sha256)) => {
                if bytes != expected_bytes {
                    errors.push(format!(
                        "{relpath}: size mismatch (expected {expected_bytes}, got {bytes})"
                    ));
                    return false;
                }
                if sha256 != expected_sha {
                    errors.push(format!(
                        "{relpath}: sha256 mismatch (expected {expected_sha}, got {sha256})"
                    ));
                    return false;
                }
            }
            Err(why) => {
                errors.push(why);
                return false;
            }
        }
        if require_sqlite || is_sqlite_relpath(relpath) {
            match sqlite_integrity_check(&path) {
                Ok(status) if status == "ok" => {}
                Ok(status) => {
                    errors.push(format!("{relpath}: integrity_check={status}"));
                    return false;
                }
                Err(why) => {
                    errors.push(why);
                    return false;
                }
            }
        }
        true
    };

    for entry in &manifest.databases {
        if check_entry(
            &entry.relpath,
            entry.bytes,
            &entry.sha256,
            true,
            &mut seen,
            &mut errors,
        ) {
            verified_dbs += 1;
        }
    }
    for entry in &manifest.files {
        if check_entry(
            &entry.relpath,
            entry.bytes,
            &entry.sha256,
            false,
            &mut seen,
            &mut errors,
        ) {
            verified_files += 1;
        }
    }
    (verified_dbs, verified_files, errors)
}

pub(crate) fn verify_backup(src: &Path) -> Result<Value, String> {
    let manifest = load_manifest(src)?;
    let (verified_dbs, verified_files, errors) = verify_manifest_entries(src, &manifest);
    let total = manifest.databases.len() + manifest.files.len();
    Ok(json!({
        "ok": errors.is_empty(),
        "path": src.display().to_string(),
        "format": manifest.format,
        "verified": verified_dbs + verified_files,
        "total": total,
        "databases_verified": verified_dbs,
        "databases_total": manifest.databases.len(),
        "files_verified": verified_files,
        "files_total": manifest.files.len(),
        "errors": errors,
    }))
}
