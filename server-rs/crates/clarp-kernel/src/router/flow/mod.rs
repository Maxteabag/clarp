//! A message's way through the router.
//!
//! The router is a janitor's job (`message-delegator`): a message is routed in a run of
//! that janitor, under an id made from the message's own, so that a message sent twice is
//! decided once. The way has four steps, and between them the Host does what only a Host
//! can: [`Book::begin`] says whether the router takes the message at all and what a model
//! is shown; [`Book::answered`] reads what the model answered and says whether it is asked
//! once more with every agent in view; [`Book::apply`] makes of the decision what is done
//! (a message given to an agent, a word aloud, a message held while its user is asked, an
//! agent opened, stopped or started); [`Book::finish`] keeps what came of it.
//!
//! The rules are the Python Host's (`server/lib/orchestrator.py`, `handle_send`,
//! `_apply_decision`, `_command_check` and `_replayed_run`, as they are since its PRs 436 and 443
//! of 18 and 19 Nov 2026), held message by message by `tests/fixtures/router-flow-vectors.json`.
//! A command is never held; a held message belongs to the session it was made in; a name given
//! anywhere is the target, resolved as a voice name. What nothing was delivered for (a question,
//! a command that did nothing) answers the session spoken to, and its row and event name the
//! session its target resolved to, or none; an app is told nothing aloud. A run's receipt keeps
//! what its first answer said, and a message sent again is answered that.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};

use super::packet::{Came, Member, Pending, Said};
use super::{Decision, Settings};
use crate::janitors::book::{Book as Janitors, World};
use crate::python;

/// What became of a message, beside what a decision's kind already names (`clarify`,
/// `control`, `ignored`, `error`): it was given to an agent, its question was answered, or
/// the router had nothing to say and it goes where it was said to.
pub const ROUTE: &str = "route";
pub const TOLD_STATUS: &str = "status";
pub const FALLBACK: &str = "fallback";
/// A run of the router that is not over, and one that was cut off before it decided.
pub const PENDING: &str = "pending";
pub const CANCELLED: &str = "cancelled";
/// How long a message is held while its user is asked whom it was for.
pub const HELD_FOR_MS: i64 = 2 * 60 * 1000;
/// How long a held message is kept after that: a message that was given can be given
/// again for as long, when its agent did not take it.
const HELD_KEPT_MS: i64 = 24 * 60 * 60 * 1000;
/// How many decisions are kept: as many as anybody can ask for.
pub const DECISIONS_MOST: usize = 200;
/// How many of what the router gave an agent are kept: what a packet shows.
const GIVEN_MOST: usize = 5;
/// In a receipt: the agent did not take the message, and may when it is sent again.
const RETRYABLE: &str = "dispatch_retryable";

const CHANGED: &str = "Message delegator configuration changed";
const FAILED: &str = "Message routing failed";
const NOT_SEEN: &str = "I do not see that agent running.";
/// One of the router's own sentences, with the key its clip is kept under (the Python Host's
/// `orchestrator_phrases`): a decision refused in one of them keeps its key.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Fixed {
    key: &'static str,
    text: &'static str,
}

const fn fixed(key: &'static str, text: &'static str) -> Fixed {
    Fixed { key, text }
}

/// What a command or a question about an agent is answered where it is not carried out.
const NO_SUCH_AGENT: Fixed = fixed("no_such_agent", "I do not have an agent by that name.");
const WHICH_AGENT: Fixed = fixed("which_agent", "Which agent did you mean?");
const CANNOT_CHECK: Fixed = fixed("cannot_check", "I cannot check on that agent from here.");
const CANNOT_COMMAND: Fixed = fixed(
    "cannot_command",
    "I cannot do that for that agent from here.",
);
const UNSURE_COMMAND: Fixed = fixed("unsure_command", "I am not sure what you wanted me to do.");
const NO_VOICE_COMMANDS: Fixed = fixed(
    "no_voice_commands",
    "That agent does not accept voice commands.",
);
const FORK_IN_APP: Fixed = fixed("fork_in_app", "Please fork agents from the app.");
/// A new agent never takes a name an agent has already, as it is spoken.
const NAME_TAKEN: Fixed = fixed("name_taken", "I already have an agent by that name.");
/// The Host refused to start an agent: said, never a silent error.
const COMMAND_REFUSED: Fixed = fixed("command_refused", "I could not do that.");
/// A confirmation of a message that is no longer held here: nothing is given in its place.
/// A message for an agent whose name is none the model was shown, or one that cannot be spoken to.
const NO_VALID_TARGET: Fixed = fixed("no_valid_target", "I am not sure which agent that was for.");
const HELD_MESSAGE_GONE: Fixed = fixed(
    "held_message_gone",
    "That message is no longer waiting. Please say it again.",
);

