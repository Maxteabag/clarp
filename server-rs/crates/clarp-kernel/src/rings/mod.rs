//! Rings: an agent calls its owner.
//!
//! An agent that needs its user now, by voice, asks the Host to ring the owner's phone with
//! a reason and the line it will open with. The phone shows an incoming call. Answering
//! starts an ordinary call with that agent on the floor ([`crate::calls`]), and the opening
//! line, already voiced in the agent's own voice, is heard first.
//!
//! A ring is a request; answering is the user's. The Host records the ring, says who may
//! ring and how often, and ends every ring one way: answered, declined, cancelled by the
//! agent, or missed when nobody took it in time. Every request, refused or not, and every
//! outcome is written to a trail the owner can read.
//!
//! This is the Python Host's contract (`docs/agent-rings.md`, `server/lib/agent_rings.py`)
//! as rules without a store, a clock, a voice or a phone: a request is given the moment and
//! the Host's agents, and says what it answers, what the apps are told, what phones are
//! pushed and what is noted in the agent's conversation. A ring asks for one of two kinds of
//! conversation, and is placed and answered as the kind it is ([`Rings::admit`],
//! [`Rings::answer`]): the ordinary one here, and the one held as a live voice call in
//! [`live`]. A ring that listens first is another contract this Host does not have: asked
//! for, it is refused in words that tell the caller how to ring instead.
//!
//! Held to the Python Host's own module by `tests/fixtures/rings-vectors.json` and
//! `tests/fixtures/live-ring-vectors.json`.

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::calls::{Contact, Refused, refused, refused_with};
use crate::python;

pub mod binding;
mod live;
pub mod opening;

mod state;
#[cfg(test)]
mod tests;
pub use live::{
    Admission, Android, Claim, Given, JOIN_MS, Joined, Live, Minted, Profiles, Sent, World,
    alert_follows, claimed,
};

/// How long a ring rings before it is missed.
pub const RING_MS: i64 = 45 * 1000;
/// Total time from placement for the original VoIP recipients.
pub const ANSWER_GRACE_MS: i64 = 90 * 1000;
const ANSWERS_KEPT: usize = 32;
/// How long an agent waits between its rings.
pub const BETWEEN_MS: i64 = 60 * 1000;
const HOUR_MS: i64 = 60 * 60 * 1000;
/// How many rings a Host places in an hour.
pub const HOURLY_MOST: usize = 10;
/// How many rings are kept, and how many lines of the trail.
pub const KEPT: usize = 50;
pub const AUDIT_KEPT: usize = 200;
/// How many lines of the trail the owner is shown, the newest first.
pub const AUDIT_SHOWN: usize = 50;
/// How long a reason and an opening line may be.
pub const REASON_MOST: usize = 200;
pub const OPENING_MOST: usize = 600;

const RINGING: &str = "ringing";
const ANSWERED: &str = "answered";
const DECLINED: &str = "declined";
const MISSED: &str = "missed";
const CANCELLED: &str = "cancelled";

/// The ways a conversation of a ring can be held.
const CLASSIC: &str = "classic";
const LIVE: &str = "agent_live_v1";
/// The ways a ring can open. This Host has the first.
const SAY: &str = "say";
const LISTEN_FIRST: &str = "listen_first";

/// One response to a paired phone's stable classic ring-answer request.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AnswerReceipt {
    principal: String,
    request_id: String,
    nonce: String,
    status: Option<u16>,
    body: Value,
}

/// One ring, as it is kept and as an app reads it.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Ring {
    pub ring_id: String,
    pub session: String,
    pub persona: String,
    pub agent_id: String,
    /// Why the agent calls: what the incoming call shows.
    pub reason: String,
    /// What the agent says first when the user answers.
    pub opening_line: String,
    /// Where that line is, voiced; empty when it could not be voiced: the phone shows it.
    #[serde(default)]
    pub opening_audio_url: String,
    /// `ringing`, `answered`, `declined`, `missed` or `cancelled`.
    pub state: String,
    pub created_at: i64,
    pub expires_at: i64,
    /// Device principals selected for the VoIP push at placement, never on the wire.
    #[serde(
        default,
        rename = "_answer_devices",
        skip_serializing_if = "Vec::is_empty"
    )]
    pub answer_devices: Vec<String>,
    #[serde(
        default,
        rename = "_answer_receipts",
        skip_serializing_if = "Vec::is_empty"
    )]
    pub answer_receipts: Vec<AnswerReceipt>,
    #[serde(default)]
    pub ended_at: Option<i64>,
    /// The phone that answered.
    #[serde(default)]
    pub answered_by: String,
    /// The call the answer started.
    #[serde(default)]
    pub call_id: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub opening_mode: String,
    #[serde(default, rename = "_host_gen", skip_serializing_if = "Value::is_null")]
    pub generation: Value,
    #[serde(default, rename = "_opening", skip_serializing_if = "Value::is_null")]
    pub opening: Value,
    /// How its conversation is held when not as a call: `agent_live_v1`, live with a voice.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub conversation_mode: String,
    /// What a ring held as a live voice call keeps of it. Kept, and never shown.
    #[serde(default, rename = "_live", skip_serializing_if = "Option::is_none")]
    pub live: Option<Box<Live>>,
}

