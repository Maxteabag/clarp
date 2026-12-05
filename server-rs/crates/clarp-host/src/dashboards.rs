//! Custom owner dashboards served by the Clarp Host.
//!
//! Dashboards live under `<data_dir>/dashboards/` and can be set up in three drop-in forms:
//! 1. `<id>.html` — a single-file HTML dashboard.
//! 2. `<id>.json` — a dynamic native SwiftUI dashboard spec (or manifest).
//! 3. `<id>/` — a directory with `dashboard.json` and/or `index.html` plus static assets,
//!    optional live `command` generator (stdout JSON for `native`, stdout HTML for `html`),
//!    and optional `action_command` for interactive button/widget actions.
//!
//! Routes:
//! - `GET /dashboards` — list discovered dashboards + directory path.
//! - `GET /dashboards/{id}` — load one dashboard (running its live `command` if configured).
//! - `PUT /dashboards/{id}` — create or update a dashboard from the app or an agent.
//! - `DELETE /dashboards/{id}` — remove a dashboard.
//! - `POST /dashboards/{id}/action` — invoke a dashboard's `action_command`.
//! - `GET /dashboards/{id}/assets/{*path}` — serve static assets inside `<id>/`.

use std::collections::BTreeMap;
use std::path::{Component, Path, PathBuf};
use std::time::{Duration, UNIX_EPOCH};

use axum::body::Bytes;
use axum::extract::{Path as AxumPath, State};
use axum::http::{HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio::process::Command;

use crate::edge::{ApiError, App};

const COMMAND_TIMEOUT: Duration = Duration::from_secs(15);
const MAX_OUTPUT_BYTES: usize = 2 * 1024 * 1024;
const MAX_ASSET_BYTES: usize = 10 * 1024 * 1024;

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
struct DashboardManifest {
    #[serde(default)]
    title: Option<String>,
    #[serde(default)]
    subtitle: Option<String>,
    #[serde(default)]
    icon: Option<String>,
    #[serde(default)]
    kind: Option<String>,
    #[serde(default)]
    order: Option<i64>,
    #[serde(default)]
    refresh_interval_sec: Option<u64>,
    #[serde(default)]
    html: Option<String>,
    #[serde(default)]
    html_file: Option<String>,
    #[serde(default)]
    spec: Option<Value>,
    #[serde(default)]
    command: Option<String>,
    #[serde(default)]
    action_command: Option<String>,
}

#[derive(Debug, Clone)]
enum DashboardSource {
    HtmlFile(PathBuf),
    JsonFile(PathBuf),
    Directory(PathBuf),
}

#[derive(Debug, Clone)]
struct DiscoveredDashboard {
    id: String,
    source: DashboardSource,
    manifest: DashboardManifest,
    updated_at: i64,
}

fn dashboards_root(app: &App) -> PathBuf {
    app.config.data_dir.join("dashboards")
}

fn valid_id(raw: &str) -> bool {
    let bytes = raw.as_bytes();
    if bytes.is_empty() || bytes.len() > 64 {
        return false;
    }
    let first = bytes[0];
    if !(first.is_ascii_lowercase() || first.is_ascii_digit()) {
        return false;
    }
    bytes
        .iter()
        .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || *b == b'-' || *b == b'_')
}

fn prettify_id(id: &str) -> String {
    id.split(['-', '_'])
        .filter(|part| !part.is_empty())
        .map(|part| {
            let mut chars = part.chars();
            match chars.next() {
                Some(first) => {
                    let mut out = first.to_uppercase().to_string();
                    out.push_str(chars.as_str());
                    out
                }
                None => String::new(),
            }
        })
        .collect::<Vec<_>>()
        .join(" ")
}

fn extract_html_title(html: &str) -> Option<String> {
    let lower = html.to_ascii_lowercase();
    let start = lower.find("<title>")? + 7;
    let end = lower[start..].find("</title>")? + start;
    let title = html.get(start..end)?.trim();
    if title.is_empty() {
        None
    } else {
        Some(title.to_string())
    }
}

