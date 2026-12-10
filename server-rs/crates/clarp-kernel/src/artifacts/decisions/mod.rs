//! Requests to the user: an approval, a question with choices, something to type.
//!
//! An agent asks, the user answers on a phone, and the answer is told to the agent as a
//! message. A request can also end without an answer: the user discards it, the agent takes
//! it back, or its time runs out. Only an answer and a run-out are told to the agent; a
//! discard is silent, so that it does not invite the agent to ask again.
//!
//! The inbox of what waits for the user is the pending requests of all agents, the ones that
//! stop work first.

mod book;

pub use book::{Given, OnBehalf, Undo, attention, delivery_prompt, delivery_row, pending_deliveries, says_yes};

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};

use clarp_speech::markup::strip_hidden_blocks;

use super::{
    Artifact, ArtifactBook, Ctx, Maker, New, Refused, SAFE_INTEGER, Shelf, forbid, is_true, new_id,
    refuse, valid_id,
};
use crate::python;

/// The request on an artifact of kind `decision` or `question`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Decision {
    pub decision_id: String,
    pub question: String,
    pub context: String,
    pub yes_label: String,
    pub no_label: String,
    /// `pending`, then `accepted`, `rejected`, `answered`, `cancelled` or `expired`.
    pub status: String,
    /// How it ended: the status, or `dismissed` and `withdrawn` for a cancelled one.
    pub resolved_choice: String,
    #[serde(default)]
    pub resolved_at: Option<i64>,
    /// `user`, `agent`, or `agent:<session>` for an answer given on the user's behalf.
    pub resolved_by: String,
    pub revision: i64,
    #[serde(default)]
    pub expires_at: Option<i64>,
    /// `approval`, `single_choice` or `text_input`.
    pub response_type: String,
    pub options: Vec<Value>,
    pub allow_custom_text: bool,
    #[serde(default)]
    pub recommended_option_id: Option<String>,
    pub blocks_progress: bool,
    pub priority_reason: String,
    pub urgency: String,
    pub response_effort: String,
    #[serde(default)]
    pub deadline_at: Option<i64>,
    /// What the user answered, as it was understood: a choice, an option, a text.
    #[serde(default)]
    pub answer: Value,
    /// What is to be told to the agent of how it ended, and whether it was.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub delivery: Option<Delivery>,
    /// How many times the user took an answer back: each answer after one taken back reaches
    /// the agent as a message of its own.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub undone: u32,
}

/// How a request ended, on its way to the agent that asked.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Delivery {
    /// `pending`, `delivered` or `cancelled`.
    pub status: String,
    pub choice: String,
    #[serde(default)]
    pub answer: Value,
    pub created_at: i64,
    #[serde(default)]
    pub delivered_at: Option<i64>,
    /// The message this end becomes for the agent is answered aloud: the app that answered
    /// asked for it (`synthesize_audio: true` on the resolve). Absent means not.
    #[serde(default, skip_serializing_if = "is_false")]
    pub synthesize_audio: bool,
    /// The user may still take the answer back until then: it is not told to the agent
    /// before. Absent means it goes at once.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hold_until: Option<i64>,
}

fn is_false(truth: &bool) -> bool {
    !*truth
}

fn is_zero(count: &u32) -> bool {
    *count == 0
}

/// The longest an app may hold an answer back from the agent, so that its user can take it
/// back (`undo_ms`).
pub const UNDO_MOST_MS: i64 = 15_000;

/// What an undo that comes too late is refused with: the agent has the answer already.
pub const TOO_LATE: &str = "too_late";

/// What a request is to be made from, as the caller gave it.
#[derive(Debug, Clone, PartialEq)]
pub struct Ask {
    pub title: String,
    pub question: Value,
    pub context: Value,
    pub yes_label: Value,
    pub no_label: Value,
    pub payload: Option<Value>,
    pub reference_id: String,
    pub expires_at: Option<Value>,
    pub response_type: Value,
    pub options: Option<Value>,
    pub allow_custom_text: Option<Value>,
    pub recommended_option_id: Option<Value>,
    pub blocks_progress: Value,
    pub priority_reason: Value,
    pub urgency: Value,
    pub response_effort: Value,
    pub deadline_at: Option<Value>,
    pub input_hint: Option<Value>,
}

