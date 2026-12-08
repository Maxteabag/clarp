//! Operational `clarp-admin` verbs on the Rust Host (issue 911):
//! `doctor`, `backup create|verify|restore`, `skills repair-links`, `update`, and `rollback`.

use std::io::Read as _;
use std::path::{Component, Path, PathBuf};

use rusqlite::{Connection, OpenFlags};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use crate::VERSION;
use crate::artifact_tool::parse;
use crate::direct::Direct;
use crate::edge::{App, HOST_CONTRACT};
use crate::owner::OwnerFile;
use crate::tools::ToolAnswer;

const BACKUP_FORMAT: u32 = 1;
const MANIFEST_FILE: &str = "manifest.json";

/// `clarp-admin doctor [--json]`: health read covering version, data folder and free disk,
/// open file descriptors, push configuration, connection relays, live lanes, and broken agents.
pub(crate) async fn doctor(app: &App, args: &[String]) -> ToolAnswer {
    let parsed = match parse(args, &[], &["--json"], &[]) {
        Ok(parsed) => parsed,
        Err(why) => {
            return ToolAnswer::said(
                2,
                format!(
                    "usage: clarp-admin doctor [-h] [--json]\nclarp-admin doctor: error: {why}"
                ),
            );
        }
    };
    let as_json = parsed.flags.contains("--json");
    let data_dir = app.config.data_dir.clone();
    let disk = disk_status(&data_dir);
    let open_fds = crate::process::open_fd_count();
    let soft_nofile = crate::process::nofile_soft_limit();
    let fd_high = match (open_fds, soft_nofile) {
        (Some(open), Some(limit)) if limit > 0 => {
            open.saturating_mul(100) >= limit.saturating_mul(80)
        }
        _ => false,
    };

    let push = apns_doctor(app);
    let android_push = app.android.doctor_status();
    let relay = app.connector.status();

    let run_dir = app.config.run_dir.clone();
    let deadline = tokio::time::Instant::now() + crate::lane::HELD_LOOK;
    let lanes = tokio::task::spawn_blocking(move || crate::lane::lanes_in(&run_dir))
        .await
        .unwrap_or_default();
    let holding = crate::lane::held(lanes, deadline).await;
    let live_lanes: usize = holding.tools.iter().map(|tool| tool.lanes).sum();
    let busy_lanes: usize = holding.tools.iter().map(|tool| tool.busy).sum();
    let lane_bytes: u64 = holding.tools.iter().map(|tool| tool.bytes).sum();

    let directory = app.fleet.directory();
    let mut total_agents = 0usize;
    let mut active_agents = 0usize;
    let mut archived_agents = 0usize;
    let mut opening_agents = 0usize;
    let mut broken_agents = Vec::new();
    for member in directory.members.iter().chain(directory.janitors.iter()) {
        total_agents += 1;
        if member.record.archived_at_ms.is_some() {
            archived_agents += 1;
        } else {
            active_agents += 1;
        }
        let view = member.agent.view();
        if let Some(error) = view.broken.as_deref() {
            if error == crate::agent::OPENING {
                opening_agents += 1;
            } else {
                broken_agents.push(json!({
                    "session": member.record.session,
                    "agent_id": member.record.agent_id,
                    "error": error,
                }));
            }
        }
    }

    let push_ok = push["ok"].as_bool().unwrap_or(true);
    let android_ok = android_push["ok"].as_bool().unwrap_or(true);
    let relay_state = relay["state"].as_str().unwrap_or("disabled");
    let relay_ok = relay_state != "invalid";
    let ok = push_ok && android_ok && relay_ok && broken_agents.is_empty();

    let report = json!({
        "ok": ok,
        "version": VERSION,
        "deployed_version": app.config.deployed_version,
        "contract": HOST_CONTRACT,
        "server_id": app.server_id,
        "data_dir": data_dir.display().to_string(),
        "disk": disk,
        "open_files": {
            "open": open_fds,
            "soft_limit": soft_nofile,
            "pressure_80pct": fd_high,
        },
        "push": push,
        "android_push": android_push,
        "relay": relay,
        "lanes": {
            "live": live_lanes,
            "busy": busy_lanes,
            "idle": live_lanes.saturating_sub(busy_lanes),
            "memory_mb": lane_bytes / (1024 * 1024),
            "unanswered": holding.unanswered,
        },
        "agents": {
            "total": total_agents,
            "active": active_agents,
            "archived": archived_agents,
            "opening": opening_agents,
            "broken": broken_agents,
        },
    });

    if as_json {
        let pretty = serde_json::to_string_pretty(&report).unwrap_or_else(|_| report.to_string());
        return ToolAnswer::printed(if ok { 0 } else { 1 }, pretty);
    }

    let mut lines = Vec::new();
    let deployed = if app.config.deployed_version.is_empty() {
        String::new()
    } else {
        format!(" ({})", app.config.deployed_version)
    };
    lines.push(format!(
        "OK    Host: clarp-host {VERSION}{deployed}, contract {HOST_CONTRACT}, server {}",
        app.server_id
    ));
    if let (Some(avail), Some(total)) = (
        report["disk"]["available_bytes"].as_u64(),
        report["disk"]["total_bytes"].as_u64(),
    ) {
        let avail_gb = avail as f64 / (1024.0 * 1024.0 * 1024.0);
        let total_gb = total as f64 / (1024.0 * 1024.0 * 1024.0);
        lines.push(format!(
            "OK    Data: {} ({avail_gb:.1} GiB free of {total_gb:.1} GiB)",
            data_dir.display()
        ));
    } else {
        lines.push(format!("OK    Data: {}", data_dir.display()));
    }
    match (open_fds, soft_nofile) {
        (Some(open), Some(limit)) => {
            let level = if fd_high { "WARN " } else { "OK   " };
            lines.push(format!(
                "{level} Open files: {open}/{limit} (RLIMIT_NOFILE soft limit)"
            ));
        }
        (Some(open), None) => {
            lines.push(format!("OK    Open files: {open} (soft limit unlimited)"));
        }
        _ => {}
    }
    if let Some(line) = report["push"]["line"].as_str() {
        lines.push(line.to_string());
    }
    if let Some(line) = report["android_push"]["line"].as_str() {
        lines.push(line.to_string());
    }
    let relay_level = if relay_ok { "OK   " } else { "FAIL " };
    lines.push(format!("{relay_level} Relay: {relay_state}"));
    lines.push(format!(
        "OK    Lanes: {live_lanes} live ({busy_lanes} busy, {} idle, {} MiB, {} unanswered)",
        live_lanes.saturating_sub(busy_lanes),
        lane_bytes / (1024 * 1024),
        holding.unanswered
    ));
    if let Some(broken) = report["agents"]["broken"].as_array() {
        if broken.is_empty() {
            lines.push(format!(
                "OK    Agents: {total_agents} total ({active_agents} active, {archived_agents} archived, 0 broken)"
            ));
        } else {
            lines.push(format!(
                "FAIL  Agents: {} broken of {total_agents} total ({active_agents} active, {archived_agents} archived)",
                broken.len()
            ));
            for entry in broken {
                let session = entry["session"].as_str().unwrap_or("?");
                let error = entry["error"].as_str().unwrap_or("unopened");
                lines.push(format!("      - {session}: {error}"));
            }
        }
    }
    ToolAnswer::printed(if ok { 0 } else { 1 }, lines.join("\n"))
}

