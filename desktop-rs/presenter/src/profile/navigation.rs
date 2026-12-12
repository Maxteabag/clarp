// i18n-screen: profile

use std::path::PathBuf;

use clarp_core::json::Object;
use serde_json::Value;

use super::{SECTIONS, Shown, Stop, TransitChoiceVm};

pub fn text_value(value: &Value, key: &str) -> String {
    match value.get(key) {
        Some(Value::String(text)) => text.clone(),
        Some(Value::Number(number)) => number.to_string(),
        _ => String::new(),
    }
}

pub fn text_obj(object: &Object, key: &str) -> String {
    match object.get(key) {
        Some(Value::String(text)) => text.clone(),
        Some(Value::Number(number)) => number.to_string(),
        _ => String::new(),
    }
}

pub fn first_non_empty(values: &[String], fallback: &str) -> String {
    values
        .iter()
        .find(|v| !v.is_empty())
        .cloned()
        .unwrap_or_else(|| fallback.to_owned())
}

/// A named entry that may be a bare string or `{name}` (MCP servers).
pub fn name_of(value: &Value) -> String {
    value
        .as_str()
        .map_or_else(|| text_value(value, "name"), str::to_owned)
}

/// Adds `current` (an id the catalog's `options` lack) at the end, named by
/// its id, so a picker can show it chosen.
pub fn with_current(options: &mut Vec<Value>, current: &str) {
    if !current.is_empty() && !options.iter().any(|o| text_value(o, "id") == current) {
        options.push(serde_json::json!({"id": current, "label": current}));
    }
}

/// Uppercase first character of a display name for avatar fallback badges.
pub fn initial_of(name: &str) -> String {
    name.chars()
        .next()
        .map(|c| c.to_uppercase().to_string())
        .unwrap_or_default()
}

/// Parses a `prefix:<index>` row id.
pub fn index_of(id: &str, prefix: &str) -> Option<usize> {
    id.strip_prefix(prefix).and_then(|n| n.parse().ok())
}

/// Steps a choice index by `step`, wrapping around when `round` is true or
/// clamping at the bounds otherwise.
pub fn step_choice_index(current: i32, count: usize, step: i32, round: bool) -> Option<i32> {
    if count == 0 {
        return None;
    }
    let next = if round {
        (current.max(0) + step).rem_euclid(count as i32)
    } else {
        (current + step).clamp(0, count as i32 - 1)
    };
    (next != current).then_some(next)
}

/// Moves the Backend picker cursor to the next enabled choice, skipping dimmed
/// ones; stays put at either end.
pub fn transit_move_cursor(enabled: &[bool], from: i32, step: i32) -> i32 {
    if step == 0 {
        return from;
    }
    let mut at = from;
    loop {
        at += step;
        if at < 0 || at as usize >= enabled.len() {
            return if from >= 0 && (from as usize) < enabled.len() {
                from
            } else {
                enabled.iter().position(|e| *e).map_or(-1, |i| i as i32)
            };
        }
        if enabled[at as usize] {
            return at;
        }
    }
}

/// Initial cursor for a Backend picker list: the agent's current enabled option,
/// else the first enabled option, else `-1`.
pub fn initial_transit_cursor(choices: &[TransitChoiceVm]) -> i32 {
    choices
        .iter()
        .position(|c| c.current && c.enabled)
        .or_else(|| choices.iter().position(|c| c.enabled))
        .map_or(-1, |i| i as i32)
}

