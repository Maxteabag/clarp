//! Persisted per-video playback checkpoints (`video_id -> { position, duration, updated_ms }`).
//!
//! Keeps each video's last playback position across embedded/fullscreen transitions,
//! screen switches, and app restarts. Positions within the first second or the final
//! 1.5 seconds of a video are cleared so finished or barely-started clips reopen at 0:00.

use std::collections::HashMap;
use std::path::{Path, PathBuf};

use serde_json::{Map, Value, json};

/// Minimum playback position (seconds) worth resuming from.
pub const MIN_RESUME_SECS: f64 = 1.0;
/// Distance from the end (seconds) considered finished (clears checkpoint).
pub const END_MARGIN_SECS: f64 = 1.5;
/// Maximum number of video checkpoints retained on disk (newest kept).
const MAX_ENTRIES: usize = 512;

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct VideoCheckpoint {
    pub position: f64,
    pub duration: f64,
    pub updated_ms: i64,
}

impl VideoCheckpoint {
    /// Whether this checkpoint holds a meaningful resume point (past the start
    /// and not right at the end).
    pub fn has_resume_point(&self) -> bool {
        self.position.is_finite()
            && self.position > MIN_RESUME_SECS
            && (!self.duration.is_finite()
                || self.duration <= 0.0
                || self.position < (self.duration - END_MARGIN_SECS).max(0.0))
    }

    /// Normalized progress in `0.0..=1.0`, or `0.0` when duration is unknown.
    pub fn progress(&self) -> f64 {
        if self.duration.is_finite() && self.duration > 0.0 && self.position.is_finite() && self.position > 0.0 {
            (self.position / self.duration).clamp(0.0, 1.0)
        } else {
            0.0
        }
    }
}

/// Local JSON-backed store for per-video playback positions.
#[derive(Debug, Clone, Default)]
pub struct VideoCheckpointStore {
    entries: HashMap<String, VideoCheckpoint>,
    path: Option<PathBuf>,
}

impl VideoCheckpointStore {
    pub fn in_memory() -> Self {
        Self::default()
    }

    pub fn load_or_create(path: PathBuf) -> Self {
        let mut store = Self { entries: HashMap::new(), path: Some(path) };
        store.reload();
        store
    }

    pub fn default_path() -> Option<PathBuf> {
        crate::dirs::app_config_dir().map(|dir| dir.join("video-checkpoints.json"))
    }

    pub fn path(&self) -> Option<&Path> {
        self.path.as_deref()
    }

    pub fn reload(&mut self) {
        let Some(path) = self.path.as_ref() else { return };
        let Ok(raw) = std::fs::read_to_string(path) else { return };
        let Ok(Value::Object(map)) = serde_json::from_str::<Value>(&raw) else { return };
        self.entries.clear();
        for (k, v) in map {
            let key = k.trim();
            let Some(obj) = v.as_object() else { continue };
            let Some(position) = obj.get("position").and_then(Value::as_f64) else { continue };
            let duration = obj.get("duration").and_then(Value::as_f64).unwrap_or(0.0);
            let updated_ms = obj.get("updated_ms").and_then(Value::as_i64).unwrap_or(0);
            let cp = VideoCheckpoint { position, duration, updated_ms };
            if !key.is_empty() && cp.has_resume_point() {
                self.entries.insert(key.to_owned(), cp);
            }
        }
    }

    pub fn get(&self, key: &str) -> Option<VideoCheckpoint> {
        let key = key.trim();
        if key.is_empty() {
            return None;
        }
        self.entries.get(key).copied()
    }

    /// Returns the saved resume position in seconds if it is a meaningful resume point.
    pub fn resume_position(&self, key: &str) -> Option<f64> {
        self.get(key).filter(VideoCheckpoint::has_resume_point).map(|cp| cp.position)
    }

