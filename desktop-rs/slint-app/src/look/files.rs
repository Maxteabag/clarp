//! Confirmations, settings-file export/import/watch/reload, bridge wiring, and catalogue preferences.

use std::rc::Rc;

use clarp_core::prefs::{self, Spec};
use clarp_core::tr;
use slint::ComponentHandle;

use super::*;
use crate::{App, AppWindow, PrefEditor};

// i18n-screen: settings

// ---- confirmations (Settings → Confirm stop and release)

/// Whether `action` waits for a yes first; asks when it does.
pub fn confirm_first(app: &Rc<App>, window: &AppWindow, action: &str) -> bool {
    if !matches!(action, "stop-agent" | "release-agent") || !prefs::flag(app.engine.borrow().settings(), "confirmstop") {
        return false;
    }
    if CONFIRMED.with(Cell::take) {
        return false;
    }
    let name = {
        let engine = app.engine.borrow();
        engine.chat_name(engine.selected_session())
    };
    let editor = window.global::<PrefEditor>();
    let (title, message, verb, danger) = if action == "stop-agent" {
        // i18n: confirmation title before stopping an agent's turn; {} is the agent's name
        let title = tr!("Stop {}?", name);
        // i18n: confirmation message before stopping an agent's turn
        (title, tr!("It stops what it is doing now; the chat stays."), tr!("Stop"), true)
    } else {
        // i18n: confirmation title before releasing an agent (ending its session, freeing its contact); {} is the agent's name
        let title = tr!("Release {}?", name);
        // i18n: confirmation message before releasing an agent
        (title, tr!("The agent's session ends and its contact is free again."), tr!("Release"), true)
    };
    editor.set_confirm_title(title.into());
    editor.set_confirm_message(message.into());
    editor.set_confirm_verb(verb.into());
    editor.set_confirm_danger(danger);
    CONFIRMING.with(|c| *c.borrow_mut() = action.to_owned());
    CONFIRMING_CB.with(|c| c.borrow_mut().take());
    crate::commands::open_overlay(app, window, CONFIRM);
    editor.set_confirm_request(editor.get_confirm_request() + 1);
    true
}

/// Shows the native confirmation modal and runs `on_confirm` only when the user approves.
pub fn confirm_callback(
    app: &Rc<App>,
    window: &AppWindow,
    title: String,
    message: String,
    verb: String,
    danger: bool,
    on_confirm: impl FnOnce(&Rc<App>, &AppWindow) + 'static,
) {
    let editor = window.global::<PrefEditor>();
    editor.set_confirm_title(title.into());
    editor.set_confirm_message(message.into());
    editor.set_confirm_verb(verb.into());
    editor.set_confirm_danger(danger);
    CONFIRMING.with(|c| c.borrow_mut().clear());
    CONFIRMING_CB.with(|c| *c.borrow_mut() = Some(Box::new(on_confirm)));
    crate::commands::open_overlay(app, window, CONFIRM);
    editor.set_confirm_request(editor.get_confirm_request() + 1);
}

fn confirmed(app: &Rc<App>, window: &AppWindow) {
    let cb = CONFIRMING_CB.with(|c| c.borrow_mut().take());
    let action = CONFIRMING.with(|c| std::mem::take(&mut *c.borrow_mut()));
    crate::commands::close_overlay(app, window);
    if let Some(cb) = cb {
        cb(app, window);
        return;
    }
    if action.is_empty() {
        return;
    }
    CONFIRMED.with(|c| c.set(true));
    if !crate::commands::run(app, window, &action) {
        eprintln!("clarp-slint: {action} is not available now");
    }
    CONFIRMED.with(|c| c.set(false));
}

// ---- the settings file

