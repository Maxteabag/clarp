//! Right-hand slide-in Artifacts side panel (`artifact_panel.slint`).
//!
//! Opens reports, documents, plans, research, HTML forms/reports, inline PDFs,
//! images, code blocks, tables, long messages, and the active chat's artifacts
//! list docked alongside the live chat workspace so the user can keep talking
//! to the agent while reading.

use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::time::Duration;

use serde_json::Value;
use slint::{ComponentHandle, Model, ModelRc, SharedString, VecModel};

use crate::panel_webview::{self, MountOutcome, PreviewBounds};
use crate::{
    App, AppWindow, ArtifactPanelBridge, CitationChip, LinkHints, MessageBlock, MessageImage,
    PanelArtifactItem, PanelDiffLine, PanelFileDiffItem, PanelSourceItem, PanelTerminalEntry,
    PanelVersionItem, PdfPageItem, PlaybackBridge, TableRow,
};

const MAX_INLINE_PDF_PAGES: usize = 40;
const PDF_PAGE_MAX_SIDE: u32 = 2048;

mod canvas;
mod citations;
mod pdf;
mod zoom;
#[cfg(test)]
mod tests;

pub use canvas::{compute_unified_diff, excerpt_around_offset, format_steer_prompt};
pub use citations::{
    extract_citations, message_sources_chips, message_sources_count, open_message_sources,
    open_source_target, parse_file_url, sync_aux_tabs, update_pane_citations,
};
pub use pdf::{open_pdf, settle_inline_fetches};
pub use zoom::{
    normalize_zoom, pointer_in_panel, set_zoom, should_handle_zoom, step_zoom, zoom_in,
    zoom_label, zoom_out, zoom_reset,
};

use canvas::{
    clear_canvas_versions, init_canvas_content, on_canvas_edit_changed, revert_canvas_edit,
    run_export_action, save_canvas_edit, select_canvas_version, steer_canvas,
    step_canvas_version, toggle_canvas_edit,
};
use pdf::{open_image_file, show_inline_summary};

#[derive(Clone, Default)]
struct MessageContext {
    session: String,
    message_id: String,
    markdown: String,
}

/// One extracted citation reference (web URL or local `file://` line range)
/// collected from an assistant reply for inline chips and the Sources drawer.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Citation {
    pub kind: String,
    pub label: String,
    pub title: String,
    pub snippet: String,
    pub target: String,
}

/// One revision snapshot tracked inside the Living Canvas version history.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CanvasRevision {
    pub version: i32,
    pub label: String,
    pub summary: String,
    pub stamp: String,
    pub text: String,
}

/// One line in a unified diff comparing two Living Canvas revisions.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DiffLine {
    pub kind: &'static str,
    pub line_no: String,
    pub text: String,
}

#[derive(Clone)]
struct CachedPdfPage {
    number: i32,
    image: slint::Image,
    width: f32,
    height: f32,
}

#[derive(Clone)]
enum PdfCacheEntry {
    Loading,
    Rendering {
        cached_path: Option<PathBuf>,
    },
    Ready {
        pages: Vec<CachedPdfPage>,
        total_pages: i32,
        truncated: bool,
        cached_path: Option<PathBuf>,
    },
    Failed {
        error: String,
        cached_path: Option<PathBuf>,
    },
}

#[derive(Clone)]
struct RenderedPdfPage {
    number: i32,
    pixels: slint::SharedPixelBuffer<slint::Rgba8Pixel>,
    width: f32,
    height: f32,
}

struct RenderedPdf {
    pages: Vec<RenderedPdfPage>,
    total_pages: i32,
    truncated: bool,
    cached_path: Option<PathBuf>,
}

#[derive(Clone)]
struct PendingInlineFetch {
    artifact_id: String,
    purpose: &'static str,
    file_name: String,
    cache_key: String,
}

/// How an artifact item should open when selected inside `ArtifactSidePanel`
/// (from the Artifacts list or via Next/Prev stepping). Every route stays
/// inline inside the side panel and never auto-spawns an external window.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum PanelRoute {
    Report,
    Pdf,
    ImageFile,
    Summary,
}

thread_local! {
    /// The artifact_id currently displayed in the panel ("" when showing a
    /// code/table block, a message, or the chat artifacts list).
    static CURRENT_ID: RefCell<String> = const { RefCell::new(String::new()) };
    /// Whether the currently displayed panel item is an HTML / SVG artifact
    /// eligible for the lazy embedded WebView.
    static CURRENT_IS_HTML: Cell<bool> = const { Cell::new(false) };
    /// Cached local path for the currently displayed PDF/file artifact, used
    /// only when the user explicitly clicks "Open in external app".
    static CURRENT_EXTERNAL_PATH: RefCell<Option<PathBuf>> = const { RefCell::new(None) };
    /// Context for the chat message currently inspected in the panel (so the
    /// header "Save as artifact" button can save it).
    static CURRENT_MESSAGE: RefCell<Option<MessageContext>> = const { RefCell::new(None) };
    /// Last reported logical preview body bounds from `ArtifactSidePanel`.
    static PREVIEW_BOUNDS: Cell<PreviewBounds> = const { Cell::new(PreviewBounds { x: 0.0, y: 0.0, width: 0.0, height: 0.0 }) };
    /// Last reported logical outer bounds of `ArtifactSidePanel` (for accurate
    /// Ctrl+wheel zoom routing wherever the artifact pane is moved).
    static PANEL_BOUNDS: Cell<PreviewBounds> = const { Cell::new(PreviewBounds { x: 0.0, y: 0.0, width: 0.0, height: 0.0 }) };
    /// One-shot timer to re-sync bounds after the 180 ms slide animation settles.
    static SETTLE_TIMER: RefCell<Option<slint::Timer>> = const { RefCell::new(None) };
    /// Auto-dismiss timer for the "Saved as artifact" toast.
    static TOAST_TIMER: RefCell<Option<slint::Timer>> = const { RefCell::new(None) };
    /// Ordered artifact_ids currently listed in the panel's switcher.
    static LIST_IDS: RefCell<Vec<String>> = const { RefCell::new(Vec::new()) };
    /// Session whose artifacts list is currently loaded in the panel.
    static LIST_SESSION: RefCell<String> = const { RefCell::new(String::new()) };
    /// Fingerprint of the last synced chat-artifacts list so streaming
    /// `Change::Conversation` ticks skip rebuilding `PanelArtifactItem`s and
    /// re-parsing RFC3339 timestamps when nothing in the list changed.
    static LIST_FINGERPRINT: RefCell<String> = const { RefCell::new(String::new()) };
    /// In-memory cache of rasterized PDFs keyed by `artifact_id + url` (bounded LRU).
    static PDF_CACHE: RefCell<crate::model_sync::LruCache<String, PdfCacheEntry>> =
        RefCell::new(crate::model_sync::LruCache::new(8));
    /// In-memory cache of decoded image file artifacts keyed by `artifact_id + url` (bounded LRU).
    static IMAGE_FILE_CACHE: RefCell<crate::model_sync::LruCache<String, slint::Image>> =
        RefCell::new(crate::model_sync::LruCache::new(24));
    /// In-flight inline fetches for PDFs and image files (`purpose` is `"panel-pdf"` or `"panel-image"`).
    static PENDING_INLINE_FETCHES: RefCell<Vec<PendingInlineFetch>> = const { RefCell::new(Vec::new()) };
    /// Living Canvas revision history keyed by canvas item id.
    static CANVAS_REVISIONS: RefCell<HashMap<String, Vec<CanvasRevision>>> = RefCell::new(HashMap::new());
    /// Active canvas revision key, clean version text, and current editable draft text.
    static CURRENT_CANVAS_KEY: RefCell<String> = const { RefCell::new(String::new()) };
    static CURRENT_CLEAN_TEXT: RefCell<String> = const { RefCell::new(String::new()) };
    static CURRENT_DRAFT_TEXT: RefCell<String> = const { RefCell::new(String::new()) };
    /// Extracted citations per `(pane_id, message_id)` for inline chips and the Sources drawer.
    static MESSAGE_CITATIONS: RefCell<HashMap<(String, String), Vec<Citation>>> = RefCell::new(HashMap::new());
    /// When the user clicks a reply's `Sources (N)` pill, pins that message's
    /// sources in the drawer until the session changes or another source set opens.
    static PINNED_SOURCES: RefCell<Option<(String, Vec<Citation>)>> = const { RefCell::new(None) };
}