impl Ring {
    fn rings(&self) -> bool {
        self.state == RINGING
    }

    /// A ring nobody took can be held as no live call any more: what its voice would have
    /// been told is let go.
    fn unheld(&mut self) {
        if let Some(live) = self.live.as_mut() {
            live.shed();
        }
    }

    /// A call the user started with the agent: this phone's own, and no ring of the agent's.
    pub fn of_the_user(&self) -> Option<&str> {
        let live = self.live.as_ref()?;
        (!live.user_call.is_empty()).then_some(live.user_call.as_str())
    }

    /// As an app and an agent's tool read it.
    pub fn told(&self, now_ms: i64) -> Value {
        let mut told = serde_json::to_value(self).unwrap_or_else(|_| json!({}));
        if let Some(fields) = told.as_object_mut() {
            fields.shift_remove("_live");
            fields.shift_remove("_answer_devices");
            fields.shift_remove("_answer_receipts");
            fields.shift_remove("_host_gen");
            fields.shift_remove("_opening");
            if !self.opening.is_null() {
                fields.insert("opening".into(), opening::public(&self.opening, false));
            }
            if self.of_the_user().is_some() {
                fields.insert("origin".to_string(), json!("user_call"));
            }
        }
        told["server_now"] = json!(now_ms);
        told
    }

    /// What the apps are told when it changes.
    fn event(&self, now_ms: i64) -> Value {
        let mut event = json!({
            "type": "agent-ring", "ring_id": self.ring_id, "session": self.session,
            "agent_id": self.agent_id, "persona": self.persona, "reason": self.reason,
            "opening_line": self.opening_line, "opening_audio_url": self.opening_audio_url,
            "state": self.state, "created_at": self.created_at, "expires_at": self.expires_at,
            "ended_at": self.ended_at, "answered_by": self.answered_by, "call_id": self.call_id,
            "server_now": now_ms,
        });
        if !self.opening_mode.is_empty() {
            event["opening_mode"] = json!(self.opening_mode);
        }
        if !self.opening.is_null() {
            event["opening"] = opening::public(&self.opening, false);
        }
        if !self.conversation_mode.is_empty() {
            event["conversation_mode"] = json!(self.conversation_mode);
        }
        event
    }
}

/// An agent as the rules of ringing see it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Caller {
    pub session: String,
    pub persona: String,
    pub agent_id: String,
    /// A muted agent does not ring.
    pub muted: bool,
    /// An agent that is a contact: not archived, and not one that only tidies up.
    pub can_call: bool,
}

/// The agents of the Host: those a name may mean, and any of them by its id.
#[derive(Clone, Copy)]
pub struct People<'a> {
    pub roster: &'a [Contact],
    pub known: &'a dyn Fn(&str) -> Option<Caller>,
}

/// A request to ring.
#[derive(Debug, Clone, Copy)]
pub struct Asked<'a> {
    /// The agent whose turn asks, proven by the turn: it rings as itself only. Empty: the
    /// owner's own tools, which name the agent.
    pub turn_agent_id: &'a str,
    /// The agent the request names.
    pub agent: &'a str,
    pub reason: &'a str,
    pub opening_line: &'a str,
    /// How the conversation is to be held; null: as a call.
    pub conversation_mode: &'a Value,
    /// What a live voice call would be told. A call takes none.
    pub event_context: &'a Value,
    /// How the ring opens, when the request says.
    pub opening_mode: Option<&'a Value>,
}

/// A ring that may be placed: who rings, and what the incoming call says.
#[derive(Debug, Clone, PartialEq)]
pub struct Admitted {
    generation: Value,
    caller: Caller,
    reason: String,
    opening: String,
    at: i64,
    answer_devices: Vec<String>,
    /// What a ring held as a live voice call keeps of it: its voice is told its opening,
    /// and no line is voiced before.
    live: Option<Box<Live>>,
}

impl Admitted {
    /// The line the agent opens with: what is voiced before the ring is placed.
    pub fn opening(&self) -> &str {
        &self.opening
    }

    pub fn caller(&self) -> &Caller {
        &self.caller
    }

    /// Whether the ring is held as a live voice call: its opening is the voice's own, and
    /// nothing is voiced for it before.
    pub fn is_live(&self) -> bool {
        self.live.is_some()
    }
}

