//! A ring held as a live voice call: what such a call is told.
//!
//! An agent may ring its owner and ask that the conversation be held live: the phone then
//! talks to a voice model, not to the agent's own turns. Everything that model is told is
//! put together on the Host when the ring is admitted, and frozen with that ring: a profile
//! the operator approved, bound to the agent that rings and pinned to its files by their
//! sums, and what the producer of the ring says of its event, which is an observation and
//! never an instruction. A phone supplies no path and no prompt, and a file changed later
//! reaches no ring that already exists: a changed pin refuses new rings.
//!
//! The owner may call such an agent too. Then there is no event: the Host makes the context
//! itself, and says so to the voice.
//!
//! This is the Python Host's contract (`docs/agent-rings.md`, `server/lib/agent_ring_live.py`,
//! `agent_live_settings.py`, `agent_ring_live_socket.instructions`) as rules without a
//! folder, a clock or a key: a profile and its files are given as they were read. Held to
//! those modules by `tests/fixtures/live-call-vectors.json`.

pub mod answers;
pub mod callback;
pub mod receipts;
pub mod routing;
pub mod team;
pub mod transcript;

use std::collections::BTreeMap;

use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};

use crate::calls::{Refused, refused};
use crate::python;

/// The feature a Host that holds such calls says it has.
pub const FEATURE: &str = "agent_ring_live";
/// The ways a ring's conversation can be held.
pub const CLASSIC: &str = "classic";
pub const LIVE: &str = "agent_live_v1";
/// The models of GPT-Live a Host may run, by the owner's word (`[openai] live_model` in his
/// file, which both Hosts read), and the one it runs when he names none.
pub const LIVE_MODELS: [&str; 2] = ["gpt-live-1", "gpt-live-1.1"];
pub const LIVE_MODEL_DEFAULT: &str = "gpt-live-1.1";
/// The model an agent's live call runs on for a client that does not say it accepts another:
/// the one every app has accepted from the first.
pub const MODEL: &str = "gpt-live-1";
/// The lowest client contract, by the client's exact name, from which an app accepts an
/// agent's live call on the owner's model (`AGENT_LIVE_MODEL_MIN_CLIENT`); the owner's file
/// may say others (`[openai] live_model_min_client`).
pub const AGENT_LIVE_MODEL_MIN_CLIENT: [(&str, i64); 2] = [("ios", 75), ("android", 29)];
pub const VOICE: &str = "marin";
pub const PROVIDER: &str = "openai";
/// The version of what a phone and a Host say to each other in such a call.
pub const PROTOCOL: i64 = 1;

/// The kinds of event of a live voice that some part of this Host reads: a ring's call and the
/// Oracle's alike (their machines, what is routed, what is written of the talk, what was
/// used). The voice may say others, such as a session's standby (`session.paused`,
/// `session.resumed`) or a kind to come: those are passed over, and end no call.
pub const VOICE_EVENTS: [&str; 10] = [
    "session.started",
    "session.instructions.appended",
    "session.output_audio.delta",
    "session.output_audio.interrupted",
    "session.input_transcript.delta",
    "session.output_transcript.delta",
    "session.delegation.created",
    "session.usage.updated",
    "session.closed",
    "error",
];

/// The model the owner named (`[openai] live_model`): one of [`LIVE_MODELS`]; none named is
/// [`LIVE_MODEL_DEFAULT`]; another is refused (`Err`), and the default runs.
pub fn live_model(named: Option<&str>) -> Result<&'static str, &'static str> {
    match named {
        None => Ok(LIVE_MODEL_DEFAULT),
        Some(named) => LIVE_MODELS
            .iter()
            .find(|model| **model == named)
            .copied()
            .ok_or(LIVE_MODEL_DEFAULT),
    }
}

/// The model an agent's live call runs on for the client that answers it (or asks for it):
/// the owner's where the client says exactly a name of `minimums` and a contract at least its
/// number (0 for a name: never); else [`MODEL`], as every app has always been given. No header, or one that says
/// nothing exactly ([`crate::client::named`]), is the latter.
pub fn agent_live_model(
    client: Option<&str>,
    configured: &'static str,
    minimums: &[(String, i64)],
) -> &'static str {
    let named = client.and_then(crate::client::named);
    let accepts = named.is_some_and(|(platform, contract)| {
        minimums
            .iter()
            .any(|(name, minimum)| name == platform && *minimum >= 1 && contract >= *minimum)
    });
    if accepts { configured } else { MODEL }
}

