use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::calls::{Contact, Refused, refused};
use crate::live_call::{self, LIVE, PHASES};
use super::super::Admitted;

/// How long the grant of an answer may be joined.
pub const JOIN_MS: i64 = 60 * 1000;

pub(super) const WAITING: &str = "answered_waiting_join";
pub(super) const CONNECTING: &str = "connecting";
pub(super) const READY: &str = "ready";
pub(super) const ACTIVE: &str = "active";
pub(super) const RETIRED: &str = "retired";
/// Why a call is over that was joined under a Host before this one.
pub(super) const HOST_RESTART: &str = "host_restart";
pub(super) const SWITCHED: &str = "classic";
pub(super) const JOIN_EXPIRED: &str = "live_join_expired";

/// What a ring held as a live voice call keeps of it, beside what an app reads.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Live {
    /// Everything the voice is told, frozen when the ring was admitted. Kept until the call
    /// can no longer start or run; its digest stays.
    #[serde(skip_serializing_if = "Value::is_null")]
    pub snapshot: Value,
    /// The digest of the snapshot: what a grant and its join name the call by.
    pub context_digest: String,
    /// The event the ring is about (`source:id`), and the digest of what was said of it:
    /// the same event rings once.
    pub event_key: String,
    pub event_digest: String,
    /// The call, once the ring was answered.
    pub call_id: String,
    pub call_epoch: i64,
    pub attempt_id: String,
    pub owner_nonce: String,
    pub join_ticket: String,
    pub join_expires_at: i64,
    pub join_consumed: bool,
    /// Where the call is: empty before the answer, then one of the phases in which it has
    /// authority, then `retired`, or `classic` after the one switch.
    pub phase: String,
    pub retired_reason: String,
    /// The one request that closed the call, which alone may be answered again.
    pub close_receipt: Option<Value>,
    pub fallback_request_id: String,
    pub fallback_cancelled: bool,
    /// The voice was given its opening, and the user's sound went to it.
    pub opening_consumed: bool,
    pub audio_forwarded: bool,
    /// What the phone named its answer by.
    pub request_id: String,
    pub client_nonce: String,
    /// The phone that started the call, when the user did.
    pub user_call: String,
    /// The model the call runs on, chosen for the client that answered it (or asked for it)
    /// when its grant was made: what the grant, the session's frame and the voice's session
    /// all name. Empty in a log from before it was kept: the model every app accepts.
    #[serde(skip_serializing_if = "String::is_empty")]
    pub model: String,
}

impl Live {
    /// The model the call runs on ([`Live::model`]).
    pub fn running(&self) -> &str {
        if self.model.is_empty() {
            live_call::MODEL
        } else {
            &self.model
        }
    }

    /// Whether the call has authority: from its answer to its end.
    pub(super) fn holds(&self) -> bool {
        PHASES.contains(&self.phase.as_str())
    }

    /// The call loses its authority. Whether it had any.
    pub(super) fn retire(&mut self, reason: &str) -> bool {
        if !self.holds() {
            return false;
        }
        self.phase = RETIRED.to_string();
        self.retired_reason = reason.to_string();
        self.shed();
        true
    }

    /// What the voice would have been told is needed no more: the call cannot start or run.
    pub(in crate::rings) fn shed(&mut self) {
        self.snapshot = Value::Null;
    }
}

/// The profiles of a Host, as their folders have them.
pub trait Profiles {
    /// What `profile.json` of a profile holds, when it can be read.
    fn profile(&self, profile_id: &str) -> Option<String>;
    /// The bytes of a file inside the folder of a profile.
    fn file(&self, profile_id: &str, name: &str) -> Option<Vec<u8>>;
    /// The profile with which an agent can take a user-started Live call, asked strictly
    /// ([`live_call::taking`]), regardless of the agent's default mode.
    fn takes_calls(&self, session: &str) -> Result<Option<String>, Refused>;
}

/// An Android phone's push row that says how it can hold a ring's conversation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Android {
    /// The paired device that registered it.
    pub owner: String,
    pub modes: Vec<String>,
}

/// What of the Host a live ring is admitted and held by.
#[derive(Clone, Copy)]
pub struct World<'a> {
    pub opening: Option<&'a dyn super::super::opening::Proof>,
    pub profiles: &'a dyn Profiles,
    pub android: &'a [Android],
    /// Whether this Host can push to Android phones at all.
    pub can_push_android: bool,
    /// Whether a paired device still has all rights. What is no device has.
    pub device_ok: &'a dyn Fn(&str) -> bool,
    pub host_id: &'a str,
    /// Whether the Host has a key for the voice.
    pub has_key: bool,
    /// Whether the Host runs the tools a profile may opt its calls into. One that does not
    /// holds no call whose voice would be told that it has them.
    pub runs_tools: bool,
    /// The owner's model of GPT-Live, and from which client contract, by the client's exact
    /// name, an agent's live call runs on it ([`live_call::agent_live_model`]).
    pub live_model: &'static str,
    pub live_model_min_client: &'a [(String, i64)],
}

