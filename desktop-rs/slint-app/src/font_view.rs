//! The font picker (Settings → Font, Ctrl+K "Choose font…"): the installed
//! families beside the chat, which shows the current one as the keyboard
//! moves. Enter keeps it as the reading theme's own font, Escape puts back
//! what was there, Ctrl+R returns to the theme's default. The choice is the
//! theme's alone: every theme remembers its own.

use std::cell::RefCell;
use std::rc::Rc;

use clarp_core::reading_theme::{self as reading, FontFamily, FontOverride};
use clarp_core::settings::FontEdit;
use slint::ComponentHandle;

use crate::{App, AppWindow, FontBridge, FontItem, FontKey, Hint, commands};
use clarp_core::tr;

// i18n-screen: font picker

pub const OVERLAY: &str = "fonts";

#[derive(Default)]
struct Picker {
    edit: Option<FontEdit>,
    theme: String,
    /// The theme's own font when the picker opened (Escape returns to it).
    saved: Option<FontOverride>,
    fonts: Vec<FontFamily>,
    query: String,
    monospace_only: bool,
    /// The families the query and the filter leave.
    shown: Vec<FontFamily>,
    current: usize,
    /// The size being previewed (None: the theme's).
    size: Option<f64>,
    /// The surface it was opened from, to go back to.
    from: String,
}

thread_local! {
    static PICKER: RefCell<Picker> = RefCell::new(Picker::default());
}

/// The picker's keys: (keys shown, label, action, chords).
const KEYS: &[(&str, &str, &str, &[&str])] = &[
    ("↑↓", "Move", "move", &["Up", "Down"]),
    ("Enter", "Choose", "choose", &["Return"]),
    ("Ctrl+M", "Monospace only", "monospace", &["Ctrl+M"]),
    ("Ctrl+↑↓", "Size", "size", &["Ctrl+Up", "Ctrl+Down"]),
    ("Ctrl+R", "Theme default", "reset", &["Ctrl+R"]),
    ("Esc", "Cancel", "cancel", &["Escape"]),
];

/// A picker key's label (`KEYS`) in the app's language.
fn key_label(action: &str, english: &str) -> String {
    match action {
        // i18n: shortcut bar label: moves the selection (imperative verb)
        "move" => tr!("verb" => "Move"),
        // i18n: font picker, shortcut bar label: Enter takes the font (imperative verb)
        "choose" => tr!("verb" => "Choose"),
        // i18n: font picker, shortcut bar label: list only fixed-width fonts
        "monospace" => tr!("Monospace only"),
        // i18n: font picker, shortcut bar label: Ctrl+arrows change the size (noun)
        "size" => tr!("font" => "Size"),
        // i18n: font picker, shortcut bar label: back to the theme's own font
        "reset" => tr!("Theme default"),
        // i18n: shortcut bar label: cancels the confirmation (imperative verb)
        "cancel" => tr!("verb" => "Cancel"),
        _ => english.to_owned(),
    }
}

pub fn is_open() -> bool {
    PICKER.with_borrow(|p| p.edit.is_some())
}

fn stale(p: &Picker, app: &App) -> bool {
    p.edit.as_ref().is_some_and(|edit| {
        let engine = app.engine.borrow();
        engine.reading_theme() != p.theme || !edit.is_current(engine.settings())
    })
}

pub(crate) fn dismiss_stale(app: &Rc<App>, window: &AppWindow) {
    if PICKER.with_borrow(|p| stale(p, app)) {
        finish(app, window, Finish::Cancel);
    }
}

/// The font the chat shows while the picker is open: the current family
/// and size.
pub fn previewed() -> Option<FontOverride> {
    PICKER.with(|p| {
        let p = p.borrow();
        if p.edit.is_none() || stale(&p, crate::app().as_deref()?) {
            return None;
        }
        let family = match p.shown.get(p.current) {
            Some(font) => font.name.clone(),
            None => p.saved.as_ref().map(|s| s.family.clone()).unwrap_or_default(),
        };
        Some(FontOverride { family, size: p.size })
    })
}

fn theme_size(theme: &str) -> f64 {
    reading::effective(theme).get("fontPixelSize").and_then(serde_json::Value::as_f64).unwrap_or(15.0)
}