/// What the journal says of an event of the voice no part of this Host reads, once a call:
/// its type alone (never what it carries), bounded, and in signs a journal line holds; `None`
/// for one that is read.
pub fn unread_voice_event(event: &serde_json::Value) -> Option<String> {
    let kind = event["type"].as_str();
    if kind.is_some_and(|kind| VOICE_EVENTS.contains(&kind)) {
        return None;
    }
    let Some(kind) = kind else {
        return Some("(no type)".to_string());
    };
    let shown: String = kind
        .chars()
        .take(64)
        .map(|sign| {
            if sign.is_ascii_alphanumeric() || "._-".contains(sign) {
                sign
            } else {
                '?'
            }
        })
        .collect();
    Some(shown)
}

/// How large what a producer tells of its event may be, in its one form, and how large the
/// snapshot of a ring. Nothing is ever cut to fit.
pub const CONTEXT_BYTES: usize = 32 * 1024;
pub const SNAPSHOT_BYTES: usize = 64 * 1024;
pub const LOG_LINES: usize = 64;
pub const LOG_LINE_SIGNS: usize = 512;
pub const OPENING_SIGNS: usize = 600;
/// How many folders of profiles are looked at, and how large a profile may be.
pub const PROFILES_SCANNED: usize = 64;
pub const PROFILE_BYTES: usize = 65536;
/// How long a request id or a nonce may be.
pub const REQUEST_ID_BYTES: usize = 128;
/// How many agents a team may have, and how long what one of them is asked may be.
pub const TEAM_MOST: usize = 12;
pub const REQUEST_SIGNS: usize = 4000;
/// Under which name the agents known to take the user's calls live are kept.
pub const BINDINGS_KEY: &str = "agent_ring.user_call_bindings";

/// What a producer's event is about, and who may produce one.
pub const STORIES: [&str; 2] = ["bottle", "pump"];
pub const SOURCES: [&str; 2] = ["leak-watch", "rk-demo-on-leak-event"];
/// The story of a call the user starts, and what it is told for a source.
pub const USER_CALL: &str = "user_call";
pub const USER_INITIATED: &str = "user-initiated";

/// The phases in which a live call has authority: from its answer to its end.
pub const PHASES: [&str; 4] = ["answered_waiting_join", "connecting", "ready", "active"];
/// Why a phone closes a call.
pub const CLOSE_REASONS: [&str; 3] = ["user_hangup", "audio_not_ready", "transport_lost"];

fn invalid() -> Refused {
    refused(400, "live_context_invalid")
}

fn too_large() -> Refused {
    refused(413, "live_context_too_large")
}

fn unavailable() -> Refused {
    refused(409, "live_context_unavailable")
}

/// How a request asks that a conversation be held: one of the two ways, or `default` where
/// it says nothing. What is no way is refused.
pub fn mode_of(
    asked: &Value,
    default: Option<&'static str>,
) -> Result<Option<&'static str>, Refused> {
    match asked {
        Value::Null => Ok(default),
        Value::String(mode) if mode == CLASSIC => Ok(Some(CLASSIC)),
        Value::String(mode) if mode == LIVE => Ok(Some(LIVE)),
        _ => Err(refused(400, "live_mode_invalid")),
    }
}

/// A request id or a nonce: a text of 1 to 128 bytes, kept as it was sent and never cut.
pub fn request_id(value: &Value) -> Option<&str> {
    let text = value.as_str()?;
    (1..=REQUEST_ID_BYTES).contains(&text.len()).then_some(text)
}

/// A whole number as JSON has one: not a fraction, not true or false.
fn whole(value: &Value) -> Option<i64> {
    match value {
        Value::Number(number) if !number.is_f64() => number.as_i64(),
        _ => None,
    }
}