impl World<'_> {
    /// The controls of a call are a paired phone's with all rights.
    pub(super) fn a_phone(&self, principal: &str) -> bool {
        principal.starts_with("device_") && (self.device_ok)(principal)
    }
}

/// New names for an answered call: its id, its attempt, the owner's nonce and the ticket.
#[derive(Debug, Clone, Copy)]
pub struct Minted<'a> {
    pub call: &'a str,
    pub attempt: &'a str,
    pub nonce: &'a str,
    pub ticket: &'a str,
}

/// What an answer is given to make its call of: the contacts and a new id for the call an
/// ordinary ring starts, and new names for the call a live ring is held as.
#[derive(Debug, Clone, Copy)]
pub struct Given<'a> {
    pub roster: &'a [Contact],
    pub new_id: &'a str,
    pub minted: Minted<'a>,
}

/// What became of a request to ring.
#[derive(Debug, Clone, PartialEq)]
pub enum Admission {
    /// It may be placed ([`Rings::place`]).
    Place(Admitted),
    /// The event of a live ring already rang: the answer names that ring, and nothing is
    /// placed.
    Again(Value),
}

/// A call that was joined: what its session holds it by.
#[derive(Debug, Clone, PartialEq)]
pub struct Joined {
    pub ring_id: String,
    pub agent_id: String,
    pub call_id: String,
    pub call_epoch: i64,
    pub attempt_id: String,
    pub context_digest: String,
    pub snapshot: Value,
    /// The phone that joined.
    pub principal: String,
    /// The model the call runs on, as its grant named it.
    pub model: String,
}

/// The first half of a switch to an ordinary call.
#[derive(Debug, Clone, PartialEq)]
pub enum Claim {
    /// It was switched before by this very request: the answer of then.
    Before(Value),
    /// The call is retired for it: its session is to be stopped, and then the ordinary call
    /// started ([`Rings::switched`]).
    Stop { call_id: String },
}

/// Who is sent what for one change of a ring.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Sent {
    /// The phones whose call tokens are pushed: for a ring that begins to ring.
    pub voip: Option<Vec<String>>,
    /// The Android phones that are told of a live ring, in every state of it.
    pub android: Vec<String>,
}

/// Whether a change of a ring is alerted once its call pushes are over: never for a ring held
/// as a live voice call, and not where a call push reached a phone.
pub fn alert_follows(conversation_mode: &str, reached: u64) -> bool {
    conversation_mode != LIVE && reached == 0
}

/// Two texts compared without saying where they differ by how long it took.
pub(super) fn same(ours: &str, theirs: &str) -> bool {
    let (ours, theirs) = (ours.as_bytes(), theirs.as_bytes());
    let mut differs = ours.len() ^ theirs.len();
    for (at, sign) in theirs.iter().enumerate() {
        differs |= usize::from(ours.get(at).copied().unwrap_or(0) ^ sign);
    }
    differs == 0
}

pub(super) fn stale() -> Refused {
    refused(409, "live_call_stale")
}

pub(super) fn not_the_owner() -> Refused {
    refused(409, "live_owner_conflict")
}

pub(super) fn no_request() -> Refused {
    refused(400, "live_request_invalid")
}

pub(super) fn not_allowed() -> Refused {
    refused(409, "live_fallback_not_allowed")
}

/// An answer names what it means exactly: a request id and a nonce.
pub(in crate::rings) fn intent<'a>(
    request_id: &'a Value,
    client_nonce: &'a Value,
) -> Result<(&'a str, &'a str), Refused> {
    match (
        live_call::request_id(request_id),
        live_call::request_id(client_nonce),
    ) {
        (Some(request_id), Some(client_nonce)) => Ok((request_id, client_nonce)),
        _ => Err(no_request()),
    }
}

/// A whole number of nought or more, as a join names its protocol and its epoch.
pub(super) fn counted(value: &Value) -> Option<i64> {
    match value {
        Value::Number(number) if !number.is_f64() => number.as_i64().filter(|it| *it >= 0),
        _ => None,
    }
}

/// The identity a join claims, said back with a refusal: only what is well made, and
/// otherwise that of no call.
pub fn claimed(event: &Value) -> Value {
    if event["type"] == "agent_live.join" {
        let call = live_call::request_id(&event["call_id"]);
        let attempt = live_call::request_id(&event["attempt_id"]);
        if let (Some(call), Some(attempt), Some(epoch)) =
            (call, attempt, counted(&event["call_epoch"]))
        {
            return json!({ "call_id": call, "call_epoch": epoch, "attempt_id": attempt });
        }
    }
    json!({ "call_id": "", "call_epoch": 0, "attempt_id": "" })
}

