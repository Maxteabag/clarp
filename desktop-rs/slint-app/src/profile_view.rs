//! The agent profile, and the layering of this group's dialogs: the
//! profile opens the voice and orchestrator dialogs over itself, and
//! closing one returns to the dialog below it.
//!
//! Pure presentation, section navigation, notification choices, and backend
//! transit projection live in [`clarp_presenter::profile`]; this module holds
//! only the thin Slint bridge bindings and dialog layering.

use std::cell::RefCell;
use std::rc::Rc;

use clarp_engine::Change;
use clarp_presenter::profile::{
    self as presenter, ProfileHintInput, index_of, name_of, step_choice_index, text_value,
    transit_move_cursor,
};
use serde_json::Value;
use slint::{ComponentHandle, Model, ModelRc, SharedString, VecModel};

#[allow(unused_imports)]
pub use clarp_presenter::profile::{SECTIONS, Shown, Stop, file_path, moved, section, stops};

use crate::{
    App, AppWindow, NamedItem, NotifyChoice, PlanItem, ProfileArtifact, ProfileBridge, ProfileInfo,
    PromptItem, TransitChoice, commands, pump_now,
};

/// The overlays this group owns.
const OWNED: &[&str] = &["profile", "voices", "orchestrator"];

#[derive(Default)]
struct State {
    session: String,
    /// The dialogs below the one shown, to return to.
    below: Vec<String>,
    /// The region that had the keyboard when the profile opened.
    origin: &'static str,
    model_ids: Vec<String>,
    effort_ids: Vec<String>,
}

thread_local! {
    static STATE: RefCell<State> = RefCell::new(State::default());
}

// ---- dialog layers -----------------------------------------------------------

/// Shows `name`, keeping the dialog it opens over to return to.
pub fn show(app: &App, window: &AppWindow, name: &str) {
    let current = app.overlay.borrow().clone();
    STATE.with(|s| {
        let mut state = s.borrow_mut();
        if current.is_empty() || !OWNED.contains(&current.as_str()) {
            state.below.clear();
        } else if current != name {
            state.below.push(current);
        }
    });
    commands::open_overlay(app, window, name);
}

/// Closes the shown dialog, back to the one below it (if any).
pub fn close(app: &App, window: &AppWindow) {
    if app.overlay.borrow().as_str() == "profile" {
        let session = session();
        if !session.is_empty() && !window.global::<ProfileBridge>().get_transit_step().is_empty() {
            app.engine.borrow_mut().reset_transit(&session);
        }
        window.global::<ProfileBridge>().set_transit_step("".into());
    }
    let below = STATE.with(|s| s.borrow_mut().below.pop());
    match below {
        Some(name) => {
            commands::open_overlay(app, window, &name);
            if name == "profile" {
                hold_keyboard(window);
            }
        }
        None => commands::close_overlay(app, window),
    }
    window.global::<ProfileBridge>().set_confirm("".into());
}

/// Whether the Backend picker is open: the keymap's "transit" context.
pub fn transit_open(app: &App, window: &AppWindow) -> bool {
    app.overlay.borrow().as_str() == "profile"
        && !window.global::<ProfileBridge>().get_transit_step().is_empty()
}

/// Up/Down in the Backend picker: to the next choice that can be chosen,
/// skipping dimmed ones; at either end it stays.
pub fn transit_move(window: &AppWindow, step: i32) {
    let bridge = window.global::<ProfileBridge>();
    let enabled: Vec<bool> = bridge.get_transit_choices().iter().map(|c| c.enabled).collect();
    let next = transit_move_cursor(&enabled, bridge.get_transit_cursor(), step);
    bridge.set_transit_cursor(next);
}

/// Enter in the Backend picker: picks the highlighted choice, or moves on
/// the last step.
pub fn transit_enter(window: &AppWindow) {
    let bridge = window.global::<ProfileBridge>();
    if bridge.get_transit_step() == "confirm" {
        bridge.invoke_confirm_transit();
        return;
    }
    let cursor = bridge.get_transit_cursor();
    if let Some(choice) = (cursor >= 0)
        .then(|| bridge.get_transit_choices().row_data(cursor as usize))
        .flatten()
        .filter(|c| c.enabled)
    {
        bridge.invoke_pick_transit(choice.id);
    }
}

