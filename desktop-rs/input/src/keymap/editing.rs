use std::collections::BTreeMap;

use clarp_core::tr;
use serde_json::{Map, Value, json};

use super::defaults::{CONTEXTS, RESERVED, STATES, context_name, state};
use super::{Change, Overrides, bindable, chain, definition, keys_in, resolve, user_added};

const NAMED: &[&str] = &["Escape", "Tab", "Return", "Left", "Right", "Up", "Down", "Home", "End", "PageUp", "PageDown", "Delete", "Backspace", "Space"];

fn parse_chord(text: &str) -> Result<String, String> {
    // i18n: Key-binding editor and keymap import, error: the typed text is not a key; {} is that text
    let invalid = || tr!("Not a key: {}", text);
    let (mut control, mut alt, mut shift, mut rest) = (false, false, false, text);
    loop {
        let lower = rest.to_ascii_lowercase();
        let held = [("ctrl+", &mut control), ("alt+", &mut alt), ("shift+", &mut shift)].into_iter().find(|(p, _)| lower.starts_with(p) && rest.len() > p.len());
        let Some((prefix, flag)) = held else { break };
        *flag = true;
        rest = &rest[prefix.len()..];
    }
    let lower = rest.to_ascii_lowercase();
    let base = match lower.as_str() {
        "enter" => "Return".to_owned(),
        "esc" => "Escape".to_owned(),
        _ => match NAMED.iter().find(|n| n.to_ascii_lowercase() == lower) {
            Some(name) => (*name).to_owned(),
            None if lower.len() > 1 && lower.starts_with('f') && lower[1..].parse::<u8>().is_ok_and(|n| (1..=12).contains(&n)) => rest.to_ascii_uppercase(),
            None => {
                let mut chars = rest.chars();
                match (chars.next(), chars.next()) {
                    (Some(c), None) if !c.is_whitespace() && !c.is_control() => c.to_uppercase().to_string(),
                    _ => return Err(invalid()),
                }
            }
        },
    };
    let mut out = String::new();
    for (held, name) in [(control, "Ctrl+"), (alt, "Alt+"), (shift, "Shift+")] {
        if held {
            out += name;
        }
    }
    Ok(out + &base)
}

/// A key as the map spells it: a chord, or one chord twice for a double
/// press ("Right Right").
pub fn parse_key(text: &str) -> Result<String, String> {
    let parts: Vec<&str> = text.split_whitespace().collect();
    match parts.as_slice() {
        [one] => parse_chord(one),
        [first, second] => {
            let (first, second) = (parse_chord(first)?, parse_chord(second)?);
            if first != second {
                // i18n: Key-binding editor and keymap import, error: a double press must be the same key twice (e.g. Right Right); {} is what was typed
                return Err(tr!("A double press is one key twice: {}", text));
            }
            Ok(format!("{first} {second}"))
        }
        // i18n: Key-binding editor and keymap import, error: the typed text is not a key; {} is that text
        _ => Err(tr!("Not a key: {}", text)),
    }
}

/// A key as people read it: "Enter", "Esc", "Del", "Right ×2"; on macOS
/// Ctrl reads "Cmd", the key that runs it there (the Control key does too).
pub fn display(key: &str) -> String {
    let control = if cfg!(target_os = "macos") { "Cmd+" } else { "Ctrl+" };
    let one = |k: &str| k.replace("Ctrl+", control).replace("Return", "Enter").replace("Escape", "Esc").replace("Delete", "Del");
    match key.split_once(' ') {
        Some((first, _)) => format!("{} ×2", one(first)),
        None => one(key),
    }
}

fn reserved(key: &str) -> bool {
    key.split(' ').any(|k| RESERVED.contains(&k))
}

/// Two actions on one key in one state.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Clash {
    pub state: &'static str,
    pub key: String,
    pub actions: [&'static str; 2],
}

/// Every clash in the map: two actions on one key where both would run.
/// A nearer native binding (the focused control's own key, such as the
/// composer's Ctrl+Shift+O) shadows an outer one on purpose.
pub fn clashes(overrides: &Overrides) -> Vec<Clash> {
    let mut found = Vec::new();
    for name in STATES {
        let mut seen: BTreeMap<String, (&'static str, bool)> = BTreeMap::new();
        for entry in resolve(name, overrides, None) {
            for key in &entry.keys {
                match seen.get(key) {
                    Some((_, true)) => continue,
                    Some((other, false)) if *other != entry.action => {
                        found.push(Clash { state: name, key: key.clone(), actions: [*other, entry.action] });
                    }
                    _ => {
                        seen.insert(key.clone(), (entry.action, entry.native));
                    }
                }
            }
        }
    }
    found
}

/// Why a key cannot be added.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Refusal {
    Invalid(String),
    Reserved(String),
    /// Another action has it there; `take_over` moves it.
    Clash(Vec<Clash>),
}

