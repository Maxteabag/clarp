use std::cell::RefCell;
use std::rc::Rc;
use std::time::Duration;

use clarp_core::catalog::antigravity_label;
use clarp_core::json;
use clarp_core::tr;
use clarp_engine::Engine;
use serde_json::Value;
use slint::ComponentHandle;

use crate::{App, AppWindow, LaunchHub, pump_now};
use super::{
    HUB, choices, close_hub, hub, open_hub, overlay_is, path_label, providers, show, strings,
};

#[derive(Default)]
pub(super) struct InstantState {
    pub(super) open: bool,
    pub(super) submitting: bool,
    pub(super) backend: String,
    pub(super) model: String,
    pub(super) effort: String,
    pub(super) directory: String,
    pub(super) persona: String,
    pub(super) saved_draft: Option<(String, String)>,
    pub(super) pending_prompt: Option<String>,
    pub(super) error: String,
}


thread_local! {
    static INSTANT_STATE: RefCell<InstantState> = RefCell::new(InstantState::default());
}

pub(super) fn instant<R>(act: impl FnOnce(&mut InstantState) -> R) -> R {
    INSTANT_STATE.with(|s| act(&mut s.borrow_mut()))
}

pub fn is_instant_open() -> bool {
    instant(|s| s.open)
}

fn default_backend_for(engine: &Engine) -> String {
    let saved = engine.last_backend();
    let offered = providers(engine);
    if antigravity_label(&saved).is_some() || offered.iter().any(|(id, _)| *id == saved) {
        saved
    } else {
        offered.first().map(|p| p.0.clone()).unwrap_or_default()
    }
}

pub fn instant_llm(engine: &Engine) -> (String, String, String) {
    instant(|s| {
        let backend = if s.backend.is_empty() { default_backend_for(engine) } else { s.backend.clone() };
        (backend, s.model.clone(), s.effort.clone())
    })
}

pub fn instant_model_pill(engine: &Engine) -> String {
    let (backend, model, effort) = instant_llm(engine);
    let models = choices(&engine.models_for_backend(&backend));
    let efforts = choices(&engine.efforts_for_model(&backend, &model));
    let label = |list: &[(String, String)], id: &str| list.iter().find(|(i, _)| i == id).map(|(_, l)| l.clone()).unwrap_or_else(|| id.to_owned());
    let model_label = if model.is_empty() { tr!("model" => "Default") } else { label(&models, &model) };
    if effort.is_empty() { model_label } else { format!("{model_label} · {}", label(&efforts, &effort)) }
}

pub fn set_instant_backend(app: &Rc<App>, window: &AppWindow, backend: &str) {
    instant(|s| {
        if s.backend != backend {
            s.backend = backend.to_owned();
            s.model.clear();
            s.effort.clear();
        }
    });
    show_instant(app, window);
    crate::mention_view::sync_model_pill(app, window);
}

pub fn set_instant_model(app: &Rc<App>, window: &AppWindow, model: &str) {
    instant(|s| {
        s.model = model.to_owned();
        s.effort.clear();
    });
    show_instant(app, window);
    crate::mention_view::sync_model_pill(app, window);
}

pub fn set_instant_effort(app: &Rc<App>, window: &AppWindow, effort: &str) {
    instant(|s| s.effort = effort.to_owned());
    show_instant(app, window);
    crate::mention_view::sync_model_pill(app, window);
}

pub(super) fn instant_persona_list(engine: &Engine) -> Vec<String> {
    let mut list = vec![tr!("Auto")];
    let mut idle: Vec<String> = engine
        .matching_contacts("")
        .iter()
        .filter_map(Value::as_object)
        .map(|c| json::string(c, "name"))
        .filter(|n| !n.is_empty())
        .collect();
    idle.sort_by_key(|n| n.to_lowercase());
    list.extend(idle);
    list
}