// ---- the keyboard in the profile ---------------------------------------------

fn shown_now(window: &AppWindow) -> Shown {
    let bridge = window.global::<ProfileBridge>();
    let info = bridge.get_info();
    Shown {
        chat_view: info.chat_view_shown,
        agent_messages: info.agent_messages_shown,
        tool_activity: info.tool_activity_applies,
        backend: info.backend_shown,
        plan: info.plan_shown,
        prompts_shown: info.prompts_shown,
        prompts: bridge.get_prompts().row_count(),
        prompts_more: info.prompts_more,
        mcp: if info.mcp_shown {
            bridge.get_mcp().row_count()
        } else {
            0
        },
        schedules: bridge.get_schedules().row_count(),
        notify_shown: info.notify_shown,
        notify_customize: info.notify_shown
            && info.notify_preset < 2
            && !bridge.get_notify_customize(),
        notify: if info.notify_shown
            && info.notify_preset != 2
            && (bridge.get_notify_customize() || info.notify_preset == 3)
        {
            bridge.get_notify_events().row_count()
        } else {
            0
        },
    }
}

fn hold_keyboard(window: &AppWindow) {
    let bridge = window.global::<ProfileBridge>();
    bridge.set_focus_request(bridge.get_focus_request().wrapping_add(1));
}

pub fn keyboard(app: &App, window: &AppWindow) -> bool {
    let bridge = window.global::<ProfileBridge>();
    app.overlay.borrow().as_str() == "profile"
        && bridge.get_transit_step().is_empty()
        && !bridge.get_choice_focused()
}

pub fn set_origin(region: &'static str) {
    STATE.with(|s| s.borrow_mut().origin = region);
}

pub fn give_back(app: &App, window: &AppWindow) -> bool {
    if window.get_surface() != "chats" {
        return false;
    }
    match STATE.with(|s| std::mem::take(&mut s.borrow_mut().origin)) {
        "sidebar" => window.invoke_focus_sidebar(),
        "search" => window.invoke_focus_search(),
        "pane" => app.focus_transcript(),
        _ => app.focus_composer(),
    }
    true
}

pub fn open_publications(window: &AppWindow, filter: i32) {
    let publications = window.global::<crate::PublicationsBridge>();
    publications.invoke_open(session().into());
    publications.invoke_choose_filter(filter);
}

pub fn resume(app: &App, window: &AppWindow) {
    commands::open_overlay(app, window, "profile");
    hold_keyboard(window);
    app.refresh(&[Change::Profile]);
}

fn step_choice(window: &AppWindow, id: &str, step: i32, round: bool) {
    let bridge = window.global::<ProfileBridge>();
    let mut info = bridge.get_info();
    if let Some(row) = index_of(id, "notify:") {
        let Some(mut event) = bridge.get_notify_events().row_data(row) else {
            return;
        };
        if let Some(next) = step_choice_index(event.index, event.choices.row_count(), step, round) {
            event.index = next;
            bridge.get_notify_events().set_row_data(row, event.clone());
            bridge.invoke_set_notify_event(event.id, next);
        }
        return;
    }
    let (current, count) = match id {
        "notify-preset" => (info.notify_preset, bridge.get_notify_presets().row_count()),
        "chat-view" => (info.chat_view_index, bridge.get_chat_view_choices().row_count()),
        "agent-messages" => (
            info.agent_messages_index,
            bridge.get_agent_message_choices().row_count(),
        ),
        "tool-activity" => (
            info.tool_activity_index,
            bridge.get_tool_activity_choices().row_count(),
        ),
        "model" => (info.model_index, bridge.get_models().row_count()),
        "effort" => (info.effort_index, bridge.get_efforts().row_count()),
        _ => return,
    };
    let Some(next) = step_choice_index(current, count, step, round) else {
        return;
    };
    match id {
        "notify-preset" => info.notify_preset = next,
        "chat-view" => info.chat_view_index = next,
        "agent-messages" => info.agent_messages_index = next,
        "tool-activity" => info.tool_activity_index = next,
        "model" => info.model_index = next,
        _ => info.effort_index = next,
    }
    bridge.set_info(info);
    match id {
        "notify-preset" => bridge.invoke_set_notify_preset(next),
        "chat-view" => bridge.invoke_set_chat_view(next),
        "agent-messages" => bridge.invoke_set_agent_messages(next),
        "tool-activity" => bridge.invoke_set_tool_activity(next),
        "model" => bridge.invoke_set_model(next),
        _ => bridge.invoke_set_effort(next),
    }
}