pub fn is_open(window: &AppWindow) -> bool {
    window.global::<ArtifactPanelBridge>().get_open()
}

/// Drops cached rasterized PDFs and decoded artifact images when the window is
/// hidden or occluded (preserving the currently displayed artifact if open and
/// any in-flight PDF load/render).
pub(crate) fn trim_caches(window: &AppWindow) {
    let keep_prefix = if is_open(window) {
        CURRENT_ID.with(|id| {
            let id = id.borrow();
            (!id.is_empty()).then(|| format!("{id}\0"))
        })
    } else {
        None
    };
    PDF_CACHE.with(|cache| {
        cache.borrow_mut().retain(|k, entry| {
            matches!(entry, PdfCacheEntry::Loading | PdfCacheEntry::Rendering { .. })
                || keep_prefix.as_deref().is_some_and(|prefix| k.starts_with(prefix))
        });
    });
    IMAGE_FILE_CACHE.with(|cache| match keep_prefix.as_deref() {
        Some(prefix) => cache.borrow_mut().retain(|k, _| k.starts_with(prefix)),
        None => cache.borrow_mut().clear(),
    });
}

pub fn is_fullscreen(window: &AppWindow) -> bool {
    let bridge = window.global::<ArtifactPanelBridge>();
    bridge.get_open() && bridge.get_fullscreen()
}

/// True when `artifact` is a PDF `file` artifact that should render inline in
/// `ArtifactSidePanel` rather than spawning a separate external window.
pub fn is_pdf_artifact(artifact: &Value) -> bool {
    if artifact.get("type").and_then(Value::as_str) != Some("file") {
        return false;
    }
    let mime = artifact
        .get("mime_type")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_ascii_lowercase();
    if mime == "application/pdf" || mime.ends_with("/pdf") {
        return true;
    }
    for key in ["file_name", "url", "title"] {
        if let Some(s) = artifact.get(key).and_then(Value::as_str) {
            let trimmed = s.split('?').next().unwrap_or(s).trim();
            if trimmed.len() >= 4 && trimmed[trimmed.len() - 4..].eq_ignore_ascii_case(".pdf") {
                return true;
            }
        }
    }
    false
}

/// True when `artifact` is a raster image `file` artifact (PNG/JPEG/WebP/GIF/BMP).
pub fn is_image_file_artifact(artifact: &Value) -> bool {
    if artifact.get("type").and_then(Value::as_str) != Some("file") {
        return false;
    }
    let mime = artifact
        .get("mime_type")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_ascii_lowercase();
    if mime.starts_with("image/") && mime != "image/svg+xml" {
        return true;
    }
    for key in ["file_name", "url"] {
        if let Some(s) = artifact.get(key).and_then(Value::as_str) {
            let clean = s.split('?').next().unwrap_or(s).to_ascii_lowercase();
            if [".png", ".jpg", ".jpeg", ".webp", ".gif", ".bmp"]
                .iter()
                .any(|ext| clean.ends_with(ext))
            {
                return true;
            }
        }
    }
    false
}

/// Pure routing decision for opening an artifact inside `ArtifactSidePanel`.
pub(crate) fn panel_route_for_artifact(artifact: &Value, has_detail: bool) -> PanelRoute {
    let kind = artifact.get("type").and_then(Value::as_str).unwrap_or_default();
    if is_pdf_artifact(artifact) {
        return PanelRoute::Pdf;
    }
    if is_image_file_artifact(artifact) {
        return PanelRoute::ImageFile;
    }
    if (matches!(kind, "plan" | "code_change" | "data" | "release") && has_detail)
        || (kind == "plan" && clarp_core::artifact_summary::plan_marker(artifact).is_some())
        || kind == "html_form"
        || artifact
            .as_object()
            .is_some_and(clarp_core::text::artifact_is_viewable_report)
    {
        return PanelRoute::Report;
    }
    PanelRoute::Summary
}

