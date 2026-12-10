use jiff::Timestamp;
use jiff::tz::TimeZone;
use serde_json::{Map, Value, json};

use super::super::delegations::Delegation;
use super::*;

/// The kind and the id something is told under: without the blanks around them.
pub(super) fn told_as<'a>(kind: &'a str, id: &'a str) -> Result<(&'a str, &'a str), &'static str> {
    let id = python::strip(id);
    if id.is_empty() {
        return Err(NO_ID);
    }
    let kind = python::first(python::strip(kind), KIND_SIGNS);
    if kind.is_empty() {
        return Err(NO_KIND);
    }
    Ok((kind, id))
}

/// The zone of this name, as the table of zones has it; the world's own time where it has
/// none of that name. What a Host tells the times of an excerpt in: the zone of its machine.
pub fn zone_named(name: &str) -> TimeZone {
    TimeZone::get(name).unwrap_or(TimeZone::UTC)
}

/// How long before now something happened, in a few words.
pub fn age_phrase(ms: i64, now_ms: i64) -> String {
    let seconds = (now_ms - ms).max(0) / 1000;
    for (unit, size) in [("day", 86_400), ("hour", 3600), ("minute", 60)] {
        if seconds >= size {
            let count = seconds / size;
            let many = if count == 1 { "" } else { "s" };
            return format!("{count} {unit}{many} ago");
        }
    }
    "less than a minute ago".to_string()
}

/// A moment as it is written for a voice: on the clocks of a zone, to the second, with how
/// far those clocks are from the world's. `None`: no clock shows it.
pub fn iso_time(ms: i64, zone: &TimeZone) -> Option<String> {
    let moment = Timestamp::from_millisecond(ms).ok()?;
    let shown = moment.to_zoned(zone.clone());
    Some(shown.strftime("%Y-%m-%dT%H:%M:%S%:z").to_string())
}

/// A record with when it happened, told as a time and as how long ago. One without a time
/// is as it is, and one whose time no clock shows is without it.
fn dated(
    mut row: Map<String, Value>,
    key: &str,
    now_ms: i64,
    zone: &TimeZone,
) -> Map<String, Value> {
    let Some(ms) = row.get(key).and_then(Value::as_i64) else {
        return row;
    };
    match iso_time(ms, zone) {
        Some(time) => {
            row.insert(key.to_string(), json!(time));
            row.insert("age".to_string(), json!(age_phrase(ms, now_ms)));
        }
        None => {
            row.shift_remove(key);
        }
    }
    row
}

/// What of a result is shown in an excerpt: what its agent marked to be spoken, else the
/// whole, cut back to whole sentences until the record has room, and said to be cut.
pub fn result_payload(row: &Delegation, room: usize) -> Map<String, Value> {
    let asked = row.request_text.split("<oracle-reference-data>").next();
    let asked = python::strip(asked.unwrap_or(""));
    let mut finding = relay::result_text(&row.result_text, &row.error);
    let mut cut = false;
    let shown_agent = if row.session == super::super::INTERNAL_PRIMARY_SESSION {
        "Oracle"
    } else {
        row.session.as_str()
    };
    let record = |finding: &str, cut: bool| {
        let mut record = Map::new();
        record.insert("operation_id".to_string(), json!(row.delegation_id));
        record.insert("agent".to_string(), json!(shown_agent));
        record.insert("status".to_string(), json!(row.status.word()));
        record.insert("finding".to_string(), json!(finding));
        record.insert("finding_excerpt".to_string(), json!(cut));
        record.insert(
            "request_excerpt".to_string(),
            json!(python::first(asked, 120)),
        );
        let longer = asked.chars().count() > 120;
        record.insert("request_excerpt_truncated".to_string(), json!(longer));
        record
    };
    let written = |record: &Map<String, Value>| python::compact(&Value::Object(record.clone()));
    while !finding.is_empty() && written(&record(&finding, cut)).chars().count() > room {
        // A whole sentence less; of one sentence that is too long, eighty signs less.
        let ends = [". ", "! ", "? "].map(|end| finding.rfind(end));
        finding = match ends.into_iter().flatten().max().filter(|end| *end > 0) {
            Some(end) => finding[..=end].to_string(),
            None => {
                let signs = finding.chars().count().saturating_sub(80);
                python::first(&finding, signs).to_string()
            }
        };
        cut = true;
    }
    record(&finding, cut)
}

