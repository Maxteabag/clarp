//! Starting agents: the New Session hub, the named Start/Relaunch dialog,
//! and the quick switcher's contacts-only mode. Pure view-model projection,
//! filtering, and validation live in [`clarp_presenter::launch`]; this module
//! owns the Slint timers, bridge writes, and engine mutations.

mod instant;
mod start;

#[cfg(test)]
mod tests;

pub use instant::{
    close_instant, instant_llm, instant_model_pill, is_instant_open, open_advanced_from_instant,
    open_instant, pick_instant_folder, set_instant_backend, set_instant_effort,
    set_instant_model,
};
pub use start::open_start_agent;

use instant::{
    dispatch_pending_instant_prompt, instant, instant_cycle_backend, instant_submit, show_instant,
};
use start::{
    choose_workspace, load_past, set_mode, show_start, start_agent, start_state,
};

use std::cell::RefCell;
use std::rc::Rc;
use std::time::Duration;

use clarp_core::catalog::antigravity_label;
use clarp_core::tr;
use clarp_engine::{Change, Engine};
use clarp_presenter::launch::{self as presenter, HubState};
use slint::{ComponentHandle, ModelRc, SharedString, VecModel};

#[cfg(test)]
use presenter::{choices, path_label};

use crate::commands::{close_overlay, open_overlay};
use crate::{App, AppWindow, ContactCard, DirRow, LaunchHub, ProviderChip, StartAgent, pump_now};

// i18n-screen: new session

/// The overlay names this module owns.
pub const HUB: &str = "new-session";
pub const START: &str = "start-agent";

/// How long typing in the directory picker waits before asking the Host.
const DIRECTORY_QUERY_DELAY: Duration = Duration::from_millis(80);
/// How long typing a workspace waits before asking for folder suggestions.
const SUGGESTION_DELAY: Duration = Duration::from_millis(220);

thread_local! {
    static STATE: RefCell<HubState> = RefCell::new(HubState::default());
    static DIRECTORY_TIMER: slint::Timer = slint::Timer::default();
    pub(super) static SUGGESTION_TIMER: slint::Timer = slint::Timer::default();
}

fn hub<R>(act: impl FnOnce(&mut HubState) -> R) -> R {
    STATE.with(|s| act(&mut s.borrow_mut()))
}

fn overlay_is(app: &App, name: &str) -> bool {
    *app.overlay.borrow() == name
}

fn model<T: Clone + 'static>(rows: Vec<T>) -> ModelRc<T> {
    ModelRc::new(VecModel::from(rows))
}

fn strings(rows: impl IntoIterator<Item = String>) -> ModelRc<SharedString> {
    model(rows.into_iter().map(SharedString::from).collect())
}

fn select_first(engine: &Engine, state: &mut HubState) {
    state.selected_key = presenter::hub_rows(engine, &state.query, state.show_all)
        .first()
        .map(|r| r.key.clone())
        .unwrap_or_default();
}

// ---- the directory picker -------------------------------------------------------

fn directory_timer_running() -> bool {
    DIRECTORY_TIMER.with(slint::Timer::running)
}

fn reload_directories(app: &Rc<App>) {
    let query = hub(|s| s.directory_query.trim().to_owned());
    if app.engine.borrow().connected() {
        app.engine.borrow_mut().load_launch_directories(&query);
        pump_now(app);
    }
}

fn open_directory_picker(app: &Rc<App>, window: &AppWindow) {
    DIRECTORY_TIMER.with(slint::Timer::stop);
    hub(|s| {
        s.choosing_directory = true;
        s.editing_model = false;
        s.directory_query.clear();
        s.directory_index = 0;
        s.confirm_when_ready = false;
    });
    window.global::<LaunchHub>().set_directory_text("".into());
    reload_directories(app);
    focus(window, "directory");
    show(app, window);
}