pub fn bind(window: &AppWindow) {
    let bridge = window.global::<ArtifactPanelBridge>();
    bridge.on_close(|| {
        if let (Some(app), Some(window)) = (crate::app(), crate::window()) {
            close(&app, &window);
        }
    });
    bridge.on_toggle_panel(|| {
        if let (Some(app), Some(window)) = (crate::app(), crate::window()) {
            toggle(&app, &window);
        }
    });
    bridge.on_open_chat_artifacts(|session| {
        if let (Some(app), Some(window)) = (crate::app(), crate::window()) {
            open_list(&app, &window, &session);
        }
    });
    bridge.on_select_item(|id| {
        if let (Some(app), Some(window)) = (crate::app(), crate::window()) {
            open_artifact_item(&app, &window, &id);
        }
    });
    bridge.on_step_item(|delta| {
        if let (Some(app), Some(window)) = (crate::app(), crate::window()) {
            step_item(&app, &window, delta);
        }
    });
    bridge.on_show_list(|| {
        if let (Some(app), Some(window)) = (crate::app(), crate::window()) {
            let session = app.active_session();
            show_list(&app, &window, &session);
        }
    });
    bridge.on_open_browser(|| {
        if let Some(window) = crate::window() {
            window.global::<crate::ReportBridge>().invoke_open_browser();
        }
    });
    bridge.on_open_external(|| {
        if let Some(app) = crate::app() {
            open_current_external(&app);
        }
    });
    bridge.on_open_link(|index| {
        crate::updates_view::open_report_link(index);
    });
    bridge.on_link_clicked(|url| {
        crate::open_link(&url);
    });
    bridge.on_image_moved(|delta| {
        if let Some(window) = crate::window() {
            let bridge = window.global::<ArtifactPanelBridge>();
            let count = bridge.get_images().row_count() as i32;
            if count > 0 {
                let next = (bridge.get_image_index() + delta).rem_euclid(count);
                bridge.set_image_index(next);
            }
        }
    });
    bridge.on_tab_changed(|_| {
        if let (Some(app), Some(window)) = (crate::app(), crate::window()) {
            sync_webview(&app, &window);
        }
    });
    bridge.on_fullscreen_changed(|_| {
        if let (Some(app), Some(window)) = (crate::app(), crate::window()) {
            window.invoke_focus_artifact_panel();
            sync_webview(&app, &window);
            schedule_bounds_settle();
        }
    });
    bridge.on_bounds_changed(|x, y, width, height| {
        let bounds = PreviewBounds {
            x: f64::from(x),
            y: f64::from(y),
            width: f64::from(width),
            height: f64::from(height),
        };
        PREVIEW_BOUNDS.with(|b| b.set(bounds));
        if let (Some(app), Some(window)) = (crate::app(), crate::window()) {
            if panel_webview::is_alive() {
                panel_webview::set_bounds(&window, bounds);
            } else {
                sync_webview(&app, &window);
            }
        }
    });
    bridge.on_panel_bounds_changed(|x, y, width, height| {
        PANEL_BOUNDS.with(|b| {
            b.set(PreviewBounds {
                x: f64::from(x),
                y: f64::from(y),
                width: f64::from(width),
                height: f64::from(height),
            });
        });
    });
    bridge.on_sync_webview(|| {
        if let (Some(app), Some(window)) = (crate::app(), crate::window()) {
            sync_webview(&app, &window);
        }
    });
    bridge.on_save_as_artifact(|| {
        if let (Some(app), Some(window)) = (crate::app(), crate::window()) {
            save_current_message_as_artifact(&app, &window);
        }
    });
    bridge.on_zoom_in(|| {
        if let Some(window) = crate::window() {
            zoom_in(&window);
        }
    });
    bridge.on_zoom_out(|| {
        if let Some(window) = crate::window() {
            zoom_out(&window);
        }
    });
    bridge.on_zoom_reset(|| {
        if let Some(window) = crate::window() {
            zoom_reset(&window);
        }
    });
    bridge.on_aux_tab_changed(|tab| {
        if let (Some(app), Some(window)) = (crate::app(), crate::window()) {
            if tab == "jobs" {
                app.engine.borrow_mut().load_background_jobs();
            }
            sync_aux_tabs(&app, &window);
            sync_webview(&app, &window);
        }
    });
    bridge.on_toggle_edit(|| {
        if let (Some(app), Some(window)) = (crate::app(), crate::window()) {
            toggle_canvas_edit(&app, &window);
        }
    });
    bridge.on_edit_changed(|text| {
        if let Some(window) = crate::window() {
            on_canvas_edit_changed(&window, text.as_str());
        }
    });
    bridge.on_save_edit(|| {
        if let (Some(app), Some(window)) = (crate::app(), crate::window()) {
            save_canvas_edit(&app, &window);
        }
    });
    bridge.on_revert_edit(|| {
        if let Some(window) = crate::window() {
            revert_canvas_edit(&window);
        }
    });
    bridge.on_select_version(|idx| {
        if let Some(window) = crate::window() {
            select_canvas_version(&window, idx);
        }
    });
    bridge.on_step_version(|delta| {
        if let Some(window) = crate::window() {
            step_canvas_version(&window, delta);
        }
    });
    bridge.on_steer_canvas(|instruction, send_now| {
        if let (Some(app), Some(window)) = (crate::app(), crate::window()) {
            steer_canvas(&app, &window, instruction.as_str(), send_now);
        }
    });
    bridge.on_export_action(|action| {
        if let (Some(app), Some(window)) = (crate::app(), crate::window()) {
            run_export_action(&app, &window, action.as_str());
        }
    });
    bridge.on_open_file_diff(|artifact_id| {
        if let (Some(app), Some(window)) = (crate::app(), crate::window()) {
            window.global::<ArtifactPanelBridge>().set_aux_tab("canvas".into());
            open_artifact_item(&app, &window, artifact_id.as_str());
        }
    });
    bridge.on_open_aux_job(|job_id| {
        if let (Some(app), Some(window)) = (crate::app(), crate::window()) {
            crate::processes_view::open_job(&app, &window, job_id.as_str(), false);
        }
    });
    bridge.on_open_aux_helper(|session| {
        if let (Some(app), Some(window)) = (crate::app(), crate::window()) {
            crate::processes_view::open_helper(&app, &window, session.as_str());
        }
    });
    bridge.on_stop_aux_work(|kind, id| {
        if let (Some(app), Some(window)) = (crate::app(), crate::window()) {
            crate::processes_view::stop_direct(&app, kind.as_str(), id.as_str());
            crate::pump_now(&app);
            sync_aux_tabs(&app, &window);
        }
    });
    bridge.on_open_interactive_terminal(|| {
        if let Some(app) = crate::app() {
            let session = app.active_session();
            if !session.is_empty() {
                app.engine.borrow_mut().open_agent_terminal(&session);
            }
        }
    });
    bridge.on_open_source(|kind, target| {
        if let (Some(app), Some(window)) = (crate::app(), crate::window()) {
            open_source_target(&app, &window, kind.as_str(), target.as_str());
        }
    });
}

fn schedule_bounds_settle() {
    let timer = slint::Timer::default();
    timer.start(slint::TimerMode::SingleShot, Duration::from_millis(210), || {
        if let (Some(app), Some(window)) = (crate::app(), crate::window()) {
            sync_webview(&app, &window);
        }
    });
    SETTLE_TIMER.with(|t| *t.borrow_mut() = Some(timer));
}

