//! The agent overview (AgentOverview.qml): a card per agent with its
//! actions, archived agents to restore and idle contacts to start.

use std::cell::Cell;
use std::rc::Rc;

use clarp_engine::Change;
use serde_json::Value;
use slint::{ComponentHandle, ModelRc, SharedString, VecModel};

use crate::{App, AppWindow, OverviewArchived, OverviewBridge, OverviewCard, OverviewContact, OverviewSchedule, commands, pump_now};

const INITIAL_CARD_LIMIT: usize = 40;
const ARCHIVED_LIMIT: usize = 50;

thread_local! {
    static CARD_LIMIT: Cell<usize> = const { Cell::new(INITIAL_CARD_LIMIT) };
}

fn text(value: &Value, key: &str) -> String {
    value.get(key).and_then(Value::as_str).unwrap_or_default().to_owned()
}

/// Opens the overview (Ctrl+Shift+O, the rail's button, the switcher).
pub fn open(app: &Rc<App>, window: &AppWindow) {
    CARD_LIMIT.with(|l| l.set(INITIAL_CARD_LIMIT));
    let bridge = window.global::<OverviewBridge>();
    bridge.set_menu("".into());
    bridge.set_confirm_release("".into());
    bridge.set_query("".into());
    app.engine.borrow_mut().load_archived_agents();
    crate::profile_view::show(app, window, "overview");
    fill(app, window);
}

pub fn refresh(app: &App, window: &AppWindow, changes: &[Change], reduced: bool) {
    let bridge = window.global::<OverviewBridge>();
    if bridge.get_reduced_motion() != reduced {
        bridge.set_reduced_motion(reduced);
    }
    if *app.overlay.borrow() != "overview" {
        crate::model_sync::clear_model_rc(&bridge.get_cards(), |m| bridge.set_cards(m));
        crate::model_sync::clear_model_rc(&bridge.get_archived(), |m| bridge.set_archived(m));
        crate::model_sync::clear_model_rc(&bridge.get_contacts(), |m| bridge.set_contacts(m));
        return;
    }
    let relevant = changes.iter().any(|c| {
        matches!(c, Change::Roster | Change::Archive | Change::Selection | Change::Launch | Change::Avatars | Change::AgentMutated(_) | Change::Connection | Change::Updates)
    });
    if relevant {
        fill(app, window);
    }
}