fn directory_chosen(app: &Rc<App>, window: &AppWindow, path: &str) {
    hub(|s| {
        s.directory = path.to_owned();
        s.choosing_directory = false;
        s.confirm_when_ready = false;
    });
    app.engine.borrow_mut().set_launch_directory(path);
    focus(window, "search");
    show(app, window);
}

fn directory_confirm(app: &Rc<App>, window: &AppWindow) {
    let (typed, index) = hub(|s| (s.directory_query.trim().to_owned(), s.directory_index));
    if typed.is_empty() && index == 0 {
        directory_chosen(app, window, "~");
        return;
    }
    if directory_timer_running() {
        DIRECTORY_TIMER.with(slint::Timer::stop);
        hub(|s| s.confirm_when_ready = true);
        reload_directories(app);
        return;
    }
    let (loading, connected) = {
        let engine = app.engine.borrow();
        (engine.launch_directories_loading(), engine.connected())
    };
    if loading || !connected {
        hub(|s| s.confirm_when_ready = true);
        return;
    }
    hub(|s| s.confirm_when_ready = false);
    let choices = hub(|s| {
        presenter::directory_choices(&*app.engine.borrow(), &s.directory_query, directory_timer_running())
    });
    if let Some((path, _)) = choices
        .get(index.min(choices.len().saturating_sub(1)))
        .filter(|_| !choices.is_empty())
    {
        directory_chosen(app, window, &path.clone());
    } else if !typed.is_empty() {
        directory_chosen(app, window, &typed);
    }
}

fn directory_edited(app: &Rc<App>, window: &AppWindow, text: &str) {
    hub(|s| {
        s.directory_query = text.to_owned();
        s.directory_index = 0;
        s.confirm_when_ready = false;
    });
    DIRECTORY_TIMER.with(|timer| {
        timer.start(slint::TimerMode::SingleShot, DIRECTORY_QUERY_DELAY, || {
            crate::with_window(|app, window| {
                reload_directories(app);
                show(app, window);
            });
        });
    });
    show(app, window);
}

fn directory_move(app: &Rc<App>, window: &AppWindow, delta: i32) {
    let limit = {
        let engine = app.engine.borrow();
        if directory_timer_running() || engine.launch_directories_loading() {
            15
        } else {
            hub(|s| {
                presenter::directory_choices(&*engine, &s.directory_query, false)
                    .len()
                    .saturating_sub(1)
            })
        }
    };
    hub(|s| s.directory_index = (s.directory_index as i64 + i64::from(delta)).clamp(0, limit as i64) as usize);
    show(app, window);
}

fn directory_complete(app: &Rc<App>, window: &AppWindow) {
    let (loading, choices) = {
        let engine = app.engine.borrow();
        (
            engine.launch_directories_loading(),
            hub(|s| presenter::directory_choices(&*engine, &s.directory_query, directory_timer_running())),
        )
    };
    if choices.is_empty() || directory_timer_running() || loading {
        return;
    }
    let index = hub(|s| s.directory_index).min(choices.len() - 1);
    let text = format!("{}/", choices[index].0);
    hub(|s| {
        s.directory_query = text.clone();
        s.directory_index = 0;
    });
    window.global::<LaunchHub>().set_directory_text(text.into());
    reload_directories(app);
    show(app, window);
}

// ---- opening, confirming, stepping back -------------------------------------------

fn focus(window: &AppWindow, target: &str) {
    let request = hub(|s| {
        s.focus_request += 1;
        s.focus_request
    });
    let globals = window.global::<LaunchHub>();
    globals.set_focus_target(target.into());
    globals.set_focus_request(request);
}

fn sync_host_default_directory(app: &App) {
    let last = app.engine.borrow().last_working_directory();
    let replace = hub(|s| (s.directory.is_empty() || s.directory == "~") && !last.is_empty() && last != "~");
    if replace {
        hub(|s| s.directory = last.clone());
        app.engine.borrow_mut().set_launch_directory(&last);
    }
}

