//! Right-hand slide-in Artifacts side panel (`artifact_panel.slint`).
//!
//! Opens reports, documents, plans, research, code blocks, tables, images,
//! long messages, and the active chat's artifacts list docked alongside the
//! live chat workspace so the user can keep talking to the agent while reading.

use std::cell::RefCell;

use serde_json::Value;
use slint::{ComponentHandle, Model, ModelRc, SharedString, VecModel};

use crate::{App, AppWindow, ArtifactPanelBridge, MessageBlock, PanelArtifactItem, TableRow};

thread_local! {
    /// The artifact_id currently displayed in the panel ("" when showing a
    /// code/table block, a message, or the chat artifacts list).
    static CURRENT_ID: RefCell<String> = const { RefCell::new(String::new()) };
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
    // Newest first
    for (idx, a) in artifacts.iter().rev().enumerate() {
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
    bridge.set_fullscreen(false);
    sync_chat_artifacts(app, window);
    bridge.set_open(true);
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
    bridge.set_blocks(blocks);
    sync_chat_artifacts(app, window);
    bridge.set_open(true);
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
    let is_code = block.kind == "code";
    let bridge = window.global::<ArtifactPanelBridge>();
    bridge.set_wrap(true);
    bridge.set_browser(false);
    bridge.set_links(0);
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
    let blocks: Vec<MessageBlock> = clarp_engine::blocks::blocks(&raw)
        .iter()
        .map(|b| crate::view::message_block(b, false))
        .collect();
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
    CURRENT_ID.with(|c| c.borrow_mut().clear());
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
        CURRENT_ID.with(|c| c.borrow_mut().clear());
    }
}
