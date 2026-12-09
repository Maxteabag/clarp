//! The one place every Ctrl+K command and every user setting is
//! registered: what it is called, a one-line description, the other names
//! people search it by, and, for a setting, how to read, change and reset
//! it. The settings page, Ctrl+K and its pickers all read from here, and
//! the one matcher they share lives here too.
//!
//! A command is an `e(...)` line in `ENTRIES`, run by its action in
//! `commands::run`. A setting is a `Setting` in `settings::register` (or in
//! a module of its own that `register` adds): its text, its section on the
//! settings page, and a toggle, a choice or an action. Ties in a search
//! keep `order`, so the window's own parts come first, left to right as
//! they sit on screen. The tests keep a new command or setting from
//! shipping without a description and two aliases.

use std::rc::Rc;

use clarp_core::tr;

use crate::{App, AppWindow};

pub mod lanes;
mod language;
mod prefs;
mod settings;
pub use settings::COORDINATION_LINE;
mod entries;
mod search;

#[cfg(test)]
mod tests;

#[allow(unused_imports)]
pub use entries::{ENTRIES, entries, find, order};
pub use search::{as_typed, entry_score, score};


#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Entry {
    pub id: &'static str,
    pub label: &'static str,
    pub description: &'static str,
    /// Other names: synonyms, verbs, British and American spellings, old labels.
    pub aliases: &'static [&'static str],
    pub group: &'static str,
    /// The actions whose keys reach it (shown beside a setting).
    pub actions: &'static [&'static str],
}

/// English kept in a `const` or a static table and marked for the catalog:
/// `en::tr!("Text")` is the text itself, and `tools/i18n-export` reads it as
/// it reads `tr!` (with its `// i18n:` note). It stays English where it is
/// kept, so it identifies and finds things in English, and is translated
/// where it is drawn, with `local`.
pub mod en {
    macro_rules! marked {
        ($text:literal $(,)?) => {
            $text
        };
    }
    pub(crate) use marked as tr;
}

/// Text marked with `en::tr!` (or any English the catalog holds) in the
/// app's language now; English when it has no translation.
pub fn local(english: &str) -> String {
    if english.is_empty() {
        return String::new();
    }
    clarp_core::i18n::translate("", english, "", None, &[])
}

impl Entry {
    /// The label in the app's language.
    pub fn label_text(&self) -> String {
        local(self.label)
    }

    /// The description in the app's language.
    pub fn description_text(&self) -> String {
        local(self.description)
    }
}

pub const fn e(id: &'static str, label: &'static str, group: &'static str, description: &'static str, aliases: &'static [&'static str]) -> Entry {
    Entry { id, label, description, aliases, group, actions: &[] }
}

pub const fn keyed(entry: Entry, actions: &'static [&'static str]) -> Entry {
    Entry { actions, ..entry }
}

/// Words a visibility switch answers to.
macro_rules! shown {
    ($($alias:literal),* $(,)?) => { &[$($alias,)* "hide", "show", "toggle", "on off", "visible", "collapse", "expand"] };
}
pub(crate) use shown;

// ---- settings

pub type Getter<T> = Rc<dyn Fn(&App) -> T>;
pub type Setter<T> = Rc<dyn Fn(&Rc<App>, &AppWindow, T)>;
pub type Run = Rc<dyn Fn(&Rc<App>, &AppWindow)>;
pub type Pick = Rc<dyn Fn(&Rc<App>, &AppWindow, &str)>;

/// One option of a choice: the value stored, the label shown, a line about it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Choice {
    pub value: String,
    pub label: String,
    pub description: String,
}

impl Choice {
    pub fn new(value: impl Into<String>, label: impl Into<String>) -> Self {
        Choice { value: value.into(), label: label.into(), description: String::new() }
    }

    pub fn about(self, description: impl Into<String>) -> Self {
        Choice { description: description.into(), ..self }
    }
}