fn enter(window: &AppWindow, id: &str) {
    let bridge = window.global::<ProfileBridge>();
    let info = bridge.get_info();
    match id {
        "files" => bridge.invoke_open_files(),
        "terminal" => bridge.invoke_open_terminal(),
        "voice" => bridge.invoke_voice(),
        "chat-view" | "agent-messages" | "tool-activity" | "model" | "effort" => {
            step_choice(window, id, 1, true)
        }
        id if id.starts_with("notify:") || id == "notify-preset" => {
            step_choice(window, id, 1, true)
        }
        "notify-customize" => bridge.set_notify_customize(true),
        "backend" if info.backend_enabled => bridge.invoke_open_transit(),
        "history-more" if !info.prompts_loading => bridge.invoke_load_older(),
        "heartbeat" => bridge.invoke_set_heartbeat(!info.heartbeat),
        "push-alerts" => bridge.invoke_set_push_alerts(!info.push_alerts),
        "compact" if !info.compacting => bridge.set_confirm("compact".into()),
        "queue" => bridge.invoke_queue(),
        "relaunch" => bridge.invoke_relaunch(),
        "release" => bridge.set_confirm("release".into()),
        "publications" => open_publications(window, 0),
        "images" => open_publications(window, 1),
        _ => {
            if let Some(server) = index_of(id, "mcp:").and_then(|i| bridge.get_mcp().row_data(i)) {
                bridge.invoke_set_mcp(server.name, !server.on);
            } else if let Some(schedule) =
                index_of(id, "schedule:").and_then(|i| bridge.get_schedules().row_data(i))
            {
                bridge.invoke_set_schedule(schedule.id, !schedule.on);
            }
        }
    }
}

pub fn key(window: &AppWindow, action: &str, digit: Option<usize>) {
    let bridge = window.global::<ProfileBridge>();
    if !bridge.get_confirm().is_empty() {
        if action == "profile-enter" {
            match bridge.get_confirm().as_str() {
                "compact" => bridge.invoke_compact(),
                "release" => bridge.invoke_release(),
                _ => {}
            }
        }
        return;
    }
    let stops = stops(&shown_now(window));
    let cursor = bridge.get_cursor().to_string();
    let next = match action {
        "profile-section" => digit.and_then(|d| section(&stops, d)),
        "profile-down" => moved(&stops, &cursor, 1, false),
        "profile-up" => moved(&stops, &cursor, -1, false),
        "profile-next-card" => moved(&stops, &cursor, 1, true),
        "profile-previous-card" => moved(&stops, &cursor, -1, true),
        "profile-left" | "profile-right" => {
            step_choice(window, &cursor, if action == "profile-left" { -1 } else { 1 }, false);
            None
        }
        "profile-enter" if stops.iter().any(|s| s.id == cursor) => {
            enter(window, &cursor);
            None
        }
        "profile-enter" => moved(&stops, "", 1, false),
        _ => None,
    };
    if let Some(next) = next {
        set_cursor(window, &next);
    }
}

fn set_cursor(window: &AppWindow, id: &str) {
    window.global::<ProfileBridge>().set_cursor(id.into());
}