/// What a thread is to its voice when a call begins.
#[derive(Debug, Clone, Copy)]
pub struct Excerpt<'a> {
    pub thread_id: &'a str,
    /// What was kept of the talk.
    pub state: &'a Value,
    /// The work of the thread, the newest first ([`Memory::work`]).
    pub work: &'a [&'a Delegation],
    /// What the user added to the thread.
    pub contexts: &'a [Value],
    /// The agents there are and the Oracle's contact, as the tools of the fleet list them.
    pub roster: &'a Value,
}

/// The excerpt of a thread a call begins with: the newest result first, then the talk from
/// its end, what the user added, and the other work, each record whole or not at all.
pub fn history(excerpt: &Excerpt, now_ms: i64, zone: &TimeZone) -> Value {
    let over = |row: &&&Delegation| {
        !row.status.active() && !(row.result_text.is_empty() && row.error.is_empty())
    };
    let reserved = excerpt.work.iter().find(over).or(excerpt.work.first());
    let agents = excerpt.roster["agents"]
        .as_array()
        .map_or(&[][..], Vec::as_slice);
    let names: Vec<Value> = agents
        .iter()
        .take(AGENTS_NAMED)
        .map(|agent| json!({ "name": agent["name"], "session": agent["session"] }))
        .collect();
    let mut payload = Map::new();
    payload.insert("thread_id".to_string(), json!(excerpt.thread_id));
    payload.insert("now".to_string(), json!(iso_time(now_ms, zone)));
    payload.insert("reference_only".to_string(), json!(true));
    payload.insert("await_current_request".to_string(), json!(true));
    for list in ["recent_conversation", "work", "user_context"] {
        payload.insert(list.to_string(), json!([]));
    }
    payload.insert("replay_guidance".to_string(), json!(GUIDANCE));
    payload.insert(
        "roster".to_string(),
        json!({
            "agents": names,
            "oracle_contact": excerpt.roster["oracle_contact"],
            "is_excerpt": agents.len() > AGENTS_NAMED,
        }),
    );
    let with_time = |row: Map<String, Value>, of: &Delegation| {
        let mut row = row;
        row.insert("updated_at".to_string(), json!(of.updated_at));
        dated(row, "updated_at", now_ms, zone)
    };
    let newest: Vec<Map<String, Value>> = reserved
        .iter()
        .map(|row| with_time(result_payload(row, RESULT_ROOM), row))
        .collect();
    let said = excerpt.state["fragments"]
        .as_array()
        .map_or(&[][..], Vec::as_slice);
    let said: Vec<Map<String, Value>> = said
        .iter()
        .rev()
        .filter_map(|row| row.as_object().cloned())
        .map(|row| dated(row, "at", now_ms, zone))
        .collect();
    let added: Vec<Map<String, Value>> = excerpt
        .contexts
        .iter()
        .filter_map(|row| row.as_object().cloned())
        .collect();
    let other = excerpt
        .work
        .iter()
        .filter(|row| reserved.is_none_or(|reserved| reserved.delegation_id != row.delegation_id));
    let other: Vec<Map<String, Value>> = other
        .map(|row| {
            let answer = if row.result_text.is_empty() {
                &row.error
            } else {
                &row.result_text
            };
            let shown_agent = if row.session == super::super::INTERNAL_PRIMARY_SESSION {
                "Oracle"
            } else {
                row.session.as_str()
            };
            let mut record = Map::new();
            record.insert("operation_id".to_string(), json!(row.delegation_id));
            record.insert("agent".to_string(), json!(shown_agent));
            record.insert("status".to_string(), json!(row.status.word()));
            record.insert("request".to_string(), json!(row.request_text));
            record.insert("result".to_string(), json!(answer));
            with_time(record, row)
        })
        .collect();
    let lists = [
        ("work", newest),
        ("recent_conversation", said),
        ("user_context", added),
        ("work", other),
    ];
    for (list, rows) in lists {
        for row in rows {
            let mut longer = payload.clone();
            if let Some(Value::Array(there)) = longer.get_mut(list) {
                there.push(Value::Object(row));
            }
            if python::canonical(&Value::Object(longer.clone())).len() <= HISTORY_BYTES {
                payload = longer;
            }
        }
    }
    if let Some(Value::Array(said)) = payload.get_mut("recent_conversation") {
        said.reverse();
    }
    payload.insert("history_is_excerpt".to_string(), json!(true));
    let text = format!(
        "{HISTORY_HEAD}{}",
        python::canonical(&Value::Object(payload))
    );
    json!([{
        "type": "message",
        "role": "user",
        "content": [{ "type": "input_text", "text": text }],
    }])
}