fn disk_status(path: &Path) -> Value {
    let mut value = json!({});
    if let Ok(stat) = nix::sys::statvfs::statvfs(path) {
        #[allow(clippy::useless_conversion)]
        let size = u64::from(stat.fragment_size());
        #[allow(clippy::useless_conversion)]
        if let (Some(available), Some(total)) = (
            u64::from(stat.blocks_available()).checked_mul(size),
            u64::from(stat.blocks()).checked_mul(size),
        ) {
            value["available_bytes"] = json!(available);
            value["total_bytes"] = json!(total);
        }
    }
    value
}

fn apns_doctor(app: &App) -> Value {
    let direct = Direct::new(
        OwnerFile::new(app.config.push_keys.clone()),
        &app.config.apns_endpoint,
        app.clock.clone(),
    );
    let (mode, key) = direct.alert_settings();
    let has_key = key.is_some();
    let relay_url = app.config.push_relay.trim();
    let relay_https = relay_url.starts_with("https://");
    let has_cred = !app.config.push_credential.trim().is_empty();
    apns_doctor_summary(&mode, has_key, relay_url, relay_https, has_cred)
}

fn apns_doctor_summary(
    mode: &str,
    has_key: bool,
    relay_url: &str,
    relay_https: bool,
    has_cred: bool,
) -> Value {
    match mode {
        "off" => json!({
            "ok": true,
            "mode": "off",
            "line": "OK    push: off",
        }),
        "direct" => {
            if has_key {
                json!({
                    "ok": true,
                    "mode": "direct",
                    "line": "OK    push: direct (local APNs key)",
                })
            } else {
                json!({
                    "ok": false,
                    "mode": "direct",
                    "line": "FAIL  push: direct mode selected but no local APNs key is configured",
                })
            }
        }
        "relay" => {
            if !relay_https {
                json!({
                    "ok": false,
                    "mode": "relay",
                    "line": format!("FAIL  push: relay mode requires an https push relay URL (got {relay_url:?})"),
                })
            } else if has_cred {
                json!({
                    "ok": true,
                    "mode": "relay",
                    "line": format!("OK    push: relay via Audio Central ({relay_url})"),
                })
            } else {
                json!({
                    "ok": true,
                    "mode": "relay",
                    "line": format!("OK    push: phone grants via Audio Central ({relay_url})"),
                })
            }
        }
        _ => {
            if !relay_url.is_empty() && has_cred {
                let fallback = if has_key {
                    " (local APNs key kept as fallback)"
                } else {
                    ""
                };
                json!({
                    "ok": true,
                    "mode": mode,
                    "line": format!("OK    push: relay via Audio Central ({relay_url}){fallback}"),
                })
            } else if has_key {
                json!({
                    "ok": true,
                    "mode": mode,
                    "line": "OK    push: direct (local APNs key)",
                })
            } else if !relay_url.is_empty() {
                json!({
                    "ok": true,
                    "mode": mode,
                    "line": format!("OK    push: phone grants via Audio Central ({relay_url})"),
                })
            } else {
                json!({
                    "ok": true,
                    "mode": mode,
                    "line": "OK    push: unconfigured (no push relay or local APNs key)",
                })
            }
        }
    }
}