impl std::fmt::Display for Refusal {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Refusal::Invalid(why) => f.write_str(why),
            // i18n: Key-binding editor, error: the key is kept for text editing (copy, paste, undo) and cannot be bound; {} is the key, e.g. Ctrl+C
            Refusal::Reserved(key) => f.write_str(&tr!("{} is reserved for text editing", display(key))),
            Refusal::Clash(clashes) => {
                let Some(first) = clashes.first() else { return Ok(()) };
                let other = first.actions[0];
                let label = definition(other).map_or_else(|| other.to_owned(), |d| d.label);
                let mut places: Vec<String> = Vec::new();
                for clash in clashes.iter().filter(|c| c.actions[0] == other) {
                    let place = context_name(clash.state);
                    if !places.contains(&place) {
                        places.push(place);
                    }
                }
                // i18n: Key-binding editor, the key is taken; {0} the key, {1} the action it runs now (a key action's name), {2} the key contexts, comma-separated
                f.write_str(&tr!("{0} already runs {1} in {2}", display(&first.key), label, places.join(", ")))
            }
        }
    }
}

fn change_mut<'a>(overrides: &'a mut Overrides, action: &str, context: &str) -> &'a mut Change {
    overrides.entry(action.to_owned()).or_default().entry(context.to_owned()).or_default()
}

fn tidy(mut overrides: Overrides) -> Overrides {
    for contexts in overrides.values_mut() {
        contexts.retain(|_, change| !change.add.is_empty() || !change.remove.is_empty());
    }
    overrides.retain(|_, contexts| !contexts.is_empty());
    overrides
}

fn checked_place(action: &str, context: &str) -> Result<(), Refusal> {
    if !bindable(action) {
        // i18n: Key-binding editor and keymap import, error: this action's keys cannot be changed; {} is the action's id (code)
        return Err(Refusal::Invalid(tr!("{} keeps its own keys", action)));
    }
    if !CONTEXTS.iter().any(|(c, _)| *c == context) {
        // i18n: Keymap import, error: the file names a key context that does not exist; {} is that context's id (code)
        return Err(Refusal::Invalid(tr!("No context {}", context)));
    }
    Ok(())
}

fn checked(action: &str, context: &str, key: &str) -> Result<String, Refusal> {
    checked_place(action, context)?;
    let key = parse_key(key).map_err(Refusal::Invalid)?;
    if reserved(&key) {
        return Err(Refusal::Reserved(key));
    }
    Ok(key)
}

/// Adds `key` in `context` itself: a key this context had taken away
/// comes back; any other is kept as the context's own, even one inherited
/// from further out (bound here on purpose, it outranks this context's
/// single presses and reaches its text field).
pub(super) fn add_unchecked(overrides: &Overrides, action: &str, context: &str, key: &str) -> Overrides {
    let mut next = overrides.clone();
    let change = change_mut(&mut next, action, context);
    let restored = change.remove.iter().any(|k| k == key);
    change.remove.retain(|k| k != key);
    let back = restored && keys_in(context, action, &next).iter().any(|k| k == key);
    let change = change_mut(&mut next, action, context);
    if !back && !change.add.iter().any(|k| k == key) {
        change.add.push(key.to_owned());
    }
    tidy(next)
}

/// Adds `key` to `action` in `context` (and the contexts under it).
pub fn add(overrides: &Overrides, action: &str, context: &str, key: &str) -> Result<Overrides, Refusal> {
    let key = checked(action, context, key)?;
    let next = add_unchecked(overrides, action, context, &key);
    let new: Vec<Clash> = clashes(&next).into_iter().filter(|c| c.key == key && c.actions.contains(&action)).collect();
    if new.is_empty() { Ok(next) } else { Err(Refusal::Clash(new)) }
}

/// Adds `key` and takes it from the actions it clashed with, where they
/// clashed.
pub fn take_over(overrides: &Overrides, action: &str, context: &str, key: &str) -> Result<Overrides, String> {
    let key = checked(action, context, key).map_err(|r| r.to_string())?;
    let mut next = add_unchecked(overrides, action, context, &key);
    for _ in 0..64 {
        let Some(clash) = clashes(&next).into_iter().find(|c| c.key == key && c.actions.contains(&action)) else { return Ok(next) };
        let other = if clash.actions[0] == action { clash.actions[1] } else { clash.actions[0] };
        next = remove(&next, other, clash.state, &key);
    }
    // i18n: Key-binding editor, error: the key could not be freed from the other actions; {} is the key
    Err(tr!("{} still clashes", display(&key)))
}

