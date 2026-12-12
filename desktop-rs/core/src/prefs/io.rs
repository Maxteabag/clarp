use serde_json::{Map, Value, json};

use crate::reading_theme;
use crate::settings::Settings;
use crate::tr;

use super::{
    INTERACTION_MODE_KEY, Kind, SECTIONS, Scope, Spec, VIM_KEY, find, section, theme_of, translated,
};

/// The theme's options as (id, label), for the reading theme's choice.
pub(super) fn options_of(spec: &Spec) -> Vec<(String, String)> {
    match spec.kind {
        Kind::Choice { options, .. } if spec.name == "readingtheme" && options.is_empty() => reading_theme::available()
            .map(|t| {
                let text = |k: &str| t.get(k).and_then(Value::as_str).unwrap_or_default().to_owned();
                (text("id"), text("label"))
            })
            .collect(),
        Kind::Choice { options, .. } => options.iter().map(|(id, label)| ((*id).to_owned(), (*label).to_owned())).collect(),
        _ => Vec::new(),
    }
}

/// The default, which for theme-scoped values is the theme's own.
pub fn default_value(spec: &Spec, theme: &str) -> Value {
    match spec.kind {
        Kind::Toggle { default, .. } => Value::Bool(default),
        Kind::Number { default, .. } if spec.name == "fontsize" => {
            json!(reading_theme::effective(theme).get("fontPixelSize").and_then(Value::as_f64).unwrap_or(default))
        }
        Kind::Number { .. } if spec.name == "radius" => {
            let g = reading_theme::grammar(theme);
            json!(f64::from(g.inner + g.inset))
        }
        Kind::Number { .. } if spec.name == "scrollbarwidth" => json!(f64::from(reading_theme::grammar(theme).stroke + 2)),
        Kind::Number { .. } if spec.name == "headingscale" => json!((reading_theme::grammar(theme).ratio.powi(2) * 100.).round()),
        Kind::Number { default, step, .. } if spec.name == "messagespacing" => {
            // Only the inherited gap follows the grammar. A stored gap is already in pixels.
            let gap = default * reading_theme::grammar(theme).stream_spacing_factor();
            json!((gap / step).round() * step)
        }
        Kind::Number { default, .. } => json!(default),
        Kind::Choice { default, .. } => Value::from(default),
        Kind::Color { role } => {
            let theme_object = reading_theme::effective(theme);
            let own = theme_object.get(role).and_then(Value::as_str);
            // The focused frame is the theme's own colour, else its accent.
            let own = if role == "focus" { own.or_else(|| theme_object.get("accent").and_then(Value::as_str)) } else { own };
            Value::from(own.unwrap_or("#000000"))
        }
        Kind::Text { default } => Value::from(default),
    }
}

/// The stored value as it is in the file (before validation), if any.
pub fn stored(settings: &Settings, spec: &Spec, theme: &str) -> Option<Value> {
    match spec.scope {
        Scope::Global if spec.name == "interactionmode" => settings.get(spec.key).cloned().or_else(|| {
            settings.get(VIM_KEY).and_then(Value::as_bool).map(|on| Value::from(if on { "keyboard" } else { "standard" }))
        }),
        Scope::Global if spec.name == "vim" => settings.get(spec.key).cloned().or_else(|| {
            settings.get(INTERACTION_MODE_KEY).and_then(Value::as_str).and_then(|mode| match mode.to_ascii_lowercase().as_str() {
                "keyboard" => Some(Value::Bool(true)),
                "standard" => Some(Value::Bool(false)),
                _ => None,
            })
        }),
        Scope::Global => settings.get(spec.key).cloned(),
        Scope::Theme { field } => settings.get(spec.key)?.get(theme)?.get(field).cloned(),
    }
}

/// Whether `color` is `#rgb`, `#rrggbb` or `#aarrggbb`.
pub fn is_color(color: &str) -> bool {
    color.strip_prefix('#').is_some_and(|hex| matches!(hex.len(), 3 | 6 | 8) && hex.chars().all(|c| c.is_ascii_hexdigit()))
}

