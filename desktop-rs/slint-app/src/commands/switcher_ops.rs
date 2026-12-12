use std::rc::Rc;

use clarp_core::tr;
use clarp_engine::Change;
use slint::{ComponentHandle, ModelRc};

use crate::keymap;
use crate::{App, AppWindow, SwitcherRow, pump_now, switcher};
use super::{overrides, run, show_hints};

fn toggles(app: &App) -> switcher::Toggles {
    let queue_shown = crate::queue_strip::shown(&app.engine.borrow());
    switcher::Toggles::from_registry(
        &app.features.borrow(),
        crate::preview_view::enabled(),
        queue_shown,
    )
}

/// Ctrl+Shift+X, its command and its setting: the Host's tool explanations
/// on or off; the transcripts present again.
pub fn toggle_explanations(app: &App) {
    let on = {
        let engine = app.engine.borrow();
        engine.tool_explanations_enabled(engine.selected_session())
    };
    app.engine.borrow_mut().set_tool_explanations_enabled(!on);
    if let Some(app) = crate::app() {
        crate::pump_now(&app);
    }
}

pub fn open_switcher(app: &App, window: &AppWindow) {
    {
        let mut state = app.switcher.borrow_mut();
        state.open = true;
        state.query.clear();
        state.selected.clear();
        state.restore_composer = app.active_report().composer_focused;
        state.contacts_only = false;
        state.recent_only = false;
        state.picker.clear();
        state.messages_only = false;
        state.tab = 0;
    }
    crate::search_view::forget_asked();
    window.set_switcher_tabs(ModelRc::default());
    window.set_switcher_note("".into());
    // i18n: Ctrl+K command palette, placeholder of the search field: what it finds
    window.set_switcher_placeholder(tr!("Agent, contact, setting or command").into());
    // i18n: Ctrl+K command palette, shown when nothing matches the search
    window.set_switcher_empty(tr!("No matching agent or contact").into());
    window.set_switcher_hint(
        // i18n: Ctrl+K command palette, the key hint line at the bottom; key names stay, the words say what each key does
        tr!("↑↓ move · Enter runs a command, switches a setting or lists its choices · Esc close").into(),
    );
    window.set_switcher_open(true);
    window.invoke_show_switcher();
    refresh_switcher(app, window);
}

/// Enter on a setting with choices: the switcher lists its options, the
/// current one marked; Escape goes back to everything.
pub fn open_picker(app: &App, window: &AppWindow, id: &str) {
    let label = crate::catalogue::setting(id).map_or_else(|| crate::catalogue::find(id).map_or_else(|| id.to_owned(), |e| e.label_text()), |s| s.label(app));
    {
        let mut state = app.switcher.borrow_mut();
        state.open = true;
        state.query.clear();
        state.selected.clear();
        state.picker = id.to_owned();
        // Settings can open this directly after a message or contact search.
        state.messages_only = false;
        state.contacts_only = false;
        state.recent_only = false;
        state.tab = 0;
    }
    window.set_switcher_tabs(ModelRc::default());
    // i18n: Ctrl+K, placeholder while a setting's options are listed; {} is the setting's name
    window.set_switcher_placeholder(tr!("{}: choose one", label).into());
    // i18n: Ctrl+K, shown when none of a setting's options matches the search
    window.set_switcher_empty(tr!("No matching choice").into());
    window.set_switcher_hint(if id == "reading-theme" && window.get_surface() == "settings" {
        // i18n: Settings theme picker, the keys below the list
        tr!("↑↓ move · Enter chooses · Esc close").into()
    } else {
        // i18n: Ctrl+K, the key hint line while a setting's options are listed
        tr!("↑↓ move · Enter chooses · Esc back to everything").into()
    });
    window.set_switcher_open(true);
    window.invoke_show_switcher();
    refresh_switcher(app, window);
    // The current option is where the keyboard starts.
    // The pill's word, in English or (once the switcher translates it) the app's language.
    // i18n: quick switcher, value pill on a row: this is the one in use now (adjective); the same word as the pill drawn by switcher.slint
    let current_word = tr!("Current");
    let current = app.switcher.borrow().items.iter().position(|i| i.value == "Current" || i.value == current_word.as_str());
    if let Some(index) = current {
        switcher_moved(app, window, index as i32);
    }
}

