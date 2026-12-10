//! File-backed persistence for custom [`ArtifactTypeSpec`] definitions under
//! `<data_dir>/artifact-types/<type_id>.json`.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::UNIX_EPOCH;

use clarp_artifacts::custom_types::{
    ArtifactTypeSpec, MAX_SPEC_BYTES, is_valid_slug, validate_type_spec,
};

static TMP_SEQ: AtomicU64 = AtomicU64::new(0);

/// Persisted custom artifact type record returned by the store and port layer.
#[derive(Debug, Clone, PartialEq)]
pub struct StoredArtifactType {
    pub spec: ArtifactTypeSpec,
    pub updated_at: i64,
}

/// Directory storing custom artifact type JSON specifications inside a Host's data directory.
pub(crate) fn artifact_types_root(data_dir: &Path) -> PathBuf {
    data_dir.join("artifact-types")
}

/// Lists all valid persisted custom artifact types in deterministic `type_id` order.
pub(crate) fn list(root: &Path) -> Result<Vec<StoredArtifactType>, String> {
    let entries = match std::fs::read_dir(root) {
        Ok(entries) => entries,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(err) => return Err(format!("failed reading artifact-types directory: {err}")),
    };

    let mut out = Vec::new();
    for entry in entries {
        let entry = entry.map_err(|err| format!("failed reading directory entry: {err}"))?;
        let path = entry.path();
        if path.extension().and_then(|e| e.to_str()) != Some("json") {
            continue;
        }
        let Some(stem) = path.file_stem().and_then(|s| s.to_str()) else {
            continue;
        };
        if stem.starts_with('.') || !is_valid_slug(stem) {
            continue;
        }
        match read_spec_file(&path, stem) {
            Ok(stored) => out.push(stored),
            Err(reason) => {
                eprintln!(
                    "clarp-host: skipping unreadable custom artifact type '{}': {reason}",
                    path.display()
                );
            }
        }
    }

    out.sort_by(|a, b| a.spec.type_id.cmp(&b.spec.type_id));
    Ok(out)
}

/// Loads a single persisted custom artifact type by slug (`None` when absent).
pub(crate) fn get(root: &Path, type_id: &str) -> Result<Option<StoredArtifactType>, String> {
    if !is_valid_slug(type_id) {
        return Err("invalid artifact type id".to_string());
    }
    let path = root.join(format!("{type_id}.json"));
    if !path.is_file() {
        return Ok(None);
    }
    read_spec_file(&path, type_id).map(Some)
}

/// Atomically creates or updates `<root>/<type_id>.json`.
///
/// Returns `(stored, created)` where `created` is `true` if no file existed previously.
pub(crate) fn upsert(
    root: &Path,
    spec: &ArtifactTypeSpec,
    now_ms: i64,
) -> Result<(StoredArtifactType, bool), String> {
    if !is_valid_slug(&spec.type_id) {
        return Err("invalid artifact type id".to_string());
    }
    std::fs::create_dir_all(root)
        .map_err(|err| format!("failed creating artifact-types directory: {err}"))?;

    let target = root.join(format!("{}.json", spec.type_id));
    let created = !target.exists();

    let encoded = serde_json::to_vec_pretty(spec)
        .map_err(|err| format!("failed encoding artifact type spec: {err}"))?;
    if encoded.len() > MAX_SPEC_BYTES {
        return Err("artifact type spec exceeds size limit".to_string());
    }

    let seq = TMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let tmp = root.join(format!(".{}.{}.{}.tmp", spec.type_id, std::process::id(), seq));
    if let Err(err) = std::fs::write(&tmp, &encoded) {
        let _ = std::fs::remove_file(&tmp);
        return Err(format!("failed writing artifact type temp file: {err}"));
    }
    if let Err(err) = std::fs::rename(&tmp, &target) {
        let _ = std::fs::remove_file(&tmp);
        return Err(format!("failed committing artifact type file: {err}"));
    }

    Ok((
        StoredArtifactType {
            spec: spec.clone(),
            updated_at: now_ms,
        },
        created,
    ))
}

/// Deletes `<root>/<type_id>.json`. Returns `Ok(true)` if removed or `Ok(false)` if absent.
pub(crate) fn delete(root: &Path, type_id: &str) -> Result<bool, String> {
    if !is_valid_slug(type_id) {
        return Err("invalid artifact type id".to_string());
    }
    let path = root.join(format!("{type_id}.json"));
    match std::fs::remove_file(&path) {
        Ok(()) => Ok(true),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(err) => Err(format!("failed deleting artifact type file: {err}")),
    }
}

fn read_spec_file(path: &Path, expected_id: &str) -> Result<StoredArtifactType, String> {
    let meta =
        std::fs::metadata(path).map_err(|err| format!("failed reading file metadata: {err}"))?;
    if meta.len() > MAX_SPEC_BYTES as u64 {
        return Err("artifact type file exceeds maximum allowed size".to_string());
    }
    let bytes = std::fs::read(path).map_err(|err| format!("failed reading file: {err}"))?;
    let spec: ArtifactTypeSpec =
        serde_json::from_slice(&bytes).map_err(|err| format!("invalid JSON: {err}"))?;
    if spec.type_id != expected_id {
        return Err(format!(
            "spec type_id '{}' does not match filename '{expected_id}'",
            spec.type_id
        ));
    }
    validate_type_spec(&spec).map_err(|err| format!("invalid spec: {err}"))?;

    let updated_at = meta
        .modified()
        .ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0);

    Ok(StoredArtifactType { spec, updated_at })
}