/// `#rgb` as `#rrggbb`, lower-cased.
pub fn normalized_color(color: &str) -> Option<String> {
    let hex = color.trim().strip_prefix('#')?;
    if !is_color(&format!("#{hex}")) {
        return None;
    }
    let hex = hex.to_ascii_lowercase();
    Some(if hex.len() == 3 { format!("#{}", hex.chars().flat_map(|c| [c, c]).collect::<String>()) } else { format!("#{hex}") })
}

/// `value` as the stored form of `spec`, or why it is not one. Toggles take
/// the value the user means (not the inverted stored form).
pub fn validate(spec: &Spec, value: &Value) -> Result<Value, String> {
    match spec.kind {
        Kind::Toggle { .. } => value.as_bool().map(Value::Bool).ok_or_else(|| {
            // i18n: Settings file problems and :set errors, shown on the settings page; {0} is the setting's short name (code), {1} the value given; true and false are written as they are
            tr!("{0} must be true or false, not {1}", spec.name, value)
        }),
        Kind::Number { min, max, unit, zero, .. } => {
            let n = value.as_f64().ok_or_else(|| {
                // i18n: Settings file problems and :set errors, shown on the settings page; {0} is the setting's short name (code), {1} the value given
                tr!("{0} must be a number, not {1}", spec.name, value)
            })?;
            if zero.is_some() && n == 0.0 {
                return Ok(json!(0.0));
            }
            if !(min..=max).contains(&n) {
                let off = zero
                    .map(|z| {
                        // i18n: Settings file problems and :set errors, shown on the settings page; added after the allowed range when 0 also works; {} is what 0 means (e.g. Full width)
                        tr!(" (or 0: {})", translated(z))
                    })
                    .unwrap_or_default();
                // i18n: Settings file problems and :set errors, shown on the settings page; {0} the setting's short name (code), {1} and {2} the least and most allowed, {3} the unit (px, %, ×, may be empty and is written right after {2}), {4} "(or 0: …)" or nothing, {5} the value given
                return Err(tr!("{0} must be between {1} and {2}{3}{4}, not {5}", spec.name, plain(min), plain(max), unit, off, plain(n)));
            }
            Ok(json!(n))
        }
        Kind::Choice { .. } => {
            let options = options_of(spec);
            let mut text = match value {
                Value::String(s) => s.clone(),
                Value::Number(n) => n.to_string(),
                _ => String::new(),
            };
            // Tool activity's "Hidden" became "Hide when done" (#653): the
            // stored index is the same, and the old word still means it.
            if spec.name == "toolactivity" && text.eq_ignore_ascii_case("hidden") {
                text = "hide-when-done".to_owned();
            }
            options
                .iter()
                .find(|(id, label)| id.eq_ignore_ascii_case(&text) || label.eq_ignore_ascii_case(&text))
                .map(|(id, _)| Value::from(id.clone()))
                .ok_or_else(|| {
                    let ids = options.iter().map(|(id, _)| id.as_str()).collect::<Vec<_>>().join(", ");
                    // i18n: Settings file problems and :set errors, shown on the settings page; {0} the setting's short name (code), {1} the allowed values (code, comma-separated), {2} the value given
                    tr!("{0} must be one of {1}, not {2}", spec.name, ids, value)
                })
        }
        Kind::Color { .. } => value
            .as_str()
            .and_then(normalized_color)
            .map(Value::from)
            .ok_or_else(|| {
                // i18n: Settings file problems and :set errors, shown on the settings page; {0} the setting's short name (code), {1} the value given; #1a2b3c is an example colour code, keep it
                tr!("{0} must be a colour like #1a2b3c, not {1}", spec.name, value)
            }),
        Kind::Text { default } => match value.as_str().map(str::trim) {
            Some(text) if !text.is_empty() || default.is_empty() => Ok(Value::from(text)),
            // i18n: Settings file problems and :set errors, shown on the settings page; {0} the setting's short name (code), {1} the value given
            _ => Err(tr!("{0} must be a non-empty text, not {1}", spec.name, value)),
        },
    }
}