/// The epoch a request names: a whole number of at least one.
pub fn epoch(value: Option<&Value>) -> Result<i64, Refused> {
    let named = value.and_then(whole).filter(|epoch| *epoch >= 1);
    named.ok_or_else(|| refused(400, "live_request_invalid"))
}

/// The digest of a value: of its one form ([`python::canonical`]).
pub fn digest(value: &Value) -> String {
    sum(python::canonical(value).as_bytes())
}

/// The sum of bytes, as it is written in a pin.
pub fn sum(bytes: &[u8]) -> String {
    let mut written = String::with_capacity(64);
    for byte in Sha256::digest(bytes) {
        written.push_str(&format!("{byte:02x}"));
    }
    written
}

// ---- a moment --------------------------------------------------------------------------

/// A moment as the context of a call names it: to the second, in universal time, its zone
/// written out (`datetime.now(timezone.utc).isoformat(timespec="seconds")`).
pub fn moment(now_ms: i64) -> String {
    let seconds = now_ms.div_euclid(1000);
    let (days, of_day) = (seconds.div_euclid(86_400), seconds.rem_euclid(86_400));
    // The day counted from 1 March of the year nought, in spans of four hundred years.
    let counted = days + 719_468;
    let (span, in_span) = (counted.div_euclid(146_097), counted.rem_euclid(146_097));
    let year_in_span = (in_span - in_span / 1460 + in_span / 36_524 - in_span / 146_096) / 365;
    let day_of_year = in_span - (365 * year_in_span + year_in_span / 4 - year_in_span / 100);
    let from_march = (5 * day_of_year + 2) / 153;
    let day = day_of_year - (153 * from_march + 2) / 5 + 1;
    let month = if from_march < 10 {
        from_march + 3
    } else {
        from_march - 9
    };
    let year = year_in_span + span * 400 + i64::from(month <= 2);
    format!(
        "{year:04}-{month:02}-{day:02}T{:02}:{:02}:{:02}+00:00",
        of_day / 3600,
        of_day % 3600 / 60,
        of_day % 60
    )
}

fn leap(year: i64) -> bool {
    year % 4 == 0 && (year % 100 != 0 || year % 400 == 0)
}

fn days_in(year: i64, month: i64) -> i64 {
    match month {
        2 if leap(year) => 29,
        2 => 28,
        4 | 6 | 9 | 11 => 30,
        _ => 31,
    }
}

/// Whether a text is an event's time as the Python Host takes one since its PR 449 (R90),
/// the same on every interpreter: RFC 3339's date-time and nothing else (its
/// `agent_ring_live._EVENT_TIME`, then `datetime.fromisoformat` for the day and the zone):
/// `YYYY-MM-DD`, a capital `T`, `HH:MM:SS`, a point and one to nine digits or not, and `Z` or a
/// sign with `HH:MM`. ASCII digits only; the year 0001 to 9999; a day there is in its month;
/// the hour 00 to 23, minutes and seconds 00 to 59; the zone's hours 00 to 23 and minutes 00
/// to 59.
pub fn event_time(text: &str) -> bool {
    let bytes = text.as_bytes();
    let number = |from: usize, to: usize| -> Option<i64> {
        let digits = bytes.get(from..to)?;
        digits.iter().all(u8::is_ascii_digit).then(|| {
            digits
                .iter()
                .fold(0, |sum, digit| sum * 10 + i64::from(digit - b'0'))
        })
    };
    let at = |place: usize, sign: u8| bytes.get(place) == Some(&sign);
    let fixed = at(4, b'-') && at(7, b'-') && at(10, b'T') && at(13, b':') && at(16, b':');
    let (Some(year), Some(month), Some(day)) = (number(0, 4), number(5, 7), number(8, 10)) else {
        return false;
    };
    let (Some(hour), Some(minute), Some(second)) = (number(11, 13), number(14, 16), number(17, 19))
    else {
        return false;
    };
    let date = year >= 1 && (1..=12).contains(&month) && (1..=days_in(year, month)).contains(&day);
    if !fixed || !date || hour > 23 || minute > 59 || second > 59 {
        return false;
    }
    let mut rest = &bytes[19..];
    if let Some(after) = rest.strip_prefix(b".") {
        let digits = after
            .iter()
            .take_while(|byte| byte.is_ascii_digit())
            .count();
        if !(1..=9).contains(&digits) {
            return false;
        }
        rest = &after[digits..];
    }
    match rest {
        [b'Z'] => true,
        [b'+' | b'-', h1, h2, b':', m1, m2] => {
            let pair = |a: u8, b: u8| {
                (a.is_ascii_digit() && b.is_ascii_digit())
                    .then(|| i64::from(a - b'0') * 10 + i64::from(b - b'0'))
            };
            matches!((pair(*h1, *h2), pair(*m1, *m2)), (Some(h), Some(m)) if h <= 23 && m <= 59)
        }
        _ => false,
    }
}