pub fn hints(app: &App, window: &AppWindow) -> Vec<crate::Hint> {
    let overrides = commands::overrides(app);
    let bridge = window.global::<ProfileBridge>();
    let info = bridge.get_info();
    let cursor = bridge.get_cursor().to_string();
    let mcp_row_on = index_of(&cursor, "mcp:")
        .and_then(|i| bridge.get_mcp().row_data(i))
        .map(|s| s.on);
    let schedule_row_on = index_of(&cursor, "schedule:")
        .and_then(|i| bridge.get_schedules().row_data(i))
        .map(|s| s.on);
    let input = ProfileHintInput {
        confirm: bridge.get_confirm().to_string(),
        cursor,
        backend_enabled: info.backend_enabled,
        prompts_loading: info.prompts_loading,
        heartbeat: info.heartbeat,
        push_alerts: info.push_alerts,
        compacting: info.compacting,
        mcp_row_on,
        schedule_row_on,
    };
    presenter::profile_hints(&input, |action| {
        crate::keymap::shown("profile", action, &overrides).unwrap_or_default()
    })
    .into_iter()
    .map(|(keys, label)| crate::Hint {
        keys: keys.into(),
        label: label.into(),
    })
    .collect()
}

pub fn owns(app: &App) -> bool {
    OWNED.contains(&app.overlay.borrow().as_str())
}

pub fn escape(app: &App, window: &AppWindow) {
    let bridge = window.global::<ProfileBridge>();
    let overlay = app.overlay.borrow().clone();
    if overlay == "profile" && !bridge.get_transit_step().is_empty() {
        let session = session();
        app.engine.borrow_mut().transit_back(&session);
        fill(app, window, &session);
    } else if overlay == "profile" && !bridge.get_confirm().is_empty() {
        bridge.set_confirm("".into());
    } else {
        close(app, window);
    }
}

pub fn reduced_motion(app: &App) -> bool {
    app.engine
        .borrow()
        .settings()
        .boolean("appearance/reducedMotion", false)
}

pub fn live_status_line(app: &App) -> bool {
    app.engine.borrow().settings().boolean(LIVE_STATUS_LINE, false)
}

pub const LIVE_STATUS_LINE: &str = "appearance/liveStatusLine";

pub fn send_animation(app: &App) -> bool {
    app.engine.borrow().settings().boolean(SEND_ANIMATION, true)
}

pub const SEND_ANIMATION: &str = "appearance/sendAnimation";

pub fn plan_preflight_controls(app: &App) -> bool {
    app.engine
        .borrow()
        .settings()
        .boolean(PLAN_PREFLIGHT_CONTROLS, false)
}

pub const PLAN_PREFLIGHT_CONTROLS: &str = "appearance/planPreflightControls";

pub(crate) fn open_file_url(url: &str) {
    if !url.starts_with("file://") {
        eprintln!("clarp-slint: not opening {url}: only local folders open here");
        return;
    }
    #[cfg(any(debug_assertions, feature = "e2e"))]
    if let Some(path) = std::env::var_os("CLARP_TEST_OPEN_URL").filter(|p| !p.is_empty()) {
        use std::io::Write;
        let written = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&path)
            .and_then(|mut f| writeln!(f, "{url}"));
        if let Err(error) = written {
            eprintln!("clarp-slint: could not record {url}: {error}");
        }
        return;
    }
    crate::platform::opener::open(url, false);
}

// ---- the profile -------------------------------------------------------------

pub fn session() -> String {
    STATE.with(|s| s.borrow().session.clone())
}

pub fn open(app: &Rc<App>, window: &AppWindow, session: &str) {
    if session.is_empty() || session.starts_with("pair:") {
        return;
    }
    if app.overlay.borrow().is_empty() {
        let origin = commands::keyboard_region(app, window);
        STATE.with(|s| s.borrow_mut().origin = origin);
    }
    STATE.with(|s| s.borrow_mut().session = session.to_owned());
    {
        let mut engine = app.engine.borrow_mut();
        if engine.selected_session() != session {
            engine.select(session);
        }
        engine.load_agent_profile(session);
        engine.load_media(session);
    }
    let bridge = window.global::<ProfileBridge>();
    bridge.set_confirm("".into());
    bridge.set_notify_customize(false);
    set_cursor(window, "");
    show(app, window, "profile");
    hold_keyboard(window);
    pump_now(app);
    refresh(app, window, &[Change::Profile]);
}