fn clear_pdf_bridge(bridge: &ArtifactPanelBridge<'_>) {
    crate::model_sync::clear_model_rc(&bridge.get_pdf_pages(), |m| bridge.set_pdf_pages(m));
    if bridge.get_pdf_page_count() != 0 {
        bridge.set_pdf_page_count(0);
    }
    if !bridge.get_pdf_status().is_empty() {
        bridge.set_pdf_status(SharedString::new());
    }
    if !bridge.get_pdf_error().is_empty() {
        bridge.set_pdf_error(SharedString::new());
    }
    if bridge.get_pdf_truncated() {
        bridge.set_pdf_truncated(false);
    }
}

/// Reconciles the lazy embedded `wry` WebView with the side panel's state,
/// active tab, `inpanelwebview` setting / interaction mode, and covering
/// Slint overlays.
pub fn sync_webview(app: &App, window: &AppWindow) {
    let bridge = window.global::<ArtifactPanelBridge>();
    let open = bridge.get_open();
    let is_report_mode = bridge.get_mode() == "report";
    let is_html = CURRENT_IS_HTML.with(|h| h.get());
    let artifact_id = CURRENT_ID.with(|c| c.borrow().clone());
    let enabled = clarp_core::prefs::in_panel_webview_enabled(app.engine.borrow().settings());

    let should_exist = open && is_report_mode && is_html && !artifact_id.is_empty() && enabled;
    if !should_exist {
        panel_webview::teardown();
        if bridge.get_webview_active() {
            bridge.set_webview_active(false);
        }
        if !bridge.get_webview_hint().is_empty() {
            bridge.set_webview_hint(SharedString::new());
        }
        return;
    }

    let on_preview_tab =
        bridge.get_aux_tab() == "canvas" && bridge.get_tab() == "preview" && !bridge.get_editing();
    let overlay = app.overlay.borrow().clone();
    let covered = panel_webview::is_covered(
        &overlay,
        window.get_switcher_open(),
        window.get_surface().as_str(),
        window.global::<PlaybackBridge>().get_fullscreen(),
        window.global::<LinkHints>().get_active(),
    );
    let visible = on_preview_tab && !covered;

    let url = if visible || panel_webview::is_alive() {
        crate::artifacts_view::serve_html_url(app, &artifact_id).unwrap_or_default()
    } else {
        String::new()
    };
    let bounds = PREVIEW_BOUNDS.with(|b| b.get());
    let zoom = f64::from(normalize_zoom(bridge.get_zoom()));
    let outcome = panel_webview::sync(window, should_exist && (!url.is_empty() || !visible), visible, &url, bounds, zoom);
    let (next_active, next_hint) = match outcome {
        MountOutcome::Active => (true, ""),
        MountOutcome::Hidden | MountOutcome::TornDown => (false, ""),
        MountOutcome::Fallback(hint) => (false, hint),
    };
    if bridge.get_webview_active() != next_active {
        bridge.set_webview_active(next_active);
    }
    if bridge.get_webview_hint() != next_hint {
        bridge.set_webview_hint(next_hint.into());
    }
}

/// Shows a transient confirmation toast (e.g. "Saved as artifact").
pub fn show_save_toast(window: &AppWindow, text: &str) {
    let bridge = window.global::<ArtifactPanelBridge>();
    bridge.set_save_toast(text.into());
    let timer = slint::Timer::default();
    timer.start(slint::TimerMode::SingleShot, Duration::from_millis(2200), || {
        if let Some(window) = crate::window() {
            window.global::<ArtifactPanelBridge>().set_save_toast(SharedString::new());
        }
    });
    TOAST_TIMER.with(|t| *t.borrow_mut() = Some(timer));
}

/// Saves an assistant message from a chat pane as a persistent `document`
/// artifact via `POST /artifacts`.
pub fn save_message_as_artifact(app: &Rc<App>, window: &AppWindow, pane_id: &str, message_id: &str) {
    let session = app.session_of(pane_id);
    if session.is_empty() {
        return;
    }
    let Some(markdown) = crate::select_text::message_text(app, pane_id, message_id) else {
        return;
    };
    if app.engine.borrow_mut().save_answer_as_artifact(&session, message_id, &markdown) {
        // i18n: toast shown after saving an assistant answer as an artifact
        show_save_toast(window, &clarp_core::tr!("Saved as artifact"));
        crate::pump_now(app);
    }
}

fn save_current_message_as_artifact(app: &Rc<App>, window: &AppWindow) {
    let ctx = CURRENT_MESSAGE.with(|m| m.borrow().clone());
    let Some(ctx) = ctx else { return };
    if app.engine.borrow_mut().save_answer_as_artifact(&ctx.session, &ctx.message_id, &ctx.markdown) {
        let bridge = window.global::<ArtifactPanelBridge>();
        bridge.set_saved_artifact(true);
        // i18n: toast shown after saving an assistant answer as an artifact
        show_save_toast(window, &clarp_core::tr!("Saved as artifact"));
        crate::pump_now(app);
    }
}

fn open_current_external(app: &App) {
    let cached = CURRENT_EXTERNAL_PATH.with(|p| p.borrow().clone());
    if let Some(path) = cached.filter(|p| p.exists()) {
        if let Err(err) = crate::artifacts_view::open_cached_file_externally(&path) {
            eprintln!("clarp-slint: could not open cached artifact externally: {err}");
        }
        return;
    }
    let id = CURRENT_ID.with(|c| c.borrow().clone());
    if !id.is_empty() {
        crate::artifacts_view::open_artifact_externally(app, &id);
    }
}

fn kind_badge(artifact: &Value) -> String {
    if is_pdf_artifact(artifact) {
        return "PDF".into();
    }
    if is_image_file_artifact(artifact) {
        return "IMAGE".into();
    }
    let raw = artifact.get("type").and_then(Value::as_str).unwrap_or_default();
    match raw {
        "html_form" => {
            if artifact.get("mode").and_then(Value::as_str) == Some("report")
                || artifact.get("payload").and_then(|p| p.get("mode")).and_then(Value::as_str) == Some("report")
            {
                "REPORT".into()
            } else {
                "HTML".into()
            }
        }
        "report" | "document" => "REPORT".into(),
        "plan" => "PLAN".into(),
        "research" => "RESEARCH".into(),
        "code_change" => "DIFF".into(),
        "data" => "TABLE".into(),
        "release" => "RELEASE".into(),
        "file" => "FILE".into(),
        "media" | "image" => "IMAGE".into(),
        "video" => "VIDEO".into(),
        "audio" => "AUDIO".into(),
        "decision" => "DECISION".into(),
        "question" => "QUESTION".into(),
        "" => "ARTIFACT".into(),
        other => other.to_ascii_uppercase(),
    }
}

