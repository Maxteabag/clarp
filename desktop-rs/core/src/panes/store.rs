use serde_json::Value;

use crate::json::Object;
use super::{WriteRequest, WriteResult, text};

/// Where the workspace collection lives. Writes are compare-and-swap: a
/// writer that lost the lock, or saw a collection it did not expect, keeps
/// its layout in its own recovery slot and never overwrites a newer one.
pub trait WorkspaceStore: Send + Sync {
    fn read_collection(&self) -> String;
    fn write(&self, request: &WriteRequest) -> WriteResult;
}


/// A JSON file store: `{"collectionV1": "..."}` guarded by an exclusive lock
/// file and replaced atomically. Each window's recovery copy is its own file
/// under `<path>.recovery/`, so it is kept even when the lock is taken.
pub struct FileWorkspaceStore {
    path: std::path::PathBuf,
}

impl FileWorkspaceStore {
    pub fn new(path: impl Into<std::path::PathBuf>) -> Self {
        Self { path: path.into() }
    }

    fn lock_path(&self) -> std::path::PathBuf {
        let mut name = self.path.clone().into_os_string();
        name.push(".workspace-save.lock");
        name.into()
    }

    fn load(&self) -> Object {
        std::fs::read_to_string(&self.path)
            .ok()
            .and_then(|text| serde_json::from_str::<Value>(&text).ok())
            .and_then(|value| value.as_object().cloned())
            .unwrap_or_default()
    }

    fn save(&self, document: &Object) -> std::io::Result<()> {
        if let Some(parent) = self.path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let mut temporary = self.path.clone().into_os_string();
        temporary.push(".tmp");
        std::fs::write(&temporary, Value::Object(document.clone()).to_string())?;
        std::fs::rename(&temporary, &self.path)
    }

    fn recovery_dir(&self) -> std::path::PathBuf {
        let mut name = self.path.clone().into_os_string();
        name.push(".recovery");
        name.into()
    }

    fn recovery_path(&self, id: &str) -> std::path::PathBuf {
        // Ids are UUIDs; anything else cannot name a path outside the dir.
        let safe: String = id.chars().filter(|c| c.is_ascii_alphanumeric() || *c == '-').collect();
        self.recovery_dir().join(format!("{safe}.json"))
    }

    /// Recovery copies by window id, for tests and a future restore action.
    pub fn recovery(&self) -> Object {
        let Ok(entries) = std::fs::read_dir(self.recovery_dir()) else { return Object::new() };
        entries
            .filter_map(Result::ok)
            .filter_map(|entry| {
                let path = entry.path();
                let id = path.file_stem()?.to_string_lossy().into_owned();
                Some((id, Value::from(std::fs::read_to_string(&path).ok()?)))
            })
            .collect()
    }

    /// Replace the collection directly (another writer, in tests).
    pub fn set_collection(&self, encoded: &str) -> std::io::Result<()> {
        let mut document = self.load();
        document.insert("collectionV1".into(), Value::from(encoded));
        self.save(&document)
    }
}

struct LockGuard(std::path::PathBuf);

impl Drop for LockGuard {
    fn drop(&mut self) {
        if let Err(error) = std::fs::remove_file(&self.0) {
            eprintln!("workspace store: could not release lock {}: {error}", self.0.display());
        }
    }
}

impl WorkspaceStore for FileWorkspaceStore {
    fn read_collection(&self) -> String {
        text(self.load().get("collectionV1"))
    }

    fn write(&self, request: &WriteRequest) -> WriteResult {
        let mut result = WriteResult { encoded: request.encoded.clone(), ..WriteResult::default() };
        if let Some(parent) = self.path.parent()
            && let Err(error) = std::fs::create_dir_all(parent) {
                eprintln!("workspace store: {error}");
                result.settings_error = true;
                return result;
            }
        let lock = std::fs::OpenOptions::new().write(true).create_new(true).open(self.lock_path());
        let _guard = lock.is_ok().then(|| LockGuard(self.lock_path()));
        let mut document = self.load();
        let latest = text(document.get("collectionV1"));
        if lock.is_err() || (!request.force && latest != request.expected_collection) {
            // Preserve the unsaved window independently; never overwrite a
            // newer writer.
            result.conflict = true;
            result.latest = latest.clone();
            let path = self.recovery_path(&request.recovery_id);
            let saved = std::fs::create_dir_all(self.recovery_dir()).and_then(|()| std::fs::write(&path, &request.encoded));
            if let Err(error) = saved {
                eprintln!("workspace store: could not save recovery {}: {error}", path.display());
                result.settings_error = true;
            }
            return result;
        }
        document.insert("collectionV1".into(), Value::from(request.encoded.as_str()));
        match self.save(&document) {
            Ok(()) => {
                result.saved_collection = true;
                let recovery = self.recovery_path(&request.recovery_id);
                if recovery.exists()
                    && let Err(error) = std::fs::remove_file(&recovery) {
                        eprintln!("workspace store: could not drop recovery {}: {error}", recovery.display());
                    }
            }
            Err(error) => {
                eprintln!("workspace store: could not save layout: {error}");
                result.settings_error = true;
            }
        }
        result
    }
}