fn modified_ms(path: &Path) -> i64 {
    std::fs::metadata(path)
        .and_then(|m| m.modified())
        .ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .and_then(|d| i64::try_from(d.as_millis()).ok())
        .unwrap_or(0)
}

fn parse_manifest_json(bytes: &[u8]) -> DashboardManifest {
    let Ok(val) = serde_json::from_slice::<Value>(bytes) else {
        return DashboardManifest::default();
    };
    let mut manifest = serde_json::from_value::<DashboardManifest>(val.clone()).unwrap_or_default();
    // Allow shorthand native spec files where `sections` or `blocks` sit at top level.
    if manifest.spec.is_none()
        && let Some(obj) = val.as_object()
        && (obj.contains_key("sections") || obj.contains_key("blocks") || obj.contains_key("header"))
    {
        manifest.spec = Some(val);
        if manifest.kind.is_none() {
            manifest.kind = Some("native".to_string());
        }
    }
    manifest
}

fn resolved_kind(manifest: &DashboardManifest, source: &DashboardSource) -> &'static str {
    if let Some(kind) = manifest.kind.as_deref() {
        let lower = kind.trim().to_ascii_lowercase();
        if lower == "html" || lower == "web" {
            return "html";
        }
        if lower == "native" || lower == "swift" || lower == "swiftui" || lower == "render_spec" {
            return "native";
        }
    }
    if manifest.html.is_some() || manifest.html_file.is_some() {
        return "html";
    }
    if manifest.spec.is_some() {
        return "native";
    }
    match source {
        DashboardSource::HtmlFile(_) => "html",
        DashboardSource::JsonFile(_) => "native",
        DashboardSource::Directory(dir) => {
            if dir.join("index.html").is_file() {
                "html"
            } else {
                "native"
            }
        }
    }
}

fn resolved_icon(manifest: &DashboardManifest, kind: &str) -> String {
    if let Some(icon) = manifest.icon.as_deref() {
        let trimmed = icon.trim();
        if !trimmed.is_empty() {
            return trimmed.to_string();
        }
    }
    if kind == "html" {
        "globe".to_string()
    } else {
        "rectangle.3.group.fill".to_string()
    }
}

fn resolved_title(id: &str, manifest: &DashboardManifest, source: &DashboardSource) -> String {
    if let Some(title) = manifest.title.as_deref() {
        let trimmed = title.trim();
        if !trimmed.is_empty() {
            return trimmed.to_string();
        }
    }
    if let DashboardSource::HtmlFile(path) = source
        && let Ok(raw) = std::fs::read_to_string(path)
        && let Some(title) = extract_html_title(&raw)
    {
        return title;
    }
    if let DashboardSource::Directory(dir) = source
        && let Ok(raw) = std::fs::read_to_string(dir.join("index.html"))
        && let Some(title) = extract_html_title(&raw)
    {
        return title;
    }
    prettify_id(id)
}