/// Opens the picker for the current theme, on the family it uses now.
pub fn open(app: &Rc<App>, window: &AppWindow) {
    let (theme, saved, edit) = {
        let engine = app.engine.borrow();
        let theme = engine.reading_theme();
        let saved = engine.font_override(&theme);
        let edit = FontEdit::new(engine.settings(), &theme);
        (theme, saved, edit)
    };
    let fonts = crate::view::font_list();
    let using = crate::view::resolved_font(&reading::effective(&theme), saved.as_ref()).family;
    let from = window.get_surface().to_string();
    PICKER.with(|p| {
        let mut p = p.borrow_mut();
        *p = Picker { edit: Some(edit), theme, size: saved.as_ref().and_then(|s| s.size), saved, fonts, from, ..Picker::default() };
        filter(&mut p, Some(&using));
    });
    // The chat shows the font as it changes.
    if window.get_surface() != "chats" {
        window.set_surface("chats".into());
    }
    commands::open_overlay(app, window, OVERLAY);
    window.invoke_open_font_picker();
    show(app, window);
}

/// The families the query and the filter leave, on `keep` if it is one.
fn filter(p: &mut Picker, keep: Option<&str>) {
    let keep = keep.map(str::to_owned).or_else(|| p.shown.get(p.current).map(|f| f.name.clone()));
    p.shown = reading::filter_fonts(&p.fonts, &p.query, p.monospace_only).into_iter().cloned().collect();
    p.current = keep.and_then(|name| p.shown.iter().position(|f| f.name == name)).unwrap_or(0);
}

/// Shows the picker's state and the chat in the current font.
fn show(app: &App, window: &AppWindow) {
    let bridge = window.global::<FontBridge>();
    PICKER.with(|p| {
        let p = p.borrow();
        let label = clarp_core::reading_theme::local(reading::effective(&p.theme).get("label").and_then(serde_json::Value::as_str).unwrap_or_default());
        // i18n: font picker title; {} is the reading theme's name
        bridge.set_title(tr!("Font · {} theme", label).into());
        let saved = p.saved.as_ref().map(|s| s.family.as_str()).unwrap_or_default();
        let items: Vec<FontItem> =
            p.shown.iter().map(|f| FontItem { name: f.name.as_str().into(), monospace: f.monospace, saved: f.name == saved }).collect();
        crate::model_sync::sync_model_rc(&bridge.get_fonts(), items, |m| bridge.set_fonts(m));
        bridge.set_current(if p.shown.is_empty() { -1 } else { p.current as i32 });
        bridge.set_monospace_only(p.monospace_only);
        let default = theme_size(&p.theme);
        let size = match p.size {
            // i18n: font picker, the chosen size and the theme's own; {0} the chosen size, {1} the theme's (pixels)
            Some(size) if size != default => tr!("{0} px (theme {1} px)", size, default),
            // i18n: font picker, the size in pixels; {} is the number
            _ => tr!("{} px", default),
        };
        bridge.set_size_text(size.into());
        let missing = p.saved.as_ref().filter(|s| !s.family.is_empty() && !p.fonts.iter().any(|f| f.name == s.family));
        // i18n: font picker note: the saved font is missing on this computer; {} is the font's name
        bridge.set_note(missing.map_or_else(String::new, |s| tr!("{} is not installed; the theme's own font is used", s.family)).into());
        let theme_font = crate::view::theme_font(&reading::effective(&p.theme));
        let keys: Vec<FontKey> = KEYS
            .iter()
            .map(|(keys, label, action, _)| FontKey {
                keys: (*keys).into(),
                label: (if *action == "reset" {
                    // i18n: font picker, button: back to the theme's font and size; {0} the font's name, {1} its size in pixels
                    tr!("Reset to theme default ({0} {1} px)", theme_font, default)
                } else {
                    key_label(action, label)
                })
                .into(),
                action: (*action).into(),
            })
            .filter(|k| k.action != "move")
            .collect();
        crate::model_sync::sync_model_rc(&bridge.get_actions(), keys, |m| bridge.set_actions(m));
    });
    crate::view::apply_app_theme(app, window);
}

/// The shortcut bar while the picker has the keyboard.
pub fn hints() -> Vec<Hint> {
    KEYS.iter().map(|(keys, label, action, _)| Hint { keys: (*keys).into(), label: key_label(action, label).into() }).collect()
}

/// A key while the picker is open: true when it was the picker's (letters
/// type into the search).
pub fn key(app: &Rc<App>, window: &AppWindow, chord: &str) -> bool {
    let action = match chord {
        "Up" => "up",
        "Down" => "down",
        "PageUp" => "page-up",
        "PageDown" => "page-down",
        "Ctrl+Home" => "first",
        "Ctrl+End" => "last",
        "Ctrl+Up" => "larger",
        "Ctrl+Down" => "smaller",
        _ => match KEYS.iter().find(|(_, _, _, chords)| chords.contains(&chord)) {
            Some((_, _, action, _)) => *action,
            None => return false,
        },
    };
    act(app, window, action);
    true
}

