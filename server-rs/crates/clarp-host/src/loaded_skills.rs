//! Live loaded skills (`GET /skills/loaded`) and active MCP servers (`GET /mcp/loaded`).
//!
//! Merges verified `clarp_org` bundle skills/servers, Pod managed skills, personal
//! `~/.agents/skills/*/SKILL.md` skills, local Host MCP servers, and optional per-session
//! workspace skills (`<cwd>/.agents/skills` and `<cwd>/.claude/skills`) with clear provenance,
//! symlink deduplication, and zero raw filesystem path or secret leakage.

use std::collections::BTreeSet;
use std::fs::File;
use std::io::Read as _;
use std::path::{Path, PathBuf};

use axum::extract::{Query, State};
use axum::routing::get;
use axum::{Json, Router};
use clarp_org::{PolicyBundle, scrub_egress};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::config::HostMode;
use crate::edge::{ApiError, App};
use crate::mcp::PersonalMcpMeta;

/// Maximum bytes read from a single `SKILL.md` file when extracting frontmatter metadata.
const MAX_SKILL_MD_BYTES: u64 = 64 * 1024;

#[derive(Debug, Default, Deserialize)]
pub(crate) struct LoadedQuery {
    #[serde(default)]
    pub session: Option<String>,
}

/// Wire representation of one loaded skill returned by `GET /skills/loaded`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LoadedSkill {
    pub id: String,
    pub name: String,
    pub description: String,
    pub source: String,
    pub scope_label: String,
    pub group_slug: Option<String>,
    pub policy: String,
    pub locked: bool,
    pub enabled: bool,
    pub version: Option<String>,
}

/// Wire representation of one active MCP server returned by `GET /mcp/loaded`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LoadedMcpServer {
    pub id: String,
    pub name: String,
    pub description: String,
    pub source: String,
    pub scope_label: String,
    pub group_slug: Option<String>,
    pub policy: String,
    pub locked: bool,
    pub enabled: bool,
    pub transport: String,
    pub auth_mode: String,
}

/// Parses YAML frontmatter (`--- ... ---`) at the start of a `SKILL.md` document, returning
/// `(optional_name, description)` with sensitive tokens and local paths scrubbed.
pub fn parse_skill_frontmatter(content: &str) -> (Option<String>, String) {
    let trimmed = content.trim_start_matches('\u{feff}');
    let mut lines = trimmed.lines();
    if lines.next().map(str::trim) != Some("---") {
        return (None, String::new());
    }
    let mut name: Option<String> = None;
    let mut description = String::new();
    let mut in_multiline_desc = false;
    for line in lines {
        let stripped = line.trim();
        if stripped == "---" || stripped == "..." {
            break;
        }
        if in_multiline_desc {
            if line.starts_with(' ') || line.starts_with('\t') {
                if !description.is_empty() {
                    description.push(' ');
                }
                description.push_str(stripped);
                continue;
            }
            in_multiline_desc = false;
        }
        let Some((raw_key, raw_val)) = line.split_once(':') else {
            continue;
        };
        let key = raw_key.trim().to_ascii_lowercase();
        let val = unquote_yaml_scalar(raw_val.trim());
        match key.as_str() {
            "name" if !val.is_empty() => name = Some(sanitize_display_text(&val)),
            "description" => {
                if matches!(raw_val.trim(), "|" | ">" | "|-" | ">-") {
                    in_multiline_desc = true;
                } else {
                    description = sanitize_display_text(&val);
                }
            }
            _ => {}
        }
    }
    if !description.is_empty() {
        description = sanitize_display_text(&description);
    }
    (name, description)
}

fn unquote_yaml_scalar(raw: &str) -> String {
    if raw.len() >= 2
        && ((raw.starts_with('"') && raw.ends_with('"'))
            || (raw.starts_with('\'') && raw.ends_with('\'')))
    {
        raw[1..raw.len() - 1].trim().to_string()
    } else {
        raw.to_string()
    }
}

/// Scrubs any accidental secrets or local user paths from user-visible descriptions.
fn sanitize_display_text(text: &str) -> String {
    scrub_egress(text).scrubbed.trim().to_string()
}