pub fn open_hub(app: &Rc<App>, window: &AppWindow) {
    DIRECTORY_TIMER.with(slint::Timer::stop);
    let (directory, backend) = {
        let engine = app.engine.borrow();
        (engine.last_working_directory(), presenter::default_backend_for(&*engine))
    };
    hub(|s| {
        *s = HubState {
            focus_request: s.focus_request,
            directory: if directory.is_empty() { "~".into() } else { directory },
            backend,
            ..HubState::default()
        };
    });
    sync_host_default_directory(app);
    app.engine.borrow_mut().clear_error();
    hub(|s| select_first(&app.engine.borrow(), s));
    let globals = window.global::<LaunchHub>();
    globals.set_query("".into());
    globals.set_name("".into());
    globals.set_directory_text("".into());
    globals.set_open(true);
    open_overlay(app, window, HUB);
    pump_now(app);
    focus(window, "search");
    show(app, window);
}

pub fn open_launch(
    app: &Rc<App>,
    window: &AppWindow,
    backend: &str,
    model: &str,
    effort: &str,
    anonymous: bool,
    directory: &str,
) {
    open_hub(app, window);
    if !directory.is_empty() {
        hub(|s| s.directory = directory.to_owned());
        app.engine.borrow_mut().set_launch_directory(directory);
    }
    let known = presenter::providers(&*app.engine.borrow())
        .iter()
        .any(|(id, _)| id == backend);
    hub(|s| {
        if known || antigravity_label(backend).is_some() {
            s.backend = backend.to_owned();
        }
        s.model = model.to_owned();
        s.effort = effort.to_owned();
    });
    if backend.is_empty() {
        show(app, window);
        return;
    }
    if !presenter::ready_to_launch(&*app.engine.borrow(), backend) {
        hub(|s| s.pending_launch = Some(anonymous));
        show(app, window);
        return;
    }
    start_launch(app, anonymous);
    show(app, window);
}

fn start_launch(app: &Rc<App>, anonymous: bool) {
    let (backend, model, effort) = hub(|s| (s.backend.clone(), s.model.clone(), s.effort.clone()));
    let started = if anonymous {
        app.engine.borrow_mut().start_anonymous_agent(&backend, &model, &effort)
    } else {
        app.engine.borrow_mut().start_available_contact(&backend, &model, &effort)
    };
    hub(|s| s.submitting = started);
    pump_now(app);
}

fn close_hub(app: &Rc<App>, window: &AppWindow) {
    DIRECTORY_TIMER.with(slint::Timer::stop);
    hub(|s| {
        s.submitting = false;
        s.pending_launch = None;
    });
    window.global::<LaunchHub>().set_open(false);
    if overlay_is(app, HUB) {
        window.set_surface("chats".into());
        close_overlay(app, window);
    }
}

fn step_back(app: &Rc<App>, window: &AppWindow) {
    let (submitting, choosing, editing, new_contact) =
        hub(|s| (s.submitting, s.choosing_directory, s.editing_model, s.new_contact));
    if submitting {
        return;
    }
    if choosing {
        DIRECTORY_TIMER.with(slint::Timer::stop);
        hub(|s| s.choosing_directory = false);
        focus(window, "search");
    } else if editing {
        hub(|s| s.editing_model = false);
    } else if new_contact {
        hub(|s| s.new_contact = false);
        focus(window, "search");
    } else {
        close_hub(app, window);
        return;
    }
    show(app, window);
}

