//! The Host user's MCP catalog and the private subset handed to a Claude turn.

use std::collections::HashMap;
use std::fs::{self, OpenOptions};
use std::os::unix::fs::OpenOptionsExt as _;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock, PoisonError};

use clarp_actor::ShimOrder;
use serde_json::{Map, Value, json};

use crate::fleet::Told;
use crate::owner::FileStamp;

const CATALOG_CACHE_MAX: usize = 8;

type CatalogCache = HashMap<PathBuf, (FileStamp, Arc<Map<String, Value>>)>;

fn catalog_cache() -> &'static Mutex<CatalogCache> {
    static CACHE: OnceLock<Mutex<CatalogCache>> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(HashMap::new()))
}

fn empty_catalog() -> Arc<Map<String, Value>> {
    static EMPTY: OnceLock<Arc<Map<String, Value>>> = OnceLock::new();
    Arc::clone(EMPTY.get_or_init(|| Arc::new(Map::new())))
}

fn catalog() -> Arc<Map<String, Value>> {
    let file = crate::config::home().join(".claude.json");
    let stamp = FileStamp::cacheable(&file);
    if let Some(stamp) = stamp {
        let cache = catalog_cache()
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if let Some((kept, servers)) = cache.get(&file)
            && *kept == stamp
        {
            return Arc::clone(servers);
        }
    }
    let Some(Value::Object(mut settings)) = fs::read(&file)
        .ok()
        .and_then(|bytes| serde_json::from_slice(&bytes).ok())
    else {
        return empty_catalog();
    };
    let servers = match settings.remove("mcpServers") {
        Some(Value::Object(servers)) => Arc::new(servers),
        _ => empty_catalog(),
    };
    if let Some(stamp) = stamp
        && FileStamp::cacheable(&file) == Some(stamp)
    {
        let mut cache = catalog_cache()
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if cache.len() >= CATALOG_CACHE_MAX && !cache.contains_key(&file) {
            cache.clear();
        }
        cache.insert(file, (stamp, Arc::clone(&servers)));
    }
    servers
}

/// Safe, redacted metadata for a personal MCP server configured on this Host.
/// Never includes secret headers, environment variable values, URLs, commands, or args.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct PersonalMcpMeta {
    pub id: String,
    pub transport: String,
    pub auth_mode: String,
}

/// Reads safe metadata for local personal MCP servers from `<home>/.claude.json` without
/// exposing any secret headers, tokens, env vars, URLs, or local filesystem paths.
pub(crate) fn loaded_personal_metadata(home: &Path) -> Vec<PersonalMcpMeta> {
    let file = home.join(".claude.json");
    let Some(Value::Object(mut settings)) = fs::read(&file)
        .ok()
        .and_then(|bytes| serde_json::from_slice(&bytes).ok())
    else {
        return Vec::new();
    };
    let Some(Value::Object(servers)) = settings.remove("mcpServers") else {
        return Vec::new();
    };
    let mut out = Vec::with_capacity(servers.len());
    for (id, entry) in servers {
        let Some(obj) = entry.as_object() else {
            continue;
        };
        let raw_type = obj
            .get("type")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .trim()
            .to_ascii_lowercase();
        let transport = match raw_type.as_str() {
            "sse" => "sse".to_string(),
            "http" | "streamable_http" | "streamable-http" => "streamable_http".to_string(),
            "stdio" => "stdio".to_string(),
            _ if obj.get("url").and_then(Value::as_str).is_some() => "streamable_http".to_string(),
            _ => "stdio".to_string(),
        };
        let headers_obj = obj.get("headers").and_then(Value::as_object);
        let has_bearer = headers_obj.is_some_and(|h| {
            h.keys()
                .any(|k| k.eq_ignore_ascii_case("authorization"))
        });
        let has_headers = headers_obj.is_some_and(|h| !h.is_empty());
        let has_env = obj
            .get("env")
            .and_then(Value::as_object)
            .is_some_and(|e| !e.is_empty());
        let auth_mode = if has_bearer {
            "bearer"
        } else if has_headers {
            "headers"
        } else if has_env {
            "env"
        } else {
            "none"
        }
        .to_string();
        out.push(PersonalMcpMeta {
            id,
            transport,
            auth_mode,
        });
    }
    out.sort_by(|a, b| a.id.cmp(&b.id));
    out
}

