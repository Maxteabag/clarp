//! Pure headless presenter for the Agent Profile and Backend Transit picker.
//!
//! All profile section navigation, choice stepping, notification choice
//! projection, backend transit flow projection, and shortcut hint construction
//! live here without any Slint types or window handles.

use std::path::PathBuf;

use clarp_core::json::Object;
use clarp_core::tr;
use clarp_core::transit::{self, Step};
use serde_json::Value;

use crate::ports::{Presenter, ProfileDataPort};

// i18n-screen: profile

/// Agent-to-agent coordination menu values (matches `chat_menu::COORDINATION`).
pub const COORDINATION_VALUES: [&str; 3] = ["default", "show", "hide"];

/// The profile's sections by digit, as its cards' titles show them: a digit
/// puts the cursor on the section's first row. The ids are rows or cards
/// of `stops`.
pub const SECTIONS: &[(&str, &str)] = &[
    // Both open the one Publications overlay: everything, or its images.
    ("publications", "Publications"),
    ("images", "Images"),
    ("files", "Files"),
    ("terminal", "Terminal"),
    ("voice", "Voice"),
    ("plan", "Plan"),
    ("history", "History"),
    ("model", "Model"),
    ("backend", "Backend"),
];

/// A row the keyboard can be on: its id and its card.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Stop {
    pub id: String,
    pub card: &'static str,
}

