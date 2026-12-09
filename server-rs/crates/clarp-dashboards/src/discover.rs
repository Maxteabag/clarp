//! Finding every dashboard under a root, and what is said of each: its id, title, kind and icon.

use std::collections::BTreeMap;
use std::path::Path;
use std::time::UNIX_EPOCH;

use serde_json::Value;

use crate::model::{Dashboard, Manifest, Source};

/// A dashboard id: 1 to 64 lowercase letters, digits, `-` or `_`, starting with a letter or digit.
pub fn valid_id(raw: &str) -> bool {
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

/// `homelab-gpu_stats` → `Homelab Gpu Stats`.
pub fn prettify_id(id: &str) -> String {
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

/// The `<title>` of an HTML page, when it has a non-empty one.
pub fn extract_html_title(html: &str) -> Option<String> {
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

/// Reads a manifest; a file that is no JSON object reads as an empty manifest.
pub fn parse_manifest_json(bytes: &[u8]) -> Manifest {
    let Ok(val) = serde_json::from_slice::<Value>(bytes) else {
        return Manifest::default();
    };
    let mut manifest = serde_json::from_value::<Manifest>(val.clone()).unwrap_or_default();
    // Allow shorthand native spec files where `sections` or `blocks` sit at top level.
    if manifest.spec.is_none()
        && let Some(obj) = val.as_object()
        && (obj.contains_key("sections")
            || obj.contains_key("blocks")
            || obj.contains_key("header"))
    {
        manifest.spec = Some(val);
        if manifest.kind.is_none() {
            manifest.kind = Some("native".to_string());
        }
    }
    manifest
}

/// `html` or `native`.
pub fn resolved_kind(manifest: &Manifest, source: &Source) -> &'static str {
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
        Source::HtmlFile(_) => "html",
        Source::JsonFile(_) => "native",
        Source::Directory(dir) => {
            if dir.join("index.html").is_file() {
                "html"
            } else {
                "native"
            }
        }
    }
}

pub fn resolved_icon(manifest: &Manifest, kind: &str) -> String {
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

pub fn resolved_title(id: &str, manifest: &Manifest, source: &Source) -> String {
    if let Some(title) = manifest.title.as_deref() {
        let trimmed = title.trim();
        if !trimmed.is_empty() {
            return trimmed.to_string();
        }
    }
    if let Source::HtmlFile(path) = source
        && let Ok(raw) = std::fs::read_to_string(path)
        && let Some(title) = extract_html_title(&raw)
    {
        return title;
    }
    if let Source::Directory(dir) = source
        && let Ok(raw) = std::fs::read_to_string(dir.join("index.html"))
        && let Some(title) = extract_html_title(&raw)
    {
        return title;
    }
    prettify_id(id)
}

/// Every dashboard under `root`, by `order` then id. A folder wins over a file of the same id,
/// and `<id>.json` over `<id>.html`.
pub fn discover_all(root: &Path) -> Vec<Dashboard> {
    let Ok(entries) = std::fs::read_dir(root) else {
        return Vec::new();
    };
    let mut by_id: BTreeMap<String, Dashboard> = BTreeMap::new();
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
                Dashboard {
                    id,
                    source: Source::Directory(path),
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
                Dashboard {
                    id,
                    source: Source::JsonFile(path),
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
                Dashboard {
                    id,
                    source: Source::HtmlFile(path),
                    manifest: Manifest {
                        kind: Some("html".to_string()),
                        ..Manifest::default()
                    },
                    updated_at,
                },
            );
        }
    }
    let mut list: Vec<Dashboard> = by_id.into_values().collect();
    list.sort_by(|a, b| {
        let ord_a = a.manifest.order.unwrap_or(1000);
        let ord_b = b.manifest.order.unwrap_or(1000);
        ord_a.cmp(&ord_b).then_with(|| a.id.cmp(&b.id))
    });
    list
}

/// The dashboard with this id under `root`.
pub fn find_one(root: &Path, id: &str) -> Option<Dashboard> {
    discover_all(root).into_iter().find(|d| d.id == id)
}

/// The `Content-Type` an asset is served with, by its extension.
pub fn content_type_for(path: &Path) -> &'static str {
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
