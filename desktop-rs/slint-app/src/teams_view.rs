//! The Teams surface: thin Slint bridge bindings over [`clarp_presenter::teams`].

use std::cell::{Cell, RefCell};
use std::rc::Rc;
use std::time::Duration;

use clarp_core::json;
use clarp_engine::Change;
use clarp_presenter::teams::{self as presenter, RgbaColor};
use serde_json::Value;
use slint::{ComponentHandle, SharedString};

#[allow(unused_imports)]
pub use clarp_presenter::teams::ordered_teams as ordered;

use crate::{
    App, AppWindow, Palette, TeamMemberView, TeamMessageView, TeamView, TeamsBridge, commands,
    pump_now,
};

thread_local! {
    static GROUPED: Cell<bool> = const { Cell::new(true) };
    static LEADERS: RefCell<Vec<String>> = const { RefCell::new(Vec::new()) };
    static AGENTS: RefCell<Vec<String>> = const { RefCell::new(Vec::new()) };
    static POLL: RefCell<Option<slint::Timer>> = const { RefCell::new(None) };
}

fn to_slint_color(color: RgbaColor) -> slint::Color {
    slint::Color::from_argb_u8(color.a, color.r, color.g, color.b)
}

/// Wires `TeamsBridge` callbacks to the engine and surface actions.
pub fn wire(window: &AppWindow) {
    let bridge = window.global::<TeamsBridge>();
    bridge.on_action(|act, arg| {
        if let (Some(app), Some(window)) = (crate::app(), crate::window()) {
            action(&app, &window, &act, &arg);
        }
    });
    bridge.on_created(|name| {
        if let (Some(app), Some(window)) = (crate::app(), crate::window()) {
            created(&app, &window, &name);
        }
    });
    bridge.on_saved(|name, colour, leader| {
        if let (Some(app), Some(window)) = (crate::app(), crate::window()) {
            saved(&app, &window, &name, &colour, leader);
        }
    });
    bridge.on_member_added(|index| {
        if let (Some(app), Some(window)) = (crate::app(), crate::window()) {
            member_added(&app, &window, index);
        }
    });
    bridge.on_deleted(|| {
        if let (Some(app), Some(window)) = (crate::app(), crate::window()) {
            deleted(&app, &window);
        }
    });
    bridge.on_open_chat(|session| {
        if let (Some(app), Some(window)) = (crate::app(), crate::window()) {
            crate::updates_view::open_chat(&app, &window, &session);
        }
    });
}

pub fn clear_if_hidden(window: &AppWindow) {
    if window.get_surface() == "teams" {
        return;
    }
    POLL.with(|p| p.borrow_mut().take());
    let bridge = window.global::<TeamsBridge>();
    crate::model_sync::clear_model_rc(&bridge.get_list(), |m| bridge.set_list(m));
    crate::model_sync::clear_model_rc(&bridge.get_members(), |m| bridge.set_members(m));
    crate::model_sync::clear_model_rc(&bridge.get_messages(), |m| bridge.set_messages(m));
}

pub fn show(app: &App, window: &AppWindow) {
    if window.get_surface() != "teams" {
        clear_if_hidden(window);
        return;
    }
    let faint = window.global::<Palette>().get_faint();
    let grouped = GROUPED.with(Cell::get);
    let vm = {
        let engine = app.engine.borrow();
        presenter::project_teams_surface(&*engine, grouped)
    };
    let rows: Vec<TeamView> = vm
        .rows
        .into_iter()
        .map(|r| TeamView {
            selected: r.selected,
            initial: r.initial.into(),
            name: r.name.into(),
            colour: r.colour.map_or(faint, to_slint_color),
            depth: r.depth,
            unread: r.unread,
            subtitle: r.subtitle.into(),
            id: r.id.into(),
        })
        .collect();
    let members: Vec<TeamMemberView> = vm
        .members
        .into_iter()
        .map(|m| TeamMemberView {
            id: m.id.into(),
            name: m.name.into(),
        })
        .collect();
    let messages: Vec<TeamMessageView> = vm
        .messages
        .into_iter()
        .map(|m| TeamMessageView {
            source: m.source.into(),
            text: m.text.into(),
            session: m.session.into(),
        })
        .collect();
    let bridge = window.global::<TeamsBridge>();
    crate::model_sync::sync_model_rc(&bridge.get_list(), rows, |m| bridge.set_list(m));
    bridge.set_selected(SharedString::from(vm.selected_id));
    bridge.set_title(vm.title.into());
    bridge.set_subtitle(vm.subtitle.into());
    crate::model_sync::sync_model_rc(&bridge.get_members(), members, |m| bridge.set_members(m));
    bridge.set_nudging(vm.nudging);
    crate::model_sync::sync_model_rc(&bridge.get_messages(), messages, |m| bridge.set_messages(m));
    bridge.set_loading(vm.loading);
    bridge.set_error(vm.error.into());
    bridge.set_grouped(vm.grouped);
}

pub fn refresh(app: &App, window: &AppWindow, changes: &[Change]) {
    if changes.iter().any(|c| matches!(c, Change::Teams | Change::Roster)) {
        show(app, window);
    }
}