fn read_bounded_utf8(path: &Path) -> Option<String> {
    let file = File::open(path).ok()?;
    let mut limited = file.take(MAX_SKILL_MD_BYTES);
    let mut buf = Vec::new();
    limited.read_to_end(&mut buf).ok()?;
    Some(String::from_utf8_lossy(&buf).into_owned())
}

fn scope_provenance(scope: &str) -> (&'static str, String, Option<String>) {
    if scope == "personal" {
        return ("personal", "Personal".to_string(), None);
    }
    if let Some(slug) = scope
        .trim()
        .strip_prefix("group:")
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        (
            "group",
            format!("Group: {slug}"),
            Some(slug.to_string()),
        )
    } else {
        ("org", "Organization".to_string(), None)
    }
}

fn is_symlink_to_managed(entry_path: &Path, managed_tree: Option<&Path>) -> bool {
    let Some(tree) = managed_tree else {
        return false;
    };
    let Ok(meta) = std::fs::symlink_metadata(entry_path) else {
        return false;
    };
    if !meta.file_type().is_symlink() {
        return false;
    }
    let resolved = crate::managed_skills::resolve(entry_path);
    resolved.starts_with(tree)
}

fn scan_skill_dir(
    dir: &Path,
    source: &str,
    scope_label: &str,
    skip_ids: &BTreeSet<String>,
    managed_tree: Option<&Path>,
    out: &mut Vec<LoadedSkill>,
    seen_ids: &mut BTreeSet<String>,
) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    let mut dirs: Vec<(String, PathBuf)> = entries
        .flatten()
        .filter_map(|entry| {
            let name = entry.file_name().to_string_lossy().into_owned();
            if name.is_empty() || name.starts_with('.') {
                return None;
            }
            Some((name, entry.path()))
        })
        .collect();
    dirs.sort_by(|a, b| a.0.cmp(&b.0));

    for (id, entry_path) in dirs {
        if skip_ids.contains(&id) || seen_ids.contains(&id) {
            continue;
        }
        if is_symlink_to_managed(&entry_path, managed_tree) {
            continue;
        }
        let skill_md = entry_path.join("SKILL.md");
        if !skill_md.is_file() {
            continue;
        }
        let content = read_bounded_utf8(&skill_md).unwrap_or_default();
        let (parsed_name, description) = parse_skill_frontmatter(&content);
        let name = parsed_name.unwrap_or_else(|| id.clone());
        seen_ids.insert(id.clone());
        out.push(LoadedSkill {
            id,
            name,
            description,
            source: source.to_string(),
            scope_label: scope_label.to_string(),
            group_slug: None,
            policy: String::new(),
            locked: false,
            enabled: true,
            version: None,
        });
    }
}

