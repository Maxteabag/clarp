//! Main UI refresh orchestrator, startup milestones, and memory trimming.

use clarp_core::modules::ClarpModule;
use clarp_engine::Change;
use clarp_presenter::refresh::RefreshPlan;
use slint::{ComponentHandle, Model, SharedString};

pub(crate) use clarp_presenter::refresh::change_names;
pub(crate) use super::refresh_sidebar::{compact_width, sync_saved_hosts};
#[cfg(test)]
pub(super) use super::refresh_sidebar::name_letters;
pub(super) use super::refresh_sidebar::{resolve_compact_width, sync_rows};

use crate::view::{chat_row, initial};
use crate::{
    App, AppWindow, ChatRow, ConnectionBridge,
    agent_dialogs_view, artifact_panel, artifacts_library_view, artifacts_view, avatar_view,
    commands, dashboards_view, find_view, host_down_view, intentions_view, launch_view, look,
    mention_view, motion, perf, profile_view, publications_view, queue_strip, quick_summon,
    scroll_journal, settings_view, skills_inspector_view, stories_view, teams_view, updates_view,
    view,
};

impl App {
    pub(crate) fn refresh(&self, changes: &[Change]) {
        let Some(window) = self.window.upgrade() else {
            return;
        };
        let mut whole = perf::Laps::new();
        let searching = self.switcher.borrow().open && self.switcher.borrow().messages_only;
        let selected = self.engine.borrow().selected_session().to_owned();
        let plan = RefreshPlan::classify(changes, &selected, searching);

        if plan.preferences {
            let (theme, chosen) = {
                let engine = self.engine.borrow();
                let theme = clarp_core::prefs::theme_of(engine.settings());
                let chosen = crate::font_view::previewed().or_else(|| engine.font_override(&theme));
                (theme, chosen)
            };
            view::apply_theme(&window, &theme, chosen.as_ref());
            look::apply(self, &window);
            scroll_journal::sync_dashcam_prop();
            if plan.send_choices {
                let engine = self.engine.borrow();
                queue_strip::fill_send_choices(&engine, &selected, &window);
            }
        } else if plan.server_info {
            look::sync_modules(self, &window);
            mention_view::sync_policy_badge(self, &window);
        }
        if !plan.preferences && plan.send_choices {
            let engine = self.engine.borrow();
            queue_strip::fill_send_choices(&engine, &selected, &window);
        }
        if plan.selection && !selected.is_empty() {
            let mut recent = self.recent.borrow_mut();
            recent.retain(|s| *s != selected);
            recent.insert(0, selected.clone());
        }
        let mut chats_changed = plan.chats_changed;
        let mut rooms_changed = if plan.rooms_changed {
            let any_room_selected = self.rooms.iter().any(|r| r.selected);
            let selected_is_room = self.rooms.iter().any(|r| r.session.as_str() == selected);
            plan.needs_rooms_rebuild(changes, &selected, any_room_selected, selected_is_room)
        } else {
            false
        };
        let mut archived_changed = if plan.archived_changed {
            let any_archived_selected = self.archived.iter().any(|r| r.selected);
            let selected_is_archived = self
                .archived
                .iter()
                .any(|r| r.session.as_str() == selected)
                || self.engine.borrow().archived().find(&selected).is_some();
            plan.needs_archived_rebuild(changes, any_archived_selected, selected_is_archived)
        } else {
            false
        };
        // New portraits alone: the list changes once they are decoded, at most every 100 ms.
        let portraits_only = plan.portraits_only;
        if (chats_changed || rooms_changed || archived_changed)
            && portraits_only
            && !avatar_view::portraits_due(self, window.get_explorer_compact())
        {
            chats_changed = false;
            rooms_changed = false;
            archived_changed = false;
        }
        if chats_changed || rooms_changed || archived_changed {
            let started = std::time::Instant::now();
            let mut laps = perf::Laps::new();
            if portraits_only {
                if chats_changed {
                    self.refresh_portraits(&window, &self.chats);
                    laps.lap("portraits");
                }
                if rooms_changed {
                    self.refresh_portraits(&window, &self.rooms);
                }
                if archived_changed {
                    self.refresh_portraits(&window, &self.archived);
                }
            } else {
                if chats_changed {
                    let patched_in_place = plan.selection_only_chats(changes)
                        && self.patch_selected_chat(&selected);
                    if !patched_in_place {
                        let chats = self.chat_rows(&self.engine.borrow(), &window);
                        laps.lap("chat rows");
                        let chats = self.with_portraits(&window, chats);
                        laps.lap("portraits");
                        let sidebar_held =
                            self.list_frozen.get() || window.get_sidebar_list_held();
                        let width_initialized = self.compact_width_initialized.get();
                        if !width_initialized || !sidebar_held {
                            let next_width =
                                compact_width(&window, &chats, avatar_view::sizes(self).compact);
                            if let Some(updated) = resolve_compact_width(
                                window.get_explorer_compact_width(),
                                next_width,
                                width_initialized,
                                sidebar_held,
                            ) {
                                window.set_explorer_compact_width(updated);
                            }
                            if !chats.is_empty() {
                                self.compact_width_initialized.set(true);
                            }
                        }
                        laps.lap("compact width");
                        let chats = self.frozen_order(&self.chats, chats);
                        let busy_indices: Vec<usize> = chats
                            .iter()
                            .enumerate()
                            .filter_map(|(i, chat)| chat.busy.then_some(i))
                            .collect();
                        self.has_busy_chat.set(!busy_indices.is_empty());
                        self.has_running_process_chat.set(
                            !busy_indices.is_empty()
                                || chats.iter().any(|chat| chat.running_processes > 0),
                        );
                        *self.busy_chat_indices.borrow_mut() = busy_indices;
                        sync_rows(&self.chats, chats);
                        crate::explorer_nav::invalidate_cursor();
                        laps.lap("set");
                    } else {
                        laps.lap("select-in-place");
                    }
                }
                if rooms_changed {
                    let (rooms, unread_rooms) = {
                        let engine = self.engine.borrow();
                        let rooms: Vec<ChatRow> = engine
                            .rooms()
                            .iter()
                            .filter_map(|room| room.as_object())
                            .map(|room| {
                                let session = clarp_core::json::string(room, "conversation_id");
                                let title = engine.chat_name(&session);
                                ChatRow {
                                    initial: "↔".into(),
                                    name: title.into(),
                                    stamp: String::new().into(),
                                    preview: clarp_core::json::string(room, "preview").into(),
                                    unread: room
                                        .get("unread")
                                        .and_then(|v| v.as_bool())
                                        .unwrap_or(false),
                                    selected: session == selected,
                                    session: session.into(),
                                    ..ChatRow::default()
                                }
                            })
                            .collect();
                        (rooms, engine.unread_rooms() as i32)
                    };
                    if window.get_unread_rooms() != unread_rooms {
                        window.set_unread_rooms(unread_rooms);
                    }
                    let rooms =
                        self.frozen_order(&self.rooms, self.with_portraits(&window, rooms));
                    sync_rows(&self.rooms, rooms);
                }
                if archived_changed {
                    let (archived, archived_count): (Vec<ChatRow>, i32) = {
                        let engine = self.engine.borrow();
                        let rows = engine
                            .archived()
                            .sidebar_rows()
                            .iter()
                            .map(|row| ChatRow {
                                archived: true,
                                ..chat_row(row, 0, &selected, 0)
                            })
                            .collect();
                        (rows, engine.archived_count() as i32)
                    };
                    if window.get_archived_count() != archived_count {
                        window.set_archived_count(archived_count);
                    }
                    let archived =
                        self.frozen_order(&self.archived, self.with_portraits(&window, archived));
                    sync_rows(&self.archived, archived);
                }
            }
            laps.lap("rooms and archive");
            laps.done("list");
            if chats_changed {
                perf::rebuilt(
                    started,
                    format!("{} rows; {}", self.chats.row_count(), change_names(changes)),
                );
                self.startup_milestones();
            }
        }
        whole.lap("list");
        self.refresh_panes(&window, changes);
        host_down_view::apply(self, &window, changes);
        queue_strip::follow(self);
        whole.lap("panes");
        // A chat opens ready to type into, unless the reader is scrolling.
        if plan.selection
            && !self.active_report().transcript_focused
            && !self.previewing.get()
        {
            self.focus_composer();
        }
        if plan.selected_name || plan.connection_chrome || plan.saved_hosts {
            let engine = self.engine.borrow();
            if plan.selected_name {
                let selected_name = if selected.is_empty() {
                    String::new()
                } else {
                    engine.chat_name(&selected)
                };
                if window.get_selected_name() != selected_name.as_str() {
                    window.set_selected_name(selected_name.into());
                }
            }
            if plan.saved_hosts {
                sync_saved_hosts(&engine, &window);
            }
            let mut close_connection = false;
            if plan.connection_chrome {
                let conn = engine.connection_state();
                if window.get_connection() != conn {
                    window.set_connection(conn.into());
                }
                let conn_bridge = window.global::<ConnectionBridge>();
                if conn_bridge.get_base_url() != engine.base_url() {
                    conn_bridge.set_base_url(engine.base_url().into());
                }
                let connecting = matches!(conn, "connecting" | "pairing");
                if conn_bridge.get_connecting() != connecting {
                    conn_bridge.set_connecting(connecting);
                }
                let stored_credential = engine.has_stored_credential();
                if conn_bridge.get_stored_credential() != stored_credential {
                    conn_bridge.set_stored_credential(stored_credential);
                }
                let has_agents = !engine.roster().agents().is_empty();
                if conn_bridge.get_has_agents() != has_agents {
                    conn_bridge.set_has_agents(has_agents);
                }
                let repair_target = window.get_repair_target();
                let peer_dialog = !repair_target.is_empty();
                let setup = engine.awaiting_local_setup();
                let dialog = if peer_dialog {
                    engine.repair_state(&repair_target)
                } else if setup {
                    Some((conn, ""))
                } else {
                    Some((conn, engine.error()))
                };
                let unavailable = if dialog.is_none() {
                    // i18n: peer repair dialog when the original saved Host disappeared during editing
                    clarp_core::tr!("This Host is no longer available.")
                } else {
                    String::new()
                };
                let dialog_error_str = dialog.map_or(unavailable.as_str(), |(_, detail)| detail);
                if conn_bridge.get_dialog_error() != dialog_error_str {
                    conn_bridge.set_dialog_error(dialog_error_str.into());
                }
                let dialog_state = dialog.map_or("", |d| d.0);
                if conn_bridge.get_dialog_state() != dialog_state {
                    conn_bridge.set_dialog_state(dialog_state.into());
                }
                let empty = !has_agents;
                let host_down_page = engine.host_down(engine.base_url()).is_some();
                let (open_connection, should_close) = {
                    let overlay = self.overlay.borrow();
                    let should_close = overlay.as_str() == "connection"
                        && !window.get_choosing_host()
                        && if peer_dialog {
                            changes.iter().any(|c| {
                                matches!(c, Change::PeerRepaired(url) if url == repair_target.as_str())
                            })
                        } else {
                            self.auto_connection_page.get()
                                && conn == "live"
                                && !empty
                                && changes.contains(&Change::Roster)
                        };
                    let should_open = overlay.is_empty()
                        && window.get_surface() != "organization"
                        && empty
                        && !host_down_page
                        && matches!(conn, "offline" | "unauthorized")
                        && changes.contains(&Change::Connection);
                    (should_open, should_close)
                };
                if open_connection {
                    commands::open_overlay(self, &window, "connection");
                    self.auto_connection_page.set(true);
                    window.invoke_open_connection_page();
                }
                close_connection = should_close;
                let muted = engine.muted();
                if window.get_muted() != muted {
                    window.set_muted(muted);
                }
                let name = engine.server_name();
                let server_initial = initial(if name.is_empty() { "C" } else { name });
                if window.get_server_initial() != server_initial {
                    window.set_server_initial(server_initial);
                }
                let conversation_error = engine.conversation(&selected).map(|c| {
                    if c.error().is_empty() {
                        c.voice_error()
                    } else {
                        c.error()
                    }
                });
                let primary_down = engine.host_down(engine.base_url()).is_some();
                let chat_down = engine.host_down_for_session(&selected).is_some();
                let conversation_error = conversation_error.filter(|_| !chat_down);
                let error_str = if engine.error().is_empty() || primary_down || setup {
                    conversation_error.unwrap_or("")
                } else {
                    engine.error()
                };
                if window.get_error() != error_str {
                    window.set_error(SharedString::from(error_str));
                }
            }
            drop(engine);
            if close_connection {
                commands::close_overlay(self, &window);
            }
        }
        // Live items say when the agent works: the bar names Stop.
        if plan.hints_for_pane {
            commands::show_hints(self, &window);
        }
        whole.lap("status");
        if plan.roster_note {
            let (note, detail) = commands::roster_note(&self.engine.borrow());
            if window.get_roster_note() != note.as_str() {
                window.set_roster_note(note.into());
            }
            if window.get_roster_note_detail() != detail.as_str() {
                window.set_roster_note_detail(detail.into());
            }
        }
        if plan.switcher {
            commands::refresh_switcher(self, &window);
        }
        if let Some(app) = crate::app() {
            find_view::refresh(&app, &window, changes);
        }
        whole.lap("switcher");
        self.voice(changes);
        if plan.settings_page {
            settings_view::show(self, &window);
        }
        // ---- updates, stories, teams, intentions, dashboards (gated by active features + RefreshPlan)
        whole.lap("voice and settings");
        if plan.updates_surface {
            updates_view::refresh(self, &window, changes);
            artifacts_library_view::refresh(self, &window, changes);
        }
        if plan.stories_surface
            || plan.teams_surface
            || plan.intentions_surface
            || plan.dashboards_surface
        {
            let (stories_active, teams_active, intentions_active, dashboards_active) = {
                let reg = self.features.borrow();
                (
                    plan.stories_surface && reg.is_feature_active(ClarpModule::Stories),
                    plan.teams_surface && reg.is_feature_active(ClarpModule::Teams),
                    plan.intentions_surface && reg.is_feature_active(ClarpModule::Intentions),
                    plan.dashboards_surface && reg.is_feature_active(ClarpModule::Dashboards),
                )
            };
            if stories_active {
                stories_view::refresh(self, &window, changes);
            }
            if teams_active {
                teams_view::refresh(self, &window, changes);
            }
            if intentions_active {
                intentions_view::refresh(self, &window, changes);
            }
            if dashboards_active {
                dashboards_view::refresh(self, &window, changes);
            }
        }
        whole.lap("surfaces");
        if changes.contains(&Change::Roster) {
            commands::show_hints(self, &window);
        }
        // ---- launch dialogs
        if plan.launch_overlays
            && let Some(app) = crate::app()
        {
            launch_view::refresh(&app, &window, changes);
            agent_dialogs_view::refresh(&app, &window, changes);
            quick_summon::refresh(&app, &window, changes);
        }
        if plan.model_pill {
            mention_view::sync_model_pill(self, &window);
        }
        if plan.policy_badge {
            mention_view::sync_policy_badge(self, &window);
        }
        if plan.skills_inspector && *self.overlay.borrow() == skills_inspector_view::OVERLAY {
            skills_inspector_view::sync(self, &window);
        }
        whole.lap("launch");
        // ---- profile and overview
        if plan.profile_surface {
            profile_view::refresh(self, &window, changes);
        }
        if plan.publications_surface || publications_view::is_open(self) {
            publications_view::refresh(self, &window, changes);
        }
        whole.lap("profile");
        if plan.artifacts_panel {
            artifacts_view::wake_tracking();
            artifact_panel::sync_chat_artifacts_if_open(self, &window);
        }
        motion::sync(self, &window);
        if plan.artifact_clock {
            artifacts_view::sync_clock(self);
        }
        whole.done("refresh");
        if self.active_messages().is_some_and(|m| m.row_count() > 0) {
            perf::reached(|s| &mut s.first_chat, "first chat");
        }
    }