/// Brings the open profile up to date. Guards Slint global look-setting writes
/// with equality checks so high-frequency streaming ticks incur zero reactive
/// invalidations when settings have not changed.
pub fn refresh(app: &App, window: &AppWindow, changes: &[Change]) {
    let reduced = reduced_motion(app);
    let bridge = window.global::<ProfileBridge>();
    if bridge.get_reduced_motion() != reduced {
        bridge.set_reduced_motion(reduced);
    }
    let look = window.global::<crate::ChatLook>();
    if look.get_reduced_motion() != reduced {
        look.set_reduced_motion(reduced);
    }
    let live_status = live_status_line(app);
    if look.get_live_status_line() != live_status {
        look.set_live_status_line(live_status);
    }
    let send_anim = send_animation(app);
    if look.get_send_animation() != send_anim {
        look.set_send_animation(send_anim);
    }
    let preflight = plan_preflight_controls(app);
    if look.get_plan_preflight_controls() != preflight {
        look.set_plan_preflight_controls(preflight);
    }
    let grace = crate::view::SEND_STATUS_GRACE.as_millis() as i64;
    let flight = window.global::<crate::SendFlight>();
    if flight.get_status_grace() != grace {
        flight.set_status_grace(grace);
    }
    crate::voice_view::refresh(app, window, changes, reduced);
    crate::orchestrator_view::refresh(app, window, changes, reduced);
    let session = session();
    if session.is_empty() || *app.overlay.borrow() != "profile" {
        return;
    }
    let relevant = changes.iter().any(|c| {
        matches!(
            c,
            Change::Profile
                | Change::Roster
                | Change::AgentMutated(_)
                | Change::Launch
                | Change::Updates
                | Change::Teams
                | Change::Avatars
                | Change::Connection
                | Change::NotificationSettings
        )
    });
    if relevant {
        fill(app, window, &session);
        if keyboard(app, window) {
            commands::show_hints(app, window);
        }
    }
}

