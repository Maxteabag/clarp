//! Durable transcript rows kept between runs (C++ `TranscriptCache`), so a
//! chat opens with its history before the Host answers. One file per Host
//! and session, named by digest; the envelope names both, so a file never
//! restores into another Host's chat. Every entry is refetched when missing,
//! so writes are an atomic replace, not a synced save.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use serde_json::Value;
use sha2::{Digest, Sha256};

use crate::conversation::CacheData;
use crate::json::Object;
use crate::protocol::Message;

static TEMP_SEQ: AtomicU64 = AtomicU64::new(0);

fn next_temp_suffix(kind: &str) -> String {
    let seq = TEMP_SEQ.fetch_add(1, Ordering::Relaxed);
    format!("{kind}.tmp.{}.{seq}", std::process::id())
}

pub const MAX_CACHE_BYTES: u64 = 8 * 1024 * 1024;
pub const SAVE_DELAY_MS: u64 = 250;

#[derive(Debug, Clone)]
pub struct TranscriptCache {
    root: PathBuf,
}

impl TranscriptCache {
    pub fn new(root: impl Into<PathBuf>) -> Self {
        Self { root: root.into() }
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    fn path_for(&self, base_url: &str, session: &str) -> PathBuf {
        let digest: String = Sha256::digest(format!("{base_url}\0{session}").as_bytes()).iter().map(|b| format!("{b:02x}")).collect();
        self.root.join(format!("{digest}.json"))
    }

    /// The saved snapshot, or empty when there is none that fits.
    pub fn load(&self, base_url: &str, session: &str) -> Object {
        if base_url.is_empty() || session.is_empty() {
            return Object::new();
        }
        let path = self.path_for(base_url, session);
        let size = std::fs::metadata(&path).map(|m| m.len()).unwrap_or(0);
        if size == 0 || size > MAX_CACHE_BYTES {
            return Object::new();
        }
        let Ok(Value::Object(envelope)) = std::fs::read(&path).map_err(|_| ()).and_then(|b| serde_json::from_slice(&b).map_err(|_| ())) else {
            return Object::new();
        };
        let matches = envelope.get("schema").and_then(Value::as_i64) == Some(1)
            && envelope.get("base_url").and_then(Value::as_str) == Some(base_url)
            && envelope.get("session").and_then(Value::as_str) == Some(session);
        if !matches {
            return Object::new();
        }
        envelope.get("snapshot").and_then(Value::as_object).cloned().unwrap_or_default()
    }

    /// Every chat cached for `base_url`, as (session, snapshot), by
    /// session; none when nothing was cached yet.
    pub fn all(&self, base_url: &str) -> Result<Vec<(String, Object)>, String> {
        let entries = match std::fs::read_dir(&self.root) {
            Ok(entries) => entries,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
            Err(error) => return Err(format!("{}: {error}", self.root.display())),
        };
        let mut chats = Vec::new();
        for entry in entries {
            let path = entry.map_err(|e| format!("{}: {e}", self.root.display()))?.path();
            if path.extension().is_none_or(|e| e != "json") || std::fs::metadata(&path).map_or(0, |m| m.len()) > MAX_CACHE_BYTES {
                continue;
            }
            let Ok(Value::Object(envelope)) = std::fs::read(&path).map_err(|_| ()).and_then(|b| serde_json::from_slice(&b).map_err(|_| ())) else {
                continue;
            };
            let session = envelope.get("session").and_then(Value::as_str).unwrap_or_default();
            if envelope.get("schema").and_then(Value::as_i64) != Some(1) || envelope.get("base_url").and_then(Value::as_str) != Some(base_url) || session.is_empty() {
                continue;
            }
            if let Some(snapshot) = envelope.get("snapshot").and_then(Value::as_object) {
                chats.push((session.to_owned(), snapshot.clone()));
            }
        }
        chats.sort_by(|a, b| a.0.cmp(&b.0));
        Ok(chats)
    }

    pub fn save(&self, base_url: &str, session: &str, snapshot: &Object) -> Result<(), String> {
        if base_url.is_empty() || session.is_empty() || snapshot.is_empty() {
            return Err("nothing to cache".into());
        }
        std::fs::create_dir_all(&self.root).map_err(|e| format!("{}: {e}", self.root.display()))?;
        let mut bytes = Vec::with_capacity(256);
        bytes.extend_from_slice(br#"{"schema":1,"base_url":"#);
        serde_json::to_writer(&mut bytes, base_url).map_err(|e| e.to_string())?;
        bytes.extend_from_slice(br#","session":"#);
        serde_json::to_writer(&mut bytes, session).map_err(|e| e.to_string())?;
        bytes.extend_from_slice(br#","snapshot":"#);
        serde_json::to_writer(&mut bytes, snapshot).map_err(|e| e.to_string())?;
        bytes.push(b'}');
        if bytes.len() as u64 > MAX_CACHE_BYTES {
            return Err("transcript too large to cache".into());
        }
        let path = self.path_for(base_url, session);
        self.write_atomic(&path, "json", &bytes)
    }

    /// Streams durable [`CacheData`] directly into JSON bytes without
    /// constructing an intermediate `serde_json::Value` tree per message.
    pub fn save_cache_data(&self, base_url: &str, session: &str, data: &CacheData) -> Result<(), String> {
        if base_url.is_empty() || session.is_empty() {
            return Err("nothing to cache".into());
        }
        std::fs::create_dir_all(&self.root).map_err(|e| format!("{}: {e}", self.root.display()))?;
        let mut bytes = Vec::with_capacity(data.turns.len().saturating_mul(256) + 256);
        bytes.extend_from_slice(br#"{"schema":1,"base_url":"#);
        serde_json::to_writer(&mut bytes, base_url).map_err(|e| e.to_string())?;
        bytes.extend_from_slice(br#","session":"#);
        serde_json::to_writer(&mut bytes, session).map_err(|e| e.to_string())?;
        bytes.extend_from_slice(br#","snapshot":{"conversation_id":"#);
        serde_json::to_writer(&mut bytes, &data.conversation_id).map_err(|e| e.to_string())?;
        bytes.extend_from_slice(br#","turns":["#);
        for (i, message) in data.turns.iter().enumerate() {
            if i > 0 {
                bytes.push(b',');
            }
            write_message_json(&mut bytes, message)?;
        }
        bytes.extend_from_slice(br#"],"latest_revision":"#);
        serde_json::to_writer(&mut bytes, &data.latest_revision).map_err(|e| e.to_string())?;
        bytes.extend_from_slice(br#","has_more":"#);
        bytes.extend_from_slice(if data.has_more { b"true" } else { b"false" });
        if let Some(echo) = &data.coordination {
            bytes.extend_from_slice(br#","coordination":"#);
            serde_json::to_writer(&mut bytes, echo).map_err(|e| e.to_string())?;
            if let Some(after) = &data.hidden_after {
                bytes.extend_from_slice(br#","hidden_after":"#);
                serde_json::to_writer(&mut bytes, after).map_err(|e| e.to_string())?;
            }
        }
        bytes.extend_from_slice(b"}}");
        if bytes.len() as u64 > MAX_CACHE_BYTES {
            return Err("transcript too large to cache".into());
        }
        let path = self.path_for(base_url, session);
        self.write_atomic(&path, "json", &bytes)
    }

    fn write_atomic(&self, path: &Path, kind: &str, bytes: &[u8]) -> Result<(), String> {
        #[cfg(unix)]
        use std::os::unix::fs::PermissionsExt;
        let temporary = path.with_extension(next_temp_suffix(kind));
        let written = std::fs::write(&temporary, bytes);
        #[cfg(unix)]
        let written = written.and_then(|()| std::fs::set_permissions(&temporary, std::fs::Permissions::from_mode(0o600)));
        let written = written.and_then(|()| std::fs::rename(&temporary, path));
        if let Err(error) = written {
            if let Err(cleanup) = std::fs::remove_file(&temporary)
                && cleanup.kind() != std::io::ErrorKind::NotFound
            {
                return Err(format!("{}: {error}; and {cleanup}", path.display()));
            }
            return Err(format!("{}: {error}", path.display()));
        }
        Ok(())
    }

    /// Removes everything cached for `base_url`: every chat and its agent
    /// list. Forgetting a Host's sign-in leaves none of its words on disk.
    pub fn forget_host(&self, base_url: &str) {
        let sessions = self.all(base_url).unwrap_or_else(|error| {
            eprintln!("TranscriptCache: could not list {base_url}: {error}");
            Vec::new()
        });
        for (session, _) in sessions {
            self.remove(base_url, &session);
        }
        let roster = self.roster_path_for(base_url);
        if let Err(error) = std::fs::remove_file(&roster)
            && error.kind() != std::io::ErrorKind::NotFound
        {
            eprintln!("TranscriptCache: could not remove {}: {error}", roster.display());
        }
    }

    pub fn remove(&self, base_url: &str, session: &str) {
        let path = self.path_for(base_url, session);
        if let Err(error) = std::fs::remove_file(&path)
            && error.kind() != std::io::ErrorKind::NotFound
        {
            eprintln!("TranscriptCache: could not remove {}: {error}", path.display());
        }
    }

    fn roster_path_for(&self, base_url: &str) -> PathBuf {
        let digest: String = Sha256::digest(format!("{base_url}\0__roster__").as_bytes()).iter().map(|b| format!("{b:02x}")).collect();
        self.root.join(format!("roster-{digest}.roster"))
    }

    /// The last `/agents/snapshot` cached for `base_url`, so the agent list
    /// and open panes appear on Frame 1 before the Host answers.
    pub fn load_roster(&self, base_url: &str) -> Object {
        if base_url.is_empty() {
            return Object::new();
        }
        let path = self.roster_path_for(base_url);
        let size = std::fs::metadata(&path).map(|m| m.len()).unwrap_or(0);
        if size == 0 || size > MAX_CACHE_BYTES {
            return Object::new();
        }
        let Ok(Value::Object(envelope)) = std::fs::read(&path).map_err(|_| ()).and_then(|b| serde_json::from_slice(&b).map_err(|_| ())) else {
            return Object::new();
        };
        let matches = envelope.get("schema").and_then(Value::as_i64) == Some(1)
            && envelope.get("base_url").and_then(Value::as_str) == Some(base_url);
        if !matches {
            return Object::new();
        }
        envelope.get("snapshot").and_then(Value::as_object).cloned().unwrap_or_default()
    }

    pub fn save_roster(&self, base_url: &str, snapshot: &Object) -> Result<(), String> {
        if base_url.is_empty() || snapshot.is_empty() {
            return Err("nothing to cache".into());
        }
        std::fs::create_dir_all(&self.root).map_err(|e| format!("{}: {e}", self.root.display()))?;
        let mut bytes = Vec::with_capacity(256);
        bytes.extend_from_slice(br#"{"schema":1,"base_url":"#);
        serde_json::to_writer(&mut bytes, base_url).map_err(|e| e.to_string())?;
        bytes.extend_from_slice(br#","snapshot":"#);
        serde_json::to_writer(&mut bytes, snapshot).map_err(|e| e.to_string())?;
        bytes.push(b'}');
        if bytes.len() as u64 > MAX_CACHE_BYTES {
            return Err("roster snapshot too large to cache".into());
        }
        let path = self.roster_path_for(base_url);
        self.write_atomic(&path, "roster", &bytes)
    }
}

fn write_message_json(bytes: &mut Vec<u8>, m: &Message) -> Result<(), String> {
    fn str_field(bytes: &mut Vec<u8>, prefix: &[u8], value: &str) -> Result<(), String> {
        bytes.extend_from_slice(prefix);
        serde_json::to_writer(bytes, value).map_err(|e| e.to_string())
    }
    str_field(bytes, br#"{"id":"#, &m.id)?;
    str_field(bytes, br#","role":"#, &m.role)?;
    str_field(bytes, br#","text":"#, &m.text)?;
    str_field(bytes, br#","timestamp":"#, &m.timestamp)?;
    bytes.extend_from_slice(br#","revision":"#);
    serde_json::to_writer(&mut *bytes, &m.revision).map_err(|e| e.to_string())?;
    str_field(bytes, br#","kind":"#, &m.kind)?;
    str_field(bytes, br#","tool_name":"#, &m.tool_name)?;
    str_field(bytes, br#","origin":"#, &m.origin)?;
    str_field(bytes, br#","sender_name":"#, &m.sender_name)?;
    str_field(bytes, br#","sender_agent_id":"#, &m.sender_agent_id)?;
    str_field(bytes, br#","sender_session":"#, &m.sender_session)?;
    str_field(bytes, br#","reply_to_agent_id":"#, &m.reply_to_agent_id)?;
    str_field(bytes, br#","reply_to_name":"#, &m.reply_to_name)?;
    str_field(bytes, br#","reply_to_session":"#, &m.reply_to_session)?;
    str_field(bytes, br#","delivery":"#, &m.delivery)?;
    str_field(bytes, br#","trace_id":"#, &m.trace_id)?;
    str_field(bytes, br#","category":"#, &m.category)?;
    bytes.extend_from_slice(br#","automated":"#);
    bytes.extend_from_slice(if m.automated { b"true" } else { b"false" });
    bytes.extend_from_slice(br#","activity_count":"#);
    serde_json::to_writer(&mut *bytes, &m.activity_count).map_err(|e| e.to_string())?;
    str_field(bytes, br#","failure_kind":"#, &m.failure_kind)?;
    bytes.extend_from_slice(br#","tool_details_available":"#);
    bytes.extend_from_slice(if m.tool_details_available { b"true" } else { b"false" });
    bytes.extend_from_slice(br#","delivery_failed":"#);
    bytes.extend_from_slice(if m.delivery_failed { b"true" } else { b"false" });
    bytes.extend_from_slice(br#","tools":"#);
    serde_json::to_writer(&mut *bytes, &m.tools).map_err(|e| e.to_string())?;
    bytes.extend_from_slice(br#","display_cells":"#);
    serde_json::to_writer(&mut *bytes, &m.display_cells).map_err(|e| e.to_string())?;
    bytes.extend_from_slice(br#","hidden_before":"#);
    serde_json::to_writer(&mut *bytes, &m.hidden_before).map_err(|e| e.to_string())?;
    str_field(bytes, br#","view":"#, &m.view)?;
    bytes.extend_from_slice(br#","session_rows":"#);
    serde_json::to_writer(&mut *bytes, &m.session_rows).map_err(|e| e.to_string())?;
    bytes.push(b'}');
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::conversation::{Conversation, LoadKind};
    use serde_json::json;

    #[test]
    fn save_cache_data_matches_cache_snapshot_structurally() {
        let mut conversation = Conversation::new();
        conversation.open_session("rachel");
        let log = json!({
            "conversation_id": "c-1",
            "latest_revision": 7,
            "has_more": true,
            "coordination": {"hidden": true, "source": "host", "visibility": "hide"},
            "hidden_after": {"count": 2},
            "turns": [
                {
                    "id": "m-1",
                    "role": "user",
                    "text": "hello \"world\"",
                    "timestamp": "2026-11-25T10:02:03.000Z",
                    "revision": 3,
                    "view": "conversation"
                },
                {
                    "id": "m-2",
                    "role": "assistant",
                    "text": "hi there",
                    "timestamp": "2026-11-25T10:02:04.000Z",
                    "revision": 7,
                    "view": "conversation",
                    "session_rows": 2,
                    "tools": [{"id": "t1", "name": "Read"}],
                    "display_cells": [{"id": "c1", "kind": "subagents"}],
                    "hidden_before": {"count": 1}
                }
            ]
        });
        conversation.apply_log(log.as_object().unwrap(), LoadKind::Tail);
        let dir = std::env::temp_dir().join(format!("clarp-tc-parity-{}", std::process::id()));
        let cache = TranscriptCache::new(&dir);
        let expected = conversation.cache_snapshot();
        cache.save_cache_data("http://127.0.0.1:7682", "rachel", &conversation.cache_data()).unwrap();
        let loaded = cache.load("http://127.0.0.1:7682", "rachel");
        assert_eq!(loaded, expected);
        let _ = std::fs::remove_dir_all(&dir);
    }
}