/// The stored JSON as the value it means (an index as its option's id, an
/// inverted toggle as what it shows), if it is valid.
pub(super) fn decode(spec: &Spec, raw: &Value) -> Result<Value, String> {
    match spec.kind {
        Kind::Toggle { inverted, .. } => validate(spec, raw).map(|v| Value::Bool(v.as_bool() == Some(!inverted))),
        Kind::Choice { indexed: true, .. } => {
            let options = options_of(spec);
            raw.as_i64()
                .and_then(|i| usize::try_from(i).ok())
                .and_then(|i| options.get(i))
                .map(|(id, _)| Value::from(id.clone()))
                .ok_or_else(|| {
                    // i18n: Settings file problems, shown on the settings page; {0} the setting's short name (code), {1} the highest allowed number, {2} the value found
                    tr!("{0} must be 0 to {1}, not {2}", spec.name, options.len().saturating_sub(1), raw)
                })
        }
        _ => validate(spec, raw),
    }
}

/// The meaning of a value as it is stored.
pub(super) fn encode(spec: &Spec, value: &Value) -> Value {
    match spec.kind {
        Kind::Toggle { inverted: true, .. } => Value::Bool(value.as_bool() != Some(true)),
        Kind::Choice { indexed: true, .. } => {
            let id = value.as_str().unwrap_or_default();
            json!(options_of(spec).iter().position(|(o, _)| o == id).unwrap_or(0))
        }
        _ => value.clone(),
    }
}

fn default_for(settings: &Settings, spec: &Spec, theme: &str) -> Value {
    if spec.scope == Scope::Global {
        match spec.name {
            "readingtheme" => return Value::from(reading_theme::default_theme_id_for_mode(keyboard_focus(settings))),
            "navrail" | "shortcutbar" => return Value::Bool(keyboard_focus(settings)),
            "tooldetail" => return Value::from(if keyboard_focus(settings) { "raw" } else { "brief" }),
            _ => {}
        }
    }
    default_value(spec, theme)
}

/// The setting's current value: the stored one when valid, else the default.
pub fn current(settings: &Settings, spec: &Spec, theme: &str) -> Value {
    stored(settings, spec, theme).and_then(|raw| decode(spec, &raw).ok()).unwrap_or_else(|| default_for(settings, spec, theme))
}

pub fn number_of(settings: &Settings, name: &str) -> f64 {
    find(name).map(|spec| current(settings, spec, &theme_of(settings))).and_then(|v| v.as_f64()).unwrap_or(0.0)
}

pub fn flag(settings: &Settings, name: &str) -> bool {
    find(name).map(|spec| current(settings, spec, &theme_of(settings))).and_then(|v| v.as_bool()).unwrap_or(false)
}

pub fn choice_of(settings: &Settings, name: &str) -> String {
    find(name).map(|spec| current(settings, spec, &theme_of(settings))).and_then(|v| v.as_str().map(str::to_owned)).unwrap_or_default()
}

pub fn text_of(settings: &Settings, name: &str) -> String {
    find(name).map(|spec| current(settings, spec, &theme_of(settings))).and_then(|v| v.as_str().map(str::to_owned)).unwrap_or_default()
}

/// Whether Keyboard focus mode (modal Esc/Insert navigation and inline key
/// hints) is active. Stays synchronized with `keymap/vim`.
pub fn keyboard_focus(settings: &Settings) -> bool {
    let mode = settings.get(INTERACTION_MODE_KEY).and_then(Value::as_str).map(str::to_ascii_lowercase);
    match mode.as_deref() {
        Some("keyboard") => true,
        Some("standard") => false,
        _ => settings.get(VIM_KEY).and_then(Value::as_bool).unwrap_or(false),
    }
}

