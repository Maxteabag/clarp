//! Pure headless triage classification, snooze evaluation, and scope counting.

use std::collections::{HashMap, HashSet};

use chrono::{Duration, Local, TimeZone, Timelike};
use clarp_core::roster::AgentRow;
use serde_json::{Map, Value};

pub const SETTING: &str = "sidebar/snoozed";

/// The explorer's scopes this module filters by.
pub const SCOPES: [&str; 4] = ["working", "needs-you", "done", "snoozed"];

/// Where a chat stands.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    Working,
    NeedsYou,
    Done,
    Snoozed,
}

impl Kind {
    pub fn scope(self) -> &'static str {
        match self {
            Kind::Working => "working",
            Kind::NeedsYou => "needs-you",
            Kind::Done => "done",
            Kind::Snoozed => "snoozed",
        }
    }
}

/// One snooze as kept: until when (epoch ms; 0 for the next message) and
/// the latest message then.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Snooze {
    pub until: i64,
    pub message: String,
}

/// Parses and validates a single snooze entry at `now_ms`.
pub fn snooze_entry(
    map: &Map<String, Value>,
    session: &str,
    last_message: &str,
    now_ms: i64,
) -> Option<Snooze> {
    let entry = map.get(session)?.as_object()?;
    let snooze = Snooze {
        until: entry.get("until").and_then(Value::as_i64).unwrap_or(0),
        message: entry
            .get("message")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_owned(),
    };
    holds(&snooze, last_message, now_ms).then_some(snooze)
}

/// Whether a snooze still holds at `now` for a chat whose latest message is `message`.
pub fn holds(snooze: &Snooze, message: &str, now: i64) -> bool {
    if snooze.until > 0 {
        now < snooze.until
    } else {
        message == snooze.message
    }
}

/// Where `row` stands; `pending` holds the chats with a decision for you.
pub fn kind(row: &AgentRow, pending: &HashSet<String>, snoozed: bool) -> Kind {
    if row.busy {
        Kind::Working
    } else if snoozed {
        Kind::Snoozed
    } else if row.unread || row.state == "waiting" || pending.contains(&row.session) {
        Kind::NeedsYou
    } else {
        Kind::Done
    }
}

/// Whether `row` is in `scope` (a triage scope; any other scope keeps it).
pub fn in_scope(scope: &str, row: &AgentRow, pending: &HashSet<String>, snoozed: bool) -> bool {
    if !SCOPES.contains(&scope) {
        return true;
    }
    if row.is_helpers_chat() {
        return false;
    }
    if scope == "snoozed" {
        return snoozed;
    }
    kind(row, pending, snoozed).scope() == scope
}

/// Counts `(working, needs_you, snoozed)` top-level chats.
pub fn counts_from(
    rows: &[AgentRow],
    pending: &HashSet<String>,
    snoozes: &HashMap<String, String>,
) -> (i32, i32, i32) {
    let (mut working, mut needs, mut snoozed) = (0, 0, 0);
    for row in rows {
        if row.is_helpers_chat() {
            continue;
        }
        let is_snoozed = snoozes.contains_key(&row.session);
        if is_snoozed {
            snoozed += 1;
        }
        match kind(row, pending, is_snoozed) {
            Kind::Working => working += 1,
            Kind::NeedsYou => needs += 1,
            Kind::Done | Kind::Snoozed => {}
        }
    }
    (working, needs, snoozed)
}

/// What a snoozed row says after the "z": "next message", "14:30", or "Thu 08:00".
pub fn label(snooze: &Snooze) -> String {
    if snooze.until <= 0 {
        // i18n: chat list, after the snooze mark: the chat wakes at the agent's next message (lowercase)
        return clarp_core::tr!("next message");
    }
    let Some(at) = Local.timestamp_millis_opt(snooze.until).single() else {
        return String::new();
    };
    let tag = clarp_core::i18n::current();
    let time = clarp_core::i18n::format::time(tag, at.time(), clarp_core::i18n::format::Clock::H24);
    if at.date_naive() == Local::now().date_naive() {
        time
    } else {
        // i18n: a weekday and a clock time, "Tue 01:00"; {0} is the weekday, {1} the time
        clarp_core::tr!(
            "{0} {1}",
            clarp_core::i18n::format::weekday(tag, at.date_naive()),
            time
        )
    }
}

/// Later today: 18:00 before 15:00, else four hours on at the full hour;
/// None once that would be tomorrow.
pub fn later_today(now: chrono::DateTime<Local>) -> Option<chrono::DateTime<Local>> {
    let at = if now.hour() < 15 {
        now.with_hour(18)?
            .with_minute(0)?
            .with_second(0)?
            .with_nanosecond(0)?
    } else {
        (now + Duration::hours(4))
            .with_minute(0)?
            .with_second(0)?
            .with_nanosecond(0)?
    };
    (at.date_naive() == now.date_naive()).then_some(at)
}

/// The snooze presets, in order (value, words), for a chat snoozed or not.
pub fn presets(snoozed: bool) -> Vec<(String, String)> {
    let mut list = Vec::new();
    if snoozed {
        // i18n: chat menu and row menu, Snooze choice: end the snooze now (imperative)
        list.push(("wake".to_owned(), clarp_core::tr!("Wake now")));
    }
    // i18n: chat menu and row menu, Snooze choice: quiet for one hour
    list.push(("hour".into(), clarp_core::tr!("For an hour")));
    if let Some(at) = later_today(Local::now()) {
        let time = clarp_core::i18n::format::time(
            clarp_core::i18n::current(),
            at.time(),
            clarp_core::i18n::format::Clock::H24,
        );
        // i18n: chat menu and row menu, Snooze choice: quiet until later today; {} is a clock time such as "18:00"
        list.push(("today".into(), clarp_core::tr!("Later today, {}", time)));
    }
    // i18n: chat menu and row menu, Snooze choice: quiet until 08:00 tomorrow (keep the time as written)
    list.push(("morning".into(), clarp_core::tr!("Until tomorrow 08:00")));
    // i18n: chat menu and row menu, Snooze choice: quiet until the agent writes again
    list.push(("message".into(), clarp_core::tr!("Until its next message")));
    list
}

/// When a snooze of `how` started at `now_ms` ends.
pub fn until_for_at(how: &str, now_ms: i64, now_local: chrono::DateTime<Local>) -> i64 {
    match how {
        "hour" => now_ms + 3_600_000,
        "today" => later_today(now_local).map_or_else(
            || now_ms + 3 * 3_600_000,
            |t| t.timestamp_millis(),
        ),
        "morning" => {
            let tomorrow = now_local + Duration::days(1);
            tomorrow
                .with_hour(8)
                .and_then(|t| t.with_minute(0))
                .and_then(|t| t.with_second(0))
                .and_then(|t| t.with_nanosecond(0))
                .map_or_else(|| now_ms + 86_400_000, |t| t.timestamp_millis())
        }
        _ => 0,
    }
}

pub fn until_for(how: &str) -> i64 {
    until_for_at(how, chrono::Utc::now().timestamp_millis(), Local::now())
}