/// The Settings theme picker dismisses to its page. Other pickers go
/// back to the whole command list.
pub(super) fn close_picker(app: &App, window: &AppWindow) {
    if window.get_surface() == "settings" && app.switcher.borrow().picker == "reading-theme" {
        close_switcher(app, window, None);
        return;
    }
    app.switcher.borrow_mut().picker.clear();
    // i18n: Ctrl+K command palette, placeholder of the search field: what it finds
    window.set_switcher_placeholder(tr!("Agent, contact, setting or command").into());
    // i18n: Ctrl+K command palette, shown when nothing matches the search
    window.set_switcher_empty(tr!("No matching agent or contact").into());
    app.switcher.borrow_mut().query.clear();
    window.set_switcher_hint(
        // i18n: Ctrl+K command palette, the key hint line at the bottom; key names stay, the words say what each key does
        tr!("↑↓ move · Enter runs a command, switches a setting or lists its choices · Esc close").into(),
    );
    window.invoke_show_switcher();
    refresh_switcher(app, window);
}

/// The explorer's and the switcher's note while the agent list is stale,
/// and why (both empty while it is current).
pub fn roster_note(engine: &clarp_engine::Engine) -> (String, String) {
    let state = engine.roster_freshness();
    // A Host that cannot be reached has its own row under this note
    // ("{Host} isn't answering · since 09:14", host_down_view), which
    // opens its page; its chats stay, shown offline.
    (state.note(clarp_engine::roster_freshness::local_clock), state.detail())
}

