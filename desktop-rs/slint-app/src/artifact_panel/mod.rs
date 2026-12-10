//! Right-hand slide-in Artifacts side panel (`artifact_panel.slint`).
//!
//! Opens reports, documents, plans, research, HTML forms/reports, inline PDFs,
//! images, code blocks, tables, long messages, and the active chat's artifacts
//! list docked alongside the live chat workspace so the user can keep talking
//! to the agent while reading.

use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::path::PathBuf;
use std::rc::Rc;
use std::time::Duration;

use slint::{ComponentHandle, Model, SharedString};

use crate::panel_webview::{self, MountOutcome, PreviewBounds};
use crate::{
    App, AppWindow, ArtifactPanelBridge, LinkHints, MessageBlock, PanelArtifactItem,
    PlaybackBridge, TableRow,
};

const MAX_INLINE_PDF_PAGES: usize = 40;
const PDF_PAGE_MAX_SIDE: u32 = 2048;

mod canvas;
mod citations;
mod pdf;
mod viewer;
mod zoom;
#[cfg(test)]
mod tests;

#[allow(unused_imports)]
pub use clarp_presenter::artifact_panel::{
    CanvasRevision, Citation, DiffLine, PanelRoute, artifact_summary, compute_unified_diff,
    excerpt_around_offset, extract_citations, format_file_size, format_steer_prompt,
    is_image_file_artifact, is_pdf_artifact, kind_badge, list_fingerprint, normalize_zoom,
    panel_route_for_artifact, parse_file_url, zoom_label,
};
#[allow(unused_imports)]
pub use citations::{
    message_sources_chips, message_sources_count, open_message_sources, open_source_target,
    sync_aux_tabs, update_pane_citations,
};
pub use pdf::{open_pdf, settle_inline_fetches};
#[allow(unused_imports)]
pub use zoom::{
    pointer_in_panel, set_zoom, should_handle_zoom, step_zoom, zoom_in, zoom_out, zoom_reset,
};

use canvas::{
    clear_canvas_versions, on_canvas_edit_changed, revert_canvas_edit,
    run_export_action, save_canvas_edit, select_canvas_version, steer_canvas,
    step_canvas_version, toggle_canvas_edit,
};

#[derive(Clone, Default)]
pub(super) struct MessageContext {
    pub(super) session: String,
    pub(super) message_id: String,
    pub(super) markdown: String,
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

pub(super) fn schedule_bounds_settle() {
    let timer = slint::Timer::default();
    timer.start(slint::TimerMode::SingleShot, Duration::from_millis(210), || {
        if let (Some(app), Some(window)) = (crate::app(), crate::window()) {
            sync_webview(&app, &window);
        }
    });
    SETTLE_TIMER.with(|t| *t.borrow_mut() = Some(timer));
}

pub(super) fn clear_pdf_bridge(bridge: &ArtifactPanelBridge<'_>) {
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
    let fp = clarp_presenter::artifact_panel::list_fingerprint(&session, &current, &artifacts);
    let bridge = window.global::<ArtifactPanelBridge>();
    let cached_len = LIST_IDS.with(|l| l.borrow().len());
    if LIST_FINGERPRINT.with(|last| *last.borrow() == fp)
        && bridge.get_items().row_count() == cached_len
    {
        return;
    }
    let projected = clarp_presenter::artifact_panel::project_panel_artifacts(&artifacts, &current);
    let items: Vec<PanelArtifactItem> = projected
        .items
        .into_iter()
        .map(|item| PanelArtifactItem {
            id: item.id.into(),
            kind: item.kind.into(),
            title: item.title.into(),
            summary: item.summary.into(),
            stamp: item.stamp.into(),
            active: item.active,
        })
        .collect();
    let total = items.len() as i32;
    let current_index = projected.current_index;
    LIST_IDS.with(|l| *l.borrow_mut() = projected.ids);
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


pub use viewer::{close, on_overlay_closed, open_list, open_message, show_block, show_report, toggle};
use viewer::{find_artifact, mark_panel_open, open_artifact_item, show_list, step_item};