// ---- what a producer says of its event -------------------------------------------------

/// The texts of an event, how long each may be, and whether it must say something.
const EVENT_TEXTS: [(&str, usize, bool); 6] = [
    ("id", 128, true),
    ("time", 64, true),
    ("camera_id", 128, true),
    ("camera_label", 256, false),
    ("when_text", 64, false),
    ("what_text", 8192, true),
];
/// What may be known beside, and how long each may be.
const BESIDE: [(&str, usize); 3] = [("room", 512), ("item", 512), ("seen", 8192)];

/// A text of at most `most` signs. Too long is too large, never cut.
fn text_of(value: &Value, most: usize, required: bool) -> Result<&str, Refused> {
    let Value::String(text) = value else {
        return Err(invalid());
    };
    if text.chars().count() > most {
        return Err(too_large());
    }
    if required && python::strip(text).is_empty() {
        return Err(invalid());
    }
    Ok(text)
}

/// A text on one line, its blanks single.
fn one_line(text: &str) -> String {
    let words: Vec<&str> = text
        .split(python::blank)
        .filter(|word| !word.is_empty())
        .collect();
    words.join(" ")
}

/// A value with its fields in the order of their names, all the way down.
fn in_order(value: &Value) -> Value {
    serde_json::from_str(&python::canonical(value)).unwrap_or(Value::Null)
}

/// `POST /calls/ring`, what a producer says of its event (CONTEXT-v1): exactly the keys
/// there are, every text within its bound, a moment with its zone, and the opening the ring
/// itself has. The same, its fields in the order of their names.
pub fn context(told: &Value, opening_line: &str) -> Result<Value, Refused> {
    let Value::Object(fields) = told else {
        return Err(invalid());
    };
    if python::canonical(told).len() > CONTEXT_BYTES {
        return Err(too_large());
    }
    const TOP: [&str; 6] = [
        "version",
        "profile_id",
        "story",
        "source",
        "event",
        "opening_text",
    ];
    if fields.len() != TOP.len() || !TOP.iter().all(|key| fields.contains_key(*key)) {
        return Err(invalid());
    }
    if whole(&fields["version"]) != Some(1) {
        return Err(invalid());
    }
    if !fields["profile_id"].as_str().is_some_and(profile_name) {
        return Err(invalid());
    }
    let one_of =
        |value: &Value, known: &[&str]| value.as_str().is_some_and(|it| known.contains(&it));
    if !one_of(&fields["story"], &STORIES) || !one_of(&fields["source"], &SOURCES) {
        return Err(invalid());
    }
    let Value::Object(event) = &fields["event"] else {
        return Err(invalid());
    };
    let known = |key: &String| {
        EVENT_TEXTS.iter().any(|(name, _, _)| name == key) || key == "log" || key == "meta"
    };
    if !event.keys().all(known) {
        return Err(invalid());
    }
    if !EVENT_TEXTS
        .iter()
        .all(|(name, _, _)| event.contains_key(*name))
        || !event.contains_key("log")
    {
        return Err(invalid());
    }
    for (name, most, required) in EVENT_TEXTS {
        text_of(&event[name], most, required)?;
    }
    if !event_time(event["time"].as_str().unwrap_or("")) {
        return Err(invalid());
    }
    let Value::Array(log) = &event["log"] else {
        return Err(invalid());
    };
    if log.len() > LOG_LINES {
        return Err(too_large());
    }
    for line in log {
        text_of(line, LOG_LINE_SIGNS, false)?;
    }
    match event.get("meta") {
        None => {}
        Some(Value::Object(beside)) => {
            let most = |key: &str| {
                BESIDE
                    .iter()
                    .find(|(name, _)| *name == key)
                    .map(|(_, most)| *most)
            };
            if !beside.keys().all(|key| most(key).is_some()) {
                return Err(invalid());
            }
            for (key, value) in beside {
                text_of(value, most(key).unwrap_or(0), false)?;
            }
        }
        Some(_) => return Err(invalid()),
    }
    let opening = text_of(&fields["opening_text"], OPENING_SIGNS, true)?;
    if one_line(opening) != opening_line {
        return Err(invalid());
    }
    Ok(in_order(told))
}