#[derive(Clone)]
pub enum Control {
    /// On or off: Enter and Space switch it.
    Toggle { get: Getter<bool>, set: Setter<bool> },
    /// One of `options` (by value): Left/Right step it; Enter in Ctrl+K lists them.
    Choice { options: Getter<Vec<Choice>>, get: Getter<String>, set: Pick },
    /// A number from `min` to `max`: Left/Right and Ctrl+K +/- move it one
    /// `step` from where it is (clamped); Enter in Ctrl+K lists the steps.
    Number { get: Getter<f64>, set: Setter<f64>, min: f64, max: f64, step: f64, unit: &'static str },
    /// Opens something (a dialog, the font picker).
    Action { run: Run },
}

/// `now` moved `delta` steps, kept within `min..=max`.
pub fn stepped(now: f64, delta: i32, min: f64, max: f64, step: f64) -> f64 {
    tidy(now + f64::from(delta) * step, places(now, step)).clamp(min, max)
}

/// Rounds away float noise at `places` decimals (0.1 + 0.2 is 0.3).
fn tidy(value: f64, places: usize) -> f64 {
    let scale = 10f64.powi(places as i32);
    (value * scale).round() / scale
}

/// The decimals a value needs: its step's, or its own when it falls
/// between steps (12.5 with a step of 1).
fn places(value: f64, step: f64) -> usize {
    decimals(step).max(decimals(tidy(value, 6)))
}

/// How many decimals a step needs: 1 → 0, 0.05 → 2.
fn decimals(step: f64) -> usize {
    (0..6).find(|places| {
        let scale = 10f64.powi(*places);
        ((step * scale).round() - step * scale).abs() < 1e-9
    }).unwrap_or(6) as usize
}

/// A number as stored and listed: as many decimals as its step needs.
pub fn number_text(value: f64, step: f64) -> String {
    let places = places(value, step);
    format!("{:.*}", places, tidy(value, places))
}

/// The steps from `min` to `max`, with `now` among them when it falls between.
pub fn steps(min: f64, max: f64, step: f64, now: f64) -> Vec<f64> {
    let count = ((max - min) / step).round().max(0.0) as usize;
    let mut out: Vec<f64> = (0..=count).map(|i| tidy(min + i as f64 * step, decimals(step))).collect();
    let now = tidy(now, places(now, step));
    if now >= min && now <= max && !out.iter().any(|v| (v - now).abs() < 1e-9) {
        out.push(now);
        out.sort_by(f64::total_cmp);
    }
    out
}

/// A user setting, registered once; the settings page and Ctrl+K show it.
#[derive(Clone)]
pub struct Setting {
    pub entry: Entry,
    /// Its section on the settings page ("APPEARANCE"); `SECTIONS` orders them.
    pub section: &'static str,
    pub control: Control,
    /// What `reset` puts back: "on"/"off", or a choice's value. None: no reset.
    pub default: Option<String>,
    /// Listed only while this holds (a Host feature).
    pub shown: Option<Getter<bool>>,
    /// A label that changes (the Host's name), instead of the entry's.
    pub label: Option<Getter<String>>,
    /// A description that changes (in the app's language), instead of the entry's.
    pub about: Option<Getter<String>>,
    /// The value as shown, instead of the option's label (an action's state).
    pub detail: Option<Getter<String>>,
    /// How `reset` puts it back when its default is not one value (a font
    /// size back to the theme's own): runs instead of applying `default`.
    pub reset_to: Option<Run>,
    /// A number's range read at run time (from its Host), instead of its
    /// own `min` and `max` while it says one.
    pub range: Option<Getter<Option<(f64, f64)>>>,
}

impl Setting {
    fn with(entry: Entry, section: &'static str, control: Control) -> Self {
        Setting { entry, section, control, default: None, shown: None, label: None, about: None, detail: None, reset_to: None, range: None }
    }

    pub fn toggle(entry: Entry, section: &'static str, get: impl Fn(&App) -> bool + 'static, set: impl Fn(&Rc<App>, &AppWindow, bool) + 'static) -> Self {
        Self::with(entry, section, Control::Toggle { get: Rc::new(get), set: Rc::new(set) })
    }

    /// A switch kept in the app's settings under `key`.
    pub fn stored_toggle(entry: Entry, section: &'static str, key: &'static str, default: bool) -> Self {
        Self::toggle(entry, section, move |app| app.engine.borrow().settings().boolean(key, default), move |app, _, on| app.engine.borrow_mut().settings_mut().set(key, on))
            .default(if default { "on" } else { "off" })
    }