fn discover_all(root: &Path) -> Vec<DiscoveredDashboard> {
    let Ok(entries) = std::fs::read_dir(root) else {
        return Vec::new();
    };
    let mut by_id: BTreeMap<String, DiscoveredDashboard> = BTreeMap::new();
    for entry in entries.flatten() {
        let path = entry.path();
        let Some(file_name) = path.file_name().and_then(|s| s.to_str()) else {
            continue;
        };
        if file_name.starts_with('.') {
            continue;
        }
        if path.is_dir() {
            let id = file_name.to_ascii_lowercase();
            if !valid_id(&id) {
                continue;
            }
            let manifest_path = path.join("dashboard.json");
            let index_path = path.join("index.html");
            if !manifest_path.is_file() && !index_path.is_file() {
                continue;
            }
            let manifest = std::fs::read(&manifest_path)
                .map(|b| parse_manifest_json(&b))
                .unwrap_or_default();
            let updated_at = modified_ms(&manifest_path)
                .max(modified_ms(&index_path))
                .max(modified_ms(&path));
            by_id.insert(
                id.clone(),
                DiscoveredDashboard {
                    id,
                    source: DashboardSource::Directory(path),
                    manifest,
                    updated_at,
                },
            );
        } else if let Some(stem) = file_name.strip_suffix(".json") {
            let id = stem.to_ascii_lowercase();
            if !valid_id(&id) || by_id.contains_key(&id) {
                continue;
            }
            let manifest = std::fs::read(&path)
                .map(|b| parse_manifest_json(&b))
                .unwrap_or_default();
            let updated_at = modified_ms(&path);
            by_id.insert(
                id.clone(),
                DiscoveredDashboard {
                    id,
                    source: DashboardSource::JsonFile(path),
                    manifest,
                    updated_at,
                },
            );
        } else if let Some(stem) = file_name.strip_suffix(".html") {
            let id = stem.to_ascii_lowercase();
            if !valid_id(&id) || by_id.contains_key(&id) {
                continue;
            }
            let updated_at = modified_ms(&path);
            by_id.insert(
                id.clone(),
                DiscoveredDashboard {
                    id,
                    source: DashboardSource::HtmlFile(path),
                    manifest: DashboardManifest {
                        kind: Some("html".to_string()),
                        ..DashboardManifest::default()
                    },
                    updated_at,
                },
            );
        }
    }
    let mut list: Vec<DiscoveredDashboard> = by_id.into_values().collect();
    list.sort_by(|a, b| {
        let ord_a = a.manifest.order.unwrap_or(1000);
        let ord_b = b.manifest.order.unwrap_or(1000);
        ord_a.cmp(&ord_b).then_with(|| a.id.cmp(&b.id))
    });
    list
}

fn find_one(root: &Path, id: &str) -> Option<DiscoveredDashboard> {
    discover_all(root).into_iter().find(|d| d.id == id)
}

fn summary_json(d: &DiscoveredDashboard) -> Value {
    let kind = resolved_kind(&d.manifest, &d.source);
    json!({
        "id": d.id,
        "title": resolved_title(&d.id, &d.manifest, &d.source),
        "subtitle": d.manifest.subtitle.clone().unwrap_or_default(),
        "icon": resolved_icon(&d.manifest, kind),
        "kind": kind,
        "order": d.manifest.order.unwrap_or(1000),
        "refresh_interval_sec": d.manifest.refresh_interval_sec.unwrap_or(0),
        "updated_at": d.updated_at,
        "has_command": d.manifest.command.as_deref().is_some_and(|c| !c.trim().is_empty()),
        "has_action_command": d.manifest.action_command.as_deref().is_some_and(|c| !c.trim().is_empty()),
    })
}

async fn run_shell(
    command: &str,
    cwd: &Path,
    envs: &[(&str, String)],
) -> Result<(String, String, bool), String> {
    let mut cmd = Command::new("sh");
    cmd.arg("-lc").arg(command).current_dir(cwd);
    for (k, v) in envs {
        cmd.env(k, v);
    }
    let output = tokio::time::timeout(COMMAND_TIMEOUT, cmd.output())
        .await
        .map_err(|_| "dashboard command timed out after 15s".to_string())?
        .map_err(|e| format!("failed to run dashboard command: {e}"))?;
    let mut stdout = output.stdout;
    if stdout.len() > MAX_OUTPUT_BYTES {
        stdout.truncate(MAX_OUTPUT_BYTES);
    }
    let mut stderr = output.stderr;
    if stderr.len() > 64 * 1024 {
        stderr.truncate(64 * 1024);
    }
    Ok((
        String::from_utf8_lossy(&stdout).to_string(),
        String::from_utf8_lossy(&stderr).to_string(),
        output.status.success(),
    ))
}

/// `GET /dashboards` — list all custom dashboards served by this Host.
async fn list_dashboards(State(app): State<App>) -> Result<Json<Value>, ApiError> {
    let root = dashboards_root(&app);
    let items: Vec<Value> = discover_all(&root).iter().map(summary_json).collect();
    Ok(Json(json!({
        "dashboards": items,
        "dir": root.to_string_lossy(),
    })))
}