/// Takes `key` from `action` in `context`.
pub fn remove(overrides: &Overrides, action: &str, context: &str, key: &str) -> Overrides {
    let mut next = overrides.clone();
    change_mut(&mut next, action, context).add.retain(|k| k != key);
    if keys_in(context, action, &next).iter().any(|k| k == key) && !next[action][context].remove.iter().any(|k| k == key) {
        change_mut(&mut next, action, context).remove.push(key.to_owned());
    }
    tidy(next)
}

/// Back to the defaults for `action` in `context`.
pub fn reset(overrides: &Overrides, action: &str, context: &str) -> Overrides {
    let mut next = overrides.clone();
    if let Some(contexts) = next.get_mut(action) {
        contexts.remove(context);
    }
    tidy(next)
}

/// Whether the user changed `action` in `context`.
pub fn customised(overrides: &Overrides, action: &str, context: &str) -> bool {
    overrides.get(action).is_some_and(|c| c.contains_key(context))
}

fn strings(value: Option<&Value>) -> Vec<String> {
    value.and_then(Value::as_array).map(|a| a.iter().filter_map(Value::as_str).map(str::to_owned).collect()).unwrap_or_default()
}

/// An action's old single key: it replaced the default wherever the
/// action had one.
fn legacy(action: &str, key: &str) -> BTreeMap<String, Change> {
    STATES
        .iter()
        .filter_map(|name| state(name).into_iter().find(|b| b.action == action).map(|b| (name, b.keys)))
        .map(|(name, keys)| ((*name).to_owned(), Change { add: vec![key.to_owned()], remove: keys }))
        .collect()
}

/// The setting as saved, the one-chord form from before included; what it
/// cannot read is left out.
pub fn from_settings(value: &Value) -> Overrides {
    let mut overrides = Overrides::new();
    for (action, contexts) in value.as_object().into_iter().flatten() {
        let record = match contexts {
            Value::String(key) => legacy(action, key),
            Value::Object(contexts) => contexts
                .iter()
                .map(|(context, change)| (context.clone(), Change { add: strings(change.get("add")), remove: strings(change.get("remove")) }))
                .collect(),
            _ => continue,
        };
        overrides.insert(action.clone(), record);
    }
    tidy(overrides)
}

pub fn to_settings(overrides: &Overrides) -> Value {
    let record = |change: &Change| {
        let mut out = Map::new();
        if !change.add.is_empty() {
            out.insert("add".into(), json!(change.add));
        }
        if !change.remove.is_empty() {
            out.insert("remove".into(), json!(change.remove));
        }
        Value::Object(out)
    };
    Value::Object(overrides.iter().map(|(action, contexts)| (action.clone(), Value::Object(contexts.iter().map(|(c, ch)| (c.clone(), record(ch))).collect()))).collect())
}

/// Validates an exported keymap (`{"version": 2, "bindings": {...}}`, or
/// the one-chord version 1) and returns its bindings: known actions and
/// contexts, real keys, no reserved editing key, and no clash.
pub fn import(text: &str) -> Result<Overrides, String> {
    let value: Value = serde_json::from_str(text).map_err(|e| e.to_string())?;
    // i18n: Keymap import, error: the file is not a keymap Clarp can read
    let object = value.as_object().ok_or_else(|| tr!("Unsupported keymap"))?;
    let supported = object.keys().all(|k| k == "version" || k == "bindings");
    let bindings = object.get("bindings").and_then(Value::as_object);
    let version = object.get("version").and_then(Value::as_i64);
    let (true, Some(version @ (1 | 2)), Some(bindings)) = (supported, version, bindings) else {
        // i18n: Keymap import, error: the file is not a keymap Clarp can read
        return Err(tr!("Unsupported keymap"));
    };
    for (action, contexts) in bindings {
        let readable = match (version, contexts) {
            (1, Value::String(_)) => true,
            (2, Value::Object(contexts)) => contexts.values().all(|c| c.as_object().is_some_and(|c| c.keys().all(|k| k == "add" || k == "remove") && c.values().all(|v| v.as_array().is_some_and(|a| a.iter().all(Value::is_string))))),
            _ => false,
        };
        if !readable {
            // i18n: Keymap import, error: one action's keys in the file cannot be read; {} is the action's id (code)
            return Err(tr!("Unsupported binding for {}", action));
        }
    }
    let overrides = from_settings(&Value::Object(bindings.clone()));
    let mut canonical = Overrides::new();
    for (action, contexts) in &overrides {
        for (context, change) in contexts {
            let mut keys = Change::default();
            for key in &change.add {
                keys.add.push(checked(action, context, key).map_err(|r| r.to_string())?);
            }
            // A default may be taken away, reserved or not (Ctrl+C stops an agent).
            for key in &change.remove {
                checked_place(action, context).map_err(|r| r.to_string())?;
                keys.remove.push(parse_key(key)?);
            }
            canonical.entry(action.clone()).or_default().insert(context.clone(), keys);
        }
    }
    // The user's key against another action's default is no conflict: the
    // user's wins (`yield_to_user`), as it does for keys kept in settings.
    let mine = |clash: &Clash| clash.actions.iter().filter(|a| user_added(&chain(clash.state), &canonical, a, &clash.key)).count();
    if let Some(clash) = clashes(&canonical).iter().find(|c| mine(c) != 1) {
        // i18n: Keymap import, error: two actions share one key; {0} the key context's name, {1} the key
        return Err(tr!("Conflict in {0}: {1}", context_name(clash.state), display(&clash.key)));
    }
    Ok(canonical)
}