/// Rebuilds the results (a query typed, or the roster changed while open).
pub fn refresh_switcher(app: &App, window: &AppWindow) {
    if !app.switcher.borrow().open {
        return;
    }
    let toggles = toggles(app);
    let (query, contacts_only, picker) = {
        let state = app.switcher.borrow();
        (state.query.clone(), state.contacts_only, state.picker.clone())
    };
    let (recent_only, messages_only) = (app.switcher.borrow().recent_only, app.switcher.borrow().messages_only);
    let mut note = String::new();
    let items = if !picker.is_empty() {
        switcher::picker(&picker, &crate::settings_view::choices(app, &picker), &query)
    } else if messages_only {
        // Ctrl+F: messages, and what was searched. A Host that searches
        // is asked once the typing pauses.
        crate::search_view::ask(app, &query);
        let found = crate::search_view::found(&mut app.engine.borrow_mut(), &query);
        note = found.note;
        window.set_switcher_empty(found.empty.into());
        // Its tabs: chats whose name matches, and the messages.
        let chats = if query.trim().is_empty() { Vec::new() } else { switcher::agents(&app.engine.borrow(), &query) };
        let tab = app.switcher.borrow().tab;
        let (items, counts) = crate::search_view::tabbed(tab, chats, found.items);
        window.set_switcher_tabs_more(counts.more);
        let language = clarp_core::i18n::current();
        let counts: Vec<slint::SharedString> = [counts.all, counts.chats, counts.messages].into_iter().map(|n| clarp_core::i18n::format::number(language, n as i64).into()).collect();
        crate::model_sync::sync_model_rc(&window.get_switcher_tabs(), counts, |m| window.set_switcher_tabs(m));
        window.set_switcher_tab(tab as i32);
        items
    } else if recent_only {
        switcher::recent(&app.engine.borrow(), &app.recent.borrow(), &query)
    } else {
        // Ctrl+K lists agents, contacts, commands and settings, never
        // messages: those are Ctrl+F's.
        if !contacts_only && query.trim().chars().count() >= crate::search_view::HINT_FROM {
            // i18n: command palette (Ctrl+K), note under the results pointing to message search; "Ctrl+Shift+F" is a key name
            note = clarp_core::tr!("Ctrl+Shift+F searches the messages of every chat.");
        }
        let settings: Vec<switcher::SettingRow> = crate::settings_view::rows(app)
            .into_iter()
            .map(|r| (r.kind.to_string(), r.id.to_string(), r.label.to_string(), r.detail.to_string(), r.on))
            .collect();
        switcher::results(&app.engine.borrow(), &query, toggles, contacts_only, switcher::settings(&settings))
    };
    // Agents and contacts come from the roster: say when it is stale.
    if picker.is_empty() && !messages_only {
        let (stale, _) = roster_note(&app.engine.borrow());
        if !stale.is_empty() {
            note = if note.is_empty() { stale } else { format!("{stale}. {note}") };
        }
    }
    window.set_switcher_note(note.into());
    // The commands' keys as the user bound them.
    let overrides = overrides(app);
    let items: Vec<switcher::Item> = items
        .into_iter()
        .map(|mut item| {
            if item.kind == switcher::Kind::Command && overrides.contains_key(&item.target) {
                item.key = ["pane", "main"].iter().find_map(|s| keymap::shown(s, &item.target, &overrides)).unwrap_or_default();
            }
            // A setting shows the keys of the actions that change it.
            if item.target.starts_with("settingrow:") || item.target.starts_with("settingpicker:") {
                let actions = crate::catalogue::find(item.entry).map_or(&[][..], |e| e.actions);
                item.key = actions.iter().find_map(|a| ["pane", "sidebar"].iter().find_map(|s| keymap::shown(s, a, &overrides))).unwrap_or_default();
            }
            item
        })
        .collect();
    let mut state = app.switcher.borrow_mut();
    let current = switcher::keep_selection(&items, &state.selected);
    state.selected = usize::try_from(current).ok().and_then(|i| items.get(i)).map(switcher::Item::key_of).unwrap_or_default();
    let rows: Vec<SwitcherRow> = items
        .iter()
        .map(|item| SwitcherRow {
            kind: match item.kind {
                switcher::Kind::Agent => "agent".into(),
                switcher::Kind::Contact => "contact".into(),
                switcher::Kind::Command => "command".into(),
                switcher::Kind::Message => "message".into(),
                switcher::Kind::Host => "host".into(),
            },
            snippet: if item.kind == switcher::Kind::Message { crate::view::styled(&item.detail, false) } else { slint::StyledText::default() },
            label: item.label.clone().into(),
            sample: match item.kind {
                switcher::Kind::Command if item.target == "settingpicker:reading-theme" => {
                    crate::catalogue::themes::sample(&app.engine.borrow().reading_theme())
                }
                switcher::Kind::Command => item.target.strip_prefix("settingpick:reading-theme:")
                    .map(crate::catalogue::themes::sample).unwrap_or_default(),
                _ => Default::default(),
            },
            // Under the label: an agent's state, else what it does.
            detail: if item.detail.is_empty() { item.description.clone() } else { item.detail.clone() }.into(),
            key: item.key.clone().into(),
            group: item.group.into(),
            value: item.value.clone().into(),
            // A setting with choices (a number's steps too): + and - step it.
            adjustable: item.target.starts_with("settingpicker:"),
        })
        .collect();
    state.items = items;
    drop(state);
    crate::model_sync::sync_model_rc(&window.get_switcher_rows(), rows, |m| window.set_switcher_rows(m));
    window.set_switcher_current(current);
}

/// The search page shows tab `tab` (0 All, 1 Chats, 2 Messages).
pub fn switcher_tab(app: &App, window: &AppWindow, tab: usize) {
    if !app.switcher.borrow().messages_only {
        return;
    }
    app.switcher.borrow_mut().tab = tab.min(crate::search_view::TABS - 1);
    app.switcher.borrow_mut().selected.clear();
    refresh_switcher(app, window);
}

pub fn switcher_moved(app: &App, window: &AppWindow, index: i32) {
    let mut state = app.switcher.borrow_mut();
    if let Some(item) = usize::try_from(index).ok().and_then(|i| state.items.get(i)) {
        state.selected = item.key_of();
        drop(state);
        window.set_switcher_current(index);
    }
}