impl Default for Ask {
    fn default() -> Self {
        Self {
            title: String::new(),
            question: json!(""),
            context: json!(""),
            yes_label: json!("Yes"),
            no_label: json!("No"),
            payload: None,
            reference_id: String::new(),
            expires_at: None,
            response_type: json!("approval"),
            options: None,
            allow_custom_text: None,
            recommended_option_id: None,
            blocks_progress: json!(false),
            priority_reason: json!(""),
            urgency: json!("normal"),
            response_effort: json!("review"),
            deadline_at: None,
            input_hint: None,
        }
    }
}

/// A text of a request: without hidden blocks and the space around it, and not too long.
fn decision_text(
    value: &Value,
    field: &str,
    limit: usize,
    required: bool,
) -> Result<String, Refused> {
    let Some(text) = value.as_str() else {
        return refuse(format!("{field} must be a string"));
    };
    let text = strip_hidden_blocks(text).trim().to_string();
    if required && text.is_empty() {
        return refuse(format!("{field} required"));
    }
    if text.chars().count() > limit {
        return refuse(format!("{field} too large"));
    }
    Ok(text)
}

/// A whole number a client can hold exactly, and not below `minimum`.
pub fn integer(value: &Value, field: &str, minimum: i64) -> Result<i64, Refused> {
    let whole = match value {
        Value::Number(number) if number.is_i64() || number.is_u64() => number.as_i64(),
        _ => return refuse(format!("{field} must be an integer")),
    };
    match whole {
        Some(whole) if (minimum..=SAFE_INTEGER).contains(&whole) => Ok(whole),
        _ => refuse(format!("{field} is outside the supported range")),
    }
}

/// The options of a question: two or three, each with an id of its own and a label.
fn decision_options(options: Option<&Value>) -> Result<Vec<Value>, Refused> {
    let list = options.and_then(Value::as_array);
    let Some(list) = list.filter(|list| (2..=3).contains(&list.len())) else {
        return refuse("questions require 2 or 3 options");
    };
    let mut normalized: Vec<Value> = Vec::new();
    let mut ids: Vec<String> = Vec::new();
    for option in list {
        let known = |key: &String| matches!(key.as_str(), "id" | "label" | "description");
        let Some(fields) = option.as_object().filter(|fields| fields.keys().all(known)) else {
            return refuse("options must contain id, label and optional description");
        };
        let none = Value::Null;
        let id = decision_text(fields.get("id").unwrap_or(&none), "option id", 80, true)?;
        if !valid_id(&id) || ids.contains(&id) {
            return refuse("option ids must be valid and unique");
        }
        let label = decision_text(
            fields.get("label").unwrap_or(&none),
            "option label",
            200,
            true,
        )?;
        let mut item = json!({ "id": id, "label": label });
        if let Some(description) = fields.get("description") {
            item["description"] = json!(decision_text(
                description,
                "option description",
                1_000,
                false
            )?);
        }
        normalized.push(item);
        ids.push(id);
    }
    Ok(normalized)
}

/// What kind of typing a typed answer is: plain text, or a code from a message.
fn input_hint(payload: &Map<String, Value>) -> &str {
    match payload.get("input_hint").and_then(Value::as_str) {
        Some("one_time_code") => "one_time_code",
        _ => "text",
    }
}