    /// Updates or clears the checkpoint for `key` in memory. Returns `true` if
    /// the stored state changed. Call [`persist`](Self::persist) to flush to disk.
    pub fn record(&mut self, key: &str, position: f64, duration: f64, now_ms: i64) -> bool {
        let key = key.trim();
        if key.is_empty() || !position.is_finite() || position < 0.0 {
            return false;
        }
        let duration = if duration.is_finite() && duration > 0.0 { duration } else { 0.0 };
        let candidate = VideoCheckpoint { position, duration, updated_ms: now_ms };
        if !candidate.has_resume_point() {
            return self.entries.remove(key).is_some();
        }
        if let Some(existing) = self.entries.get(key)
            && (existing.position - candidate.position).abs() < 0.25
            && (existing.duration - candidate.duration).abs() < 0.25
        {
            return false;
        }
        self.entries.insert(key.to_owned(), candidate);
        self.prune_excess();
        true
    }

    /// Clears any saved checkpoint for `key`. Returns `true` if an entry was removed.
    pub fn clear(&mut self, key: &str) -> bool {
        let key = key.trim();
        if key.is_empty() {
            return false;
        }
        self.entries.remove(key).is_some()
    }

    /// Writes the current checkpoints atomically to disk when file-backed.
    pub fn persist(&self) {
        let Some(path) = self.path.as_ref() else { return };
        if let Some(parent) = path.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        let mut map = Map::with_capacity(self.entries.len());
        for (key, cp) in &self.entries {
            map.insert(
                key.clone(),
                json!({
                    "position": cp.position,
                    "duration": cp.duration,
                    "updated_ms": cp.updated_ms,
                }),
            );
        }
        if let Ok(bytes) = serde_json::to_vec(&Value::Object(map)) {
            let tmp = path.with_extension("json.tmp");
            if std::fs::write(&tmp, &bytes).is_ok() {
                let _ = std::fs::rename(&tmp, path);
            } else {
                let _ = std::fs::write(path, &bytes);
            }
        }
    }

    fn prune_excess(&mut self) {
        if self.entries.len() <= MAX_ENTRIES {
            return;
        }
        let mut by_age: Vec<(String, i64)> = self.entries.iter().map(|(k, v)| (k.clone(), v.updated_ms)).collect();
        by_age.sort_by_key(|(_, ts)| *ts);
        let remove = self.entries.len().saturating_sub(MAX_ENTRIES);
        for (key, _) in by_age.into_iter().take(remove) {
            self.entries.remove(&key);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn records_resumes_and_clears_near_start_or_end() {
        let mut store = VideoCheckpointStore::in_memory();
        assert_eq!(store.resume_position("media:v1"), None);

        // Within first second: not stored.
        assert!(!store.record("media:v1", 0.5, 60.0, 1000));
        assert_eq!(store.resume_position("media:v1"), None);

        // Mid-video: stored and returned.
        assert!(store.record("media:v1", 18.4, 60.0, 2000));
        assert_eq!(store.resume_position("media:v1"), Some(18.4));

        // Near end (within 1.5 s): clears checkpoint so replay starts at 0:00.
        assert!(store.record("media:v1", 59.0, 60.0, 3000));
        assert_eq!(store.resume_position("media:v1"), None);
    }

    #[test]
    fn keeps_separate_positions_per_video_across_restarts() {
        let dir = std::env::temp_dir().join(format!("clarp-video-cp-test-{}", std::process::id()));
        let path = dir.join("video-checkpoints.json");
        let _ = std::fs::remove_dir_all(&dir);

        {
            let mut store = VideoCheckpointStore::load_or_create(path.clone());
            assert!(store.record("media:alpha", 12.5, 90.0, 1000));
            assert!(store.record("artifact:beta", 42.0, 120.0, 2000));
            store.persist();
        }

        let reloaded = VideoCheckpointStore::load_or_create(path);
        assert_eq!(reloaded.resume_position("media:alpha"), Some(12.5));
        assert_eq!(reloaded.resume_position("artifact:beta"), Some(42.0));
        assert_eq!(reloaded.resume_position("media:unknown"), None);

        let _ = std::fs::remove_dir_all(&dir);
    }
}
