//! Triage of many chats: thin Slint/Engine adapter over [`clarp_presenter::triage`].

use std::collections::{HashMap, HashSet};

use clarp_core::roster::AgentRow;
use clarp_engine::Engine;
use serde_json::{Map, Value, json};

#[allow(unused_imports)]
pub use clarp_presenter::triage::{
    Kind, SCOPES, SETTING, Snooze, counts_from, holds, in_scope, kind, label, presets,
    snooze_entry, until_for,
};

use crate::App;

fn now_ms() -> i64 {
    chrono::Utc::now().timestamp_millis()
}

fn stored(engine: &Engine) -> Map<String, Value> {
    engine
        .settings()
        .get(SETTING)
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default()
}

pub fn snooze_of(engine: &Engine, row: &AgentRow) -> Option<Snooze> {
    snooze_for_message(engine, &row.session, &row.last_message)
}

pub fn snooze_for_message(engine: &Engine, session: &str, last_message: &str) -> Option<Snooze> {
    let map = engine.settings().get(SETTING)?.as_object()?;
    snooze_entry(map, session, last_message, now_ms())
}

pub fn active_snoozes(engine: &Engine, rows: &[AgentRow]) -> HashMap<String, String> {
    let Some(map) = engine
        .settings()
        .get(SETTING)
        .and_then(Value::as_object)
        .filter(|m| !m.is_empty())
    else {
        return HashMap::new();
    };
    let now = now_ms();
    rows.iter()
        .filter_map(|row| {
            snooze_entry(map, &row.session, &row.last_message, now)
                .map(|s| (row.session.clone(), label(&s)))
        })
        .collect()
}

pub fn pending(engine: &Engine) -> HashSet<String> {
    engine
        .attention_items()
        .iter()
        .filter_map(|item| item.get("session").and_then(Value::as_str))
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
        .collect()
}

pub fn open_row_menu(app: &App, window: &crate::AppWindow, session: &str) {
    use slint::ComponentHandle;
    if session.is_empty() || session.starts_with("pair:") {
        return;
    }
    let engine = app.engine.borrow();
    let Some(agent) = engine.roster().find(session) else {
        return;
    };
    let name = clarp_core::protocol::display_name(agent).to_owned();
    let snooze = snooze_for_message(&engine, &agent.session, &agent.last_message);
    let title = match &snooze {
        // i18n: chat row right-click menu header when already snoozed; {0} is the agent's name, {1} is when the snooze ends
        Some(s) => clarp_core::tr!("{0}: snoozed until {1}", name, label(s)),
        // i18n: chat row right-click menu header; {} is the agent's name
        None => clarp_core::tr!("Snooze {}", name),
    };
    let choices: Vec<crate::RowChoice> = presets(snooze.is_some())
        .into_iter()
        .map(|(value, label)| crate::RowChoice {
            value: value.into(),
            label: label.into(),
        })
        .collect();
    let menu = window.global::<crate::RowMenu>();
    menu.set_title(title.into());
    menu.set_choices(slint::ModelRc::new(slint::VecModel::from(choices)));
    menu.set_session(session.into());
}

pub fn wire(window: &crate::AppWindow) {
    use slint::ComponentHandle;
    let menu = window.global::<crate::RowMenu>();
    menu.on_opened(|session| {
        if let (Some(app), Some(window)) = (crate::app(), crate::window()) {
            open_row_menu(&app, &window, &session);
        }
    });
    menu.on_pick(|session, how| {
        if let (Some(app), Some(window)) = (crate::app(), crate::window()) {
            window
                .global::<crate::RowMenu>()
                .set_session(slint::SharedString::new());
            set(&app, &session, &how);
            crate::pump_now(&app);
        }
    });
}

pub fn set(app: &App, session: &str, how: &str) {
    if session.is_empty() || session.starts_with("pair:") {
        return;
    }
    {
        let mut engine = app.engine.borrow_mut();
        let message = engine
            .roster()
            .find(session)
            .map(|a| a.last_message.clone())
            .unwrap_or_default();
        let mut map = stored(&engine);
        if how == "wake" {
            map.remove(session);
        } else {
            map.insert(
                session.to_owned(),
                json!({"until": until_for(how), "message": message}),
            );
        }
        engine.settings_mut().set(SETTING, Value::Object(map));
    }
    app.refresh(&[clarp_engine::Change::Roster]);
}

pub fn attention_queue(engine: &Engine) -> Vec<String> {
    engine
        .attention_queue()
        .into_iter()
        .filter(|session| !is_snoozed(engine, session))
        .collect()
}

pub fn is_snoozed(engine: &Engine, session: &str) -> bool {
    engine
        .roster()
        .find(session)
        .is_some_and(|agent| snooze_for_message(engine, &agent.session, &agent.last_message).is_some())
}

pub fn tick(app: &App) {
    let due = {
        let Ok(engine) = app.engine.try_borrow() else {
            return;
        };
        let Some(map) = engine
            .settings()
            .get(SETTING)
            .and_then(Value::as_object)
            .filter(|m| !m.is_empty())
        else {
            return;
        };
        let roster = engine.roster();
        let now = now_ms();
        map.iter()
            .filter(|(session, entry)| {
                let snooze = Snooze {
                    until: entry.get("until").and_then(Value::as_i64).unwrap_or(0),
                    message: entry
                        .get("message")
                        .and_then(Value::as_str)
                        .unwrap_or_default()
                        .to_owned(),
                };
                match roster.find(session) {
                    Some(agent) => !holds(&snooze, &agent.last_message, now),
                    None => snooze.until > 0 && now >= snooze.until,
                }
            })
            .map(|(session, _)| session.clone())
            .collect::<Vec<_>>()
    };
    if due.is_empty() {
        return;
    }
    if let Ok(mut engine) = app.engine.try_borrow_mut() {
        let mut map = stored(&engine);
        for session in &due {
            map.remove(session);
        }
        engine.settings_mut().set(SETTING, Value::Object(map));
    } else {
        return;
    }
    app.refresh(&[clarp_engine::Change::Roster]);
}

pub fn counts(engine: &Engine) -> (i32, i32, i32) {
    let rows = engine.roster().sidebar_rows();
    let pending = pending(engine);
    let snoozes = active_snoozes(engine, &rows);
    counts_from(&rows, &pending, &snoozes)
}
