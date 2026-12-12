//! Window and feature-bridge callback wiring (`AppWindow`, `ScrollBook`,
//! `DialogsBridge`, `KeymapBridge`, `ConnectionBridge`, `ReportBridge`,
//! `ProcessesBridge`, and feature views).

use std::rc::Rc;

use clarp_engine::Change;
use slint::{ComponentHandle, SharedString};

use crate::view::open_link;
use crate::{
    App, AppWindow, ConnectionBridge, DialogsBridge, KeymapBridge, Motion, ProcessesBridge,
    ReportBridge, ScrollBook, SendChoice, agent_dialogs_view, artifact_panel,
    artifacts_library_view, artifacts_view, block_view, chat_menu, commands, dashboards_view,
    find_view, font_view, form_view, host_down_view, intentions_view, keymap, keymap_view,
    launch_view, link_hints, look, mention_view, motion, orchestrator_view, org_view, panes,
    platform, playback, processes_view, profile_view, publications_view, quick_summon,
    scroll_journal, select_text, settings_view, skills_inspector_view, stories_view, table_fit,
    teams_view, triage, updates_view, view, voice_view,
};

use super::events::{pump_now, with_window};

/// Wires every window callback, Slint global bridge, and feature view onto `window`.
pub(crate) fn wire_window(state: &Rc<App>, window: &AppWindow) {
    look::wire(state, window);
    mention_view::sync_policy_badge(state, window);
    scroll_journal::sync_dashcam_prop();

    wire_sidebar(window);
    wire_workspace_and_composer(window);
    wire_scroll_and_focus(window);
    wire_settings_and_switcher(window);
    wire_bridges(window);
    wire_feature_views(state, window);
}

fn wire_sidebar(window: &AppWindow) {
    window.on_fold_toggled(|session| with_window(|app, _| app.fold(&session, None)));
    window.on_done_helpers_toggled(|parent| {
        with_window(|app, _| {
            if app.sidebar.borrow_mut().toggle_done_helpers(&parent) {
                app.refresh(&[Change::Roster]);
            }
        })
    });
    window.on_archive_toggled(|open| {
        with_window(|app, _| {
            app.engine.borrow_mut().set_archived_open(open);
            pump_now(app);
        })
    });
    window.on_restore_agent(|session| {
        with_window(|app, _| {
            app.engine.borrow_mut().set_agent_archived(&session, false);
            pump_now(app);
        })
    });
    window.on_sidebar_row_index(|session, kind| {
        let Some(window) = crate::window() else {
            return -1;
        };
        crate::explorer_nav::row_index(&window, &session, &kind)
    });
    window.on_chat_chosen(|session| {
        crate::explorer_nav::cancel_preview();
        if let Some(app) = crate::app() {
            if let Some(window) = crate::window() {
                if launch_view::is_instant_open() {
                    launch_view::close_instant(&app, &window);
                }
                if window.get_surface() != "chats" {
                    window.set_surface("chats".into());
                    updates_view::clear_if_hidden(&window);
                    artifacts_library_view::clear_if_hidden(&window);
                    teams_view::clear_if_hidden(&window);
                    intentions_view::clear_if_hidden(&window);
                    dashboards_view::clear_if_hidden(&window);
                    org_view::clear_if_hidden(&window);
                }
            }
            app.engine.borrow_mut().select(&session);
            pump_now(&app);
        }
    });
    window.on_story_opened(|session| {
        with_window(|app, window| stories_view::open_for_session(app, window, &session))
    });
    window.on_filter_changed(|| {
        if let Some(app) = crate::app() {
            // A search or scope the reader chose shows its own order, even
            // while the list is held.
            let frozen = app.list_frozen.replace(false);
            app.refresh(&[Change::Roster]);
            app.list_frozen.set(frozen);
        }
    });
    // Under the pointer or the keyboard the order holds; once both have
    // left, the list catches up in one update.
    window.on_list_held(|held| {
        if let Some(app) = crate::app() {
            app.list_frozen.set(held);
            if !held {
                crate::explorer_nav::cancel_preview();
                app.refresh(&[Change::Roster]);
            }
        }
    });
}

