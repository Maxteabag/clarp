//! Right-hand slide-in Artifacts side panel (`artifact_panel.slint`).
//!
//! Opens reports, documents, plans, research, code blocks, tables, images,
//! long messages, and the active chat's artifacts list docked alongside the
//! live chat workspace so the user can keep talking to the agent while reading.

use std::cell::{Cell, RefCell};
use std::rc::Rc;
use std::time::Duration;

use serde_json::Value;
use slint::{ComponentHandle, Model, ModelRc, SharedString, VecModel};

use crate::panel_webview::{self, MountOutcome, PreviewBounds};
use crate::{App, AppWindow, ArtifactPanelBridge, LinkHints, MessageBlock, PanelArtifactItem, PlaybackBridge, TableRow};

#[derive(Clone, Default)]
struct MessageContext {
    session: String,
    message_id: String,
    markdown: String,
}

thread_local! {
    /// The artifact_id currently displayed in the panel ("" when showing a
    /// code/table block, a message, or the chat artifacts list).
    static CURRENT_ID: RefCell<String> = const { RefCell::new(String::new()) };
    /// Whether the currently displayed panel item is an HTML / SVG artifact
    /// eligible for the lazy embedded WebView.
    static CURRENT_IS_HTML: Cell<bool> = const { Cell::new(false) };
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
}

pub fn is_open(window: &AppWindow) -> bool {
    window.global::<ArtifactPanelBridge>().get_open()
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
            window.invoke_report_open_browser();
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
        if panel_webview::is_alive() {
            panel_webview::set_bounds(bounds);
        } else if let (Some(app), Some(window)) = (crate::app(), crate::window()) {
            sync_webview(&app, &window);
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
        bridge.set_webview_active(false);
        bridge.set_webview_hint(SharedString::new());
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
    let outcome = panel_webview::sync(window, should_exist && (!url.is_empty() || !visible), visible, &url, bounds);
    match outcome {
        MountOutcome::Active => {
            bridge.set_webview_active(true);
            bridge.set_webview_hint(SharedString::new());
        }
        MountOutcome::Hidden | MountOutcome::TornDown => {
            bridge.set_webview_active(false);
            bridge.set_webview_hint(SharedString::new());
        }
        MountOutcome::Fallback(hint) => {
            bridge.set_webview_active(false);
            bridge.set_webview_hint(hint.into());
        }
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

/// Saves an assistant message from a chat pane as a persistent `research`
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

fn kind_badge(artifact: &Value) -> String {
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
    let mut ids = Vec::with_capacity(artifacts.len());
    let mut items = Vec::with_capacity(artifacts.len());
    let mut current_index: i32 = -1;
    // Newest first (`artifacts_for_session` is already ordered newest-first).
    for (idx, a) in artifacts.iter().enumerate() {
        let id = a.get("artifact_id").and_then(Value::as_str).unwrap_or_default().to_owned();
        if id.is_empty() {
            continue;
        }
        let title = a
            .get("title")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .unwrap_or(&id)
            .to_owned();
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
    let bridge = window.global::<ArtifactPanelBridge>();
    bridge.set_items(ModelRc::new(VecModel::from(items)));
    bridge.set_total_count(total);
    bridge.set_current_index(current_index);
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
    CURRENT_ID.with(|c| c.borrow_mut().clear());
    CURRENT_IS_HTML.with(|h| h.set(false));
    CURRENT_MESSAGE.with(|m| *m.borrow_mut() = None);
    let name = if session.is_empty() {
        String::new()
    } else {
        app.engine.borrow().chat_name(session)
    };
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
    bridge.set_links(0);
    bridge.set_can_save_artifact(false);
    bridge.set_saved_artifact(false);
    bridge.set_fullscreen(false);
    sync_chat_artifacts(app, window);
    bridge.set_open(true);
    sync_webview(app, window);
}

fn open_artifact_item(app: &App, window: &AppWindow, id: &str) {
    let artifact = app
        .engine
        .borrow()
        .update_artifacts()
        .iter()
        .find(|a| a.get("artifact_id").and_then(Value::as_str) == Some(id))
        .cloned();
    let Some(artifact) = artifact else { return };
    let kind = artifact.get("type").and_then(Value::as_str).unwrap_or_default();
    let is_viewable = matches!(kind, "plan" | "code_change" | "data" | "release")
        && crate::artifacts_view::detail(app, id).is_some()
        || artifact.as_object().is_some_and(clarp_core::text::artifact_is_viewable_report)
        || (kind == "html_form" && crate::artifacts_view::html_report(app, id).is_some());
    if is_viewable {
        crate::updates_view::open_report(app, window, id);
    } else {
        crate::artifacts_view::open(app, window, id);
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
    bridge.set_links(links);
    bridge.set_can_save_artifact(is_message);
    bridge.set_saved_artifact(false);
    bridge.set_blocks(blocks);
    sync_chat_artifacts(app, window);
    bridge.set_open(true);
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
    CURRENT_ID.with(|c| c.borrow_mut().clear());
    CURRENT_IS_HTML.with(|h| h.set(false));
    CURRENT_MESSAGE.with(|m| *m.borrow_mut() = None);
    let is_code = block.kind == "code";
    let bridge = window.global::<ArtifactPanelBridge>();
    bridge.set_wrap(true);
    bridge.set_browser(false);
    bridge.set_links(0);
    bridge.set_can_save_artifact(false);
    bridge.set_saved_artifact(false);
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
            && (a.as_object().is_some_and(clarp_core::text::artifact_is_viewable_report)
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

/// Closes the side panel and clears `"report"` / `"block"` overlay if active.
pub fn close(app: &App, window: &AppWindow) {
    let bridge = window.global::<ArtifactPanelBridge>();
    bridge.set_open(false);
    bridge.set_fullscreen(false);
    bridge.set_can_save_artifact(false);
    bridge.set_saved_artifact(false);
    bridge.set_webview_active(false);
    bridge.set_webview_hint(SharedString::new());
    CURRENT_ID.with(|c| c.borrow_mut().clear());
    CURRENT_IS_HTML.with(|h| h.set(false));
    CURRENT_MESSAGE.with(|m| *m.borrow_mut() = None);
    panel_webview::teardown();
    let overlay = app.overlay.borrow().clone();
    if overlay == "report" || overlay == crate::block_view::OVERLAY {
        crate::commands::close_overlay(app, window);
    }
}

/// Called from `commands::close_overlay` when `"report"` or `"block"` closes.
pub fn on_overlay_closed(window: &AppWindow, closed: &str) {
    if closed == "report" || closed == crate::block_view::OVERLAY {
        let bridge = window.global::<ArtifactPanelBridge>();
        bridge.set_open(false);
        bridge.set_fullscreen(false);
        bridge.set_can_save_artifact(false);
        bridge.set_saved_artifact(false);
        bridge.set_webview_active(false);
        bridge.set_webview_hint(SharedString::new());
        CURRENT_ID.with(|c| c.borrow_mut().clear());
        CURRENT_IS_HTML.with(|h| h.set(false));
        CURRENT_MESSAGE.with(|m| *m.borrow_mut() = None);
        panel_webview::teardown();
    }
}
