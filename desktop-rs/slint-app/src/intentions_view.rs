//! Intentions surface (`intentions.slint`): filter chips, calm scannable list,
//! unlinked live activity toggle, and a detail drawer with immutable source prompts,
//! evidence targets, status transitions, and quick actions (open chat, dismiss, delete).

use std::cell::{Cell, RefCell};
use std::time::Duration;

use chrono::{DateTime, Local, Utc};
use clarp_core::intentions::{IntentionFilter, IntentionItem, IntentionStatus};
use clarp_engine::Change;
use slint::{ComponentHandle, SharedString};

use crate::{
    App, AppWindow, IntentionEvidenceView, IntentionHistoryView, IntentionPromptView,
    IntentionRow, IntentionsBridge, model_sync, pump_now,
};

thread_local! {
    static SHOW_UNCAPTURED: Cell<bool> = const { Cell::new(false) };
    static POLL: RefCell<Option<slint::Timer>> = const { RefCell::new(None) };
}

fn format_stamp(epoch_ms: i64) -> String {
    if epoch_ms <= 0 {
        return String::new();
    }
    let Some(utc) = DateTime::<Utc>::from_timestamp_millis(epoch_ms) else {
        return String::new();
    };
    let now = Utc::now();
    let delta = now.signed_duration_since(utc);
    if delta.num_seconds() < 60 {
        return "just now".to_owned();
    }
    if delta.num_minutes() < 60 {
        return format!("{}m ago", delta.num_minutes());
    }
    if delta.num_hours() < 24 {
        return format!("{}h ago", delta.num_hours());
    }
    if delta.num_days() < 7 {
        return format!("{}d ago", delta.num_days());
    }
    utc.with_timezone(&Local).format("%b %d").to_string()
}

fn progress_parts(item: &IntentionItem) -> (f32, String) {
    let Some(p) = item.effective_progress() else {
        return (-1.0, String::new());
    };
    let pct = (p * 100.0).round() as i32;
    let label = if item.total_steps > 0 {
        format!("{}/{} · {pct}%", item.completed_steps, item.total_steps)
    } else {
        format!("{pct}%")
    };
    (p as f32, label)
}

fn owner_label_for(engine: &clarp_engine::Engine, item: &IntentionItem) -> String {
    if !item.owner_name.is_empty() {
        return item.owner_name.clone();
    }
    if !item.owner_session.is_empty() {
        return engine.chat_name(&item.owner_session);
    }
    "Unassigned".to_owned()
}

fn to_row(engine: &clarp_engine::Engine, item: &IntentionItem, selected_id: &str) -> IntentionRow {
    let (progress, progress_label) = progress_parts(item);
    IntentionRow {
        id: item.id.clone().into(),
        title: item.title.clone().into(),
        status: item.status.as_str().into(),
        status_label: item.status.label().into(),
        tone: item.status.tone().into(),
        owner_label: owner_label_for(engine, item).into(),
        owner_session: item.owner_session.clone().into(),
        checkpoint: item.checkpoint.clone().into(),
        evidence_count: item.evidence.len() as i32,
        prompt_count: item.all_prompt_entries().len() as i32,
        progress,
        progress_label: progress_label.into(),
        live_working: item.is_live_working(),
        updated_label: format_stamp(item.updated_at).into(),
        tracked: item.is_tracked(),
        linked_plan_id: item.linked_plan_id.clone().into(),
        selected: item.id == selected_id,
    }
}