fn fill(app: &App, window: &AppWindow) {
    let bridge = window.global::<OverviewBridge>();
    let needle = bridge.get_query().trim().to_ascii_lowercase();
    let rows = app.engine.borrow().roster().rows();
    let story_rings = app.engine.borrow().story_ring_map();
    let total_active = rows.len();
    let selected = app.engine.borrow().selected_session().to_owned();
    let card = crate::avatar_view::sizes(app).card;
    let limit = CARD_LIMIT.with(Cell::get);
    let matching: Vec<_> = rows
        .iter()
        .filter(|row| {
            needle.is_empty()
                || row.name.to_ascii_lowercase().contains(&needle)
                || row.session.to_ascii_lowercase().contains(&needle)
                || row.backend.to_ascii_lowercase().contains(&needle)
                || row.model.to_ascii_lowercase().contains(&needle)
        })
        .collect();
    let total_matching = matching.len();
    let shown_count = total_matching.min(limit);
    let cards: Vec<OverviewCard> = matching
        .into_iter()
        .take(shown_count)
        .map(|row| {
            let schedules: Vec<OverviewSchedule> = row
                .schedules
                .iter()
                .map(|s| OverviewSchedule {
                    id: text(s, "schedule_id").into(),
                    // i18n: agent profile and overview, a scheduled task without a name (noun)
                    title: format!("{}  ·  {}", if text(s, "name").is_empty() { clarp_core::tr!("Scheduled task") } else { text(s, "name") }, text(s, "cron_expression")).into(),
                    prompt: text(s, "prompt").into(),
                    on: s.get("enabled").and_then(Value::as_bool).unwrap_or(false),
                })
                .collect();
            let preview = [row.preview(), row.status_text.clone(), row.state.clone()].into_iter().find(|t| !t.is_empty()).unwrap_or_default();
            OverviewCard {
                session: row.session.as_str().into(),
                name: row.name.as_str().into(),
                initial: crate::view::initial(&row.name),
                symbol: row.avatar_symbol.as_str().into(),
                portrait: crate::avatar_view::portrait(app, &row.session, card),
                preview: preview.into(),
                state: row.state.as_str().into(),
                backend: clarp_core::protocol::backend_name(&row.backend).into(),
                model: row.model.as_str().into(),
                folder: row.working_directory.as_str().into(),
                queued: crate::view::queued_shown(&row.session, row.queue_count),
                queue_paused: row.queue_paused,
                context: match row.context_tokens {
                    // Unknown usage draws no gauge (#403), not an empty one.
                    Some(tokens) if row.context_window > 0 => tokens as f32 / row.context_window as f32,
                    _ => -1.0,
                },
                busy: row.busy,
                muted: row.muted,
                heartbeat: row.heartbeat_enabled,
                selected: row.session == selected,
                story_unseen: story_rings.get(&row.session).is_some_and(|r| r.has_unseen()),
                story_seen: story_rings.get(&row.session).is_some_and(|r| r.has_seen_only()),
                schedules: ModelRc::new(VecModel::from(schedules)),
            }
        })
        .collect();
    let total_count = if needle.is_empty() { total_active as i32 } else { total_matching as i32 };
    if bridge.get_total_count() != total_count {
        bridge.set_total_count(total_count);
    }
    let has_more = total_matching > shown_count;
    if bridge.get_has_more() != has_more {
        bridge.set_has_more(has_more);
    }
    crate::model_sync::sync_model_rc_with(
        &bridge.get_cards(),
        cards,
        |old, new| {
            if old.session == new.session {
                crate::model_sync::reuse_nested_model_rc(&old.schedules, &mut new.schedules)
            } else {
                false
            }
        },
        |m| bridge.set_cards(m),
    );
    let engine = app.engine.borrow();
    let archived: Vec<OverviewArchived> = engine
        .archived()
        .rows()
        .iter()
        .filter(|row| {
            needle.is_empty()
                || row.name.to_ascii_lowercase().contains(&needle)
                || row.session.to_ascii_lowercase().contains(&needle)
        })
        .take(ARCHIVED_LIMIT)
        .map(|row| OverviewArchived {
            session: row.session.as_str().into(),
            name: row.name.as_str().into(),
            preview: {
                let last = row.preview();
                if !last.is_empty() && last != row.name {
                    last.into()
                } else if row.session != row.name {
                    row.session.as_str().into()
                } else {
                    SharedString::new()
                }
            },
        })
        .collect();
    crate::model_sync::sync_model_rc(&bridge.get_archived(), archived, |m| bridge.set_archived(m));
    let starting = engine.starting_contact();
    let detail = format!("{} · {}", engine.quick_start_backend(), engine.last_working_directory());
    let contacts: Vec<OverviewContact> = engine
        .matching_contacts(&needle)
        .iter()
        .map(|c| {
            let name = text(c, "name");
            let symbol = text(c, "symbol");
            OverviewContact {
                initial: if symbol.is_empty() { crate::view::initial(&name) } else { symbol.into() },
                detail: detail.as_str().into(),
                starting: starting == name,
                name: name.into(),
            }
        })
        .collect();
    crate::model_sync::sync_model_rc(&bridge.get_contacts(), contacts, |m| bridge.set_contacts(m));
    let is_starting = !starting.is_empty();
    if bridge.get_starting() != is_starting {
        bridge.set_starting(is_starting);
    }
}

fn with_app(act: impl FnOnce(&Rc<App>, &AppWindow)) {
    if let (Some(app), Some(window)) = (crate::app(), crate::window()) {
        act(&app, &window);
        pump_now(&app);
        if *app.overlay.borrow() == "overview" {
            fill(&app, &window);
        }
    }
}

