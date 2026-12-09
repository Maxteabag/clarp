//! Writing and deleting a dashboard, and resolving one of its assets without leaving its folder.

use std::path::{Component, Path, PathBuf};

use crate::discover::prettify_id;
use crate::error::{Error, ErrorKind};
use crate::model::{Manifest, UpsertRequest};

/// Reads `PUT /dashboards/{id}`'s body.
pub fn parse_upsert(body: &[u8]) -> Result<UpsertRequest, Error> {
    serde_json::from_slice(body).map_err(|e| Error::bad(format!("invalid JSON: {e}")))
}

/// Writes the dashboard `id` as `<root>/<id>/` (`dashboard.json`, and `index.html` when it has
/// HTML), and removes single-file shadows of the same id.
pub fn upsert(root: &Path, id: &str, req: UpsertRequest) -> Result<(), Error> {
    let dir = root.join(id);
    std::fs::create_dir_all(&dir).map_err(|e| Error::internal(format!("mkdir failed: {e}")))?;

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
        std::fs::write(dir.join("index.html"), html.as_bytes())
            .map_err(|e| Error::internal(format!("failed writing index.html: {e}")))?;
    }

    let manifest = Manifest {
        title: req.title.or_else(|| Some(prettify_id(id))),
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

    let manifest_bytes = serde_json::to_vec_pretty(&manifest)
        .map_err(|e| Error::internal(format!("failed encoding manifest: {e}")))?;
    std::fs::write(dir.join("dashboard.json"), manifest_bytes)
        .map_err(|e| Error::internal(format!("failed writing dashboard.json: {e}")))?;

    // Remove stale single-file shadows if migrating into directory layout.
    let _ = std::fs::remove_file(root.join(format!("{id}.html")));
    let _ = std::fs::remove_file(root.join(format!("{id}.json")));
    Ok(())
}

/// Removes every form of the dashboard `id`; `NotFound` when there was none.
pub fn delete(root: &Path, id: &str) -> Result<(), Error> {
    let mut removed = false;
    let dir = root.join(id);
    if dir.is_dir() {
        std::fs::remove_dir_all(&dir)
            .map_err(|e| Error::internal(format!("failed removing dashboard directory: {e}")))?;
        removed = true;
    }
    for ext in ["html", "json"] {
        let f = root.join(format!("{id}.{ext}"));
        if f.is_file() {
            std::fs::remove_file(&f)
                .map_err(|e| Error::internal(format!("failed removing dashboard file: {e}")))?;
            removed = true;
        }
    }
    if removed {
        Ok(())
    } else {
        Err(Error::not_found("dashboard not found"))
    }
}

/// The file of `<root>/<id>/<rel_path>`, canonical and inside the dashboard's folder, at most
/// [`crate::MAX_ASSET_BYTES`].
pub fn asset(root: &Path, id: &str, rel_path: &str) -> Result<PathBuf, Error> {
    let rel = Path::new(rel_path.trim_start_matches('/'));
    if rel.as_os_str().is_empty() || rel.components().any(|c| !matches!(c, Component::Normal(_))) {
        return Err(Error::bad("invalid asset path"));
    }
    let dir = root.join(id);
    let Ok(canon_dir) = std::fs::canonicalize(&dir) else {
        return Err(Error::not_found("dashboard not found"));
    };
    let candidate = canon_dir.join(rel);
    let Ok(canon_file) = std::fs::canonicalize(&candidate) else {
        return Err(Error::not_found("asset not found"));
    };
    if !canon_file.starts_with(&canon_dir) || !canon_file.is_file() {
        return Err(Error::new(ErrorKind::Forbidden, "forbidden asset path"));
    }
    let meta =
        std::fs::metadata(&canon_file).map_err(|_| Error::not_found("asset not found"))?;
    if meta.len() > crate::MAX_ASSET_BYTES as u64 {
        return Err(Error::new(ErrorKind::TooLarge, "asset exceeds 10 MB limit"));
    }
    Ok(canon_file)
}