    pub fn choice(
        entry: Entry,
        section: &'static str,
        options: impl Fn(&App) -> Vec<Choice> + 'static,
        get: impl Fn(&App) -> String + 'static,
        set: impl Fn(&Rc<App>, &AppWindow, &str) + 'static,
    ) -> Self {
        Self::with(entry, section, Control::Choice { options: Rc::new(options), get: Rc::new(get), set: Rc::new(set) })
    }

    /// A choice kept in the app's settings under `key`, as its value.
    pub fn stored_choice(entry: Entry, section: &'static str, key: &'static str, options: Vec<Choice>, default: &'static str) -> Self {
        Self::choice(
            entry,
            section,
            move |_| options.clone(),
            move |app| app.engine.borrow().settings().string(key, default),
            move |app, _, value| app.engine.borrow_mut().settings_mut().set(key, value),
        )
        .default(default)
    }

    /// A number from `min` to `max` in `step`s, shown with its `unit` ("px", "%", "").
    #[allow(clippy::too_many_arguments)]
    pub fn number(
        entry: Entry,
        section: &'static str,
        get: impl Fn(&App) -> f64 + 'static,
        set: impl Fn(&Rc<App>, &AppWindow, f64) + 'static,
        min: f64,
        max: f64,
        step: f64,
        unit: &'static str,
    ) -> Self {
        debug_assert!(step > 0.0 && min <= max, "{}: a number needs a step and min <= max", entry.id);
        Self::with(entry, section, Control::Number { get: Rc::new(get), set: Rc::new(set), min, max, step, unit })
    }

    /// A number kept in the app's settings under `key`.
    #[allow(clippy::too_many_arguments)]
    pub fn stored_number(entry: Entry, section: &'static str, key: &'static str, default: f64, min: f64, max: f64, step: f64, unit: &'static str) -> Self {
        Self::number(
            entry,
            section,
            move |app| app.engine.borrow().settings().get(key).and_then(serde_json::Value::as_f64).unwrap_or(default),
            move |app, _, value| app.engine.borrow_mut().settings_mut().set(key, value),
            min,
            max,
            step,
            unit,
        )
        .default(number_text(default, step))
    }

    pub fn action(entry: Entry, section: &'static str, run: impl Fn(&Rc<App>, &AppWindow) + 'static) -> Self {
        Self::with(entry, section, Control::Action { run: Rc::new(run) })
    }

    pub fn default(self, value: impl Into<String>) -> Self {
        Setting { default: Some(value.into()), ..self }
    }

    /// Resets by running `reset` (when the default is not one fixed value).
    pub fn reset_with(self, reset: impl Fn(&Rc<App>, &AppWindow) + 'static) -> Self {
        Setting { reset_to: Some(Rc::new(reset)), ..self }
    }

    /// A number's range as something else says it now (its Host).
    pub fn range_from(self, range: impl Fn(&App) -> Option<(f64, f64)> + 'static) -> Self {
        Setting { range: Some(Rc::new(range)), ..self }
    }

    /// A number's range now: the one read at run time, else its own.
    fn bounds(&self, app: &App, min: f64, max: f64) -> (f64, f64) {
        self.range.as_ref().and_then(|range| range(app)).unwrap_or((min, max))
    }

    pub fn when(self, shown: impl Fn(&App) -> bool + 'static) -> Self {
        Setting { shown: Some(Rc::new(shown)), ..self }
    }

    pub fn label_from(self, label: impl Fn(&App) -> String + 'static) -> Self {
        Setting { label: Some(Rc::new(label)), ..self }
    }

    pub fn describe_from(self, about: impl Fn(&App) -> String + 'static) -> Self {
        Setting { about: Some(Rc::new(about)), ..self }
    }

    pub fn detail(self, detail: impl Fn(&App) -> String + 'static) -> Self {
        Setting { detail: Some(Rc::new(detail)), ..self }
    }