/// Every row the keyboard walks, in the order the profile draws them.
pub fn stops(shown: &Shown) -> Vec<Stop> {
    let mut out = Vec::new();
    let mut add = |id: String, card: &'static str| out.push(Stop { id, card });
    for id in ["files", "terminal", "voice"] {
        add(id.into(), "chat");
    }
    for (on, id) in [
        (shown.chat_view, "chat-view"),
        (shown.agent_messages, "agent-messages"),
        (shown.tool_activity, "tool-activity"),
    ] {
        if on {
            add(id.into(), "chat");
        }
    }
    if shown.backend {
        add("backend".into(), "backend");
    }
    if shown.plan {
        add("plan".into(), "plan");
    }
    if shown.prompts_shown {
        for index in 0..shown.prompts {
            add(format!("prompt:{index}"), "history");
        }
        if shown.prompts_more {
            add("history-more".into(), "history");
        } else if shown.prompts == 0 {
            add("history".into(), "history");
        }
    }
    for id in ["model", "effort"] {
        add(id.into(), "model");
    }
    add("heartbeat".into(), "autonomy");
    if !shown.notify_shown {
        add("push-alerts".into(), "autonomy");
    } else {
        add("notify-preset".into(), "autonomy");
        if shown.notify_customize {
            add("notify-customize".into(), "autonomy");
        }
    }
    for index in 0..shown.notify {
        add(format!("notify:{index}"), "autonomy");
    }
    for index in 0..shown.mcp {
        add(format!("mcp:{index}"), "mcp");
    }
    add("compact".into(), "context");
    for id in ["publications", "images"] {
        add(id.into(), "publications");
    }
    add("queue".into(), "queue");
    for index in 0..shown.schedules {
        add(format!("schedule:{index}"), "schedules");
    }
    for id in ["relaunch", "release"] {
        add(id.into(), "actions");
    }
    out
}

/// Where `step` rows (or, with `by_card`, cards) from `cursor` lands: the
/// first row before the cursor has one; rows stop at the ends, cards go round.
pub fn moved(stops: &[Stop], cursor: &str, step: i32, by_card: bool) -> Option<String> {
    if stops.is_empty() {
        return None;
    }
    let at = stops.iter().position(|s| s.id == cursor);
    if !by_card {
        let next = match at {
            None if step > 0 => 0,
            None => stops.len().checked_sub(1)?,
            Some(i) => (i as i64 + step as i64).clamp(0, stops.len() as i64 - 1) as usize,
        };
        return stops.get(next).map(|s| s.id.clone());
    }
    let mut cards: Vec<&str> = Vec::new();
    for stop in stops {
        if !cards.contains(&stop.card) {
            cards.push(stop.card);
        }
    }
    let here = at.map(|i| stops[i].card);
    let index = match here.and_then(|c| cards.iter().position(|x| *x == c)) {
        None if step > 0 => 0,
        None => cards.len().checked_sub(1)?,
        Some(i) => (i as i64 + step as i64).rem_euclid(cards.len() as i64) as usize,
    };
    let card = cards.get(index)?;
    stops.iter().find(|s| s.card == *card).map(|s| s.id.clone())
}

/// The first row of section `digit` (1 is the first), if the profile shows it.
pub fn section(stops: &[Stop], digit: usize) -> Option<String> {
    let (key, _) = SECTIONS.get(digit.checked_sub(1)?)?;
    stops
        .iter()
        .find(|s| s.id == *key || s.card == *key)
        .map(|s| s.id.clone())
}

/// The local path of a `file://` URL (percent-decoded).
pub fn file_path(url: &str) -> Option<PathBuf> {
    #[cfg(windows)]
    if let Ok(parsed) = url::Url::parse(url)
        && parsed.scheme() == "file"
    {
        if parsed.host_str().is_some() { return None; }
        if let Ok(path) = parsed.to_file_path() { return Some(path); }
    }
    let encoded = url.strip_prefix("file://")?.as_bytes();
    let mut bytes = Vec::with_capacity(encoded.len());
    let mut index = 0;
    while index < encoded.len() {
        let hex = encoded
            .get(index + 1..index + 3)
            .and_then(|h| std::str::from_utf8(h).ok())
            .and_then(|h| u8::from_str_radix(h, 16).ok());
        match (encoded[index], hex) {
            (b'%', Some(byte)) => {
                bytes.push(byte);
                index += 3;
            }
            (byte, _) => {
                bytes.push(byte);
                index += 1;
            }
        }
    }
    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStringExt;
        Some(std::ffi::OsString::from_vec(bytes).into())
    }
    #[cfg(not(unix))]
    {
        String::from_utf8(bytes).ok().map(PathBuf::from)
    }
}