/// Collects and merges all loaded skills across org/group, managed, personal, and optional
/// workspace directories with deterministic ordering, deduplication, and zero path leakage.
pub fn collect_loaded_skills(
    home: &Path,
    workspace_cwd: Option<&Path>,
    managed_rows: &[Value],
    managed_tree: Option<&Path>,
    bundle: Option<&PolicyBundle>,
) -> Vec<LoadedSkill> {
    let mut skills = Vec::new();
    let mut managed_ids = BTreeSet::new();
    let mut seen_org_or_managed = BTreeSet::new();

    // 1. Verified org / group skills from signed PolicyBundle.
    if let Some(bundle) = bundle {
        for skill in &bundle.skills {
            let (source, scope_label, group_slug) = scope_provenance(&skill.scope);
            let (fm_name, fm_desc) = parse_skill_frontmatter(&skill.content);
            let description = if !skill.description.trim().is_empty() {
                sanitize_display_text(&skill.description)
            } else {
                fm_desc
            };
            let name = fm_name.unwrap_or_else(|| skill.name.clone());
            let version = (!skill.version.trim().is_empty()).then(|| skill.version.clone());
            seen_org_or_managed.insert(skill.name.clone());
            skills.push(LoadedSkill {
                id: skill.name.clone(),
                name,
                description,
                source: source.to_string(),
                scope_label,
                group_slug,
                policy: skill.policy.clone(),
                locked: skill.locked,
                enabled: skill.enabled,
                version,
            });
        }
    }

    // 2. Managed skills from `managed_skills`.
    for row in managed_rows {
        let Some(id) = row
            .get("id")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
        else {
            continue;
        };
        managed_ids.insert(id.to_string());
        if seen_org_or_managed.contains(id) {
            continue;
        }
        seen_org_or_managed.insert(id.to_string());
        let name = row
            .get("name")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or(id)
            .to_string();
        let description = sanitize_display_text(
            row.get("description")
                .and_then(Value::as_str)
                .unwrap_or_default(),
        );
        let enabled = row.get("enabled").and_then(Value::as_bool).unwrap_or(false);
        let version = row
            .get("version")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned);
        skills.push(LoadedSkill {
            id: id.to_string(),
            name,
            description,
            source: "managed".to_string(),
            scope_label: "Pod Managed".to_string(),
            group_slug: None,
            policy: "managed".to_string(),
            locked: false,
            enabled,
            version,
        });
    }

    // 3. Personal skills from `~/.agents/skills` and `~/.claude/skills` (skipping managed
    // duplicates/symlinks). Track their canonical targets so workspace scanning never re-emits
    // home or symlinked personal skill trees as workspace skills.
    let canonical = |p: &Path| std::fs::canonicalize(p).unwrap_or_else(|_| p.to_path_buf());
    let home_canon = canonical(home);
    let personal_dirs = [
        home.join(".agents").join("skills"),
        home.join(".claude").join("skills"),
    ];
    let mut personal_canon_dirs = BTreeSet::new();
    let mut personal_seen = BTreeSet::new();
    for personal_dir in &personal_dirs {
        if personal_dir.exists() {
            personal_canon_dirs.insert(canonical(personal_dir));
        }
        scan_skill_dir(
            personal_dir,
            "personal",
            "Personal",
            &seen_org_or_managed,
            managed_tree,
            &mut skills,
            &mut personal_seen,
        );
    }

    // 4. Workspace skills from `<cwd>/.agents/skills` and `<cwd>/.claude/skills` when `?session=`.
    // Never treat `$HOME` itself (or any dir resolving to the user's personal skills dir) as a
    // project workspace, never leak managed symlinks into workspace, and keep every skill ID unique
    // (a genuine workspace skill shadows a personal skill of the same ID).
    if let Some(cwd) = workspace_cwd
        && canonical(cwd) != home_canon
    {
        let mut ws_seen = BTreeSet::new();
        let mut ws_skills = Vec::new();
        for ws_dir in [
            cwd.join(".agents").join("skills"),
            cwd.join(".claude").join("skills"),
        ] {
            if !ws_dir.exists() || personal_canon_dirs.contains(&canonical(&ws_dir)) {
                continue;
            }
            scan_skill_dir(
                &ws_dir,
                "workspace",
                "Workspace",
                &seen_org_or_managed,
                managed_tree,
                &mut ws_skills,
                &mut ws_seen,
            );
        }
        if !ws_seen.is_empty() {
            skills.retain(|s| !(s.source == "personal" && ws_seen.contains(&s.id)));
            skills.extend(ws_skills);
        }
    }

    let _ = managed_ids;
    skills
}