fn wire_workspace_and_composer(window: &AppWindow) {
    // The pane learns the sent message's row (its send animation flies to
    // it); "" when nothing was sent or it went to another agent's chat.
    window.on_send(|pane, text, queue| {
        scroll_journal::input(&pane);
        let Some(app) = crate::app() else {
            return SharedString::new();
        };
        let session = app.session_of(&pane);
        let route = mention_view::route(
            &mention_view::candidates(&app.engine.borrow()),
            &session,
            &text,
        );
        let target = route
            .as_ref()
            .map_or(session.as_str(), |c| c.session.as_str())
            .to_owned();
        let once = crate::window()
            .map(|w| w.global::<SendChoice>().get_once().to_string())
            .unwrap_or_default();
        let mode = clarp_core::send_while_working::Mode::from_wire(&once);
        let dispatch_text = crate::window()
            .map_or_else(|| text.to_string(), |w| mention_view::apply_mode_prefix(&w, &text));
        let sent = app
            .engine
            .borrow_mut()
            .send_composer_with_mode(&session, &target, &dispatch_text, queue, mode);
        let mut row = SharedString::new();
        if sent {
            app.replace_draft(&session, "", None);
            if target != session {
                app.engine.borrow_mut().select(&target);
            } else {
                let unsent = {
                    let engine = app.engine.borrow();
                    engine.conversation(&session).and_then(|c| {
                        c.rows()
                            .iter()
                            .rev()
                            .find(|m| m.pending && m.role == "user")
                            .map(|m| m.id.clone())
                    })
                };
                row = unsent.unwrap_or_default().into();
                #[cfg(feature = "e2e")]
                if crate::e2e::lose_send_row() {
                    row = format!("{row}:not-drawn").into();
                }
                app.scroll_after_send(&pane);
            }
        }
        pump_now(&app);
        row
    });
    playback::install(window);
    mention_view::wire(window);
    window.on_draft_edited(|pane, text| {
        scroll_journal::input(&pane);
        if let Some(app) = crate::app() {
            app.draft_edited(&pane, &text);
        }
    });
    window.on_remove_attachment(|pane, id| {
        scroll_journal::input(&pane);
        if let Some(app) = crate::app() {
            let session = app.session_of(&pane);
            app.engine.borrow_mut().remove_attachment(&session, &id);
            pump_now(&app);
        }
    });
    window.on_attach(|pane| {
        if let Some(app) = crate::app() {
            view::choose_attachment(app.session_of(&pane));
        }
    });
    window.on_stop(|pane| {
        if let (Some(app), Some(window)) = (crate::app(), crate::window()) {
            let session = app.session_of(&pane);
            if session == app.engine.borrow().selected_session() {
                commands::run(&app, &window, "stop-agent");
                commands::show_hints(&app, &window);
            } else {
                app.stop_session(&session);
            }
        }
    });
    window.on_pane_activated(|pane| {
        if let Some(app) = crate::app() {
            let active = app.engine.borrow().panes().active_pane_id().to_owned();
            if active != pane.as_str() {
                app.engine.borrow_mut().with_panes(|p| p.focus_pane(&pane));
                pump_now(&app);
            }
        }
    });
    window.on_copy_message(|pane, id| {
        with_window(|app, _| {
            let text = select_text::message_text(app, &pane, &id);
            match text.map(|text| platform::clipboard::copy(&text)) {
                Some(Ok(())) => {}
                // i18n: error banner: the clipboard did not take the text; {} is the reason
                Some(Err(error)) => app
                    .engine
                    .borrow_mut()
                    // i18n: Desktop clipboard, error on copying a chat message, the value describes the system failure
                    .report_error(&clarp_core::tr!("Could not copy: {}", error)),
                None => eprintln!("clarp-slint: no message {id} to copy"),
            }
        })
    });
    window.on_select_message(|pane, id| {
        with_window(|app, window| select_text::open_message(app, window, &pane, &id))
    });
    window.on_paste_image(|pane| {
        scroll_journal::input(&pane);
        let Some(app) = crate::app() else { return false };
        let session = app.session_of(&pane);
        let pasted = platform::clipboard::paste_image(&mut app.engine.borrow_mut(), &session);
        if pasted {
            pump_now(&app);
        }
        pasted
    });
    window.on_silence(|| {
        platform::audio::with(platform::audio::Audio::silence);
    });
    window.on_cancel_transcription(|pane| {
        with_window(|app, _| {
            let session = app.session_of(&pane);
            platform::audio::with(|audio| audio.cancel_transcriptions_for_session(&session));
        })
    });
    window.on_switch_workspace(|id| {
        if let Some(app) = crate::app() {
            app.engine
                .borrow_mut()
                .with_panes(|p| p.switch_workspace(&id));
            pump_now(&app);
        }
    });
    window.on_create_workspace(|| {
        if let Some(app) = crate::app() {
            let count = app.engine.borrow().panes().workspaces().len();
            // i18n: name of a new workspace (a set of panes); {} is its number
            let name = clarp_core::tr!("Workspace {}", count + 1);
            app.engine
                .borrow_mut()
                .with_panes(|p| p.create_workspace(&name));
            pump_now(&app);
        }
    });
    window.on_save_layout_instead(|| {
        with_window(|app, window| {
            commands::run(app, window, "keep-layout");
        })
    });
    window.on_dismiss_save_warning(|| {
        with_window(|app, window| {
            commands::run(app, window, "dismiss-layout-warning");
        })
    });
    window.on_resize_split(|id, ratio| {
        scroll_journal::input_all();
        if let Some(app) = crate::app() {
            app.engine
                .borrow_mut()
                .with_panes(|p| p.set_split_ratio(&id, f64::from(ratio)));
            pump_now(&app);
        }
    });
    window.on_balance(|| {
        if let Some(app) = crate::app() {
            app.engine.borrow_mut().with_panes(|p| p.equalize());
            pump_now(&app);
        }
    });
    window.on_toggle_muted(|| {
        if let Some(app) = crate::app() {
            let muted = app.engine.borrow().muted();
            app.engine.borrow_mut().set_muted(!muted);
            pump_now(&app);
        }
    });
    window.on_link_clicked(|url| open_link(&url));
    window.on_load_older(|pane| {
        if let Some(app) = crate::app() {
            let session = app.session_of(&pane);
            app.engine.borrow_mut().load_older(&session);
            pump_now(&app);
        }
    });
    window.on_toggle_activity(|_pane, id, group| {
        if let Some(app) = crate::app() {
            if group.is_empty() {
                let id = id.to_string();
                let mut expanded = app.expanded.borrow_mut();
                if !expanded.remove(&id) {
                    expanded.insert(id);
                }
            } else {
                app.engine.borrow_mut().toggle_group(&group);
            }
            pump_now(&app);
        }
    });
    window.on_dismiss_error(|| {
        with_window(|app, window| {
            commands::run(app, window, "dismiss-error");
        })
    });
}