fn artifact_summary(artifact: &Value) -> String {
    for key in ["summary", "subtitle", "description", "status"] {
        if let Some(s) = artifact.get(key).and_then(Value::as_str) {
            let line = crate::view::one_line(s);
            if !line.is_empty() {
                return line;
            }
        }
    }
    String::new()
}

fn artifact_stamp(artifact: &Value) -> String {
    let ts = artifact
        .get("updated_at")
        .or_else(|| artifact.get("created_at"))
        .and_then(Value::as_str)
        .unwrap_or_default();
    if ts.is_empty() {
        return String::new();
    }
    chrono::DateTime::parse_from_rfc3339(ts)
        .map(|t| t.with_timezone(&chrono::Local).format("%H:%M").to_string())
        .unwrap_or_default()
}

fn format_file_size(bytes: i64) -> String {
    if bytes >= 1 << 20 {
        format!("{:.1} MB", bytes as f64 / f64::from(1 << 20))
    } else if bytes > 0 {
        format!("{:.1} KB", bytes as f64 / 1024.0)
    } else {
        String::new()
    }
}

/// Lightweight fingerprint for `sync_chat_artifacts` so repeated streaming
/// updates skip allocating `PanelArtifactItem` rows and parsing timestamps
/// when the chat's artifact list and active selection are unchanged.
fn list_fingerprint(session: &str, current: &str, artifacts: &[Value]) -> String {
    use std::fmt::Write;
    let mut out = String::with_capacity(64 + artifacts.len() * 32);
    let _ = write!(out, "{session}\0{current}\0{}", artifacts.len());
    for a in artifacts {
        let id = a.get("artifact_id").and_then(Value::as_str).unwrap_or_default();
        if id.is_empty() {
            continue;
        }
        let kind = a.get("type").and_then(Value::as_str).unwrap_or_default();
        let title = a.get("title").and_then(Value::as_str).unwrap_or_default();
        let file_name = a.get("file_name").and_then(Value::as_str).unwrap_or_default();
        let summary = a.get("summary").and_then(Value::as_str).unwrap_or_default();
        let status = a.get("status").and_then(Value::as_str).unwrap_or_default();
        let ts = a.get("updated_at").or_else(|| a.get("created_at")).and_then(Value::as_str).unwrap_or_default();
        let _ = write!(out, "\x1f{id}\x1e{kind}\x1e{title}\x1e{file_name}\x1e{summary}\x1e{status}\x1e{ts}");
    }
    out
}

/// Lightweight background sync when the side panel is closed: keeps the
/// nav-rail artifact badge count current without allocating `PanelArtifactItem`
/// rows or instantiating hidden list widgets on every conversation update.
pub fn sync_chat_artifacts_if_open(app: &App, window: &AppWindow) {
    let bridge = window.global::<ArtifactPanelBridge>();
    if bridge.get_open() {
        sync_chat_artifacts(app, window);
        sync_aux_tabs(app, window);
        return;
    }
    LIST_FINGERPRINT.with(|fp| fp.borrow_mut().clear());
    let session = app.active_session();
    let total = if session.is_empty() {
        0
    } else {
        app.engine.borrow().artifact_count_for_session(&session) as i32
    };
    if bridge.get_total_count() != total {
        bridge.set_total_count(total);
    }
    crate::model_sync::clear_model_rc(&bridge.get_items(), |m| bridge.set_items(m));
}

/// Refreshes the side panel's chat-artifacts list and switcher counts for the
/// active session.
pub fn sync_chat_artifacts(app: &App, window: &AppWindow) {
    let session = app.active_session();
    let artifacts = if session.is_empty() {
        Vec::new()
    } else {
        app.engine.borrow().artifacts_for_session(&session)
    };
    let current = CURRENT_ID.with(|c| c.borrow().clone());
    let fp = list_fingerprint(&session, &current, &artifacts);
    let bridge = window.global::<ArtifactPanelBridge>();
    let cached_len = LIST_IDS.with(|l| l.borrow().len());
    if LIST_FINGERPRINT.with(|last| *last.borrow() == fp)
        && bridge.get_items().row_count() == cached_len
    {
        return;
    }
    let mut ids = Vec::with_capacity(artifacts.len());
    let mut items = Vec::with_capacity(artifacts.len());
    let mut current_index: i32 = -1;
    // Newest first (`artifacts_for_session` is already ordered newest-first).
    for (idx, a) in artifacts.iter().enumerate() {
        let id = a.get("artifact_id").and_then(Value::as_str).unwrap_or_default().to_owned();
        if id.is_empty() {
            continue;
        }
        let title = if a.get("type").and_then(Value::as_str) == Some("file") {
            a.get("file_name")
                .or_else(|| a.get("title"))
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .unwrap_or(&id)
                .to_owned()
        } else {
            a.get("title")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .unwrap_or(&id)
                .to_owned()
        };
        let active = !current.is_empty() && id == current;
        if active {
            current_index = idx as i32;
        }
        ids.push(id.clone());
        items.push(PanelArtifactItem {
            id: id.into(),
            kind: kind_badge(a).into(),
            title: title.into(),
            summary: artifact_summary(a).into(),
            stamp: artifact_stamp(a).into(),
            active,
        });
    }
    let total = items.len() as i32;
    LIST_IDS.with(|l| *l.borrow_mut() = ids);
    LIST_SESSION.with(|s| *s.borrow_mut() = session);
    LIST_FINGERPRINT.with(|last| *last.borrow_mut() = fp);
    crate::model_sync::sync_model_rc(&bridge.get_items(), items, |m| bridge.set_items(m));
    if bridge.get_total_count() != total {
        bridge.set_total_count(total);
    }
    if bridge.get_current_index() != current_index {
        bridge.set_current_index(current_index);
    }
    let clamped = if total <= 0 {
        -1
    } else if current_index >= 0 {
        current_index
    } else {
        bridge.get_selected_index().clamp(0, total - 1)
    };
    if bridge.get_selected_index() != clamped {
        bridge.set_selected_index(clamped);
    }
}

