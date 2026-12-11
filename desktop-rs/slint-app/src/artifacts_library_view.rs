//! Global cross-agent Artifacts Library surface (`artifacts_library.slint`):
//! thin Slint bridge bindings over [`clarp_presenter::artifacts_library`].

use std::cell::{Cell, RefCell};
use std::rc::Rc;
use std::time::Duration;

use chrono::Utc;
use clarp_core::json;
use clarp_engine::Change;
use clarp_presenter::artifacts_library::{self as presenter, ArtifactFilter};
use serde_json::Value;
use slint::ComponentHandle;

use crate::{App, AppWindow, ArtifactLibraryItem, ArtifactsLibraryBridge, model_sync, pump_now};

thread_local! {
    static FILTER: Cell<ArtifactFilter> = const { Cell::new(ArtifactFilter::All) };
    static QUERY: RefCell<String> = const { RefCell::new(String::new()) };
    static ARMED_DELETE: RefCell<Option<String>> = const { RefCell::new(None) };
    static POLL: RefCell<Option<slint::Timer>> = const { RefCell::new(None) };
}

/// Wires `ArtifactsLibraryBridge` callbacks once when the main window is created.
pub fn wire(window: &AppWindow) {
    let bridge = window.global::<ArtifactsLibraryBridge>();
    bridge.on_refresh(|| {
        if let Some(app) = crate::app() {
            refresh_now(&app);
        }
    });
    bridge.on_set_filter(|raw| {
        FILTER.with(|f| f.set(ArtifactFilter::parse(&raw)));
        ARMED_DELETE.with(|a| *a.borrow_mut() = None);
        if let (Some(app), Some(window)) = (crate::app(), crate::window()) {
            show(&app, &window);
        }
    });
    bridge.on_set_query(|q| {
        QUERY.with(|s| *s.borrow_mut() = q.to_string());
        ARMED_DELETE.with(|a| *a.borrow_mut() = None);
        if let (Some(app), Some(window)) = (crate::app(), crate::window()) {
            show(&app, &window);
        }
    });
    bridge.on_open_artifact(|id| {
        if let (Some(app), Some(window)) = (crate::app(), crate::window()) {
            open_artifact(&app, &window, &id);
        }
    });
    bridge.on_open_chat(|session| {
        if let (Some(app), Some(window)) = (crate::app(), crate::window()) {
            crate::updates_view::open_chat(&app, &window, &session);
        }
    });
    bridge.on_delete_artifact(|id| {
        if let (Some(app), Some(window)) = (crate::app(), crate::window()) {
            delete_artifact(&app, &window, &id);
        }
    });
    bridge.on_cancel_delete_artifact(|| {
        if let (Some(app), Some(window)) = (crate::app(), crate::window()) {
            ARMED_DELETE.with(|a| *a.borrow_mut() = None);
            show(&app, &window);
        }
    });
}

/// Drops off-surface models and stops background polling when hidden.
pub fn clear_if_hidden(window: &AppWindow) {
    if window.get_surface() == "artifacts" {
        return;
    }
    POLL.with(|p| p.borrow_mut().take());
    ARMED_DELETE.with(|a| *a.borrow_mut() = None);
    let bridge = window.global::<ArtifactsLibraryBridge>();
    model_sync::clear_model_rc(&bridge.get_items(), |m| bridge.set_items(m));
}