/// A request as it was asked, once everything about it is in order: the request itself,
/// not yet named, and the payload its artifact gets.
fn asked(ask: &Ask, now: i64) -> Result<(Decision, Option<Value>), Refused> {
    let question = decision_text(&ask.question, "decision question", 4_000, true)?;
    let context = decision_text(&ask.context, "decision context", 16_000, false)?;
    let label = |value: &Value, otherwise: &str| {
        let text = decision_text(value, "decision label", 80, false)?;
        Ok(if text.is_empty() {
            otherwise.to_string()
        } else {
            text
        })
    };
    let yes_label = label(&ask.yes_label, "Yes")?;
    let no_label = label(&ask.no_label, "No")?;
    let response_type = match ask.response_type.as_str() {
        Some(kind @ ("approval" | "single_choice" | "text_input")) => kind,
        _ => return refuse("unsupported response_type"),
    };
    let given = |value: &Option<Value>| value.clone().filter(|value| !value.is_null());
    let options = given(&ask.options);
    let recommended = given(&ask.recommended_option_id);
    let hint = given(&ask.input_hint);
    let mut allow_custom_text = given(&ask.allow_custom_text);
    let mut payload = ask.payload.clone();
    if response_type == "text_input" {
        // A typed answer the agent needs, such as a code from a message.
        let no_options = options
            .as_ref()
            .is_none_or(|o| o.as_array().is_some_and(Vec::is_empty));
        if !no_options || recommended.is_some() || allow_custom_text == Some(json!(false)) {
            return refuse("text input requests take no options");
        }
        allow_custom_text = Some(json!(true));
        let hint = match hint.as_ref().map(Value::as_str) {
            None => "text",
            Some(Some(hint @ ("text" | "one_time_code"))) => hint,
            Some(_) => return refuse("input_hint must be text or one_time_code"),
        };
        let mut fields = match payload {
            Some(Value::Object(fields)) => fields,
            _ => Map::new(),
        };
        fields.insert("input_hint".to_string(), json!(hint));
        payload = Some(Value::Object(fields));
    } else if hint.is_some() {
        return refuse("input_hint applies only to text input requests");
    }
    let allow_custom_text = match allow_custom_text {
        None => response_type == "single_choice",
        Some(Value::Bool(allow)) => allow,
        Some(_) => return refuse("allow_custom_text must be a boolean"),
    };
    let Some(blocks_progress) = ask.blocks_progress.as_bool() else {
        return refuse("blocks_progress must be a boolean");
    };
    let urgency = match ask.urgency.as_str() {
        Some(urgency @ ("normal" | "time_sensitive")) => urgency,
        _ => return refuse("unsupported urgency"),
    };
    let response_effort = match ask.response_effort.as_str() {
        Some(effort @ ("quick" | "short" | "review")) => effort,
        _ => return refuse("unsupported response_effort"),
    };
    let priority_reason = decision_text(&ask.priority_reason, "priority_reason", 2_000, false)?;
    if (blocks_progress || urgency != "normal") && priority_reason.is_empty() {
        return refuse("blocking or time-sensitive requests require priority_reason");
    }
    let mut recommended_option_id = None;
    let options = match response_type {
        "single_choice" => {
            let options = decision_options(options.as_ref())?;
            if let Some(recommended) = &recommended {
                let id = decision_text(recommended, "recommended_option_id", 80, true)?;
                if !options
                    .iter()
                    .any(|option| option["id"].as_str() == Some(&id))
                {
                    return refuse("recommended_option_id must identify an option");
                }
                recommended_option_id = Some(id);
            }
            options
        }
        "text_input" => Vec::new(),
        _ => {
            if options.is_some() || recommended.is_some() || allow_custom_text {
                return refuse("approval requests do not support options or custom text");
            }
            Vec::new()
        }
    };
    let moment = |value: &Option<Value>, field: &str| {
        given(value)
            .map(|value| integer(&value, field, 0))
            .transpose()
    };
    let expires_at = moment(&ask.expires_at, "expires_at")?;
    if expires_at.is_some_and(|at| at > now + 365 * 24 * 60 * 60 * 1_000) {
        return refuse("expires_at is too far in the future");
    }
    let deadline_at = moment(&ask.deadline_at, "deadline_at")?;
    let decision = Decision {
        decision_id: String::new(),
        question,
        context,
        yes_label,
        no_label,
        status: "pending".to_string(),
        resolved_choice: String::new(),
        resolved_at: None,
        resolved_by: String::new(),
        revision: 1,
        expires_at,
        response_type: response_type.to_string(),
        options,
        allow_custom_text,
        recommended_option_id,
        blocks_progress,
        priority_reason,
        urgency: urgency.to_string(),
        response_effort: response_effort.to_string(),
        deadline_at,
        answer: Value::Null,
        delivery: None,
        undone: 0,
    };
    Ok((decision, payload))
}