pub(crate) fn available() -> Vec<String> {
    names(&catalog())
}

fn names(catalog: &Map<String, Value>) -> Vec<String> {
    let mut names: Vec<_> = catalog.keys().cloned().collect();
    names.sort_unstable();
    names
}

pub(crate) fn edit(requested: &[Value]) -> (Vec<String>, Vec<String>) {
    let catalog = catalog();
    (
        clarp_kernel::mcp::edited_selection(requested, &catalog),
        names(&catalog),
    )
}

pub(crate) fn check(backend: &str, names: Option<&[String]>) -> Result<(), Told> {
    let Some(names) = names.filter(|names| !names.is_empty()) else {
        return Ok(());
    };
    let declared = clarp_backend::catalogue::declared(backend);
    let shown = &declared["shown"];
    let supports = shown["supports_mcp"].as_bool().unwrap_or_default();
    let label = shown["label"].as_str().unwrap_or(backend);
    clarp_kernel::mcp::check(names, supports, label, &catalog())
        .map_err(|(code, detail)| Told::new(400, code, detail))
}

/// This file can hold credentials from the catalog. Its path is passed to Claude, and
/// the launch thread holds it for the lifetime of the attempt.
pub(crate) struct ScopedConfig(PathBuf);

impl ScopedConfig {
    /// The file is no longer removed with this: whoever takes it removes it (a lane, when it
    /// leaves).
    pub(crate) fn keep(self) -> PathBuf {
        let this = std::mem::ManuallyDrop::new(self);
        this.0.clone()
    }
}

impl Drop for ScopedConfig {
    fn drop(&mut self) {
        if let Err(error) = fs::remove_file(&self.0)
            && error.kind() != std::io::ErrorKind::NotFound
        {
            eprintln!("scopedMcpRemoveFail: {error}");
        }
    }
}

fn scoped(input: &Path, names: &[String]) -> std::io::Result<Option<ScopedConfig>> {
    // The file is read afresh when changed: a server removed from the catalog can no longer be granted.
    let catalog = catalog();
    let chosen: Map<_, _> = names
        .iter()
        .filter_map(|name| {
            catalog
                .get(name)
                .map(|server| (name.clone(), server.clone()))
        })
        .collect();
    if chosen.is_empty() {
        return Ok(None);
    }
    let path = input.with_extension(format!("mcp-{}.json", crate::ids::hex(6)));
    let file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&path)?;
    let kept = ScopedConfig(path);
    serde_json::to_writer(file, &json!({ "mcpServers": chosen }))?;
    Ok(Some(kept))
}

/// What the MCP servers a Claude turn is given are, as the catalog defines them now: for an
/// agent held to its choice, the definitions of the servers it chose (none chosen: none);
/// otherwise the whole catalog, which Claude Code reads itself. An edited server reads as
/// another, whatever its name.
pub(crate) fn definitions(strict: bool, names: Option<&[String]>) -> Value {
    let catalog = catalog();
    if !strict {
        return Value::Object((*catalog).clone());
    }
    let Some(names) = names.filter(|names| !names.is_empty()) else {
        return Value::Null;
    };
    Value::Object(
        names
            .iter()
            .filter_map(|name| {
                catalog
                    .get(name)
                    .map(|server| (name.clone(), server.clone()))
            })
            .collect(),
    )
}

pub(crate) fn configure(
    order: &mut ShimOrder,
    strict: bool,
    names: Option<&[String]>,
) -> Option<ScopedConfig> {
    if !strict {
        order.args.retain(|arg| arg != "--strict-mcp-config");
        return None;
    }
    let names = names.filter(|names| !names.is_empty())?;
    match scoped(&order.stdin_file, names) {
        Ok(Some(kept)) => {
            order
                .args
                .extend(["--mcp-config".into(), kept.0.to_string_lossy().into_owned()]);
            Some(kept)
        }
        Ok(None) => None,
        Err(error) => {
            eprintln!("scopedMcpWriteFail: {error}");
            None
        }
    }
}