pub(super) fn show_instant(app: &App, window: &AppWindow) {
    let engine = app.engine.borrow();
    let globals = window.global::<LaunchHub>();
    globals.set_connected(engine.connected());
    instant(|s| {
        if s.backend.is_empty() {
            s.backend = default_backend_for(&engine);
        }
        if s.directory.is_empty() || s.directory == "~" {
            let last = engine.last_working_directory();
            if !last.is_empty() {
                s.directory = last;
            } else if s.directory.is_empty() {
                s.directory = "~".into();
            }
        }
        let offered = providers(&engine);
        let backend_label = offered
            .iter()
            .find(|(id, _)| *id == s.backend)
            .map(|(_, l)| l.clone())
            .or_else(|| antigravity_label(&s.backend).map(str::to_owned))
            .filter(|l| !l.is_empty())
            .unwrap_or_else(|| if s.backend.is_empty() { tr!("Default") } else { s.backend.clone() });
        let models = choices(&engine.models_for_backend(&s.backend));
        let efforts = choices(&engine.efforts_for_model(&s.backend, &s.model));
        let find_label = |list: &[(String, String)], id: &str| list.iter().find(|(i, _)| i == id).map(|(_, l)| l.clone()).unwrap_or_else(|| id.to_owned());
        let model_label = if s.model.is_empty() { tr!("model" => "Default") } else { find_label(&models, &s.model) };
        let full_model = if s.effort.is_empty() { model_label } else { format!("{model_label} · {}", find_label(&efforts, &s.effort)) };
        let personas = instant_persona_list(&engine);
        let p_index = if s.persona.is_empty() {
            0
        } else {
            personas.iter().position(|p| p == &s.persona).unwrap_or(0)
        };
        if p_index == 0 {
            s.persona.clear();
        }
        globals.set_instant_open(s.open);
        globals.set_instant_backend_label(backend_label.into());
        globals.set_instant_model_label(full_model.into());
        globals.set_instant_directory(s.directory.clone().into());
        globals.set_instant_directory_short(path_label(&s.directory).into());
        globals.set_instant_persona(s.persona.clone().into());
        globals.set_instant_personas(strings(personas));
        globals.set_instant_persona_index(p_index as i32);
        globals.set_instant_launching(s.submitting);
        globals.set_instant_error(s.error.clone().into());
    });
}

/// Opens the zero-friction Instant New Chat Canvas inside the active chat pane,
/// focusing the cursor straight into the floating pill composer.
pub fn open_instant(app: &Rc<App>, window: &AppWindow) {
    if window.get_surface() != "chats" {
        window.set_surface("chats".into());
        crate::updates_view::clear_if_hidden(window);
        crate::teams_view::clear_if_hidden(window);
        crate::intentions_view::clear_if_hidden(window);
        crate::dashboards_view::clear_if_hidden(window);
    }
    if overlay_is(app, HUB) {
        close_hub(app, window);
    }
    let already_open = instant(|s| s.open);
    let (directory, backend) = {
        let engine = app.engine.borrow();
        let dir = engine.last_working_directory();
        (if dir.is_empty() { "~".into() } else { dir }, default_backend_for(&engine))
    };
    let active_pane = app.active_id();
    let prev_draft = if !already_open && !active_pane.is_empty() {
        Some((active_pane.to_string(), app.with_pane(&active_pane, |p| p.draft.clone()).unwrap_or_default()))
    } else {
        None
    };
    instant(|s| {
        s.open = true;
        s.submitting = false;
        s.backend = backend;
        s.model.clear();
        s.effort.clear();
        s.directory = directory;
        s.persona.clear();
        s.pending_prompt = None;
        s.error.clear();
        if let Some(saved) = prev_draft {
            s.saved_draft = Some(saved);
        }
    });
    if !active_pane.is_empty() {
        app.set_draft_at(&active_pane, "", 0);
    }
    app.engine.borrow_mut().clear_error();
    show_instant(app, window);
    crate::mention_view::sync_model_pill(app, window);
    app.focus_composer();
}

/// Closes the Instant New Chat Canvas and restores any prior chat's draft.
pub fn close_instant(app: &Rc<App>, window: &AppWindow) {
    let saved = instant(|s| {
        if !s.open {
            return None;
        }
        s.open = false;
        s.submitting = false;
        s.pending_prompt = None;
        s.error.clear();
        s.saved_draft.take()
    });
    window.global::<LaunchHub>().set_instant_open(false);
    if let Some((pane_id, draft)) = saved {
        let len = draft.len();
        app.set_draft_at(&pane_id, &draft, len);
    }
    crate::mention_view::sync_model_pill(app, window);
}

