//! Every user preference the desktop has, as one typed registry: its short
//! name (`:set fontsize=16`), its key in the settings file, a label, a
//! one-line description, the words people search for it by, its section,
//! its kind (switch, number, choice, colour, text) and its default. Ctrl+K,
//! the Settings view, the settings file's schema and reference, export and
//! import are all made from this list, so a setting cannot exist in one and
//! be missing from another.
//!
//! Values live in [`Settings`] under the keys below. Two kinds belong to the
//! reading theme rather than the window: the body font size (in
//! `appearance/fontOverrides`, `{theme: {"size"}}`, shared with the per-theme
//! font picker) and the colour overrides (`appearance/colorOverrides`,
//! `{theme: {role: "#rrggbb"}}`). Their defaults come from the theme.
//!
//! A stored value that is not valid (wrong type, out of range, unknown
//! choice, not a colour) is reported by [`problems`] and read as the default:
//! hand-editing the file can never break the window.


mod io;
mod schema;
mod specs;
mod specs_extra;

pub use io::{
    adjust, choice_of, current, default_value, display, display_local, flag,
    in_panel_webview_enabled, is_color, is_default, keyboard_focus, nav_rail_visible,
    normalized_color, number_of, parse, reset, reset_all, reset_section, set, set_text,
    show_attention_numbers, shown, split_assignment, stored, text_of, tool_detail_level,
    validate,
};
pub use schema::{
    export, import, is_portable_key, keys, palette, problems, readability_warnings, reference,
    schema, search_words, set_color, themed,
};
pub use specs::specs;

use crate::reading_theme;
use crate::settings::Settings;

/// English kept in the static registry and marked for the catalog:
/// `en::tr!("Text")` is the text itself, and `tools/i18n-export` reads it as
/// it reads `tr!`. The registry stays English (the settings file's schema
/// and reference, search); the apps translate a label where they draw it
/// (`translated`).
mod en {
    macro_rules! marked {
        ($text:literal $(,)?) => {
            $text
        };
    }
    pub(crate) use marked as tr;
}

/// English from the registry in the app's language now.
pub fn translated(english: &str) -> String {
    if english.is_empty() {
        return String::new();
    }
    crate::i18n::translate("", english, "", None, &[])
}

/// What kind of value a setting holds.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Kind {
    /// On or off. `inverted` stores the opposite (`audio/muted` for
    /// "Spoken replies").
    Toggle { default: bool, inverted: bool },
    /// A number in `min..=max`, moved by `step`. `zero` names 0 when 0 means
    /// something else ("off", "full width"); 0 is then allowed below `min`.
    Number { default: f64, min: f64, max: f64, step: f64, unit: &'static str, zero: Option<&'static str> },
    /// One of `options` (`(id, label)`). `indexed` stores the option's index
    /// rather than its id (older integer settings).
    Choice { default: &'static str, options: &'static [(&'static str, &'static str)], indexed: bool },
    /// A colour role of the reading theme, overridden per theme.
    Color { role: &'static str },
    /// Free text (a font family).
    Text { default: &'static str },
}

/// Where a value is kept.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Scope {
    /// Under its own key.
    Global,
    /// Inside the object at `key`, per reading theme, under `field`.
    Theme { field: &'static str },
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Spec {
    /// The short name: `:set name=value`, the file's reference, the tests.
    pub name: &'static str,
    /// The settings-file key (for theme-scoped values, the object holding
    /// every theme's).
    pub key: &'static str,
    pub label: &'static str,
    /// One line: what it does.
    pub description: &'static str,
    /// Other words for it (synonyms, old names, British and American).
    pub aliases: &'static [&'static str],
    pub section: &'static str,
    pub kind: Kind,
    pub scope: Scope,
}

pub const TYPOGRAPHY: &str = "Typography";
pub const LAYOUT: &str = "Layout";
pub const CHAT: &str = "Chat";
pub const COLOURS: &str = "Colours";
pub const BEHAVIOUR: &str = "Behaviour";
pub const NOTIFICATIONS: &str = "Notifications";

/// The sections in the order the Settings view shows them.
pub const SECTIONS: &[&str] = &[TYPOGRAPHY, LAYOUT, CHAT, COLOURS, NOTIFICATIONS, BEHAVIOUR];

pub const FONT_OVERRIDES_KEY: &str = "appearance/fontOverrides";
pub const COLOR_OVERRIDES_KEY: &str = "appearance/colorOverrides";
pub const THEME_KEY: &str = "appearance/readingTheme";
pub const INTERACTION_MODE_KEY: &str = "ui/interactionMode";
pub const IN_PANEL_WEBVIEW_KEY: &str = "ui/inPanelWebView";
pub const ATTENTION_NUMBERS_KEY: &str = "ui/attentionNumbers";
pub const VIM_KEY: &str = "keymap/vim";
pub const MODULE_PRESET_KEY: &str = crate::modules::PRESET_KEY;

pub use crate::modules::module_enabled;


fn squash(text: &str) -> String {
    text.chars().filter(|c| c.is_alphanumeric()).flat_map(char::to_lowercase).collect()
}

/// The setting called `name`: its short name, its key, its label or one of
/// its aliases, ignoring case, spaces, dashes and dots ("font-size",
/// "Font size", "fontsize" all find it). Names, keys and labels win over
/// aliases, which several settings may share.
pub fn find(name: &str) -> Option<&'static Spec> {
    let wanted = squash(name);
    if wanted.is_empty() {
        return None;
    }
    specs()
        .iter()
        .find(|s| squash(s.name) == wanted || (s.scope == Scope::Global && squash(s.key) == wanted) || squash(s.label) == wanted)
        .or_else(|| specs().iter().find(|s| s.aliases.iter().any(|a| squash(a) == wanted)))
}

pub fn section(name: &str) -> Vec<&'static Spec> {
    specs().iter().filter(|s| s.section.eq_ignore_ascii_case(name)).collect()
}

/// The reading theme the settings choose (normalized).
pub fn theme_of(settings: &Settings) -> String {
    let default = reading_theme::default_theme_id_for_mode(keyboard_focus(settings));
    reading_theme::normalized_theme_id(&settings.string(THEME_KEY, default))
}