/// Whether the left Activity bar (NavRail) is shown: hidden by default in
/// Standard mode for a single ~260px collapsible sidebar, shown by default in
/// Keyboard focus mode, unless explicitly overridden.
pub fn nav_rail_visible(settings: &Settings) -> bool {
    settings.get("appearance/navRail").and_then(Value::as_bool).unwrap_or_else(|| keyboard_focus(settings))
}

/// The effective tool narration detail level (0 = raw, 1 = brief, ...):
/// calm summarized ("brief", 1) by default in Standard mode, raw (0) in
/// Keyboard focus mode, unless explicitly overridden.
pub fn tool_detail_level(settings: &Settings) -> i32 {
    let default = if keyboard_focus(settings) { 0 } else { 1 };
    settings.get("experiments/toolDetailLevel").and_then(Value::as_i64).unwrap_or(default).clamp(0, 4) as i32
}

/// Whether the lazy embedded WebView inside the Artifacts side panel is
/// effectively enabled for the current settings and interaction mode.
pub fn in_panel_webview_enabled(settings: &Settings) -> bool {
    match choice_of(settings, "inpanelwebview").as_str() {
        "on" => true,
        "off" => false,
        _ => !keyboard_focus(settings),
    }
}

/// Whether the Ctrl+J attention queue order numbers (1, 2, 3…) show in the
/// sidebar for the current settings and interaction mode.
pub fn show_attention_numbers(settings: &Settings) -> bool {
    match choice_of(settings, "attentionnumbers").as_str() {
        "on" => true,
        "off" => false,
        _ => keyboard_focus(settings),
    }
}

/// Whether the setting is at its default (nothing stored, or the default).
pub fn is_default(settings: &Settings, spec: &Spec, theme: &str) -> bool {
    current(settings, spec, theme) == default_for(settings, spec, theme)
}

/// A number without a pointless ".0".
pub(super) fn plain(n: f64) -> String {
    if n.fract() == 0.0 { format!("{n:.0}") } else { format!("{}", (n * 100.0).round() / 100.0) }
}

/// The value as people read it: "On", "16 px", "Comfortable", "#1a2b3c".
pub fn display(spec: &Spec, value: &Value) -> String {
    match spec.kind {
        Kind::Toggle { .. } => (if value.as_bool() == Some(true) { "On" } else { "Off" }).to_owned(),
        Kind::Number { unit, zero, .. } => {
            let n = value.as_f64().unwrap_or(0.0);
            match zero {
                Some(z) if n == 0.0 => z.to_owned(),
                _ if unit == "×" => format!("{}×", plain(n)),
                _ if unit == "%" => format!("{}%", plain(n)),
                _ => format!("{} {unit}", plain(n)),
            }
        }
        Kind::Choice { .. } => {
            let id = value.as_str().unwrap_or_default();
            options_of(spec).into_iter().find(|(o, _)| o == id).map_or_else(|| id.to_owned(), |(_, label)| label)
        }
        Kind::Color { .. } | Kind::Text { .. } => value.as_str().unwrap_or_default().to_owned(),
    }
}

/// The current value as people read it, in the app's language.
pub fn shown(settings: &Settings, spec: &Spec) -> String {
    let theme = theme_of(settings);
    display_local(spec, &current(settings, spec, &theme))
}