/// `GET /dashboards/{id}` — load a custom dashboard's live payload (`spec` or `html`).
async fn get_dashboard(
    State(app): State<App>,
    AxumPath(id): AxumPath<String>,
) -> Result<Json<Value>, ApiError> {
    let id = id.trim().to_ascii_lowercase();
    if !valid_id(&id) {
        return Err(ApiError::new(
            StatusCode::BAD_REQUEST,
            "invalid dashboard id (use lowercase letters, digits, hyphens, underscores)",
        ));
    }
    let root = dashboards_root(&app);
    let Some(found) = find_one(&root, &id) else {
        return Err(ApiError::new(StatusCode::NOT_FOUND, "dashboard not found"));
    };
    let kind = resolved_kind(&found.manifest, &found.source);
    let cwd = match &found.source {
        DashboardSource::Directory(dir) => dir.clone(),
        DashboardSource::HtmlFile(p) | DashboardSource::JsonFile(p) => {
            p.parent().unwrap_or(&root).to_path_buf()
        }
    };

    let mut html_out: Option<String> = None;
    let mut spec_out: Option<Value> = found.manifest.spec.clone();
    let mut error_out: Option<String> = None;

    if let Some(cmd) = found
        .manifest
        .command
        .as_deref()
        .map(str::trim)
        .filter(|c| !c.is_empty())
    {
        let envs = [
            ("CLARP_DASHBOARD_ID", id.clone()),
            (
                "CLARP_DATA_DIR",
                app.config.data_dir.to_string_lossy().to_string(),
            ),
        ];
        match run_shell(cmd, &cwd, &envs).await {
            Ok((stdout, stderr, true)) => {
                if kind == "html" {
                    html_out = Some(stdout);
                } else {
                    match serde_json::from_str::<Value>(&stdout) {
                        Ok(val) => spec_out = Some(val),
                        Err(e) => {
                            error_out = Some(format!(
                                "command returned invalid JSON: {e}{}",
                                if stderr.trim().is_empty() {
                                    String::new()
                                } else {
                                    format!(" ({})", stderr.trim())
                                }
                            ));
                        }
                    }
                }
            }
            Ok((_, stderr, false)) => {
                error_out = Some(if stderr.trim().is_empty() {
                    "dashboard command exited with non-zero status".to_string()
                } else {
                    stderr.trim().to_string()
                });
            }
            Err(why) => error_out = Some(why),
        }
    }

    if kind == "html" && html_out.is_none() {
        if let Some(inline) = found.manifest.html.clone() {
            html_out = Some(inline);
        } else {
            let file_path = match &found.source {
                DashboardSource::HtmlFile(p) => p.clone(),
                DashboardSource::Directory(dir) => {
                    let rel = found
                        .manifest
                        .html_file
                        .as_deref()
                        .unwrap_or("index.html");
                    dir.join(rel)
                }
                DashboardSource::JsonFile(p) => {
                    let rel = found
                        .manifest
                        .html_file
                        .as_deref()
                        .unwrap_or("index.html");
                    p.parent().unwrap_or(&root).join(rel)
                }
            };
            match std::fs::read_to_string(&file_path) {
                Ok(content) => html_out = Some(content),
                Err(e) => error_out = Some(format!("could not read HTML file: {e}")),
            }
        }
    }

    let mut body = summary_json(&found);
    if let Some(obj) = body.as_object_mut() {
        if let Some(html) = html_out {
            obj.insert("html".to_string(), Value::String(html));
        }
        if let Some(spec) = spec_out {
            obj.insert("spec".to_string(), spec);
        }
        if let Some(err) = error_out {
            obj.insert("error".to_string(), Value::String(err));
        }
        if let Some(cmd) = found.manifest.command {
            obj.insert("command".to_string(), Value::String(cmd));
        }
        if let Some(cmd) = found.manifest.action_command {
            obj.insert("action_command".to_string(), Value::String(cmd));
        }
    }
    Ok(Json(body))
}