fn wire_scroll_and_focus(window: &AppWindow) {
    let book = window.global::<ScrollBook>();
    book.on_measured(|pane, batch, id, height, width| {
        if let Some(app) = crate::app() {
            app.row_measured(&pane, batch, &id, height, width);
        }
    });
    book.on_shown(|pane, id, height, width| {
        if let Some(app) = crate::app() {
            app.row_shown(&pane, &id, height, width);
        }
    });
    book.on_relayout(|pane| {
        scroll_journal::event(&pane, "resize");
        if let Some(app) = crate::app() {
            app.relayout(&pane);
        }
    });
    book.on_row_at(|pane, y| crate::app().map_or(0, |app| app.row_at(&pane, y)));
    window.global::<Motion>().on_held_changed(motion::on_held_changed);
    book.on_frame(
        |pane,
         top,
         top_index,
         offset,
         content,
         viewport,
         follow,
         reading,
         rows,
         top_y,
         top_h,
         bottom,
         bottom_y,
         bottom_h| {
            artifacts_view::wake_tracking();
            scroll_journal::view(&pane, offset, content, viewport);
            if !scroll_journal::on() {
                return;
            }
            if reading {
                scroll_journal::event(&pane, "reader");
            }
            let bottom_trailing = crate::app().is_some_and(|app| app.row_trailing(&pane, &bottom));
            let shot = scroll_journal::Shot {
                offset,
                content,
                viewport,
                top: top.into(),
                top_index,
                follow,
                rows,
                top_y,
                top_h,
                bottom: bottom.into(),
                bottom_y,
                bottom_h,
                bottom_trailing,
            };
            scroll_journal::shot(&pane, shot);
        },
    );
    window.on_scroll_journal(
        |pane, cause, old, new, old_place, new_place, content, viewport, at_end, follow, rows| {
            if cause == "reader" {
                motion::note_scroll();
            }
            if cause == "follow-stop" {
                let pane = pane.to_string();
                slint::Timer::single_shot(std::time::Duration::ZERO, move || {
                    if let Some(app) = crate::app() {
                        app.news_below(&pane);
                    }
                });
            }
            scroll_journal::record(scroll_journal::Move {
                pane: pane.into(),
                cause: cause.into(),
                old,
                new,
                old_place,
                new_place,
                content,
                viewport,
                at_end,
                follow,
                rows,
            });
        },
    );
    window.on_pane_reported(|pane, follows, at_end, offset, transcript, composer, top| {
        if let (Some(app), Some(window)) = (crate::app(), crate::window()) {
            let report = panes::Report {
                follows,
                at_end,
                offset,
                transcript_focused: transcript,
                composer_focused: composer,
                top,
            };
            let changed = app.reported(&pane, report);
            let cancelled = link_hints::active()
                && link_hints::reported(&window, &pane, offset, &app.active_id());
            if changed || cancelled || !app.artifact_cursor.borrow().is_empty() {
                if !app.artifact_cursor.borrow().is_empty() {
                    artifacts_view::sync_clock(&app);
                }
                commands::show_hints(&app, &window);
            }
        }
    });
    window.on_focus_moved(|| {
        if let (Some(app), Some(window)) = (crate::app(), crate::window()) {
            commands::show_hints(&app, &window);
        }
    });
    window.on_shortcut(|text, control, alt, shift, meta, repeat| {
        if quick_summon::intercept_shortcut(&text, control, alt, shift, meta, repeat) {
            return true;
        }
        commands::shortcut(&text, control, alt, shift, meta, repeat)
    });
    window.on_key_released(|text, control, alt, shift, meta| {
        commands::key_released(&text, control, alt, shift, meta)
    });
}