/// Writes the schema and reference beside the settings file and points the
/// file at the schema, so an editor explains and checks every setting.
fn document(path: &std::path::Path, app: &App) -> Result<(), String> {
    let folder = path.parent().ok_or("the settings file has no folder")?;
    std::fs::create_dir_all(folder).map_err(|e| format!("{}: {e}", folder.display()))?;
    let schema = serde_json::to_string_pretty(&prefs::schema()).map_err(|e| e.to_string())?;
    std::fs::write(folder.join("settings.schema.json"), schema).map_err(|e| format!("schema: {e}"))?;
    std::fs::write(folder.join("settings-reference.md"), prefs::reference()).map_err(|e| format!("reference: {e}"))?;
    if app.engine.borrow().settings().get("$schema").is_none() {
        app.engine.borrow_mut().settings_mut().set("$schema", "./settings.schema.json");
    }
    Ok(())
}

/// Opens the settings file in `$VISUAL`/`$EDITOR` (in the default
/// terminal), else with the desktop's app for JSON. Checks record it
/// instead (`CLARP_TEST_TERMINAL_LOG`, `CLARP_TEST_OPEN_URL`).
pub(crate) fn edit_file(app: &App) -> bool {
    let Some(path) = app.engine.borrow().settings().path().map(std::path::Path::to_path_buf) else {
        // i18n: settings notice: there is no settings file to open (CLARP_SETTINGS=off stays as it is)
        notice(vec![tr!("Settings are kept in memory only (CLARP_SETTINGS=off): there is no file to edit")]);
        return false;
    };
    if let Err(error) = document(&path, app) {
        // i18n: settings notice: the reference file beside the settings could not be written; {} is the reason
        notice(vec![tr!("could not write the settings reference: {}", error)]);
    }
    let editor = std::env::var("VISUAL").ok().filter(|e| !e.trim().is_empty()).or_else(|| std::env::var("EDITOR").ok().filter(|e| !e.trim().is_empty()));
    let file = path.to_string_lossy().into_owned();
    let folder = path.parent().map(|p| p.to_string_lossy().into_owned()).unwrap_or_else(|| "/".into());
    let opened = match editor {
        Some(editor) => {
            let script = format!("exec {editor} \"$1\"");
            let command: Vec<String> = vec!["sh".into(), "-c".into(), script, "sh".into(), file.clone()];
            let xdg = clarp_core::links::find_executable("xdg-terminal-exec").is_some();
            let (program, arguments) = clarp_core::links::terminal_command(xdg, "Pod settings", &folder, &command);
            let launcher = clarp_engine::lifecycle::default_terminal_launcher();
            launcher(&clarp_engine::lifecycle::TerminalCommand { program: program.clone(), arguments, directory: folder })
                // i18n: settings notice: the terminal to edit the settings file did not start; {0} is the program, {1} the reason
                .map_err(|e| tr!("could not start {0}: {1}", program, e))
        }
        None => crate::view::open_file(&path),
    };
    match opened {
        Ok(()) => {
            // i18n: settings notice after opening the settings file in an editor; {} is the file's path
            notice(vec![tr!("Editing {}: saved changes apply at once", file)]);
            true
        }
        Err(error) => {
            notice(vec![error]);
            false
        }
    }
}

/// Where an export goes: `~/Downloads/pod-settings.json` (or the home
/// folder without a Downloads folder).
pub(crate) fn export_path() -> std::path::PathBuf {
    let home = std::env::var_os("HOME").map(std::path::PathBuf::from).unwrap_or_else(|| "/tmp".into());
    let downloads = home.join("Downloads");
    if downloads.is_dir() { downloads } else { home }.join("pod-settings.json")
}

pub(crate) fn export(app: &Rc<App>, window: &AppWindow) -> bool {
    let path = export_path();
    let text = match serde_json::to_string_pretty(&prefs::export(app.engine.borrow().settings())) {
        Ok(text) => text,
        Err(error) => {
            // i18n: settings notice: the settings could not be exported; {} is the reason
            notice(vec![tr!("could not export: {}", error)]);
            return false;
        }
    };
    let written = std::fs::write(&path, text + "\n");
    notice(vec![match &written {
        // i18n: settings notice: the settings were saved to a file; {} is its path
        Ok(()) => tr!("Exported to {}", path.display()),
        // i18n: settings notice: the settings could not be saved to a file; {0} is its path, {1} the reason
        Err(error) => tr!("could not export to {0}: {1}", path.display(), error),
    }]);
    refresh_views(app, window);
    written.is_ok()
}