const CLARIFY_TARGET: Fixed = fixed("clarify_target", "Was that for me?");
const AMBIGUOUS_TARGET: Fixed = fixed("ambiguous_target", "I am not sure who that was for.");
const REPEAT_MISSING: Fixed = fixed("repeat_missing", "I do not have anything recent to replay.");
const CONTROL_UNKNOWN: Fixed = fixed(
    "control_unknown",
    "I am not sure what control action you meant.",
);
const AGENT_CONTROL_UNKNOWN: Fixed =
    fixed("agent_control_unknown", "I am not sure how to do that yet.");

/// Only the router's own words can address its phrase store.
pub fn phrase_key(text: &str) -> Option<&'static str> {
    [
        CLARIFY_TARGET,
        AMBIGUOUS_TARGET,
        REPEAT_MISSING,
        CONTROL_UNKNOWN,
        AGENT_CONTROL_UNKNOWN,
        NO_SUCH_AGENT,
        WHICH_AGENT,
        CANNOT_CHECK,
        CANNOT_COMMAND,
        UNSURE_COMMAND,
        NO_VOICE_COMMANDS,
        FORK_IN_APP,
        NAME_TAKEN,
        COMMAND_REFUSED,
        NO_VALID_TARGET,
        HELD_MESSAGE_GONE,
    ]
    .iter()
    .find(|phrase| phrase.text == text)
    .map(|phrase| phrase.key)
}

/// A decision as it is kept.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Kept {
    pub decision_id: i64,
    pub trace_id: String,
    pub utterance: String,
    pub requested_session: String,
    pub hands_free: bool,
    pub enabled: bool,
    pub provider: String,
    pub model: String,
    pub effort: String,
    pub latency_ms: i64,
    pub context_hash: Option<String>,
    pub context_agent_count: i64,
    pub context_message_count: i64,
    pub decision_kind: String,
    pub target_session: String,
    pub confidence: f64,
    pub addressing: bool,
    pub mentioned_sessions: Vec<String>,
    pub name_corrections: Vec<Value>,
    pub candidate_scores: Vec<Value>,
    pub reason: String,
    pub raw_response: Map<String, Value>,
    pub final_action: String,
    pub fallback_used: bool,
    pub phrase_key: String,
    pub error: String,
    pub created_at: i64,
}

impl Kept {
    /// The decision as the Python Host keeps it: what is a list or an object as the text
    /// of its JSON, and yes and no as one and nothing.
    pub fn row(&self) -> Value {
        let text = |items: Value| python::compact_ascii(&items);
        json!({
            "decision_id": self.decision_id, "trace_id": self.trace_id,
            "utterance": self.utterance, "requested_session": self.requested_session,
            "hands_free": i64::from(self.hands_free), "enabled": i64::from(self.enabled),
            "provider": self.provider, "model": self.model, "effort": self.effort,
            "latency_ms": self.latency_ms, "context_hash": self.context_hash,
            "context_agent_count": self.context_agent_count,
            "context_message_count": self.context_message_count,
            "decision_kind": self.decision_kind, "target_session": self.target_session,
            "confidence": self.confidence, "addressing": i64::from(self.addressing),
            "mentioned_sessions_json": text(json!(self.mentioned_sessions)),
            "name_corrections_json": text(json!(self.name_corrections)),
            "candidate_scores_json": text(json!(self.candidate_scores)),
            "reason": self.reason,
            "raw_response_json": text(Value::Object(self.raw_response.clone())),
            "final_action": self.final_action, "fallback_used": i64::from(self.fallback_used),
            "phrase_key": self.phrase_key, "error": self.error, "created_at": self.created_at,
        })
    }