#[derive(Debug, Deserialize)]
struct UpsertDashboardRequest {
    #[serde(default)]
    title: Option<String>,
    #[serde(default)]
    subtitle: Option<String>,
    #[serde(default)]
    icon: Option<String>,
    #[serde(default)]
    kind: Option<String>,
    #[serde(default)]
    order: Option<i64>,
    #[serde(default)]
    refresh_interval_sec: Option<u64>,
    #[serde(default)]
    html: Option<String>,
    #[serde(default)]
    spec: Option<Value>,
    #[serde(default)]
    command: Option<String>,
    #[serde(default)]
    action_command: Option<String>,
}

/// `PUT /dashboards/{id}` — create or update a dashboard under `<data_dir>/dashboards/<id>/`.
async fn put_dashboard(
    State(app): State<App>,
    AxumPath(id): AxumPath<String>,
    body: Bytes,
) -> Result<Json<Value>, ApiError> {
    let id = id.trim().to_ascii_lowercase();
    if !valid_id(&id) {
        return Err(ApiError::new(
            StatusCode::BAD_REQUEST,
            "invalid dashboard id (use lowercase letters, digits, hyphens, underscores)",
        ));
    }
    let req: UpsertDashboardRequest = serde_json::from_slice(&body)
        .map_err(|e| ApiError::new(StatusCode::BAD_REQUEST, format!("invalid JSON: {e}")))?;

    let root = dashboards_root(&app);
    let dir = root.join(&id);
    std::fs::create_dir_all(&dir)
        .map_err(|e| ApiError::new(StatusCode::INTERNAL_SERVER_ERROR, format!("mkdir failed: {e}")))?;

    let kind = req
        .kind
        .as_deref()
        .map(|k| k.trim().to_ascii_lowercase())
        .filter(|k| k == "html" || k == "native")
        .unwrap_or_else(|| {
            if req.html.is_some() {
                "html".to_string()
            } else {
                "native".to_string()
            }
        });

    if let Some(html) = &req.html {
        std::fs::write(dir.join("index.html"), html.as_bytes()).map_err(|e| {
            ApiError::new(
                StatusCode::INTERNAL_SERVER_ERROR,
                format!("failed writing index.html: {e}"),
            )
        })?;
    }

    let manifest = DashboardManifest {
        title: req.title.or_else(|| Some(prettify_id(&id))),
        subtitle: req.subtitle,
        icon: req.icon,
        kind: Some(kind.clone()),
        order: req.order,
        refresh_interval_sec: req.refresh_interval_sec,
        html: None,
        html_file: if kind == "html" {
            Some("index.html".to_string())
        } else {
            None
        },
        spec: if kind == "native" { req.spec } else { None },
        command: req.command.filter(|c| !c.trim().is_empty()),
        action_command: req.action_command.filter(|c| !c.trim().is_empty()),
    };

    let manifest_bytes = serde_json::to_vec_pretty(&manifest).map_err(|e| {
        ApiError::new(
            StatusCode::INTERNAL_SERVER_ERROR,
            format!("failed encoding manifest: {e}"),
        )
    })?;
    std::fs::write(dir.join("dashboard.json"), manifest_bytes).map_err(|e| {
        ApiError::new(
            StatusCode::INTERNAL_SERVER_ERROR,
            format!("failed writing dashboard.json: {e}"),
        )
    })?;

    // Remove stale single-file shadows if migrating into directory layout.
    let _ = std::fs::remove_file(root.join(format!("{id}.html")));
    let _ = std::fs::remove_file(root.join(format!("{id}.json")));

    get_dashboard(State(app), AxumPath(id)).await
}

