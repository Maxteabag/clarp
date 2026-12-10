//! Calls: the Host's record of a hands-free conversation with several agents.
//!
//! The phone captures and plays. The Host keeps who is in the call, who is on hold and who
//! has the floor, so that agents can manage the call for their user ("can we add Mike?",
//! "put Solu on hold"). Nothing here reads what was said: the record changes only by an
//! explicit request (the app's buttons, an agent's own tool) and by routing, which moves
//! the floor to whoever was spoken to. One live call for each phone that owns one; the
//! newest twenty that ended are kept beside it.
//!
//! This is the Python Host's contract (`docs/group-calls.md`, `server/lib/group_calls.py`)
//! as rules without a store, a clock or a stream: a request is given the moment, the
//! Host's roster and a new id, and says what it answers, what the apps are told and what
//! is noted in the agents' conversations.
//!
//! Held to the Python Host's own module by `tests/fixtures/calls-vectors.json`.

use std::collections::{BTreeMap, BTreeSet};

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::{difflib, python};

/// Who the Host's own tools act as: for whichever phone's call.
pub const ADMINISTRATOR: &str = "administrator";

/// What the trace of a call's opening turn begins with: the turn in which an agent that rang
/// says its opening line.
pub const OPENING_TRACE: &str = "callopen-";
/// How many agents a call holds.
pub const MOST: usize = 8;
/// How many ended calls are kept for each phone.
pub const KEPT_ENDED: usize = 20;
/// A call nothing happened to for this long is over.
pub const STALE_MS: i64 = 12 * 60 * 60 * 1000;
/// How long the beginning of a name must be to stand for it, and how alike a spoken name
/// must be.
const PREFIX_LEAST: usize = 3;
const ALIKE_LEAST: f64 = 0.75;

const LIVE: &str = "live";
const ACTIVE: &str = "active";
const INVITED: &str = "invited";
const ON_HOLD: &str = "on_hold";
const LEFT: &str = "left";

/// A request that is refused: the status and what the asker is told.
#[derive(Debug, Clone, PartialEq)]
pub struct Refused {
    pub status: u16,
    pub body: Value,
}

pub(crate) fn refused(status: u16, error: &str) -> Refused {
    Refused {
        status,
        body: json!({ "ok": false, "error": error }),
    }
}

pub(crate) fn refused_with(status: u16, error: &str, more: Value) -> Refused {
    let mut body = json!({ "ok": false, "error": error });
    if let (Some(body), Value::Object(more)) = (body.as_object_mut(), more) {
        body.extend(more);
    }
    Refused { status, body }
}

/// An agent that may be asked into a call: one the app shows as a contact (not archived).
/// A helper is another agent's sub-agent: found by its session, never by its name.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Contact {
    pub session: String,
    pub agent_id: String,
    pub persona: String,
    pub helper: bool,
}

/// The letters and digits of a name, small.
fn letters(value: &str) -> String {
    let small = value.to_lowercase();
    small
        .chars()
        .filter(|sign| sign.is_alphanumeric())
        .collect()
}

/// `mike` for `mike-86db`: the part of a session name that is said.
fn stem(session: &str) -> String {
    match session.rsplit_once('-') {
        Some((head, tail))
            if !head.is_empty()
                && !tail.is_empty()
                && tail.chars().all(char::is_alphanumeric)
                && tail.chars().count() <= 8 =>
        {
            letters(head)
        }
        _ => letters(session),
    }
}

/// How well a spoken name fits an agent: 3 the same, 2 one begins the other, 1 alike.
fn score(spoken: &str, contact: &Contact) -> u8 {
    let mut best = 0;
    for name in [letters(&contact.persona), stem(&contact.session)] {
        if name.is_empty() {
            continue;
        }
        if spoken == name {
            return 3;
        }
        let begins = name.starts_with(spoken) || spoken.starts_with(&name);
        if spoken.chars().count() >= PREFIX_LEAST && begins {
            best = best.max(2);
        } else {
            let signs = |text: &str| -> Vec<String> { text.chars().map(String::from).collect() };
            let (said, known) = (signs(spoken), signs(&name));
            let said: Vec<&str> = said.iter().map(String::as_str).collect();
            let known: Vec<&str> = known.iter().map(String::as_str).collect();
            if difflib::ratio(&said, &known) >= ALIKE_LEAST {
                best = best.max(1);
            }
        }
    }
    best
}