/// `clarp-admin backup create|verify|restore`: consistent online SQLite backups and verification.
pub(crate) async fn backup(app: &App, args: &[String], owner_token: bool) -> ToolAnswer {
    let Some((action, rest)) = args.split_first() else {
        return ToolAnswer::said(
            2,
            "usage: clarp-admin backup [-h] {create,verify,restore} ...",
        );
    };
    match action.as_str() {
        "create" => {
            if !owner_token {
                return ToolAnswer::said(
                    1,
                    "clarp-admin backup create: requires the Host's administrator token",
                );
            }
            let parsed = match parse(rest, &["--out"], &[], &["[path]"]) {
                Ok(parsed) => parsed,
                Err(why) => {
                    return ToolAnswer::said(
                        2,
                        format!(
                            "usage: clarp-admin backup create [-h] [path]\n\
                             clarp-admin backup create: error: {why}"
                        ),
                    );
                }
            };
            let dest = parsed
                .option("--out")
                .or_else(|| parsed.positional.first().map(String::as_str))
                .map(PathBuf::from)
                .unwrap_or_else(|| {
                    app.config
                        .data_dir
                        .join("backups")
                        .join(format!("backup-{}", app.clock.now_ms()))
                });
            let data_dir = app.config.data_dir.clone();
            let server_id = app.server_id.clone();
            let now_ms = app.clock.now_ms();
            let created = tokio::task::spawn_blocking(move || {
                create_backup(&data_dir, &dest, &server_id, now_ms)
            })
            .await;
            match created {
                Ok(Ok(summary)) => ToolAnswer::printed(
                    0,
                    serde_json::to_string_pretty(&summary).unwrap_or_else(|_| summary.to_string()),
                ),
                Ok(Err(why)) => ToolAnswer::said(1, format!("clarp-admin backup create: {why}")),
                Err(why) => ToolAnswer::said(1, format!("clarp-admin backup create: {why}")),
            }
        }
        "verify" => {
            if !owner_token {
                return ToolAnswer::said(
                    1,
                    "clarp-admin backup verify: requires the Host's administrator token",
                );
            }
            let parsed = match parse(rest, &[], &[], &["path"]) {
                Ok(parsed) => parsed,
                Err(why) => {
                    return ToolAnswer::said(
                        2,
                        format!(
                            "usage: clarp-admin backup verify [-h] path\n\
                             clarp-admin backup verify: error: {why}"
                        ),
                    );
                }
            };
            let Some(src) = parsed.positional.first().map(PathBuf::from) else {
                return ToolAnswer::said(
                    2,
                    "usage: clarp-admin backup verify [-h] path\n\
                     clarp-admin backup verify: error: the following arguments are required: path",
                );
            };
            let verified = tokio::task::spawn_blocking(move || verify_backup(&src)).await;
            match verified {
                Ok(Ok(summary)) => {
                    let ok = summary["ok"].as_bool().unwrap_or(false);
                    ToolAnswer::printed(
                        if ok { 0 } else { 1 },
                        serde_json::to_string_pretty(&summary)
                            .unwrap_or_else(|_| summary.to_string()),
                    )
                }
                Ok(Err(why)) => ToolAnswer::said(1, format!("clarp-admin backup verify: {why}")),
                Err(why) => ToolAnswer::said(1, format!("clarp-admin backup verify: {why}")),
            }
        }
        "restore" => ToolAnswer::said(
            2,
            format!(
                "clarp-admin backup restore: restoring live SQLite stores requires exclusive \
                 offline access. Stop clarp-host.service, verify the backup with \
                 `clarp-admin backup verify <dir>`, replace the stores under {}, and start \
                 clarp-host.service again.",
                app.config.data_dir.display()
            ),
        ),
        other => ToolAnswer::said(
            2,
            format!(
                "usage: clarp-admin backup [-h] {{create,verify,restore}} ...\n\
                 clarp-admin backup: error: invalid choice: '{other}'"
            ),
        ),
    }
}