/// `DELETE /dashboards/{id}` — delete a custom dashboard.
async fn delete_dashboard(
    State(app): State<App>,
    AxumPath(id): AxumPath<String>,
) -> Result<Json<Value>, ApiError> {
    let id = id.trim().to_ascii_lowercase();
    if !valid_id(&id) {
        return Err(ApiError::new(
            StatusCode::BAD_REQUEST,
            "invalid dashboard id",
        ));
    }
    let root = dashboards_root(&app);
    let mut removed = false;
    let dir = root.join(&id);
    if dir.is_dir() {
        std::fs::remove_dir_all(&dir).map_err(|e| {
            ApiError::new(
                StatusCode::INTERNAL_SERVER_ERROR,
                format!("failed removing dashboard directory: {e}"),
            )
        })?;
        removed = true;
    }
    for ext in ["html", "json"] {
        let f = root.join(format!("{id}.{ext}"));
        if f.is_file() {
            std::fs::remove_file(&f).map_err(|e| {
                ApiError::new(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    format!("failed removing dashboard file: {e}"),
                )
            })?;
            removed = true;
        }
    }
    if !removed {
        return Err(ApiError::new(StatusCode::NOT_FOUND, "dashboard not found"));
    }
    Ok(Json(json!({ "ok": true, "id": id })))
}

#[derive(Debug, Deserialize)]
struct DashboardActionRequest {
    action: String,
    #[serde(default)]
    payload: Value,
}

/// `POST /dashboards/{id}/action` — invoke a dashboard's `action_command`.
async fn run_action(
    State(app): State<App>,
    AxumPath(id): AxumPath<String>,
    body: Bytes,
) -> Result<Json<Value>, ApiError> {
    let id = id.trim().to_ascii_lowercase();
    if !valid_id(&id) {
        return Err(ApiError::new(
            StatusCode::BAD_REQUEST,
            "invalid dashboard id",
        ));
    }
    let req: DashboardActionRequest = serde_json::from_slice(&body)
        .map_err(|e| ApiError::new(StatusCode::BAD_REQUEST, format!("invalid JSON: {e}")))?;
    let root = dashboards_root(&app);
    let Some(found) = find_one(&root, &id) else {
        return Err(ApiError::new(StatusCode::NOT_FOUND, "dashboard not found"));
    };
    let Some(cmd) = found
        .manifest
        .action_command
        .as_deref()
        .map(str::trim)
        .filter(|c| !c.is_empty())
    else {
        return Ok(Json(json!({
            "ok": true,
            "action": req.action,
            "refresh": true,
            "message": "Action acknowledged (no action_command configured on dashboard).",
        })));
    };
    let cwd = match &found.source {
        DashboardSource::Directory(dir) => dir.clone(),
        DashboardSource::HtmlFile(p) | DashboardSource::JsonFile(p) => {
            p.parent().unwrap_or(&root).to_path_buf()
        }
    };
    let payload_str = serde_json::to_string(&req.payload).unwrap_or_else(|_| "{}".to_string());
    let envs = [
        ("CLARP_DASHBOARD_ID", id),
        ("CLARP_ACTION", req.action.clone()),
        ("CLARP_PAYLOAD", payload_str),
        (
            "CLARP_DATA_DIR",
            app.config.data_dir.to_string_lossy().to_string(),
        ),
    ];
    match run_shell(cmd, &cwd, &envs).await {
        Ok((stdout, stderr, ok)) => {
            let trimmed_out = stdout.trim().to_string();
            let message = if ok {
                if trimmed_out.is_empty() {
                    format!("Ran {}", req.action)
                } else {
                    trimmed_out.clone()
                }
            } else if !stderr.trim().is_empty() {
                stderr.trim().to_string()
            } else {
                format!("Action {} failed", req.action)
            };
            Ok(Json(json!({
                "ok": ok,
                "action": req.action,
                "stdout": trimmed_out,
                "stderr": stderr.trim(),
                "message": message,
                "refresh": true,
            })))
        }
        Err(why) => Err(ApiError::new(StatusCode::INTERNAL_SERVER_ERROR, why)),
    }
}