/// Handles keyboard navigation while the right-hand Artifacts panel has focus
/// (or is fullscreen). Returns `false` for scroll/link/global keys so the
/// panel's `FocusScope` or global shortcuts handle them normally.
pub fn key(app: &Rc<App>, window: &AppWindow, chord: &str) -> bool {
    let bridge = window.global::<ArtifactPanelBridge>();
    if !bridge.get_open() {
        return false;
    }
    if bridge.get_editing() {
        if chord == "Escape" {
            bridge.set_editing(false);
            sync_webview(app, window);
            return true;
        }
        return false;
    }
    if bridge.get_aux_tab() != "canvas" {
        if chord == "Escape" {
            close(app, window);
            return true;
        }
        return false;
    }
    let mode = bridge.get_mode();
    let total = LIST_IDS.with(|l| l.borrow().len()) as i32;
    if mode == "list" {
        let cur = bridge.get_selected_index();
        match chord {
            "Up" | "K" if total > 0 => {
                bridge.set_selected_index((cur - 1).clamp(0, total - 1));
                return true;
            }
            "Down" | "J" if total > 0 => {
                let next = if cur < 0 { 0 } else { (cur + 1).clamp(0, total - 1) };
                bridge.set_selected_index(next);
                return true;
            }
            "Home" | "G" if total > 0 => {
                bridge.set_selected_index(0);
                return true;
            }
            "End" | "Shift+G" if total > 0 => {
                bridge.set_selected_index(total - 1);
                return true;
            }
            "Return" | "Right" | "Space" if total > 0 => {
                let idx = cur.clamp(0, total - 1) as usize;
                let id = LIST_IDS.with(|l| l.borrow().get(idx).cloned());
                if let Some(id) = id {
                    open_artifact_item(app, window, &id);
                    return true;
                }
            }
            "Escape" => {
                close(app, window);
                return true;
            }
            _ => {}
        }
        return false;
    }
    match chord {
        "Left" => {
            if mode == "image" && bridge.get_images().row_count() > 1 {
                bridge.invoke_image_moved(-1);
                return true;
            }
            if total > 1 {
                step_item(app, window, -1);
                return true;
            }
        }
        "Right" => {
            if mode == "image" && bridge.get_images().row_count() > 1 {
                bridge.invoke_image_moved(1);
                return true;
            }
            if total > 1 {
                step_item(app, window, 1);
                return true;
            }
        }
        "Backspace" if total > 0 => {
            let session = app.active_session();
            show_list(app, window, &session);
            return true;
        }
        "B" if bridge.get_browser() => {
            bridge.invoke_open_browser();
            return true;
        }
        "1" | "2" | "3" | "4" | "5" | "6" | "7" | "8" | "9" if bridge.get_links() > 0 => {
            if let Ok(n) = chord.parse::<i32>() {
                bridge.invoke_open_link(n - 1);
                return true;
            }
        }
        "Escape" => {
            close(app, window);
            return true;
        }
        _ => {}
    }
    false
}

/// Toggles the right-hand Artifacts panel from the NavRail button.
pub fn toggle(app: &App, window: &AppWindow) {
    let bridge = window.global::<ArtifactPanelBridge>();
    if bridge.get_open() {
        close(app, window);
    } else {
        let session = app.active_session();
        show_list(app, window, &session);
    }
}

/// Opens the chat's Artifacts list in the right-hand side panel (or toggles it
/// closed if already open showing the list for the same session).
pub fn open_list(app: &App, window: &AppWindow, session: &str) {
    let bridge = window.global::<ArtifactPanelBridge>();
    let same = LIST_SESSION.with(|s| s.borrow().as_str() == session);
    if bridge.get_open() && bridge.get_mode() == "list" && same {
        close(app, window);
        return;
    }
    show_list(app, window, session);
}

fn show_list(app: &App, window: &AppWindow, session: &str) {
    crate::updates_view::clear_current_report();
    CURRENT_ID.with(|c| c.borrow_mut().clear());
    CURRENT_IS_HTML.with(|h| h.set(false));
    CURRENT_EXTERNAL_PATH.with(|p| *p.borrow_mut() = None);
    CURRENT_MESSAGE.with(|m| *m.borrow_mut() = None);
    let name = if session.is_empty() {
        String::new()
    } else {
        app.engine.borrow().chat_name(session)
    };
    let prior_index = window.global::<ArtifactPanelBridge>().get_current_index();
    let bridge = window.global::<ArtifactPanelBridge>();
    bridge.set_aux_tab("canvas".into());
    bridge.set_mode("list".into());
    bridge.set_tab("preview".into());
    bridge.set_editing(false);
    bridge.set_editable(false);
    bridge.set_dirty(false);
    bridge.set_edit_text(SharedString::new());
    clear_canvas_versions(&bridge);
    bridge.set_kind("ARTIFACTS".into());
    // i18n: artifact side panel title when listing a chat's artifacts
    bridge.set_title(clarp_core::tr!("Artifacts").into());
    bridge.set_subtitle(name.into());
    bridge.set_has_source(false);
    bridge.set_source_text(SharedString::new());
    bridge.set_copy_text(SharedString::new());
    bridge.set_browser(false);
    bridge.set_can_open_external(false);
    bridge.set_links(0);
    bridge.set_can_save_artifact(false);
    bridge.set_saved_artifact(false);
    bridge.set_fullscreen(false);
    clear_pdf_bridge(&bridge);
    sync_chat_artifacts(app, window);
    sync_aux_tabs(app, window);
    let total = bridge.get_total_count();
    if total > 0 {
        let initial = if prior_index >= 0 { prior_index.clamp(0, total - 1) } else { 0 };
        bridge.set_selected_index(initial);
    }
    mark_panel_open(app, window);
    window.invoke_focus_artifact_panel();
    sync_webview(app, window);
}

/// Marks the artifact panel open and ensures a first-class Artifact pane exists
/// in the workspace split tree (by default split directly to the right of the
/// pane from which the artifact was opened).
fn mark_panel_open(app: &App, window: &AppWindow) {
    let bridge = window.global::<ArtifactPanelBridge>();
    bridge.set_open(true);
    if window.get_surface() == "chats" {
        let (opener, had) = {
            let engine = app.engine.borrow();
            let active = engine.panes().active_pane_id().to_owned();
            let opener = if engine.panes().active_is_artifact() { String::new() } else { active };
            (opener, engine.panes().find_artifact_pane().is_some())
        };
        app.engine.borrow_mut().with_panes(|p| {
            p.open_artifact_pane(&opener);
        });
        if !had {
            let changes = app.engine.borrow_mut().pump();
            if !changes.is_empty() {
                app.refresh_panes(window, &changes);
            }
        }
    }
}

fn find_artifact(app: &App, id: &str) -> Option<Value> {
    let engine = app.engine.borrow();
    if let Some(a) = engine.artifact_by_id(id) {
        return Some(a);
    }
    let session = app.active_session();
    if session.is_empty() {
        return None;
    }
    engine
        .artifacts_for_session(&session)
        .into_iter()
        .find(|a| a.get("artifact_id").and_then(Value::as_str) == Some(id))
}