/// Wires `IntentionsBridge` callbacks once when the main window is created.
pub fn wire(window: &AppWindow) {
    let bridge = window.global::<IntentionsBridge>();
    bridge.on_refresh(|| {
        if let Some(app) = crate::app() {
            app.engine.borrow_mut().load_intentions();
            pump_now(&app);
        }
    });
    bridge.on_set_filter(|filter| {
        if let Some(app) = crate::app() {
            app.engine
                .borrow_mut()
                .set_intentions_filter(IntentionFilter::parse(&filter));
            pump_now(&app);
        }
    });
    bridge.on_set_query(|query| {
        if let Some(app) = crate::app() {
            app.engine.borrow_mut().set_intentions_query(&query);
            pump_now(&app);
        }
    });
    bridge.on_toggle_uncaptured(|| {
        let next = SHOW_UNCAPTURED.with(|s| {
            let next = !s.get();
            s.set(next);
            next
        });
        if let (Some(app), Some(window)) = (crate::app(), crate::window()) {
            app.engine.borrow_mut().set_intentions_include_uncaptured(next);
            pump_now(&app);
            show(&app, &window);
        }
    });
    bridge.on_select(|id| {
        if let Some(app) = crate::app() {
            let current = app.engine.borrow().selected_intention_id().to_owned();
            if current == id.as_str() {
                app.engine.borrow_mut().select_intention("");
            } else {
                app.engine.borrow_mut().select_intention(&id);
            }
            pump_now(&app);
        }
    });
    bridge.on_close_detail(|| {
        if let Some(app) = crate::app() {
            app.engine.borrow_mut().select_intention("");
            pump_now(&app);
        }
    });
    bridge.on_open_owner_chat(|session| {
        if let (Some(app), Some(window)) = (crate::app(), crate::window()) {
            crate::updates_view::open_chat(&app, &window, &session);
        }
    });
    bridge.on_set_status(|id, status| {
        if let Some(app) = crate::app() {
            app.engine
                .borrow_mut()
                .set_intention_status(&id, IntentionStatus::parse(&status), false);
            pump_now(&app);
        }
    });
    bridge.on_force_complete(|id| {
        if let Some(app) = crate::app() {
            app.engine.borrow_mut().complete_intention(&id, true);
            pump_now(&app);
        }
    });
    bridge.on_dismiss_evidence_gate(|| {
        if let Some(app) = crate::app() {
            app.engine.borrow_mut().clear_intentions_evidence_gate();
            pump_now(&app);
        }
    });
    bridge.on_dismiss_item(|id| {
        if let Some(app) = crate::app() {
            app.engine.borrow_mut().dismiss_intention(&id);
            pump_now(&app);
        }
    });
    bridge.on_delete_item(|id| {
        if let Some(app) = crate::app() {
            app.engine.borrow_mut().delete_intention(&id);
            pump_now(&app);
        }
    });
    bridge.on_promote_item(|projected_id, plan_id| {
        if let Some(app) = crate::app() {
            app.engine
                .borrow_mut()
                .promote_intention(&projected_id, &plan_id);
            pump_now(&app);
        }
    });
    bridge.on_open_evidence(|target| {
        let trimmed = target.trim();
        if trimmed.starts_with("https://") || trimmed.starts_with("http://") {
            crate::platform::opener::open(trimmed, false);
        }
    });
    bridge.on_clear_notice(|| {
        if let Some(app) = crate::app() {
            app.engine.borrow_mut().clear_intentions_notice();
            pump_now(&app);
        }
    });
}

/// Drops off-surface models when Intentions is hidden.
pub fn clear_if_hidden(window: &AppWindow) {
    if window.get_surface() == "intentions" {
        return;
    }
    POLL.with(|p| p.borrow_mut().take());
    if let Some(app) = crate::app()
        && let Ok(mut engine) = app.engine.try_borrow_mut()
    {
        engine.set_intentions_watching(false);
    }
    let bridge = window.global::<IntentionsBridge>();
    model_sync::clear_model_rc(&bridge.get_items(), |m| bridge.set_items(m));
    model_sync::clear_model_rc(&bridge.get_uncaptured(), |m| bridge.set_uncaptured(m));
    model_sync::clear_model_rc(&bridge.get_sel_prompts(), |m| bridge.set_sel_prompts(m));
    model_sync::clear_model_rc(&bridge.get_sel_evidence(), |m| bridge.set_sel_evidence(m));
    model_sync::clear_model_rc(&bridge.get_sel_history(), |m| bridge.set_sel_history(m));
}

