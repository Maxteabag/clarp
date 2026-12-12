//! Bridge callback wiring for the Agent Profile overlay.

use std::rc::Rc;

use clarp_presenter::profile::{self as presenter, name_of, text_value};
use serde_json::Value;
use slint::ComponentHandle;

use super::{STATE, close, fill, open, open_file_url, session};
use crate::{App, AppWindow, ProfileBridge, commands, pump_now};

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
            let Some(chosen) = STATE
                .with(|s| s.borrow().model_ids.get(index as usize).cloned()) else { return };
            if app.engine.borrow().uses_tiers(session, &backend) {
                app.engine.borrow_mut().set_agent_llm(session, &chosen, "");
                return;
            }
            let options: Vec<String> = app
                .engine
                .borrow()
                .efforts_for_model(&backend, &chosen)
                .iter()
                .map(|e| text_value(e, "id"))
                .collect();
            let current = detail(app, session, "effort")
                .as_str()
                .unwrap_or_default()
                .to_owned();
            let effort = presenter::resolve_effort_after_model_switch(&options, &current);
            app.engine.borrow_mut().set_agent_llm(session, &chosen, &effort);
        });
    });
    bridge.on_set_effort(|index| {
        with_session(|app, _, session| {
            let model = detail(app, session, "model")
                .as_str()
                .unwrap_or_default()
                .to_owned();
            let Some(effort) = STATE
                .with(|s| s.borrow().effort_ids.get(index as usize).cloned()) else { return };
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
            let choice = presenter::notify_event_override(index);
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
            let current: Vec<String> = detail(app, session, "mcp_servers")
                .as_array()
                .into_iter()
                .flatten()
                .map(name_of)
                .collect();
            let chosen = presenter::toggle_mcp_server(&current, &name, on);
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