/// `display` in the app's language: the words translated, the number with
/// the language's decimal separator. (`display` stays English for the
/// settings file's reference.)
pub fn display_local(spec: &Spec, value: &Value) -> String {
    use crate::i18n::{self, format};
    match spec.kind {
        Kind::Toggle { .. } => {
            if value.as_bool() == Some(true) {
                // i18n: Settings and Ctrl+K, the value of a switch that is on (adjective, not a verb; the same word as the quick switcher's "On" pill)
                tr!("On")
            } else {
                // i18n: Settings and Ctrl+K, the value of a switch that is off (adjective, not a verb)
                tr!("Off")
            }
        }
        Kind::Number { unit, zero, .. } => {
            let n = value.as_f64().unwrap_or(0.0);
            if let (Some(z), true) = (zero, n == 0.0) {
                return translated(z);
            }
            // As many decimals as `plain` writes: none, one or two.
            let rounded = (n * 100.0).round() / 100.0;
            let whole = |x: f64| (x.round() - x).abs() < 1e-9;
            let places = if whole(rounded) { 0 } else if whole(rounded * 10.0) { 1 } else { 2 };
            let number = format::decimal(i18n::current(), rounded, places);
            match unit {
                // i18n: Settings, a size relative to normal; {} is the number, × means times
                "×" => tr!("{}×", number),
                // i18n: Settings, a percentage value; {} is the number
                "%" => tr!("{}%", number),
                // i18n: Settings, a size or distance value; {} is the number, "px" is pixels
                "px" => tr!("{} px", number),
                // i18n: Settings > Line length, a length in characters; {} is the number, "ch" is characters
                "ch" => tr!("{} ch", number),
                // i18n: Settings, a time value; {} is the number, "ms" is milliseconds
                "ms" => tr!("{} ms", number),
                "" => number,
                unit => format!("{number} {unit}"),
            }
        }
        Kind::Choice { .. } => {
            let id = value.as_str().unwrap_or_default();
            match spec.kind {
                // The reading themes' names come from their files.
                Kind::Choice { options, .. } if !options.is_empty() => options.iter().find(|(o, _)| *o == id).map_or_else(|| id.to_owned(), |(_, label)| translated(label)),
                _ => display(spec, value),
            }
        }
        Kind::Color { .. } | Kind::Text { .. } => display(spec, value),
    }
}

impl crate::settings::PreferenceEdit {
    /// The value editor previews numbers, text and colours as they are typed.
    pub fn set(&mut self, settings: &mut Settings, value: Value) -> Result<(), String> {
        let spec = self.spec();
        let value = validate(spec, &value)?;
        // The UI slot can still hold the previous theme. Use the exact
        // document that write() compares with the file under its lock.
        let studio = self.studio()?;
        let default = match (&studio, spec.kind) {
            (Some(theme), Kind::Color { role }) => validate(spec, &theme.spec[role])?,
            (Some(theme), Kind::Number { .. }) => validate(spec, &theme.spec["fontPixelSize"])?,
            _ => default_for(settings, spec, self.theme()),
        };
        let raw = (value != default).then(|| encode(spec, &value));
        self.write(settings, raw, studio)
    }
}

/// Stores `value` (already the meaning, e.g. `true` for "Spoken replies"
/// on). Storing the default removes the key, so the file holds only what
/// the user changed. Theme-scoped values touch only `theme`'s entry.
pub fn set(settings: &mut Settings, spec: &Spec, theme: &str, value: Value) -> Result<(), String> {
    if spec.scope != Scope::Global && theme == reading_theme::CUSTOM_ID {
        return crate::settings::PreferenceEdit::new(settings, spec, theme).set(settings, value);
    }
    let value = validate(spec, &value)?;
    if value == default_value(spec, theme) && spec.scope != Scope::Global {
        reset(settings, spec, theme);
        return Ok(());
    }
    let raw = encode(spec, &value);
    match spec.scope {
        Scope::Global => {
            if value == default_for(settings, spec, theme) {
                settings.remove(spec.key);
            } else {
                settings.set(spec.key, raw);
            }
            if spec.name == "interactionmode" {
                if value.as_str() == Some("keyboard") {
                    settings.set(VIM_KEY, Value::Bool(true));
                } else {
                    settings.remove(VIM_KEY);
                }
            } else if spec.name == "vim" {
                if value.as_bool() == Some(true) {
                    settings.set(INTERACTION_MODE_KEY, Value::from("keyboard"));
                } else {
                    settings.remove(INTERACTION_MODE_KEY);
                }
            }
        }
        Scope::Theme { field } => {
            let mut all = settings.get(spec.key).and_then(Value::as_object).cloned().unwrap_or_default();
            let entry = all.entry(theme.to_owned()).or_insert_with(|| Value::Object(Map::new()));
            if !entry.is_object() {
                *entry = Value::Object(Map::new());
            }
            if let Some(entry) = entry.as_object_mut() {
                entry.insert(field.to_owned(), raw);
            }
            settings.set(spec.key, Value::Object(all));
        }
    }
    Ok(())
}