/// Opens the full advanced `NewSessionHub` modal, carrying over the Instant
/// Canvas's backend, model, effort, and working directory.
pub fn open_advanced_from_instant(app: &Rc<App>, window: &AppWindow) {
    let (backend, model, effort, directory) = instant(|s| (s.backend.clone(), s.model.clone(), s.effort.clone(), s.directory.clone()));
    close_instant(app, window);
    open_hub(app, window);
    hub(|s| {
        if !backend.is_empty() {
            s.backend = backend;
        }
        s.model = model;
        s.effort = effort;
        if !directory.is_empty() {
            s.directory = directory;
        }
    });
    show(app, window);
}

pub fn pick_instant_folder() {
    let spawned = std::thread::Builder::new().name("instant-folder-dialog".into()).spawn(move || {
        // i18n: Instant New Chat Canvas, title of the native folder picker
        let title = tr!("Choose working directory");
        let Some(folder) = rfd::FileDialog::new().set_title(title).pick_folder() else { return };
        let path = folder.to_string_lossy().into_owned();
        let _ = slint::invoke_from_event_loop(move || {
            crate::with_window(|app, window| {
                instant(|s| s.directory = path.clone());
                app.engine.borrow_mut().set_launch_directory(&path);
                show_instant(app, window);
                app.focus_composer();
            });
        });
    });
    if let Err(error) = spawned {
        eprintln!("clarp-slint: cannot open working directory picker: {error}");
    }
}

pub(super) fn instant_cycle_backend(app: &Rc<App>, window: &AppWindow) {
    let offered = providers(&app.engine.borrow());
    if offered.is_empty() {
        return;
    }
    instant(|s| {
        let idx = offered.iter().position(|(id, _)| *id == s.backend).map_or(0, |i| (i + 1) % offered.len());
        s.backend = offered[idx].0.clone();
        s.model.clear();
        s.effort.clear();
    });
    show_instant(app, window);
    crate::mention_view::sync_model_pill(app, window);
}

pub(super) fn instant_submit(app: &Rc<App>, window: &AppWindow, raw_text: &str) {
    let prompt = crate::mention_view::apply_mode_prefix(window, raw_text.trim());
    if prompt.trim().is_empty() {
        return;
    }
    if instant(|s| s.submitting) {
        return;
    }
    let connected = app.engine.borrow().connected();
    if !connected {
        instant(|s| s.error = tr!("Connect to the Host before starting a chat"));
        show_instant(app, window);
        return;
    }
    let (backend, model, effort, directory, persona) = instant(|s| {
        if s.backend.is_empty() {
            s.backend = default_backend_for(&app.engine.borrow());
        }
        s.pending_prompt = Some(prompt.clone());
        s.error.clear();
        (s.backend.clone(), s.model.clone(), s.effort.clone(), s.directory.clone(), s.persona.clone())
    });
    app.engine.borrow_mut().clear_error();
    if !directory.is_empty() {
        app.engine.borrow_mut().set_launch_directory(&directory);
    }
    let started = {
        let mut engine = app.engine.borrow_mut();
        if !persona.is_empty() {
            engine.quick_start_contact(&persona, &backend, &model, &effort)
        } else if clarp_core::prefs::flag(engine.settings(), "anonymousagents") {
            engine.start_anonymous_agent(&backend, &model, &effort)
        } else {
            engine.start_available_contact(&backend, &model, &effort)
        }
    };
    if started {
        instant(|s| s.submitting = true);
    } else {
        let err = app.engine.borrow().error().to_owned();
        instant(|s| {
            s.submitting = false;
            s.pending_prompt = None;
            s.error = if err.is_empty() { tr!("Could not start a new session.") } else { err };
        });
    }
    pump_now(app);
    show_instant(app, window);
}

pub(super) fn dispatch_pending_instant_prompt(session: String, prompt: String) {
    slint::Timer::single_shot(Duration::ZERO, move || {
        crate::with_window(|app, window| {
            let sent = app.engine.borrow_mut().send_composer_with_mode(&session, &session, &prompt, false, None);
            if sent {
                app.replace_draft(&session, "", None);
                let pane = app.active_id();
                app.scroll_after_send(&pane);
            }
            pump_now(app);
            crate::mention_view::sync_model_pill(app, window);
        });
    });
}

// ---- the switcher's contacts-only mode ----------------------------------------------