/// What the profile shows that the keyboard can reach, top to bottom.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Shown {
    pub chat_view: bool,
    pub agent_messages: bool,
    pub tool_activity: bool,
    pub backend: bool,
    pub plan: bool,
    pub prompts_shown: bool,
    pub prompts: usize,
    pub prompts_more: bool,
    pub mcp: usize,
    pub schedules: usize,
    /// The Host keeps notifications per event: the preset replaces Push alerts.
    pub notify_shown: bool,
    /// The Customize button shows.
    pub notify_customize: bool,
    /// Per-event choices shown (under Customize or for a custom set).
    pub notify: usize,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PlanItemVm {
    pub title: String,
    pub status: String,
    pub steps: String,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PromptItemVm {
    pub text: String,
    pub meta: String,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct NamedItemVm {
    pub id: String,
    pub name: String,
    pub detail: String,
    pub on: bool,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct NotifyChoiceVm {
    pub id: String,
    pub label: String,
    pub choices: Vec<String>,
    pub index: i32,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ProfileArtifactVm {
    pub title: String,
    pub kind: String,
    pub summary: String,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct TransitChoiceVm {
    pub id: String,
    pub label: String,
    pub detail: String,
    pub enabled: bool,
    pub current: bool,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct TransitPickerVm {
    /// "", "backends", "models" or "confirm".
    pub step: &'static str,
    pub title: String,
    pub body: String,
    pub loading: bool,
    pub error: String,
    pub choices: Vec<TransitChoiceVm>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct BackendRowVm {
    pub shown: bool,
    pub value: String,
    pub detail: String,
    pub enabled: bool,
    pub moving: bool,
    pub failed: bool,
    pub picker: TransitPickerVm,
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct ProfileInfoVm {
    pub session: String,
    pub name: String,
    pub initial: String,
    pub backend: String,
    pub folder: String,
    pub state: String,
    pub model_index: i32,
    pub effort_index: i32,
    pub heartbeat: bool,
    pub push_alerts: bool,
    pub notify_shown: bool,
    pub notify_preset: i32,
    pub context_fraction: f32,
    pub context_used: String,
    pub compacting: bool,
    pub queue_text: String,
    pub plan_shown: bool,
    pub plan_loading: bool,
    pub plan_title: String,
    pub plan_progress: String,
    pub heartbeat_note: String,
    pub prompts_loading: bool,
    pub prompts_more: bool,
    pub prompts_shown: bool,
    pub mcp_shown: bool,
    pub agent_messages_shown: bool,
    pub agent_messages_index: i32,
    pub tool_activity_index: i32,
    pub backend_shown: bool,
    pub backend_value: String,
    pub backend_detail: String,
    pub backend_enabled: bool,
    pub backend_moving: bool,
    pub backend_failed: bool,
    pub chat_view_shown: bool,
    pub chat_view_index: i32,
    pub tool_activity_applies: bool,
    pub error: String,
}

/// Complete toolkit-free projection of the Agent Profile view.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct ProfileProjection {
    pub info: ProfileInfoVm,
    pub model_ids: Vec<String>,
    pub model_labels: Vec<String>,
    pub effort_ids: Vec<String>,
    pub effort_labels: Vec<String>,
    pub plan_items: Vec<PlanItemVm>,
    pub prompts: Vec<PromptItemVm>,
    pub heartbeat_history: Vec<String>,
    pub teams: Vec<NamedItemVm>,
    pub mcp: Vec<NamedItemVm>,
    pub notify_events: Vec<NotifyChoiceVm>,
    pub schedules: Vec<NamedItemVm>,
    pub artifacts: Vec<ProfileArtifactVm>,
    pub transit: BackendRowVm,
}

/// Snapshot of profile UI state needed to format the shortcut hint bar.
#[derive(Debug, Clone, Default)]
pub struct ProfileHintInput {
    pub confirm: String,
    pub cursor: String,
    pub backend_enabled: bool,
    pub prompts_loading: bool,
    pub heartbeat: bool,
    pub push_alerts: bool,
    pub compacting: bool,
    pub mcp_row_on: Option<bool>,
    pub schedule_row_on: Option<bool>,
}

/// Stateless presenter projecting [`ProfileProjection`] from a [`ProfileDataPort`].
#[derive(Debug, Default, Clone, Copy)]
pub struct ProfilePresenter;

impl<'a, P: ProfileDataPort + ?Sized> Presenter<(&'a P, &'a str, &'a Object), ProfileProjection>
    for ProfilePresenter
{
    fn project(&self, (port, session, details): (&'a P, &'a str, &'a Object)) -> ProfileProjection {
        project_profile(port, session, details)
    }
}

pub fn text_value(value: &Value, key: &str) -> String {
    match value.get(key) {
        Some(Value::String(text)) => text.clone(),
        Some(Value::Number(number)) => number.to_string(),
        _ => String::new(),
    }
}

pub fn text_obj(object: &Object, key: &str) -> String {
    match object.get(key) {
        Some(Value::String(text)) => text.clone(),
        Some(Value::Number(number)) => number.to_string(),
        _ => String::new(),
    }
}

pub fn first_non_empty(values: &[String], fallback: &str) -> String {
    values
        .iter()
        .find(|v| !v.is_empty())
        .cloned()
        .unwrap_or_else(|| fallback.to_owned())
}

/// A named entry that may be a bare string or `{name}` (MCP servers).
pub fn name_of(value: &Value) -> String {
    value
        .as_str()
        .map_or_else(|| text_value(value, "name"), str::to_owned)
}

/// Adds `current` (an id the catalog's `options` lack) at the end, named by
/// its id, so a picker can show it chosen.
pub fn with_current(options: &mut Vec<Value>, current: &str) {
    if !current.is_empty() && !options.iter().any(|o| text_value(o, "id") == current) {
        options.push(serde_json::json!({"id": current, "label": current}));
    }
}

/// Uppercase first character of a display name for avatar fallback badges.
pub fn initial_of(name: &str) -> String {
    name.chars()
        .next()
        .map(|c| c.to_uppercase().to_string())
        .unwrap_or_default()
}

/// Parses a `prefix:<index>` row id.
pub fn index_of(id: &str, prefix: &str) -> Option<usize> {
    id.strip_prefix(prefix).and_then(|n| n.parse().ok())
}

/// Steps a choice index by `step`, wrapping around when `round` is true or
/// clamping at the bounds otherwise.
pub fn step_choice_index(current: i32, count: usize, step: i32, round: bool) -> Option<i32> {
    if count == 0 {
        return None;
    }
    let next = if round {
        (current.max(0) + step).rem_euclid(count as i32)
    } else {
        (current + step).clamp(0, count as i32 - 1)
    };
    (next != current).then_some(next)
}

/// Moves the Backend picker cursor to the next enabled choice, skipping dimmed
/// ones; stays put at either end.
pub fn transit_move_cursor(enabled: &[bool], from: i32, step: i32) -> i32 {
    if step == 0 {
        return from;
    }
    let mut at = from;
    loop {
        at += step;
        if at < 0 || at as usize >= enabled.len() {
            return if from >= 0 && (from as usize) < enabled.len() {
                from
            } else {
                enabled.iter().position(|e| *e).map_or(-1, |i| i as i32)
            };
        }
        if enabled[at as usize] {
            return at;
        }
    }
}

/// Initial cursor for a Backend picker list: the agent's current enabled option,
/// else the first enabled option, else `-1`.
pub fn initial_transit_cursor(choices: &[TransitChoiceVm]) -> i32 {
    choices
        .iter()
        .position(|c| c.current && c.enabled)
        .or_else(|| choices.iter().position(|c| c.enabled))
        .map_or(-1, |i| i as i32)
}

/// Every row the keyboard walks, in the order the profile draws them.
pub fn stops(shown: &Shown) -> Vec<Stop> {
    let mut out = Vec::new();
    let mut add = |id: String, card: &'static str| out.push(Stop { id, card });
    for id in ["files", "terminal", "voice"] {
        add(id.into(), "chat");
    }
    for (on, id) in [
        (shown.chat_view, "chat-view"),
        (shown.agent_messages, "agent-messages"),
        (shown.tool_activity, "tool-activity"),
    ] {
        if on {
            add(id.into(), "chat");
        }
    }
    if shown.backend {
        add("backend".into(), "backend");
    }
    if shown.plan {
        add("plan".into(), "plan");
    }
    if shown.prompts_shown {
        for index in 0..shown.prompts {
            add(format!("prompt:{index}"), "history");
        }
        if shown.prompts_more {
            add("history-more".into(), "history");
        } else if shown.prompts == 0 {
            add("history".into(), "history");
        }
    }
    for id in ["model", "effort"] {
        add(id.into(), "model");
    }
    add("heartbeat".into(), "autonomy");
    if !shown.notify_shown {
        add("push-alerts".into(), "autonomy");
    } else {
        add("notify-preset".into(), "autonomy");
        if shown.notify_customize {
            add("notify-customize".into(), "autonomy");
        }
    }
    for index in 0..shown.notify {
        add(format!("notify:{index}"), "autonomy");
    }
    for index in 0..shown.mcp {
        add(format!("mcp:{index}"), "mcp");
    }
    add("compact".into(), "context");
    for id in ["publications", "images"] {
        add(id.into(), "publications");
    }
    add("queue".into(), "queue");
    for index in 0..shown.schedules {
        add(format!("schedule:{index}"), "schedules");
    }
    for id in ["relaunch", "release"] {
        add(id.into(), "actions");
    }
    out
}

/// Where `step` rows (or, with `by_card`, cards) from `cursor` lands: the
/// first row before the cursor has one; rows stop at the ends, cards go round.
pub fn moved(stops: &[Stop], cursor: &str, step: i32, by_card: bool) -> Option<String> {
    if stops.is_empty() {
        return None;
    }
    let at = stops.iter().position(|s| s.id == cursor);
    if !by_card {
        let next = match at {
            None if step > 0 => 0,
            None => stops.len().checked_sub(1)?,
            Some(i) => (i as i64 + step as i64).clamp(0, stops.len() as i64 - 1) as usize,
        };
        return stops.get(next).map(|s| s.id.clone());
    }
    let mut cards: Vec<&str> = Vec::new();
    for stop in stops {
        if !cards.contains(&stop.card) {
            cards.push(stop.card);
        }
    }
    let here = at.map(|i| stops[i].card);
    let index = match here.and_then(|c| cards.iter().position(|x| *x == c)) {
        None if step > 0 => 0,
        None => cards.len().checked_sub(1)?,
        Some(i) => (i as i64 + step as i64).rem_euclid(cards.len() as i64) as usize,
    };
    let card = cards.get(index)?;
    stops.iter().find(|s| s.card == *card).map(|s| s.id.clone())
}

/// The first row of section `digit` (1 is the first), if the profile shows it.
pub fn section(stops: &[Stop], digit: usize) -> Option<String> {
    let (key, _) = SECTIONS.get(digit.checked_sub(1)?)?;
    stops
        .iter()
        .find(|s| s.id == *key || s.card == *key)
        .map(|s| s.id.clone())
}

/// The local path of a `file://` URL (percent-decoded).
pub fn file_path(url: &str) -> Option<PathBuf> {
    let encoded = url.strip_prefix("file://")?.as_bytes();
    let mut bytes = Vec::with_capacity(encoded.len());
    let mut index = 0;
    while index < encoded.len() {
        let hex = encoded
            .get(index + 1..index + 3)
            .and_then(|h| std::str::from_utf8(h).ok())
            .and_then(|h| u8::from_str_radix(h, 16).ok());
        match (encoded[index], hex) {
            (b'%', Some(byte)) => {
                bytes.push(byte);
                index += 3;
            }
            (byte, _) => {
                bytes.push(byte);
                index += 1;
            }
        }
    }
    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStringExt;
        Some(std::ffi::OsString::from_vec(bytes).into())
    }
    #[cfg(not(unix))]
    {
        String::from_utf8(bytes).ok().map(PathBuf::from)
    }
}

/// This contact's choice per event, on a Host that keeps them: Default
/// (naming the owner's choice it follows), On or Off.
pub fn notify_choices(port: &(impl ProfileDataPort + ?Sized), session: &str) -> Vec<NotifyChoiceVm> {
    use clarp_core::notify_events::{event_label, text};
    let Some((settings, agent_id)) = port.notification_settings_for(session) else {
        return Vec::new();
    };
    let (on, off) = (text("notify.settings.on"), text("notify.settings.off"));
    settings
        .events
        .iter()
        .map(|event| {
            let default = format!(
                "{} · {}",
                text("notify.settings.default"),
                if event.on { &on } else { &off }
            );
            NotifyChoiceVm {
                id: event.id.clone(),
                label: event_label(&event.id),
                choices: vec![default, on.clone(), off.clone()],
                index: match settings.agent_choice(&agent_id, &event.id) {
                    None => 0,
                    Some(true) => 1,
                    Some(false) => 2,
                },
            }
        })
        .collect()
}

/// The chat header's "Moving to …" while the agent changes backend,
/// the words the profile's Backend row shows; empty otherwise.
pub fn moving_line(
    port: &(impl ProfileDataPort + ?Sized),
    session: &str,
    backend: &str,
    model: &str,
) -> String {
    let row = project_backend_row(port, session, &port.chat_name(session), backend, model);
    if row.moving {
        row.detail
    } else {
        String::new()
    }
}

/// The Backend row and its picker, from the agent's roster row, its flow and
/// the options the Host offered it. Nothing without the feature.
pub fn project_backend_row(
    port: &(impl ProfileDataPort + ?Sized),
    session: &str,
    name: &str,
    backend: &str,
    model: &str,
) -> BackendRowVm {
    if !port.transit_offered(session) {
        return BackendRowVm::default();
    }
    let options = port.transit_options(session);
    let flow = port.transit_flow(session);
    let backend_label = |id: &str| -> String {
        clarp_core::catalog::antigravity_label(id)
            .map(str::to_owned)
            .or_else(|| {
                options
                    .backends
                    .iter()
                    .find(|b| b.id == id)
                    .map(|b| b.label.clone())
            })
            .or_else(|| {
                port.backend_options()
                    .iter()
                    .find(|o| text_value(o, "id") == id)
                    .map(|o| text_value(o, "label"))
            })
            .filter(|l| !l.is_empty())
            .unwrap_or_else(|| clarp_core::protocol::backend_name(id).to_owned())
    };
    let model_label = |backend: &str, id: &str| -> String {
        if id.is_empty() {
            return String::new();
        }
        options
            .backends
            .iter()
            .find(|b| b.id == backend)
            .and_then(|b| b.models.iter().find(|m| m.id == id).map(|m| m.label.clone()))
            .or_else(|| {
                port.models_for_backend(backend)
                    .iter()
                    .find(|m| text_value(m, "id") == id)
                    .map(|m| text_value(m, "label"))
            })
            .filter(|l| !l.is_empty())
            .unwrap_or_else(|| id.to_owned())
    };
    let blocked = port.transit_blocked(session);
    let mut row = BackendRowVm {
        shown: true,
        value: backend_label(backend),
        ..BackendRowVm::default()
    };
    match &flow.step {
        Step::Moving {
            backend: target,
            phase,
            ..
        } => {
            row.moving = true;
            let target_model = model_label(target, &flow.target_model);
            // i18n: agent profile, Backend row while the model changes, in place of a model's name ("Switching to the default model…")
            let shown_model = if target_model.is_empty() {
                tr!("the default model")
            } else {
                target_model
            };
            row.detail =
                transit::progress(&backend_label(target), &shown_model, target == backend, *phase);
        }
        _ if blocked => row.detail = transit::turn_blocked(),
        Step::Failed { reason, .. } => {
            row.detail = reason.clone();
            row.failed = true;
        }
        _ => {}
    }
    row.enabled = !blocked && !row.moving;
    let picker = &mut row.picker;
    picker.loading = options.loading;
    picker.error = options.error.clone();
    match &flow.step {
        Step::Picking => {
            picker.step = "backends";
            picker.title = transit::row_title();
            picker.choices = options
                .choices()
                .map(|b| TransitChoiceVm {
                    id: b.id.clone(),
                    label: b.label.clone(),
                    detail: b.reason.clone(),
                    enabled: b.available,
                    current: b.id == backend,
                })
                .collect();
        }
        Step::Model { backend: chosen } => {
            picker.step = "models";
            // i18n: agent profile, Backend picker title on the model step; {} is the backend's name ("Claude · Model")
            picker.title = tr!("{} · Model", backend_label(chosen));
            let models = options
                .backends
                .iter()
                .find(|b| b.id == *chosen)
                .map(|b| b.models.clone())
                .unwrap_or_default();
            let current = |id: &str| chosen == backend && id == model;
            picker.choices = if models.is_empty() {
                vec![TransitChoiceVm {
                    id: String::new(),
                    label: transit::default_mark(),
                    detail: String::new(),
                    enabled: !current(""),
                    current: current(""),
                }]
            } else {
                models
                    .iter()
                    .map(|m| TransitChoiceVm {
                        id: m.id.clone(),
                        label: m.label.clone(),
                        detail: if m.default {
                            transit::default_mark()
                        } else {
                            String::new()
                        },
                        enabled: !current(&m.id),
                        current: current(&m.id),
                    })
                    .collect()
            };
        }
        Step::Confirming {
            backend: chosen,
            model: target,
        } => {
            picker.step = "confirm";
            let label = model_label(chosen, target);
            // i18n: agent profile, confirmation title, in place of a model's name ("Switch Theo to default model?")
            let label = if label.is_empty() {
                tr!("default model")
            } else {
                label
            };
            if chosen == backend {
                picker.title = transit::switch_title(name, &label);
                picker.body = transit::switch_body();
            } else {
                picker.title = transit::confirm_title(name, &backend_label(chosen), &label);
                picker.body = transit::confirm_body(port.transit_carries_tools(session));
            }
        }
        _ => {}
    }
    row
}

/// Projects all Agent Profile view-models from `port` and `details`.
pub fn project_profile(
    port: &(impl ProfileDataPort + ?Sized),
    session: &str,
    details: &Object,
) -> ProfileProjection {
    let value = |key: &str| text_obj(details, key);
    let flag = |key: &str| details.get(key).and_then(Value::as_bool).unwrap_or(false);
    let count = |key: &str| details.get(key).and_then(Value::as_i64).unwrap_or(0);
    let backend = value("backend");
    // i18n: agent profile, the agent's name when it has none (noun)
    let name = first_non_empty(&[value("name")], &tr!("Agent"));

    let mut models = port.models_for_backend(&backend);
    with_current(&mut models, &value("model"));
    let model_ids: Vec<String> = models.iter().map(|m| text_value(m, "id")).collect();
    let model_index = model_ids
        .iter()
        .position(|id| *id == value("model"))
        .unwrap_or(0);
    let mut efforts = port.efforts_for_model(&backend, &value("model"));
    with_current(&mut efforts, &value("effort"));
    let effort_ids: Vec<String> = efforts.iter().map(|e| text_value(e, "id")).collect();
    let effort_index = effort_ids
        .iter()
        .position(|id| *id == value("effort"))
        .unwrap_or(0);
    let model_labels: Vec<String> = models
        .iter()
        .map(|m| first_non_empty(&[text_value(m, "label"), text_value(m, "id")], ""))
        .collect();
    let effort_labels: Vec<String> = efforts
        .iter()
        .map(|e| first_non_empty(&[text_value(e, "label"), text_value(e, "id")], ""))
        .collect();

    let plan = port.profile_task_plan();
    let plan_items: Vec<PlanItemVm> = plan
        .get("items")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .map(|item| {
            let steps = item
                .get("subtasks")
                .and_then(Value::as_array)
                .map_or(0, Vec::len);
            PlanItemVm {
                // i18n: agent profile, plan card: a task without a title (noun)
                title: first_non_empty(&[text_value(item, "title")], &tr!("Task")),
                status: text_value(item, "status"),
                // i18n: agent profile, plan card: how many steps a task has; {n} is the count
                steps: if steps > 0 {
                    tr!("{n} step" | "{n} steps" % steps)
                } else {
                    String::new()
                },
            }
        })
        .collect();
    let number = |key: &str| plan.get(key).and_then(Value::as_i64).unwrap_or(0);

    let prompts: Vec<PromptItemVm> = port
        .profile_prompts()
        .iter()
        .map(|p| {
            let channel = first_non_empty(
                &[p.get("prompt_origin")
                    .map(|o| text_value(o, "channel"))
                    .unwrap_or_default()],
                "chat",
            );
            let stamp = clarp_core::time_format::epoch_ms(&text_value(p, "created_at"))
                .and_then(chrono::DateTime::from_timestamp_millis)
                .map(|t| {
                    let local = t.with_timezone(&chrono::Local);
                    let tag = clarp_core::i18n::current();
                    format!(
                        "{} {}",
                        clarp_core::i18n::format::date_short(tag, local.date_naive()),
                        clarp_core::i18n::format::time(
                            tag,
                            local.time(),
                            clarp_core::i18n::format::Clock::H24
                        )
                    )
                })
                .unwrap_or_else(|| text_value(p, "created_at"));
            PromptItemVm {
                text: first_non_empty(&[text_value(p, "text"), text_value(p, "preview")], ""),
                meta: if stamp.is_empty() {
                    channel
                } else {
                    format!("{stamp}  ·  {channel}")
                },
            }
        })
        .collect();

    let heartbeat = port.profile_heartbeat();
    let schedule = heartbeat.get("schedule").cloned().unwrap_or(Value::Null);
    let scheduled = |key: &str| schedule.get(key).and_then(Value::as_bool).unwrap_or(false);
    let heartbeat_history: Vec<String> = heartbeat
        .get("history")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        // i18n: agent profile, heartbeat card: a heartbeat run without words of its own (noun)
        .map(|h| first_non_empty(&[text_value(h, "text")], &tr!("Heartbeat check")))
        .collect();

    let teams: Vec<NamedItemVm> = details
        .get("team_ids")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .map(|id| NamedItemVm {
            id: id.to_owned(),
            name: port.team_name_by_id(id),
            ..NamedItemVm::default()
        })
        .collect();

    let chosen: Vec<String> = details
        .get("mcp_servers")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .map(name_of)
        .collect();
    let available: Vec<String> = port
        .available_mcp_servers()
        .iter()
        .map(name_of)
        .filter(|n| !n.is_empty())
        .collect();
    let mcp: Vec<NamedItemVm> = available
        .iter()
        .map(|n| NamedItemVm {
            id: n.clone(),
            name: n.clone(),
            on: chosen.contains(n),
            ..NamedItemVm::default()
        })
        .collect();

    let notify_events = notify_choices(port, session);
    let preset = port.notification_settings_for(session).map(|(settings, agent_id)| {
        settings.preset(
            &agent_id,
            details.get("muted").and_then(Value::as_bool) == Some(true),
        )
    });

    let schedules: Vec<NamedItemVm> = details
        .get("schedules")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .map(|s| NamedItemVm {
            id: text_value(s, "schedule_id"),
            // i18n: agent profile and overview, a scheduled task without a name (noun)
            name: first_non_empty(&[text_value(s, "name")], &tr!("Scheduled task")),
            detail: text_value(s, "cron_expression"),
            on: s.get("enabled").and_then(Value::as_bool).unwrap_or(false),
        })
        .collect();

    let artifacts: Vec<ProfileArtifactVm> = port
        .artifacts_for_session(session)
        .iter()
        .map(|a| ProfileArtifactVm {
            // i18n: artifact card title when it has none (noun: something an agent published)
            title: first_non_empty(&[text_value(a, "title")], &tr!("Artifact")),
            kind: first_non_empty(&[text_value(a, "type")], "item").to_uppercase(),
            summary: text_value(a, "summary"),
        })
        .collect();

    let transit = project_backend_row(port, session, &name, &backend, &value("model"));

    let (tokens, window_size) = (
        details.get("context_tokens").and_then(Value::as_i64),
        count("context_window"),
    );
    let queue = count("queue_count");
    let state = value("state");
    let info = ProfileInfoVm {
        session: session.to_owned(),
        name: name.clone(),
        initial: initial_of(&name),
        backend: backend.clone(),
        // i18n: agent profile, the agent's folder when the Host does not say it
        folder: first_non_empty(&[value("working_directory")], &tr!("Unavailable")),
        state: first_non_empty(std::slice::from_ref(&state), "offline"),
        model_index: model_index as i32,
        effort_index: effort_index as i32,
        heartbeat: flag("heartbeat_enabled"),
        push_alerts: !flag("muted"),
        notify_shown: preset.is_some(),
        notify_preset: preset.map_or(0, |p| p.index() as i32),
        context_fraction: match tokens {
            Some(tokens) if window_size > 0 => tokens as f32 / window_size as f32,
            Some(_) => 0.0,
            None => -1.0,
        },
        context_used: match tokens {
            Some(tokens) => {
                let tag = clarp_core::i18n::current();
                let used = clarp_core::i18n::format::number(tag, tokens);
                if window_size > 0 {
                    // i18n: agent profile, context gauge: tokens used of the model's window; {0} used, {1} the window
                    tr!(
                        "{0} / {1} tokens",
                        used,
                        clarp_core::i18n::format::number(tag, window_size)
                    )
                } else {
                    // i18n: agent profile, context gauge: tokens used when the window size is not known; {} used
                    tr!("{} / unknown tokens", used)
                }
            }
            None => String::new(),
        },
        compacting: state == "compacting",
        queue_text: if queue == 0 {
            // i18n: agent profile, queue row: no messages wait for the agent
            tr!("Nothing waiting")
        } else {
            // i18n: chat, line above the composer: how many of the user's messages wait behind the running turn; {n} is the count
            tr!("{n} waiting" | "{n} waiting" % queue)
        },
        plan_shown: port.profile_loading() || !plan.is_empty(),
        plan_loading: port.profile_loading(),
        plan_title: text_obj(plan, "title"),
        plan_progress: format!("{}/{}", number("completed_count"), number("total_count")),
        // i18n: agent profile, beside the Heartbeat switch: the heartbeat is set but sleeping (adjective)
        heartbeat_note: if scheduled("dormant") {
            tr!("Dormant")
        } else {
            String::new()
        },
        prompts_loading: port.profile_prompts_loading(),
        prompts_more: port.profile_prompts_have_more(),
        prompts_shown: port.profile_prompts_offered(),
        mcp_shown: backend == "claude" && !available.is_empty(),
        agent_messages_shown: port.chat_hidden_coordination(session),
        agent_messages_index: COORDINATION_VALUES
            .iter()
            .position(|v| *v == port.chat_coordination_choice(session))
            .unwrap_or(0) as i32,
        tool_activity_index: port.chat_activity_choice(session).map_or(0, |mode| mode + 1),
        backend_shown: transit.shown,
        backend_value: transit.value.clone(),
        backend_detail: transit.detail.clone(),
        backend_enabled: transit.enabled,
        backend_moving: transit.moving,
        backend_failed: transit.failed,
        chat_view_shown: port.chat_view_offered(session),
        chat_view_index: clarp_core::chat_view::MENU
            .iter()
            .position(|(v, _)| *v == port.chat_view_menu_value(session))
            .unwrap_or(0) as i32,
        tool_activity_applies: !(port.chat_view_offered(session)
            && port.chat_view_conversation(session)),
        error: port.profile_error().to_owned(),
    };

    ProfileProjection {
        info,
        model_ids,
        model_labels,
        effort_ids,
        effort_labels,
        plan_items,
        prompts,
        heartbeat_history,
        teams,
        mcp,
        notify_events,
        schedules,
        artifacts,
        transit,
    }
}

/// Projects the shortcut bar `(keys, label)` pairs while the profile has keyboard focus.
pub fn profile_hints(
    input: &ProfileHintInput,
    key_for: impl Fn(&str) -> String,
) -> Vec<(String, String)> {
    let pair = |a: &str, b: &str| {
        format!("{}/{}", key_for(a), key_for(b))
            .trim_matches('/')
            .to_owned()
    };
    let mut out: Vec<(String, String)> = Vec::new();
    if !input.confirm.is_empty() {
        let label = if input.confirm == "release" {
            // i18n: agent profile, shortcut bar label confirming Release (imperative verb: let the agent's process go)
            tr!("verb" => "Release")
        } else {
            // i18n: agent profile, shortcut bar label confirming Compact (imperative verb: shorten the agent's context)
            tr!("verb" => "Compact")
        };
        out.push((key_for("profile-enter"), label));
        // i18n: shortcut bar label: cancels the confirmation (imperative verb)
        out.push((key_for("escape"), tr!("verb" => "Cancel")));
    } else {
        let on = |flag: bool| {
            if flag {
                // i18n: agent profile, shortcut bar label on a switch: turns it off (imperative)
                tr!("Turn off")
            } else {
                // i18n: agent profile, shortcut bar label on a switch: turns it on (imperative)
                tr!("Turn on")
            }
        };
        let entry: Option<String> = match input.cursor.as_str() {
            // i18n: agent profile, shortcut bar label: opens the agent's folder (imperative)
            "files" => Some(tr!("Open files")),
            // i18n: agent profile, shortcut bar label: opens the agent's terminal (imperative)
            "terminal" => Some(tr!("Open terminal")),
            // i18n: agent profile, shortcut bar label: opens the voice choice (noun)
            "voice" => Some(tr!("Voice")),
            // i18n: agent profile, shortcut bar label: moves the agent to another backend (imperative)
            "backend" if input.backend_enabled => Some(tr!("Change backend")),
            // i18n: agent profile, shortcut bar label: loads older prompts (imperative)
            "history-more" if !input.prompts_loading => Some(tr!("Load older")),
            "heartbeat" => Some(on(input.heartbeat)),
            "push-alerts" => Some(on(input.push_alerts)),
            "notify-customize" => Some(clarp_core::notify_events::text("notify.settings.customize")),
            // i18n: agent profile, shortcut bar label: shortens the agent's context (imperative verb)
            "compact" if !input.compacting => Some(tr!("verb" => "Compact")),
            // i18n: agent profile, shortcut bar label: opens the waiting messages (imperative)
            "queue" => Some(tr!("Manage queue")),
            // i18n: agent profile, shortcut bar label: starts the agent's process again (imperative verb)
            "relaunch" => Some(tr!("verb" => "Relaunch")),
            // i18n: agent profile, shortcut bar label: asks before letting the agent's process go (imperative verb with ellipsis)
            "release" => Some(tr!("Release…")),
            // i18n: agent profile, shortcut bar label: opens everything the agent published
            "publications" => Some(tr!("All publications")),
            // i18n: artifacts gallery, filter chip: pictures (plural noun)
            "images" => Some(tr!("Images")),
            id if id.starts_with("mcp:") => input.mcp_row_on.map(on),
            id if id.starts_with("schedule:") => input.schedule_row_on.map(on),
            _ => None,
        };
        let choice = matches!(
            input.cursor.as_str(),
            "chat-view" | "agent-messages" | "tool-activity" | "model" | "effort"
        ) || input.cursor.starts_with("notify:")
            || input.cursor == "notify-preset";
        // i18n: agent profile, shortcut bar label: digits 1-9 jump to the profile's sections (plural noun)
        out.push(("1-9".into(), tr!("Sections")));
        // i18n: shortcut bar label: moves the selection (imperative verb)
        out.push((pair("profile-up", "profile-down"), tr!("verb" => "Move")));
        // i18n: agent profile, shortcut bar label: goes to the next card (imperative-like, "next card")
        out.push((key_for("profile-next-card"), tr!("Next card")));
        if choice {
            // i18n: agent profile, shortcut bar label: left/right change the choice (imperative verb)
            out.push((pair("profile-left", "profile-right"), tr!("verb" => "Change")));
        }
        if let Some(label) = entry {
            out.push((key_for("profile-enter"), label));
        }
        // i18n: shortcut bar label: Esc closes the panel (imperative verb)
        out.push((key_for("escape"), tr!("verb" => "Close")));
    }
    out.into_iter().filter(|(keys, _)| !keys.is_empty()).collect()
}
