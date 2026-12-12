//! Inline PDF progressive rendering, image file decoding, and inline artifact summaries.

use std::path::{Path, PathBuf};

use serde_json::Value;
use slint::{ComponentHandle, ModelRc, VecModel};

use crate::{App, AppWindow, ArtifactPanelBridge, MessageImage, PdfPageItem};

use super::*;

pub fn open_pdf(app: &App, window: &AppWindow, artifact_id: &str) {
    let Some(artifact) = find_artifact(app, artifact_id) else {
        return;
    };
    crate::updates_view::clear_current_report();
    panel_webview::teardown();
    CURRENT_ID.with(|c| *c.borrow_mut() = artifact_id.to_owned());
    CURRENT_IS_HTML.with(|h| h.set(false));
    CURRENT_MESSAGE.with(|m| *m.borrow_mut() = None);

    if *app.overlay.borrow() != "report" {
        crate::commands::open_overlay(app, window, "report");
    }

    let file_name = artifact
        .get("file_name")
        .or_else(|| artifact.get("title"))
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .unwrap_or("document.pdf")
        .to_owned();
    let url = artifact
        .get("url")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_owned();
    let size = artifact
        .get("size_bytes")
        .and_then(|v| v.as_i64().or_else(|| v.as_f64().map(|f| f as i64)))
        .unwrap_or(0);
    let summary = artifact_summary(&artifact);
    let subtitle = ["PDF".to_owned(), format_file_size(size), summary]
        .into_iter()
        .filter(|p| !p.is_empty())
        .collect::<Vec<_>>()
        .join(" · ");
    let host_path = (url.starts_with('/') && !url.starts_with("//")).then_some(url.as_str());

    let bridge = window.global::<ArtifactPanelBridge>();
    bridge.set_aux_tab("canvas".into());
    bridge.set_mode("pdf".into());
    bridge.set_tab("preview".into());
    bridge.set_editing(false);
    bridge.set_editable(false);
    bridge.set_dirty(false);
    bridge.set_edit_text(SharedString::new());
    clear_canvas_versions(&bridge);
    bridge.set_kind("PDF".into());
    bridge.set_title(file_name.clone().into());
    bridge.set_subtitle(subtitle.into());
    bridge.set_has_source(false);
    bridge.set_source_text(SharedString::new());
    bridge.set_copy_text(SharedString::new());
    bridge.set_browser(false);
    bridge.set_can_open_external(host_path.is_some());
    bridge.set_read_only(true);
    bridge.set_toolbar_expanded(false);
    bridge.set_revise_open(false);
    bridge.set_network_access_info(SharedString::new());
    bridge.set_links(0);
    bridge.set_can_save_artifact(false);
    bridge.set_saved_artifact(false);
    bridge.set_webview_active(false);
    bridge.set_webview_hint(SharedString::new());
    clear_pdf_bridge(&bridge);

    let cache_key = format!("{artifact_id}\0{url}");
    let cached = PDF_CACHE.with(|c| c.borrow_mut().get_cloned(&cache_key));
    match cached {
        Some(PdfCacheEntry::Ready {
            pages,
            total_pages,
            truncated,
            cached_path,
        }) => {
            CURRENT_EXTERNAL_PATH.with(|p| *p.borrow_mut() = cached_path);
            apply_pdf_pages(&bridge, &pages, total_pages, truncated);
        }
        Some(PdfCacheEntry::Failed { error, cached_path }) => {
            CURRENT_EXTERNAL_PATH.with(|p| *p.borrow_mut() = cached_path);
            bridge.set_pdf_error(error.into());
        }
        Some(PdfCacheEntry::Rendering { cached_path }) => {
            CURRENT_EXTERNAL_PATH.with(|p| *p.borrow_mut() = cached_path);
            // i18n: PDF viewer, status while drawing a PDF from available bytes
            bridge.set_pdf_status(clarp_core::tr!("Rendering PDF…").into());
        }
        Some(PdfCacheEntry::Loading) => {
            CURRENT_EXTERNAL_PATH.with(|p| *p.borrow_mut() = None);
            // i18n: PDF viewer, status while fetching the requested PDF
            bridge.set_pdf_status(clarp_core::tr!("Loading PDF…").into());
        }
        None => {
            CURRENT_EXTERNAL_PATH.with(|p| *p.borrow_mut() = None);
            if let Some(path) = host_path {
                PDF_CACHE.with(|c| c.borrow_mut().insert_with_evict(cache_key.clone(), PdfCacheEntry::Loading, |e| !matches!(e, PdfCacheEntry::Loading | PdfCacheEntry::Rendering { .. })));
                // i18n: PDF viewer, status while waiting for the file to become available
                bridge.set_pdf_status(clarp_core::tr!("Loading PDF…").into());
                let already_fetching = PENDING_INLINE_FETCHES.with(|f| {
                    f.borrow()
                        .iter()
                        .any(|p| p.artifact_id == artifact_id && p.purpose == "panel-pdf")
                });
                if !already_fetching {
                    PENDING_INLINE_FETCHES.with(|f| {
                        f.borrow_mut().push(PendingInlineFetch {
                            artifact_id: artifact_id.to_owned(),
                            purpose: "panel-pdf",
                            file_name,
                            cache_key,
                        });
                    });
                    app.engine.borrow_mut().fetch_artifact_bytes(artifact_id, "panel-pdf", path);
                }
            } else {
                // i18n: PDF viewer, error when the selected Host cannot supply the document
                bridge.set_pdf_error(clarp_core::tr!("PDF file is not available from this Host.").into());
            }
        }
    }

    sync_chat_artifacts(app, window);
    mark_panel_open(app, window);
    sync_webview(app, window);
    window.invoke_focus_report();
}