// ---- names -----------------------------------------------------------------------------

fn small_or_digit(sign: u8) -> bool {
    sign.is_ascii_lowercase() || sign.is_ascii_digit()
}

fn within_a_name(sign: u8) -> bool {
    sign.is_ascii_alphanumeric() || matches!(sign, b'.' | b'_' | b'-')
}

/// The name of a profile: small letters, digits, and a point, a dash or an underscore after
/// the first sign; at most 64.
pub fn profile_name(text: &str) -> bool {
    let signs = text.as_bytes();
    let rest = |sign: &u8| small_or_digit(*sign) || matches!(sign, b'.' | b'_' | b'-');
    (1..=64).contains(&signs.len()) && small_or_digit(signs[0]) && signs[1..].iter().all(rest)
}

/// A name of letters and digits, and a point, a dash or an underscore after the first sign;
/// at most `most` signs. An agent's session (64) and a file of a profile (128).
fn plain_name(text: &str, most: usize) -> bool {
    let signs = text.as_bytes();
    (1..=most).contains(&signs.len())
        && signs[0].is_ascii_alphanumeric()
        && signs[1..].iter().all(|sign| within_a_name(*sign))
}

/// What Python makes of a value where a text is wanted (`str(value)`).
fn said(value: &Value) -> String {
    match value {
        Value::String(text) => text.clone(),
        other => python::repr(other),
    }
}

/// The value under a name when Python takes it for something, else nothing.
fn given<'a>(fields: &'a Map<String, Value>, name: &str) -> Option<&'a Value> {
    fields.get(name).filter(|value| python::truthy(value))
}

// ---- the tools a profile opts into -----------------------------------------------------

/// An address of a director on this machine: plain `http` to `127.0.0.1` or `::1` by their
/// numbers, with no name to look up, nobody's name or password, no question and no
/// fragment. Read as Python reads an address (`urllib.parse.urlsplit`).
pub fn on_this_machine(value: Option<&Value>) -> Option<&str> {
    let given = value?.as_str()?;
    if given.chars().count() > 300 {
        return None;
    }
    let read: String = given
        .trim_start_matches(|sign: char| sign <= ' ')
        .chars()
        .filter(|sign| !matches!(sign, '\t' | '\r' | '\n'))
        .collect();
    let (scheme, rest) = read.split_once(':')?;
    let mut signs = scheme.chars();
    let begins = signs.next().is_some_and(|sign| sign.is_ascii_alphabetic());
    let goes_on = |sign: char| sign.is_ascii_alphanumeric() || matches!(sign, '+' | '-' | '.');
    if !begins || !signs.all(goes_on) || scheme.to_lowercase() != "http" {
        return None;
    }
    let rest = rest.strip_prefix("//")?;
    let ends = rest.find(['/', '?', '#']).unwrap_or(rest.len());
    let (place, path) = rest.split_at(ends);
    let (path, fragment) = path.split_once('#').unwrap_or((path, ""));
    let (_, question) = path.split_once('?').unwrap_or((path, ""));
    if !fragment.is_empty() || !question.is_empty() {
        return None;
    }
    // The second of the two addresses stands in brackets and the first never does. Somebody's
    // name before the address makes it neither: no sign of a name is a sign of these.
    let (host, port, is) = if place.contains('[') || place.contains(']') {
        let inner = place.strip_prefix('[')?;
        let (host, after) = inner.split_once(']')?;
        let port = match after {
            "" => "",
            after => after.strip_prefix(':')?,
        };
        (host, port, "::1")
    } else {
        let (host, port) = place.split_once(':').unwrap_or((place, ""));
        (host, port, "127.0.0.1")
    };
    if host != is {
        return None;
    }
    if !port.is_empty() {
        if !port.bytes().all(|sign| sign.is_ascii_digit()) {
            return None;
        }
        let number = port.trim_start_matches('0').parse::<u32>();
        let number = if port.bytes().all(|sign| sign == b'0') {
            Ok(0)
        } else {
            number
        };
        if !number.is_ok_and(|number| (1..=65535).contains(&number)) {
            return None;
        }
    }
    Some(given)
}

