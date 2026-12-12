//! Pure headless presenter for Agent Launch: New Session Hub, Start/Relaunch
//! dialog, and Instant New Chat Canvas projection, validation, and filtering.

// i18n-screen: new session

use clarp_core::catalog::{ANTIGRAVITY_ACP, GATEWAY, antigravity_label, tier_label};
use clarp_core::json;
use clarp_core::protocol::display_name;
use clarp_core::tr;
use serde_json::Value;

use crate::ports::LaunchDataPort;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HubRow {
    pub key: String,
    pub name: String,
    pub session: String,
    pub subtitle: String,
    pub in_chat: bool,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct HubState {
    pub submitting: bool,
    pub backend: String,
    pub model: String,
    pub effort: String,
    pub editing_model: bool,
    pub show_all: bool,
    pub new_contact: bool,
    pub choosing_directory: bool,
    pub directory: String,
    pub query: String,
    pub name: String,
    pub selected_key: String,
    pub pending_launch: Option<bool>,
    pub directory_query: String,
    pub directory_index: usize,
    pub confirm_when_ready: bool,
    pub focus_request: i32,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProviderChipVm {
    pub id: String,
    pub label: String,
    pub initial: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DirRowVm {
    pub path: String,
    pub label: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ContactCardVm {
    pub key: String,
    pub name: String,
    pub subtitle: String,
    pub initial: String,
    pub in_chat: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HubViewModel {
    pub connected: bool,
    pub providers: Vec<ProviderChipVm>,
    pub provider_index: i32,
    pub model_summary: String,
    pub editing_model: bool,
    pub model_labels: Vec<String>,
    pub model_index: i32,
    pub effort_labels: Vec<String>,
    pub effort_index: i32,
    pub directory: String,
    pub choosing_directory: bool,
    pub directory_empty: String,
    pub directory_current: i32,
    pub directory_rows: Vec<DirRowVm>,
    pub show_all: bool,
    pub new_contact: bool,
    pub selected_key: String,
    pub current: i32,
    pub empty_text: String,
    pub confirm_label: String,
    pub can_confirm: bool,
    pub rows: Vec<ContactCardVm>,
    pub error: String,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct StartState {
    pub replace_session: String,
    pub backend: String,
    pub model: String,
    pub effort: String,
    pub mode: String,
    pub past_session_id: String,
    pub mcp_servers: Vec<String>,
    pub focus_request: i32,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct McpChoiceVm {
    pub name: String,
    pub on: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PastRowVm {
    pub title: String,
    pub cwd: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StartViewModel {
    pub resolved_backend: String,
    pub relaunch: bool,
    pub suggestions: Vec<String>,
    pub favorites: Vec<String>,
    pub backend_labels: Vec<String>,
    pub backend_index: i32,
    pub model_labels: Vec<String>,
    pub model_index: i32,
    pub effort_labels: Vec<String>,
    pub effort_index: i32,
    pub mcp_servers: Vec<McpChoiceVm>,
    pub can_resume: bool,
    pub can_fork: bool,
    pub mode: String,
    pub past_current: i32,
    pub past_sessions: Vec<PastRowVm>,
    pub past_loading: bool,
    pub past_ready: bool,
    pub error: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InstantViewModel {
    pub connected: bool,
    pub resolved_backend: String,
    pub resolved_directory: String,
    pub resolved_persona: String,
    pub backend_label: String,
    pub model_label: String,
    pub directory_short: String,
    pub personas: Vec<String>,
    pub persona_index: i32,
}

pub fn initial(name: &str) -> String {
    name.chars()
        .next()
        .map(|c| c.to_uppercase().to_string())
        .unwrap_or_default()
}

/// Distinct 2-letter monograms for backend chips so Claude ("Cl") and Codex ("Cx")
/// never collide on an identical "C" badge.
pub fn backend_monogram(id: &str, label: &str) -> String {
    match id {
        "claude" => "Cl".to_owned(),
        "codex" => "Cx".to_owned(),
        "agy-acp" | "antigravity" => "Ag".to_owned(),
        "grok" => "Gk".to_owned(),
        "opencode" => "Oc".to_owned(),
        "deepseek" => "Ds".to_owned(),
        "muse-code" | "muse" => "Mc".to_owned(),
        _ => initial(label),
    }
}

/// `{id, label}` choices as ids and labels, without the catalog's own default row.
pub fn choices(values: &[Value]) -> Vec<(String, String)> {
    values
        .iter()
        .filter_map(Value::as_object)
        .map(|o| (json::string(o, "id"), json::string(o, "label")))
        .filter(|(id, _)| !id.is_empty())
        .map(|(id, label)| (id.clone(), if label.is_empty() { id } else { label }))
        .collect()
}

pub fn raw_choices(values: &[Value]) -> Vec<(String, String)> {
    values
        .iter()
        .filter_map(Value::as_object)
        .map(|o| (json::string(o, "id"), json::string(o, "label")))
        .collect()
}

pub fn providers(port: &dyn LaunchDataPort) -> Vec<(String, String)> {
    choices(&port.backend_options())
}

pub fn default_backend_for(port: &dyn LaunchDataPort) -> String {
    let saved = port.last_backend();
    let offered = providers(port);
    if (!port.managed() && antigravity_label(&saved).is_some()) || offered.iter().any(|(id, _)| *id == saved) {
        saved
    } else {
        offered.first().map(|p| p.0.clone()).unwrap_or_default()
    }
}

/// The last folder of a path, for a suggestion's button.
pub fn path_label(path: &str) -> String {
    let trimmed = path.strip_suffix('/').unwrap_or(path);
    trimmed.rsplit('/').next().unwrap_or(trimmed).to_owned()
}

pub fn server_name(value: &Value) -> String {
    match value {
        Value::String(name) => name.clone(),
        Value::Object(row) => json::string(row, "name"),
        _ => String::new(),
    }
}

pub fn past_id(value: &Value) -> String {
    let Some(row) = value.as_object() else {
        return String::new();
    };
    let id = json::string(row, "id");
    if id.is_empty() {
        json::string(row, "session_id")
    } else {
        id
    }
}

pub fn provider_index(port: &dyn LaunchDataPort, backend: &str) -> Option<usize> {
    providers(port).iter().position(|(id, _)| *id == backend)
}

/// Idle contacts by name, then (with `show_all`) the active chats.
pub fn hub_rows(port: &dyn LaunchDataPort, query: &str, show_all: bool) -> Vec<HubRow> {
    let needle = query.trim().to_lowercase();
    let mut idle: Vec<HubRow> = port
        .matching_contacts(query)
        .iter()
        .filter_map(Value::as_object)
        .map(|c| {
            let name = json::string(c, "name");
            HubRow {
                key: format!("contact:{name}"),
                subtitle: json::string(c, "description"),
                name,
                session: String::new(),
                in_chat: false,
            }
        })
        .collect();
    idle.sort_by_key(|r| r.name.to_lowercase());
    if !show_all {
        return idle;
    }
    let mut chats: Vec<HubRow> = port
        .roster_agents()
        .iter()
        .filter(|a| !a.janitor && (needle.is_empty() || display_name(a).to_lowercase().contains(&needle)))
        .map(|a| HubRow {
            key: format!("agent:{}", a.session),
            name: display_name(a).to_owned(),
            session: a.session.clone(),
            subtitle: port.session_tier_label(a).unwrap_or_else(|| {
                antigravity_label(&a.backend).map_or(a.backend.as_str(), |label| label).to_owned()
            }),
            in_chat: true,
        })
        .collect();
    chats.sort_by_key(|r| r.name.to_lowercase());
    idle.extend(chats);
    idle
}

pub fn selected_row(port: &dyn LaunchDataPort, state: &HubState) -> Option<HubRow> {
    hub_rows(port, &state.query, state.show_all)
        .into_iter()
        .find(|r| r.key == state.selected_key)
}

pub fn starting(port: &dyn LaunchDataPort, state: &HubState) -> bool {
    state.submitting || !port.starting_contact().is_empty()
}

pub fn can_confirm(port: &dyn LaunchDataPort, state: &HubState) -> bool {
    if !port.connected()
        || starting(port, state)
        || state.choosing_directory
        || state.pending_launch.is_some()
    {
        return false;
    }
    let has_backend = provider_index(port, &state.backend).is_some();
    if state.new_contact {
        has_backend && !state.name.trim().is_empty()
    } else {
        selected_row(port, state).is_some_and(|row| row.in_chat || has_backend)
    }
}

pub fn ready_to_launch(port: &dyn LaunchDataPort, backend: &str) -> bool {
    port.connected() && (backend != ANTIGRAVITY_ACP || !port.model_catalog_pending())
}

/// Directory picker choices: `"~"` until the Host answers an empty query;
/// nothing while a typed query is pending.
pub fn directory_choices(
    port: &dyn LaunchDataPort,
    directory_query: &str,
    timer_running: bool,
) -> Vec<(String, String)> {
    let typed = !directory_query.trim().is_empty();
    let home = || {
        if typed {
            Vec::new()
        } else {
            vec![("~".to_owned(), "~".to_owned())]
        }
    };
    if !port.connected() || timer_running || port.launch_directories_loading() {
        return home();
    }
    let found: Vec<(String, String)> = port
        .launch_directories()
        .iter()
        .filter_map(Value::as_object)
        .map(|o| {
            let path = json::string(o, "path");
            let label = json::string(o, "label");
            (path.clone(), if label.is_empty() { path } else { label })
        })
        .filter(|(path, _)| !path.is_empty())
        .collect();
    if found.is_empty() { home() } else { found }
}

pub fn format_model_summary(
    models: &[(String, String)],
    efforts: &[(String, String)],
    model: &str,
    effort: &str,
) -> String {
    let find_label = |list: &[(String, String)], id: &str| {
        list.iter()
            .find(|(i, _)| i == id)
            .map(|(_, l)| l.clone())
            .unwrap_or_else(|| id.to_owned())
    };
    // i18n: New Session dialog, model and effort choice: the backend's own default (noun-like choice)
    let model_label = if model.is_empty() {
        // i18n: New session, option to use the provider's default model
        tr!("model" => "Default")
    } else {
        find_label(models, model)
    };
    if effort.is_empty() {
        model_label
    } else {
        format!("{model_label} · {}", find_label(efforts, effort))
    }
}

pub fn project_hub(
    port: &dyn LaunchDataPort,
    state: &HubState,
    directory_timer_running: bool,
) -> HubViewModel {
    let offered = providers(port);
    let provider_idx = offered
        .iter()
        .position(|(id, _)| *id == state.backend)
        .map_or(-1, |i| i as i32);
    let models = choices(&port.models_for_backend(&state.backend));
    let efforts = choices(&port.efforts_for_model(&state.backend, &state.model));
    let tiered = state.backend == GATEWAY;
    let model_summary = if tiered {
        tier_label(port.launch_tiers(), &state.model, "")
    } else {
        format_model_summary(&models, &efforts, &state.model, &state.effort)
    };
    let with_default = |list: &[(String, String)]| -> Vec<String> {
        // i18n: New Session dialog, model and effort choice: the backend's own default (noun-like choice)
        (!tiered).then(|| tr!("model" => "Default")).into_iter()
            .chain(list.iter().map(|(_, l)| l.clone()))
            .collect()
    };
    let model_labels = with_default(&models);
    let model_index = models
        .iter()
        .position(|(id, _)| *id == state.model)
        .map_or(if tiered { -1 } else { 0 }, |i| i as i32 + i32::from(!tiered));
    let effort_labels = with_default(&efforts);
    let effort_index = efforts
        .iter()
        .position(|(id, _)| *id == state.effort)
        .map_or(if tiered { -1 } else { 0 }, |i| i as i32 + i32::from(!tiered));

    let folders = directory_choices(port, &state.directory_query, directory_timer_running);
    let loading = directory_timer_running || port.launch_directories_loading();
    // i18n: New Session dialog, folder list: nothing matches what was typed
    let directory_empty = if port.connected() && !loading && folders.is_empty() {
        // i18n: New session, empty state when directory search returns no matches
        tr!("No matching directories")
    } else {
        String::new()
    };
    let directory_current = if folders.is_empty() {
        -1
    } else {
        state.directory_index.min(folders.len() - 1) as i32
    };
    let directory_rows = folders
        .into_iter()
        .map(|(path, label)| DirRowVm { path, label })
        .collect();

    let rows = hub_rows(port, &state.query, state.show_all);
    let selected_key = if rows.iter().any(|r| r.key == state.selected_key) {
        state.selected_key.clone()
    } else {
        rows.first().map(|r| r.key.clone()).unwrap_or_default()
    };
    let current_pos = rows.iter().position(|r| r.key == selected_key);
    let empty_text = if !state.query.is_empty() {
        // i18n: New Session dialog, contact list: nothing matches what was typed
        tr!("No contact matches")
    } else if state.show_all {
        // i18n: New Session dialog, contact list: there are no saved contacts
        tr!("No contacts")
    } else {
        // i18n: New Session dialog, contact list: every contact already has a chat; Show all is a toggle in the dialog
        tr!("Every contact is in a chat · Show all to open one")
    };
    let in_chat = current_pos.is_some_and(|i| rows[i].in_chat);
    let confirm_label = if starting(port, state) {
        // i18n: New Session dialog, confirm button while the agent starts
        tr!("Starting…")
    } else {
        let base = if !state.new_contact && in_chat {
            // i18n: New Session dialog, confirm button: open the contact's existing chat (imperative)
            tr!("Open chat")
        } else {
            // i18n: New Session dialog, confirm button: start a new chat (imperative)
            tr!("Create chat")
        };
        if port.keyboard_focus() {
            format!("{base} · Enter")
        } else {
            base
        }
    };
    let mut state_for_confirm = state.clone();
    state_for_confirm.selected_key = selected_key.clone();
    let can_confirm_now = can_confirm(port, &state_for_confirm);

    HubViewModel {
        connected: port.connected(),
        providers: offered
            .iter()
            .map(|(id, label)| ProviderChipVm {
                id: id.clone(),
                label: label.clone(),
                initial: backend_monogram(id, label),
            })
            .collect(),
        provider_index: provider_idx,
        model_summary,
        editing_model: state.editing_model,
        model_labels,
        model_index,
        effort_labels,
        effort_index,
        directory: state.directory.clone(),
        choosing_directory: state.choosing_directory,
        directory_empty,
        directory_current,
        directory_rows,
        show_all: state.show_all,
        new_contact: state.new_contact,
        selected_key,
        current: current_pos.map_or(-1, |i| i as i32),
        empty_text,
        confirm_label,
        can_confirm: can_confirm_now,
        rows: rows
            .into_iter()
            .map(|r| ContactCardVm {
                initial: initial(&r.name),
                key: r.key,
                name: r.name,
                subtitle: r.subtitle,
                in_chat: r.in_chat,
            })
            .collect(),
        error: port.error().to_owned(),
    }
}

pub fn project_start(port: &dyn LaunchDataPort, state: &StartState) -> StartViewModel {
    let backends = providers(port);
    let resolved_backend =
        if (port.managed() || antigravity_label(&state.backend).is_none()) && !backends.iter().any(|(id, _)| *id == state.backend) {
            backends.first().map(|b| b.0.clone()).unwrap_or_default()
        } else {
            state.backend.clone()
        };
    let models = raw_choices(&port.models_for_backend(&resolved_backend));
    let efforts = raw_choices(&port.efforts_for_model(&resolved_backend, &state.model));
    let index = |list: &[(String, String)], id: &str| {
        list.iter().position(|(i, _)| i == id).map_or(0, |i| i as i32)
    };
    let mcp_servers = if resolved_backend == "claude" {
        port.available_mcp_servers()
            .iter()
            .map(server_name)
            .filter(|n| !n.is_empty())
            .map(|name| McpChoiceVm {
                on: state.mcp_servers.contains(&name),
                name,
            })
            .collect()
    } else {
        Vec::new()
    };
    let past = port.past_sessions();
    let past_current = past
        .iter()
        .position(|p| !state.past_session_id.is_empty() && past_id(p) == state.past_session_id)
        .map_or(-1, |i| i as i32);
    let past_sessions = past
        .iter()
        .filter_map(Value::as_object)
        .map(|p| {
            let title = ["title", "preview", "id", "session_id"]
                .iter()
                .map(|k| json::string(p, k))
                .find(|t| !t.is_empty())
                .unwrap_or_default();
            PastRowVm {
                title,
                cwd: json::string(p, "cwd"),
            }
        })
        .collect();

    StartViewModel {
        backend_index: backends
            .iter()
            .position(|(id, _)| *id == resolved_backend)
            .map_or(-1, |i| i as i32),
        backend_labels: backends.into_iter().map(|(_, l)| l).collect(),
        model_index: index(&models, &state.model),
        model_labels: models.into_iter().map(|(_, l)| l).collect(),
        effort_index: index(&efforts, &state.effort),
        effort_labels: efforts.into_iter().map(|(_, l)| l).collect(),
        can_resume: port.backend_supports_resume(&resolved_backend),
        can_fork: port.backend_supports_fork(&resolved_backend),
        resolved_backend,
        relaunch: !state.replace_session.is_empty(),
        suggestions: port
            .directory_suggestions()
            .iter()
            .map(|p| path_label(p))
            .collect(),
        favorites: port.favorite_paths().iter().map(|p| path_label(p)).collect(),
        mcp_servers,
        mode: state.mode.clone(),
        past_current,
        past_sessions,
        past_loading: port.past_sessions_loading(),
        past_ready: state.mode == "fresh" || !state.past_session_id.is_empty(),
        error: port.error().to_owned(),
    }
}

pub fn instant_persona_list(port: &dyn LaunchDataPort) -> Vec<String> {
    // i18n: New session, first option in the persona list, lets the app choose
    let mut list = vec![tr!("Auto")];
    let mut idle: Vec<String> = port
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

pub fn instant_model_pill(
    port: &dyn LaunchDataPort,
    backend: &str,
    model: &str,
    effort: &str,
) -> String {
    if backend == GATEWAY {
        return tier_label(port.launch_tiers(), model, "");
    }
    let models = choices(&port.models_for_backend(backend));
    let efforts = choices(&port.efforts_for_model(backend, model));
    format_model_summary(&models, &efforts, model, effort)
}

pub fn project_instant(
    port: &dyn LaunchDataPort,
    backend: &str,
    model: &str,
    effort: &str,
    directory: &str,
    persona: &str,
) -> InstantViewModel {
    let resolved_backend = if backend.is_empty() || (port.managed() && provider_index(port, backend).is_none()) {
        default_backend_for(port)
    } else {
        backend.to_owned()
    };
    let resolved_directory = if directory.is_empty() || directory == "~" {
        let last = port.last_working_directory();
        if !last.is_empty() {
            last
        } else {
            "~".to_owned()
        }
    } else {
        directory.to_owned()
    };
    let offered = providers(port);
    let backend_label = offered
        .iter()
        .find(|(id, _)| *id == resolved_backend)
        .map(|(_, l)| l.clone())
        .or_else(|| antigravity_label(&resolved_backend).map(str::to_owned))
        .filter(|l| !l.is_empty())
        .unwrap_or_else(|| {
            if resolved_backend.is_empty() {
                // i18n: New session, label when no specific provider was selected
                tr!("Default")
            } else {
                resolved_backend.clone()
            }
        });
    let model_label = instant_model_pill(port, &resolved_backend, model, effort);
    let backend_label = if resolved_backend == GATEWAY { model_label.clone() } else { backend_label };
    let personas = instant_persona_list(port);
    let p_index = if persona.is_empty() {
        0
    } else {
        personas.iter().position(|p| p == persona).unwrap_or(0)
    };
    let resolved_persona = if p_index == 0 {
        String::new()
    } else {
        persona.to_owned()
    };
    InstantViewModel {
        connected: port.connected(),
        resolved_backend,
        directory_short: path_label(&resolved_directory),
        resolved_directory,
        resolved_persona,
        backend_label,
        model_label,
        personas,
        persona_index: p_index as i32,
    }
}

#[cfg(test)]
#[path = "launch_tests.rs"]
mod tests;