/// Back to the default (for a theme-scoped value: this theme's only).
pub fn reset(settings: &mut Settings, spec: &Spec, theme: &str) {
    if spec.scope != Scope::Global && theme == reading_theme::CUSTOM_ID {
        let mut edit = crate::settings::PreferenceEdit::new(settings, spec, theme);
        if stored(settings, spec, theme).is_some() && let Err(error) = edit.reset(settings) {
            eprintln!("prefs: {error}");
        }
        return;
    }
    match spec.scope {
        Scope::Global => {
            if settings.get(spec.key).is_some() {
                settings.remove(spec.key);
            }
            if spec.name == "interactionmode" && settings.get(VIM_KEY).is_some() {
                settings.remove(VIM_KEY);
            } else if spec.name == "vim" && settings.get(INTERACTION_MODE_KEY).is_some() {
                settings.remove(INTERACTION_MODE_KEY);
            }
        }
        Scope::Theme { field } => {
            let Some(mut all) = settings.get(spec.key).and_then(Value::as_object).cloned() else { return };
            let Some(entry) = all.get_mut(theme).and_then(Value::as_object_mut) else { return };
            if entry.remove(field).is_none() {
                return;
            }
            if entry.is_empty() {
                all.remove(theme);
            }
            if all.is_empty() {
                settings.remove(spec.key);
            } else {
                settings.set(spec.key, Value::Object(all));
            }
        }
    }
}

/// Every setting of `section` back to its default; returns how many changed.
pub fn reset_section(settings: &mut Settings, section_name: &str, theme: &str) -> usize {
    let mut changed = 0;
    for spec in section(section_name) {
        changed += usize::from(!is_default(settings, spec, theme));
        reset(settings, spec, theme);
    }
    changed
}

/// Every setting back to its default; returns how many changed.
pub fn reset_all(settings: &mut Settings, theme: &str) -> usize {
    SECTIONS.iter().map(|s| reset_section(settings, s, theme)).sum()
}

/// Typed text as a value of `spec`: on/off/yes/no/true/false/toggle for a
/// switch, a number (or `+`/`-` to step), a choice's id or label, a colour.
pub fn parse(spec: &Spec, current_value: &Value, text: &str) -> Result<Value, String> {
    let text = text.trim();
    match spec.kind {
        Kind::Toggle { .. } => match text.to_ascii_lowercase().as_str() {
            "on" | "yes" | "true" | "1" | "show" | "enable" | "enabled" => Ok(Value::Bool(true)),
            "off" | "no" | "false" | "0" | "hide" | "disable" | "disabled" => Ok(Value::Bool(false)),
            "toggle" | "!" | "" => Ok(Value::Bool(current_value.as_bool() != Some(true))),
            // i18n: Settings file problems and :set errors, shown on the settings page; typed after :set for a switch; {0} the setting's short name (code), {1} what was typed; "on" and "off" are the words to type, keep them
            other => Err(tr!("{0}: say on or off, not {1}", spec.name, other)),
        },
        Kind::Number { step, .. } => {
            let n = current_value.as_f64().unwrap_or(0.0);
            let trimmed = text.trim_end_matches(|c: char| c.is_alphabetic() || c == '%' || c == '×' || c.is_whitespace());
            let value = match trimmed {
                "+" => n + step,
                "-" => n - step,
                _ => match trimmed.strip_prefix("+=").or_else(|| trimmed.strip_prefix("-=")) {
                    Some(delta) => {
                        let d: f64 = delta.trim().parse().map_err(|_| {
                            // i18n: Settings file problems and :set errors, shown on the settings page; {0} the setting's short name (code), {1} what was typed
                            tr!("{0}: {1} is not a number", spec.name, text)
                        })?;
                        if trimmed.starts_with('+') { n + d } else { n - d }
                    }
                    None => trimmed.parse().map_err(|_| {
                        // i18n: Settings file problems and :set errors, shown on the settings page; {0} the setting's short name (code), {1} what was typed
                        tr!("{0}: {1} is not a number", spec.name, text)
                    })?,
                },
            };
            validate(spec, &json!(value))
        }
        Kind::Choice { .. } => validate(spec, &Value::from(text)),
        Kind::Color { .. } | Kind::Text { .. } => validate(spec, &Value::from(text)),
    }
}