/// Closes the switcher; the composer gets the keyboard back when it had it
/// (or `restore` says so).
pub fn close_switcher(app: &App, window: &AppWindow, restore: Option<bool>) {
    let restore = {
        let mut state = app.switcher.borrow_mut();
        state.open = false;
        restore.unwrap_or(state.restore_composer)
    };
    window.set_switcher_open(false);
    // Over Updates, Teams or Settings the keyboard goes back to that page:
    // the chats' composer is hidden there, and a key for it goes nowhere.
    if !surface_takes_keyboard(window) {
        if restore {
            app.focus_composer();
        } else {
            app.focus_transcript();
        }
    }
    show_hints(app, window);
}

/// Gives the keyboard to the page showing in place of the chats (Updates,
/// Teams, Settings); false while the chats show.
pub(super) fn surface_takes_keyboard(window: &AppWindow) -> bool {
    match window.get_surface().as_str() {
        "updates" => window.invoke_focus_updates(),
        "artifacts" => window.invoke_focus_artifacts_library(),
        "teams" => window.invoke_focus_teams(),
        "intentions" => window.invoke_focus_intentions(),
        "dashboards" => window.invoke_focus_dashboards(),
        "organization" => window.invoke_focus_organization(),
        "settings" => window.invoke_focus_settings(),
        _ => return false,
    }
    true
}

/// `+` or `-` on a setting in the switcher: it steps, and the switcher stays
/// open on it with its new value.
pub fn switcher_adjusted(app: &Rc<App>, window: &AppWindow, index: i32, delta: i32) {
    let Some(item) = usize::try_from(index).ok().and_then(|i| app.switcher.borrow().items.get(i).cloned()) else { return };
    let Some(id) = item.target.strip_prefix("settingpicker:") else { return };
    // A number steps from where it is; a choice to its next option.
    crate::settings_view::change(app, window, id, delta);
    refresh_switcher(app, window);
}

