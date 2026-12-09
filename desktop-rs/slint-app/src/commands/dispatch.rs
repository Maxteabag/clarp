use std::rc::Rc;

use clarp_core::tr;
use clarp_engine::Change;
use slint::{ComponentHandle, Model};

use crate::{App, AppWindow, pump_now};
use super::switcher_ops::{apply_setting, close_picker};
use super::{
    close_overlay, close_switcher, context, open_overlay, open_switcher, refresh_switcher,
    toggle_explanations, vim_on,
};

fn sidebar_sessions(window: &AppWindow) -> Vec<String> {
    window.get_chats().iter().map(|row| row.session.to_string()).collect()
}

/// Runs `action`; false for one this app does not do yet, so the key
/// reaches the focused control instead.
pub fn run(app: &Rc<App>, window: &AppWindow, action: &str) -> bool {
    // Settings → Confirm stop and release asks first.
    if crate::look::confirm_first(app, window, action) {
        return true;
    }
    // The text size or the window's scale changed by the user: the chats
    // resizing with it are theirs (unasked.rs).
    if action.starts_with("chat-zoom-") || action.starts_with("pref-set:") || matches!(action, "ui-larger" | "ui-smaller" | "ui-reset") {
        crate::scroll_journal::input_all();
    }
    // `:set`, the settings file, reset all, the chat zoom.
    if let Some(ran) = crate::look::run(app, window, action) {
        return ran;
    }
    // ---- launch dialogs
    if let Some(ran) = crate::launch_view::run(app, window, action).or_else(|| crate::agent_dialogs_view::run(app, window, action)) {
        return ran;
    }
    let selected = app.engine.borrow().selected_session().to_owned();
    let mut layout_changed = false;
    // In vim mode a layout changed from Normal mode stays in Normal mode.
    let typing = context(app, window) == "composer";
    match action {
        "shortcut-bar" => {
            let visible = !window.get_shortcuts_visible();
            window.set_shortcuts_visible(visible);
            app.engine.borrow_mut().settings_mut().set("appearance/shortcutsVisible", visible);
        }
        "toggle-interaction-mode" => {
            let next = if vim_on(app) { "standard" } else { "keyboard" };
            crate::look::set_pref(app, window, "interactionmode", next);
        }
        "mode-keyboard" => {
            crate::look::set_pref(app, window, "interactionmode", "keyboard");
        }
        "mode-standard" => {
            crate::look::set_pref(app, window, "interactionmode", "standard");
        }
        "switcher" => open_switcher(app, window),
        "link-hints" => {
            crate::link_hints::start(app, window);
        }
        // Ctrl+R: the recent agents, newest first; Enter on the first row
        // goes back to the chat before this one.
        "recent-agents" => {
            open_switcher(app, window);
            app.switcher.borrow_mut().recent_only = true;
            // i18n: Ctrl+R recent agents list, placeholder of the search field
            window.set_switcher_placeholder(tr!("Recent agents").into());
            // i18n: Ctrl+R recent agents list, shown when there is no other agent to go back to
            window.set_switcher_empty(tr!("No other agents yet").into());
            // i18n: Ctrl+R recent agents list, the key hint line at the bottom; key names stay, the words say what each key does (verbs)
            window.set_switcher_hint(tr!("↑↓ move · Enter open · Esc close").into());
            refresh_switcher(app, window);
        }
        "escape" if app.switcher.borrow().open && !app.switcher.borrow().picker.is_empty() => close_picker(app, window),
        "escape" if app.switcher.borrow().open => close_switcher(app, window, None),
        // The font picker: Escape puts the font back.
        "escape" if crate::font_view::is_open() => crate::font_view::act(app, window, "cancel"),
        "choose-font" => crate::font_view::open(app, window),
        "reset-font" => {
            let theme = app.engine.borrow().reading_theme();
            app.engine.borrow_mut().set_font_override(&theme, None);
        }
        // The find bar closes on Escape from the chat it shows in.
        "escape" if crate::find_view::shown().is_some_and(|(pane, _)| pane == app.active_id().as_str()) && context(app, window) == "pane" => crate::find_view::close(app, window),
        // The composer's mention list closes before the composer is left.
        "escape" if crate::mention_view::is_open(app) => crate::mention_view::dismiss_active(app),
        // V in the chat: the whole loaded chat as plain text to select from.
        "select-text" => crate::select_text::open_conversation(app, window),
        // W in the chat (#702): the work of the message the keyboard is
        // on, or of the latest turn, opens or folds (Conversation view).
        "show-work" => {
            if !crate::artifacts_view::show_work(app) {
                return false;
            }
        }
        // C in the chat (#702): the other view, as the chat's own choice;
        // nothing on a Host without the views.
        "chat-view" => {
            let session = app.active_session();
            if !app.engine.borrow_mut().toggle_chat_view(&session) {
                return false;
            }
        }
        // Ctrl+F in a chat: the find bar (message search where none is open).
        "find-in-chat" => {
            if window.get_surface() != "chats" || !crate::find_view::open(app, window) {
                return run(app, window, "search-messages");
            }
        }
        // Ctrl+Shift+F (Ctrl+F with no chat open): message search, in the
        // switcher, with the find bar's words when it has the keyboard.
        "search-messages" => {
            let words = if crate::find_view::focused(window) { window.global::<crate::FindBridge>().get_text().to_string() } else { String::new() };
            open_switcher(app, window);
            app.switcher.borrow_mut().messages_only = true;
            app.switcher.borrow_mut().tab = 0;
            window.set_switcher_placeholder(crate::search_view::placeholder().into());
            window.set_switcher_empty("".into());
            window.set_switcher_hint("".into());
            if !words.trim().is_empty() {
                app.switcher.borrow_mut().query = words.clone();
                window.invoke_set_switcher_query(words.into());
            }
            refresh_switcher(app, window);
        }
        // ---- profile and agent overlays
        // The chat's "⋯" menu: Esc steps out of a submenu, then closes it.
        "escape" if !window.global::<crate::ChatMenu>().get_open().is_empty() => {
            let menu = window.global::<crate::ChatMenu>();
            if menu.get_submenu().is_empty() {
                crate::chat_menu::close(window);
            } else {
                menu.set_submenu(slint::SharedString::new());
            }
        }
        "escape" if crate::profile_view::owns(app) => crate::profile_view::escape(app, window),
        "transit-down" => crate::profile_view::transit_move(window, 1),
        "transit-up" => crate::profile_view::transit_move(window, -1),
        "transit-enter" => crate::profile_view::transit_enter(window),
        "profile-down" | "profile-up" | "profile-next-card" | "profile-previous-card" | "profile-enter" | "profile-left" | "profile-right" => {
            crate::profile_view::key(window, action, None);
        }
        // The selected agent's background work, or every job on Updates.
        "agent-processes" => crate::processes_view::toggle(app, window),
        "orchestrator" => crate::orchestrator_view::open(app, window),
        "agent-profile" => crate::profile_view::open(app, window, &selected),
        // The profile's and overview's Relaunch: the Start dialog, replacing
        // the agent (Main.qml opens it the same way).
        "relaunch-agent" if !selected.is_empty() => {
            let name = app.engine.borrow().chat_name(&selected);
            crate::launch_view::open_start_agent(app, window, &selected, &name);
        }
        "manage-queue" if !selected.is_empty() => crate::agent_dialogs_view::open_queue(app, window, &selected),
        "send-queued" => {
            if !crate::queue_strip::send_first(app) {
                return false;
            }
        }
        // The value editor puts the old value back.
        "escape" if matches!(app.overlay.borrow().as_str(), crate::look::EDITOR | crate::look::CONFIRM) => crate::look::cancel_editor(app, window),
        "escape" if !app.overlay.borrow().is_empty() => close_overlay(app, window),
        "escape" if crate::artifact_panel::is_open(window) => crate::artifact_panel::close(app, window),
        "connection" => {
            crate::sync_saved_hosts(&app.engine.borrow(), window);
            open_overlay(app, window, "connection");
            window.invoke_open_connection_page();
        }
        "edit-keymap" => crate::keymap_view::open(app, window),
        "help-keys" => crate::help_view::open(app, window),
        // Escape first dismisses the error banner over the chats.
        "escape" | "dismiss-error" if action == "dismiss-error" || (window.get_surface() == "chats" && !window.get_error().is_empty()) => {
            app.engine.borrow_mut().dismiss_error();
        }
        // Then the layout-conflict bar (another window saved a newer layout).
        "escape" | "dismiss-layout-warning"
            if action == "dismiss-layout-warning" || (window.get_surface() == "chats" && !window.get_save_warning().is_empty()) =>
        {
            app.engine.borrow_mut().with_panes(|p| p.dismiss_workspace_save_warning());
        }
        "keep-layout" => app.engine.borrow_mut().with_panes(|p| p.save_workspace_layout_instead()),
        // Then it leaves the card the keyboard is on (in the chat).
        "escape" if window.get_surface() == "chats" && context(app, window) == "pane" && !app.artifact_cursor.borrow().is_empty() => {
            crate::artifacts_view::leave(app);
            app.focus_transcript();
        }
        // Escape on another surface goes back to the chats.
        "escape" if window.get_surface() != "chats" => {
            window.set_surface("chats".into());
            crate::updates_view::clear_if_hidden(window);
            crate::teams_view::clear_if_hidden(window);
            crate::intentions_view::clear_if_hidden(window);
            crate::dashboards_view::clear_if_hidden(window);
            crate::org_view::clear_if_hidden(window);
            crate::motion::sync(app, window);
            app.focus_composer();
        }
        "escape" => {
            let state = app.engine.borrow().roster().find(&selected).map(|a| a.latest_state.clone()).unwrap_or_default();
            let context = context(app, window);
            // One thing per press: in the composer Escape only leaves it; a
            // working agent stops from the conversation (or Ctrl+.). Not in
            // vim mode, where Escape is pressed out of habit (Space x stops).
            if context != "composer" && !vim_on(app) && matches!(state.as_str(), "thinking" | "tool" | "compacting") {
                app.stop_session(&selected);
            } else if context == "search" {
                focus_sidebar(app, window);
            } else {
                // From the list or the composer, the conversation keeps the
                // keyboard: arrows and Page keys scroll it.
                app.focus_transcript();
            }
        }
        "focus-sidebar" => focus_sidebar(app, window),
        "artifact-next" => crate::artifacts_view::step(app, 1),
        "artifact-previous" => crate::artifacts_view::step(app, -1),
        "artifact-discard" => match crate::artifacts_view::selected(app) {
            Some(id) => crate::artifacts_view::discard(app, &id),
            None => return false,
        },
        "open-in-browser" => return crate::artifacts_view::open_in_browser_here(app, window),
        "artifact-open" => match crate::artifacts_view::selected(app) {
            Some(id) => crate::artifacts_view::activate(app, window, &id),
            None => return false,
        },
        "artifact-back" | "artifact-forward" => {
            if !crate::artifacts_view::nudge(app, window, if action == "artifact-back" { -1 } else { 1 }) {
                return false;
            }
        }
        "artifact-stop" => {
            if !crate::artifacts_view::stop(app) {
                return false;
            }
        }
        "focus-pane" => app.focus_transcript(),
        "focus-composer" => app.focus_composer(),
        "toggle-focus" => {
            if window.get_sidebar_focused() {
                app.focus_transcript();
            } else {
                focus_sidebar(app, window);
            }
        }
        // The next chat in the explorer's order, from anywhere; the
        // keyboard stays where it was.
        "next-agent" | "previous-agent" => {
            let sessions = sidebar_sessions(window);
            let Some(at) = sessions.iter().position(|s| *s == selected).or_else(|| sessions.len().checked_sub(1)) else { return false };
            let step = if action == "next-agent" { 1 } else { sessions.len() - 1 };
            let next = sessions[(at + step) % sessions.len()].clone();
            let (composer, sidebar) = (app.active_report().composer_focused, window.get_sidebar_focused());
            app.engine.borrow_mut().select(&next);
            pump_now(app);
            if sidebar {
                window.set_sidebar_cursor(next.as_str().into());
            } else if composer {
                app.focus_composer();
            } else {
                app.focus_transcript();
            }
        }
        "agent-next" | "agent-previous" => {
            let sessions = sidebar_sessions(window);
            let cursor = window.get_sidebar_cursor().to_string();
            let at = sessions.iter().position(|s| *s == cursor);
            let next = match (at, action == "agent-next") {
                (None, _) => sessions.first(),
                (Some(i), true) => sessions.get((i + 1).min(sessions.len().saturating_sub(1))),
                (Some(i), false) => sessions.get(i.saturating_sub(1)),
            };
            if let Some(next) = next {
                window.set_sidebar_cursor(next.as_str().into());
                // Live preview: the chat under the cursor opens in the active
                // pane while the keyboard stays in the explorer.
                let preview = app.engine.borrow().settings().boolean("explorer/livePreview", false);
                if preview && !next.starts_with("pair:") && app.engine.borrow().selected_session() != next.as_str() {
                    app.previewing.set(true);
                    app.engine.borrow_mut().select(next);
                    pump_now(app);
                    app.previewing.set(false);
                    window.set_sidebar_cursor(next.as_str().into());
                }
            }
        }
        "toggle-compact" => crate::settings_view::change(app, window, "compact-explorer", 1),
        "toggle-preview" => {
            let on = app.engine.borrow().settings().boolean("explorer/livePreview", false);
            app.engine.borrow_mut().settings_mut().set("explorer/livePreview", !on);
        }
        "agent-open" => {
            let cursor = window.get_sidebar_cursor().to_string();
            if !cursor.is_empty() {
                app.engine.borrow_mut().select(&cursor);
                pump_now(app);
                app.focus_composer();
            }
        }
        "agent-search" => window.invoke_focus_search(),
        // Sub-agents under the cursor's chat; folding from a sub-agent
        // moves the cursor up to its chat and folds that.
        "fold" | "unfold" => {
            let cursor = window.get_sidebar_cursor().to_string();
            let parent = {
                let engine = app.engine.borrow();
                engine
                    .roster()
                    .find(&cursor)
                    .filter(|a| a.is_helpers_chat())
                    .and_then(|a| engine.roster().find_by_agent_id(&a.parent_agent_id))
                    .map(|p| p.session.clone())
            };
            let own = window.get_chats().iter().any(|c| c.session == cursor.as_str() && c.fold_count > 0);
            if action == "unfold" {
                app.fold(&cursor, Some(true));
            } else if own && app.unfolded.borrow().contains(&cursor) {
                app.fold(&cursor, Some(false));
            } else if let Some(parent) = parent {
                window.set_sidebar_cursor(parent.as_str().into());
                app.fold(&parent, Some(false));
            }
        }
        // The sidebar's views (minimal UI hides their chips and switches).
        "list-all" | "list-unread" | "list-working" | "list-needs-you" | "list-done" | "list-snoozed" => {
            window.invoke_show_pairs(false);
            window.invoke_show_archive(false);
            window.invoke_choose_scope(action.trim_start_matches("list-").into());
            window.set_sidebar_visible(true);
        }
        // Snooze: the explorer's row under the keyboard, else the open chat.
        "snooze-chat" | "snooze-chat-hour" | "snooze-chat-today" | "snooze-chat-morning" | "wake-chat" | "snooze-toggle" => {
            let target = if window.get_sidebar_focused() && !window.get_sidebar_cursor().is_empty() { window.get_sidebar_cursor().to_string() } else { selected.clone() };
            if target.is_empty() || target.starts_with("pair:") {
                return false;
            }
            let how = match action {
                "snooze-chat-hour" => "hour",
                "snooze-chat-today" => "today",
                "snooze-chat-morning" => "morning",
                "wake-chat" => "wake",
                "snooze-toggle" if crate::triage::is_snoozed(&app.engine.borrow(), &target) => "wake",
                _ => "message",
            };
            crate::triage::set(app, &target, how);
        }
        "list-rooms" | "list-archive" => {
            if action == "list-rooms" { window.invoke_show_pairs(true) } else { window.invoke_show_archive(true) }
            window.set_sidebar_visible(true);
            focus_sidebar(app, window);
        }
        "sidebar" => {
            // Shown, the explorer takes the keyboard (on the open chat);
            // hidden, the keyboard goes back to the chat.
            let was_in_sidebar = window.get_sidebar_focused() || window.get_search_focused();
            if window.get_sidebar_visible() {
                window.set_sidebar_visible(false);
                if was_in_sidebar {
                    app.focus_transcript();
                }
            } else {
                focus_sidebar(app, window);
            }
        }
        "split-right" | "split-down" => {
            let direction = if action == "split-right" { "vertical" } else { "horizontal" };
            app.engine.borrow_mut().with_panes(|p| p.split_active(direction, &selected));
            layout_changed = true;
        }
        "toggle-split" => {
            if app.engine.borrow_mut().with_panes(|p| p.toggle_split()) {
                layout_changed = true;
            }
        }
        "close-pane" => {
            let (active, is_artifact) = {
                let engine = app.engine.borrow();
                (engine.panes().active_pane_id().to_owned(), engine.panes().active_is_artifact())
            };
            if is_artifact {
                crate::artifact_panel::close(app, window);
            } else {
                app.engine.borrow_mut().with_panes(|p| p.close_pane(&active));
            }
            layout_changed = true;
        }
        "zoom" => {
            app.engine.borrow_mut().with_panes(|p| p.toggle_zoom());
            layout_changed = true;
        }
        "balance" => app.engine.borrow_mut().with_panes(|p| p.equalize()),
        "next-workspace" | "previous-workspace" => {
            let (workspaces, active) = {
                let engine = app.engine.borrow();
                (engine.panes().workspaces(), engine.panes().active_workspace().to_owned())
            };
            let ids: Vec<String> = workspaces.iter().map(|w| clarp_core::json::string(w, "id")).collect();
            if ids.len() > 1 {
                let index = ids.iter().position(|id| *id == active).unwrap_or(0);
                let step = if action == "next-workspace" { 1 } else { ids.len() - 1 };
                let next = ids[(index + step) % ids.len()].clone();
                app.engine.borrow_mut().with_panes(|p| p.switch_workspace(&next));
                layout_changed = true;
            }
        }
        "new-workspace" => {
            new_workspace(app, window, "");
            return true;
        }
        "close-workspace" => {
            let active = app.engine.borrow().panes().active_workspace().to_owned();
            if app.engine.borrow().panes().workspaces().len() < 2 {
                return false;
            }
            app.engine.borrow_mut().with_panes(|p| p.close_workspace(&active));
            layout_changed = true;
        }
        _ if action.starts_with("move-pane-") => {
            let direction = action.trim_start_matches("move-pane-").to_owned();
            if app.engine.borrow_mut().with_panes(|p| p.move_active(&direction)) {
                layout_changed = true;
            }
        }
        _ if action.starts_with("move-") => {
            let direction = action.trim_start_matches("move-").to_owned();
            app.engine.borrow_mut().with_panes(|p| p.navigate(&direction));
            layout_changed = true;
        }
        "jump-latest" => app.to_latest(),
        "stop-agent" => app.stop_session(&selected),
        "silence" => {
            crate::platform::audio::with(crate::platform::audio::Audio::silence);
        }
        "preview-versions" => {
            if !crate::preview_view::enabled() {
                return false;
            }
            crate::preview_view::open(app, window);
        }
        "update-preview" => return crate::preview_view::update_or_open(app, window),
        "toggle-queue" => {
            let on = crate::queue_strip::shown(&app.engine.borrow());
            crate::queue_strip::set_shown(app, !on);
        }
        "toggle-explanations" => {
            if !app.engine.borrow().tool_explanation_setting() {
                return false;
            }
            toggle_explanations(app);
        }
        "tool-narration" => {
            let enabled = app.engine.borrow().narrator_enabled();
            app.engine.borrow_mut().set_narrator_enabled(!enabled);
        }
        "talk" => {
            if !app.features.borrow().is_command_allowed(action) {
                return false;
            }
            let agent = !selected.is_empty() && !selected.starts_with("pair:");
            let recording = crate::platform::audio::with(|audio| audio.recording()).unwrap_or(false);
            if agent || recording {
                crate::platform::audio::with(|audio| audio.toggle_recording_for_session(&selected));
            }
        }
        "mute" => {
            if !app.features.borrow().is_command_allowed(action) {
                return false;
            }
            let muted = app.engine.borrow().muted();
            app.engine.borrow_mut().set_muted(!muted);
        }
        // ---- updates and teams
        "updates" => {
            if !app.features.borrow().is_command_allowed(action) {
                return false;
            }
            crate::updates_view::open(app, window);
        }
        "teams" => {
            if !app.features.borrow().is_command_allowed(action) {
                return false;
            }
            crate::teams_view::open(app, window);
        }
        "intentions" => {
            if !app.features.borrow().is_command_allowed(action) {
                return false;
            }
            crate::intentions_view::open(app, window);
        }
        "dashboards" => {
            if !app.features.borrow().is_command_allowed(action) {
                return false;
            }
            crate::dashboards_view::open(app, window);
        }
        "organization" => {
            if !app.features.borrow().is_command_allowed(action) {
                return false;
            }
            crate::org_view::open(app, window);
        }
        "next-attention" => {
            if !app.features.borrow().is_command_allowed(action) {
                return false;
            }
            crate::updates_view::next_attention(app, window);
        }
        "refresh" if window.get_surface() == "updates" => app.engine.borrow_mut().load_updates(),
        "refresh" if window.get_surface() == "intentions" => app.engine.borrow_mut().load_intentions(),
        "refresh" if window.get_surface() == "dashboards" => app.engine.borrow_mut().refresh_active_dashboard(),
        "refresh" if window.get_surface() == "organization" => crate::org_view::refresh_active(window),
        "refresh" => app.engine.borrow_mut().refresh_session(&selected),
        "refresh-agents" => app.engine.borrow_mut().refresh_agents(),
        "tools" => {
            let mode = app.engine.borrow().activity_mode();
            let always = clarp_core::presentation::ALWAYS_VISIBLE;
            app.engine.borrow_mut().set_activity_mode(if mode == always { 0 } else { always });
        }
        _ if action.starts_with("setting:detail:") => {
            if let Ok(level) = action.trim_start_matches("setting:detail:").parse::<i32>() {
                app.engine.borrow_mut().set_narrator_detail_level(level);
            }
        }
        _ if action.starts_with("settingpick:") => {
            if let Some((id, value)) = action.trim_start_matches("settingpick:").split_once(':') {
                crate::settings_view::pick(app, window, id, value);
            }
        }
        // ---- the settings page's search
        "settings-search" if window.get_surface() == "settings" => window.invoke_focus_settings_search(),
        "settings-reset" if window.get_surface() == "settings" => {
            let current = window.get_setting_rows().row_data(window.get_setting_current().max(0) as usize).map(|r| r.id.to_string()).unwrap_or_default();
            if !current.is_empty() {
                crate::settings_view::reset(app, window, &current, false);
            }
        }
        "settings-results" => crate::settings_view::to_results(app, window),
        "settings-search-cancel" => crate::settings_view::cancel_search(app, window),
        _ if action.starts_with("settingrow:") => {
            let rest = action.trim_start_matches("settingrow:");
            if let Some((id, delta)) = rest.rsplit_once(':') {
                crate::settings_view::change(app, window, id, delta.parse().unwrap_or(1));
            }
        }
        _ if action.starts_with("setting:") => apply_setting(app, window, action),
        "settings" => crate::settings_view::open(app, window),
        // Settings → Interface scale, a step at a time.
        "ui-larger" | "ui-smaller" | "ui-reset" => {
            match action {
                "ui-larger" => crate::look::step_setting(app, window, "ui-scale", 1),
                "ui-smaller" => crate::look::step_setting(app, window, "ui-scale", -1),
                _ => crate::catalogue::setting("ui-scale").is_some_and(|scale| scale.reset(app, window)),
            };
        }
        "chats" => {
            window.set_surface("chats".into());
            crate::updates_view::clear_if_hidden(window);
            crate::teams_view::clear_if_hidden(window);
            crate::intentions_view::clear_if_hidden(window);
            crate::dashboards_view::clear_if_hidden(window);
            crate::org_view::clear_if_hidden(window);
            crate::motion::sync(app, window);
            app.focus_composer();
        }
        _ => return false,
    }
    pump_now(app);
    if layout_changed {
        app.refresh(&[Change::Panes]);
        if app.engine.borrow().panes().active_is_artifact() {
            window.invoke_focus_artifact_panel();
        } else if vim_on(app) && !typing {
            app.focus_transcript();
        } else {
            app.focus_composer();
        }
    }
    true
}

/// A new tab (workspace) named `name` ("Workspace N" when empty), opened.
pub fn new_workspace(app: &Rc<App>, window: &AppWindow, name: &str) {
    let typing = context(app, window) == "composer";
    let name = if name.trim().is_empty() {
        // i18n: the name a new workspace tab gets when the user gives none (noun); {} is its number
        tr!("Workspace {}", app.engine.borrow().panes().workspaces().len() + 1)
    } else {
        name.trim().to_owned()
    };
    app.engine.borrow_mut().with_panes(|p| p.create_workspace(&name));
    pump_now(app);
    app.refresh(&[Change::Panes]);
    if vim_on(app) && !typing { app.focus_transcript() } else { app.focus_composer() }
}

pub(super) fn focus_sidebar(app: &App, window: &AppWindow) {
    window.set_sidebar_visible(true);
    let selected = app.engine.borrow().selected_session().to_owned();
    window.set_sidebar_cursor(selected.into());
    window.invoke_focus_sidebar();
}

// ---- the quick switcher ------------------------------------------------------