pub fn show(app: &App, window: &AppWindow) {
    if window.get_surface() != "artifacts" {
        clear_if_hidden(window);
        return;
    }
    let filter = FILTER.with(Cell::get);
    let query = QUERY.with(|q| q.borrow().clone());
    let armed = ARMED_DELETE.with(|a| a.borrow().clone());
    let vm = {
        let engine = app.engine.borrow();
        presenter::project_artifacts_library(&*engine, filter, &query, armed.as_deref(), Utc::now())
    };
    let rows: Vec<ArtifactLibraryItem> = vm
        .items
        .into_iter()
        .map(|a| ArtifactLibraryItem {
            id: a.id.into(),
            kind: a.kind.into(),
            raw_kind: a.raw_kind.into(),
            category: a.category.into(),
            tone: a.tone.into(),
            title: a.title.into(),
            summary: a.summary.into(),
            agent_name: a.agent_name.into(),
            session: a.session.into(),
            updated_label: a.updated_label.into(),
            outcome: a.outcome.into(),
            failed: a.failed,
            progress: a.progress.into(),
            can_open: a.can_open,
            can_delete: a.can_delete,
            confirm_delete: a.confirm_delete,
            deleting: a.deleting,
        })
        .collect();
    let bridge = window.global::<ArtifactsLibraryBridge>();
    model_sync::sync_model_rc(&bridge.get_items(), rows, |m| bridge.set_items(m));
    if bridge.get_filter().as_str() != vm.filter.as_str() {
        bridge.set_filter(vm.filter.into());
    }
    if bridge.get_query().as_str() != vm.query.as_str() {
        bridge.set_query(vm.query.into());
    }
    if bridge.get_total_count() != vm.total_count {
        bridge.set_total_count(vm.total_count);
    }
    if bridge.get_count_all() != vm.count_all {
        bridge.set_count_all(vm.count_all);
    }
    if bridge.get_count_reports() != vm.count_reports {
        bridge.set_count_reports(vm.count_reports);
    }
    if bridge.get_count_plans() != vm.count_plans {
        bridge.set_count_plans(vm.count_plans);
    }
    if bridge.get_count_decisions() != vm.count_decisions {
        bridge.set_count_decisions(vm.count_decisions);
    }
    if bridge.get_count_media() != vm.count_media {
        bridge.set_count_media(vm.count_media);
    }
    if bridge.get_count_files() != vm.count_files {
        bridge.set_count_files(vm.count_files);
    }
    if bridge.get_loading() != vm.loading {
        bridge.set_loading(vm.loading);
    }
    if bridge.get_error().as_str() != vm.error.as_str() {
        bridge.set_error(vm.error.into());
    }
}

pub fn refresh_now(app: &Rc<App>) {
    app.engine.borrow_mut().load_artifacts_library();
    pump_now(app);
}

pub fn open(app: &App, window: &AppWindow) {
    window.set_surface("artifacts".into());
    crate::updates_view::clear_if_hidden(window);
    crate::teams_view::clear_if_hidden(window);
    crate::intentions_view::clear_if_hidden(window);
    crate::dashboards_view::clear_if_hidden(window);
    crate::org_view::clear_if_hidden(window);
    app.engine.borrow_mut().load_artifacts_library();
    show(app, window);
    crate::motion::sync(app, window);
    window.invoke_focus_artifacts_library();
    let timer = slint::Timer::default();
    timer.start(slint::TimerMode::Repeated, Duration::from_secs(10), || {
        let (Some(app), Some(window)) = (crate::app(), crate::window()) else {
            return;
        };
        if window.get_surface() != "artifacts" {
            POLL.with(|p| p.borrow_mut().take());
            return;
        }
        app.engine.borrow_mut().poll_updates();
        pump_now(&app);
    });
    POLL.with(|p| *p.borrow_mut() = Some(timer));
}

pub fn refresh(app: &App, window: &AppWindow, changes: &[Change]) {
    if changes
        .iter()
        .any(|c| matches!(c, Change::Updates | Change::Roster | Change::Connection))
    {
        show(app, window);
    }
}

fn open_artifact(app: &App, window: &AppWindow, artifact_id: &str) {
    if artifact_id.is_empty() {
        return;
    }
    let raw_kind = app
        .engine
        .borrow()
        .artifact_by_id(artifact_id)
        .and_then(|v| v.get("type").and_then(Value::as_str).map(str::to_owned))
        .unwrap_or_default();
    match raw_kind.as_str() {
        "video" | "audio" | "directory" | "workflow_run" => {
            crate::artifacts_view::open(app, window, artifact_id);
        }
        _ => {
            crate::artifact_panel::open_artifact(app, window, artifact_id);
        }
    }
}

fn delete_artifact(app: &Rc<App>, window: &AppWindow, artifact_id: &str) {
    if artifact_id.is_empty() {
        return;
    }
    let already_armed = ARMED_DELETE.with(|a| a.borrow().as_deref() == Some(artifact_id));
    if !already_armed {
        ARMED_DELETE.with(|a| *a.borrow_mut() = Some(artifact_id.to_owned()));
        show(app, window);
        return;
    }
    ARMED_DELETE.with(|a| *a.borrow_mut() = None);
    let updated_at = {
        let engine = app.engine.borrow();
        engine
            .artifact_by_id(artifact_id)
            .map(|v| json::js_number(v.get("updated_at")) as i64)
            .unwrap_or(0)
    };
    app.engine
        .borrow_mut()
        .discard_artifact(artifact_id, updated_at);
    show(app, window);
    pump_now(app);
}