pub(super) fn apply_pdf_pages(
    bridge: &ArtifactPanelBridge<'_>,
    pages: &[CachedPdfPage],
    total_pages: i32,
    truncated: bool,
) {
    let items: Vec<PdfPageItem> = pages
        .iter()
        .map(|p| PdfPageItem {
            number: p.number,
            image: p.image.clone(),
            width: p.width,
            height: p.height,
        })
        .collect();
    crate::model_sync::sync_model_rc(&bridge.get_pdf_pages(), items, |m| bridge.set_pdf_pages(m));
    bridge.set_pdf_page_count(total_pages);
    bridge.set_pdf_truncated(truncated);
    bridge.set_pdf_status(SharedString::new());
    bridge.set_pdf_error(SharedString::new());
}

pub(super) fn open_image_file(app: &App, window: &AppWindow, artifact_id: &str) {
    let Some(artifact) = find_artifact(app, artifact_id) else {
        return;
    };
    crate::updates_view::clear_current_report();
    panel_webview::teardown();
    CURRENT_ID.with(|c| *c.borrow_mut() = artifact_id.to_owned());
    CURRENT_IS_HTML.with(|h| h.set(false));
    CURRENT_EXTERNAL_PATH.with(|p| *p.borrow_mut() = None);
    CURRENT_MESSAGE.with(|m| *m.borrow_mut() = None);

    if *app.overlay.borrow() != "report" {
        crate::commands::open_overlay(app, window, "report");
    }

    let file_name = artifact
        .get("file_name")
        .or_else(|| artifact.get("title"))
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .unwrap_or("image")
        .to_owned();
    let url = artifact
        .get("url")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_owned();
    let host_path = (url.starts_with('/') && !url.starts_with("//")).then_some(url.as_str());
    let cache_key = format!("{artifact_id}\0{url}");

    let bridge = window.global::<ArtifactPanelBridge>();
    bridge.set_aux_tab("canvas".into());
    bridge.set_mode("image".into());
    bridge.set_tab("preview".into());
    bridge.set_editing(false);
    bridge.set_editable(false);
    bridge.set_dirty(false);
    bridge.set_edit_text(SharedString::new());
    clear_canvas_versions(&bridge);
    bridge.set_kind("IMAGE".into());
    bridge.set_title(file_name.clone().into());
    bridge.set_subtitle(artifact_summary(&artifact).into());
    bridge.set_has_source(false);
    bridge.set_source_text(SharedString::new());
    bridge.set_copy_text(SharedString::new());
    bridge.set_browser(false);
    bridge.set_can_open_external(host_path.is_some());
    bridge.set_read_only(true);
    bridge.set_toolbar_expanded(false);
    bridge.set_revise_open(false);
    bridge.set_network_access_info(SharedString::new());
    bridge.set_links(0);
    bridge.set_can_save_artifact(false);
    bridge.set_saved_artifact(false);
    bridge.set_webview_active(false);
    bridge.set_webview_hint(SharedString::new());
    clear_pdf_bridge(&bridge);

    if let Some(img) = IMAGE_FILE_CACHE.with(|c| c.borrow_mut().get_cloned(&cache_key)) {
        let entry = MessageImage {
            url: url.into(),
            alt: file_name.into(),
            image: img,
            loaded: true,
            ..MessageImage::default()
        };
        crate::model_sync::sync_model_rc(&bridge.get_images(), vec![entry], |m| bridge.set_images(m));
        bridge.set_image_index(0);
    } else {
        crate::model_sync::clear_model_rc(&bridge.get_images(), |m| bridge.set_images(m));
        bridge.set_image_index(0);
        if let Some(path) = host_path {
            let already = PENDING_INLINE_FETCHES.with(|f| {
                f.borrow()
                    .iter()
                    .any(|p| p.artifact_id == artifact_id && p.purpose == "panel-image")
            });
            if !already {
                PENDING_INLINE_FETCHES.with(|f| {
                    f.borrow_mut().push(PendingInlineFetch {
                        artifact_id: artifact_id.to_owned(),
                        purpose: "panel-image",
                        file_name,
                        cache_key,
                    });
                });
                app.engine.borrow_mut().fetch_artifact_bytes(artifact_id, "panel-image", path);
            }
        }
    }

    sync_chat_artifacts(app, window);
    mark_panel_open(app, window);
    window.invoke_focus_artifact_panel();
    sync_webview(app, window);
}