pub fn open(app: &App, window: &AppWindow) {
    window.set_surface("teams".into());
    crate::artifacts_library_view::clear_if_hidden(window);
    crate::org_view::clear_if_hidden(window);
    app.engine.borrow_mut().load_teams();
    show(app, window);
    crate::motion::sync(app, window);
    window.invoke_focus_teams();
    let timer = slint::Timer::default();
    timer.start(slint::TimerMode::Repeated, Duration::from_secs(10), || {
        let (Some(app), Some(window)) = (crate::app(), crate::window()) else {
            return;
        };
        if window.get_surface() != "teams" {
            POLL.with(|p| p.borrow_mut().take());
            return;
        }
        let selected = {
            let engine = app.engine.borrow();
            if !engine.connected() || engine.outage_active() {
                return;
            }
            engine.selected_team_id().to_owned()
        };
        if !selected.is_empty() {
            app.engine.borrow_mut().select_team(&selected);
            pump_now(&app);
        }
    });
    POLL.with(|p| *p.borrow_mut() = Some(timer));
}

pub fn action(app: &Rc<App>, window: &AppWindow, action: &str, argument: &str) {
    let selected = app.engine.borrow().selected_team_id().to_owned();
    match action {
        "select" => app.engine.borrow_mut().select_team(argument),
        "refresh" if selected.is_empty() => app.engine.borrow_mut().load_teams(),
        "refresh" => app.engine.borrow_mut().select_team(&selected),
        "grouping" => {
            GROUPED.with(|g| g.set(!g.get()));
            show(app, window);
        }
        "create" => {
            commands::open_overlay(app, window, "team-create");
            window.invoke_open_team_create();
        }
        "edit" => open_edit(app, window),
        "nudging" => {
            let enabled = app
                .engine
                .borrow()
                .team(&selected)
                .is_some_and(|t| json::truthy(t.get("nudge_enabled")));
            app.engine
                .borrow_mut()
                .set_team_nudging(&selected, !enabled);
        }
        "delete" if !selected.is_empty() => commands::open_overlay(app, window, "team-delete"),
        "add-member" if !selected.is_empty() => {
            let choices = app.engine.borrow().team_agent_choices();
            let text = |c: &Value, key: &str| {
                c.get(key)
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_owned()
            };
            AGENTS.with(|a| *a.borrow_mut() = choices.iter().map(|c| text(c, "id")).collect());
            let bridge = window.global::<TeamsBridge>();
            crate::model_sync::sync_model_rc(
                &bridge.get_agents(),
                choices
                    .iter()
                    .map(|c| SharedString::from(text(c, "name")))
                    .collect(),
                |m| bridge.set_agents(m),
            );
            bridge.set_agent_index(0);
            commands::open_overlay(app, window, "team-member");
        }
        "remove-member" => app
            .engine
            .borrow_mut()
            .remove_team_member(&selected, argument),
        other => eprintln!("clarp-slint: no team action {other}"),
    }
    pump_now(app);
}

fn open_edit(app: &App, window: &AppWindow) {
    let Some(edit) = presenter::project_team_edit(&*app.engine.borrow()) else {
        return;
    };
    let bridge = window.global::<TeamsBridge>();
    crate::model_sync::sync_model_rc(
        &bridge.get_leaders(),
        edit.leader_labels
            .into_iter()
            .map(SharedString::from)
            .collect(),
        |m| bridge.set_leaders(m),
    );
    bridge.set_leader_index(edit.leader_index);
    LEADERS.with(|l| *l.borrow_mut() = edit.leader_ids);
    commands::open_overlay(app, window, "team-edit");
    window.invoke_open_team_edit(edit.name.into(), edit.color.into());
}

pub fn created(app: &Rc<App>, window: &AppWindow, name: &str) {
    app.engine.borrow_mut().create_team(name, "");
    commands::close_overlay(app, window);
    pump_now(app);
}

pub fn saved(app: &Rc<App>, window: &AppWindow, name: &str, colour: &str, leader: i32) {
    let leader = LEADERS
        .with(|l| usize::try_from(leader).ok().and_then(|i| l.borrow().get(i).cloned()))
        .unwrap_or_default();
    let selected = app.engine.borrow().selected_team_id().to_owned();
    app.engine
        .borrow_mut()
        .update_team(&selected, name, colour, &leader);
    commands::close_overlay(app, window);
    pump_now(app);
}

pub fn member_added(app: &Rc<App>, window: &AppWindow, index: i32) {
    let agent =
        AGENTS.with(|a| usize::try_from(index).ok().and_then(|i| a.borrow().get(i).cloned()));
    if let Some(agent) = agent {
        let selected = app.engine.borrow().selected_team_id().to_owned();
        app.engine.borrow_mut().add_team_member(&selected, &agent);
    }
    commands::close_overlay(app, window);
    pump_now(app);
}

pub fn deleted(app: &Rc<App>, window: &AppWindow) {
    let selected = app.engine.borrow().selected_team_id().to_owned();
    app.engine.borrow_mut().delete_team(&selected);
    commands::close_overlay(app, window);
    pump_now(app);
}