fn wire_settings_and_switcher(window: &AppWindow) {
    window.on_setting_changed(|id, delta| {
        if let (Some(app), Some(window)) = (crate::app(), crate::window()) {
            settings_view::change(&app, &window, &id, delta);
        }
    });
    window.on_settings_searched(|text| {
        if let (Some(app), Some(window)) = (crate::app(), crate::window()) {
            settings_view::searched(&app, &window, &text);
        }
    });
    window.on_settings_scope_chosen(|scope| {
        if let (Some(app), Some(window)) = (crate::app(), crate::window()) {
            settings_view::scope_chosen(&app, &window, &scope);
        }
    });
    window.on_settings_category_chosen(|cat| {
        if let (Some(app), Some(window)) = (crate::app(), crate::window()) {
            settings_view::category_chosen(&app, &window, &cat);
        }
    });
    window.on_setting_reset(|id, section| {
        with_window(|app, window| settings_view::reset(app, window, &id, section))
    });
    window.on_surface_chosen(|surface| {
        if let (Some(app), Some(window)) = (crate::app(), crate::window())
            && !commands::run(&app, &window, &surface)
        {
            eprintln!("clarp-slint: the {surface} surface is not available yet");
        }
    });
    window.on_run_command(|action| {
        if let (Some(app), Some(window)) = (crate::app(), crate::window())
            && !commands::run(&app, &window, &action)
        {
            eprintln!("clarp-slint: {action} is not available yet");
        }
    });
    window.on_overlay_closed(|| with_window(|app, window| commands::close_overlay(app, window)));
    window.on_open_switcher(|| {
        if let (Some(app), Some(window)) = (crate::app(), crate::window()) {
            commands::open_switcher(&app, &window);
        }
    });
    window.on_switcher_edited(|text| {
        if let (Some(app), Some(window)) = (crate::app(), crate::window()) {
            let next = text.to_string();
            {
                let mut state = app.switcher.borrow_mut();
                if state.query != next {
                    state.query = next;
                    state.selected.clear();
                }
            }
            commands::refresh_switcher(&app, &window);
        }
    });
    window.on_switcher_moved(|index| {
        if let (Some(app), Some(window)) = (crate::app(), crate::window()) {
            commands::switcher_moved(&app, &window, index);
        }
    });
    window.on_switcher_chosen(|index| {
        if let (Some(app), Some(window)) = (crate::app(), crate::window()) {
            commands::switcher_chosen(&app, &window, index);
        }
    });
    window.on_switcher_tab_chosen(|tab| {
        with_window(|app, window| commands::switcher_tab(app, window, tab.max(0) as usize))
    });
    window.on_switcher_adjusted(|index, delta| {
        with_window(|app, window| commands::switcher_adjusted(app, window, index, delta))
    });
    window.on_switcher_dismissed(|| {
        if let (Some(app), Some(window)) = (crate::app(), crate::window()) {
            commands::close_switcher(&app, &window, None);
        }
    });
}