    /// The decision as an app reads it: the row, and what the row keeps as text also read.
    pub fn shown(&self) -> Value {
        let mut shown = self.row();
        shown["error"] = json!(crate::janitors::routing_input::public_error(&self.error));
        shown["mentioned_sessions"] = json!(self.mentioned_sessions);
        shown["name_corrections"] = json!(self.name_corrections);
        shown["candidate_scores"] = json!(self.candidate_scores);
        shown["raw_response"] = Value::Object(self.raw_response.clone());
        shown
    }
}

/// What the router keeps.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Book {
    /// What was decided, the oldest first: the newest two hundred.
    pub decisions: Vec<Kept>,
    /// The number of the last decision. No number is ever another decision's.
    pub decided: i64,
    /// The messages that are held, and those that were given since, the oldest first.
    pub held: Vec<Pending>,
    /// What the router gave each agent, by the agent's id: the newest few, the oldest first.
    pub given: BTreeMap<String, Vec<Said>>,
}

/// A message that came in.
#[derive(Debug, Clone, Copy)]
pub struct Message<'a> {
    pub text: &'a str,
    /// The agent it was said to.
    pub requested_session: &'a str,
    pub trace_id: &'a str,
    pub hands_free: bool,
    /// An app asks for it, because it could place the message by no name.
    pub fallback_request: bool,
    /// The agents of a call: nobody else can be meant.
    pub only_sessions: Option<&'a [String]>,
    /// How it came in. None: it is known by its trace alone.
    pub came: Option<&'a Came>,
}

/// What the router reads of the Host around it, and the janitors' book its runs are in.
pub struct Around<'a> {
    /// Every agent of the Host, in the order they are listed: also those put away and the
    /// janitors, each with what it was last told and said (the router's own
    /// [`Book::given`] among it).
    pub agents: &'a [Member],
    /// The agent that is open, by its id.
    pub focus: Option<&'a str>,
    pub janitors: &'a mut Janitors,
    pub world: &'a dyn World,
    pub now_ms: i64,
}

/// A message to give to an agent.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Give {
    pub text: String,
    /// The agent it is for.
    pub session: String,
    /// The agent it was said to.
    pub requested_session: String,
    pub trace_id: String,
    /// How it came in: its own way in where it was held, else the way of the message that
    /// was just routed. None: no way in is known, and it goes as a user's.
    pub came: Option<Came>,
}

/// Something to say aloud.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Say {
    pub text: String,
    pub voice_id: String,
    /// The agent it is said as. None: the router says it, in its own voice.
    pub session: Option<String>,
    /// The name of a phrase that may be kept ready-spoken.
    pub phrase_key: String,
}

/// An agent to start: again as it is known, or a new one.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Start {
    /// The session of the agent that is started again: everything about it is taken from
    /// what the Host knows of it. None: a new agent is made.
    pub again: Option<String>,
    /// The name of a new agent, where the message gave one. Nothing else a model says of
    /// an agent is taken: it has read what other agents wrote.
    pub name: Option<String>,
}

/// What the Host does for a decision.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Effect {
    /// Give a message to an agent. What comes of it is told to [`Book::finish`].
    Give(Give),
    Say(Say),
    /// Play again what an agent last said aloud. Where there is nothing: say `or`.
    Repeat {
        session: String,
        or: Option<Say>,
    },
    /// Open an agent: a message that names nobody is for it from now on.
    Focus {
        agent_id: String,
        session: String,
    },
    /// Stop what an agent is doing.
    Stop {
        agent_id: String,
    },
    /// Start an agent. What comes of it is told to [`Book::finish`].
    Start(Start),
}

/// What came of what the Host did for a plan.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Done {
    /// All of it was done, and none of it was a message given or an agent started.
    Fine,
    /// The message was given: to which agent, run by which tool.
    Given { session: String, backend: String },
    /// The agent did not take the message: the status and the words of its refusal. A
    /// status of five hundred or more: it may take it when the message is sent again.
    NotGiven { status: u16, error: String },
    /// An agent was started or made: its session.
    Started { session: String },
    /// The Host refused to start or make the agent: its word for why. Nothing was done.
    Refused { code: String },
    /// Something else failed.
    Broke(String),
}