fn confirm(app: &Rc<App>, window: &AppWindow) {
    if !hub(|s| presenter::can_confirm(&*app.engine.borrow(), s)) {
        return;
    }
    app.engine.borrow_mut().clear_error();
    let (new_contact, name, directory, backend, model, effort) = hub(|s| {
        (
            s.new_contact,
            s.name.trim().to_owned(),
            s.directory.clone(),
            s.backend.clone(),
            s.model.clone(),
            s.effort.clone(),
        )
    });
    if new_contact {
        hub(|s| s.submitting = true);
        app.engine
            .borrow_mut()
            .create_agent(&name, &directory, &backend, &model, &effort, "", "fresh", "", Vec::new());
        pump_now(app);
        show(app, window);
        return;
    }
    let Some(row) = hub(|s| presenter::selected_row(&*app.engine.borrow(), s)) else {
        return;
    };
    if row.in_chat {
        app.engine.borrow_mut().select(&row.session);
        pump_now(app);
        close_hub(app, window);
        return;
    }
    app.engine.borrow_mut().set_launch_directory(&directory);
    let started = app
        .engine
        .borrow_mut()
        .quick_start_contact(&row.name, &backend, &model, &effort);
    hub(|s| s.submitting = started);
    pump_now(app);
    show(app, window);
}

fn step_provider(app: &Rc<App>, window: &AppWindow, index: i64) {
    let offered = presenter::providers(&*app.engine.borrow());
    if offered.is_empty() {
        return;
    }
    let next = offered[index.rem_euclid(offered.len() as i64) as usize].0.clone();
    hub(|s| {
        s.pending_launch = None;
        if s.backend != next {
            s.backend = next;
            s.model.clear();
            s.effort.clear();
        }
    });
    show(app, window);
}

fn move_selection(app: &Rc<App>, window: &AppWindow, delta: i32) {
    hub(|s| {
        let rows = presenter::hub_rows(&*app.engine.borrow(), &s.query, s.show_all);
        if rows.is_empty() {
            s.selected_key.clear();
            return;
        }
        let next = match rows.iter().position(|r| r.key == s.selected_key) {
            None => 0,
            Some(i) => (i as i64 + i64::from(delta)).clamp(0, rows.len() as i64 - 1) as usize,
        };
        s.selected_key = rows[next].key.clone();
    });
    show(app, window);
}

fn show(app: &App, window: &AppWindow) {
    if !overlay_is(app, HUB) {
        return;
    }
    let engine = app.engine.borrow();
    let globals = window.global::<LaunchHub>();
    let timer_running = directory_timer_running();
    let vm = hub(|s| {
        let vm = presenter::project_hub(&*engine, s, timer_running);
        s.selected_key = vm.selected_key.clone();
        vm
    });
    globals.set_connected(vm.connected);
    globals.set_providers(model(
        vm.providers
            .into_iter()
            .map(|p| ProviderChip {
                id: p.id.into(),
                label: p.label.into(),
                initial: p.initial.into(),
            })
            .collect(),
    ));
    globals.set_provider_index(vm.provider_index);
    globals.set_model_summary(vm.model_summary.into());
    globals.set_editing_model(vm.editing_model);
    globals.set_model_labels(strings(vm.model_labels));
    globals.set_model_index(vm.model_index);
    globals.set_effort_labels(strings(vm.effort_labels));
    globals.set_effort_index(vm.effort_index);
    globals.set_directory(vm.directory.into());
    globals.set_choosing_directory(vm.choosing_directory);
    globals.set_directory_empty(vm.directory_empty.into());
    globals.set_directory_current(vm.directory_current);
    globals.set_directory_rows(model(
        vm.directory_rows
            .into_iter()
            .map(|d| DirRow {
                path: d.path.into(),
                label: d.label.into(),
            })
            .collect(),
    ));
    globals.set_show_all(vm.show_all);
    globals.set_new_contact(vm.new_contact);
    globals.set_current(vm.current);
    globals.set_empty_text(vm.empty_text.into());
    globals.set_confirm_label(vm.confirm_label.into());
    globals.set_can_confirm(vm.can_confirm);
    globals.set_rows(model(
        vm.rows
            .into_iter()
            .map(|r| ContactCard {
                key: r.key.into(),
                name: r.name.into(),
                subtitle: r.subtitle.into(),
                initial: r.initial.into(),
                in_chat: r.in_chat,
            })
            .collect(),
    ));
    globals.set_error(vm.error.into());
}

