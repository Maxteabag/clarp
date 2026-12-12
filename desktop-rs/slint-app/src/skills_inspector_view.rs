//! Loaded Skills & MCP Tools inspector modal (`ui/skills_inspector.slint`).
//!
//! Fetches `GET /skills/loaded` (with `?session=<slug>` when a chat is active)
//! and `GET /mcp/loaded` via `Engine::load_skills_and_mcp`, then projects rows
//! with `clarp_presenter::loaded_skills::project_loaded_inspector`.

use std::cell::RefCell;
use std::rc::Rc;

use clarp_presenter::loaded_skills::{FILTER_ALL, project_loaded_inspector};
use slint::{ComponentHandle, SharedString};

use crate::{App, AppWindow, LoadedSkillRow, SkillsInspectorBridge, model_sync, pump_now};

pub const OVERLAY: &str = "skills-inspector";

thread_local! {
    static TARGET_SESSION: RefCell<String> = const { RefCell::new(String::new()) };
    static SELECTED_ITEM: RefCell<Option<(String, String)>> = const { RefCell::new(None) };
}

fn to_slint_row(r: clarp_presenter::loaded_skills::InspectorRowVm) -> LoadedSkillRow {
    LoadedSkillRow {
        id: r.id.into(),
        kind: r.kind.into(),
        name: r.name.into(),
        description: r.description.into(),
        version: r.version.into(),
        source: r.source.into(),
        scope_label: r.scope_label.into(),
        badge_label: r.badge_label.into(),
        badge_tone: r.badge_tone.into(),
        locked: r.locked,
        policy: r.policy.into(),
        meta: r.meta.into(),
    }
}

/// Opens the Loaded Skills & Tools inspector for `session` (empty = active
/// selected chat, or Host-wide when no chat is open).
pub fn open(app: &Rc<App>, window: &AppWindow, session: Option<&str>) {
    let target = match session.map(str::trim).filter(|s| !s.is_empty()) {
        Some(s) => s.to_owned(),
        None => app.engine.borrow().selected_session().to_owned(),
    };
    TARGET_SESSION.with(|s| *s.borrow_mut() = target.clone());
    SELECTED_ITEM.with(|s| *s.borrow_mut() = None);
    let bridge = window.global::<SkillsInspectorBridge>();
    bridge.set_filter(FILTER_ALL.into());
    bridge.set_query(SharedString::new());
    bridge.set_has_selection(false);
    bridge.set_copied_id(false);
    app.engine.borrow_mut().load_skills_and_mcp(&target);
    pump_now(app);
    sync(app, window);
    crate::commands::open_overlay(app, window, OVERLAY);
    window.invoke_focus_skills_inspector();
}