/// Enter on a row (QuickSwitcher.qml `choose`).
pub fn switcher_chosen(app: &Rc<App>, window: &AppWindow, index: i32) {
    let Some(item) = usize::try_from(index).ok().and_then(|i| app.switcher.borrow().items.get(i).cloned()) else { return };
    let mut restore = app.switcher.borrow().restore_composer;
    // Closed without moving the keyboard: the choice decides where it goes.
    app.switcher.borrow_mut().open = false;
    window.set_switcher_open(false);
    match item.kind {
        switcher::Kind::Agent => {
            if crate::launch_view::is_instant_open() {
                crate::launch_view::close_instant(app, window);
            }
            app.engine.borrow_mut().select(&item.target);
            pump_now(app);
            restore = true;
        }
        // ---- launch dialogs: a contact row starts that contact.
        switcher::Kind::Contact => {
            if crate::launch_view::is_instant_open() {
                crate::launch_view::close_instant(app, window);
            }
            window.set_surface("chats".into());
            app.engine.borrow_mut().quick_start_contact(&item.target, "", "", "");
            pump_now(app);
            restore = true;
        }
        // Message search stays open on its words while older messages load.
        switcher::Kind::Command if item.target == crate::search_view::LOAD_OLDER => {
            app.switcher.borrow_mut().open = true;
            window.set_switcher_open(true);
            crate::search_view::load_older(app);
            refresh_switcher(app, window);
            return;
        }
        // All's "See all chats": the Chats tab.
        switcher::Kind::Command if item.target == crate::search_view::SEE_ALL_CHATS => {
            app.switcher.borrow_mut().open = true;
            window.set_switcher_open(true);
            switcher_tab(app, window, 1);
            return;
        }
        // So does "Load more": the Hosts' next page comes in under it.
        switcher::Kind::Command if item.target == crate::search_view::LOAD_MORE => {
            app.switcher.borrow_mut().open = true;
            window.set_switcher_open(true);
            crate::search_view::load_more(app);
            refresh_switcher(app, window);
            return;
        }
        // Picking over Settings returns the keyboard to the same row.
        switcher::Kind::Command if item.target.starts_with("settingpick:reading-theme:") && window.get_surface() == "settings" => {
            run(app, window, &item.target);
            window.invoke_focus_settings();
            show_hints(app, window);
            return;
        }
        // The picker keeps the keyboard in its search.
        switcher::Kind::Command if item.target == "choose-font" => {
            crate::font_view::open(app, window);
            return;
        }
        // The editor takes focus. Do not restore the composer behind it.
        switcher::Kind::Command if item.target == "theme-studio" => {
            run(app, window, &item.target);
            return;
        }
        switcher::Kind::Command if item.target.starts_with("settingpicker:") => {
            open_picker(app, window, item.target.trim_start_matches("settingpicker:"));
            return;
        }
        // A saved Host: connect to it with its device token from the keyring
        // (or the local token for a Host on this machine).
        switcher::Kind::Host => {
            app.engine.borrow_mut().connect_to_server(&item.target, "");
            pump_now(app);
            restore = false;
        }
        // A message: its chat, scrolled to it, the transcript keeping the
        // keyboard to read around it.
        // The find bar shows there with the words that found it.
        switcher::Kind::Message => {
            let query = app.switcher.borrow().query.clone();
            crate::search_view::jump(app, &item.target);
            if let Some((session, id)) = crate::search_view::split(&item.target) {
                crate::find_view::open_at(app, window, &query, session, id);
            }
            restore = false;
        }
        // The panel keeps the keyboard.
        switcher::Kind::Command if item.target == "agent-processes" => {
            run(app, window, &item.target);
            crate::processes_view::set_origin(restore);
            return;
        }
        // The profile keeps the keyboard; closing it gives the keyboard
        // back where it was before the switcher.
        switcher::Kind::Command if item.target == "agent-profile" => {
            run(app, window, &item.target);
            crate::profile_view::set_origin(if restore { "composer" } else { "pane" });
            show_hints(app, window);
            return;
        }
        switcher::Kind::Command if item.target == "new-contact" => {
            crate::launch_view::open_contacts(app, window, Some(restore));
            return;
        }
        switcher::Kind::Command => {
            let leaves = ["quick-new-agent", "rename-agent", "new", "connection", "orchestrator", "updates", "artifacts-library", "teams", "intentions", "dashboards", "organization", "settings"];
            if leaves.contains(&item.target.as_str()) {
                restore = false;
            }
            if !run(app, window, &item.target) {
                eprintln!("clarp-slint: {} is not available yet", item.target);
            }
            if item.target == "new" && crate::launch_view::is_instant_open() {
                restore = true;
            }
        }
    }
    if restore {
        app.focus_composer();
    } else if !window.get_switcher_open() {
        app.focus_transcript();
    }
    show_hints(app, window);
}

pub(super) fn apply_setting(app: &App, window: &AppWindow, action: &str) {
    let setting = action.trim_start_matches("setting:");
    if let Some(mode) = setting.strip_prefix("activity:").and_then(|m| m.parse::<i32>().ok()) {
        app.engine.borrow_mut().set_activity_mode(mode);
    } else if let Some(theme) = setting.strip_prefix("reading:") {
        app.engine.borrow_mut().set_reading_theme(theme);
    } else {
        match setting {
            "showWhenReady" => {
                let value = app.engine.borrow().show_when_ready();
                app.engine.borrow_mut().set_show_when_ready(!value);
            }
            "sharedFilesystem" => {
                let value = app.engine.borrow().shared_filesystem();
                app.engine.borrow_mut().set_shared_filesystem(!value);
            }
            "timestampsVisible" | "workspaceBarVisible" => {
                let (key, value) = {
                    let mut prefs = app.prefs.borrow_mut();
                    if setting == "timestampsVisible" {
                        prefs.timestamps = !prefs.timestamps;
                        ("conversation/timestampsVisible", prefs.timestamps)
                    } else {
                        prefs.workspace_bar = !prefs.workspace_bar;
                        ("appearance/workspaceBar", prefs.workspace_bar)
                    }
                };
                app.engine.borrow_mut().settings_mut().set(key, value);
                app.rebuild_transcripts();
                app.refresh(&[Change::Panes, Change::Preferences]);
            }
            other => eprintln!("clarp-slint: unknown setting {other}"),
        }
    }
    let _ = window;
}

// ---- dialogs -----------------------------------------------------------------

