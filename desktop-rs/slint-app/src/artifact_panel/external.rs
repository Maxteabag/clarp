//! 1-click external opening for any artifact shown in `ArtifactSidePanel`:
//! HTML reports open in the default OS browser window; PDFs, images, markdown,
//! code, JSON, CSV, text, and file artifacts materialize or locate a validated
//! local cache file with the proper extension and open in the OS default viewer.

use std::path::{Path, PathBuf};

use serde_json::Value;
use slint::ComponentHandle;

use crate::{App, AppWindow, ArtifactPanelBridge};

use super::{
    CURRENT_CANVAS_KEY, CURRENT_DRAFT_TEXT, CURRENT_EXTERNAL_PATH, CURRENT_ID, CURRENT_IS_HTML,
    find_artifact, show_save_toast,
};

/// Safe, non-executable viewer extensions allowed when materializing inline
/// text/code/media artifacts into the cache directory.
const SAFE_MATERIALIZED_EXTS: &[&str] = &[
    "pdf", "html", "htm", "svg", "md", "txt", "json", "csv", "tsv", "yaml", "yml", "xml", "log",
    "png", "jpg", "jpeg", "gif", "webp", "bmp", "rtf", "docx", "xlsx", "pptx", "odt", "ods",
    "odp", "epub",
];

/// Pure dispatch plan for opening the currently displayed panel artifact outside
/// Clarp (tested directly without spawning external OS processes).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum ExternalOpenAction {
    OpenHtmlInBrowser {
        artifact_id: String,
    },
    OpenCachedFile {
        path: PathBuf,
    },
    OpenHostArtifact {
        artifact_id: String,
    },
    MaterializeAndOpen {
        artifact_id: String,
        file_name: String,
        content: String,
    },
    None,
}

/// Snapshot of the currently displayed panel artifact used to resolve how
/// `open_external` should open it.
#[derive(Debug, Clone, Default)]
pub(crate) struct ExternalOpenInput<'a> {
    pub artifact_id: &'a str,
    pub artifact_type: Option<&'a str>,
    pub is_html: bool,
    pub browser: bool,
    pub cached_path: Option<&'a Path>,
    pub mode: &'a str,
    pub kind: &'a str,
    pub title: &'a str,
    pub language: &'a str,
    pub file_name: Option<&'a str>,
    pub mime_type: Option<&'a str>,
    pub content: &'a str,
    pub canvas_key: &'a str,
}

/// Maps an artifact's mode, kind, language, MIME type, filename, and content
/// into a safe non-executable file extension for the OS default viewer.
pub(crate) fn extension_for_artifact(
    mode: &str,
    kind: &str,
    language: &str,
    file_name: Option<&str>,
    mime_type: Option<&str>,
    is_html: bool,
    content: &str,
) -> &'static str {
    let trimmed = content.trim_start();
    let looks_svg = trimmed.len() >= 4 && trimmed[..4].eq_ignore_ascii_case("<svg");

    if let Some(name) = file_name
        && let Some(ext) = Path::new(name).extension().and_then(|e| e.to_str())
    {
        let lower = ext.to_ascii_lowercase();
        if let Some(&allowed) = SAFE_MATERIALIZED_EXTS.iter().find(|&&e| e == lower) {
            return allowed;
        }
    }

    if let Some(mime) = mime_type.map(|m| m.split(';').next().unwrap_or(m).trim().to_ascii_lowercase()) {
        match mime.as_str() {
            "application/pdf" => return "pdf",
            "text/html" | "application/xhtml+xml" => return "html",
            "image/svg+xml" => return "svg",
            "image/png" => return "png",
            "image/jpeg" | "image/jpg" => return "jpg",
            "image/gif" => return "gif",
            "image/webp" => return "webp",
            "image/bmp" => return "bmp",
            "application/json" | "text/json" => return "json",
            "text/csv" => return "csv",
            "text/tab-separated-values" => return "tsv",
            "text/markdown" | "text/x-markdown" => return "md",
            "application/yaml" | "text/yaml" | "application/x-yaml" => return "yaml",
            "application/xml" | "text/xml" => return "xml",
            "text/plain" => return "txt",
            _ => {}
        }
    }

    if looks_svg {
        return "svg";
    }
    if is_html {
        return "html";
    }

    match mode {
        "pdf" => "pdf",
        "image" => "png",
        "table" => "md",
        "code" => match language.trim().to_ascii_lowercase().as_str() {
            "json" | "jsonc" => "json",
            "csv" => "csv",
            "tsv" => "tsv",
            "yaml" | "yml" => "yaml",
            "xml" | "xhtml" => "xml",
            "html" | "htm" => "html",
            "svg" => "svg",
            "md" | "markdown" => "md",
            "log" => "log",
            // Keep arbitrary code languages (sh, py, js, rs, bat, etc.) as `.txt`
            // so the OS opens them in a viewer/editor rather than executing them.
            _ => "txt",
        },
        "report" => match kind.trim().to_ascii_uppercase().as_str() {
            "HTML" => "html",
            "JSON" => "json",
            "CSV" => "csv",
            "TXT" | "TEXT" | "LOG" => "txt",
            _ => "md",
        },
        _ => "txt",
    }
}