/// `clarp-admin skills repair-links`: reconciles managed skill symlinks on this Host.
pub(crate) async fn skills(app: &App, args: &[String], owner_token: bool) -> ToolAnswer {
    match args.split_first() {
        Some((action, rest)) if action == "repair-links" => {
            if !owner_token {
                return ToolAnswer::said(
                    1,
                    "clarp-admin skills repair-links: requires the Host's administrator token",
                );
            }
            if let Err(why) = parse(rest, &[], &[], &[]) {
                return ToolAnswer::said(
                    2,
                    format!(
                        "usage: clarp-admin skills repair-links [-h]\n\
                         clarp-admin skills repair-links: error: {why}"
                    ),
                );
            }
            match crate::managed_skills::repair_links(app).await {
                Ok(summary) if !summary.managed => ToolAnswer::printed(
                    0,
                    json!({
                        "ok": true,
                        "managed": false,
                        "message": "this Host was started without --skills; no tool skill links are managed here",
                    })
                    .to_string(),
                ),
                Ok(summary) => {
                    let ok = summary.failed.is_empty();
                    let out = json!({
                        "ok": ok,
                        "managed": true,
                        "linked": summary.linked,
                        "unlinked": summary.unlinked,
                        "releases": summary.releases,
                        "failed": summary.failed,
                    });
                    ToolAnswer::printed(
                        if ok { 0 } else { 1 },
                        serde_json::to_string_pretty(&out).unwrap_or_else(|_| out.to_string()),
                    )
                }
                Err(why) => ToolAnswer::said(1, format!("clarp-admin skills repair-links: {why}")),
            }
        }
        Some((action, _)) => ToolAnswer::said(
            2,
            format!(
                "clarp-admin skills {action}: only `clarp-admin skills repair-links` is supported \
                 on the Rust Host (release skills are managed automatically from the installed release)."
            ),
        ),
        None => ToolAnswer::said(2, "usage: clarp-admin skills [-h] repair-links"),
    }
}