fn open_artifact_item(app: &App, window: &AppWindow, id: &str) {
    let Some(artifact) = find_artifact(app, id) else { return };
    let has_detail = crate::artifacts_view::detail(app, id).is_some();
    match panel_route_for_artifact(&artifact, has_detail) {
        PanelRoute::Pdf => open_pdf(app, window, id),
        PanelRoute::ImageFile => open_image_file(app, window, id),
        PanelRoute::Report => crate::updates_view::open_report(app, window, id),
        PanelRoute::Summary => show_inline_summary(app, window, &artifact),
    }
}

fn step_item(app: &App, window: &AppWindow, delta: i32) {
    let ids = LIST_IDS.with(|l| l.borrow().clone());
    if ids.is_empty() {
        return;
    }
    let bridge = window.global::<ArtifactPanelBridge>();
    let cur = bridge.get_current_index();
    let next = if cur < 0 {
        0
    } else {
        (cur + delta).rem_euclid(ids.len() as i32)
    };
    if let Some(id) = ids.get(next as usize) {
        open_artifact_item(app, window, id);
    }
}

/// Displays a PDF file artifact inline inside `ArtifactSidePanel` without
/// spawning any external window.

/// Displays a report / document / plan / research / HTML summary in the
/// right-hand slide-in side panel.
#[allow(clippy::too_many_arguments)]
pub fn show_report(
    app: &App,
    window: &AppWindow,
    artifact_id: &str,
    title: &str,
    summary: &str,
    kind: &str,
    html: bool,
    browser: bool,
    links: i32,
    blocks: ModelRc<MessageBlock>,
    raw_source: &str,
) {
    CURRENT_ID.with(|c| *c.borrow_mut() = artifact_id.to_owned());
    CURRENT_IS_HTML.with(|h| h.set(html));
    CURRENT_EXTERNAL_PATH.with(|p| *p.borrow_mut() = None);
    let is_message = kind.eq_ignore_ascii_case("message");
    if !is_message {
        CURRENT_MESSAGE.with(|m| *m.borrow_mut() = None);
    }
    let badge = if !kind.is_empty() {
        kind.to_ascii_uppercase()
    } else if html {
        "HTML".into()
    } else {
        "REPORT".into()
    };
    let bridge = window.global::<ArtifactPanelBridge>();
    bridge.set_aux_tab("canvas".into());
    bridge.set_mode("report".into());
    bridge.set_tab("preview".into());
    bridge.set_kind(badge.into());
    bridge.set_title(if title.is_empty() { clarp_core::tr!("Report").into() } else { title.into() });
    bridge.set_subtitle(summary.into());
    bridge.set_has_source(!raw_source.is_empty());
    bridge.set_source_text(raw_source.into());
    bridge.set_copy_text(raw_source.into());
    bridge.set_browser(browser);
    bridge.set_can_open_external(false);
    bridge.set_links(links);
    bridge.set_can_save_artifact(is_message);
    bridge.set_saved_artifact(false);
    if bridge.get_blocks() != blocks {
        bridge.set_blocks(blocks);
    }
    let canvas_key = if !artifact_id.is_empty() {
        format!("art:{artifact_id}")
    } else if is_message {
        CURRENT_MESSAGE.with(|m| {
            m.borrow()
                .as_ref()
                .map(|c| format!("msg:{}", c.message_id))
                .unwrap_or_else(|| format!("report:{title}"))
        })
    } else {
        format!("report:{title}")
    };
    init_canvas_content(&bridge, &canvas_key, raw_source);
    clear_pdf_bridge(&bridge);
    sync_chat_artifacts(app, window);
    sync_aux_tabs(app, window);
    mark_panel_open(app, window);
    window.invoke_focus_artifact_panel();
    sync_webview(app, window);
    if html {
        schedule_bounds_settle();
    }
}

/// Displays a code block or table in the right-hand slide-in side panel.
pub fn show_block(
    app: &App,
    window: &AppWindow,
    block: MessageBlock,
    head: TableRow,
    body: ModelRc<TableRow>,
) {
    crate::updates_view::clear_current_report();
    CURRENT_ID.with(|c| c.borrow_mut().clear());
    CURRENT_IS_HTML.with(|h| h.set(false));
    CURRENT_EXTERNAL_PATH.with(|p| *p.borrow_mut() = None);
    CURRENT_MESSAGE.with(|m| *m.borrow_mut() = None);
    let is_code = block.kind == "code";
    let bridge = window.global::<ArtifactPanelBridge>();
    bridge.set_aux_tab("canvas".into());
    bridge.set_wrap(true);
    bridge.set_browser(false);
    bridge.set_can_open_external(false);
    bridge.set_links(0);
    bridge.set_can_save_artifact(false);
    bridge.set_saved_artifact(false);
    clear_pdf_bridge(&bridge);
    if is_code {
        let lang = block.language.as_str();
        let badge = if lang.is_empty() { "CODE".to_owned() } else { lang.to_ascii_uppercase() };
        let title = if lang.is_empty() { clarp_core::tr!("Code") } else { lang.to_owned() };
        let text = block.text.clone();
        bridge.set_mode("code".into());
        bridge.set_tab("source".into());
        bridge.set_kind(badge.into());
        bridge.set_title(title.clone().into());
        bridge.set_subtitle(SharedString::new());
        bridge.set_has_source(false);
        bridge.set_source_text(text.clone());
        bridge.set_copy_text(text.clone());
        bridge.set_code_block(block);
        let key = format!("code:{title}:{}", text.len());
        init_canvas_content(&bridge, &key, text.as_str());
    } else {
        let source = block.source.clone();
        bridge.set_mode("table".into());
        bridge.set_tab("preview".into());
        bridge.set_kind("TABLE".into());
        // i18n: artifact side panel title for an expanded Markdown table
        bridge.set_title(clarp_core::tr!("Table").into());
        bridge.set_subtitle(SharedString::new());
        bridge.set_has_source(!source.is_empty());
        bridge.set_source_text(source.clone());
        bridge.set_copy_text(source.clone());
        bridge.set_code_block(block);
        bridge.set_table_head(head);
        bridge.set_table_body(body);
        let key = format!("table:{}", source.len());
        init_canvas_content(&bridge, &key, source.as_str());
    }
    sync_chat_artifacts(app, window);
    sync_aux_tabs(app, window);
    mark_panel_open(app, window);
    window.invoke_focus_artifact_panel();
    sync_webview(app, window);
}

