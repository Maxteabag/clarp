use std::cell::RefCell;
use std::rc::Rc;

use clarp_core::catalog::antigravity_label;
use clarp_core::json;
use clarp_engine::Engine;
use serde_json::Value;
use slint::ComponentHandle;

use crate::commands::open_overlay;
use crate::{App, AppWindow, McpChoice, PastRow, StartAgent, pump_now};
use super::{START, model, overlay_is, path_label, providers, server_name, strings};

#[derive(Default)]
pub(super) struct Start {
    pub(super) replace_session: String,
    pub(super) backend: String,
    pub(super) model: String,
    pub(super) effort: String,
    pub(super) mode: String,
    pub(super) past_session_id: String,
    pub(super) mcp_servers: Vec<String>,
    pub(super) focus_request: i32,
}


thread_local! {
    static START_STATE: RefCell<Start> = RefCell::new(Start::default());
}

pub(super) fn start_state<R>(act: impl FnOnce(&mut Start) -> R) -> R {
    START_STATE.with(|s| act(&mut s.borrow_mut()))
}

/// Opens the Start dialog for a new agent named `name`, or to relaunch
/// `replace_session` (AgentOverview and the profile ask for these).
pub fn open_start_agent(app: &Rc<App>, window: &AppWindow, replace_session: &str, name: &str) {
    let (workspace, backend, model, effort, servers) = {
        let engine = app.engine.borrow();
        match engine.roster().find(replace_session).filter(|_| !replace_session.is_empty()) {
            Some(agent) => (
                agent.working_directory.clone(),
                agent.backend.clone(),
                agent.model.clone(),
                agent.effort.clone(),
                agent.mcp_servers.iter().map(server_name).filter(|n| !n.is_empty()).collect(),
            ),
            None => ("~".to_owned(), engine.last_backend(), String::new(), String::new(), Vec::new()),
        }
    };
    let workspace = if workspace.is_empty() { "~".to_owned() } else { workspace };
    start_state(|s| {
        *s = Start {
            replace_session: replace_session.to_owned(),
            backend,
            model,
            effort,
            mode: "fresh".into(),
            mcp_servers: servers,
            focus_request: s.focus_request + 1,
            ..Start::default()
        };
    });
    let globals = window.global::<StartAgent>();
    globals.set_name(name.into());
    globals.set_workspace(workspace.clone().into());
    app.engine.borrow_mut().clear_error();
    app.engine.borrow_mut().load_favorite_paths();
    app.engine.borrow_mut().request_directory_suggestions(&workspace);
    open_overlay(app, window, START);
    pump_now(app);
    show_start(app, window);
    globals.set_focus_request(start_state(|s| s.focus_request));
}

pub(super) fn start_backends(engine: &Engine) -> Vec<(String, String)> {
    providers(engine)
}

pub(super) fn start_models(engine: &Engine, backend: &str) -> Vec<(String, String)> {
    engine
        .models_for_backend(backend)
        .iter()
        .filter_map(Value::as_object)
        .map(|o| (json::string(o, "id"), json::string(o, "label")))
        .collect()
}

pub(super) fn start_efforts(engine: &Engine, backend: &str, model: &str) -> Vec<(String, String)> {
    engine
        .efforts_for_model(backend, model)
        .iter()
        .filter_map(Value::as_object)
        .map(|o| (json::string(o, "id"), json::string(o, "label")))
        .collect()
}

pub(super) fn past_id(value: &Value) -> String {
    let Some(row) = value.as_object() else { return String::new() };
    let id = json::string(row, "id");
    if id.is_empty() { json::string(row, "session_id") } else { id }
}