pub(super) fn show_inline_summary(app: &App, window: &AppWindow, artifact: &Value) {
    crate::updates_view::clear_current_report();
    panel_webview::teardown();
    let id = artifact
        .get("artifact_id")
        .and_then(Value::as_str)
        .unwrap_or_default();
    let title = artifact
        .get("file_name")
        .or_else(|| artifact.get("title"))
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .unwrap_or(id);
    let badge = kind_badge(artifact);
    let summary = artifact_summary(artifact);
    let size = artifact
        .get("size_bytes")
        .and_then(|v| v.as_i64().or_else(|| v.as_f64().map(|f| f as i64)))
        .unwrap_or(0);
    let mime = artifact.get("mime_type").and_then(Value::as_str).unwrap_or_default();
    let mut lines = Vec::new();
    if !summary.is_empty() {
        lines.push(summary.clone());
    }
    let meta: Vec<String> = [
        (!mime.is_empty()).then(|| format!("**Type:** `{mime}`")),
        (size > 0).then(|| format!("**Size:** {}", format_file_size(size))),
    ]
    .into_iter()
    .flatten()
    .collect();
    if !meta.is_empty() {
        lines.push(meta.join(" · "));
    }
    let can_external = matches!(
        artifact.get("type").and_then(Value::as_str).unwrap_or_default(),
        "file" | "video" | "directory" | "workflow_run"
    );
    if can_external {
        // i18n: PDF viewer, guidance for switching to an external application
        lines.push(clarp_core::tr!("Use the header button to open this artifact in an external application."));
    }
    let markdown = lines.join("\n\n");
    let blocks: Vec<MessageBlock> = clarp_engine::blocks::blocks(&markdown)
        .iter()
        .map(|b| crate::view::message_block(b, false))
        .collect();
    if *app.overlay.borrow() != "report" {
        crate::commands::open_overlay(app, window, "report");
    }
    CURRENT_EXTERNAL_PATH.with(|p| *p.borrow_mut() = None);
    show_report(
        app,
        window,
        id,
        title,
        &summary,
        &badge,
        false,
        false,
        0,
        ModelRc::new(VecModel::from(blocks)),
        "",
    );
    let bridge = window.global::<ArtifactPanelBridge>();
    bridge.set_read_only(true);
    bridge.set_can_open_external(can_external);
}