fn brief(contact: &Contact) -> Value {
    json!({ "session": contact.session, "persona": contact.persona })
}

/// The one agent a typed or spoken name means. A session name or an agent's name as it is
/// written first; then a spoken approximation of either. Of two that fit equally, the one
/// that is in the call (`in_call`) is meant, when one of them is.
pub fn named<'a>(
    name: &str,
    roster: &'a [Contact],
    in_call: &[&str],
) -> Result<&'a Contact, Refused> {
    let wanted = python::strip(name);
    let small = wanted.to_lowercase();
    if let Some(found) = roster
        .iter()
        .find(|contact| contact.session.to_lowercase() == small)
    {
        return Ok(found);
    }
    let by_name: Vec<&Contact> = roster
        .iter()
        .filter(|contact| !contact.helper && contact.persona.to_lowercase() == small)
        .collect();
    match by_name.as_slice() {
        [one] if !wanted.is_empty() => return Ok(one),
        [_, _, ..] if !wanted.is_empty() => {
            let inside: Vec<&&Contact> = by_name
                .iter()
                .filter(|contact| in_call.contains(&contact.session.as_str()))
                .collect();
            if let [one] = inside.as_slice() {
                return Ok(one);
            }
            let candidates: Vec<Value> = by_name.iter().map(|contact| brief(contact)).collect();
            return Err(refused_with(
                409,
                "ambiguous agent",
                json!({ "candidates": candidates }),
            ));
        }
        _ => {}
    }
    let spoken = letters(wanted);
    if spoken.is_empty() {
        return Err(refused(404, "unknown agent"));
    }
    let scored: Vec<(u8, &Contact)> = roster
        .iter()
        .filter(|contact| !contact.helper)
        .map(|contact| (score(&spoken, contact), contact))
        .collect();
    let top = scored.iter().map(|(score, _)| *score).max().unwrap_or(0);
    let mut found: Vec<&Contact> = scored
        .iter()
        .filter(|(score, _)| *score == top && *score > 0)
        .map(|(_, contact)| *contact)
        .collect();
    if found.len() > 1 {
        let inside: Vec<&Contact> = found
            .iter()
            .filter(|contact| in_call.contains(&contact.session.as_str()))
            .copied()
            .collect();
        if inside.len() == 1 {
            found = inside;
        }
    }
    match found.as_slice() {
        [] => Err(refused(404, "unknown agent")),
        [one] => Ok(one),
        many => {
            let candidates: Vec<Value> = many.iter().map(|contact| brief(contact)).collect();
            Err(refused_with(
                409,
                "ambiguous agent",
                json!({ "candidates": candidates }),
            ))
        }
    }
}

/// One agent in a call.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Participant {
    pub session: String,
    pub agent_id: String,
    pub persona: String,
    /// `invited` (added, not yet spoken to), `active`, `on_hold`, `left`.
    pub state: String,
    pub joined_at: i64,
    pub changed_at: i64,
}

impl Participant {
    /// Whether it takes speech and may have the floor.
    fn reachable(&self) -> bool {
        self.state == ACTIVE || self.state == INVITED
    }

    fn set(&mut self, state: &str, now_ms: i64) -> bool {
        if self.state == state {
            return false;
        }
        self.state = state.to_string();
        self.changed_at = now_ms;
        true
    }
}

/// A call, as it is kept.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Call {
    pub call_id: String,
    pub host_id: String,
    /// The phone that owns it.
    pub principal: String,
    /// `live` or `ended`.
    pub state: String,
    /// Why it ended: `ended`, `empty`, `superseded`, `stale`.
    pub reason: String,
    /// One more with every change. An app drops what is not newer than what it has.
    pub revision: u64,
    pub started_at: i64,
    pub ended_at: Option<i64>,
    /// The session that gets what names nobody; empty when nobody can take speech.
    pub floor: String,
    pub participants: Vec<Participant>,
    // What follows is the Host's own, kept under the names the Python Host keeps it under
    // and told to nobody.
    /// Who had the floor, the latest last: where it goes back to.
    #[serde(default, rename = "_floor_order")]
    floor_order: Vec<String>,
    /// The request that started it: the same request again is the same call.
    #[serde(default, rename = "_request_id")]
    request_id: String,
    #[serde(default, rename = "_changed_at")]
    changed_at: i64,
    /// Whom the call's latest utterance went to, and when.
    #[serde(default, rename = "_routed", skip_serializing_if = "Option::is_none")]
    routed: Option<Routed>,
    /// What the agent that placed the call said it is about (an answered ring).
    #[serde(default, rename = "_ring", skip_serializing_if = "Option::is_none")]
    ring: Option<Value>,
}