pub fn open_overlay(app: &App, window: &AppWindow, name: &str) {
    app.auto_connection_page.set(false);
    let previous = std::mem::replace(&mut *app.overlay.borrow_mut(), name.to_owned());
    if previous == "connection" && !window.get_repair_target().is_empty() {
        app.engine.borrow_mut().cancel_peer_repair(&window.get_repair_target());
    }
    if previous == "report" && name != "report" {
        app.engine.borrow_mut().set_artifact_in_view(None);
    }
    window.set_overlay(name.into());
    crate::artifact_panel::sync_webview(app, window);
    show_hints(app, window);
    crate::motion::sync(app, window);
}

/// Closes the dialog; the surface under it (the active pane's composer on
/// the chats) gets the keyboard back.
pub fn close_overlay(app: &App, window: &AppWindow) {
    let closed = std::mem::take(&mut *app.overlay.borrow_mut());
    window.set_overlay("".into());
    crate::stories_view::on_overlay_closed(&closed);
    crate::artifact_panel::on_overlay_closed(window, &closed);
    crate::artifact_panel::sync_webview(app, window);
    crate::motion::sync(app, window);
    if closed == "connection" && !window.get_repair_target().is_empty() {
        app.engine.borrow_mut().cancel_peer_repair(&window.get_repair_target());
    }
    if closed == "report" {
        app.engine.borrow_mut().set_artifact_in_view(None);
    }
    // A viewer opened from an agent's publications goes back to them.
    if crate::publications_view::give_back(app, window, &closed) {
        show_hints(app, window);
        return;
    }
    if closed == crate::help_view::OVERLAY && crate::help_view::give_back(app, window) {
        show_hints(app, window);
        return;
    }
    if closed == crate::processes_view::OVERLAY && crate::processes_view::give_back(app, window) {
        show_hints(app, window);
        return;
    }
    // The profile gives the keyboard back where it was when it opened.
    if closed == "profile" && crate::profile_view::give_back(app, window) {
        show_hints(app, window);
        return;
    }
    // A viewer opened from a card gives the keyboard back to the chat, on
    // that card.
    if crate::artifacts_view::take_return() && window.get_surface() == "chats" {
        crate::artifacts_view::wake_tracking();
        app.focus_transcript();
        show_hints(app, window);
        return;
    }
    // ---- updates and teams
    if !surface_takes_keyboard(window) {
        app.focus_composer();
    }
    show_hints(app, window);
}

pub fn save_overrides(app: &App, overrides: &keymap::Overrides) {
    app.engine.borrow_mut().settings_mut().set("keymap/bindings", keymap::to_settings(overrides));
}

pub fn keymap_import(app: &App, window: &AppWindow, text: &str) {
    let bridge = window.global::<crate::KeymapBridge>();
    match keymap::import(text) {
        Ok(next) => {
            save_overrides(app, &next);
            bridge.set_error("".into());
            bridge.set_profile(keymap::export(&next).into());
            crate::keymap_view::imported(app, window);
        }
        Err(error) => bridge.set_error(error.into()),
    }
}

/// The keys spelled outside the shortcut bar (the banners'), as the user
/// bound them.
pub fn refresh_keys(app: &App, window: &AppWindow) {
    let overrides = overrides(app);
    let shown = |actions: &[&str]| actions.iter().find_map(|a| keymap::shown("pane", a, &overrides)).unwrap_or_default();
    window.set_error_dismiss_key(shown(&["dismiss-error", "escape"]).into());
    window.set_save_warning_dismiss_key(shown(&["dismiss-layout-warning", "escape"]).into());
    window.set_save_warning_keep_key(shown(&["keep-layout"]).into());
    // The composer's Stop and jump-to-latest buttons name their keys.
    let keys = window.global::<crate::ComposerKeys>();
    keys.set_stop(shown(&["stop-agent"]).into());
    keys.set_latest(shown(&["jump-latest"]).into());
    keys.set_send_now(shown(&["send-queued"]).into());
}

pub fn keymap_export(app: &App, window: &AppWindow) {
    window.global::<crate::KeymapBridge>().set_profile(keymap::export(&overrides(app)).into());
}