/// Minutes as a profile says them: a whole number from 1 to 120, else `otherwise`.
fn minutes(value: Option<&Value>, otherwise: i64) -> i64 {
    let named = value.and_then(whole);
    named
        .filter(|minutes| (1..=120).contains(minutes))
        .unwrap_or(otherwise)
}

/// The tools a profile opts its calls into (`live_tools`), for one story: who is on the
/// team, how work is given to it, whether the user is called back. `None`: no tools, which
/// is what a block that is missing, switched off or not well made means. The call itself is
/// held all the same.
pub fn tools(profile: &Value, story: &str) -> Option<Value> {
    let block = profile.get("live_tools")?.as_object()?;
    if block.get("enabled") != Some(&Value::Bool(true)) {
        return None;
    }
    match block.get("stories") {
        None if story == USER_CALL => {}
        Some(Value::Array(stories)) if stories.iter().any(|listed| listed == story) => {}
        _ => return None,
    }
    let mut team = Vec::new();
    let nobody = Vec::new();
    let listed = match given(block, "agents") {
        None => &nobody,
        Some(Value::Array(listed)) => listed,
        Some(_) => return None,
    };
    for row in listed {
        let row = row.as_object()?;
        let session = row.get("session")?.as_str()?;
        if !plain_name(session, 64) {
            return None;
        }
        let name = given(row, "name").map_or_else(|| session.to_string(), said);
        let role = given(row, "role").map_or_else(String::new, said);
        team.push(json!({
            "session": session, "name": python::first(&name, 40), "role": python::first(&role, 200),
        }));
    }
    if team.is_empty() || team.len() > TEAM_MOST {
        return None;
    }
    // The tools act as the profile's own agent, and as nobody else.
    let sender = profile.get("agent_session")?.as_str()?;
    if !plain_name(sender, 64) || block.get("from").is_some_and(|from| from != sender) {
        return None;
    }
    let sessions: Vec<&str> = team
        .iter()
        .filter_map(|row| row["session"].as_str())
        .collect();
    let distinct = sessions
        .iter()
        .enumerate()
        .all(|(at, session)| !sessions[..at].contains(session));
    if !distinct || sessions.contains(&sender) {
        return None;
    }
    let delegate = match given(block, "delegate") {
        None => json!({ "kind": "prompt" }),
        Some(Value::Object(delegate)) => match delegate.get("kind").and_then(Value::as_str) {
            Some("prompt") => json!({ "kind": "prompt" }),
            Some("http") => {
                let url = on_this_machine(delegate.get("url"))?;
                // The director is the one who hands work on: there is nobody to fall back to.
                if delegate
                    .get("fallback")
                    .is_some_and(|fallback| fallback != "none")
                {
                    return None;
                }
                let mut director = json!({ "kind": "http", "url": url });
                match delegate.get("reconcile_url") {
                    None | Some(Value::Null) => {}
                    Some(second) => {
                        director["reconcile_url"] = json!(on_this_machine(Some(second))?);
                    }
                }
                director
            }
            _ => return None,
        },
        Some(_) => return None,
    };
    let callback = match given(block, "callback") {
        None => json!({ "kind": "none" }),
        Some(Value::Object(callback)) => match callback.get("kind").and_then(Value::as_str) {
            Some("none") => json!({ "kind": "none" }),
            Some("http") => json!({ "kind": "http", "url": on_this_machine(callback.get("url"))? }),
            _ => return None,
        },
        Some(_) => return None,
    };
    let bounds = block.get("callback_minutes").and_then(Value::as_object);
    let bound =
        |name: &str, otherwise: i64| minutes(bounds.and_then(|bounds| bounds.get(name)), otherwise);
    let (mut least, mut most) = (bound("min", 1), bound("max", 30));
    if least > most {
        (least, most) = (1, 30);
    }
    let usual = bound("default", 5).max(least).min(most);
    let by_itself = match block.get("callback_on_delegation") {
        None | Some(Value::Null | Value::Bool(false)) => None,
        Some(auto) => {
            if callback["kind"] != "http" {
                return None;
            }
            let named = auto.as_object().and_then(|auto| auto.get("minutes"));
            Some(minutes(named, usual).max(least).min(most))
        }
    };
    let contact = block.get("contact").and_then(Value::as_object);
    let contact_session = match contact.and_then(|contact| contact.get("session")) {
        None => sender,
        Some(session) => session.as_str()?,
    };
    if !plain_name(contact_session, 64) || sessions.contains(&contact_session) {
        return None;
    }
    let fallback_contact = profile
        .get("display_name")
        .filter(|value| python::truthy(value))
        .map(|value| format!("{}'s own agent", said(value)))
        .unwrap_or_else(|| "the agent's own contact".to_string());
    let contact_name = contact
        .and_then(|contact| given(contact, "name"))
        .map_or(fallback_contact, said);
    let mut config = Map::new();
    config.insert("from".to_string(), json!(sender));
    config.insert("agents".to_string(), json!(team));
    config.insert("delegate".to_string(), delegate);
    config.insert("callback".to_string(), callback);
    config.insert(
        "contact".to_string(),
        json!({ "session": contact_session, "name": python::first(&contact_name, 60) }),
    );
    if let Some(minutes) = by_itself {
        config.insert(
            "callback_on_delegation".to_string(),
            json!({ "minutes": minutes }),
        );
    }
    if block.get("save_transcript") == Some(&Value::Bool(true)) {
        config.insert("save_transcript".to_string(), json!(true));
    }
    let days = block.get("transcript_keep_days").and_then(whole);
    if let Some(days) = days.filter(|days| (1..=365).contains(days)) {
        config.insert("transcript_keep_days".to_string(), json!(days));
    }
    config.insert(
        "callback_minutes".to_string(),
        json!({ "default": usual, "min": least, "max": most }),
    );
    Some(Value::Object(config))
}