/// Builds a sanitized filename ending with `.{ext}` for cache materialization.
pub(crate) fn build_external_filename(title: &str, existing_file_name: Option<&str>, ext: &str) -> String {
    let raw = existing_file_name
        .filter(|s| !s.trim().is_empty())
        .or_else(|| (!title.trim().is_empty()).then_some(title))
        .unwrap_or("artifact");
    let base = clarp_core::links::safe_cache_filename(raw, "artifact");
    let suffix = format!(".{ext}");
    if base.len() > suffix.len() && base[base.len() - suffix.len()..].eq_ignore_ascii_case(&suffix) {
        return base;
    }
    // Strip an existing extension only if it is already in the safe allowlist or matches
    // the fallback stem; otherwise preserve the name and append `.{ext}` (e.g. `script.sh.txt`).
    let stem = match Path::new(&base).extension().and_then(|e| e.to_str()) {
        Some(existing) if SAFE_MATERIALIZED_EXTS.contains(&existing.to_ascii_lowercase().as_str()) => {
            Path::new(&base)
                .file_stem()
                .and_then(|s| s.to_str())
                .filter(|s| !s.is_empty())
                .unwrap_or(&base)
        }
        _ => &base,
    };
    format!("{stem}.{ext}")
}

/// Derives a safe synthetic artifact identifier for panel items without a Host
/// `artifact_id` (code blocks, expanded tables, or inspected chat messages).
pub(crate) fn synthetic_panel_id(canvas_key: &str, title: &str) -> String {
    let seed = if !canvas_key.trim().is_empty() {
        canvas_key
    } else if !title.trim().is_empty() {
        title
    } else {
        "item"
    };
    let mut cleaned: String = seed
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '-' | '_') {
                c
            } else {
                '_'
            }
        })
        .take(64)
        .collect();
    if cleaned.is_empty() {
        cleaned.push_str("item");
    }
    format!("panel-{cleaned}")
}

/// Writes `bytes` to a traversal-safe file inside `<cache_root>/artifacts/<sha256(id)>/<file_name>`.
pub(crate) fn materialize_external_file(
    cache_root: &Path,
    artifact_id: &str,
    file_name: &str,
    bytes: &[u8],
) -> Result<PathBuf, String> {
    clarp_core::links::validate_artifact_id(artifact_id)?;
    let path = clarp_core::links::safe_cache_file_path(
        cache_root,
        "artifacts",
        artifact_id,
        file_name,
        "artifact.txt",
    )?;
    if let Some(folder) = path.parent() {
        std::fs::create_dir_all(folder).map_err(|e| e.to_string())?;
    }
    std::fs::write(&path, bytes).map_err(|e| e.to_string())?;
    Ok(path)
}

/// Writes downloaded binary artifact bytes (e.g. an inline image file) into the
/// validated artifact cache directory for instant external opening.
pub(crate) fn write_cached_bytes(
    artifact_id: &str,
    file_name: &str,
    fallback_name: &str,
    bytes: &[u8],
) -> Result<PathBuf, String> {
    let root = clarp_core::media::cache_dir().unwrap_or_else(std::env::temp_dir);
    let safe_name = if file_name.trim().is_empty() {
        fallback_name
    } else {
        file_name
    };
    materialize_external_file(&root, artifact_id, safe_name, bytes)
}

/// Pure dispatch decision for `open_external`.
pub(crate) fn resolve_external_open_action(input: &ExternalOpenInput<'_>) -> ExternalOpenAction {
    if input.mode == "list" {
        return ExternalOpenAction::None;
    }
    if (input.is_html || input.browser) && !input.artifact_id.is_empty() {
        return ExternalOpenAction::OpenHtmlInBrowser {
            artifact_id: input.artifact_id.to_owned(),
        };
    }
    if let Some(path) = input.cached_path.filter(|p| p.exists()) {
        return ExternalOpenAction::OpenCachedFile {
            path: path.to_path_buf(),
        };
    }
    if !input.artifact_id.is_empty()
        && matches!(
            input.artifact_type,
            Some("file" | "video" | "directory" | "workflow_run")
        )
    {
        return ExternalOpenAction::OpenHostArtifact {
            artifact_id: input.artifact_id.to_owned(),
        };
    }
    if !input.content.is_empty() {
        let ext = extension_for_artifact(
            input.mode,
            input.kind,
            input.language,
            input.file_name,
            input.mime_type,
            input.is_html,
            input.content,
        );
        let file_name = build_external_filename(input.title, input.file_name, ext);
        let id = if !input.artifact_id.is_empty() {
            input.artifact_id.to_owned()
        } else {
            synthetic_panel_id(input.canvas_key, input.title)
        };
        return ExternalOpenAction::MaterializeAndOpen {
            artifact_id: id,
            file_name,
            content: input.content.to_owned(),
        };
    }
    if !input.artifact_id.is_empty() {
        return ExternalOpenAction::OpenHostArtifact {
            artifact_id: input.artifact_id.to_owned(),
        };
    }
    ExternalOpenAction::None
}

