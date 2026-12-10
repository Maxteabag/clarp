use serde_json::{Map, Value, json};

use super::*;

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

pub(super) fn bcp47_tag(tag: &str) -> bool {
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

pub(super) fn call_opening_line(language: Option<&str>) -> String {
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