fn fill(app: &App, window: &AppWindow, session: &str) {
    let bridge = window.global::<ProfileBridge>();
    let Some(details_val) = app.engine.borrow_mut().agent_details(session) else {
        close(app, window);
        return;
    };
    let Some(details) = details_val.as_object() else {
        close(app, window);
        return;
    };
    let portrait = crate::avatar_view::portrait(app, session, crate::avatar_view::sizes(app).card);
    let projected = {
        let engine = app.engine.borrow();
        presenter::project_profile(&*engine, session, details)
    };

    let model_labels: Vec<SharedString> = projected
        .model_labels
        .into_iter()
        .map(SharedString::from)
        .collect();
    let effort_labels: Vec<SharedString> = projected
        .effort_labels
        .into_iter()
        .map(SharedString::from)
        .collect();
    crate::model_sync::sync_model_rc(&bridge.get_models(), model_labels, |m| bridge.set_models(m));
    crate::model_sync::sync_model_rc(&bridge.get_efforts(), effort_labels, |m| {
        bridge.set_efforts(m)
    });
    STATE.with(|s| {
        let mut state = s.borrow_mut();
        state.model_ids = projected.model_ids;
        state.effort_ids = projected.effort_ids;
    });

    let items: Vec<PlanItem> = projected
        .plan_items
        .into_iter()
        .map(|p| PlanItem {
            title: p.title.into(),
            status: p.status.into(),
            steps: p.steps.into(),
        })
        .collect();
    crate::model_sync::sync_model_rc(&bridge.get_plan(), items, |m| bridge.set_plan(m));

    let prompts: Vec<PromptItem> = projected
        .prompts
        .into_iter()
        .map(|p| PromptItem {
            text: p.text.into(),
            meta: p.meta.into(),
        })
        .collect();
    crate::model_sync::sync_model_rc(&bridge.get_prompts(), prompts, |m| bridge.set_prompts(m));

    let history: Vec<SharedString> = projected
        .heartbeat_history
        .into_iter()
        .map(SharedString::from)
        .collect();
    crate::model_sync::sync_model_rc(&bridge.get_heartbeat_history(), history, |m| {
        bridge.set_heartbeat_history(m)
    });

    let to_named = |n: presenter::NamedItemVm| NamedItem {
        id: n.id.into(),
        name: n.name.into(),
        detail: n.detail.into(),
        on: n.on,
    };
    crate::model_sync::sync_model_rc(
        &bridge.get_teams(),
        projected.teams.into_iter().map(to_named).collect(),
        |m| bridge.set_teams(m),
    );
    crate::model_sync::sync_model_rc(
        &bridge.get_mcp(),
        projected.mcp.into_iter().map(to_named).collect(),
        |m| bridge.set_mcp(m),
    );
    let notify_events: Vec<NotifyChoice> = projected
        .notify_events
        .into_iter()
        .map(|e| NotifyChoice {
            id: e.id.into(),
            label: e.label.into(),
            choices: ModelRc::new(VecModel::from(
                e.choices
                    .into_iter()
                    .map(SharedString::from)
                    .collect::<Vec<_>>(),
            )),
            index: e.index,
        })
        .collect();
    crate::model_sync::sync_model_rc(&bridge.get_notify_events(), notify_events, |m| {
        bridge.set_notify_events(m)
    });
    if bridge.get_notify_presets().row_count() == 0 {
        let presets: Vec<SharedString> = clarp_core::notify_events::Preset::ALL
            .iter()
            .map(|p| SharedString::from(p.label()))
            .collect();
        bridge.set_notify_presets(ModelRc::new(VecModel::from(presets)));
    }
    crate::model_sync::sync_model_rc(
        &bridge.get_schedules(),
        projected.schedules.into_iter().map(to_named).collect(),
        |m| bridge.set_schedules(m),
    );
    let artifacts: Vec<ProfileArtifact> = projected
        .artifacts
        .into_iter()
        .map(|a| ProfileArtifact {
            title: a.title.into(),
            kind: a.kind.into(),
            summary: a.summary.into(),
        })
        .collect();
    crate::model_sync::sync_model_rc(&bridge.get_artifacts(), artifacts, |m| {
        bridge.set_artifacts(m)
    });

    let i = projected.info;
    bridge.set_info(ProfileInfo {
        session: i.session.into(),
        name: i.name.into(),
        initial: i.initial.into(),
        symbol: SharedString::new(),
        portrait,
        backend: i.backend.into(),
        folder: i.folder.into(),
        state: i.state.into(),
        model_index: i.model_index,
        effort_index: i.effort_index,
        heartbeat: i.heartbeat,
        push_alerts: i.push_alerts,
        notify_shown: i.notify_shown,
        notify_preset: i.notify_preset,
        context_fraction: i.context_fraction,
        context_used: i.context_used.into(),
        compacting: i.compacting,
        queue_text: i.queue_text.into(),
        plan_shown: i.plan_shown,
        plan_loading: i.plan_loading,
        plan_title: i.plan_title.into(),
        plan_progress: i.plan_progress.into(),
        heartbeat_note: i.heartbeat_note.into(),
        prompts_loading: i.prompts_loading,
        prompts_more: i.prompts_more,
        prompts_shown: i.prompts_shown,
        mcp_shown: i.mcp_shown,
        agent_messages_shown: i.agent_messages_shown,
        agent_messages_index: i.agent_messages_index,
        tool_activity_index: i.tool_activity_index,
        backend_shown: i.backend_shown,
        backend_value: i.backend_value.into(),
        backend_detail: i.backend_detail.into(),
        backend_enabled: i.backend_enabled,
        backend_moving: i.backend_moving,
        backend_failed: i.backend_failed,
        chat_view_shown: i.chat_view_shown,
        chat_view_index: i.chat_view_index,
        tool_activity_applies: i.tool_activity_applies,
        error: i.error.into(),
    });
    let picker = projected.transit.picker;
    bridge.set_transit_step(picker.step.into());
    bridge.set_transit_title(picker.title.into());
    bridge.set_transit_body(picker.body.into());
    bridge.set_transit_loading(picker.loading);
    bridge.set_transit_error(picker.error.into());

    let start = presenter::initial_transit_cursor(&picker.choices);
    let choices: Vec<TransitChoice> = picker
        .choices
        .into_iter()
        .map(|c| TransitChoice {
            id: c.id.into(),
            label: c.label.into(),
            detail: c.detail.into(),
            enabled: c.enabled,
            current: c.current,
        })
        .collect();
    let same = bridge
        .get_transit_choices()
        .iter()
        .map(|c| c.id)
        .eq(choices.iter().map(|c| c.id.clone()));
    if !same {
        bridge.set_transit_cursor(start);
    }
    crate::model_sync::sync_model_rc(&bridge.get_transit_choices(), choices, |m| {
        bridge.set_transit_choices(m)
    });
}

