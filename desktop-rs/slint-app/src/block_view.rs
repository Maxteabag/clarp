//! A code block or a table over the window (`block_view.slint`): a click on
//! a code block, or a wide table's expand icon, opens it; its copy icons
//! (the chat's and the viewer's) put the code, or the table's Markdown, on
//! the clipboard.

use slint::{ComponentHandle, Model};

use crate::{App, AppWindow, BlockBridge, MessageBlock, TableRow};

pub const OVERLAY: &str = "block";

pub fn bind(window: &AppWindow) {
    let bridge = window.global::<BlockBridge>();
    bridge.on_copy(|text| {
        if let Err(error) = crate::platform::clipboard::copy(&text) {
            if let Some(app) = crate::app() {
                // i18n: error line over the chat when a copy icon could not put the text on the clipboard; {} is the system's reason
                app.engine.borrow_mut().report_error(&clarp_core::tr!("Could not copy: {}", error));
            }
        }
    });
    bridge.on_open(|block| {
        if let (Some(app), Some(window)) = (crate::app(), crate::window()) {
            open(&app, &window, block);
        }
    });
    bridge.on_open_message(|pane, id| {
        if let (Some(app), Some(window)) = (crate::app(), crate::window()) {
            crate::artifact_panel::open_message(&app, &window, &pane, &id);
        }
    });
    bridge.on_save_message_artifact(|pane, id| {
        if let (Some(app), Some(window)) = (crate::app(), crate::window()) {
            crate::artifact_panel::save_message_as_artifact(&app, &window, &pane, &id);
        }
    });
}

/// Shows `block` in the right-hand slide-in side panel, keeping `block_view`
/// properties in sync for keyboard & test compatibility.
pub fn open(app: &App, window: &AppWindow, block: MessageBlock) {
    let rows: Vec<TableRow> = block.rows.iter().collect();
    let (head, body) = match rows.split_first() {
        Some((head, body)) => (head.clone(), body.to_vec()),
        None => (TableRow::default(), Vec::new()),
    };
    crate::model_sync::sync_model_rc(&window.get_block_view_body(), body, |m| {
        window.set_block_view_body(m);
    });
    let body_model = window.get_block_view_body();
    if window.get_block_view_head() != head {
        window.set_block_view_head(head.clone());
    }
    if window.get_block_view() != block {
        window.set_block_view(block.clone());
    }
    crate::artifact_panel::show_block(app, window, block, head, body_model);
    crate::commands::open_overlay(app, window, OVERLAY);
    window.invoke_focus_block_view();
}