    /// Runs `after` once a change is made (to show it in the window).
    pub fn then(self, after: impl Fn(&Rc<App>, &AppWindow) + 'static) -> Self {
        let after: Run = Rc::new(after);
        let control = match self.control {
            Control::Toggle { get, set } => {
                let set: Setter<bool> = Rc::new(move |app: &Rc<App>, window: &AppWindow, on: bool| {
                    set(app, window, on);
                    after(app, window);
                });
                Control::Toggle { get, set }
            }
            Control::Choice { options, get, set } => {
                let set: Pick = Rc::new(move |app: &Rc<App>, window: &AppWindow, value: &str| {
                    set(app, window, value);
                    after(app, window);
                });
                Control::Choice { options, get, set }
            }
            Control::Number { get, set, min, max, step, unit } => {
                let after = after.clone();
                let set: Setter<f64> = Rc::new(move |app: &Rc<App>, window: &AppWindow, value: f64| {
                    set(app, window, value);
                    after(app, window);
                });
                Control::Number { get, set, min, max, step, unit }
            }
            Control::Action { run } => {
                let run: Run = Rc::new(move |app: &Rc<App>, window: &AppWindow| {
                    run(app, window);
                    after(app, window);
                });
                Control::Action { run }
            }
        };
        Setting { control, ..self }
    }

    pub fn id(&self) -> &'static str {
        self.entry.id
    }

    /// "toggle", "choice", "number" or "action" (the settings page's row kinds).
    pub fn kind(&self) -> &'static str {
        match self.control {
            Control::Toggle { .. } => "toggle",
            Control::Choice { .. } => "choice",
            Control::Number { .. } => "number",
            Control::Action { .. } => "action",
        }
    }

    pub fn is_shown(&self, app: &App) -> bool {
        self.shown.as_ref().is_none_or(|shown| shown(app))
    }

    pub fn label(&self, app: &App) -> String {
        self.label.as_ref().map_or_else(|| self.entry.label_text(), |label| label(app))
    }

    pub fn description(&self, app: &App) -> String {
        self.about.as_ref().map_or_else(|| self.entry.description_text(), |about| about(app))
    }

    /// The stored value: "on"/"off", the chosen option's value or the number.
    pub fn current(&self, app: &App) -> String {
        match &self.control {
            Control::Toggle { get, .. } => if get(app) { "on" } else { "off" }.to_owned(),
            Control::Choice { get, .. } => get(app),
            Control::Number { get, step, .. } => number_text(get(app), *step),
            Control::Action { .. } => String::new(),
        }
    }

    pub fn on(&self, app: &App) -> bool {
        matches!(&self.control, Control::Toggle { get, .. } if get(app))
    }

    /// The value as shown: "On", the chosen option's label, an action's state.
    pub fn value(&self, app: &App) -> String {
        if let Some(detail) = &self.detail {
            return detail(app);
        }
        match &self.control {
            Control::Toggle { get, .. } => {
                if get(app) {
                    // i18n: Settings and Ctrl+K, the value of a switch that is on (adjective, not a verb; the same word as the quick switcher's "On" pill)
                    tr!("On")
                } else {
                    // i18n: Settings and Ctrl+K, the value of a switch that is off (adjective, not a verb)
                    tr!("Off")
                }
            }
            Control::Choice { options, get, .. } => {
                let now = get(app);
                options(app).into_iter().find(|o| o.value == now).map_or(now, |o| o.label)
            }
            Control::Number { get, step, unit, .. } => shown_number(get(app), *step, unit),
            Control::Action { .. } => String::new(),
        }
    }

    /// A choice's options, or a number's steps (its current value among them).
    pub fn options(&self, app: &App) -> Vec<Choice> {
        match &self.control {
            Control::Choice { options, .. } => options(app),
            Control::Number { get, min, max, step, unit, .. } => {
                let (min, max) = self.bounds(app, *min, *max);
                steps(min, max, *step, get(app))
                .into_iter()
                .map(|value| {
                    let choice = Choice::new(number_text(value, *step), shown_number(value, *step, unit));
                    match &self.default {
                        // i18n: Settings and Ctrl+K, list of a number setting's values, the line beside the default value
                        Some(default) if *default == choice.value => choice.about(tr!("The default")),
                        _ => choice,
                    }
                })
                .collect()
            }
            _ => Vec::new(),
        }
    }

    /// Sets it from a stored value ("on"/"off", a choice's value), as a
    /// settings file or `reset` would; false for a value it does not take.
    pub fn apply(&self, app: &Rc<App>, window: &AppWindow, value: &str) -> bool {
        // A setting the user changes may resize the chats (text size, density): their own input.
        crate::scroll_journal::input_all();
        match &self.control {
            Control::Toggle { set, .. } => match value {
                "on" | "true" => set(app, window, true),
                "off" | "false" => set(app, window, false),
                _ => return false,
            },
            Control::Choice { options, set, .. } => {
                if !options(app).iter().any(|o| o.value == value) {
                    return false;
                }
                set(app, window, value);
            }
            Control::Number { set, min, max, .. } => match value.trim().parse::<f64>() {
                Ok(number) if number.is_finite() => {
                    let (min, max) = self.bounds(app, *min, *max);
                    set(app, window, number.clamp(min, max))
                }
                _ => return false,
            },
            Control::Action { .. } => return false,
        }
        true
    }

    /// Puts its default back; false when it has none.
    pub fn reset(&self, app: &Rc<App>, window: &AppWindow) -> bool {
        // A setting the user changes may resize the chats (text size, density): their own input.
        crate::scroll_journal::input_all();
        if let Some(reset) = &self.reset_to {
            reset(app, window);
            return true;
        }
        let Some(default) = self.default.clone() else { return false };
        self.current(app) == default || self.apply(app, window, &default)
    }

    /// Enter or Space (`delta` 1) and Left/Right: a toggle switches, a
    /// choice steps, an action runs.
    pub fn change(&self, app: &Rc<App>, window: &AppWindow, delta: i32) {
        // A setting the user changes may resize the chats (text size, density): their own input.
        crate::scroll_journal::input_all();
        match &self.control {
            Control::Toggle { get, set } => {
                let on = get(app);
                set(app, window, !on);
            }
            Control::Choice { options, get, set } => {
                let options = options(app);
                if options.is_empty() {
                    return;
                }
                let now = get(app);
                let at = options.iter().position(|o| o.value == now).map_or(0, |i| i as i32);
                let next = &options[(at + delta).rem_euclid(options.len() as i32) as usize];
                set(app, window, &next.value);
            }
            Control::Number { get, set, min, max, step, .. } => {
                let (min, max) = self.bounds(app, *min, *max);
                let next = stepped(get(app), delta, min, max, *step);
                set(app, window, next);
            }
            Control::Action { run } => run(app, window),
        }
    }
}