/// Polls completed inline panel downloads (PDFs and image files) when
/// `Change::Updates` arrives, rendering them off the UI thread so nothing
/// ever launches an external window automatically.
pub fn settle_inline_fetches(app: &App, window: &AppWindow) {
    let pending: Vec<PendingInlineFetch> = PENDING_INLINE_FETCHES.with(|f| f.borrow().clone());
    if pending.is_empty() {
        return;
    }
    for req in pending {
        let Some(result) = app
            .engine
            .borrow_mut()
            .take_artifact_bytes(&req.artifact_id, req.purpose)
        else {
            continue;
        };
        PENDING_INLINE_FETCHES.with(|f| {
            f.borrow_mut()
                .retain(|p| !(p.artifact_id == req.artifact_id && p.purpose == req.purpose));
        });
        match (req.purpose, result) {
            ("panel-pdf", Ok(bytes)) => {
                PDF_CACHE.with(|c| {
                    c.borrow_mut().insert_with_evict(
                        req.cache_key.clone(),
                        PdfCacheEntry::Rendering { cached_path: None },
                        |e| !matches!(e, PdfCacheEntry::Loading | PdfCacheEntry::Rendering { .. }),
                    );
                });
                if CURRENT_ID.with(|id| id.borrow().as_str() == req.artifact_id) {
                    CURRENT_EXTERNAL_PATH.with(|p| *p.borrow_mut() = None);
                    let bridge = window.global::<ArtifactPanelBridge>();
                    if bridge.get_mode() == "pdf" {
                        // i18n: PDF viewer, status while preparing a page image for display
                        bridge.set_pdf_status(clarp_core::tr!("Rendering PDF…").into());
                    }
                }
                let id_for_task = req.artifact_id.clone();
                let key_for_task = req.cache_key.clone();
                let name_for_task = req.file_name.clone();
                crate::platform::runtime::handle().spawn_blocking(move || {
                    let cached_path = write_cached_pdf(&id_for_task, &name_for_task, &bytes).ok();
                    let id_for_first = id_for_task.clone();
                    let path_for_first = cached_path.clone();
                    let rendered = render_pdf_pages_progressive(&bytes, cached_path.as_deref(), |first| {
                        let id = id_for_first.clone();
                        let fallback = path_for_first.clone();
                        let _ = slint::invoke_from_event_loop(move || {
                            deliver_pdf_partial(id, first, fallback);
                        });
                    });
                    let _ = slint::invoke_from_event_loop(move || {
                        finish_pdf_render(id_for_task, key_for_task, rendered, cached_path);
                    });
                });
            }
            ("panel-pdf", Err(err)) => {
                // i18n: PDF viewer, download error, the value describes the reason
                let msg = clarp_core::tr!("Couldn't download PDF: {}", err);
                PDF_CACHE.with(|c| {
                    c.borrow_mut().insert_with_evict(
                        req.cache_key.clone(),
                        PdfCacheEntry::Failed {
                            error: msg.clone(),
                            cached_path: None,
                        },
                        |e| !matches!(e, PdfCacheEntry::Loading | PdfCacheEntry::Rendering { .. }),
                    );
                });
                if CURRENT_ID.with(|id| id.borrow().as_str() == req.artifact_id) {
                    let bridge = window.global::<ArtifactPanelBridge>();
                    if bridge.get_mode() == "pdf" {
                        bridge.set_pdf_status(SharedString::new());
                        bridge.set_pdf_error(msg.into());
                    }
                }
            }
            ("panel-image", Ok(bytes)) => {
                let id_for_task = req.artifact_id.clone();
                let key_for_task = req.cache_key.clone();
                let name_for_task = req.file_name.clone();
                crate::platform::runtime::handle().spawn_blocking(move || {
                    let cached_path = super::external::write_cached_bytes(&id_for_task, &name_for_task, "image.png", &bytes).ok();
                    let decoded = decode_image_buffer(&bytes, PDF_PAGE_MAX_SIDE);
                    let _ = slint::invoke_from_event_loop(move || {
                        if let Ok(pixels) = decoded {
                            let img = slint::Image::from_rgba8(pixels);
                            IMAGE_FILE_CACHE.with(|c| {
                                c.borrow_mut().insert(key_for_task, img.clone());
                            });
                            if CURRENT_ID.with(|id| id.borrow().as_str() == id_for_task)
                                && let Some(window) = crate::window()
                            {
                                CURRENT_EXTERNAL_PATH.with(|p| *p.borrow_mut() = cached_path);
                                let bridge = window.global::<ArtifactPanelBridge>();
                                if bridge.get_mode() == "image" {
                                    let entry = MessageImage {
                                        alt: name_for_task.into(),
                                        image: img,
                                        loaded: true,
                                        ..MessageImage::default()
                                    };
                                    crate::model_sync::sync_model_rc(&bridge.get_images(), vec![entry], |m| bridge.set_images(m));
                                    bridge.set_image_index(0);
                                }
                            }
                        }
                    });
                });
            }
            ("panel-image", Err(err)) => {
                eprintln!("clarp-slint: couldn't download image {}: {err}", req.artifact_id);
            }
            _ => {}
        }
    }
}