/// Whom an utterance of a call went to, and when.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct Routed {
    session: String,
    at: i64,
}

impl Call {
    pub fn is_live(&self) -> bool {
        self.state == LIVE
    }

    fn place(&self, session: &str) -> Option<usize> {
        self.participants
            .iter()
            .position(|part| part.session == session)
    }

    /// Whom the call's latest utterance went to, and when.
    pub fn routed(&self) -> Option<(&str, i64)> {
        self.routed
            .as_ref()
            .map(|routed| (routed.session.as_str(), routed.at))
    }

    /// What the agent that placed the call said it is about.
    pub fn ring(&self) -> Option<&Value> {
        self.ring.as_ref()
    }

    /// As an app and an agent's tool read it.
    pub fn told(&self, now_ms: i64) -> Value {
        json!({
            "call_id": self.call_id, "host_id": self.host_id, "principal": self.principal,
            "state": self.state, "reason": self.reason, "revision": self.revision,
            "started_at": self.started_at, "ended_at": self.ended_at, "floor": self.floor,
            "participants": self.participants, "server_now": now_ms,
        })
    }

    fn give_floor(&mut self, session: &str) -> bool {
        if self.floor == session {
            return false;
        }
        self.floor = session.to_string();
        self.floor_order.retain(|had| had != session);
        self.floor_order.push(session.to_string());
        true
    }

    /// The one who has the floor can take speech no more: it goes to the one who had it
    /// last among those who can, else to the first who can, else to nobody.
    fn pass_floor(&mut self) {
        let reachable = |call: &Self, session: &str| {
            let part = call.place(session).map(|place| &call.participants[place]);
            part.is_some_and(Participant::reachable)
        };
        if !self.floor.is_empty() && reachable(self, &self.floor) {
            return;
        }
        let mut had = self.floor_order.iter().rev();
        if let Some(session) = had.find(|&session| reachable(self, session)).cloned() {
            self.floor = session;
            return;
        }
        match self.participants.iter().find(|part| part.reachable()) {
            Some(first) => {
                self.floor = first.session.clone();
                self.floor_order.push(first.session.clone());
            }
            None => self.floor = String::new(),
        }
    }

    fn finish(&mut self, reason: &str, now_ms: i64) {
        for part in &mut self.participants {
            part.set(LEFT, now_ms);
        }
        self.state = "ended".to_string();
        self.reason = reason.to_string();
        self.floor = String::new();
        self.ended_at = Some(now_ms);
    }

    /// Those still in the call, without the ones named.
    fn others(&self, without: &str) -> Vec<&Participant> {
        let still = self.participants.iter();
        still
            .filter(|part| part.session != without && part.state != LEFT)
            .collect()
    }
}

/// How many things that were said a call's header quotes, how long it may be with them,
/// and how long one of them may be.
pub const QUOTES_MOST: usize = 12;
pub const QUOTED_SIGNS_MOST: usize = 1_500;
pub const QUOTE_SIGNS_MOST: usize = 280;
/// How long after the user spoke to an agent in a call that agent's turns are the call's.
pub const ROUTE_FRESH_MS: i64 = 10 * 60 * 1000;

/// Something that was said in a call: in whose conversation, whether the user said it (to
/// that agent) or the agent did, and the words as a reader sees them, on one line.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Said<'a> {
    pub agent_id: &'a str,
    pub by_user: bool,
    pub text: &'a str,
}