/// `clarp-admin update`: points callers at the Rust Host release installer.
pub(crate) fn update() -> ToolAnswer {
    ToolAnswer::said(
        crate::tools::NOT_HERE,
        "clarp-admin update: the Rust Host does not self-update from inside the running process. \
         Install a new release with `server-rs/tools/install-from-release` or `server-rs/tools/install-host`.",
    )
}

/// `clarp-admin rollback`: points callers at `install-host --rollback`.
pub(crate) fn rollback() -> ToolAnswer {
    ToolAnswer::said(
        crate::tools::NOT_HERE,
        "clarp-admin rollback: roll back the Rust Host with `server-rs/tools/install-host --rollback`.",
    )
}

#[derive(Debug, Serialize, Deserialize)]
struct BackupManifest {
    format: u32,
    created_at_ms: i64,
    server_id: String,
    host_version: String,
    databases: Vec<BackupDbEntry>,
}

#[derive(Debug, Serialize, Deserialize)]
struct BackupDbEntry {
    relpath: String,
    bytes: u64,
    sha256: String,
    integrity: String,
}

fn collect_databases(data_dir: &Path) -> Vec<PathBuf> {
    let mut rels = Vec::new();
    for top in ["fleet.db", "gallery.db", "teams.db", "client-events.sqlite"] {
        if data_dir.join(top).is_file() {
            rels.push(PathBuf::from(top));
        }
    }
    let agents_dir = data_dir.join("agents");
    if let Ok(entries) = std::fs::read_dir(&agents_dir) {
        let mut agent_dbs = Vec::new();
        for entry in entries.flatten() {
            let log_db = entry.path().join("log.db");
            if log_db.is_file()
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

fn sha256_file(path: &Path) -> Result<(u64, String), String> {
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

fn sqlite_integrity_check(path: &Path) -> Result<String, String> {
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
    if let Some(parent) = dst.parent() {
        std::fs::create_dir_all(parent)
            .map_err(|why| format!("cannot create {}: {why}", parent.display()))?;
    }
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
    Ok(())
}

fn create_backup(
    data_dir: &Path,
    dest: &Path,
    server_id: &str,
    now_ms: i64,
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

    let dbs = collect_databases(data_dir);
    let mut entries = Vec::with_capacity(dbs.len());
    for rel in dbs {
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
        entries.push(BackupDbEntry {
            relpath: rel.to_string_lossy().into_owned(),
            bytes,
            sha256,
            integrity,
        });
    }

    let manifest = BackupManifest {
        format: BACKUP_FORMAT,
        created_at_ms: now_ms,
        server_id: server_id.to_string(),
        host_version: VERSION.to_string(),
        databases: entries,
    };
    let manifest_bytes = serde_json::to_vec_pretty(&manifest)
        .map_err(|why| format!("cannot serialize manifest: {why}"))?;
    std::fs::write(dest.join(MANIFEST_FILE), manifest_bytes)
        .map_err(|why| format!("cannot write {MANIFEST_FILE}: {why}"))?;

    let total_bytes: u64 = manifest.databases.iter().map(|d| d.bytes).sum();
    Ok(json!({
        "ok": true,
        "path": dest.display().to_string(),
        "databases": manifest.databases.len(),
        "bytes": total_bytes,
    }))
}

fn is_safe_relpath(rel: &str) -> bool {
    let path = Path::new(rel);
    !rel.is_empty()
        && !path.is_absolute()
        && path
            .components()
            .all(|comp| matches!(comp, Component::Normal(_)))
}

fn verify_backup(src: &Path) -> Result<Value, String> {
    let manifest_path = src.join(MANIFEST_FILE);
    let raw = std::fs::read(&manifest_path)
        .map_err(|why| format!("cannot read {}: {why}", manifest_path.display()))?;
    let manifest: BackupManifest = serde_json::from_slice(&raw)
        .map_err(|why| format!("invalid {}: {why}", manifest_path.display()))?;
    if manifest.format != BACKUP_FORMAT {
        return Err(format!(
            "unsupported backup manifest format {}",
            manifest.format
        ));
    }
    let mut errors = Vec::new();
    let mut verified = 0usize;
    for entry in &manifest.databases {
        if !is_safe_relpath(&entry.relpath) {
            errors.push(format!("unsafe path in manifest: {}", entry.relpath));
            continue;
        }
        let path = src.join(&entry.relpath);
        if !path.is_file() {
            errors.push(format!("missing file: {}", entry.relpath));
            continue;
        }
        match sha256_file(&path) {
            Ok((bytes, sha256)) => {
                if bytes != entry.bytes {
                    errors.push(format!(
                        "{}: size mismatch (expected {}, got {bytes})",
                        entry.relpath, entry.bytes
                    ));
                    continue;
                }
                if sha256 != entry.sha256 {
                    errors.push(format!(
                        "{}: sha256 mismatch (expected {}, got {sha256})",
                        entry.relpath, entry.sha256
                    ));
                    continue;
                }
            }
            Err(why) => {
                errors.push(why);
                continue;
            }
        }
        match sqlite_integrity_check(&path) {
            Ok(status) if status == "ok" => verified += 1,
            Ok(status) => errors.push(format!("{}: integrity_check={status}", entry.relpath)),
            Err(why) => errors.push(why),
        }
    }
    Ok(json!({
        "ok": errors.is_empty(),
        "path": src.display().to_string(),
        "verified": verified,
        "total": manifest.databases.len(),
        "errors": errors,
    }))
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;

    fn temp_dir(label: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "clarp-admin-ops-{label}-{}-{}",
            std::process::id(),
            crate::ids::hex(6)
        ));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn backup_create_and_verify_detects_corruption_and_validates_sqlite() {
        let root = temp_dir("backup");
        let data = root.join("data");
        std::fs::create_dir_all(data.join("agents/a1")).unwrap();

        for rel in ["fleet.db", "agents/a1/log.db"] {
            let conn = Connection::open(data.join(rel)).unwrap();
            conn.execute_batch(
                "PRAGMA journal_mode=WAL; CREATE TABLE t (k TEXT PRIMARY KEY, v TEXT); \
                 INSERT INTO t VALUES ('hello', 'world');",
            )
            .unwrap();
        }

        let dest = root.join("snap");
        let created = create_backup(&data, &dest, "srv-1", 1_700_000_000_000).unwrap();
        assert_eq!(created["ok"], true);
        assert_eq!(created["databases"], 2);

        let verified = verify_backup(&dest).unwrap();
        assert_eq!(verified["ok"], true, "{verified}");
        assert_eq!(verified["verified"], 2);

        // Refuses overwriting non-empty destination.
        let again = create_backup(&data, &dest, "srv-1", 1_700_000_000_001);
        assert!(again.is_err());

        // Corrupting a backed-up database fails verification.
        let mut bytes = std::fs::read(dest.join("fleet.db")).unwrap();
        bytes[0] ^= 0xff;
        std::fs::write(dest.join("fleet.db"), bytes).unwrap();
        let bad = verify_backup(&dest).unwrap();
        assert_eq!(bad["ok"], false, "{bad}");
        assert!(
            bad["errors"]
                .as_array()
                .unwrap()
                .iter()
                .any(|e| e.as_str().unwrap_or("").contains("sha256 mismatch")),
            "{bad}"
        );

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn apns_doctor_summary_matches_documented_modes() {
        let off = apns_doctor_summary("off", false, "", false, false);
        assert_eq!(off["ok"], true);
        assert!(off["line"].as_str().unwrap().contains("push: off"));

        let direct_missing = apns_doctor_summary("direct", false, "", false, false);
        assert_eq!(direct_missing["ok"], false);

        let relay_bad = apns_doctor_summary("relay", false, "http://plain", false, false);
        assert_eq!(relay_bad["ok"], false);

        let relay_ok = apns_doctor_summary("auto", true, "https://push.example.com", true, true);
        assert_eq!(relay_ok["ok"], true);
        assert!(
            relay_ok["line"]
                .as_str()
                .unwrap()
                .contains("relay via Audio Central")
        );
        assert!(relay_ok["line"].as_str().unwrap().contains("fallback"));
    }
}