pub fn export(overrides: &Overrides) -> String {
    serde_json::to_string_pretty(&json!({"version": 2, "bindings": to_settings(overrides)})).unwrap_or_default()
}

/// Toolkit-independent named non-printable keys recognized by [`normalize_chord`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NamedKey {
    Escape,
    Tab,
    Backtab,
    Return,
    Left,
    Right,
    Up,
    Down,
    Home,
    End,
    PageUp,
    PageDown,
    Delete,
    Backspace,
    Space,
    F1,
    F2,
    F3,
    F4,
    F5,
    F6,
    F7,
    F8,
    F9,
    F10,
    F11,
    F12,
    /// A bare modifier key press (Control, Alt, Shift, Meta), which never forms a chord.
    Modifier,
}

impl NamedKey {
    const fn canonical_name(self) -> Option<&'static str> {
        Some(match self {
            Self::Escape => "Escape",
            Self::Tab | Self::Backtab => "Tab",
            Self::Return => "Return",
            Self::Left => "Left",
            Self::Right => "Right",
            Self::Up => "Up",
            Self::Down => "Down",
            Self::Home => "Home",
            Self::End => "End",
            Self::PageUp => "PageUp",
            Self::PageDown => "PageDown",
            Self::Delete => "Delete",
            Self::Backspace => "Backspace",
            Self::Space => "Space",
            Self::F1 => "F1",
            Self::F2 => "F2",
            Self::F3 => "F3",
            Self::F4 => "F4",
            Self::F5 => "F5",
            Self::F6 => "F6",
            Self::F7 => "F7",
            Self::F8 => "F8",
            Self::F9 => "F9",
            Self::F10 => "F10",
            Self::F11 => "F11",
            Self::F12 => "F12",
            Self::Modifier => return None,
        })
    }
}

/// Toolkit-independent key input passed to [`normalize_chord`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum KeyInput<'a> {
    Named(NamedKey),
    Text(&'a str),
}

/// Normalizes a toolkit-independent key input as the map spells it ("Ctrl+Alt+V",
/// "Shift+Tab", "Escape", "E"), or `None` for a bare modifier or control character.
pub fn normalize_chord(input: KeyInput<'_>, control: bool, alt: bool, shift: bool) -> Option<String> {
    let (backtab, key) = match input {
        KeyInput::Named(named) => {
            let name = named.canonical_name()?;
            (named == NamedKey::Backtab, name.to_owned())
        }
        KeyInput::Text(" ") => (false, "Space".to_owned()),
        KeyInput::Text(text) => {
            let mut chars = text.chars();
            let (Some(c), None) = (chars.next(), chars.next()) else { return None };
            if c.is_control() {
                return None;
            }
            (false, c.to_uppercase().to_string())
        }
    };
    // A letter's case already says Shift; symbols keep what the layout made.
    let letter = key.len() == 1 && key.chars().all(|c| c.is_ascii_alphabetic());
    let shift = (shift || backtab) && (letter || key.len() > 1);
    let mut out = String::new();
    for (held, name) in [(control, "Ctrl+"), (alt, "Alt+"), (shift, "Shift+")] {
        if held {
            out += name;
        }
    }
    Some(out + &key)
}