/// "Start an idle contact": the switcher listing only idle contacts.
pub fn open_contacts(app: &Rc<App>, window: &AppWindow, restore_composer: Option<bool>) {
    crate::commands::open_switcher(app, window);
    {
        let mut state = app.switcher.borrow_mut();
        state.contacts_only = true;
        if let Some(restore) = restore_composer {
            state.restore_composer = restore;
        }
    }
    // i18n: contact picker, search field placeholder: start a contact that has no running chat (imperative)
    window.set_switcher_placeholder(tr!("Start an idle contact").into());
    // i18n: contact picker, empty state
    window.set_switcher_empty(tr!("No idle contacts").into());
    // i18n: contact picker, hint line: arrows move, Enter opens, Esc closes (keys stay as they are)
    window.set_switcher_hint(tr!("↑↓ move · Enter open · Esc close").into());
    crate::commands::refresh_switcher(app, window);
}

// ---- wiring --------------------------------------------------------------------------

pub fn run(app: &Rc<App>, window: &AppWindow, action: &str) -> Option<bool> {
    let switcher_open = app.switcher.borrow().open;
    match action {
        "new" => {
            if !clarp_core::prefs::keyboard_focus(app.engine.borrow().settings()) {
                open_instant(app, window);
            } else {
                open_hub(app, window);
            }
        }
        "quick-new-agent" => {
            if is_instant_open() {
                open_advanced_from_instant(app, window);
            } else {
                open_hub(app, window);
            }
        }
        "new-contact" => open_contacts(app, window, None),
        "change-directory" => {
            if !overlay_is(app, HUB) {
                open_hub(app, window);
            }
            open_directory_picker(app, window);
        }
        "escape" if !switcher_open && !crate::mention_view::is_open(app) && is_instant_open() => {
            close_instant(app, window)
        }
        "escape" if !switcher_open && overlay_is(app, HUB) => step_back(app, window),
        "escape" if !switcher_open && overlay_is(app, START) => close_overlay(app, window),
        _ => return None,
    }
    Some(true)
}