impl Call {
    /// What was said in the call since this session's agent last spoke, the oldest first,
    /// as short lines that say who said it: the newest twelve, and no more than fits. What
    /// the agent is answering now is its prompt, and is not quoted.
    fn quotes(&self, session: &str, said: &[Said]) -> Vec<String> {
        let Some(me) = self.place(session).map(|place| &self.participants[place]) else {
            return Vec::new();
        };
        let persona_of = |agent_id: &str| {
            let part = self
                .participants
                .iter()
                .find(|part| part.agent_id == agent_id);
            part.map(|part| part.persona.as_str())
        };
        let in_call: Vec<&Said> = said
            .iter()
            .filter(|one| persona_of(one.agent_id).is_some())
            .collect();
        let mine = |one: &&Said| one.agent_id == me.agent_id;
        let after_own = in_call
            .iter()
            .rposition(|one| mine(one) && !one.by_user)
            .map_or(0, |last| last + 1);
        let mut since = &in_call[after_own..];
        while let [rest @ .., last] = since
            && mine(last)
            && last.by_user
        {
            since = rest;
        }
        let (mut quotes, mut used) = (Vec::new(), 0);
        for one in since.iter().rev() {
            let text = if one.text.chars().count() <= QUOTE_SIGNS_MOST {
                one.text.to_string()
            } else {
                let cut: String = one.text.chars().take(QUOTE_SIGNS_MOST - 1).collect();
                format!("{}…", cut.trim_end_matches(python::blank))
            };
            let persona = persona_of(one.agent_id).unwrap_or("");
            let line = if one.by_user {
                format!("User -> {persona}: {text}")
            } else {
                format!("{persona}: {text}")
            };
            let signs = line.chars().count();
            if quotes.len() >= QUOTES_MOST || used + signs > QUOTED_SIGNS_MOST {
                break;
            }
            used += signs;
            quotes.push(line);
        }
        quotes.reverse();
        quotes
    }

    /// What an agent of the call is told with a turn in which the user speaks to it: who
    /// else is in the call, who is on hold, what it rang about when it placed the call, and
    /// what was said since it last spoke. It goes with what the tool is told, never into the
    /// user's words.
    pub fn header(&self, session: &str, said: &[Said]) -> String {
        self.header_with_opening(session, said, None)
    }

    pub fn header_with_opening(
        &self,
        session: &str,
        said: &[Said],
        opening: Option<&str>,
    ) -> String {
        let Some(me) = self.place(session).map(|place| &self.participants[place]) else {
            return String::new();
        };
        let others: Vec<&Participant> = self
            .participants
            .iter()
            .filter(|part| part.session != session && part.reachable())
            .collect();
        let held: Vec<&Participant> = self
            .participants
            .iter()
            .filter(|part| part.state == ON_HOLD)
            .collect();
        let mut first = format!(
            "[Group call] You are {}, on a voice call with the user",
            me.persona
        );
        if !others.is_empty() {
            first.push_str(&format!(", {}", names(&others)));
        }
        first.push('.');
        if !held.is_empty() {
            first.push_str(&format!(" On hold: {}.", names(&held)));
        }
        first.push_str(concat!(
            " The user is talking to you now. The other participants do not hear this turn;",
            " they see it quoted like the lines below when they speak next.",
        ));
        let mut lines = vec![first];
        if let Some(placed) = &self.ring
            && placed["session"] == session
        {
            let word = |key: &str| placed[key].as_str().unwrap_or("");
            if placed["opening_mode"] == "listen_first" {
                let opening = if opening == Some("initiative_started") {
                    "They answered and you opened the conversation."
                } else {
                    "They answered and spoke first; respond to what they said."
                };
                lines.push(format!(
                    "You called the user about: {}. {opening}",
                    word("reason")
                ));
            } else {
                lines.push(format!(
                "You called the user about: {}. They answered and heard your opening line: \"{}\"",
                word("reason"),
                word("opening_line"),
            ));
            }
        }
        let quotes = self.quotes(session, said);
        if !quotes.is_empty() {
            lines.push("Since you last spoke:".to_string());
            lines.extend(quotes);
        }
        lines.join("\n")
    }
}

/// "Theo, Mike and Nadia".
fn names(parts: &[&Participant]) -> String {
    let names: Vec<&str> = parts.iter().map(|part| part.persona.as_str()).collect();
    match names.as_slice() {
        [] => String::new(),
        [one] => (*one).to_string(),
        [first @ .., last] => format!("{} and {last}", first.join(", ")),
    }
}

/// A notice for the conversation of an agent a change concerns: quiet, never spoken.
mod book;
pub use book::*;