/// A number's text with its unit, as the settings page shows it.
pub fn with_unit(number: &str, unit: &str) -> String {
    match unit {
        "" => number.to_owned(),
        "%" => format!("{number}%"),
        unit => format!("{number} {unit}"),
    }
}

/// A number as the settings page shows it, in the app's language: its
/// decimal separator, and the unit written as the language writes it.
pub fn shown_number(value: f64, step: f64, unit: &str) -> String {
    let places = places(value, step);
    let number = clarp_core::i18n::format::decimal(clarp_core::i18n::current(), tidy(value, places), places as u8);
    match unit {
        "" => number,
        // i18n: Settings, a size or distance value; {} is the number, "px" is pixels
        "px" => tr!("{} px", number),
        // i18n: Settings, a percentage value; {} is the number
        "%" => tr!("{}%", number),
        // i18n: Settings, a time value; {} is the number, "ms" is milliseconds
        "ms" => tr!("{} ms", number),
        // i18n: Settings, a time value; {} is the number, "min" is minutes (abbreviated)
        "min" => tr!("{} min", number),
        // i18n: Settings, a memory size; {} is the number, "MB" is megabytes
        "MB" => tr!("{} MB", number),
        unit => with_unit(&number, unit),
    }
}

/// A section's title as the settings page shows it, in the app's language
/// (`section` stays the English that identifies it).
pub fn section_title(section: &str) -> String {
    match section {
        // i18n: Settings page, section heading in capitals: chat settings (noun)
        "CHATS" => tr!("CHATS"),
        // i18n: Settings page, section heading in capitals: features still being tried (noun)
        "EXPERIMENTS" => tr!("EXPERIMENTS"),
        // i18n: Settings page, section heading in capitals: what happens when the app opens (noun)
        "STARTUP" => tr!("STARTUP"),
        // i18n: Settings page, section heading in capitals: whether new agents get a contact's name and persona
        "AGENT IDENTITY" => tr!("AGENT IDENTITY"),
        // i18n: Settings page, section heading in capitals: how the app looks (noun)
        "APPEARANCE" => tr!("APPEARANCE"),
        // i18n: Settings page, section heading in capitals: fonts and text sizes (noun)
        "TYPOGRAPHY" => tr!("TYPOGRAPHY"),
        // i18n: Settings page, section heading in capitals: spacing and placement of the window's parts (noun)
        "LAYOUT" => tr!("LAYOUT"),
        // i18n: Settings page, section heading in capitals: colour settings (noun)
        "COLOURS" => tr!("COLOURS"),
        // i18n: Settings page, section heading in capitals: spoken replies and voice settings
        "VOICE & AUDIO" => tr!("VOICE & AUDIO"),
        // i18n: Settings page, section heading in capitals: notification settings (noun)
        "NOTIFICATIONS" => tr!("NOTIFICATIONS"),
        // i18n: Settings page, section heading in capitals: how the app behaves (noun)
        "BEHAVIOUR" => tr!("BEHAVIOUR"),
        // i18n: Settings page, section heading in capitals: the Clarp Host this window talks to; Host is the product noun
        "HOST" => tr!("HOST"),
        // i18n: Settings page, section heading in capitals: the Host's tool processes kept running between messages
        "KEPT PROCESSES" => tr!("KEPT PROCESSES"),
        // i18n: Settings page, section heading in capitals: how the Host is doing (its diagnostics); Host is the product noun
        "HOST STATUS" => tr!("HOST STATUS"),
        // i18n: Settings page, section heading in capitals: keyboard settings and key bindings (noun)
        "KEYBOARD" => tr!("KEYBOARD"),
        // i18n: Settings page, section heading in capitals: the settings file and actions on every setting
        "ALL SETTINGS" => tr!("ALL SETTINGS"),
        // i18n: Settings page, section heading in capitals: the app's and the Host's versions
        "ABOUT" => tr!("ABOUT"),
        // i18n: Settings page, section heading in capitals: diagnostic recorders for reporting bugs (noun)
        "DIAGNOSTICS" => tr!("DIAGNOSTICS"),
        // i18n: Settings page, section heading in capitals: problems found in the settings file and the result of an export or import
        "SETTINGS FILE" => tr!("SETTINGS FILE"),
        other => local(other),
    }
}