/// The team of a call, as the voice and the router are told of it.
pub fn team(config: &Value) -> String {
    let empty = Vec::new();
    let members = config["agents"].as_array().unwrap_or(&empty).iter();
    let named: Vec<String> = members
        .map(|member| {
            let (name, role) = (
                member["name"].as_str().unwrap_or(""),
                member["role"].as_str().unwrap_or(""),
            );
            if role.is_empty() {
                name.to_string()
            } else {
                format!("{name} ({role})")
            }
        })
        .collect();
    named.join(", ")
}

/// Default BCP-47 language tag when a live-call profile omits `language`.
pub const DEFAULT_LANGUAGE: &str = "en-US";

fn bcp47_tag(tag: &str) -> bool {
    let mut parts = tag.split('-');
    let Some(primary) = parts.next() else {
        return false;
    };
    if !(2..=3).contains(&primary.len()) || !primary.bytes().all(|b| b.is_ascii_alphabetic()) {
        return false;
    }
    tag.len() <= 35
        && parts.all(|part| {
            (1..=8).contains(&part.len()) && part.bytes().all(|b| b.is_ascii_alphanumeric())
        })
}

fn call_opening_line(language: Option<&str>) -> String {
    match language.map(python::strip).filter(|lang| !lang.is_empty()) {
        Some(lang) => format!(
            "This is a live phone call with the user, spoken in real time (language: {lang})."
        ),
        None => "This is a live phone call with the user, spoken in real time.".to_string(),
    }
}

/// What the voice of a call with tools is told of them.
pub fn overlay(config: &Value) -> String {
    overlay_in(config, config["language"].as_str())
}