pub(super) fn show_start(app: &App, window: &AppWindow) {
    if !overlay_is(app, START) {
        return;
    }
    let engine = app.engine.borrow();
    let globals = window.global::<StartAgent>();
    start_state(|s| {
        let backends = start_backends(&engine);
        if antigravity_label(&s.backend).is_none() && !backends.iter().any(|(id, _)| *id == s.backend) {
            s.backend = backends.first().map(|b| b.0.clone()).unwrap_or_default();
        }
        let models = start_models(&engine, &s.backend);
        let efforts = start_efforts(&engine, &s.backend, &s.model);
        let index = |list: &[(String, String)], id: &str| list.iter().position(|(i, _)| i == id).map_or(0, |i| i as i32);
        globals.set_relaunch(!s.replace_session.is_empty());
        globals.set_suggestions(strings(engine.directory_suggestions().iter().map(|p| path_label(p))));
        globals.set_favorites(strings(engine.favorite_paths().iter().map(|p| path_label(p))));
        globals.set_backend_labels(strings(backends.iter().map(|(_, l)| l.clone())));
        globals.set_backend_index(backends.iter().position(|(id, _)| *id == s.backend).map_or(-1, |index| index as i32));
        globals.set_model_labels(strings(models.iter().map(|(_, l)| l.clone())));
        globals.set_model_index(index(&models, &s.model));
        globals.set_effort_labels(strings(efforts.iter().map(|(_, l)| l.clone())));
        globals.set_effort_index(index(&efforts, &s.effort));
        let servers: Vec<McpChoice> = if s.backend == "claude" {
            engine
                .available_mcp_servers()
                .iter()
                .map(server_name)
                .filter(|n| !n.is_empty())
                .map(|name| McpChoice { on: s.mcp_servers.contains(&name), name: name.into() })
                .collect()
        } else {
            Vec::new()
        };
        globals.set_mcp_servers(model(servers));
        globals.set_can_resume(engine.backend_supports_resume(&s.backend));
        globals.set_can_fork(engine.backend_supports_fork(&s.backend));
        globals.set_mode(s.mode.clone().into());
        let past = engine.past_sessions();
        globals.set_past_current(past.iter().position(|p| !s.past_session_id.is_empty() && past_id(p) == s.past_session_id).map_or(-1, |i| i as i32));
        globals.set_past_sessions(model(
            past.iter()
                .filter_map(Value::as_object)
                .map(|p| {
                    let title = ["title", "preview", "id", "session_id"].iter().map(|k| json::string(p, k)).find(|t| !t.is_empty()).unwrap_or_default();
                    PastRow { title: title.into(), cwd: json::string(p, "cwd").into() }
                })
                .collect(),
        ));
        globals.set_past_loading(engine.past_sessions_loading());
        globals.set_past_ready(s.mode == "fresh" || !s.past_session_id.is_empty());
    });
    globals.set_error(engine.error().into());
}

pub(super) fn load_past(app: &Rc<App>, window: &AppWindow) {
    let (mode, backend) = start_state(|s| (s.mode.clone(), s.backend.clone()));
    if mode != "fresh" {
        let workspace = window.global::<StartAgent>().get_workspace().to_string();
        app.engine.borrow_mut().load_past_sessions(&workspace, &backend, false);
        pump_now(app);
    }
}

pub(super) fn choose_workspace(app: &Rc<App>, window: &AppWindow, path: &str) {
    window.global::<StartAgent>().set_workspace(path.into());
    app.engine.borrow_mut().request_directory_suggestions(path);
    pump_now(app);
    load_past(app, window);
    show_start(app, window);
}

pub(super) fn set_mode(app: &Rc<App>, window: &AppWindow, mode: &str) {
    start_state(|s| {
        s.mode = mode.to_owned();
        s.past_session_id.clear();
    });
    load_past(app, window);
    show_start(app, window);
}

pub(super) fn start_agent(app: &Rc<App>, window: &AppWindow) {
    show_start(app, window);
    let globals = window.global::<StartAgent>();
    if !globals.get_can_start() {
        return;
    }
    let (name, workspace) = (globals.get_name().to_string(), globals.get_workspace().to_string());
    let (backend, model, effort, replace, mode, past, servers) =
        start_state(|s| (s.backend.clone(), s.model.clone(), s.effort.clone(), s.replace_session.clone(), s.mode.clone(), s.past_session_id.clone(), s.mcp_servers.clone()));
    let servers: Vec<Value> = if backend == "claude" { servers.into_iter().map(Value::from).collect() } else { Vec::new() };
    app.engine.borrow_mut().create_agent(&name, &workspace, &backend, &model, &effort, &replace, &mode, &past, servers);
    pump_now(app);
    show_start(app, window);
}

// ---- Instant New Chat Canvas (Standard mode zero-modal new chat) --------------------