/// What a request is refused with when nobody has the session it is asked for: what is
/// wrong with the request itself, and only then that there is no such agent.
pub fn ask_of_nobody(ask: &Ask, now: i64) -> Refused {
    match asked(ask, now) {
        Err(why) => why,
        Ok(_) => Refused {
            why: super::Why::Value,
            message: "unknown agent session".to_string(),
        },
    }
}

impl Decision {
    /// How much a request weighs in the inbox: one that stops work above one that does
    /// not, an urgent one above a normal one.
    pub fn priority(&self) -> i64 {
        let base = if self.blocks_progress { 200 } else { 100 };
        base + if self.urgency == "time_sensitive" {
            10
        } else {
            0
        }
    }

    /// Whether how it ended still waits to be told to the agent.
    pub fn delivery_pending(&self) -> bool {
        self.delivery
            .as_ref()
            .is_some_and(|delivery| delivery.status == "pending")
    }

    /// Not answered and not run out at `now`.
    pub fn open(&self, now: i64) -> bool {
        self.status == "pending" && self.expires_at.is_none_or(|at| at > now)
    }

    /// Until when the user may take the answer back: the answer is held from the agent till
    /// then. `None` once it went, or for one that was never held.
    pub fn undo_until(&self) -> Option<i64> {
        let delivery = self.delivery.as_ref()?;
        (delivery.status == "pending")
            .then_some(delivery.hold_until)
            .flatten()
    }

    /// The id of the message the agent is told the end by: one of its own for every answer
    /// after one that was taken back, so that the one taken back does not stand for it.
    pub fn message_id(&self) -> String {
        match self.undone {
            0 => format!("u-decision-{}", self.decision_id),
            undone => format!("u-decision-{}-u{undone}", self.decision_id),
        }
    }

    /// Whether an app may offer the user to write their own answer. An approval always may:
    /// its own words are told to the agent as no approval.
    fn custom_text(&self) -> bool {
        self.allow_custom_text || self.response_type == "approval"
    }

    /// Marks a held answer as one that may still be taken back.
    fn mark_undoable(&self, item: &mut Value) {
        if let Some(until) = self.undo_until() {
            item["undoable"] = json!(true);
            item["undo_until"] = json!(until);
        }
    }

    fn row(&self, artifact: &Artifact) -> Value {
        json!({
            "decision_id": self.decision_id,
            "artifact_id": artifact.artifact_id,
            "question": self.question,
            "context": self.context,
            "yes_label": self.yes_label,
            "no_label": self.no_label,
            "status": self.status,
            "resolved_choice": self.resolved_choice,
            "resolved_at": self.resolved_at,
            "resolved_by": self.resolved_by,
            "revision": self.revision,
            "expires_at": self.expires_at,
            "response_type": self.response_type,
            "allow_custom_text": self.custom_text(),
            "recommended_option_id": self.recommended_option_id,
            "blocks_progress": self.blocks_progress,
            "priority_reason": self.priority_reason,
            "urgency": self.urgency,
            "response_effort": self.response_effort,
            "deadline_at": self.deadline_at,
        })
    }

    /// The request as it is shown on its artifact.
    pub fn public(&self, artifact: &Artifact) -> Value {
        let mut item = self.row(artifact);
        item["options"] = json!(self.options);
        item["answer"] = self.answer.clone();
        item["priority"] = json!(self.priority());
        item["archived_at"] = json!(artifact.archived_at);
        item["delivery_pending"] = json!(self.delivery_pending());
        if self.response_type == "text_input" {
            item["input_hint"] = json!(input_hint(&artifact.payload));
        }
        Self::attach_deck_fields(&mut item, &artifact.payload);
        self.mark_undoable(&mut item);
        item
    }

