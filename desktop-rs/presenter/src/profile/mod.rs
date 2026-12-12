//! Pure headless presenter for the Agent Profile and Backend Transit picker.
//!
//! All profile section navigation, choice stepping, notification choice
//! projection, backend transit flow projection, and shortcut hint construction
//! live here without any Slint types or window handles.

use clarp_core::json::Object;
use clarp_core::tr;
use serde_json::Value;

use crate::ports::{Presenter, ProfileDataPort};

// i18n-screen: profile

mod backend_transit;
mod navigation;

pub use backend_transit::{moving_line, project_backend_row};
pub use navigation::{
    file_path, first_non_empty, index_of, initial_of, initial_transit_cursor, moved, name_of,
    section, step_choice_index, stops, text_obj, text_value, transit_move_cursor, with_current,
};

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
    pub tiered: bool,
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


fn profile_choices(mut options: Vec<Value>, current: &str) -> (Vec<String>, Vec<String>, i32) {
    with_current(&mut options, current);
    let ids: Vec<_> = options.iter().map(|m| text_value(m, "id")).collect();
    let index = ids.iter().position(|id| id == current).unwrap_or(0);
    let labels = options.iter()
        .map(|m| first_non_empty(&[text_value(m, "label"), text_value(m, "id")], ""))
        .collect();
    (ids, labels, index as i32)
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
                    // i18n: Agent profile, count of steps in the agent's task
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

    let picker = port.tier_picker(session);
    let tiered = picker.is_some();
    let transit = if tiered {
        BackendRowVm::default()
    } else {
        project_backend_row(port, session, &name, &backend, &value("model"))
    };
    let (model_ids, model_labels, model_index, effort_ids, effort_labels, effort_index) =
        if let Some(picker) = picker {
            (picker.model_ids, picker.model_labels, picker.model_index,
             picker.effort_ids, picker.effort_labels, picker.effort_index)
        } else {
            let model = value("model");
            let (ids, labels, index) = profile_choices(port.models_for_backend(&backend), &model);
            let (efforts, effort_labels, effort_index) =
                profile_choices(port.efforts_for_model(&backend, &model), &value("effort"));
            (ids, labels, index, efforts, effort_labels, effort_index)
        };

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
        backend: if tiered { String::new() } else { backend.clone() },
        tiered,
        // i18n: agent profile, the agent's folder when the Host does not say it
        folder: first_non_empty(&[value("working_directory")], &tr!("Unavailable")),
        state: first_non_empty(std::slice::from_ref(&state), "offline"),
        model_index,
        effort_index,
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
            // i18n: Agent profile, status shown when the agent is dormant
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

/// Returns `true` when `session` can open an agent profile (non-empty and not a pair room).
pub fn is_profile_session(session: &str) -> bool {
    !session.is_empty() && !session.starts_with("pair:")
}

/// Returns `true` when any change in `changes` affects an open agent profile view.
pub fn changes_affect_profile(changes: &[clarp_engine::Change]) -> bool {
    use clarp_engine::Change;
    changes.iter().any(|c| {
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
    })
}

/// Resolves the retained effort string after switching models: clears `current_effort`
/// when it is absent or maps to the default slot (`index == 0`) in `available_effort_ids`.
pub fn resolve_effort_after_model_switch(
    available_effort_ids: &[String],
    current_effort: &str,
) -> String {
    if !current_effort.is_empty()
        && available_effort_ids
            .iter()
            .position(|id| id == current_effort)
            .unwrap_or(0)
            == 0
    {
        String::new()
    } else {
        current_effort.to_owned()
    }
}

/// Maps a notification-event dropdown index (`0 = default`, `1 = on`, `2 = off`) to its override.
pub fn notify_event_override(index: i32) -> Option<bool> {
    match index {
        1 => Some(true),
        2 => Some(false),
        _ => None,
    }
}

/// Toggles an MCP server name in `current` without duplicating entries.
pub fn toggle_mcp_server(current: &[String], name: &str, on: bool) -> Vec<String> {
    let mut chosen = current.to_vec();
    match chosen.iter().position(|n| n == name) {
        Some(index) if !on => {
            chosen.remove(index);
        }
        None if on => chosen.push(name.to_owned()),
        _ => {}
    }
    chosen
}

#[cfg(test)]
mod profile_helpers_tests {
    use super::*;
    use clarp_engine::Change;

    #[test]
    fn is_profile_session_rejects_empty_and_pair_rooms() {
        assert!(is_profile_session("rachel-123"));
        assert!(!is_profile_session(""));
        assert!(!is_profile_session("pair:rachel:mike"));
    }

    #[test]
    fn changes_affect_profile_filters_streaming_noise() {
        assert!(!changes_affect_profile(&[Change::Live("a".into())]));
        assert!(changes_affect_profile(&[Change::Profile]));
        assert!(changes_affect_profile(&[Change::NotificationSettings]));
        assert!(changes_affect_profile(&[Change::AgentMutated("a".into())]));
    }

    #[test]
    fn resolve_effort_after_model_switch_clears_unsupported_or_default() {
        let options = vec!["".into(), "low".into(), "high".into()];
        assert_eq!(resolve_effort_after_model_switch(&options, "high"), "high");
        assert_eq!(resolve_effort_after_model_switch(&options, "max"), "");
        assert_eq!(resolve_effort_after_model_switch(&options, ""), "");
    }

    #[test]
    fn notify_event_override_maps_three_way_dropdown() {
        assert_eq!(notify_event_override(0), None);
        assert_eq!(notify_event_override(1), Some(true));
        assert_eq!(notify_event_override(2), Some(false));
        assert_eq!(notify_event_override(-1), None);
    }

    #[test]
    fn toggle_mcp_server_adds_and_removes_idempotently() {
        let base = vec!["git".to_owned()];
        assert_eq!(toggle_mcp_server(&base, "sql", true), vec!["git", "sql"]);
        assert_eq!(toggle_mcp_server(&base, "git", true), vec!["git"]);
        assert_eq!(toggle_mcp_server(&base, "git", false), Vec::<String>::new());
        assert_eq!(toggle_mcp_server(&base, "absent", false), vec!["git"]);
    }
}
