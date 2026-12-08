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
const ZOOM_MIN: f32 = 0.5;
const ZOOM_MAX: f32 = 3.0;
const ZOOM_STEP: f32 = 0.1;

/// Rounds `zoom` onto the 10% step grid and clamps it into `0.5`..=`3.0`.
pub fn normalize_zoom(zoom: f32) -> f32 {
    if !zoom.is_finite() {
        return 1.0;
    }
    ((zoom * 10.0).round() / 10.0).clamp(ZOOM_MIN, ZOOM_MAX)
}

pub fn zoom_label(zoom: f32) -> String {
    format!("{}%", (normalize_zoom(zoom) * 100.0).round() as i32)
}

pub fn set_zoom(window: &AppWindow, zoom: f32) {
    let next = normalize_zoom(zoom);
    let bridge = window.global::<ArtifactPanelBridge>();
    if (bridge.get_zoom() - next).abs() > 0.001 {
        bridge.set_zoom(next);
    }
    bridge.set_zoom_label(zoom_label(next).into());
    panel_webview::set_zoom(window, f64::from(next));
}

pub fn step_zoom(window: &AppWindow, delta: i32) {
    let bridge = window.global::<ArtifactPanelBridge>();
    let current = if bridge.get_zoom() > 0.0 { bridge.get_zoom() } else { 1.0 };
    set_zoom(window, current + (delta as f32) * ZOOM_STEP);
}

pub fn zoom_in(window: &AppWindow) {
    step_zoom(window, 1);
}

pub fn zoom_out(window: &AppWindow) {
    step_zoom(window, -1);
}

pub fn zoom_reset(window: &AppWindow) {
    set_zoom(window, 1.0);
}

/// True when physical pointer coordinates `(phys_x, phys_y)` fall inside the
/// open artifact pane/panel (wherever it is placed in the workspace split tree
/// or when expanded fullscreen).
pub fn pointer_in_panel(window: &AppWindow, phys_x: f64, phys_y: f64) -> bool {
    let bridge = window.global::<ArtifactPanelBridge>();
    if !bridge.get_open() || bridge.get_aux_tab() != "canvas" || bridge.get_mode() == "list" {
        return false;
    }
    if bridge.get_fullscreen() {
        return true;
    }
    if phys_x < 0.0 || phys_y < 0.0 {
        return false;
    }
    let scale = f64::from(window.window().scale_factor()).max(0.1);
    let lx = phys_x / scale;
    let ly = phys_y / scale;
    let rect = PANEL_BOUNDS.with(|b| b.get());
    if rect.is_usable() {
        return lx >= rect.x
            && lx <= rect.x + rect.width
            && ly >= rect.y
            && ly <= rect.y + rect.height;
    }
    let win_w = f64::from(window.window().size().width) / scale;
    let panel_w = f64::from(bridge.get_panel_width()).clamp(300.0, (win_w * 0.72).max(320.0));
    lx >= (win_w - panel_w).max(0.0)
}

/// True when global `Ctrl+=` / `Ctrl+-` / `Ctrl+0` shortcuts should zoom the
/// open artifact panel rather than the chat transcript.
pub fn should_handle_zoom(window: &AppWindow) -> bool {
    let bridge = window.global::<ArtifactPanelBridge>();
    if !bridge.get_open() || bridge.get_aux_tab() != "canvas" || bridge.get_mode() == "list" {
        return false;
    }
    if bridge.get_fullscreen() || window.get_artifact_panel_focused() {
        return true;
    }
    let (px, py) = crate::platform::desktop::last_pointer_pos();
    pointer_in_panel(window, px, py)
}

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
            window.invoke_report_open_browser();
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
            bridge.set_pdf_status(clarp_core::tr!("Rendering PDF…").into());
        }
        Some(PdfCacheEntry::Loading) => {
            CURRENT_EXTERNAL_PATH.with(|p| *p.borrow_mut() = None);
            bridge.set_pdf_status(clarp_core::tr!("Loading PDF…").into());
        }
        None => {
            CURRENT_EXTERNAL_PATH.with(|p| *p.borrow_mut() = None);
            if let Some(path) = host_path {
                PDF_CACHE.with(|c| c.borrow_mut().insert_with_evict(cache_key.clone(), PdfCacheEntry::Loading, |e| !matches!(e, PdfCacheEntry::Loading | PdfCacheEntry::Rendering { .. })));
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
                bridge.set_pdf_error(clarp_core::tr!("PDF file is not available from this Host.").into());
            }
        }
    }

    sync_chat_artifacts(app, window);
    mark_panel_open(app, window);
    sync_webview(app, window);
    window.invoke_focus_report();
}