pub fn refresh(app: &Rc<App>, window: &AppWindow, changes: &[Change]) {
    if changes.iter().any(|c| matches!(c, Change::Launch)) {
        crate::commands::refresh_switcher(app, window);
    }
    if is_instant_open() {
        let mut fallback_anonymous = None;
        let mut dispatch: Option<(String, String)> = None;
        let mut dirty = false;
        for change in changes {
            match change {
                Change::LaunchPoolEmpty if instant(|s| s.submitting) => {
                    fallback_anonymous =
                        Some(instant(|s| (s.backend.clone(), s.model.clone(), s.effort.clone())));
                }
                Change::AgentMutated(session) if instant(|s| s.submitting) => {
                    let target = if session.is_empty() {
                        app.engine.borrow().selected_session().to_owned()
                    } else {
                        session.clone()
                    };
                    let prompt = instant(|s| {
                        s.open = false;
                        s.submitting = false;
                        s.saved_draft = None;
                        s.error.clear();
                        s.pending_prompt.take()
                    });
                    window.global::<LaunchHub>().set_instant_open(false);
                    if let Some(prompt) = prompt
                        && !target.is_empty()
                    {
                        dispatch = Some((target, prompt));
                    }
                    break;
                }
                Change::Error if !app.engine.borrow().error().is_empty() => {
                    let err = app.engine.borrow().error().to_owned();
                    instant(|s| {
                        s.submitting = false;
                        s.pending_prompt = None;
                        s.error = err;
                    });
                    dirty = true;
                }
                Change::Launch | Change::Connection => {
                    dirty = true;
                }
                _ => {}
            }
        }
        if let Some((backend, model, effort)) = fallback_anonymous {
            app.engine
                .borrow_mut()
                .start_anonymous_agent(&backend, &model, &effort);
        }
        if let Some((session, prompt)) = dispatch {
            dispatch_pending_instant_prompt(session, prompt);
        } else if dirty && is_instant_open() {
            show_instant(app, window);
            crate::mention_view::sync_model_pill(app, window);
        }
    }
    if overlay_is(app, START) {
        if changes.iter().any(|c| matches!(c, Change::AgentMutated(_))) {
            close_overlay(app, window);
        } else {
            show_start(app, window);
        }
    }
    if !overlay_is(app, HUB) {
        return;
    }
    for change in changes {
        match change {
            Change::LaunchPoolEmpty if hub(|s| s.submitting) => {
                hub(|s| {
                    s.submitting = false;
                    s.new_contact = true;
                });
                focus(window, "name");
            }
            Change::AgentMutated(_) if hub(|s| s.submitting) => {
                close_hub(app, window);
                return;
            }
            Change::Launch => {
                sync_host_default_directory(app);
                let (starting, error) = {
                    let engine = app.engine.borrow();
                    (engine.starting_contact(), engine.error().to_owned())
                };
                let launched = hub(|s| {
                    s.submitting
                        && !s.new_contact
                        && presenter::selected_row(&*app.engine.borrow(), s).is_some()
                });
                if launched && starting.is_empty() && error.is_empty() {
                    close_hub(app, window);
                    return;
                }
                let ready =
                    hub(|s| s.choosing_directory && s.confirm_when_ready) && !directory_timer_running();
                if ready && !app.engine.borrow().launch_directories_loading() {
                    directory_confirm(app, window);
                }
            }
            Change::Error if !app.engine.borrow().error().is_empty() => hub(|s| {
                s.submitting = false;
                s.confirm_when_ready = false;
            }),
            Change::Connection
                if app.engine.borrow().connected() && hub(|s| s.choosing_directory) =>
            {
                reload_directories(app);
            }
            _ => {}
        }
    }
    let pending = hub(|s| {
        if s.pending_launch.is_some() && presenter::ready_to_launch(&*app.engine.borrow(), &s.backend) {
            s.pending_launch.take()
        } else {
            None
        }
    });
    if let Some(anonymous) = pending {
        start_launch(app, anonymous);
    }
    show(app, window);
}