/// Runs one of the picker's actions (a key, or a click on its hint).
pub fn act(app: &Rc<App>, window: &AppWindow, action: &str) {
    if !is_open() {
        return;
    }
    match action {
        "choose" => return finish(app, window, Finish::Choose),
        "cancel" => {
            finish(app, window, Finish::Cancel);
            return crate::look::reload(app, window);
        }
        "reset" => return finish(app, window, Finish::Reset),
        "up" => step(-1),
        "down" => step(1),
        "page-up" => step(-10),
        "page-down" => step(10),
        "first" => step(i64::MIN / 2),
        "last" => step(i64::MAX / 2),
        "monospace" => PICKER.with(|p| {
            let mut p = p.borrow_mut();
            p.monospace_only = !p.monospace_only;
            filter(&mut p, None);
        }),
        "larger" | "smaller" | "size" => PICKER.with(|p| {
            let mut p = p.borrow_mut();
            let current = p.size.unwrap_or_else(|| theme_size(&p.theme));
            let next = (current + if action == "smaller" { -1.0 } else { 1.0 }).clamp(9.0, 40.0);
            p.size = if next == theme_size(&p.theme) { None } else { Some(next) };
        }),
        other => {
            eprintln!("clarp-slint: the font picker has no action {other}");
            return;
        }
    }
    show(app, window);
}

/// Moves the current family by `delta`, within the list.
fn step(delta: i64) {
    PICKER.with(|p| {
        let mut p = p.borrow_mut();
        let last = p.shown.len().saturating_sub(1) as i64;
        p.current = (p.current as i64).saturating_add(delta).clamp(0, last) as usize;
    });
}

/// The search text changed.
pub fn edited(app: &Rc<App>, window: &AppWindow, text: &str) {
    PICKER.with(|p| {
        let mut p = p.borrow_mut();
        p.query = text.to_owned();
        // The first match is the one to look at.
        filter(&mut p, Some(""));
    });
    show(app, window);
}

/// A click on a family.
pub fn moved(app: &Rc<App>, window: &AppWindow, index: i32) {
    PICKER.with(|p| {
        let mut p = p.borrow_mut();
        if let Some(index) = usize::try_from(index).ok().filter(|i| *i < p.shown.len()) {
            p.current = index;
        }
    });
    show(app, window);
}

enum Finish {
    Choose,
    Cancel,
    Reset,
}

fn finish(app: &Rc<App>, window: &AppWindow, how: Finish) {
    let (edit, value, from) = PICKER.with(|p| {
        let mut p = p.borrow_mut();
        let value = match how {
            Finish::Choose => {
                let family = p.shown.get(p.current).map(|f| f.name.clone()).or_else(|| p.saved.as_ref().map(|s| s.family.clone())).unwrap_or_default();
                Some(FontOverride { family, size: p.size }).filter(|v| !v.family.is_empty() || v.size.is_some())
            }
            Finish::Cancel | Finish::Reset => None,
        };
        (p.edit.take(), value, std::mem::take(&mut p.from))
    });
    let Some(edit) = edit else { return };
    let result = match how {
        Finish::Cancel => Ok(()),
        _ => app.engine.borrow_mut().commit_font_override(&edit, value),
    };
    if window.get_overlay() == OVERLAY {
        if from != "chats" && !from.is_empty() {
            window.set_surface(from.as_str().into());
        }
        commands::close_overlay(app, window);
    }
    if let Err(error) = result {
        crate::look::edit_failed(app, window, error);
    }
    crate::pump_now(app);
    crate::view::apply_app_theme(app, window);
    crate::settings_view::show(app, window);
}

pub fn wire(window: &AppWindow) {
    let bridge = window.global::<FontBridge>();
    bridge.on_edited(|text| with(|app, window| edited(app, window, &text)));
    bridge.on_moved(|index| with(|app, window| moved(app, window, index)));
    bridge.on_act(|action| with(|app, window| act(app, window, &action)));
}

fn with(act: impl FnOnce(&Rc<App>, &AppWindow)) {
    if let (Some(app), Some(window)) = (crate::app(), crate::window()) {
        act(&app, &window);
    }
}