    /// Projects optional rich Tinder-deck fields (`bio` and `cards`) stored in
    /// the artifact payload onto both `/artifacts` and `/attention` rows.
    fn attach_deck_fields(item: &mut Value, payload: &Map<String, Value>) {
        if let Some(bio) = payload
            .get("bio")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            item["bio"] = json!(bio);
        }
        if let Some(cards) = payload
            .get("cards")
            .and_then(Value::as_array)
            .filter(|cards| !cards.is_empty())
        {
            item["cards"] = json!(cards);
        }
    }

    /// The request as an entry of the inbox.
    fn inbox_item(&self, artifact: &Artifact, persona: &str) -> Value {
        let mut item = self.row(artifact);
        item["agent_id"] = json!(artifact.agent_id);
        item["session"] = json!(artifact.session);
        item["title"] = json!(artifact.title);
        item["summary"] = json!(artifact.summary);
        item["created_at"] = json!(artifact.created_at);
        item["updated_at"] = json!(artifact.updated_at);
        item["archived_at"] = json!(artifact.archived_at);
        item["agent_name"] = json!(persona);
        item["options"] = json!(self.options);
        item["answer"] = self.answer.clone();
        item["priority"] = json!(self.priority());
        item["delivery_pending"] = json!(self.delivery_pending());
        let kind = if self.response_type == "approval" {
            "decision"
        } else {
            "question"
        };
        item["kind"] = json!(kind);
        if self.response_type == "text_input" {
            item["input_hint"] = json!(input_hint(&artifact.payload));
        }
        Self::attach_deck_fields(&mut item, &artifact.payload);
        item
    }

    /// Reads an answer against what was asked: how the request ends by it, and the answer
    /// as it is kept.
    fn answered(
        &self,
        choice: Option<&Value>,
        answer: Option<&Value>,
    ) -> Result<(String, Value), Refused> {
        let (choice, answer) = (
            choice.filter(|v| !v.is_null()),
            answer.filter(|v| !v.is_null()),
        );
        if self.response_type == "approval" {
            // The user's own words instead of a yes or a no: kept as they were written.
            let fields = answer.and_then(Value::as_object);
            let text = fields
                .filter(|fields| fields.len() == 1 && choice.is_none())
                .and_then(|fields| fields.get("text"))
                .and_then(Value::as_str);
            if let Some(text) = text {
                let text = text.trim();
                if text.is_empty() || text.chars().count() > 4_000 {
                    return refuse(
                        "answer text must be a nonempty string of at most 4000 characters",
                    );
                }
                return Ok(("answered".to_string(), json!({ "text": text })));
            }
            let Some(choice) = choice.and_then(Value::as_str).filter(|_| answer.is_none()) else {
                return refuse("approval requires an explicit accepted or rejected choice");
            };
            let choice = choice.trim().to_lowercase();
            if !matches!(choice.as_str(), "accepted" | "rejected") {
                return refuse("invalid decision choice");
            }
            return Ok((choice.clone(), json!({ "choice": choice })));
        }
        if !matches!(self.response_type.as_str(), "single_choice" | "text_input") {
            return refuse("unsupported response_type");
        }
        if choice.is_some() {
            return refuse("questions require a typed answer, not a binary choice");
        }
        let fields = answer.and_then(Value::as_object);
        let only = |name: &str| fields.is_some_and(|f| f.len() == 1 && f.contains_key(name));
        if self.response_type == "text_input" && !only("text") {
            return refuse("text input requests take a text answer");
        }
        if !only("option_id") && !only("text") {
            return refuse("answer must contain exactly one of option_id or text");
        }
        if let Some(identifier) = fields.and_then(|fields| fields.get("option_id")) {
            let Some(identifier) = identifier.as_str() else {
                return refuse("answer option_id must be a string");
            };
            let chosen = self
                .options
                .iter()
                .find(|option| option["id"].as_str() == Some(identifier.trim()));
            return match chosen {
                Some(option) => Ok((
                    "answered".to_string(),
                    json!({ "option_id": option["id"], "label": option["label"] }),
                )),
                None => refuse("answer option_id does not identify an option"),
            };
        }
        if !self.allow_custom_text {
            return refuse("custom text answers are not enabled");
        }
        // The user's own wording: its case, its inner spaces and its markup are kept.
        let text = fields
            .and_then(|fields| fields.get("text"))
            .and_then(Value::as_str);
        match text.map(str::trim) {
            Some(text) if !text.is_empty() && text.chars().count() <= 4_000 => {
                Ok(("answered".to_string(), json!({ "text": text })))
            }
            _ => refuse("answer text must be a nonempty string of at most 4000 characters"),
        }
    }
}