pub fn wire(window: &AppWindow) {
    use crate::with_window;
    let globals = window.global::<LaunchHub>();
    globals.on_step_provider(|delta| {
        with_window(|app, window| {
            let index = hub(|s| presenter::provider_index(&*app.engine.borrow(), &s.backend))
                .map_or(if delta < 0 { 0 } else { -1 }, |index| index as i64);
            step_provider(app, window, index + i64::from(delta));
        })
    });
    globals.on_choose_provider(|index| {
        with_window(|app, window| step_provider(app, window, i64::from(index)))
    });
    globals.on_search_edited(|text| {
        with_window(|app, window| {
            hub(|s| {
                s.query = text.to_string();
                select_first(&app.engine.borrow(), s);
            });
            show(app, window);
        })
    });
    globals.on_name_edited(|text| {
        with_window(|app, window| {
            hub(|s| s.name = text.to_string());
            show(app, window);
        })
    });
    globals.on_move(|delta| with_window(|app, window| move_selection(app, window, delta)));
    globals.on_choose_row(|index| {
        with_window(|app, window| {
            hub(|s| {
                if let Some(row) =
                    presenter::hub_rows(&*app.engine.borrow(), &s.query, s.show_all).get(index as usize)
                {
                    s.selected_key = row.key.clone();
                }
            });
            show(app, window);
        })
    });
    globals.on_activate_row(|index| {
        with_window(|app, window| {
            hub(|s| {
                if let Some(row) =
                    presenter::hub_rows(&*app.engine.borrow(), &s.query, s.show_all).get(index as usize)
                {
                    s.selected_key = row.key.clone();
                }
            });
            confirm(app, window);
        })
    });
    globals.on_toggle_show_all(|| {
        with_window(|app, window| {
            hub(|s| s.show_all = !s.show_all);
            show(app, window);
        })
    });
    globals.on_toggle_new_contact(|| {
        with_window(|app, window| {
            let now = hub(|s| {
                s.new_contact = !s.new_contact;
                s.new_contact
            });
            focus(window, if now { "name" } else { "search" });
            show(app, window);
        })
    });
    globals.on_toggle_edit_model(|| {
        with_window(|app, window| {
            hub(|s| s.editing_model = !s.editing_model);
            show(app, window);
        })
    });
    globals.on_model_chosen(|index| {
        with_window(|app, window| {
            hub(|s| {
                let models = presenter::choices(&app.engine.borrow().models_for_backend(&s.backend));
                s.model = if index <= 0 {
                    String::new()
                } else {
                    models
                        .get(index as usize - 1)
                        .map(|m| m.0.clone())
                        .unwrap_or_default()
                };
                s.effort.clear();
            });
            show(app, window);
        })
    });
    globals.on_effort_chosen(|index| {
        with_window(|app, window| {
            hub(|s| {
                let efforts =
                    presenter::choices(&app.engine.borrow().efforts_for_model(&s.backend, &s.model));
                s.effort = if index <= 0 {
                    String::new()
                } else {
                    efforts
                        .get(index as usize - 1)
                        .map(|e| e.0.clone())
                        .unwrap_or_default()
                };
            });
            show(app, window);
        })
    });
    globals.on_change_directory(|| with_window(open_directory_picker));
    globals.on_directory_edited(|text| {
        with_window(|app, window| directory_edited(app, window, &text))
    });
    globals.on_directory_move(|delta| with_window(|app, window| directory_move(app, window, delta)));
    globals.on_directory_complete(|| with_window(directory_complete));
    globals.on_directory_chosen(|index| {
        with_window(|app, window| {
            if index < 0 {
                directory_confirm(app, window);
                return;
            }
            let path = hub(|s| {
                presenter::directory_choices(
                    &*app.engine.borrow(),
                    &s.directory_query,
                    directory_timer_running(),
                )
            })
            .get(index as usize)
            .map(|c| c.0.clone());
            if let Some(path) = path {
                directory_chosen(app, window, &path);
            }
        })
    });
    globals.on_cancel_directory(|| {
        with_window(|app, window| {
            DIRECTORY_TIMER.with(slint::Timer::stop);
            hub(|s| s.choosing_directory = false);
            focus(window, "search");
            show(app, window);
        })
    });
    globals.on_confirm(|| with_window(confirm));
    globals.on_cancel(|| with_window(close_hub));
    globals.on_open_connection(|| {
        with_window(|app, window| {
            close_hub(app, window);
            if !crate::commands::run(app, window, "connection") {
                eprintln!("clarp-slint: the Host connection page is not available");
            }
        })
    });
    globals.on_open_instant(|| with_window(open_instant));
    globals.on_close_instant(|| with_window(close_instant));
    globals.on_open_advanced_launch(|| {
        with_window(open_advanced_from_instant)
    });
    globals.on_instant_cycle_backend(|| {
        with_window(instant_cycle_backend)
    });
    globals.on_instant_pick_directory(pick_instant_folder);
    globals.on_instant_choose_persona(|index| {
        with_window(|app, window| {
            let personas = presenter::instant_persona_list(&*app.engine.borrow());
            instant(|s| {
                s.persona = if index <= 0 {
                    String::new()
                } else {
                    personas.get(index as usize).cloned().unwrap_or_default()
                };
            });
            show_instant(app, window);
        })
    });
    globals.on_instant_starter(|prompt| {
        with_window(|app, window| {
            let prompt = prompt.to_string();
            if app.engine.borrow().connected() {
                instant_submit(app, window, &prompt);
            } else {
                let pane = app.active_id();
                let len = prompt.len();
                app.set_draft_at(&pane, &prompt, len);
                app.focus_composer();
            }
        })
    });
    globals.on_instant_submit(|text| {
        with_window(|app, window| instant_submit(app, window, &text))
    });

    let start = window.global::<StartAgent>();
    start.on_workspace_edited(|_| {
        with_window(|_, _| {
            SUGGESTION_TIMER.with(|timer| {
                timer.start(slint::TimerMode::SingleShot, SUGGESTION_DELAY, || {
                    with_window(|app, window| {
                        let workspace = window.global::<StartAgent>().get_workspace().to_string();
                        app.engine.borrow_mut().request_directory_suggestions(&workspace);
                        pump_now(app);
                        load_past(app, window);
                        show_start(app, window);
                    });
                });
            });
        })
    });
    start.on_suggestion_chosen(|index| {
        with_window(|app, window| {
            let path = app
                .engine
                .borrow()
                .directory_suggestions()
                .get(index as usize)
                .cloned();
            if let Some(path) = path {
                choose_workspace(app, window, &path);
            }
        })
    });
    start.on_favorite_chosen(|index| {
        with_window(|app, window| {
            let path = app.engine.borrow().favorite_paths().get(index as usize).cloned();
            if let Some(path) = path {
                choose_workspace(app, window, &path);
            }
        })
    });
    start.on_backend_chosen(|index| {
        with_window(|app, window| {
            let backend = presenter::providers(&*app.engine.borrow())
                .get(index as usize)
                .map(|b| b.0.clone());
            if let Some(backend) = backend {
                start_state(|s| {
                    s.backend = backend;
                    s.model.clear();
                    s.effort.clear();
                });
            }
            set_mode(app, window, "fresh");
        })
    });
    start.on_model_chosen(|index| {
        with_window(|app, window| {
            start_state(|s| {
                s.model = presenter::raw_choices(&app.engine.borrow().models_for_backend(&s.backend))
                    .get(index as usize)
                    .map(|m| m.0.clone())
                    .unwrap_or_default();
                s.effort.clear();
            });
            show_start(app, window);
        })
    });
    start.on_effort_chosen(|index| {
        with_window(|app, window| {
            start_state(|s| {
                s.effort = presenter::raw_choices(
                    &app.engine.borrow().efforts_for_model(&s.backend, &s.model),
                )
                .get(index as usize)
                .map(|e| e.0.clone())
                .unwrap_or_default();
            });
            show_start(app, window);
        })
    });
    start.on_mcp_toggled(|index| {
        with_window(|app, window| {
            let name = app
                .engine
                .borrow()
                .available_mcp_servers()
                .get(index as usize)
                .map(presenter::server_name);
            if let Some(name) = name {
                start_state(|s| {
                    if let Some(at) = s.mcp_servers.iter().position(|n| *n == name) {
                        s.mcp_servers.remove(at);
                    } else {
                        s.mcp_servers.push(name);
                    }
                });
            }
            show_start(app, window);
        })
    });
    start.on_mode_chosen(|mode| with_window(|app, window| set_mode(app, window, &mode)));
    start.on_past_chosen(|index| {
        with_window(|app, window| {
            let id = app
                .engine
                .borrow()
                .past_sessions()
                .get(index as usize)
                .map(presenter::past_id)
                .unwrap_or_default();
            start_state(|s| s.past_session_id = id);
            show_start(app, window);
        })
    });
    start.on_start(|| with_window(start_agent));
    start.on_cancel(|| {
        with_window(|app, window| {
            if overlay_is(app, START) {
                close_overlay(app, window);
            }
        })
    });
}