/// The chat header's "Moving to …" while the agent changes backend.
pub(crate) fn moving_line(engine: &clarp_engine::Engine, session: &str) -> String {
    let Some(agent) = engine.roster().find(session) else {
        return String::new();
    };
    presenter::moving_line(engine, session, &agent.backend, &agent.model)
}

fn with_session(act: impl FnOnce(&Rc<App>, &AppWindow, &str)) {
    let session = session();
    if session.is_empty() {
        return;
    }
    if let (Some(app), Some(window)) = (crate::app(), crate::window()) {
        act(&app, &window, &session);
        pump_now(&app);
    }
}

fn detail(app: &App, session: &str, key: &str) -> Value {
    app.engine
        .borrow_mut()
        .agent_details(session)
        .and_then(|d| d.get(key).cloned())
        .unwrap_or(Value::Null)
}

/// Connects the profile's commands.
pub fn wire(window: &AppWindow) {
    let bridge = window.global::<ProfileBridge>();
    bridge.on_close(|| {
        if let (Some(app), Some(window)) = (crate::app(), crate::window()) {
            close(&app, &window);
        }
    });
    bridge.on_open_for_pane(|pane| {
        if let (Some(app), Some(window)) = (crate::app(), crate::window()) {
            let session = app.session_of(&pane);
            open(&app, &window, &session);
        }
    });
    bridge.on_open_files(|| {
        with_session(|app, _, session| {
            let url = app.engine.borrow_mut().agent_files_url(session);
            if let Some(url) = url {
                open_file_url(&url);
            }
        });
    });
    bridge.on_open_terminal(|| {
        with_session(|app, _, session| app.engine.borrow_mut().open_agent_terminal(session))
    });
    bridge.on_voice(|| {
        with_session(|app, window, session| {
            let name = app.engine.borrow().chat_name(session);
            crate::voice_view::open(app, window, session, &name);
        });
    });
    bridge.on_queue(|| {
        with_session(|app, window, _| {
            if !commands::run(app, window, "manage-queue") {
                eprintln!("clarp-slint: the queue dialog is not available yet");
            }
        });
    });
    bridge.on_relaunch(|| {
        with_session(|app, window, _| {
            if !commands::run(app, window, "relaunch-agent") {
                eprintln!("clarp-slint: relaunching is not available yet");
            }
        });
    });
    bridge.on_load_older(|| {
        with_session(|app, _, session| app.engine.borrow_mut().load_prompt_history(session, true))
    });
    bridge.on_set_model(|index| {
        with_session(|app, _, session| {
            let backend = detail(app, session, "backend")
                .as_str()
                .unwrap_or_default()
                .to_owned();
            let chosen = STATE
                .with(|s| s.borrow().model_ids.get(index as usize).cloned())
                .unwrap_or_default();
            let options: Vec<String> = app
                .engine
                .borrow()
                .efforts_for_model(&backend, &chosen)
                .iter()
                .map(|e| text_value(e, "id"))
                .collect();
            let mut effort = detail(app, session, "effort")
                .as_str()
                .unwrap_or_default()
                .to_owned();
            if !effort.is_empty() && options.iter().position(|id| *id == effort).unwrap_or(0) == 0 {
                effort.clear();
            }
            app.engine.borrow_mut().set_agent_llm(session, &chosen, &effort);
        });
    });
    bridge.on_set_effort(|index| {
        with_session(|app, _, session| {
            let model = detail(app, session, "model")
                .as_str()
                .unwrap_or_default()
                .to_owned();
            let effort = STATE
                .with(|s| s.borrow().effort_ids.get(index as usize).cloned())
                .unwrap_or_default();
            app.engine.borrow_mut().set_agent_llm(session, &model, &effort);
        });
    });
    bridge.on_open_transit(|| {
        with_session(|app, window, session| {
            app.engine.borrow_mut().open_transit(session);
            fill(app, window, session);
        });
    });
    bridge.on_pick_transit(|id| {
        with_session(|app, window, session| {
            let step = window.global::<ProfileBridge>().get_transit_step();
            if step == "backends" {
                app.engine.borrow_mut().pick_transit_backend(session, &id);
            } else if step == "models" {
                app.engine.borrow_mut().pick_transit_model(session, &id);
            }
            fill(app, window, session);
        });
    });
    bridge.on_transit_back(|| {
        with_session(|app, window, session| {
            app.engine.borrow_mut().transit_back(session);
            fill(app, window, session);
        });
    });
    bridge.on_confirm_transit(|| {
        with_session(|app, window, session| {
            app.engine.borrow_mut().confirm_transit(session);
            fill(app, window, session);
        });
    });
    bridge.on_set_heartbeat(|on| {
        with_session(|app, _, session| app.engine.borrow_mut().set_agent_heartbeat(session, on))
    });
    bridge.on_set_push_alerts(|on| {
        with_session(|app, _, session| app.engine.borrow_mut().set_agent_push_muted(session, !on))
    });
    bridge.on_set_notify_preset(|index| {
        with_session(|app, window, session| {
            let preset = clarp_core::notify_events::Preset::from_index(index.max(0) as usize);
            if preset == clarp_core::notify_events::Preset::Custom {
                window.global::<ProfileBridge>().set_notify_customize(true);
            }
            app.engine
                .borrow_mut()
                .set_agent_notification_preset(session, preset);
        })
    });
    bridge.on_set_notify_event(|id, index| {
        with_session(|app, _, session| {
            let choice = match index {
                1 => Some(true),
                2 => Some(false),
                _ => None,
            };
            app.engine
                .borrow_mut()
                .set_agent_notification_event(session, &id, choice);
        })
    });
    bridge.on_set_agent_messages(|index| {
        with_session(|app, _, session| {
            let choice = crate::chat_menu::COORDINATION
                .get(index.max(0) as usize)
                .map_or("default", |(v, _)| v);
            if app.engine.borrow().chat_coordination_choice(session) != choice {
                app.engine
                    .borrow_mut()
                    .set_chat_coordination(session, choice);
            }
        });
    });
    bridge.on_set_chat_view(|index| {
        with_session(|app, _, session| {
            let value = clarp_core::chat_view::MENU
                .get(index.max(0) as usize)
                .map_or("default", |(v, _)| v);
            if app.engine.borrow().chat_view_menu_value(session) != value {
                app.engine.borrow_mut().set_chat_view(session, value);
            }
        });
    });
    bridge.on_set_tool_activity(|index| {
        with_session(|app, _, session| {
            let value = clarp_core::presentation::CHAT_ACTIVITY_CHOICES
                .get(index.max(0) as usize)
                .map_or("follow", |(v, _)| v);
            crate::chat_menu::set_activity(&mut app.engine.borrow_mut(), session, value);
        });
    });
    bridge.on_set_mcp(|name, on| {
        with_session(|app, _, session| {
            let mut chosen: Vec<String> = detail(app, session, "mcp_servers")
                .as_array()
                .into_iter()
                .flatten()
                .map(name_of)
                .collect();
            let name = name.to_string();
            match chosen.iter().position(|n| *n == name) {
                Some(index) if !on => {
                    chosen.remove(index);
                }
                None if on => chosen.push(name),
                _ => {}
            }
            app.engine.borrow_mut().set_agent_mcp(session, &chosen);
        });
    });
    bridge.on_set_schedule(|id, on| {
        with_session(|app, _, _| app.engine.borrow_mut().set_schedule_enabled(&id, on))
    });
    bridge.on_compact(|| {
        with_session(|app, window, session| {
            window.global::<ProfileBridge>().set_confirm("".into());
            app.engine.borrow_mut().compact_session(session);
        });
    });
    bridge.on_release(|| {
        with_session(|app, window, session| {
            window.global::<ProfileBridge>().set_confirm("".into());
            app.engine.borrow_mut().release_agent(session);
            close(app, window);
        });
    });
}