/// Typed text to the setting called `name`, stored (`:set fontsize=16`,
/// `:set timestamps`, `:set fontsize+=2`). Returns the setting.
pub fn set_text(settings: &mut Settings, name: &str, text: &str) -> Result<&'static Spec, String> {
    let spec = find(name).ok_or_else(|| {
        // i18n: :set command error, shown in the window; {} is the setting name typed (starts lower case, as an error line)
        tr!("no setting called {}", name)
    })?;
    let theme = theme_of(settings);
    let value = parse(spec, &current(settings, spec, &theme), text)?;
    set(settings, spec, &theme, value)?;
    Ok(spec)
}

/// `name=value`, `name+=n`, `name-=n`, `name!`, `noname`, `name` (as vim's
/// `:set` reads them) into the setting and its text.
pub fn split_assignment(line: &str) -> (String, String) {
    let line = line.trim();
    for op in ["+=", "-="] {
        if let Some((name, value)) = line.split_once(op) {
            return (name.trim().to_owned(), format!("{op}{}", value.trim()));
        }
    }
    if let Some((name, value)) = line.split_once(['=', ':']) {
        return (name.trim().to_owned(), value.trim().to_owned());
    }
    if let Some(name) = line.strip_suffix('!') {
        return (name.trim().to_owned(), "toggle".into());
    }
    if let Some(name) = line.strip_prefix("no").filter(|n| find(line).is_none() && find(n).is_some()) {
        return (name.to_owned(), "off".into());
    }
    match find(line).map(|s| s.kind) {
        Some(Kind::Toggle { .. }) => (line.to_owned(), "on".into()),
        _ => (line.to_owned(), String::new()),
    }
}

/// One step of `spec` in `delta`'s direction: a number moves by its step
/// (clamped), a switch flips, a choice moves to the next or previous
/// option. Colours and text do not step. Returns the new value.
pub fn adjust(settings: &mut Settings, spec: &Spec, theme: &str, delta: i32) -> Option<Value> {
    let now = current(settings, spec, theme);
    let next = match spec.kind {
        Kind::Toggle { .. } => Value::Bool(now.as_bool() != Some(true)),
        Kind::Number { min, max, step, zero, .. } => {
            let n = now.as_f64().unwrap_or(min);
            let moved = if zero.is_some() && n == 0.0 {
                if delta > 0 { min } else { return Some(now) }
            } else if zero.is_some() && n <= min && delta < 0 {
                0.0
            } else {
                // Onto the step grid, so 1.15 + 0.05 is 1.2, not 1.2000000000000002.
                let raw = n + step * f64::from(delta);
                ((raw / step).round() * step * 1000.0).round() / 1000.0
            };
            json!(if zero.is_some() && moved == 0.0 { 0.0 } else { moved.clamp(min, max) })
        }
        Kind::Choice { .. } => {
            let options = options_of(spec);
            if options.is_empty() {
                return None;
            }
            let id = now.as_str().unwrap_or_default();
            let at = options.iter().position(|(o, _)| o == id).unwrap_or(0) as i32;
            Value::from(options[(at + delta).rem_euclid(options.len() as i32) as usize].0.clone())
        }
        Kind::Color { .. } | Kind::Text { .. } => return None,
    };
    match set(settings, spec, theme, next.clone()) {
        Ok(()) => Some(next),
        Err(error) => {
            eprintln!("prefs: {error}");
            None
        }
    }
}