/// Puts every setting in `section` back to its default; how many changed.
pub fn reset_section(app: &Rc<App>, window: &AppWindow, section: &str) -> usize {
    settings().iter().filter(|s| s.section == section).filter(|s| s.reset(app, window)).count()
}

/// Puts every setting back to its default; how many it could.
pub fn reset_all(app: &Rc<App>, window: &AppWindow) -> usize {
    settings().iter().filter(|s| s.reset(app, window)).count()
}

/// The settings page's sections, in order; a setting in another section
/// gets one of its own after these.
pub const SECTIONS: &[&str] = &[
    "CHATS",
    "EXPERIMENTS",
    "STARTUP",
    "AGENT IDENTITY",
    "APPEARANCE",
    "TYPOGRAPHY",
    "LAYOUT",
    "COLOURS",
    "VOICE & AUDIO",
    "NOTIFICATIONS",
    "BEHAVIOUR",
    "HOST",
    "KEPT PROCESSES",
    "HOST STATUS",
    "KEYBOARD",
    "ALL SETTINGS",
    "ABOUT",
];

thread_local! {
    static SETTINGS: Rc<Vec<Setting>> = Rc::new(settings::register());
}

/// Every setting, in the settings page's order within each section.
pub fn settings() -> Rc<Vec<Setting>> {
    SETTINGS.with(Rc::clone)
}

pub fn setting(id: &str) -> Option<Setting> {
    SETTINGS.with(|all| all.iter().find(|s| s.entry.id == id).cloned())
}

/// The sections in the page's order: `SECTIONS`, then any new ones.
pub fn sections() -> Vec<&'static str> {
    let mut out: Vec<&'static str> = SECTIONS.to_vec();
    for setting in settings().iter() {
        if !out.contains(&setting.section) {
            out.push(setting.section);
        }
    }
    out
}

