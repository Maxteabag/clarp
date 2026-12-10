//! Owner-approval policy wire types, binding diff rules, and approval card builders.

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::access::Reader;

/// Kept-store book name for pending owner approval cards created by bound-privacy policy.
pub const ASKED: &str = "bound-privacy-asked";

/// Outcome of a request to change who may read a bound agent.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ReadersChange {
    /// Applied immediately by the owner.
    Done(Vec<String>),
    /// Submitted as owner approval card(s) on behalf of an asking agent.
    Asked(Vec<Value>),
}

/// A pending owner-approval question tracked by the Host under `decision_id`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Asked {
    pub decision_id: String,
    pub asker_id: String,
    pub bound_id: String,
    pub change: Change,
}

/// The specific privacy mutation the owner is asked to approve.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Change {
    /// Grant `reader_id` read access to the bound agent.
    Reader { reader_id: String },
    /// Change the bound agent's provider/home binding or cloud speech setting.
    Binding {
        #[serde(default)]
        home: String,
        #[serde(default)]
        provider: String,
        #[serde(default)]
        agy_home: String,
        #[serde(default)]
        agy_provider: String,
        cloud_speech: Option<bool>,
    },
}

/// Target provider binding requested for an agent (all empty to unbind).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Binding {
    pub codex_home: String,
    pub codex_provider: String,
    pub agy_home: String,
    pub agy_provider: String,
    pub cloud_speech: Option<bool>,
}

impl Binding {
    /// Returns `true` when all provider/home fields are empty (unbinding).
    pub fn is_unbound(&self) -> bool {
        self.codex_home.is_empty()
            && self.codex_provider.is_empty()
            && self.agy_home.is_empty()
            && self.agy_provider.is_empty()
    }

    /// Converts this binding into a persisted [`Change::Binding`].
    pub fn to_change(&self) -> Change {
        Change::Binding {
            home: self.codex_home.clone(),
            provider: self.codex_provider.clone(),
            agy_home: self.agy_home.clone(),
            agy_provider: self.agy_provider.clone(),
            cloud_speech: self.cloud_speech,
        }
    }
}

/// Whether `reader` must ask the owner before changing a bound agent's binding from `current`
/// to `to`: true for any non-owner mutating an already-bound agent's binding.
pub fn must_ask(reader: &Reader, bound_is_bound: bool, current: &Binding, to: &Binding) -> bool {
    *reader != Reader::Owner && bound_is_bound && current != to
}

/// Computes the updated reader allowlist after adding or removing `agent_ids`.
pub fn apply_reader_list(existing: &[String], agent_ids: &[&str], add: bool) -> Vec<String> {
    let mut readers = existing.to_vec();
    for &id in agent_ids {
        readers.retain(|entry| entry != id);
        if add {
            readers.push(id.to_string());
        }
    }
    readers
}

/// Builds the owner approval card payload asking whether `reader_persona` may read
/// `bound_persona`'s conversation.
pub fn reader_card(
    asker_session: &str,
    asker_persona: &str,
    bound_persona: &str,
    reader_persona: &str,
    reader_provider: &str,
) -> Value {
    json!({
        "session": asker_session,
        "title": format!("Let {reader_persona} read {bound_persona}'s conversation?"),
        "question": format!(
            "{asker_persona} asks that {reader_persona} may read what {bound_persona} says. \
             {bound_persona} is bound to a model provider of its own; {reader_persona} runs on {}.",
            if reader_provider.is_empty() {
                "the machine's own provider".to_string()
            } else {
                format!("the provider {reader_provider}")
            }
        ),
        "context": "Yes adds it to the agents that may read this agent's conversation, its \
            messages and its team updates. It can be taken back with clarp-admin agent \
            provider --no-reader. Only your own answer counts: one given on your behalf by \
            an agent is not taken.",
    })
}

/// Builds the owner approval card payload asking to change or unbind `bound_persona`'s provider.
pub fn binding_card(
    asker_session: &str,
    asker_persona: &str,
    bound_persona: &str,
    current_provider: &str,
    to: &Binding,
) -> Value {
    let unbinds = to.is_unbound();
    let title = if unbinds {
        format!("Unbind {bound_persona} from its provider?")
    } else {
        format!("Change {bound_persona}'s provider?")
    };
    let speech = match to.cloud_speech {
        None => "as its kind has it",
        Some(true) => "on",
        Some(false) => "off",
    };
    let question = if unbinds {
        format!(
            "{asker_persona} asks to let {bound_persona} go from the model provider \
             {current_provider}. Its next turn would run on the machine's own provider, \
             with its conversation. Cloud speech: {speech}."
        )
    } else if !to.agy_provider.is_empty() || !to.agy_home.is_empty() {
        format!(
            "{asker_persona} asks to run {bound_persona} on the provider {} in the Antigravity \
             profile {}. Cloud speech: {speech}.",
            to.agy_provider, to.agy_home
        )
    } else {
        format!(
            "{asker_persona} asks to run {bound_persona} on the provider {} in the Codex home {}. \
             Cloud speech: {speech}.",
            to.codex_provider, to.codex_home
        )
    };
    json!({
        "session": asker_session,
        "title": title,
        "question": question,
        "context": "Yes changes it as asked; its conversation goes where its binding points. \
            Only your own answer counts: one given on your behalf by an agent is not taken.",
    })
}