/// What the voice of a call with tools is told of them, parameterized by BCP-47 language tag.
pub fn overlay_in(config: &Value, language: Option<&str>) -> String {
    [
        call_opening_line(language),
        "- The user called you from the Clarp app. There is no event, camera observation or event log in this call.".to_string(),
        "- Speak plainly: no <speak> tags or SSML, no markup, no stage directions.".to_string(),
        "- Nothing has been played to the user yet. You begin the call with the opening line you are given, once.".to_string(),
        "- You DO have real tools in this call, run for you by the Host while you keep talking: you can give work to your".to_string(),
        format!(
            "  team ({}), check what a team member is doing, and schedule a call back to the user.",
            team(config)
        ),
        "- When the user gives the team a task or asks you to do something, say briefly and naturally what you are doing".to_string(),
        "  (\"I'm assigning this to the team now\") and hand the turn on; the Host carries it out. Never stop talking to wait.".to_string(),
        "- Host notes in this call tell you what was actually done. Only claim an action that a Host note confirms or that".to_string(),
        "  you are handing on right now; never invent a result, a finding or a finished task.".to_string(),
        "- Where a procedure revision is marked withdrawn, never follow it; follow the current revision.".to_string(),
    ]
    .join("\n")
}

/// The tools a router of a call may propose, as it is told of them.
pub fn offered(config: &Value) -> Value {
    let empty = Vec::new();
    let members = config["agents"].as_array().unwrap_or(&empty);
    let sessions: Vec<&Value> = members.iter().map(|member| &member["session"]).collect();
    let who: Vec<String> = members
        .iter()
        .map(|member| {
            format!(
                "{}={}",
                member["name"].as_str().unwrap_or(""),
                member["session"].as_str().unwrap_or("")
            )
        })
        .collect();
    let agent = json!({
        "type": "string", "enum": sessions,
        "description": format!("The team member's session: {}", who.join(", ")),
    });
    let tool = |name: &str, description: &str, properties: Value, required: Value| {
        json!({
            "type": "function", "name": name, "description": description,
            "parameters": {
                "type": "object", "properties": properties, "required": required,
                "additionalProperties": false,
            },
        })
    };
    let mut tools = vec![
        tool(
            "delegate_to_agent",
            "Give one team member real work now. One call per member.",
            json!({
                "agent": agent,
                "request": {
                    "type": "string", "maxLength": REQUEST_SIGNS,
                    "description": format!(
                        "The concrete instruction, at most {REQUEST_SIGNS} characters."
                    ),
                },
            }),
            json!(["agent", "request"]),
        ),
        tool(
            "get_agent_status",
            "Read what one team member is doing right now.",
            json!({ "agent": agent }),
            json!(["agent"]),
        ),
        tool(
            "read_agent_transcript",
            "Read one team member's latest messages without prompting them.",
            json!({ "agent": agent, "limit": { "type": "integer", "minimum": 1, "maximum": 5 } }),
            json!(["agent"]),
        ),
        tool(
            "ask_my_agent",
            "Ask your own full agent (shell, gh, skills) to find something out or check something, e.g. an issue \
             board, a repo or a status. Its answer comes back into the call in parts. Use it for questions you \
             cannot answer yourself.",
            json!({ "question": { "type": "string", "description": "The question, with the needed context." } }),
            json!(["question"]),
        ),
        tool(
            "read_result",
            "Read an answer that already came back again, or continue it, from the stored text, without asking \
             anyone again. Omit operation_id for the latest; omit from_part to continue.",
            json!({
                "operation_id": { "type": "string" },
                "from_part": { "type": "integer", "minimum": 1 },
                "verbatim": { "type": "boolean" },
            }),
            json!([]),
        ),
    ];
    if config["callback"]["kind"] != "none" {
        let bounds = &config["callback_minutes"];
        tools.push(tool(
            "schedule_callback",
            "Call the user back after some minutes with the team's status. At most one call back is pending; \
             asking again returns the one already scheduled.",
            json!({
                "minutes": { "type": "integer", "minimum": bounds["min"], "maximum": bounds["max"] },
                "reason": { "type": "string" },
            }),
            json!(["minutes", "reason"]),
        ));
        tools.push(tool(
            "cancel_callback",
            "Cancel the pending call back, only when the user explicitly asks.",
            json!({}),
            json!([]),
        ));
    }
    Value::Array(tools)
}

mod snapshot;
pub use snapshot::*;

#[cfg(test)]
mod tests;