/// Opens a message (or its primary artifact) in the right-hand slide-in side panel.
pub fn open_message(app: &App, window: &AppWindow, pane_id: &str, message_id: &str) {
    let session = app.session_of(pane_id);
    if session.is_empty() {
        return;
    }
    // If the message has an attached viewable artifact, open that directly.
    let session_artifacts = app.engine.borrow().artifacts_for_session(&session);
    if let Some(art) = session_artifacts.iter().find(|a| {
        a.get("message_id").and_then(Value::as_str) == Some(message_id)
            && (is_pdf_artifact(a)
                || a.as_object().is_some_and(clarp_core::text::artifact_is_viewable_report)
                || matches!(a.get("type").and_then(Value::as_str), Some("plan" | "code_change" | "data" | "release" | "html_form")))
    }) {
        if let Some(id) = art.get("artifact_id").and_then(Value::as_str) {
            open_artifact_item(app, window, id);
            return;
        }
    }
    let Some(raw) = crate::select_text::message_text(app, pane_id, message_id) else {
        return;
    };
    let title = app.engine.borrow().chat_name(&session);
    let blocks: Vec<MessageBlock> = crate::view::coalesce_plain_prose(
        clarp_engine::blocks::blocks(&raw)
            .iter()
            .map(|b| crate::view::message_block(b, false))
            .collect(),
    );
    CURRENT_MESSAGE.with(|m| {
        *m.borrow_mut() = Some(MessageContext {
            session: session.clone(),
            message_id: message_id.to_owned(),
            markdown: raw.clone(),
        });
    });
    show_report(
        app,
        window,
        "",
        &title,
        "",
        "MESSAGE",
        false,
        false,
        0,
        ModelRc::new(VecModel::from(blocks)),
        &raw,
    );
    window.invoke_focus_report();
}

fn reset_closed_panel(window: &AppWindow) {
    crate::updates_view::clear_current_report();
    let bridge = window.global::<ArtifactPanelBridge>();
    if bridge.get_open() {
        bridge.set_open(false);
    }
    if bridge.get_fullscreen() {
        bridge.set_fullscreen(false);
    }
    if bridge.get_can_save_artifact() {
        bridge.set_can_save_artifact(false);
    }
    if bridge.get_saved_artifact() {
        bridge.set_saved_artifact(false);
    }
    if bridge.get_can_open_external() {
        bridge.set_can_open_external(false);
    }
    if bridge.get_webview_active() {
        bridge.set_webview_active(false);
    }
    if !bridge.get_webview_hint().is_empty() {
        bridge.set_webview_hint(SharedString::new());
    }
    if !bridge.get_source_text().is_empty() {
        bridge.set_source_text(SharedString::new());
    }
    if !bridge.get_copy_text().is_empty() {
        bridge.set_copy_text(SharedString::new());
    }
    bridge.set_editing(false);
    bridge.set_editable(false);
    bridge.set_dirty(false);
    bridge.set_edit_text(SharedString::new());
    bridge.set_steer_instruction(SharedString::new());
    bridge.set_cursor_offset(0);
    clear_canvas_versions(&bridge);
    clear_pdf_bridge(&bridge);
    crate::model_sync::clear_model_rc(&bridge.get_blocks(), |m| bridge.set_blocks(m));
    crate::model_sync::clear_model_rc(&bridge.get_images(), |m| bridge.set_images(m));
    crate::model_sync::clear_model_rc(&bridge.get_table_body(), |m| bridge.set_table_body(m));
    crate::model_sync::clear_model_rc(&bridge.get_items(), |m| bridge.set_items(m));
    crate::model_sync::clear_model_rc(&bridge.get_file_diffs(), |m| bridge.set_file_diffs(m));
    crate::model_sync::clear_model_rc(&bridge.get_aux_jobs(), |m| bridge.set_aux_jobs(m));
    crate::model_sync::clear_model_rc(&bridge.get_aux_helpers(), |m| bridge.set_aux_helpers(m));
    crate::model_sync::clear_model_rc(&bridge.get_terminal_entries(), |m| bridge.set_terminal_entries(m));
    crate::model_sync::clear_model_rc(&bridge.get_source_items(), |m| bridge.set_source_items(m));
    let report = window.global::<crate::ReportBridge>();
    crate::model_sync::clear_model_rc(&report.get_blocks(), |m| report.set_blocks(m));
    crate::model_sync::clear_model_rc(&report.get_block_view_body(), |m| report.set_block_view_body(m));
    CURRENT_ID.with(|c| c.borrow_mut().clear());
    CURRENT_IS_HTML.with(|h| h.set(false));
    CURRENT_EXTERNAL_PATH.with(|p| *p.borrow_mut() = None);
    CURRENT_MESSAGE.with(|m| *m.borrow_mut() = None);
    CURRENT_CANVAS_KEY.with(|k| k.borrow_mut().clear());
    CURRENT_CLEAN_TEXT.with(|t| t.borrow_mut().clear());
    CURRENT_DRAFT_TEXT.with(|t| t.borrow_mut().clear());
    PINNED_SOURCES.with(|s| *s.borrow_mut() = None);
    LIST_FINGERPRINT.with(|fp| fp.borrow_mut().clear());
    let bridge = window.global::<ArtifactPanelBridge>();
    bridge.set_focused(false);
    PANEL_BOUNDS.with(|b| b.set(PreviewBounds::default()));
    panel_webview::teardown();
}

/// Closes the side panel (and its workspace Artifact pane) and clears `"report"` / `"block"` overlay if active.
pub fn close(app: &App, window: &AppWindow) {
    reset_closed_panel(window);
    let closed_pane = app.engine.borrow_mut().with_panes(|p| p.close_artifact_panes());
    if closed_pane {
        let changes = app.engine.borrow_mut().pump();
        if !changes.is_empty() {
            app.refresh_panes(window, &changes);
        }
    }
    let overlay = app.overlay.borrow().clone();
    if overlay == "report" || overlay == crate::block_view::OVERLAY {
        crate::commands::close_overlay(app, window);
    } else if closed_pane && window.get_surface() == "chats" {
        app.focus_composer();
    }
}

/// Called from `commands::close_overlay` when `"report"` or `"block"` closes.
pub fn on_overlay_closed(window: &AppWindow, closed: &str) {
    if closed == "report" || closed == crate::block_view::OVERLAY {
        reset_closed_panel(window);
        if let Some(app) = crate::app() {
            let closed_pane = app.engine.borrow_mut().with_panes(|p| p.close_artifact_panes());
            if closed_pane {
                let changes = app.engine.borrow_mut().pump();
                if !changes.is_empty() {
                    app.refresh_panes(window, &changes);
                }
            }
        }
    }
}

// =============================================================================
// Living Canvas: Inline Editing, Revision History, Unified Diff, Steering, Export
// =============================================================================