pub(super) fn import(app: &Rc<App>, window: &AppWindow, path: &str) -> bool {
    let path = path.trim();
    let path = match path.strip_prefix("~/") {
        Some(rest) => std::env::var_os("HOME").map(std::path::PathBuf::from).unwrap_or_default().join(rest),
        None => std::path::PathBuf::from(path),
    };
    // i18n: settings import error: the file could not be read; {0} is its path, {1} the reason
    let file = std::fs::read_to_string(&path).map_err(|e| tr!("cannot read {0}: {1}", path.display(), e)).and_then(|text| {
        // i18n: settings import error: the file is not JSON; {0} is its path, {1} the parser's reason
        serde_json::from_str::<Value>(&text).map_err(|e| tr!("{0} is not valid JSON: {1}", path.display(), e))
    });
    let file = match file {
        Ok(file) => file,
        Err(error) => {
            window.global::<PrefEditor>().set_error(error.into());
            return false;
        }
    };
    let (applied, problems) = prefs::import(app.engine.borrow_mut().settings_mut(), &file);
    // i18n: settings notice after an import: how many settings were applied; {n} is the count, {0} the file's path
    let mut lines = vec![tr!("Imported {n} setting from {0}" | "Imported {n} settings from {0}" % applied, path.display())];
    lines.extend(problems);
    notice(lines);
    everything_changed(app, window);
    true
}

/// Watches the settings file: an edit (by hand, or another window) is
/// read again and applied; a broken file is reported and changes nothing.
pub fn watch(app: &Rc<App>) {
    let Some(path) = app.engine.borrow().settings().path().map(std::path::Path::to_path_buf) else { return };
    // Include the inode on Unix so a same-length atomic replacement is
    // visible even when the filesystem rounds modification timestamps.
    #[cfg(unix)]
    let inode = Cell::new(None);
    // Cover a replacement between loading the settings and wiring the UI.
    let first = Cell::new(true);
    let timer = slint::Timer::default();
    timer.start(slint::TimerMode::Repeated, std::time::Duration::from_secs(2), move || {
        let metadata = std::fs::metadata(&path).ok();
        let now = metadata.as_ref().and_then(|m| Some((m.modified().ok()?, m.len())));
        let changed = first.replace(false) || SEEN.with(|s| *s.borrow() != now);
        #[cfg(unix)]
        let changed = {
            let id = metadata.as_ref().map(std::os::unix::fs::MetadataExt::ino);
            inode.replace(id) != id || changed
        };
        SEEN.with(|s| *s.borrow_mut() = now);
        crate::with_window(|app, window| {
            if changed || app.engine.borrow().settings().has_pending_theme() {
                reload(app, window);
            }
        });
    });
    WATCH.with(|w| *w.borrow_mut() = Some(timer));
}

/// Reads the settings file again and applies what changed.
pub fn reload(app: &Rc<App>, window: &AppWindow) {
    let result = app.engine.borrow_mut().settings_mut().reload();
    match result {
        // Our own save, or a file mended back to what was applied: only a
        // report of a broken file needs clearing.
        Ok(keys) if keys.is_empty() => {
            if BROKEN.with(|b| b.replace(false)) {
                notice(prefs::problems(app.engine.borrow().settings()));
                refresh_views(app, window);
            }
        }
        Ok(keys) => {
            BROKEN.with(|b| b.set(false));
            // Settings has already restored the slot, including a first
            // custom selection adopted during an unrelated local save.
            dismiss_stale_editor(app, window);
            let problems = prefs::problems(app.engine.borrow().settings());
            eprintln!("clarp-slint: settings file changed: {}", keys.join(", "));
            notice(problems);
            everything_changed(app, window);
        }
        Err(error) => {
            BROKEN.with(|b| b.set(true));
            notice(vec![error]);
            refresh_views(app, window);
        }
    }
}