/// Shows Page 1 immediately while remaining PDF pages render in the background.
fn deliver_pdf_partial(
    artifact_id: String,
    partial: RenderedPdf,
    fallback_path: Option<PathBuf>,
) {
    if CURRENT_ID.with(|id| id.borrow().as_str() != artifact_id) {
        return;
    }
    let Some(window) = crate::window() else {
        return;
    };
    let bridge = window.global::<ArtifactPanelBridge>();
    if !bridge.get_open() || bridge.get_mode() != "pdf" {
        return;
    }
    let pages: Vec<CachedPdfPage> = partial
        .pages
        .into_iter()
        .map(|p| CachedPdfPage {
            number: p.number,
            image: slint::Image::from_rgba8(p.pixels),
            width: p.width,
            height: p.height,
        })
        .collect();
    CURRENT_EXTERNAL_PATH.with(|p| *p.borrow_mut() = partial.cached_path.or(fallback_path));
    apply_pdf_pages(&bridge, &pages, partial.total_pages, false);
    if partial.total_pages > 1 {
        // i18n: PDF viewer, status while updating the rendered PDF
        bridge.set_pdf_status(clarp_core::tr!("Rendering PDF…").into());
    }
}

fn finish_pdf_render(
    artifact_id: String,
    cache_key: String,
    rendered: Result<RenderedPdf, String>,
    fallback_path: Option<PathBuf>,
) {
    match rendered {
        Ok(pdf) => {
            let pages: Vec<CachedPdfPage> = pdf
                .pages
                .into_iter()
                .map(|p| CachedPdfPage {
                    number: p.number,
                    image: slint::Image::from_rgba8(p.pixels),
                    width: p.width,
                    height: p.height,
                })
                .collect();
            let entry = PdfCacheEntry::Ready {
                pages: pages.clone(),
                total_pages: pdf.total_pages,
                truncated: pdf.truncated,
                cached_path: pdf.cached_path.clone().or(fallback_path),
            };
            let ext_path = match &entry {
                PdfCacheEntry::Ready { cached_path, .. } => cached_path.clone(),
                _ => None,
            };
            PDF_CACHE.with(|c| {
                c.borrow_mut().insert_with_evict(
                    cache_key,
                    entry,
                    |e| !matches!(e, PdfCacheEntry::Loading | PdfCacheEntry::Rendering { .. }),
                );
            });
            if CURRENT_ID.with(|id| id.borrow().as_str() == artifact_id)
                && let Some(window) = crate::window()
            {
                let bridge = window.global::<ArtifactPanelBridge>();
                if bridge.get_open() && bridge.get_mode() == "pdf" {
                    CURRENT_EXTERNAL_PATH.with(|p| *p.borrow_mut() = ext_path);
                    apply_pdf_pages(&bridge, &pages, pdf.total_pages, pdf.truncated);
                }
            }
        }
        Err(err) => {
            PDF_CACHE.with(|c| {
                c.borrow_mut().insert_with_evict(
                    cache_key,
                    PdfCacheEntry::Failed {
                        error: err.clone(),
                        cached_path: fallback_path.clone(),
                    },
                    |e| !matches!(e, PdfCacheEntry::Loading | PdfCacheEntry::Rendering { .. }),
                );
            });
            if CURRENT_ID.with(|id| id.borrow().as_str() == artifact_id)
                && let Some(window) = crate::window()
            {
                let bridge = window.global::<ArtifactPanelBridge>();
                if bridge.get_open() && bridge.get_mode() == "pdf" {
                    CURRENT_EXTERNAL_PATH.with(|p| *p.borrow_mut() = fallback_path);
                    bridge.set_pdf_status(SharedString::new());
                    bridge.set_pdf_error(err.into());
                }
            }
        }
    }
}