/// Combines active MCP servers from verified `clarp_org` bundle and local Host personal MCP
/// config with strict redaction of secrets, env vars, headers, URLs, and paths.
pub(crate) fn collect_loaded_mcp(
    bundle: Option<&PolicyBundle>,
    personal: &[PersonalMcpMeta],
    session_selection: Option<&[String]>,
    mcp_strict: bool,
) -> Vec<LoadedMcpServer> {
    let mut servers = Vec::new();
    let mut seen_ids = BTreeSet::new();

    if let Some(bundle) = bundle {
        for srv in &bundle.mcp_servers {
            if srv.policy.eq_ignore_ascii_case("denied") {
                continue;
            }
            let (source, scope_label, group_slug) = scope_provenance(&srv.scope);
            let auth_mode = if !srv.auth_mode.trim().is_empty() {
                srv.auth_mode.trim().to_string()
            } else if srv.transport.eq_ignore_ascii_case("streamable_http") {
                "org_gateway".to_string()
            } else {
                "none".to_string()
            };
            seen_ids.insert(srv.id.clone());
            servers.push(LoadedMcpServer {
                id: srv.id.clone(),
                name: srv.name.clone(),
                description: sanitize_display_text(&srv.description),
                source: source.to_string(),
                scope_label,
                group_slug,
                policy: srv.policy.clone(),
                locked: srv.locked,
                enabled: srv.enabled,
                transport: srv.transport.clone(),
                auth_mode,
            });
        }
    }

    for srv in personal {
        if seen_ids.contains(&srv.id) {
            continue;
        }
        seen_ids.insert(srv.id.clone());
        let enabled = match session_selection {
            Some(selected) if mcp_strict => selected.iter().any(|name| name == &srv.id),
            _ => true,
        };
        servers.push(LoadedMcpServer {
            id: srv.id.clone(),
            name: srv.id.clone(),
            description: String::new(),
            source: "personal".to_string(),
            scope_label: "Personal".to_string(),
            group_slug: None,
            policy: String::new(),
            locked: false,
            enabled,
            transport: srv.transport.clone(),
            auth_mode: srv.auth_mode.clone(),
        });
    }

    servers
}

fn session_workspace_cwd(app: &App, session: Option<&str>) -> Option<PathBuf> {
    let slug = session?.trim();
    if slug.is_empty() {
        return None;
    }
    let member = app.anyone(slug)?;
    let cwd = PathBuf::from(member.record.cwd.trim());
    cwd.is_dir().then_some(cwd)
}

fn session_mcp_servers(app: &App, session: Option<&str>) -> Option<Vec<String>> {
    let slug = session?.trim();
    if slug.is_empty() {
        return None;
    }
    let member = app.anyone(slug)?;
    member.record.mcp_servers.clone()
}

/// `GET /skills/loaded` (optional `?session=<slug>`).
async fn skills_loaded(
    State(app): State<App>,
    Query(query): Query<LoadedQuery>,
) -> Result<Json<Value>, ApiError> {
    let bundle = app.org.bundle();
    let effective = app
        .org
        .gateway_for_bundle(&app.config.gateway, bundle.as_ref());
    let host_mode: HostMode = effective.host_mode;
    let managed_rows = crate::managed_skills::status(&app)
        .await
        .unwrap_or_default();
    let managed_tree = crate::managed_skills::tree_path(&app.config);
    let workspace_cwd = session_workspace_cwd(&app, query.session.as_deref());
    let home = crate::config::home();

    let skills = tokio::task::spawn_blocking(move || {
        collect_loaded_skills(
            &home,
            workspace_cwd.as_deref(),
            &managed_rows,
            managed_tree.as_deref(),
            bundle.as_ref(),
        )
    })
    .await
    .map_err(|err| ApiError::new(axum::http::StatusCode::INTERNAL_SERVER_ERROR, err.to_string()))?;

    Ok(Json(json!({
        "host_mode": host_mode.as_str(),
        "total": skills.len(),
        "skills": skills,
    })))
}

/// `GET /mcp/loaded` (optional `?session=<slug>`).
async fn mcp_loaded(
    State(app): State<App>,
    Query(query): Query<LoadedQuery>,
) -> Result<Json<Value>, ApiError> {
    let bundle = app.org.bundle();
    let session_selection = session_mcp_servers(&app, query.session.as_deref());
    let mcp_strict = app.config.mcp_strict;
    let home = crate::config::home();

    let servers = tokio::task::spawn_blocking(move || {
        let personal = crate::mcp::loaded_personal_metadata(&home);
        collect_loaded_mcp(
            bundle.as_ref(),
            &personal,
            session_selection.as_deref(),
            mcp_strict,
        )
    })
    .await
    .map_err(|err| ApiError::new(axum::http::StatusCode::INTERNAL_SERVER_ERROR, err.to_string()))?;

    Ok(Json(json!({
        "total": servers.len(),
        "servers": servers,
    })))
}

pub fn routes() -> Router<App> {
    Router::new()
        .route("/skills/loaded", get(skills_loaded))
        .route("/mcp/loaded", get(mcp_loaded))
}