/// What a message's sender is answered, and what the apps are told.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Outcome {
    pub ok: bool,
    /// The agent the message went to, or was said to.
    pub session: String,
    /// The tool of the agent a message was given to.
    pub dispatch: String,
    pub trace_id: String,
    /// `route`, `clarify`, `status`, `control`, `ignored`, `fallback`, `error`, or of a
    /// message sent again `pending` or `cancelled`.
    pub action: String,
    pub decision_id: Option<i64>,
    pub decision: Option<Value>,
    pub error: String,
    pub status: u16,
    /// The event the apps are told.
    pub told: Option<Value>,
    /// What the Host is still to say, after it did what the decision asked: that it refused
    /// to start an agent.
    pub say: Option<Say>,
    /// The session the decision resolved to, `""` for none, which the run's receipt names; `None`
    /// where the answer's session already is it (a message given, an answer without a decision).
    /// Never in what is answered.
    pub target: Option<String>,
}

/// One routing under way: what the Host holds from [`Book::begin`] to [`Book::finish`].
#[derive(Debug, Clone)]
pub struct Routing {
    run_id: String,
    /// Whom to ask, how sure it has to be, and in which voice the router speaks.
    pub settings: Settings,
    /// What the decision is held against: the packet the model answered to.
    packet: Value,
    /// The packet with every agent in view, while the model is asked once more.
    wider: Option<Value>,
    /// The model is being asked that second time.
    widening: bool,
    decided: Option<(Decision, Map<String, Value>)>,
    text: String,
    requested_session: String,
    trace_id: String,
    hands_free: bool,
    fallback_request: bool,
    only_sessions: Option<Vec<String>>,
    came: Option<Came>,
}

impl Routing {
    pub fn run_id(&self) -> &str {
        &self.run_id
    }

    /// What the model is shown now.
    pub fn packet(&self) -> &Value {
        self.wider.as_ref().unwrap_or(&self.packet)
    }

    fn message(&self) -> Message<'_> {
        Message {
            text: &self.text,
            requested_session: &self.requested_session,
            trace_id: &self.trace_id,
            hands_free: self.hands_free,
            fallback_request: self.fallback_request,
            only_sessions: self.only_sessions.as_deref(),
            came: self.came.as_ref(),
        }
    }
}

/// A message that was routed before and whose agent did not take it then.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Again {
    pub give: Give,
    decision_id: i64,
    /// The trace it was routed under.
    routed_trace: String,
}

/// How a message's way begins.
#[derive(Debug, Clone)]
pub enum Begun {
    /// The router takes no such message: it goes to the agent it was said to.
    NotMine,
    /// It is answered without a model.
    Answered(Outcome),
    /// It was decided before, and its agent did not take it then: it is given again, and
    /// what comes of that is told to [`Book::given_again`].
    Again(Again),
    /// A model is asked: [`Routing::packet`] is what it is shown.
    Ask(Box<Routing>),
}

/// What follows a model's answer.
#[derive(Debug, Clone, PartialEq)]
pub enum Next {
    /// The model is asked once more, with every agent in view ([`Routing::packet`]).
    AskAgain,
    /// It is decided: [`Book::apply`] says what is done.
    Decided,
    /// The router was set anew while the model was asked: nothing is done.
    Answered(Box<Outcome>),
}

/// What is done for a decision, and what is kept of it afterwards.
#[derive(Debug, Clone, PartialEq)]
pub struct Plan {
    /// What the Host does, in this order.
    pub effects: Vec<Effect>,
    decision: Decision,
    raw: Map<String, Value>,
    action: String,
    target: String,
    /// The decision was a command (before a refusal made it a question).
    command: bool,
    fallback_used: bool,
    error: String,
}


mod apply;
mod book;
mod helpers;
#[cfg(test)]
mod tests;

pub use helpers::{fold, request_id, settings};
