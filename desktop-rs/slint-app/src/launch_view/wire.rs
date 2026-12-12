//! Bridge callback wiring for the New Session Hub and Launch dialogs.

use clarp_presenter::launch as presenter;
use slint::ComponentHandle;

use super::*;
use crate::{AppWindow, LaunchHub, StartAgent};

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
                let offset = i32::from(s.backend != clarp_core::catalog::GATEWAY);
                s.model = if index < offset {
                    String::new()
                } else {
                    models.get((index - offset) as usize)
                        .map(|choice| choice.0.clone()).unwrap_or_default()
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
                let offset = i32::from(s.backend != clarp_core::catalog::GATEWAY);
                s.effort = if index < offset {
                    String::new()
                } else {
                    efforts.get((index - offset) as usize)
                        .map(|choice| choice.0.clone()).unwrap_or_default()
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
        with_window(|app, _| {
            // A suggestion is an editable draft, even when connected. Recheck
            // the draft here in case a keystroke beat the next UI refresh.
            if !instant(|s| s.open && !s.submitting) || !app.active_draft().is_empty() {
                return;
            }
            let pane = app.active_id();
            if !pane.is_empty() {
                app.set_draft_at(&pane, &prompt, prompt.len());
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