/// Re-projects the inspector rows from `Engine` into `SkillsInspectorBridge`.
pub fn sync(app: &App, window: &AppWindow) {
    let Ok(engine) = app.engine.try_borrow() else { return };
    let session = TARGET_SESSION.with(|s| {
        let cur = s.borrow().clone();
        if cur.is_empty() {
            engine.selected_session().to_owned()
        } else {
            cur
        }
    });
    let bridge = window.global::<SkillsInspectorBridge>();
    let filter = bridge.get_filter().to_string();
    let query = bridge.get_query().to_string();

    let skills = engine.loaded_skills_for_session(&session);
    let mcp = engine.loaded_mcp_for_session(&session);
    let vm = project_loaded_inspector(&skills, &mcp, &filter, &query);

    let host_label = engine
        .managed_org_name_for_session(&session)
        .filter(|s| !s.is_empty())
        .or_else(|| {
            let n = engine.server_name();
            (!n.is_empty()).then(|| n.to_owned())
        })
        .unwrap_or_else(|| engine.base_url().to_owned());
    let session_label = if session.is_empty() {
        String::new()
    } else {
        engine.chat_name(&session)
    };

    bridge.set_host_label(host_label.into());
    bridge.set_session_label(session_label.into());
    bridge.set_managed_host(engine.is_managed_session(&session));
    bridge.set_loading(engine.loaded_skills_loading_for_session(&session));
    bridge.set_supported(engine.loaded_skills_supported_for_session(&session));
    bridge.set_error(engine.loaded_skills_error_for_session(&session).into());
    bridge.set_all_count(vm.all_count as i32);
    bridge.set_org_count(vm.org_count as i32);
    bridge.set_group_count(vm.group_count as i32);
    bridge.set_managed_count(vm.managed_count as i32);
    bridge.set_personal_count(vm.personal_count as i32);
    bridge.set_mcp_count(vm.mcp_count as i32);

    let selected_key = SELECTED_ITEM.with(|s| s.borrow().clone());
    if let Some((ref sel_kind, ref sel_id)) = selected_key {
        let all_vm = project_loaded_inspector(&skills, &mcp, FILTER_ALL, "");
        if let Some(found) = all_vm
            .rows
            .into_iter()
            .find(|r| r.kind == *sel_kind && r.id == *sel_id)
        {
            bridge.set_selected_row(to_slint_row(found));
            bridge.set_has_selection(true);
        } else {
            SELECTED_ITEM.with(|s| *s.borrow_mut() = None);
            bridge.set_has_selection(false);
            bridge.set_copied_id(false);
        }
    } else {
        bridge.set_has_selection(false);
    }

    let rows: Vec<LoadedSkillRow> = vm.rows.into_iter().map(to_slint_row).collect();
    model_sync::sync_model_rc(&bridge.get_rows(), rows, |m| bridge.set_rows(m));
}

pub fn wire(window: &AppWindow) {
    let bridge = window.global::<SkillsInspectorBridge>();
    bridge.on_open_for_session(|session| {
        if let (Some(app), Some(window)) = (crate::app(), crate::window()) {
            let s = session.to_string();
            open(&app, &window, (!s.is_empty()).then_some(s.as_str()));
        }
    });
    bridge.on_set_filter(|filter| {
        if let (Some(app), Some(window)) = (crate::app(), crate::window()) {
            window.global::<SkillsInspectorBridge>().set_filter(filter);
            sync(&app, &window);
        }
    });
    bridge.on_set_query(|query| {
        if let (Some(app), Some(window)) = (crate::app(), crate::window()) {
            window.global::<SkillsInspectorBridge>().set_query(query);
            sync(&app, &window);
        }
    });
    bridge.on_select_row(|kind, id| {
        if let (Some(app), Some(window)) = (crate::app(), crate::window()) {
            SELECTED_ITEM.with(|s| *s.borrow_mut() = Some((kind.to_string(), id.to_string())));
            window.global::<SkillsInspectorBridge>().set_copied_id(false);
            sync(&app, &window);
        }
    });
    bridge.on_clear_selection(|| {
        if let (Some(app), Some(window)) = (crate::app(), crate::window()) {
            SELECTED_ITEM.with(|s| *s.borrow_mut() = None);
            let bridge = window.global::<SkillsInspectorBridge>();
            bridge.set_has_selection(false);
            bridge.set_copied_id(false);
            sync(&app, &window);
            window.invoke_focus_skills_inspector();
        }
    });
    bridge.on_copy_selected_id(|| {
        if let Some(window) = crate::window() {
            let bridge = window.global::<SkillsInspectorBridge>();
            let id = bridge.get_selected_row().id.to_string();
            if !id.is_empty() && crate::platform::clipboard::copy(&id).is_ok() {
                bridge.set_copied_id(true);
            }
        }
    });
    bridge.on_refresh(|| {
        if let (Some(app), Some(window)) = (crate::app(), crate::window()) {
            let target = TARGET_SESSION.with(|s| s.borrow().clone());
            app.engine.borrow_mut().load_skills_and_mcp(&target);
            pump_now(&app);
            sync(&app, &window);
        }
    });
    bridge.on_close(|| {
        if let (Some(app), Some(window)) = (crate::app(), crate::window()) {
            SELECTED_ITEM.with(|s| *s.borrow_mut() = None);
            window.global::<SkillsInspectorBridge>().set_has_selection(false);
            crate::commands::close_overlay(&app, &window);
        }
    });
}