pub fn show(app: &App, window: &AppWindow) {
    let attention = app.engine.borrow().intentions_attention_count() as i32;
    window.set_intentions_attention(attention);
    if window.get_surface() != "intentions" {
        clear_if_hidden(window);
        return;
    }
    let engine = app.engine.borrow();
    let bridge = window.global::<IntentionsBridge>();
    let selected_id = engine.selected_intention_id().to_owned();
    let rows: Vec<IntentionRow> = engine
        .filtered_intentions()
        .into_iter()
        .map(|item| to_row(&engine, item, &selected_id))
        .collect();
    let uncaptured: Vec<IntentionRow> = engine
        .filtered_uncaptured_intentions()
        .into_iter()
        .map(|item| to_row(&engine, item, &selected_id))
        .collect();
    let summary = engine.intentions_summary();

    model_sync::sync_model_rc(&bridge.get_items(), rows, |m| bridge.set_items(m));
    model_sync::sync_model_rc(&bridge.get_uncaptured(), uncaptured, |m| {
        bridge.set_uncaptured(m)
    });
    bridge.set_show_uncaptured(SHOW_UNCAPTURED.with(Cell::get));
    bridge.set_filter(engine.intentions_filter().id().into());
    let query = engine.intentions_query();
    if bridge.get_query().as_str() != query {
        bridge.set_query(query.into());
    }
    bridge.set_count_active(summary.active_open_count() as i32);
    bridge.set_count_attention(summary.attention as i32);
    bridge.set_count_done(summary.finished_count() as i32);
    bridge.set_count_all(summary.total as i32);
    bridge.set_count_uncaptured(summary.uncaptured_count.max(engine.uncaptured_intentions().len()) as i32);
    bridge.set_loading(engine.intentions_loading());
    bridge.set_mutating(engine.intentions_mutating());
    bridge.set_error(engine.intentions_error().into());
    bridge.set_notice(engine.intentions_notice().into());

    if let Some((gate_id, gate_msg)) = engine.intentions_evidence_gate() {
        bridge.set_evidence_gate_id(gate_id.into());
        bridge.set_evidence_gate_message(gate_msg.into());
    } else {
        bridge.set_evidence_gate_id(SharedString::new());
        bridge.set_evidence_gate_message(SharedString::new());
    }

    if let Some(sel) = engine.selected_intention() {
        let (progress, progress_label) = progress_parts(sel);
        let workers = sel
            .worker_sessions
            .iter()
            .map(|w| engine.chat_name(w))
            .collect::<Vec<_>>()
            .join(", ");
        let prompts: Vec<IntentionPromptView> = sel
            .all_prompt_entries()
            .into_iter()
            .map(|entry| IntentionPromptView {
                text: entry.text.into(),
                session: if entry.session.is_empty() {
                    SharedString::new()
                } else {
                    engine.chat_name(&entry.session).into()
                },
                time_label: format_stamp(entry.timestamp_ms).into(),
            })
            .collect();
        let evidence: Vec<IntentionEvidenceView> = sel
            .evidence
            .iter()
            .map(|ev| IntentionEvidenceView {
                kind: ev.kind.clone().into(),
                label: ev.display_label().into(),
                target: ev.target.clone().into(),
                clickable: ev.web_url().is_some(),
            })
            .collect();
        let history: Vec<IntentionHistoryView> = sel
            .status_history
            .iter()
            .rev()
            .map(|h| IntentionHistoryView {
                status_label: h.status.label().into(),
                tone: h.status.tone().into(),
                actor: h.actor.clone().into(),
                note: h.note.clone().into(),
                time_label: format_stamp(h.at_ms).into(),
            })
            .collect();

        bridge.set_has_selected(true);
        bridge.set_sel_id(sel.id.clone().into());
        bridge.set_sel_title(sel.title.clone().into());
        bridge.set_sel_summary(sel.summary.clone().into());
        bridge.set_sel_status(sel.status.as_str().into());
        bridge.set_sel_status_label(sel.status.label().into());
        bridge.set_sel_tone(sel.status.tone().into());
        bridge.set_sel_tracked(sel.is_tracked());
        bridge.set_sel_owner_label(owner_label_for(&engine, sel).into());
        bridge.set_sel_owner_session(sel.owner_session.clone().into());
        bridge.set_sel_live_state(if sel.is_live_working() {
            sel.live_state.replace('_', " ").into()
        } else {
            SharedString::new()
        });
        bridge.set_sel_workers(workers.into());
        bridge.set_sel_checkpoint(sel.checkpoint.clone().into());
        bridge.set_sel_progress(progress);
        bridge.set_sel_progress_label(progress_label.into());
        bridge.set_sel_updated_label(format_stamp(sel.updated_at).into());
        bridge.set_sel_linked_plan_id(sel.linked_plan_id.clone().into());
        model_sync::sync_model_rc(&bridge.get_sel_prompts(), prompts, |m| {
            bridge.set_sel_prompts(m)
        });
        model_sync::sync_model_rc(&bridge.get_sel_evidence(), evidence, |m| {
            bridge.set_sel_evidence(m)
        });
        model_sync::sync_model_rc(&bridge.get_sel_history(), history, |m| {
            bridge.set_sel_history(m)
        });
    } else {
        bridge.set_has_selected(false);
        bridge.set_sel_id(SharedString::new());
        model_sync::clear_model_rc(&bridge.get_sel_prompts(), |m| bridge.set_sel_prompts(m));
        model_sync::clear_model_rc(&bridge.get_sel_evidence(), |m| bridge.set_sel_evidence(m));
        model_sync::clear_model_rc(&bridge.get_sel_history(), |m| bridge.set_sel_history(m));
    }
}

pub fn refresh(app: &App, window: &AppWindow, changes: &[Change]) {
    if changes
        .iter()
        .any(|c| matches!(c, Change::Intentions | Change::Roster | Change::Connection))
    {
        show(app, window);
    }
}

pub fn open(app: &App, window: &AppWindow) {
    window.set_surface("intentions".into());
    crate::updates_view::clear_if_hidden(window);
    crate::teams_view::clear_if_hidden(window);
    crate::dashboards_view::clear_if_hidden(window);
    crate::org_view::clear_if_hidden(window);
    {
        let mut engine = app.engine.borrow_mut();
        engine.set_intentions_watching(true);
        let include = SHOW_UNCAPTURED.with(Cell::get);
        if engine.intentions_include_uncaptured() != include {
            engine.set_intentions_include_uncaptured(include);
        } else {
            engine.load_intentions();
        }
    }
    show(app, window);
    crate::motion::sync(app, window);
    window.invoke_focus_intentions();
    let timer = slint::Timer::default();
    timer.start(slint::TimerMode::Repeated, Duration::from_secs(15), || {
        let (Some(app), Some(window)) = (crate::app(), crate::window()) else {
            return;
        };
        if window.get_surface() != "intentions" {
            POLL.with(|p| p.borrow_mut().take());
            return;
        }
        let should = {
            let engine = app.engine.borrow();
            engine.connected() && !engine.outage_active() && !engine.intentions_loading()
        };
        if should {
            app.engine.borrow_mut().load_intentions();
            pump_now(&app);
        }
    });
    POLL.with(|p| *p.borrow_mut() = Some(timer));
}