fn apply_pdf_pages(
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

fn open_image_file(app: &App, window: &AppWindow, artifact_id: &str) {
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

fn show_inline_summary(app: &App, window: &AppWindow, artifact: &Value) {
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
    window.global::<ArtifactPanelBridge>().set_can_open_external(can_external);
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

fn sanitize_path_part(s: &str) -> String {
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
    let safe_id = sanitize_path_part(artifact_id);
    let file = Path::new(file_name)
        .file_name()
        .map(|n| sanitize_path_part(&n.to_string_lossy()))
        .filter(|n| !n.is_empty() && n != "." && n != "..")
        .unwrap_or_else(|| "document.pdf".into());
    let folder = root.join("artifacts").join(safe_id);
    std::fs::create_dir_all(&folder).map_err(|e| e.to_string())?;
    let path = folder.join(file);
    std::fs::write(&path, bytes).map_err(|e| e.to_string())?;
    Ok(path)
}

struct TempDirGuard(PathBuf);
impl Drop for TempDirGuard {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn natural_page_number(path: &Path) -> usize {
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
        if let Some(rest) = line.strip_prefix("Pages:") {
            if let Ok(n) = rest.trim().parse::<i32>() {
                return Some(n);
            }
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

fn decode_pdf_pngs(pngs: &[PathBuf], first_page_number: i32) -> Result<Vec<RenderedPdfPage>, String> {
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

fn render_pdf_pages(bytes: &[u8], cached_path: Option<&Path>) -> Result<RenderedPdf, String> {
    render_pdf_pages_progressive(bytes, cached_path, |_| {})
}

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
    crate::model_sync::clear_model_rc(&window.get_report_blocks(), |m| window.set_report_blocks(m));
    crate::model_sync::clear_model_rc(&window.get_block_view_body(), |m| window.set_block_view_body(m));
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

fn clear_canvas_versions(bridge: &ArtifactPanelBridge<'_>) {
    crate::model_sync::clear_model_rc(&bridge.get_versions(), |m| bridge.set_versions(m));
    crate::model_sync::clear_model_rc(&bridge.get_version_diff_lines(), |m| {
        bridge.set_version_diff_lines(m)
    });
    if bridge.get_version_count() != 0 {
        bridge.set_version_count(0);
    }
    if bridge.get_active_version_index() != 0 {
        bridge.set_active_version_index(0);
    }
    if !bridge.get_version_label().is_empty() {
        bridge.set_version_label(SharedString::new());
    }
    if !bridge.get_version_diff_stats().is_empty() {
        bridge.set_version_diff_stats(SharedString::new());
    }
}

fn init_canvas_content(bridge: &ArtifactPanelBridge<'_>, canvas_key: &str, text: &str) {
    let editable = !text.is_empty();
    bridge.set_editable(editable);
    bridge.set_editing(false);
    bridge.set_dirty(false);
    bridge.set_edit_text(text.into());
    bridge.set_cursor_offset(0);
    CURRENT_CANVAS_KEY.with(|k| *k.borrow_mut() = canvas_key.to_owned());
    CURRENT_CLEAN_TEXT.with(|t| *t.borrow_mut() = text.to_owned());
    CURRENT_DRAFT_TEXT.with(|t| *t.borrow_mut() = text.to_owned());

    if !editable {
        clear_canvas_versions(bridge);
        return;
    }

    let stamp = chrono::Local::now().format("%H:%M").to_string();
    let active_idx = CANVAS_REVISIONS.with(|map| {
        let mut map = map.borrow_mut();
        // Bound map size so long sessions never accumulate unbounded snapshots.
        if map.len() > 64 && !map.contains_key(canvas_key) {
            if let Some(oldest) = map.keys().next().cloned() {
                map.remove(&oldest);
            }
        }
        let history = map.entry(canvas_key.to_owned()).or_default();
        if history.is_empty() {
            history.push(CanvasRevision {
                version: 1,
                label: "v1".into(),
                summary: clarp_core::tr!("Original"),
                stamp,
                text: text.to_owned(),
            });
        } else if history.last().is_some_and(|last| last.text != text) {
            let next_num = history.len() as i32 + 1;
            history.push(CanvasRevision {
                version: next_num,
                label: format!("v{next_num}"),
                summary: clarp_core::tr!("Updated"),
                stamp,
                text: text.to_owned(),
            });
        }
        history.len().saturating_sub(1)
    });

    sync_version_bridge(bridge, canvas_key, active_idx, None);
}

fn sync_version_bridge(
    bridge: &ArtifactPanelBridge<'_>,
    canvas_key: &str,
    active_idx: usize,
    unsaved_draft: Option<&str>,
) {
    let history = CANVAS_REVISIONS.with(|m| m.borrow().get(canvas_key).cloned().unwrap_or_default());
    if history.is_empty() {
        clear_canvas_versions(bridge);
        return;
    }
    let idx = active_idx.min(history.len() - 1);
    let items: Vec<PanelVersionItem> = history
        .iter()
        .enumerate()
        .map(|(i, rev)| PanelVersionItem {
            index: i as i32,
            label: rev.label.clone().into(),
            summary: rev.summary.clone().into(),
            stamp: rev.stamp.clone().into(),
            active: i == idx,
        })
        .collect();
    let count = history.len() as i32;
    let label = if count > 1 {
        format!("{} / {}", history[idx].label, count)
    } else {
        history[idx].label.clone()
    };
    crate::model_sync::sync_model_rc(&bridge.get_versions(), items, |m| bridge.set_versions(m));
    bridge.set_version_count(count);
    bridge.set_active_version_index(idx as i32);
    bridge.set_version_label(label.into());

    // Diff either unsaved edits against the active revision, or the active revision against its predecessor.
    let (diff_lines, stats) = if let Some(draft) = unsaved_draft {
        let base = &history[idx];
        let (lines, add, del) = compute_unified_diff(&base.text, draft);
        let stats = if add == 0 && del == 0 {
            String::new()
        } else {
            format!("{} → Unsaved · +{add} −{del}", base.label)
        };
        (lines, stats)
    } else if idx > 0 {
        let prev = &history[idx - 1];
        let cur = &history[idx];
        let (lines, add, del) = compute_unified_diff(&prev.text, &cur.text);
        let stats = if add == 0 && del == 0 {
            format!("{} → {} · no changes", prev.label, cur.label)
        } else {
            format!("{} → {} · +{add} −{del}", prev.label, cur.label)
        };
        (lines, stats)
    } else {
        (Vec::new(), String::new())
    };
    let slint_lines: Vec<PanelDiffLine> = diff_lines
        .into_iter()
        .map(|l| PanelDiffLine {
            kind: l.kind.into(),
            line_no: l.line_no.into(),
            text: l.text.into(),
        })
        .collect();
    crate::model_sync::sync_model_rc(&bridge.get_version_diff_lines(), slint_lines, |m| {
        bridge.set_version_diff_lines(m)
    });
    bridge.set_version_diff_stats(stats.into());
}

fn toggle_canvas_edit(app: &App, window: &AppWindow) {
    let bridge = window.global::<ArtifactPanelBridge>();
    if !bridge.get_editable() {
        return;
    }
    let next = !bridge.get_editing();
    bridge.set_editing(next);
    if next {
        bridge.set_tab("source".into());
    }
    sync_webview(app, window);
}

fn on_canvas_edit_changed(window: &AppWindow, text: &str) {
    CURRENT_DRAFT_TEXT.with(|d| *d.borrow_mut() = text.to_owned());
    let clean = CURRENT_CLEAN_TEXT.with(|c| c.borrow().clone());
    let dirty = text != clean;
    let bridge = window.global::<ArtifactPanelBridge>();
    if bridge.get_dirty() != dirty {
        bridge.set_dirty(dirty);
    }
    let key = CURRENT_CANVAS_KEY.with(|k| k.borrow().clone());
    if !key.is_empty() {
        let idx = bridge.get_active_version_index().max(0) as usize;
        sync_version_bridge(&bridge, &key, idx, dirty.then_some(text));
    }
}

fn apply_canvas_text_to_view(bridge: &ArtifactPanelBridge<'_>, text: &str) {
    bridge.set_source_text(text.into());
    bridge.set_copy_text(text.into());
    bridge.set_edit_text(text.into());
    let mode = bridge.get_mode();
    if mode == "report" {
        let blocks: Vec<MessageBlock> = crate::view::coalesce_plain_prose(
            clarp_engine::blocks::blocks(text)
                .iter()
                .map(|b| crate::view::message_block(b, false))
                .collect(),
        );
        crate::model_sync::sync_model_rc(&bridge.get_blocks(), blocks, |m| bridge.set_blocks(m));
    } else if mode == "code" {
        let mut block = bridge.get_code_block();
        block.text = text.into();
        bridge.set_code_block(block);
    }
}

fn save_canvas_edit(app: &App, window: &AppWindow) {
    let draft = CURRENT_DRAFT_TEXT.with(|d| d.borrow().clone());
    let key = CURRENT_CANVAS_KEY.with(|k| k.borrow().clone());
    if key.is_empty() {
        return;
    }
    let stamp = chrono::Local::now().format("%H:%M").to_string();
    let (new_idx, new_label) = CANVAS_REVISIONS.with(|map| {
        let mut map = map.borrow_mut();
        let history = map.entry(key.clone()).or_default();
        let next_num = history.len() as i32 + 1;
        let label = format!("v{next_num}");
        history.push(CanvasRevision {
            version: next_num,
            label: label.clone(),
            summary: clarp_core::tr!("Edited"),
            stamp,
            text: draft.clone(),
        });
        (history.len() - 1, label)
    });
    CURRENT_CLEAN_TEXT.with(|c| *c.borrow_mut() = draft.clone());
    CURRENT_MESSAGE.with(|m| {
        if let Some(ctx) = m.borrow_mut().as_mut() {
            ctx.markdown = draft.clone();
        }
    });
    let bridge = window.global::<ArtifactPanelBridge>();
    bridge.set_dirty(false);
    apply_canvas_text_to_view(&bridge, &draft);
    sync_version_bridge(&bridge, &key, new_idx, None);
    show_save_toast(window, &clarp_core::tr!("Saved {}", new_label));
    let _ = app;
}

fn revert_canvas_edit(window: &AppWindow) {
    let clean = CURRENT_CLEAN_TEXT.with(|c| c.borrow().clone());
    CURRENT_DRAFT_TEXT.with(|d| *d.borrow_mut() = clean.clone());
    let bridge = window.global::<ArtifactPanelBridge>();
    bridge.set_dirty(false);
    bridge.set_edit_text(clean.into());
    let key = CURRENT_CANVAS_KEY.with(|k| k.borrow().clone());
    if !key.is_empty() {
        let idx = bridge.get_active_version_index().max(0) as usize;
        sync_version_bridge(&bridge, &key, idx, None);
    }
}

fn select_canvas_version(window: &AppWindow, idx: i32) {
    let key = CURRENT_CANVAS_KEY.with(|k| k.borrow().clone());
    if key.is_empty() {
        return;
    }
    let target = CANVAS_REVISIONS.with(|m| {
        let map = m.borrow();
        let history = map.get(&key)?;
        let clamped = (idx.max(0) as usize).min(history.len().saturating_sub(1));
        Some((clamped, history[clamped].text.clone()))
    });
    let Some((clamped, text)) = target else { return };
    CURRENT_CLEAN_TEXT.with(|c| *c.borrow_mut() = text.clone());
    CURRENT_DRAFT_TEXT.with(|d| *d.borrow_mut() = text.clone());
    let bridge = window.global::<ArtifactPanelBridge>();
    bridge.set_dirty(false);
    apply_canvas_text_to_view(&bridge, &text);
    sync_version_bridge(&bridge, &key, clamped, None);
}

fn step_canvas_version(window: &AppWindow, delta: i32) {
    let bridge = window.global::<ArtifactPanelBridge>();
    let count = bridge.get_version_count();
    if count <= 1 {
        return;
    }
    let next = (bridge.get_active_version_index() + delta).clamp(0, count - 1);
    select_canvas_version(window, next);
}

/// Extracts the non-empty paragraph or bounded line slice around `byte_offset`
/// so highlight-to-rewrite steering quotes the exact passage the user is on.
pub fn excerpt_around_offset(source: &str, byte_offset: usize) -> String {
    if source.trim().is_empty() {
        return String::new();
    }
    let mut safe = byte_offset.min(source.len());
    while safe > 0 && !source.is_char_boundary(safe) {
        safe -= 1;
    }
    // Locate paragraph boundaries (`\n\n`) around the caret.
    let before = &source[..safe];
    let after = &source[safe..];
    let start = before.rfind("\n\n").map(|i| i + 2).unwrap_or(0);
    let end = after.find("\n\n").map(|i| safe + i).unwrap_or(source.len());
    let paragraph = source[start..end].trim();
    let chosen = if paragraph.is_empty() {
        source.trim()
    } else {
        paragraph
    };
    let lines: Vec<&str> = chosen.lines().take(12).collect();
    let joined = lines.join("\n");
    if joined.chars().count() > 420 {
        let mut out: String = joined.chars().take(417).collect();
        out.push_str("...");
        out
    } else {
        joined
    }
}

/// Formats a clean highlight-to-rewrite steering prompt anchoring the active
/// canvas title and optional quoted excerpt with the user's instruction.
pub fn format_steer_prompt(title: &str, excerpt: &str, instruction: &str) -> String {
    let title = title.trim();
    let excerpt = excerpt.trim();
    let instruction = instruction.trim();
    let mut parts = Vec::new();
    if !title.is_empty() {
        parts.push(format!("Regarding \"{title}\":"));
    }
    if !excerpt.is_empty() {
        let quoted: Vec<String> = excerpt.lines().map(|l| format!("> {l}")).collect();
        parts.push(quoted.join("\n"));
    }
    if !instruction.is_empty() {
        parts.push(instruction.to_owned());
    } else {
        parts.push("Please revise this section in place: ".to_owned());
    }
    parts.join("\n\n")
}

fn steer_canvas(app: &Rc<App>, window: &AppWindow, instruction: &str, send_now: bool) {
    let bridge = window.global::<ArtifactPanelBridge>();
    let title = bridge.get_title().to_string();
    let current_text = CURRENT_DRAFT_TEXT.with(|d| d.borrow().clone());
    let offset = bridge.get_cursor_offset().max(0) as usize;
    let excerpt = if offset > 0 || bridge.get_editing() || bridge.get_tab() == "source" {
        excerpt_around_offset(&current_text, offset)
    } else {
        String::new()
    };
    let prompt = format_steer_prompt(&title, &excerpt, instruction);
    bridge.set_steer_instruction(SharedString::new());

    if send_now && !instruction.trim().is_empty() {
        let session = app.active_session();
        if !session.is_empty() {
            app.engine.borrow_mut().send_to(&session, &prompt, true);
            crate::pump_now(app);
            show_save_toast(window, &clarp_core::tr!("Sent revision request"));
            return;
        }
    }
    let pane_id = app.active_id().to_string();
    if !pane_id.is_empty() {
        app.set_draft_at(&pane_id, &prompt, prompt.len());
        app.focus_composer();
        show_save_toast(window, &clarp_core::tr!("Added to composer"));
    }
}

fn export_dir() -> PathBuf {
    if let Some(home) = std::env::var_os("HOME") {
        let dl = PathBuf::from(&home).join("Downloads");
        if dl.is_dir() {
            return dl;
        }
        return PathBuf::from(home);
    }
    std::env::temp_dir()
}

fn html_escape(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
}

fn run_export_action(app: &Rc<App>, window: &AppWindow, action: &str) {
    let bridge = window.global::<ArtifactPanelBridge>();
    let title = bridge.get_title().to_string();
    let raw = {
        let draft = CURRENT_DRAFT_TEXT.with(|d| d.borrow().clone());
        if !draft.is_empty() {
            draft
        } else {
            bridge.get_copy_text().to_string()
        }
    };
    match action {
        "copy" => {
            if !raw.is_empty() {
                if let Err(err) = crate::platform::clipboard::copy(&raw) {
                    app.engine
                        .borrow_mut()
                        .report_error(&clarp_core::tr!("Could not copy: {}", err));
                } else {
                    show_save_toast(window, &clarp_core::tr!("Copied"));
                }
            }
        }
        "save-md" => {
            if raw.is_empty() {
                return;
            }
            let stem = sanitize_path_part(if title.is_empty() { "artifact" } else { &title });
            let filename = if stem.ends_with(".md") {
                stem
            } else {
                format!("{stem}.md")
            };
            let path = export_dir().join(&filename);
            match std::fs::write(&path, raw.as_bytes()) {
                Ok(()) => show_save_toast(window, &clarp_core::tr!("Saved {}", filename)),
                Err(err) => app.engine.borrow_mut().report_error(&format!("Export failed: {err}")),
            }
        }
        "save-html" => {
            if raw.is_empty() {
                return;
            }
            let stem = sanitize_path_part(if title.is_empty() { "artifact" } else { &title });
            let filename = if stem.ends_with(".html") {
                stem
            } else {
                format!("{stem}.html")
            };
            let html_doc = if raw.trim_start().starts_with("<!")
                || raw.trim_start().starts_with("<html")
            {
                raw
            } else {
                format!(
                    "<!DOCTYPE html>\n<html lang=\"en\"><head><meta charset=\"utf-8\"><title>{}</title>\
                     <style>body{{max-width:820px;margin:40px auto;padding:0 20px;font-family:system-ui,sans-serif;line-height:1.6;background:#131314;color:#e8eaed}}pre{{white-space:pre-wrap;font-family:ui-monospace,monospace;background:#1e1f20;padding:16px;border-radius:8px}}</style>\
                     </head><body><h1>{}</h1><pre>{}</pre></body></html>\n",
                    html_escape(&title),
                    html_escape(&title),
                    html_escape(&raw)
                )
            };
            let path = export_dir().join(&filename);
            match std::fs::write(&path, html_doc.as_bytes()) {
                Ok(()) => show_save_toast(window, &clarp_core::tr!("Saved {}", filename)),
                Err(err) => app.engine.borrow_mut().report_error(&format!("Export failed: {err}")),
            }
        }
        "browser" => window.invoke_report_open_browser(),
        "external" => open_current_external(app),
        "save-artifact" => save_current_message_as_artifact(app, window),
        "audio-overview" => {
            let label = if title.is_empty() { "this artifact" } else { &title };
            let prompt = format!(
                "Create a concise spoken Audio Overview summarizing \"{label}\". Highlight the key takeaways, decisions, and open questions in a clear conversational script, and generate an audio artifact if audio synthesis is available."
            );
            let session = app.active_session();
            if !session.is_empty() {
                app.engine.borrow_mut().send_to(&session, &prompt, true);
                crate::pump_now(app);
                show_save_toast(window, &clarp_core::tr!("Requested Audio Overview"));
            }
        }
        _ => {}
    }
}

/// Computes a clean unified line-level diff between `old` and `new`, returning
/// `(diff_lines, added_count, removed_count)`.
pub fn compute_unified_diff(old: &str, new: &str) -> (Vec<DiffLine>, usize, usize) {
    if old == new {
        return (Vec::new(), 0, 0);
    }
    let old_lines: Vec<&str> = old.lines().collect();
    let new_lines: Vec<&str> = new.lines().collect();

    // Fast path for very large texts: prefix/suffix trim + replacement block.
    if old_lines.len().saturating_mul(new_lines.len()) > 250_000 {
        let mut prefix = 0;
        while prefix < old_lines.len()
            && prefix < new_lines.len()
            && old_lines[prefix] == new_lines[prefix]
        {
            prefix += 1;
        }
        let mut suffix = 0;
        while suffix < (old_lines.len() - prefix)
            && suffix < (new_lines.len() - prefix)
            && old_lines[old_lines.len() - 1 - suffix] == new_lines[new_lines.len() - 1 - suffix]
        {
            suffix += 1;
        }
        let mut out = Vec::new();
        let del_end = old_lines.len() - suffix;
        let add_end = new_lines.len() - suffix;
        let adds = add_end - prefix;
        let dels = del_end - prefix;
        out.push(DiffLine {
            kind: "hunk",
            line_no: String::new(),
            text: format!("@@ -{},{} +{},{} @@", prefix + 1, dels, prefix + 1, adds),
        });
        for (i, line) in old_lines[prefix..del_end].iter().enumerate() {
            out.push(DiffLine {
                kind: "del",
                line_no: format!("{}", prefix + i + 1),
                text: format!("- {line}"),
            });
        }
        for (i, line) in new_lines[prefix..add_end].iter().enumerate() {
            out.push(DiffLine {
                kind: "add",
                line_no: format!("{}", prefix + i + 1),
                text: format!("+ {line}"),
            });
        }
        return (out, adds, dels);
    }

    let m = old_lines.len();
    let n = new_lines.len();
    let mut dp = vec![vec![0u32; n + 1]; m + 1];
    for i in (0..m).rev() {
        for j in (0..n).rev() {
            dp[i][j] = if old_lines[i] == new_lines[j] {
                dp[i + 1][j + 1] + 1
            } else {
                dp[i + 1][j].max(dp[i][j + 1])
            };
        }
    }

    #[derive(Clone, Copy)]
    enum Op {
        Ctx(usize, usize),
        Del(usize),
        Add(usize),
    }

    let mut ops = Vec::with_capacity(m + n);
    let (mut i, mut j) = (0, 0);
    while i < m && j < n {
        if old_lines[i] == new_lines[j] {
            ops.push(Op::Ctx(i, j));
            i += 1;
            j += 1;
        } else if dp[i + 1][j] >= dp[i][j + 1] {
            ops.push(Op::Del(i));
            i += 1;
        } else {
            ops.push(Op::Add(j));
            j += 1;
        }
    }
    while i < m {
        ops.push(Op::Del(i));
        i += 1;
    }
    while j < n {
        ops.push(Op::Add(j));
        j += 1;
    }

    let changed: Vec<bool> = ops.iter().map(|op| !matches!(op, Op::Ctx(_, _))).collect();
    let mut include = vec![false; ops.len()];
    const CONTEXT: usize = 2;
    for (idx, &is_chg) in changed.iter().enumerate() {
        if is_chg {
            let lo = idx.saturating_sub(CONTEXT);
            let hi = (idx + CONTEXT + 1).min(ops.len());
            for flag in &mut include[lo..hi] {
                *flag = true;
            }
        }
    }

    let mut out = Vec::new();
    let mut adds = 0usize;
    let mut dels = 0usize;
    let mut in_hunk = false;
    for (idx, op) in ops.iter().enumerate() {
        if !include[idx] {
            in_hunk = false;
            continue;
        }
        if !in_hunk {
            let (o_start, n_start) = match *op {
                Op::Ctx(oi, ni) => (oi + 1, ni + 1),
                Op::Del(oi) => (oi + 1, 1),
                Op::Add(ni) => (1, ni + 1),
            };
            out.push(DiffLine {
                kind: "hunk",
                line_no: String::new(),
                text: format!("@@ -{o_start} +{n_start} @@"),
            });
            in_hunk = true;
        }
        match *op {
            Op::Ctx(_, ni) => out.push(DiffLine {
                kind: "ctx",
                line_no: format!("{}", ni + 1),
                text: format!("  {}", new_lines[ni]),
            }),
            Op::Del(oi) => {
                dels += 1;
                out.push(DiffLine {
                    kind: "del",
                    line_no: format!("{}", oi + 1),
                    text: format!("- {}", old_lines[oi]),
                });
            }
            Op::Add(ni) => {
                adds += 1;
                out.push(DiffLine {
                    kind: "add",
                    line_no: format!("{}", ni + 1),
                    text: format!("+ {}", new_lines[ni]),
                });
            }
        }
    }
    (out, adds, dels)
}

// =============================================================================
// Inline Citations & Right-Panel Sources Drawer
// =============================================================================

fn trim_url_punctuation(url: &str) -> &str {
    url.trim_end_matches(|c: char| matches!(c, '.' | ',' | ';' | ':' | '!' | '?' | ')' | ']' | '"' | '\''))
}

fn clean_snippet(line: &str) -> String {
    let trimmed = line.trim().trim_start_matches(['-', '*', '>', '#', ' ']);
    if trimmed.chars().count() > 130 {
        let mut s: String = trimmed.chars().take(127).collect();
        s.push_str("...");
        s
    } else {
        trimmed.to_owned()
    }
}

fn citation_from_target(target: &str, explicit_title: &str, snippet: &str) -> Option<Citation> {
    let target = trim_url_punctuation(target.trim());
    if target.is_empty() {
        return None;
    }
    if let Some(rest) = target.strip_prefix("file://") {
        let (path_part, frag) = rest.split_once('#').unwrap_or((rest, ""));
        let basename = path_part
            .rsplit('/')
            .find(|s| !s.is_empty())
            .unwrap_or(path_part);
        let label = if !frag.is_empty() && (frag.starts_with('L') || frag.starts_with('l')) {
            format!("{basename}:{frag}")
        } else {
            basename.to_owned()
        };
        let title = if !explicit_title.trim().is_empty() {
            explicit_title.trim().to_owned()
        } else {
            path_part.to_owned()
        };
        return Some(Citation {
            kind: "file".into(),
            label,
            title,
            snippet: clean_snippet(snippet),
            target: target.to_owned(),
        });
    }
    if target.starts_with("https://") || target.starts_with("http://") {
        let parsed = url::Url::parse(target).ok()?;
        let host = parsed.host_str().unwrap_or_default().trim_start_matches("www.");
        if host.is_empty() {
            return None;
        }
        let title = if !explicit_title.trim().is_empty() {
            explicit_title.trim().to_owned()
        } else {
            let path = parsed.path().trim_matches('/');
            if path.is_empty() {
                host.to_owned()
            } else {
                format!("{host}/{path}")
            }
        };
        return Some(Citation {
            kind: "web".into(),
            label: host.to_owned(),
            title,
            snippet: clean_snippet(snippet),
            target: target.to_owned(),
        });
    }
    None
}

/// Extracts structured web (`https://`, `http://`) and local file (`file://`
/// with optional `#L12-L30` line range) citations from a Markdown reply,
/// skipping fenced code blocks and deduplicating targets in order of appearance.
pub fn extract_citations(markdown: &str) -> Vec<Citation> {
    let mut out = Vec::new();
    let mut seen = std::collections::HashSet::new();
    let mut in_fence = false;

    for raw_line in markdown.lines() {
        let trimmed = raw_line.trim_start();
        if trimmed.starts_with("```") || trimmed.starts_with("~~~") {
            in_fence = !in_fence;
            continue;
        }
        if in_fence {
            continue;
        }
        // 1. Markdown links: [title](target)
        let bytes = raw_line.as_bytes();
        let mut cursor = 0usize;
        let mut covered: Vec<(usize, usize)> = Vec::new();
        while cursor < bytes.len() {
            let Some(open_br) = raw_line[cursor..].find('[') else { break };
            let open_br = cursor + open_br;
            let Some(close_br) = raw_line[open_br + 1..].find("](") else {
                cursor = open_br + 1;
                continue;
            };
            let close_br = open_br + 1 + close_br;
            let url_start = close_br + 2;
            let Some(close_par) = raw_line[url_start..].find(')') else {
                cursor = url_start;
                continue;
            };
            let close_par = url_start + close_par;
            let title = &raw_line[open_br + 1..close_br];
            let target = &raw_line[url_start..close_par];
            if let Some(cit) = citation_from_target(target, title, raw_line) {
                covered.push((url_start, close_par));
                if seen.insert(cit.target.clone()) {
                    out.push(cit);
                }
            }
            cursor = close_par + 1;
        }
        // 2. Bare https://, http://, or file:// URLs outside Markdown links.
        for scheme in ["https://", "http://", "file://"] {
            let mut pos = 0usize;
            while let Some(rel) = raw_line[pos..].find(scheme) {
                let start = pos + rel;
                let in_md_link = covered.iter().any(|&(a, b)| start >= a && start <= b);
                let end = raw_line[start..]
                    .find(|c: char| c.is_whitespace() || matches!(c, '<' | '>' | '`' | ')' | ']'))
                    .map(|e| start + e)
                    .unwrap_or(raw_line.len());
                if !in_md_link {
                    let token = &raw_line[start..end];
                    if let Some(cit) = citation_from_target(token, "", raw_line) {
                        if seen.insert(cit.target.clone()) {
                            out.push(cit);
                        }
                    }
                }
                pos = end.max(start + scheme.len());
            }
        }
    }
    out
}

/// Parses `file:///path/to/file.rs#L10-L25` into `(PathBuf, Option<(start, end)>)`.
pub fn parse_file_url(target: &str) -> Option<(PathBuf, Option<(usize, usize)>)> {
    let rest = target.strip_prefix("file://")?;
    let (raw_path, frag) = rest.split_once('#').unwrap_or((rest, ""));
    let decoded = raw_path.replace("%20", " ");
    if decoded.is_empty() {
        return None;
    }
    let range = if let Some(lines) = frag.strip_prefix('L').or_else(|| frag.strip_prefix('l')) {
        if let Some((a, b)) = lines.split_once('-') {
            let start = a.trim_start_matches(['L', 'l']).parse::<usize>().ok()?;
            let end = b.trim_start_matches(['L', 'l']).parse::<usize>().ok().unwrap_or(start);
            Some((start, end.max(start)))
        } else {
            lines.parse::<usize>().ok().map(|n| (n, n))
        }
    } else {
        None
    };
    Some((PathBuf::from(decoded), range))
}

/// Stores freshly extracted citations for a pane's assistant messages and
/// returns `true` when the citation map changed (so `BlockBridge.sources-rev` bumps).
pub fn update_pane_citations(pane_id: &str, entries: Vec<(String, Vec<Citation>)>) -> bool {
    MESSAGE_CITATIONS.with(|map| {
        let mut map = map.borrow_mut();
        let mut changed = false;
        let next_ids: std::collections::HashSet<&str> = entries.iter().map(|(id, _)| id.as_str()).collect();
        let before_len = map.len();
        map.retain(|(p, id), _| p != pane_id || next_ids.contains(id.as_str()));
        if map.len() != before_len {
            changed = true;
        }
        for (msg_id, list) in entries {
            let key = (pane_id.to_owned(), msg_id);
            if map.get(&key) != Some(&list) {
                map.insert(key, list);
                changed = true;
            }
        }
        changed
    })
}

pub fn message_sources_count(pane_id: &str, message_id: &str) -> i32 {
    MESSAGE_CITATIONS.with(|map| {
        map.borrow()
            .get(&(pane_id.to_owned(), message_id.to_owned()))
            .map_or(0, |v| v.len() as i32)
    })
}

pub fn message_sources_chips(pane_id: &str, message_id: &str) -> Vec<CitationChip> {
    MESSAGE_CITATIONS.with(|map| {
        map.borrow()
            .get(&(pane_id.to_owned(), message_id.to_owned()))
            .map(|list| {
                list.iter()
                    .take(3)
                    .map(|c| CitationChip {
                        label: c.label.clone().into(),
                        kind: c.kind.clone().into(),
                        target: c.target.clone().into(),
                    })
                    .collect()
            })
            .unwrap_or_default()
    })
}

/// Opens the right-hand Sources drawer focused on a specific assistant message's citations.
pub fn open_message_sources(app: &App, window: &AppWindow, pane_id: &str, message_id: &str) {
    let list = MESSAGE_CITATIONS.with(|map| {
        map.borrow()
            .get(&(pane_id.to_owned(), message_id.to_owned()))
            .cloned()
            .unwrap_or_default()
    });
    let title = clarp_core::tr!("Sources ({})", list.len());
    PINNED_SOURCES.with(|p| *p.borrow_mut() = Some((title.clone(), list.clone())));
    let bridge = window.global::<ArtifactPanelBridge>();
    bridge.set_aux_tab("sources".into());
    apply_sources_model(&bridge, &title, &list);
    sync_chat_artifacts(app, window);
    sync_aux_tabs(app, window);
    mark_panel_open(app, window);
    sync_webview(app, window);
    window.invoke_focus_artifact_panel();
}

/// Opens a cited source target: local `file://` targets open directly in Living
/// Canvas with line numbers; web URLs open in the system browser.
pub fn open_source_target(app: &App, window: &AppWindow, kind: &str, target: &str) {
    if kind == "file" || target.starts_with("file://") {
        if let Some((path, range)) = parse_file_url(target) {
            if let Ok(raw) = std::fs::read_to_string(&path) {
                let capped = if raw.len() > 256 * 1024 {
                    raw.chars().take(256 * 1024).collect::<String>()
                } else {
                    raw
                };
                let (shown_text, subtitle) = if let Some((start, end)) = range {
                    let all_lines: Vec<&str> = capped.lines().collect();
                    let lo = start.saturating_sub(1).min(all_lines.len());
                    let hi = end.min(all_lines.len()).max(lo);
                    let snippet = if lo < hi {
                        all_lines[lo..hi]
                            .iter()
                            .enumerate()
                            .map(|(i, l)| format!("{:>4} | {l}", lo + i + 1))
                            .collect::<Vec<_>>()
                            .join("\n")
                    } else {
                        capped.clone()
                    };
                    let sub = if start == end {
                        format!("{} · L{start}", path.display())
                    } else {
                        format!("{} · L{start}-L{end}", path.display())
                    };
                    (snippet, sub)
                } else {
                    (capped, path.display().to_string())
                };
                let lang = path
                    .extension()
                    .and_then(|e| e.to_str())
                    .unwrap_or("text")
                    .to_owned();
                let title = path
                    .file_name()
                    .and_then(|n| n.to_str())
                    .unwrap_or("file")
                    .to_owned();
                let block = MessageBlock {
                    kind: "code".into(),
                    language: lang.into(),
                    text: shown_text.into(),
                    ..MessageBlock::default()
                };
                show_block(app, window, block, TableRow::default(), ModelRc::default());
                let bridge = window.global::<ArtifactPanelBridge>();
                bridge.set_title(title.into());
                bridge.set_subtitle(subtitle.into());
                return;
            }
        }
    }
    crate::open_link(target);
}

fn apply_sources_model(bridge: &ArtifactPanelBridge<'_>, title: &str, list: &[Citation]) {
    let items: Vec<PanelSourceItem> = list
        .iter()
        .enumerate()
        .map(|(i, c)| PanelSourceItem {
            index: (i + 1) as i32,
            kind: c.kind.clone().into(),
            label: c.label.clone().into(),
            title: c.title.clone().into(),
            snippet: c.snippet.clone().into(),
            target: c.target.clone().into(),
        })
        .collect();
    let count = items.len() as i32;
    crate::model_sync::sync_model_rc(&bridge.get_source_items(), items, |m| {
        bridge.set_source_items(m)
    });
    if bridge.get_sources_count() != count {
        bridge.set_sources_count(count);
    }
    if bridge.get_sources_title() != title {
        bridge.set_sources_title(title.into());
    }
}

// =============================================================================
// Unified Tabbed Auxiliary Pane Sync (Diffs, Jobs, Terminal, Sources)
// =============================================================================

fn is_shell_tool(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    matches!(
        lower.as_str(),
        "bash" | "shell" | "run_command" | "exec_command" | "terminal" | "execute_command"
    ) || lower.contains("shell")
        || lower.contains("command")
}

fn is_file_edit_tool(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    matches!(
        lower.as_str(),
        "edit" | "write" | "edit_file" | "write_file" | "apply_patch" | "str_replace_editor" | "notebookedit"
    ) || lower.contains("edit_file")
        || lower.contains("write_file")
        || lower.contains("patch")
}

fn tool_input_string(tool: &Value, keys: &[&str]) -> String {
    let input = tool.get("input").or_else(|| tool.get("arguments")).unwrap_or(tool);
    for key in keys {
        if let Some(s) = input.get(*key).and_then(Value::as_str).filter(|s| !s.trim().is_empty()) {
            return s.trim().to_owned();
        }
    }
    String::new()
}

fn tool_output_string(tool: &Value) -> String {
    for key in ["output", "result", "stdout", "detail", "content"] {
        if let Some(s) = tool.get(key).and_then(Value::as_str).filter(|s| !s.trim().is_empty()) {
            let trimmed = s.trim();
            if trimmed.chars().count() > 1600 {
                let mut out: String = trimmed.chars().take(1597).collect();
                out.push_str("...");
                return out;
            }
            return trimmed.to_owned();
        }
    }
    String::new()
}

/// Refreshes the auxiliary Diffs, Jobs, Terminal, and Sources tabs for the
/// active session (called only while the side panel is open so closed panels
/// incur zero work).
pub fn sync_aux_tabs(app: &App, window: &AppWindow) {
    let bridge = window.global::<ArtifactPanelBridge>();
    let session = app.active_session();
    let engine = app.engine.borrow();

    // 1. Diffs tab: code_change artifacts + file-edit tool calls in the active conversation.
    let mut diffs: Vec<PanelFileDiffItem> = Vec::new();
    if !session.is_empty() {
        for art in engine.artifacts_for_session(&session) {
            if art.get("type").and_then(Value::as_str) != Some("code_change") {
                continue;
            }
            let id = art.get("artifact_id").and_then(Value::as_str).unwrap_or_default().to_owned();
            let title = art
                .get("title")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .unwrap_or("Code change")
                .to_owned();
            let repo = art.get("repository").and_then(Value::as_str).unwrap_or_default().to_owned();
            let branch = art.get("branch").and_then(Value::as_str).unwrap_or_default();
            let path = if !branch.is_empty() && !repo.is_empty() {
                format!("{repo} · {branch}")
            } else {
                repo
            };
            let add_n = art.get("additions").and_then(Value::as_i64).unwrap_or(0);
            let del_n = art.get("deletions").and_then(Value::as_i64).unwrap_or(0);
            let files_n = art.get("files_changed").and_then(Value::as_i64).unwrap_or(0);
            let preview = art
                .get("diff")
                .and_then(Value::as_str)
                .map(|d| d.lines().take(10).collect::<Vec<_>>().join("\n"))
                .unwrap_or_default();
            diffs.push(PanelFileDiffItem {
                id: id.clone().into(),
                title: title.into(),
                path: path.into(),
                stats: if files_n > 0 { format!("{files_n} files") } else { String::new() }.into(),
                additions: if add_n > 0 { format!("+{add_n}") } else { String::new() }.into(),
                deletions: if del_n > 0 { format!("−{del_n}") } else { String::new() }.into(),
                preview: preview.into(),
                artifact_id: id.into(),
            });
        }

        // Also surface file-edit tool calls from the conversation.
        if let Some(conv) = engine.conversation(&session) {
            for msg in conv.rows().iter().rev() {
                for (ti, tool) in msg.tools.iter().enumerate() {
                    let name = tool
                        .get("name")
                        .or_else(|| tool.get("tool"))
                        .and_then(Value::as_str)
                        .unwrap_or_default();
                    if !is_file_edit_tool(name) {
                        continue;
                    }
                    let path = tool_input_string(tool, &["Path", "file_path", "path", "target_file"]);
                    let title = path
                        .rsplit('/')
                        .find(|s| !s.is_empty())
                        .unwrap_or(name)
                        .to_owned();
                    let summary = tool
                        .get("summary")
                        .and_then(Value::as_str)
                        .unwrap_or_default()
                        .to_owned();
                    let preview = tool_output_string(tool)
                        .lines()
                        .take(8)
                        .collect::<Vec<_>>()
                        .join("\n");
                    diffs.push(PanelFileDiffItem {
                        id: format!("tool:{}:{ti}", msg.id).into(),
                        title: title.into(),
                        path: path.into(),
                        stats: summary.into(),
                        additions: SharedString::new(),
                        deletions: SharedString::new(),
                        preview: preview.into(),
                        artifact_id: SharedString::new(),
                    });
                    if diffs.len() >= 40 {
                        break;
                    }
                }
                if diffs.len() >= 40 {
                    break;
                }
            }
        }
    }
    let diffs_count = diffs.len() as i32;
    if bridge.get_diffs_count() != diffs_count {
        bridge.set_diffs_count(diffs_count);
    }
    if bridge.get_aux_tab() == "diffs" {
        crate::model_sync::sync_model_rc(&bridge.get_file_diffs(), diffs, |m| {
            bridge.set_file_diffs(m)
        });
    }

    // 2. Jobs tab: background jobs & subagents for this session.
    let (jobs, helpers, jobs_total) = crate::processes_view::snapshot_for_session(&engine, &session);
    let jobs_count = jobs_total as i32;
    if bridge.get_jobs_count() != jobs_count {
        bridge.set_jobs_count(jobs_count);
    }
    if bridge.get_aux_tab() == "jobs" {
        crate::model_sync::sync_model_rc(&bridge.get_aux_jobs(), jobs, |m| bridge.set_aux_jobs(m));
        crate::model_sync::sync_model_rc(&bridge.get_aux_helpers(), helpers, |m| {
            bridge.set_aux_helpers(m)
        });
    }

    // 3. Terminal tab: recent shell command executions & outputs.
    let mut term: Vec<PanelTerminalEntry> = Vec::new();
    if !session.is_empty() {
        if let Some(conv) = engine.conversation(&session) {
            for msg in conv.rows().iter().rev() {
                for (ti, tool) in msg.tools.iter().enumerate().rev() {
                    let name = tool
                        .get("name")
                        .or_else(|| tool.get("tool"))
                        .and_then(Value::as_str)
                        .unwrap_or_default();
                    if !is_shell_tool(name) {
                        continue;
                    }
                    let cmd = tool_input_string(tool, &["CommandLine", "command", "cmd", "script"]);
                    let fallback = tool
                        .get("summary")
                        .and_then(Value::as_str)
                        .unwrap_or(name)
                        .to_owned();
                    let command = if cmd.is_empty() { fallback } else { cmd };
                    let status = tool
                        .get("status")
                        .and_then(Value::as_str)
                        .unwrap_or("completed")
                        .to_owned();
                    let output = tool_output_string(tool);
                    let stamp = chrono::DateTime::parse_from_rfc3339(&msg.timestamp)
                        .map(|t| t.with_timezone(&chrono::Local).format("%H:%M").to_string())
                        .unwrap_or_default();
                    term.push(PanelTerminalEntry {
                        id: format!("{}:{ti}", msg.id).into(),
                        command: command.into(),
                        status: status.into(),
                        output: output.into(),
                        stamp: stamp.into(),
                    });
                    if term.len() >= 30 {
                        break;
                    }
                }
                if term.len() >= 30 {
                    break;
                }
            }
        }
    }
    let term_count = term.len() as i32;
    if bridge.get_terminal_count() != term_count {
        bridge.set_terminal_count(term_count);
    }
    if bridge.get_aux_tab() == "terminal" {
        crate::model_sync::sync_model_rc(&bridge.get_terminal_entries(), term, |m| {
            bridge.set_terminal_entries(m)
        });
    }

    // 4. Sources tab: pinned message sources, or aggregated citations from the active chat.
    let pinned = PINNED_SOURCES.with(|p| p.borrow().clone());
    if let Some((title, list)) = pinned {
        apply_sources_model(&bridge, &title, &list);
    } else {
        let mut agg = Vec::new();
        let mut seen = std::collections::HashSet::new();
        if !session.is_empty() {
            if let Some(conv) = engine.conversation(&session) {
                for msg in conv.rows().iter().rev().take(40) {
                    if msg.role != "assistant" {
                        continue;
                    }
                    for cit in extract_citations(&msg.text) {
                        if seen.insert(cit.target.clone()) {
                            agg.push(cit);
                        }
                    }
                }
            }
        }
        let title = clarp_core::tr!("Conversation sources ({})", agg.len());
        apply_sources_model(&bridge, &title, &agg);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn detects_pdf_and_image_file_artifacts() {
        let pdf_mime = json!({"type": "file", "mime_type": "application/pdf", "file_name": "brief"});
        let pdf_ext = json!({"type": "file", "file_name": "Report.PDF", "url": "/media/1"});
        let csv = json!({"type": "file", "mime_type": "text/csv", "file_name": "data.csv"});
        let html = json!({"type": "html_form", "title": "form.pdf"});
        let png = json!({"type": "file", "mime_type": "image/png", "file_name": "shot.png"});
        let svg = json!({"type": "file", "mime_type": "image/svg+xml", "file_name": "diagram.svg"});

        assert!(is_pdf_artifact(&pdf_mime));
        assert!(is_pdf_artifact(&pdf_ext));
        assert!(!is_pdf_artifact(&csv));
        assert!(!is_pdf_artifact(&html));
        assert!(is_image_file_artifact(&png));
        assert!(!is_image_file_artifact(&svg));
        assert!(!is_image_file_artifact(&pdf_mime));
        assert_eq!(kind_badge(&pdf_mime), "PDF");
        assert_eq!(kind_badge(&png), "IMAGE");
    }

    #[test]
    fn panel_routing_keeps_every_artifact_inline_without_external_spawn() {
        let pdf = json!({"type": "file", "mime_type": "application/pdf", "file_name": "brief.pdf", "url": "/media/p"});
        let img = json!({"type": "file", "mime_type": "image/jpeg", "file_name": "photo.jpg", "url": "/media/i"});
        let html = json!({"type": "html_form", "read_only": true, "content": "<html><body>Hi</body></html>"});
        let doc = json!({"type": "document", "content": "# Hello"});
        let bin = json!({"type": "file", "mime_type": "application/zip", "file_name": "bundle.zip"});

        assert_eq!(panel_route_for_artifact(&pdf, false), PanelRoute::Pdf);
        assert_eq!(panel_route_for_artifact(&img, false), PanelRoute::ImageFile);
        assert_eq!(panel_route_for_artifact(&html, false), PanelRoute::Report);
        assert_eq!(panel_route_for_artifact(&doc, false), PanelRoute::Report);
        assert_eq!(panel_route_for_artifact(&bin, false), PanelRoute::Summary);
    }

    #[test]
    fn natural_page_numbers_sort_numerically() {
        let mut paths = vec![
            PathBuf::from("/tmp/page-10.png"),
            PathBuf::from("/tmp/page-2.png"),
            PathBuf::from("/tmp/page-1.png"),
            PathBuf::from("/tmp/page-11.png"),
        ];
        paths.sort_by_key(|p| natural_page_number(p));
        let names: Vec<&str> = paths.iter().map(|p| p.file_name().unwrap().to_str().unwrap()).collect();
        assert_eq!(names, vec!["page-1.png", "page-2.png", "page-10.png", "page-11.png"]);
    }

    #[test]
    fn invalid_pdf_bytes_return_clean_inline_error() {
        let err = render_pdf_pages(b"not a pdf", None).err().expect("invalid bytes should fail cleanly");
        assert!(err.contains("not a valid PDF"), "unexpected error: {err}");
    }

    #[test]
    fn list_fingerprint_detects_session_selection_and_artifact_changes() {
        let a1 = json!({"artifact_id": "a1", "type": "report", "title": "Plan", "updated_at": "2026-12-04T01:00:00Z"});
        let a2 = json!({"artifact_id": "a1", "type": "report", "title": "Plan", "updated_at": "2026-12-04T01:05:00Z"});
        let fp_same1 = list_fingerprint("s1", "a1", std::slice::from_ref(&a1));
        let fp_same2 = list_fingerprint("s1", "a1", std::slice::from_ref(&a1));
        assert_eq!(fp_same1, fp_same2);
        assert_ne!(fp_same1, list_fingerprint("s2", "a1", std::slice::from_ref(&a1)));
        assert_ne!(fp_same1, list_fingerprint("s1", "", std::slice::from_ref(&a1)));
        assert_ne!(fp_same1, list_fingerprint("s1", "a1", std::slice::from_ref(&a2)));
    }

    #[test]
    fn decode_pdf_pngs_parallel_preserves_page_order_and_numbers() {
        let dir = std::env::temp_dir().join(format!("clarp-pdf-decode-test-{}", uuid::Uuid::new_v4().simple()));
        std::fs::create_dir_all(&dir).unwrap();
        let _guard = TempDirGuard(dir.clone());
        let mut paths = Vec::new();
        for idx in 0u32..5 {
            let img = image::RgbaImage::from_pixel(4 + idx, 6, image::Rgba([idx as u8 * 40, 100, 180, 255]));
            let png = clarp_core::media::png(&img).expect("encode test png");
            let path = dir.join(format!("page-{}.png", idx + 2));
            std::fs::write(&path, png).unwrap();
            paths.push(path);
        }
        let decoded = decode_pdf_pngs(&paths, 2).expect("parallel decode succeeds");
        let numbers: Vec<i32> = decoded.iter().map(|p| p.number).collect();
        let widths: Vec<f32> = decoded.iter().map(|p| p.width).collect();
        assert_eq!(numbers, vec![2, 3, 4, 5, 6]);
        assert_eq!(widths, vec![4.0, 5.0, 6.0, 7.0, 8.0]);
    }

    #[test]
    fn artifact_zoom_normalization_and_labels() {
        assert_eq!(normalize_zoom(1.0), 1.0);
        assert_eq!(normalize_zoom(0.1), ZOOM_MIN);
        assert_eq!(normalize_zoom(9.0), ZOOM_MAX);
        assert_eq!(normalize_zoom(f32::NAN), 1.0);
        assert_eq!(normalize_zoom(1.1000001), 1.1);
        assert_eq!(zoom_label(1.0), "100%");
        assert_eq!(zoom_label(1.2), "120%");
        assert_eq!(zoom_label(0.7), "70%");
    }

    #[test]
    fn extracts_web_and_file_line_range_citations_skipping_code_fences() {
        let md = "\
See [Slint Docs](https://docs.rs/slint/latest/slint/) and bare https://www.example.org/guide.
Also inspect [panes.rs](file:///var/tmp/repo/src/panes.rs#L120-L145) and file:///var/tmp/repo/README.md#L10.
Duplicate link: https://docs.rs/slint/latest/slint/

```rust
// Ignored inside fenced code block: https://ignored.example.com/foo
```
";
        let cits = extract_citations(md);
        assert_eq!(cits.len(), 4, "expected 4 unique citations: {cits:?}");
        assert_eq!(cits[0].kind, "web");
        assert_eq!(cits[0].label, "docs.rs");
        assert_eq!(cits[0].title, "Slint Docs");
        assert_eq!(cits[1].kind, "web");
        assert_eq!(cits[1].label, "example.org");
        assert_eq!(cits[1].target, "https://www.example.org/guide");
        assert_eq!(cits[2].kind, "file");
        assert_eq!(cits[2].label, "panes.rs:L120-L145");
        assert_eq!(cits[3].kind, "file");
        assert_eq!(cits[3].label, "README.md:L10");

        let parsed = parse_file_url("file:///var/tmp/my%20dir/panes.rs#L120-L145").expect("valid file url");
        assert_eq!(parsed.0, PathBuf::from("/var/tmp/my dir/panes.rs"));
        assert_eq!(parsed.1, Some((120, 145)));
    }

    #[test]
    fn computes_unified_diff_between_canvas_revisions() {
        let (same, add0, del0) = compute_unified_diff("a\nb\n", "a\nb\n");
        assert!(same.is_empty());
        assert_eq!((add0, del0), (0, 0));

        let old = "line 1\nline 2\nline 3\nline 4\n";
        let new = "line 1\nline 2 edited\nline 3\nline 4\nline 5\n";
        let (lines, adds, dels) = compute_unified_diff(old, new);
        assert_eq!(adds, 2);
        assert_eq!(dels, 1);
        assert!(lines.iter().any(|l| l.kind == "hunk"));
        assert!(lines.iter().any(|l| l.kind == "del" && l.text.contains("line 2")));
        assert!(lines.iter().any(|l| l.kind == "add" && l.text.contains("line 2 edited")));
        assert!(lines.iter().any(|l| l.kind == "add" && l.text.contains("line 5")));
    }

    #[test]
    fn formats_highlight_to_steer_prompt_and_extracts_excerpt() {
        let doc = "First intro paragraph.\n\nSecond paragraph with café details\nspanning two lines.\n\nThird paragraph.";
        let offset = doc.find("café").unwrap() + 2; // inside multi-byte UTF-8 char
        let excerpt = excerpt_around_offset(doc, offset);
        assert_eq!(excerpt, "Second paragraph with café details\nspanning two lines.");

        let prompt = format_steer_prompt("Design Brief", &excerpt, "Tighten this section.");
        assert!(prompt.contains("Regarding \"Design Brief\":"));
        assert!(prompt.contains("> Second paragraph with café details\n> spanning two lines."));
        assert!(prompt.ends_with("Tighten this section."));

        let empty_instr = format_steer_prompt("Brief", "Key line", "");
        assert!(empty_instr.contains("> Key line"));
        assert!(empty_instr.contains("Please revise this section in place:"));
    }
}
