//! Operational `clarp-admin` verbs on the Rust Host (issue 911):
//! `doctor`, `backup create|verify|restore`, `skills repair-links`, `update`, and `rollback`.

mod backup;
mod restore;

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests;

use std::path::{Path, PathBuf};

use serde_json::{Value, json};

use crate::VERSION;
use crate::artifact_tool::parse;
use crate::direct::Direct;
use crate::edge::{App, HOST_CONTRACT};
use crate::owner::OwnerFile;
use crate::tools::ToolAnswer;

pub use restore::{HOST_LOCK_FILE, HostDataLock, acquire_host_lock, offline_restore_cli};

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

fn same_directory(a: &Path, b: &Path) -> bool {
    if a == b {
        return true;
    }
    match (std::fs::canonicalize(a), std::fs::canonicalize(b)) {
        (Ok(ca), Ok(cb)) => ca == cb,
        _ => false,
    }
}

/// `clarp-admin backup create|verify|restore`: consistent backups, verification, and offline restore.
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
            let parsed = match parse(rest, &["--out"], &["--db-only"], &["[path]"]) {
                Ok(parsed) => parsed,
                Err(why) => {
                    return ToolAnswer::said(
                        2,
                        format!(
                            "usage: clarp-admin backup create [-h] [--db-only] [path]\n\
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
            let include_files = !parsed.flags.contains("--db-only");
            let data_dir = app.config.data_dir.clone();
            let server_id = app.server_id.clone();
            let now_ms = app.clock.now_ms();
            let created = tokio::task::spawn_blocking(move || {
                backup::create_backup_with_options(&data_dir, &dest, &server_id, now_ms, include_files)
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
            let verified = tokio::task::spawn_blocking(move || backup::verify_backup(&src)).await;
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
        "restore" => {
            if !owner_token {
                return ToolAnswer::said(
                    1,
                    "clarp-admin backup restore: requires the Host's administrator token",
                );
            }
            let parsed = match parse(rest, &["--data"], &["--json"], &["path"]) {
                Ok(parsed) => parsed,
                Err(why) => {
                    return ToolAnswer::said(
                        2,
                        format!(
                            "usage: clarp-admin backup restore [-h] [--data DIR] [--json] path\n\
                             clarp-admin backup restore: error: {why}"
                        ),
                    );
                }
            };
            let Some(src) = parsed.positional.first().map(PathBuf::from) else {
                return ToolAnswer::said(
                    2,
                    "usage: clarp-admin backup restore [-h] [--data DIR] [--json] path\n\
                     clarp-admin backup restore: error: the following arguments are required: path",
                );
            };
            let target_dir = parsed
                .option("--data")
                .map(PathBuf::from)
                .unwrap_or_else(|| app.config.data_dir.clone());
            if same_directory(&target_dir, &app.config.data_dir) {
                return ToolAnswer::said(
                    1,
                    format!(
                        "clarp-admin backup restore: cannot restore into live data directory {} \
                         while clarp-host is running. Stop clarp-host.service first (e.g. \
                         `systemctl --user stop clarp-host.service`), then run \
                         `clarp-admin backup restore {}`.",
                        app.config.data_dir.display(),
                        src.display()
                    ),
                );
            }
            let as_json = parsed.flags.contains("--json");
            let now_ms = app.clock.now_ms();
            let restored = tokio::task::spawn_blocking(move || {
                restore::restore_backup(&src, &target_dir, now_ms)
            })
            .await;
            match restored {
                Ok(Ok(summary)) => {
                    let body = if as_json {
                        serde_json::to_string_pretty(&summary)
                            .unwrap_or_else(|_| summary.to_string())
                    } else {
                        restore::format_restore_summary(&summary)
                    };
                    ToolAnswer::printed(0, body)
                }
                Ok(Err(why)) => ToolAnswer::said(1, format!("clarp-admin backup restore: {why}")),
                Err(why) => ToolAnswer::said(1, format!("clarp-admin backup restore: {why}")),
            }
        }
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
                 on this Host (release skills are managed automatically from the installed release)."
            ),
        ),
        None => ToolAnswer::said(2, "usage: clarp-admin skills [-h] repair-links"),
    }
}

/// `clarp-admin update`: points callers at the Pod Host release installer.
pub(crate) fn update() -> ToolAnswer {
    ToolAnswer::said(
        crate::tools::NOT_HERE,
        "clarp-admin update: Pod Host does not self-update from inside the running process. \
         Install a new release with `curl -fsSL https://raw.githubusercontent.com/Maxteabag/pod/main/server-rs/tools/install-from-release | bash` \
         or `server-rs/tools/install-host`.",
    )
}

/// `clarp-admin rollback`: points callers at `install-host --rollback`.
pub(crate) fn rollback() -> ToolAnswer {
    ToolAnswer::said(
        crate::tools::NOT_HERE,
        "clarp-admin rollback: roll back Pod Host with `~/.local/share/clarp-host/libexec/install-host --rollback` \
         (or `server-rs/tools/install-host --rollback` from a source checkout).",
    )
}