fn content_type_for(path: &Path) -> &'static str {
    match path
        .extension()
        .and_then(|s| s.to_str())
        .map(str::to_ascii_lowercase)
        .as_deref()
    {
        Some("html" | "htm") => "text/html; charset=utf-8",
        Some("css") => "text/css; charset=utf-8",
        Some("js" | "mjs") => "application/javascript; charset=utf-8",
        Some("json") => "application/json; charset=utf-8",
        Some("svg") => "image/svg+xml",
        Some("png") => "image/png",
        Some("jpg" | "jpeg") => "image/jpeg",
        Some("webp") => "image/webp",
        Some("gif") => "image/gif",
        Some("woff2") => "font/woff2",
        _ => "application/octet-stream",
    }
}

/// `GET /dashboards/{id}/assets/{*path}` — serve static files inside a directory dashboard.
async fn get_asset(
    State(app): State<App>,
    AxumPath((id, rel_path)): AxumPath<(String, String)>,
) -> Result<Response, ApiError> {
    let id = id.trim().to_ascii_lowercase();
    if !valid_id(&id) {
        return Err(ApiError::new(
            StatusCode::BAD_REQUEST,
            "invalid dashboard id",
        ));
    }
    let rel = Path::new(rel_path.trim_start_matches('/'));
    if rel.as_os_str().is_empty()
        || rel
            .components()
            .any(|c| !matches!(c, Component::Normal(_)))
    {
        return Err(ApiError::new(StatusCode::BAD_REQUEST, "invalid asset path"));
    }
    let dir = dashboards_root(&app).join(&id);
    let Ok(canon_dir) = std::fs::canonicalize(&dir) else {
        return Err(ApiError::new(StatusCode::NOT_FOUND, "dashboard not found"));
    };
    let candidate = canon_dir.join(rel);
    let Ok(canon_file) = std::fs::canonicalize(&candidate) else {
        return Err(ApiError::new(StatusCode::NOT_FOUND, "asset not found"));
    };
    if !canon_file.starts_with(&canon_dir) || !canon_file.is_file() {
        return Err(ApiError::new(StatusCode::FORBIDDEN, "forbidden asset path"));
    }
    let meta = std::fs::metadata(&canon_file)
        .map_err(|_| ApiError::new(StatusCode::NOT_FOUND, "asset not found"))?;
    if meta.len() > MAX_ASSET_BYTES as u64 {
        return Err(ApiError::new(
            StatusCode::PAYLOAD_TOO_LARGE,
            "asset exceeds 10 MB limit",
        ));
    }
    let bytes = std::fs::read(&canon_file)
        .map_err(|_| ApiError::new(StatusCode::INTERNAL_SERVER_ERROR, "failed reading asset"))?;
    let mut response = (StatusCode::OK, bytes).into_response();
    response.headers_mut().insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static(content_type_for(&canon_file)),
    );
    Ok(response)
}

pub fn routes() -> Router<App> {
    Router::new()
        .route("/dashboards", get(list_dashboards))
        .route(
            "/dashboards/{id}",
            get(get_dashboard).put(put_dashboard).delete(delete_dashboard),
        )
        .route("/dashboards/{id}/action", post(run_action))
        .route("/dashboards/{id}/assets/{*path}", get(get_asset))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn validates_ids_and_prettifies_names() {
        assert!(valid_id("homelab"));
        assert!(valid_id("my-dashboard_2"));
        assert!(!valid_id(""));
        assert!(!valid_id("../etc"));
        assert!(!valid_id("BadCase"));
        assert!(!valid_id("has/slash"));
        assert_eq!(prettify_id("homelab-gpu_stats"), "Homelab Gpu Stats");
    }

    #[test]
    fn extracts_html_title() {
        assert_eq!(
            extract_html_title("<html><head><TITLE>My Ops</TITLE></head></html>"),
            Some("My Ops".to_string())
        );
        assert_eq!(extract_html_title("<h1>No Title</h1>"), None);
    }

    #[test]
    fn parses_shorthand_native_spec_json() {
        let raw = br#"{"title":"Ops","blocks":[{"type":"metrics","items":[]}]}"#;
        let manifest = parse_manifest_json(raw);
        assert_eq!(manifest.title.as_deref(), Some("Ops"));
        assert_eq!(manifest.kind.as_deref(), Some("native"));
        assert!(manifest.spec.is_some());
    }
}
