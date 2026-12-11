//! Intentions surface (`intentions.slint`): filter chips, calm scannable list,
//! unlinked live activity toggle, and a detail drawer with immutable source prompts,
//! evidence targets, status transitions, and quick actions (open chat, dismiss, delete).

use std::cell::{Cell, RefCell};
use std::time::Duration;

use chrono::Utc;
use clarp_core::intentions::{IntentionFilter, IntentionStatus};
use clarp_engine::Change;
use clarp_presenter::intentions::{self as presenter, IntentionRowVm};
use slint::{ComponentHandle, SharedString};

use crate::{
    App, AppWindow, IntentionEvidenceView, IntentionHistoryView, IntentionPromptView,
    IntentionRow, IntentionsBridge, model_sync, pump_now,
};

thread_local! {
    static SHOW_UNCAPTURED: Cell<bool> = const { Cell::new(false) };
    static POLL: RefCell<Option<slint::Timer>> = const { RefCell::new(None) };
}

fn to_slint_row(r: IntentionRowVm) -> IntentionRow {
    IntentionRow {
        id: r.id.into(),
        title: r.title.into(),
        status: r.status.into(),
        status_label: r.status_label.into(),
        tone: r.tone.into(),
        owner_label: r.owner_label.into(),
        owner_session: r.owner_session.into(),
        checkpoint: r.checkpoint.into(),
        evidence_count: r.evidence_count,
        prompt_count: r.prompt_count,
        progress: r.progress,
        progress_label: r.progress_label.into(),
        live_working: r.live_working,
        updated_label: r.updated_label.into(),
        tracked: r.tracked,
        linked_plan_id: r.linked_plan_id.into(),
        selected: r.selected,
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
            crate::view::open_link(trimmed);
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
    let vm = {
        let engine = app.engine.borrow();
        presenter::project_intentions_surface(&*engine, Utc::now())
    };
    let bridge = window.global::<IntentionsBridge>();
    let rows: Vec<IntentionRow> = vm.items.into_iter().map(to_slint_row).collect();
    let uncaptured: Vec<IntentionRow> = vm.uncaptured.into_iter().map(to_slint_row).collect();

    model_sync::sync_model_rc(&bridge.get_items(), rows, |m| bridge.set_items(m));
    model_sync::sync_model_rc(&bridge.get_uncaptured(), uncaptured, |m| {
        bridge.set_uncaptured(m)
    });
    bridge.set_show_uncaptured(SHOW_UNCAPTURED.with(Cell::get));
    bridge.set_filter(vm.filter.into());
    if bridge.get_query().as_str() != vm.query.as_str() {
        bridge.set_query(vm.query.into());
    }
    bridge.set_count_active(vm.count_active);
    bridge.set_count_attention(vm.count_attention);
    bridge.set_count_done(vm.count_done);
    bridge.set_count_all(vm.count_all);
    bridge.set_count_uncaptured(vm.count_uncaptured);
    bridge.set_loading(vm.loading);
    bridge.set_mutating(vm.mutating);
    bridge.set_error(vm.error.into());
    bridge.set_notice(vm.notice.into());
    bridge.set_evidence_gate_id(vm.evidence_gate_id.into());
    bridge.set_evidence_gate_message(vm.evidence_gate_message.into());

    if let Some(sel) = vm.selected {
        let prompts: Vec<IntentionPromptView> = sel
            .prompts
            .into_iter()
            .map(|p| IntentionPromptView {
                text: p.text.into(),
                session: p.session.into(),
                time_label: p.time_label.into(),
            })
            .collect();
        let evidence: Vec<IntentionEvidenceView> = sel
            .evidence
            .into_iter()
            .map(|ev| IntentionEvidenceView {
                kind: ev.kind.into(),
                label: ev.label.into(),
                target: ev.target.into(),
                clickable: ev.clickable,
            })
            .collect();
        let history: Vec<IntentionHistoryView> = sel
            .history
            .into_iter()
            .map(|h| IntentionHistoryView {
                status_label: h.status_label.into(),
                tone: h.tone.into(),
                actor: h.actor.into(),
                note: h.note.into(),
                time_label: h.time_label.into(),
            })
            .collect();

        bridge.set_has_selected(true);
        bridge.set_sel_id(sel.id.into());
        bridge.set_sel_title(sel.title.into());
        bridge.set_sel_summary(sel.summary.into());
        bridge.set_sel_status(sel.status.into());
        bridge.set_sel_status_label(sel.status_label.into());
        bridge.set_sel_tone(sel.tone.into());
        bridge.set_sel_tracked(sel.tracked);
        bridge.set_sel_owner_label(sel.owner_label.into());
        bridge.set_sel_owner_session(sel.owner_session.into());
        bridge.set_sel_live_state(sel.live_state.into());
        bridge.set_sel_workers(sel.workers.into());
        bridge.set_sel_checkpoint(sel.checkpoint.into());
        bridge.set_sel_progress(sel.progress);
        bridge.set_sel_progress_label(sel.progress_label.into());
        bridge.set_sel_updated_label(sel.updated_label.into());
        bridge.set_sel_linked_plan_id(sel.linked_plan_id.into());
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
    crate::artifacts_library_view::clear_if_hidden(window);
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