    /// The `perf` milestones the chat list reached: the roster, every agent
    /// listed (helpers under their chat), every portrait shown.
    fn startup_milestones(&self) {
        if self.milestones_done.get() {
            return;
        }
        let engine = self.engine.borrow();
        let agents = engine.roster().agents();
        if agents.is_empty() {
            return;
        }
        perf::reached(|s| &mut s.snapshot, "roster");
        let listed: std::collections::HashMap<String, bool> = self
            .chats
            .iter()
            .map(|c| (c.session.to_string(), c.portrait.size().width > 0))
            .collect();
        let explorer_done = agents
            .iter()
            .filter(|a| !a.is_helpers_chat())
            .all(|a| listed.contains_key(&a.session));
        if explorer_done {
            perf::reached(|s| &mut s.explorer_complete, "explorer complete");
        }
        let with_portrait = |a: &&clarp_core::protocol::Agent| {
            !clarp_core::media::avatar_url(&a.avatar_url, clarp_core::protocol::display_name(a))
                .is_empty()
        };
        let portraits_done = agents
            .iter()
            .filter(with_portrait)
            .all(|a| listed.get(&a.session).is_none_or(|shown| *shown));
        if portraits_done {
            perf::reached(|s| &mut s.portraits_complete, "portraits complete");
        }
        if explorer_done && portraits_done {
            self.milestones_done.set(true);
        }
    }

    /// Trims decoded media/avatar/artifact caches, inactive engine
    /// conversations, and stashed panes, then calls `malloc_trim(0)` on Linux.
    pub(crate) fn trim_memory(&self, window: &AppWindow) {
        self.chat_stash.borrow_mut().clear();
        if let Ok(mut engine) = self.engine.try_borrow_mut() {
            engine.trim_memory();
        }
        avatar_view::trim_caches();
        artifacts_view::trim_caches();
        artifact_panel::trim_caches(window);
        publications_view::trim_caches(self);
        stories_view::trim_caches(self);
        updates_view::trim_caches();
        view::trim_caches();
        artifacts_view::give_back_freed_memory();
    }
}