/// Connects the `PrefEditor` global, applies the settings once and starts
/// watching their file.
pub fn wire(app: &Rc<App>, window: &AppWindow) {
    use crate::with_window;
    let editor = window.global::<PrefEditor>();
    editor.on_edited(|text| with_window(|app, window| preview(app, window, &text)));
    editor.on_accept(|| with_window(accept_editor));
    editor.on_cancel(|| with_window(cancel_editor));
    editor.on_picked(|hex| {
        with_window(|app, window| {
            window.global::<PrefEditor>().set_text(hex.clone());
            preview(app, window, &hex);
        })
    });
    editor.on_reset(|| with_window(reset_editor));
    editor.on_confirmed(|| with_window(confirmed));
    window.global::<Look>().on_zoom_by(|delta| {
        // Ctrl+wheel: the chats resizing with the text are the user's.
        crate::scroll_journal::input_all();
        with_window(|app, window| {
            step_setting(app, window, "chatzoom", delta);
        })
    });
    let problems = prefs::problems(app.engine.borrow().settings());
    if !problems.is_empty() {
        notice(problems);
    }
    SCALE.with(|s| s.set(prefs::number_of(app.engine.borrow().settings(), "uiscale") as f32));
    apply(app, window);
    crate::view::apply_app_theme(app, window);
    watch(app);
}

// ---- the catalogue: every preference registered as a setting

/// The preferences the catalogue registers itself (its own rows, choices
/// and pickers), by its id: `:set`, the settings file, export and reset
/// still know them by their names here.
pub const CATALOGUED: &[(&str, &str)] = &[
    ("timestamps", "timestamps"),
    ("showwhenready", "show-when-ready"),
    ("reducedmotion", "reduced-motion"),
    ("sendanimation", "send-animation"),
    ("toolactivity", "activity"),
    ("tooldetail", "tool-detail"),
    ("startupnewagent", "new-agent-on-startup"),
    ("anonymousagents", "anonymous-agents"),
    ("navrail", "nav-rail"),
    ("compactexplorer", "compact-explorer"),
    ("avatarsize", "avatar-size"),
    ("previewonmove", "live-preview"),
    ("workspacebar", "workspace-bar"),
    ("shortcutbar", "shortcut-bar"),
    ("minimalui", "minimal-ui"),
    ("readingtheme", "reading-theme"),
    ("uiscale", "ui-scale"),
    ("spokenreplies", "spoken-replies"),
    ("pausemobile", "pause-mobile-push"),
    ("notifyreplies", "desktop-notifications"),
    ("notifysound", "notification-sound"),
    ("doublepress", "double-press"),
    ("interactionmode", "interaction-mode"),
    ("inpanelwebview", "in-panel-webview"),
    ("attentionnumbers", "attention-numbers"),
    ("fontsize", "font-size"),
];

/// The preference a settings row or catalogue setting is (its own name, or
/// the catalogue's id for one it registers itself).
pub fn pref_of(id: &str) -> Option<&'static Spec> {
    match CATALOGUED.iter().find(|(_, catalogue)| *catalogue == id) {
        Some((name, _)) => prefs::find(name),
        None if CATALOGUED.iter().any(|(name, _)| *name == id) => None,
        None => prefs::specs().iter().find(|s| s.name == id),
    }
}

/// A preference set from its text (a choice's value, a number), as the
/// catalogue's controls and `:set` do, then shown everywhere.
pub fn set_pref(app: &Rc<App>, window: &AppWindow, name: &str, text: &str) {
    let result = prefs::set_text(app.engine.borrow_mut().settings_mut(), name, text);
    match result {
        Ok(spec) => changed(app, window, spec),
        Err(error) => notice(vec![error]),
    }
}