fn wire_bridges(window: &AppWindow) {
    let dialogs = window.global::<DialogsBridge>();
    dialogs.on_select_copy_all(|| {
        with_window(|app, window| {
            let body = window.global::<DialogsBridge>().get_select_body();
            if let Err(error) = platform::clipboard::copy(&body) {
                // i18n: error banner: the clipboard did not take the text; {} is the reason
                app.engine
                    .borrow_mut()
                    // i18n: Desktop clipboard, error when the clipboard operation fails, the value is diagnostic text
                    .report_error(&clarp_core::tr!("Could not copy: {}", error));
            }
        })
    });

    let km = window.global::<KeymapBridge>();
    km.on_clicked(|action| with_window(|app, window| keymap_view::clicked(app, window, &action)));
    km.on_rebind(|action| with_window(|app, window| keymap_view::rebind(app, window, &action)));
    km.on_context_step(|delta| {
        with_window(|app, window| keymap_view::step_context(app, window, delta))
    });
    km.on_filter_edited(|text| {
        with_window(|app, window| keymap_view::set_filter(app, window, &text))
    });
    km.on_import_profile(|text| {
        with_window(|app, window| commands::keymap_import(app, window, &text))
    });
    km.on_export_profile(|| with_window(|app, window| commands::keymap_export(app, window)));
    km.on_reset(|| {
        with_window(|app, window| {
            commands::keymap_import(app, window, &keymap::export(&keymap::Overrides::new()))
        })
    });

    let conn = window.global::<ConnectionBridge>();
    conn.on_repair_peer(|original, url, secret, pairing| {
        with_window(|app, _| {
            app.engine
                .borrow_mut()
                .repair_peer(&original, &url, &secret, pairing);
            pump_now(app);
        })
    });
    conn.on_switch_content(|url| {
        with_window(|app, window| {
            app.engine.borrow_mut().switch_to_host_content(&url);
            commands::close_overlay(app, window);
            pump_now(app);
        })
    });
    conn.on_connect_host(|url, token| {
        with_window(|app, _| {
            if !app.engine.borrow().connected() && app.engine.borrow().roster().agents().is_empty() {
                app.auto_connection_page.set(true);
            }
            app.engine.borrow_mut().connect_to_server(&url, &token);
            pump_now(app);
        })
    });
    conn.on_pair_host(|url, code| {
        with_window(|app, _| {
            if !app.engine.borrow().connected() && app.engine.borrow().roster().agents().is_empty() {
                app.auto_connection_page.set(true);
            }
            app.engine.borrow_mut().pair_device(&url, &code);
            pump_now(app);
        })
    });
    conn.on_forget_host(|| {
        with_window(|app, window| {
            if !window.get_repair_target().is_empty() || window.get_choosing_host() {
                return;
            }
            app.engine.borrow_mut().forget_credential();
            pump_now(app);
        })
    });
    conn.on_remove_saved_host(|url| {
        with_window(|app, _| {
            app.engine.borrow_mut().forget_saved_host(&url);
            pump_now(app);
        })
    });
    conn.on_add_managed_host(|domain| {
        with_window(|app, window| {
            org_view::add_managed_host_from_connection(app, window, &domain);
        })
    });

    let report = window.global::<ReportBridge>();
    report.on_open_link(updates_view::open_report_link);
    report.on_open_browser(|| {
        with_window(|app, window| {
            artifacts_view::open_in_browser_here(app, window);
        })
    });
    report.on_image_view_moved(|delta| {
        with_window(|app, window| artifacts_view::image_view_moved(app, window, delta))
    });

    let procs = window.global::<ProcessesBridge>();
    procs.on_show(|session, x, y| {
        with_window(|app, window| processes_view::open_at(app, window, &session, x, y))
    });
    procs.on_helper_opened(|session| {
        with_window(|app, window| processes_view::open_helper(app, window, &session))
    });
    procs.on_job_opened(|id| {
        with_window(|app, window| processes_view::open_output(app, window, &id))
    });
    procs.on_stop_asked(|kind, id| {
        with_window(|app, window| processes_view::ask_stop_row(app, window, &kind, &id))
    });
    procs.on_answered(|stop| {
        with_window(|app, window| {
            processes_view::answer(app, window, stop);
            pump_now(app);
        })
    });
}

fn wire_feature_views(state: &Rc<App>, window: &AppWindow) {
    updates_view::wire(window);
    artifacts_library_view::wire(window);
    teams_view::wire(window);
    artifacts_view::bind(window);
    artifact_panel::bind(window);
    block_view::bind(window);
    form_view::bind(window);
    profile_view::wire(window);
    publications_view::wire(window);
    intentions_view::wire(window);
    dashboards_view::wire(window);
    org_view::wire(window);
    chat_menu::wire(window);
    triage::wire(window);
    table_fit::wire(window);
    find_view::wire(window);
    stories_view::wire(window);
    voice_view::wire(window);
    font_view::wire(window);
    orchestrator_view::wire(window);
    host_down_view::wire(window);
    commands::refresh_keys(state, window);
    launch_view::wire(window);
    agent_dialogs_view::wire(window);
    quick_summon::wire(window);
    skills_inspector_view::wire(window);
}