/// Opens the currently displayed side-panel artifact outside Clarp:
/// - HTML reports / `html_form` / rich HTML -> OS default web browser window
/// - PDF, image, markdown, code, JSON, CSV, text, or file -> OS default viewer
pub fn open_external(app: &App, window: &AppWindow) {
    let bridge = window.global::<ArtifactPanelBridge>();
    let mode = bridge.get_mode().to_string();
    let kind = bridge.get_kind().to_string();
    let title = bridge.get_title().to_string();
    let browser = bridge.get_browser();
    let language = bridge.get_code_block().language.to_string();

    let artifact_id = CURRENT_ID.with(|c| c.borrow().clone());
    let is_html = CURRENT_IS_HTML.with(|h| h.get());
    let cached_path = CURRENT_EXTERNAL_PATH.with(|p| p.borrow().clone());
    let canvas_key = CURRENT_CANVAS_KEY.with(|k| k.borrow().clone());
    let content = {
        let draft = CURRENT_DRAFT_TEXT.with(|d| d.borrow().clone());
        if !draft.is_empty() {
            draft
        } else {
            let src = bridge.get_source_text().to_string();
            if !src.is_empty() {
                src
            } else {
                bridge.get_copy_text().to_string()
            }
        }
    };

    let artifact = (!artifact_id.is_empty())
        .then(|| find_artifact(app, &artifact_id))
        .flatten();
    let artifact_type = artifact
        .as_ref()
        .and_then(|a| a.get("type"))
        .and_then(Value::as_str);
    let file_name = artifact
        .as_ref()
        .and_then(|a| a.get("file_name"))
        .and_then(Value::as_str);
    let mime_type = artifact
        .as_ref()
        .and_then(|a| a.get("mime_type"))
        .and_then(Value::as_str);

    let action = resolve_external_open_action(&ExternalOpenInput {
        artifact_id: &artifact_id,
        artifact_type,
        is_html,
        browser,
        cached_path: cached_path.as_deref(),
        mode: &mode,
        kind: &kind,
        title: &title,
        language: &language,
        file_name,
        mime_type,
        content: &content,
        canvas_key: &canvas_key,
    });

    match action {
        ExternalOpenAction::OpenHtmlInBrowser { artifact_id } => {
            if crate::artifacts_view::open_in_browser(app, &artifact_id) {
                return;
            }
            // Fallback for HTML content not backed by a chat artifact (e.g. org artifact).
            if !content.is_empty() {
                let ext = extension_for_artifact(&mode, &kind, &language, file_name, mime_type, true, &content);
                let out_name = build_external_filename(&title, file_name, ext);
                open_materialized(window, &artifact_id, &out_name, content.as_bytes());
            }
        }
        ExternalOpenAction::OpenCachedFile { path } => {
            if let Err(err) = crate::platform::opener::open_path(&path) {
                eprintln!("clarp-slint: could not open cached artifact externally: {err}");
            }
        }
        ExternalOpenAction::OpenHostArtifact { artifact_id } => {
            crate::artifacts_view::open_artifact_externally(app, &artifact_id);
        }
        ExternalOpenAction::MaterializeAndOpen {
            artifact_id,
            file_name,
            content,
        } => {
            open_materialized(window, &artifact_id, &file_name, content.as_bytes());
        }
        ExternalOpenAction::None => {}
    }
}

fn open_materialized(window: &AppWindow, artifact_id: &str, file_name: &str, bytes: &[u8]) {
    let root = clarp_core::media::cache_dir().unwrap_or_else(std::env::temp_dir);
    match materialize_external_file(&root, artifact_id, file_name, bytes) {
        Ok(path) => {
            if let Err(err) = crate::platform::opener::open_path(&path) {
                eprintln!("clarp-slint: could not open materialized artifact: {err}");
            } else {
                // i18n: artifact side panel toast after opening an artifact in an external app
                show_save_toast(window, &clarp_core::tr!("Opened externally"));
            }
        }
        Err(err) => {
            eprintln!("clarp-slint: could not prepare artifact for external open: {err}");
        }
    }
}
