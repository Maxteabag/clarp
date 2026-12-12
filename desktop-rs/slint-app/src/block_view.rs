//! A code block or a table over the window (`block_view.slint`): a click on
//! a code block, or a wide table's expand icon, opens it; its copy icons
//! (the chat's and the viewer's) put the code, or the table's Markdown, on
//! the clipboard. Also bridges inline citation chips and interactive pre-flight
//! plan card actions from `transcript.slint`.

use slint::{ComponentHandle, Model, ModelRc, VecModel};

use crate::{App, AppWindow, BlockBridge, MessageBlock, TableRow};

pub const OVERLAY: &str = "block";

/// Formats the chat message sent (or drafted) when the user clicks
/// **Approve & Run** or **Request Changes** on an inline Plan card.
pub fn format_plan_action_prompt(approve: bool, edited_steps: &str) -> String {
    let edited = edited_steps.trim();
    if approve {
        if edited.is_empty() {
            "Approved: please proceed with executing this plan.".to_owned()
        } else {
            format!("Approved with updated steps. Please execute this plan:\n\n{edited}")
        }
    } else if edited.is_empty() {
        "Please revise the plan before running: ".to_owned()
    } else {
        format!("Please update the plan with these changes before running:\n\n{edited}\n\n")
    }
}

pub fn bind(window: &AppWindow) {
    let bridge = window.global::<BlockBridge>();
    bridge.on_copy(|text| {
        if let Err(error) = crate::platform::clipboard::copy(&text)
            && let Some(app) = crate::app()
        {
            // i18n: error line over the chat when a copy icon could not put the text on the clipboard; {} is the system's reason
            app.engine.borrow_mut().report_error(&clarp_core::tr!("Could not copy: {}", error));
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
    bridge.on_message_sources_count(|pane, id, _rev| {
        crate::artifact_panel::message_sources_count(&pane, &id)
    });
    bridge.on_message_sources_chips(|pane, id, _rev| {
        ModelRc::new(VecModel::from(crate::artifact_panel::message_sources_chips(&pane, &id)))
    });
    bridge.on_open_message_sources(|pane, id| {
        if let (Some(app), Some(window)) = (crate::app(), crate::window()) {
            crate::artifact_panel::open_message_sources(&app, &window, &pane, &id);
        }
    });
    bridge.on_open_citation(|kind, target| {
        if let (Some(app), Some(window)) = (crate::app(), crate::window()) {
            crate::artifact_panel::open_source_target(&app, &window, &kind, &target);
        }
    });
    bridge.on_plan_steps_text(|artifact_id| {
        if let Some(app) = crate::app() {
            return crate::artifacts_view::plan_steps_markdown(&app, &artifact_id).into();
        }
        Default::default()
    });
    bridge.on_plan_approve(|pane_id, _plan_id, edited_steps| {
        if let (Some(app), Some(window)) = (crate::app(), crate::window()) {
            let session = app.session_of(&pane_id);
            let session = if session.is_empty() { app.active_session() } else { session };
            if !session.is_empty() {
                let prompt = format_plan_action_prompt(true, &edited_steps);
                app.engine.borrow_mut().send_to(&session, &prompt, true);
                crate::pump_now(&app);
                // i18n: Chat plan card, confirmation after the user approves the suggested plan
                crate::artifact_panel::show_save_toast(&window, &clarp_core::tr!("Plan approved"));
            }
        }
    });
    bridge.on_plan_request_changes(|pane_id, _plan_id, edited_steps| {
        if let Some(app) = crate::app() {
            let target_pane = if pane_id.is_empty() {
                app.active_id().to_string()
            } else {
                pane_id.to_string()
            };
            if !target_pane.is_empty() {
                let prompt = format_plan_action_prompt(false, &edited_steps);
                app.set_draft_at(&target_pane, &prompt, prompt.len());
                app.focus_composer();
            }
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
    let report = window.global::<crate::ReportBridge>();
    crate::model_sync::sync_model_rc(&report.get_block_view_body(), body, |m| {
        report.set_block_view_body(m);
    });
    let body_model = report.get_block_view_body();
    if report.get_block_view_head() != head {
        report.set_block_view_head(head.clone());
    }
    if report.get_block_view() != block {
        report.set_block_view(block.clone());
    }
    crate::artifact_panel::show_block(app, window, block, head, body_model);
    crate::commands::open_overlay(app, window, OVERLAY);
    window.invoke_focus_block_view();
}

#[cfg(test)]
mod tests {
    use super::format_plan_action_prompt;

    #[test]
    fn plan_action_prompts_cover_approval_edits_and_revisions() {
        let plain_ok = format_plan_action_prompt(true, "");
        assert!(plain_ok.contains("Approved"));

        let edited_ok = format_plan_action_prompt(true, "- [ ] Step A\n- [ ] Step B");
        assert!(edited_ok.contains("updated steps"));
        assert!(edited_ok.contains("- [ ] Step A"));

        let plain_rev = format_plan_action_prompt(false, "");
        assert!(plain_rev.contains("revise the plan"));

        let edited_rev = format_plan_action_prompt(false, "- [ ] Only step 1");
        assert!(edited_rev.contains("- [ ] Only step 1"));
    }
}
