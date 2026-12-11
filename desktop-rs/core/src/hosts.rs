//! The Hosts this desktop has connected to, so one can switch between them.
//! Kept in settings under `connection/hosts`, most recently used first, as
//! `[{"url": …, "name": …, "server_id": …}]`. Device tokens stay in the
//! keyring (per Host URL); none is ever written here.

use serde_json::{Value, json};

use crate::settings::{Settings, normalized_base_url};

pub const KEY: &str = "connection/hosts";
/// The most kept; the least recently used goes first.
pub const MAX: usize = 20;

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SavedHost {
    pub url: String,
    /// The Host's own name from `/server-info`; empty until it answered.
    pub name: String,
    /// The Host's `server_id` from `/server-info`; empty until it answered.
    pub server_id: String,
    /// `"managed"` when managed by an Organization, else `""` / `"self_hosted"`.
    pub host_mode: String,
    /// Organization name when `host_mode == "managed"` (empty for self-hosted).
    pub org_name: String,
}

impl SavedHost {
    pub fn is_managed(&self) -> bool {
        self.host_mode.eq_ignore_ascii_case("managed")
    }
    /// What a row shows: the Host's name, else its address.
    pub fn label(&self) -> String {
        if !self.name.is_empty() {
            return self.name.clone();
        }
        url::Url::parse(&self.url)
            .ok()
            .and_then(|u| u.host_str().map(|h| match u.port() {
                Some(port) => format!("{h}:{port}"),
                None => h.to_owned(),
            }))
            .unwrap_or_else(|| self.url.clone())
    }
}

/// The saved Hosts, most recent first; unreadable or repeated rows are left out.
pub fn list(settings: &Settings) -> Vec<SavedHost> {
    let mut hosts: Vec<SavedHost> = Vec::new();
    for item in settings.get(KEY).and_then(Value::as_array).into_iter().flatten() {
        let Some(raw) = item.get("url").and_then(Value::as_str).filter(|u| !u.trim().is_empty()) else { continue };
        let url = normalized_base_url(raw);
        if hosts.iter().any(|h| h.url == url) {
            continue;
        }
        let text = |key: &str| item.get(key).and_then(Value::as_str).unwrap_or("").trim().to_owned();
        hosts.push(SavedHost {
            url,
            name: text("name"),
            server_id: text("server_id"),
            host_mode: text("host_mode"),
            org_name: text("org_name"),
        });
    }
    hosts
}

fn store(settings: &mut Settings, hosts: &[SavedHost]) {
    let rows: Vec<Value> = hosts
        .iter()
        .map(|h| {
            let mut obj = serde_json::Map::new();
            obj.insert("url".into(), json!(h.url));
            obj.insert("name".into(), json!(h.name));
            if !h.server_id.is_empty() {
                obj.insert("server_id".into(), json!(h.server_id));
            }
            if h.is_managed() {
                obj.insert("host_mode".into(), json!("managed"));
            }
            if !h.org_name.is_empty() {
                obj.insert("org_name".into(), json!(h.org_name));
            }
            Value::Object(obj)
        })
        .collect();
    settings.set(KEY, Value::Array(rows));
}

/// A Host that answered: it moves to the front under `name` (an empty name
/// keeps the one saved before). Nothing is written when nothing changed.
pub fn remember(settings: &mut Settings, url: &str, name: &str) {
    if url.trim().is_empty() {
        return;
    }
    let url = normalized_base_url(url);
    let before = list(settings);
    let mut rest = before.clone();
    let old = rest.iter().position(|h| h.url == url).map(|i| rest.remove(i));
    let server_id = old.as_ref().map(|h| h.server_id.clone()).unwrap_or_default();
    let host_mode = old.as_ref().map(|h| h.host_mode.clone()).unwrap_or_default();
    let org_name = old.as_ref().map(|h| h.org_name.clone()).unwrap_or_default();
    let name = match name.trim() {
        "" => old.map(|h| h.name).unwrap_or_default(),
        name => name.to_owned(),
    };
    let mut next = vec![SavedHost { url, name, server_id, host_mode, org_name }];
    next.extend(rest);
    next.truncate(MAX);
    if next != before {
        store(settings, &next);
    }
}

/// Remembers a Host along with its `host_mode` (`"managed"` or `"self_hosted"`)
/// and optional `org_name`.
pub fn remember_with_mode(
    settings: &mut Settings,
    url: &str,
    name: &str,
    host_mode: &str,
    org_name: &str,
) {
    remember(settings, url, name);
    set_mode(settings, url, host_mode, org_name);
}

/// Updates a saved Host's `host_mode` and `org_name` in place without
/// reordering the list.
pub fn set_mode(settings: &mut Settings, url: &str, host_mode: &str, org_name: &str) {
    let url = normalized_base_url(url);
    let mut hosts = list(settings);
    let Some(host) = hosts.iter_mut().find(|h| h.url == url) else { return };
    let before = host.clone();
    let norm_mode = if host_mode.trim().eq_ignore_ascii_case("managed") {
        "managed".to_owned()
    } else {
        String::new()
    };
    host.host_mode = norm_mode;
    if host.is_managed() {
        if !org_name.trim().is_empty() {
            host.org_name = org_name.trim().to_owned();
        }
    } else {
        host.org_name.clear();
    }
    if *host != before {
        store(settings, &hosts);
    }
}

/// A saved Host's name and `server_id` as it answered, in its place (the
/// order is the user's switching, which reading it does not change). An
/// empty value keeps the saved one; a Host not in the list is not added.
pub fn set_identity(settings: &mut Settings, url: &str, name: &str, server_id: &str) {
    let url = normalized_base_url(url);
    let mut hosts = list(settings);
    let Some(host) = hosts.iter_mut().find(|h| h.url == url) else { return };
    let before = host.clone();
    if !name.trim().is_empty() {
        host.name = name.trim().to_owned();
    }
    if !server_id.trim().is_empty() {
        host.server_id = server_id.trim().to_owned();
    }
    if *host != before {
        store(settings, &hosts);
    }
}

/// Leaves `url` out of the list (its device token stays in the keyring).
pub fn forget(settings: &mut Settings, url: &str) {
    let url = normalized_base_url(url);
    let mut hosts = list(settings);
    let count = hosts.len();
    hosts.retain(|h| h.url != url);
    if hosts.len() != count {
        store(settings, &hosts);
    }
}