/// An answer to a ring.
#[derive(Debug, Clone, Copy)]
pub struct Answer<'a> {
    /// The phone that answers, or the administrator.
    pub principal: &'a str,
    pub ring_id: &'a str,
    pub conversation_mode: &'a Value,
    pub opening_mode: Option<&'a Value>,
    /// What a phone names its answer by, where it asks to hold the ring as a live voice
    /// call.
    pub request_id: &'a Value,
    pub client_nonce: &'a Value,
    /// Who the answering client says it is (`X-Clarp-Client`): what a live call's model is
    /// chosen by.
    pub client: Option<&'a str>,
}

/// A notice for the conversation of the agent that rang: quiet, never spoken.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Notice {
    pub agent_id: String,
    /// One for each ring and outcome: the same notice is written once.
    pub id: String,
    pub text: String,
}

/// What the owner's phones are pushed: a ring as it is now, and what happened to it
/// (`ring`, `answered`, `declined`, `missed`, `cancelled`).
#[derive(Debug, Clone, PartialEq)]
pub struct Pushed {
    pub ring: Ring,
    pub kind: &'static str,
}

/// Which of what is kept changed, and is to be kept again.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Changed {
    pub rings: bool,
    pub audit: bool,
    pub settings: bool,
    pub voip: bool,
    /// The phones that switched rings off for themselves.
    pub prefs: bool,
}

/// What a request did beside its answer.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Effects {
    /// What the apps are told, in order: one `agent-ring` event for each change.
    pub events: Vec<Value>,
    pub notices: Vec<Notice>,
    pub pushes: Vec<Pushed>,
    /// The lines this request wrote to the trail.
    pub audited: Vec<Value>,
    pub changed: Changed,
}

/// The rings of a Host, the owner's switches for them, the trail, and the tokens phones
/// left for calls.
#[derive(Debug, Clone, PartialEq)]
pub struct Rings {
    // Only the archived openings requested by this transaction. Never
    // included in public ring history, rate limits or the next transaction.
    archived: Vec<Ring>,
    rings: Vec<Ring>,
    audit: Vec<Value>,
    enabled: bool,
    show_reason: bool,
    voip: Vec<Value>,
    /// The phones that switched rings off for themselves, each with when.
    prefs: Vec<Value>,
}

impl Default for Rings {
    fn default() -> Self {
        Self {
            archived: Vec::new(),
            rings: Vec::new(),
            audit: Vec::new(),
            // Rings are on until the owner turns them off; why an agent calls is not
            // shown on a locked phone until the owner says so.
            enabled: true,
            show_reason: false,
            voip: Vec::new(),
            prefs: Vec::new(),
        }
    }
}

/// A text on one line, its blanks single, and no longer than `most` signs.
fn one_line(text: &str, most: usize) -> String {
    let words: Vec<&str> = text
        .split(python::blank)
        .filter(|word| !word.is_empty())
        .collect();
    words.join(" ").chars().take(most).collect()
}

fn over(ring: &Ring, now_ms: i64) -> Refused {
    refused_with(
        409,
        "the call is over",
        json!({ "ring": ring.told(now_ms) }),
    )
}

/// What the agent is told of the outcome of its ring.
fn notice_of(kind: &str, reason: &str) -> Option<String> {
    let said = match kind {
        ANSWERED => "The user answered your call about",
        DECLINED => "The user declined your call about",
        MISSED => "The user did not answer your call about",
        CANCELLED => "You cancelled your call about",
        _ => return None,
    };
    Some(format!("Call: {said}: {reason}"))
}

/// Whether a request asks for a live voice call. What is no way to hold a conversation is
/// refused.
fn live_asked(conversation_mode: &Value) -> Result<bool, Refused> {
    match conversation_mode {
        Value::Null => Ok(false),
        Value::String(mode) if mode == CLASSIC => Ok(false),
        Value::String(mode) if mode == LIVE => Ok(true),
        _ => Err(refused(400, "live_mode_invalid")),
    }
}

/// Whether a request names the live voice call as the way to hold its conversation.
fn names_live(conversation_mode: &Value) -> bool {
    conversation_mode.as_str() == Some(LIVE)
}

/// The ways a phone says it can hold a ring's conversation (`supported_conversation_modes`,
/// with an iPhone's call token and with an Android phone's push token): nothing said, or a
/// list of the ways there are, each counted once. Anything else is refused.
pub fn declared_modes(said: &Value) -> Result<Vec<&'static str>, Refused> {
    let invalid = || refused(400, "live_mode_invalid");
    let listed = match said {
        Value::Null => return Ok(Vec::new()),
        Value::Array(listed) if listed.len() <= 2 => listed,
        _ => return Err(invalid()),
    };
    let mut known = Vec::new();
    for mode in listed {
        let mode = match mode.as_str() {
            Some(CLASSIC) => CLASSIC,
            Some(LIVE) => LIVE,
            _ => return Err(invalid()),
        };
        if !known.contains(&mode) {
            known.push(mode);
        }
    }
    Ok(known)
}