pub(super) fn sanitize_path_part(s: &str) -> String {
    s.chars()
        .map(|c| {
            if c.is_alphanumeric() || matches!(c, '.' | '-' | '_' | ' ') {
                c
            } else {
                '_'
            }
        })
        .collect()
}

fn write_cached_pdf(artifact_id: &str, file_name: &str, bytes: &[u8]) -> Result<PathBuf, String> {
    let root = clarp_core::media::cache_dir().unwrap_or_else(std::env::temp_dir);
    let path = clarp_core::links::safe_cache_file_path(&root, "artifacts", artifact_id, file_name, "document.pdf")?;
    if let Some(folder) = path.parent() {
        std::fs::create_dir_all(folder).map_err(|e| e.to_string())?;
    }
    std::fs::write(&path, bytes).map_err(|e| e.to_string())?;
    Ok(path)
}

pub(super) struct TempDirGuard(pub(super) PathBuf);
impl Drop for TempDirGuard {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

pub(super) fn natural_page_number(path: &Path) -> usize {
    path.file_stem()
        .and_then(|s| s.to_str())
        .and_then(|s| s.rsplit(['-', '_']).next())
        .and_then(|n| n.parse::<usize>().ok())
        .unwrap_or(usize::MAX)
}

fn decode_image_buffer(
    bytes: &[u8],
    max_side: u32,
) -> Result<slint::SharedPixelBuffer<slint::Rgba8Pixel>, String> {
    let decoded = image::load_from_memory(bytes).map_err(|e| e.to_string())?;
    let decoded = if decoded.width().max(decoded.height()) > max_side {
        decoded.thumbnail(max_side, max_side)
    } else {
        decoded
    };
    let rgba = decoded.into_rgba8();
    Ok(slint::SharedPixelBuffer::<slint::Rgba8Pixel>::clone_from_slice(
        rgba.as_raw(),
        rgba.width(),
        rgba.height(),
    ))
}

fn query_pdf_page_count(pdf_path: &Path) -> Option<i32> {
    let output = std::process::Command::new("pdfinfo").arg(pdf_path).output().ok()?;
    if !output.status.success() {
        return None;
    }
    let text = String::from_utf8_lossy(&output.stdout);
    for line in text.lines() {
        if let Some(rest) = line.strip_prefix("Pages:")
            && let Ok(n) = rest.trim().parse::<i32>()
        {
            return Some(n);
        }
    }
    None
}

fn render_pdf_range(
    pdf_path: &Path,
    out_dir: &Path,
    first_page: i32,
    last_page: i32,
) -> Result<Vec<PathBuf>, String> {
    std::fs::create_dir_all(out_dir).map_err(|e| format!("Could not prepare PDF workspace: {e}"))?;
    let prefix = out_dir.join("page");
    let first = first_page.to_string();
    let last = last_page.to_string();
    let mut rendered_ok = false;
    let mut last_err = String::new();

    // 1. Poppler pdftoppm (fast, crisp, installed on Arch/Ubuntu/Homebrew)
    match std::process::Command::new("pdftoppm")
        .args(["-png", "-r", "150", "-f", &first, "-l", &last])
        .arg(pdf_path)
        .arg(&prefix)
        .output()
    {
        Ok(out) if out.status.success() => rendered_ok = true,
        Ok(out) => last_err = String::from_utf8_lossy(&out.stderr).trim().to_owned(),
        Err(e) => last_err = e.to_string(),
    }

    // 2. Fallback: pdftocairo
    if !rendered_ok {
        match std::process::Command::new("pdftocairo")
            .args(["-png", "-r", "150", "-f", &first, "-l", &last])
            .arg(pdf_path)
            .arg(&prefix)
            .output()
        {
            Ok(out) if out.status.success() => rendered_ok = true,
            Ok(out) if last_err.is_empty() => last_err = String::from_utf8_lossy(&out.stderr).trim().to_owned(),
            _ => {}
        }
    }

    // 3. Fallback: Ghostscript
    if !rendered_ok {
        let gs_out = format!("-sOutputFile={}/page-%04d.png", out_dir.display());
        match std::process::Command::new("gs")
            .args([
                "-q",
                "-dNOPAUSE",
                "-dBATCH",
                "-sDEVICE=png16m",
                "-r150",
                &format!("-dFirstPage={first}"),
                &format!("-dLastPage={last}"),
                &gs_out,
            ])
            .arg(pdf_path)
            .output()
        {
            Ok(out) if out.status.success() => {}
            Ok(out) if last_err.is_empty() => last_err = String::from_utf8_lossy(&out.stderr).trim().to_owned(),
            _ => {}
        }
    }

    let mut pngs: Vec<PathBuf> = std::fs::read_dir(out_dir)
        .map_err(|e| e.to_string())?
        .filter_map(Result::ok)
        .map(|e| e.path())
        .filter(|p| p.extension().and_then(|e| e.to_str()) == Some("png"))
        .collect();
    pngs.sort_by_key(|p| natural_page_number(p));

    if pngs.is_empty() {
        let detail = if last_err.is_empty() {
            "No PDF renderer (pdftoppm/pdftocairo/gs) produced pages".to_owned()
        } else {
            last_err
        };
        return Err(format!("Inline PDF preview unavailable: {detail}"));
    }
    Ok(pngs)
}

pub(super) fn decode_pdf_pngs(pngs: &[PathBuf], first_page_number: i32) -> Result<Vec<RenderedPdfPage>, String> {
    if pngs.is_empty() {
        return Ok(Vec::new());
    }
    if pngs.len() == 1 {
        let png_bytes = std::fs::read(&pngs[0]).map_err(|e| e.to_string())?;
        let pixels = decode_image_buffer(&png_bytes, PDF_PAGE_MAX_SIDE)?;
        let width = pixels.width() as f32;
        let height = pixels.height() as f32;
        return Ok(vec![RenderedPdfPage { number: first_page_number, pixels, width, height }]);
    }
    let workers = std::thread::available_parallelism()
        .map(|n| n.get())
        .unwrap_or(2)
        .clamp(1, 4)
        .min(pngs.len());
    let chunk_size = pngs.len().div_ceil(workers);
    let mut results: Vec<Result<RenderedPdfPage, String>> = Vec::with_capacity(pngs.len());
    std::thread::scope(|scope| {
        let handles: Vec<_> = pngs
            .chunks(chunk_size)
            .enumerate()
            .map(|(chunk_idx, chunk)| {
                let start_page = first_page_number + (chunk_idx * chunk_size) as i32;
                scope.spawn(move || {
                    let mut local = Vec::with_capacity(chunk.len());
                    for (offset, png_path) in chunk.iter().enumerate() {
                        let page = std::fs::read(png_path)
                            .map_err(|e| e.to_string())
                            .and_then(|bytes| decode_image_buffer(&bytes, PDF_PAGE_MAX_SIDE))
                            .map(|pixels| {
                                let width = pixels.width() as f32;
                                let height = pixels.height() as f32;
                                RenderedPdfPage {
                                    number: start_page + offset as i32,
                                    pixels,
                                    width,
                                    height,
                                }
                            });
                        local.push(page);
                    }
                    local
                })
            })
            .collect();
        for handle in handles {
            match handle.join() {
                Ok(chunk_pages) => results.extend(chunk_pages),
                Err(_) => results.push(Err("PDF page decoder thread failed".into())),
            }
        }
    });
    results.into_iter().collect()
}

fn render_pdf_pages_progressive(
    bytes: &[u8],
    cached_path: Option<&Path>,
    mut on_first_page: impl FnMut(RenderedPdf),
) -> Result<RenderedPdf, String> {
    if !bytes.starts_with(b"%PDF") {
        return Err("File is not a valid PDF document.".into());
    }
    let work_dir = std::env::temp_dir().join(format!("clarp-pdf-render-{}", uuid::Uuid::new_v4().simple()));
    std::fs::create_dir_all(&work_dir).map_err(|e| format!("Could not prepare PDF workspace: {e}"))?;
    let _guard = TempDirGuard(work_dir.clone());

    let owned_pdf;
    let pdf_path = match cached_path {
        Some(p) if p.exists() => p,
        _ => {
            owned_pdf = work_dir.join("input.pdf");
            std::fs::write(&owned_pdf, bytes).map_err(|e| format!("Could not write PDF buffer: {e}"))?;
            owned_pdf.as_path()
        }
    };

    let known_total = query_pdf_page_count(pdf_path);
    let page1_pngs = render_pdf_range(pdf_path, &work_dir.join("p1"), 1, 1)?;
    let mut pages = decode_pdf_pngs(&page1_pngs, 1)?;

    if known_total == Some(1) || MAX_INLINE_PDF_PAGES <= 1 {
        let total_pages = known_total.unwrap_or(pages.len() as i32).max(pages.len() as i32);
        return Ok(RenderedPdf {
            truncated: (pages.len() as i32) < total_pages,
            pages,
            total_pages,
            cached_path: cached_path.map(Path::to_path_buf),
        });
    }

    on_first_page(RenderedPdf {
        pages: pages.clone(),
        total_pages: known_total.unwrap_or(pages.len() as i32).max(pages.len() as i32),
        truncated: false,
        cached_path: cached_path.map(Path::to_path_buf),
    });

    let last_target = known_total.map_or(MAX_INLINE_PDF_PAGES as i32, |n| n.min(MAX_INLINE_PDF_PAGES as i32));
    if last_target >= 2 {
        match render_pdf_range(pdf_path, &work_dir.join("rest"), 2, last_target) {
            Ok(rest_pngs) => {
                let mut rest_pages = decode_pdf_pngs(&rest_pngs, 2)?;
                pages.append(&mut rest_pages);
            }
            // When pdfinfo is absent, a 1-page PDF naturally yields no pages in 2..=N.
            Err(_) if known_total.is_none() => {}
            Err(err) => return Err(err),
        }
    }

    let total_pages = known_total.unwrap_or(pages.len() as i32).max(pages.len() as i32);
    let truncated = (pages.len() as i32) < total_pages;

    Ok(RenderedPdf {
        pages,
        total_pages,
        truncated,
        cached_path: cached_path.map(Path::to_path_buf),
    })
}

#[cfg(test)]
pub(super) fn render_pdf_pages(bytes: &[u8], cached_path: Option<&Path>) -> Result<RenderedPdf, String> {
    render_pdf_pages_progressive(bytes, cached_path, |_| {})
}