/// A card's row in the roster.
fn row(app: &App, session: &str) -> Option<clarp_core::roster::AgentRow> {
    app.engine.borrow().roster().present_session(session)
}

/// A menu entry ran: the menu closes (QML's Menu does on a trigger).
fn done_with_menu(window: &AppWindow) {
    window.global::<OverviewBridge>().set_menu("".into());
}

pub fn wire(window: &AppWindow) {
    let bridge = window.global::<OverviewBridge>();
    bridge.on_close(|| with_app(|app, window| crate::profile_view::close(app, window)));
    bridge.on_new_agent(|| {
        with_app(|app, window| {
            if !commands::run(app, window, "new") {
                eprintln!("clarp-slint: starting an agent is not available yet");
            }
        });
    });
    bridge.on_orchestrator(|| with_app(|app, window| crate::orchestrator_view::open(app, window)));
    bridge.on_open(|session| {
        with_app(|app, window| {
            app.engine.borrow_mut().select(&session);
            crate::profile_view::close(app, window);
        });
    });
    bridge.on_open_stories(|session| {
        with_app(|app, window| {
            crate::stories_view::open_for_session(app, window, &session);
        });
    });
    bridge.on_relaunch(|session| {
        with_app(|app, window| {
            done_with_menu(window);
            app.engine.borrow_mut().select(&session);
            if !commands::run(app, window, "relaunch-agent") {
                eprintln!("clarp-slint: relaunching is not available yet");
            }
        });
    });
    bridge.on_voice(|session| {
        with_app(|app, window| {
            done_with_menu(window);
            let name = app.engine.borrow().chat_name(&session);
            crate::voice_view::open(app, window, &session, &name);
        });
    });
    bridge.on_heartbeat(|session| {
        with_app(|app, window| {
            done_with_menu(window);
            if let Some(row) = row(app, &session) {
                app.engine.borrow_mut().set_agent_heartbeat(&session, !row.heartbeat_enabled);
            }
        });
    });
    bridge.on_push_alerts(|session| {
        with_app(|app, window| {
            done_with_menu(window);
            if let Some(row) = row(app, &session) {
                app.engine.borrow_mut().set_agent_push_muted(&session, !row.muted);
            }
        });
    });
    bridge.on_archive(|session| {
        with_app(|app, window| {
            done_with_menu(window);
            app.engine.borrow_mut().set_agent_archived(&session, true);
        });
    });
    // The first click asks, the second releases.
    bridge.on_release(|session| {
        with_app(|app, window| {
            let bridge = window.global::<OverviewBridge>();
            if bridge.get_confirm_release() == session {
                bridge.set_confirm_release(SharedString::new());
                done_with_menu(window);
                app.engine.borrow_mut().release_agent(&session);
            } else {
                bridge.set_confirm_release(session.clone());
            }
        });
    });
    bridge.on_restore(|session| with_app(|app, _| app.engine.borrow_mut().set_agent_archived(&session, false)));
    bridge.on_start(|name| {
        with_app(|app, window| {
            let backend = app.engine.borrow().quick_start_backend();
            if app.engine.borrow_mut().quick_start_contact(&name, &backend, "", "") {
                crate::profile_view::close(app, window);
                window.set_surface("chats".into());
            }
        });
    });
    bridge.on_schedule(|id, on| with_app(|app, _| app.engine.borrow_mut().set_schedule_enabled(&id, on)));
    bridge.on_search_edited(|_| {
        CARD_LIMIT.with(|l| l.set(INITIAL_CARD_LIMIT));
        if let (Some(app), Some(window)) = (crate::app(), crate::window()) {
            fill(&app, &window);
        }
    });
    bridge.on_show_more(|| {
        CARD_LIMIT.with(|l| l.set(l.get().saturating_add(60)));
        if let (Some(app), Some(window)) = (crate::app(), crate::window()) {
            fill(&app, &window);
        }
    });
}
