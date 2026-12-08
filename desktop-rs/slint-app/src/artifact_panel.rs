//! Right-hand slide-in Artifacts side panel (`artifact_panel.slint`).
//!
//! Opens reports, documents, plans, research, HTML forms/reports, inline PDFs,
//! images, code blocks, tables, long messages, and the active chat's artifacts
//! list docked alongside the live chat workspace so the user can keep talking
//! to the agent while reading.

use std::cell::{Cell, RefCell};
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::time::Duration;

use serde_json::Value;
use slint::{ComponentHandle, Model, ModelRc, SharedString, VecModel};

use crate::panel_webview::{self, MountOutcome, PreviewBounds};
use crate::{
    App, AppWindow, ArtifactPanelBridge, LinkHints, MessageBlock, MessageImage, PanelArtifactItem,
    PdfPageItem, PlaybackBridge, TableRow,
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
/// open artifact side panel (docked on the right or expanded fullscreen).
pub fn pointer_in_panel(window: &AppWindow, phys_x: f64, phys_y: f64) -> bool {
    let bridge = window.global::<ArtifactPanelBridge>();
    if !bridge.get_open() || bridge.get_mode() == "list" {
        return false;
    }
    if bridge.get_fullscreen() {
        return true;
    }
    if phys_x < 0.0 || phys_y < 0.0 {
        return false;
    }
    let scale = f64::from(window.window().scale_factor()).max(0.1);
    let win_w = f64::from(window.window().size().width) / scale;
    let panel_w = f64::from(bridge.get_panel_width()).clamp(300.0, (win_w * 0.72).max(320.0));
    let lx = phys_x / scale;
    lx >= (win_w - panel_w).max(0.0)
}

/// True when global `Ctrl+=` / `Ctrl+-` / `Ctrl+0` shortcuts should zoom the
/// open artifact panel rather than the chat transcript.
pub fn should_handle_zoom(window: &AppWindow) -> bool {
    let bridge = window.global::<ArtifactPanelBridge>();
    if !bridge.get_open() || bridge.get_mode() == "list" {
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

    let on_preview_tab = bridge.get_tab() != "source";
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
    bridge.set_mode("list".into());
    bridge.set_tab("preview".into());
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
    let total = bridge.get_total_count();
    if total > 0 {
        let initial = if prior_index >= 0 { prior_index.clamp(0, total - 1) } else { 0 };
        bridge.set_selected_index(initial);
    }
    bridge.set_open(true);
    window.invoke_focus_artifact_panel();
    sync_webview(app, window);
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
    bridge.set_mode("pdf".into());
    bridge.set_tab("preview".into());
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
    bridge.set_open(true);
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
    bridge.set_mode("image".into());
    bridge.set_tab("preview".into());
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
    bridge.set_open(true);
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
    clear_pdf_bridge(&bridge);
    sync_chat_artifacts(app, window);
    bridge.set_open(true);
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
        bridge.set_title(title.into());
        bridge.set_subtitle(SharedString::new());
        bridge.set_has_source(false);
        bridge.set_source_text(text.clone());
        bridge.set_copy_text(text);
        bridge.set_code_block(block);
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
        bridge.set_copy_text(source);
        bridge.set_code_block(block);
        bridge.set_table_head(head);
        bridge.set_table_body(body);
    }
    sync_chat_artifacts(app, window);
    bridge.set_open(true);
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
    clear_pdf_bridge(&bridge);
    crate::model_sync::clear_model_rc(&bridge.get_blocks(), |m| bridge.set_blocks(m));
    crate::model_sync::clear_model_rc(&bridge.get_images(), |m| bridge.set_images(m));
    crate::model_sync::clear_model_rc(&bridge.get_table_body(), |m| bridge.set_table_body(m));
    crate::model_sync::clear_model_rc(&bridge.get_items(), |m| bridge.set_items(m));
    crate::model_sync::clear_model_rc(&window.get_report_blocks(), |m| window.set_report_blocks(m));
    crate::model_sync::clear_model_rc(&window.get_block_view_body(), |m| window.set_block_view_body(m));
    CURRENT_ID.with(|c| c.borrow_mut().clear());
    CURRENT_IS_HTML.with(|h| h.set(false));
    CURRENT_EXTERNAL_PATH.with(|p| *p.borrow_mut() = None);
    CURRENT_MESSAGE.with(|m| *m.borrow_mut() = None);
    LIST_FINGERPRINT.with(|fp| fp.borrow_mut().clear());
    panel_webview::teardown();
}

/// Closes the side panel and clears `"report"` / `"block"` overlay if active.
pub fn close(app: &App, window: &AppWindow) {
    reset_closed_panel(window);
    let overlay = app.overlay.borrow().clone();
    if overlay == "report" || overlay == crate::block_view::OVERLAY {
        crate::commands::close_overlay(app, window);
    }
}

/// Called from `commands::close_overlay` when `"report"` or `"block"` closes.
pub fn on_overlay_closed(window: &AppWindow, closed: &str) {
    if closed == "report" || closed == crate::block_view::OVERLAY {
        reset_closed_panel(window);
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
}
