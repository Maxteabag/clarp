//! Transit manifest, target backend validation, wire records, and in-memory state book.

use std::collections::{HashMap, VecDeque};

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};

/// The tools an agent can be moved to: those that keep a conversation of their own.
pub const TARGETS: [&str; 6] = ["claude", "codex", "agy-acp", "grok", "opencode", "muse"];

/// How many transit records the Host remembers, forgetting finished ones first.
pub const KEPT: usize = 256;

/// Returns `true` when `backend` is a supported transit target.
pub fn is_supported_target(backend: &str) -> bool {
    TARGETS.contains(&backend)
}

/// Returns `true` when `phase` is a terminal transit phase (`done` or `failed`).
pub fn is_terminal_phase(phase: &str) -> bool {
    matches!(phase, "done" | "failed")
}

/// Returns the initial transit phase for a same-backend vs cross-backend change.
pub fn initial_phase(same_backend: bool) -> &'static str {
    if same_backend { "switching" } else { "reading" }
}

/// Conflict message when a provider-bound agent attempts to transit to another backend.
pub fn bound_provider_conflict_message(agy_bound: bool, codex_bound: bool) -> &'static str {
    if agy_bound && !codex_bound {
        "This agent is bound to a model provider of its own and stays on agy-acp. \
         Clear its agy_home and agy_provider first."
    } else {
        "This agent is bound to a model provider of its own and stays on Codex. \
         Clear its codex_home and codex_provider first."
    }
}

/// Reads an optional string field from a JSON object: absent or null yields `Ok(None)`, a
/// string yields `Ok(Some(trimmed))`, and any other JSON type yields an error message.
pub fn optional_text_field(
    fields: &Map<String, Value>,
    key: &str,
) -> Result<Option<String>, String> {
    match fields.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(said)) => Ok(Some(said.trim().to_string())),
        Some(_) => Err(format!("{key} must be string or null")),
    }
}

/// Checks whether a transit state record matches an optional `session` query filter.
pub fn matches_query_session(state: &Value, session: &str) -> bool {
    session.is_empty() || state["session"] == session || state["agent_id"] == session
}

/// What came of carrying a conversation across a backend change.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Changed {
    /// The new tool's own session, when one was written.
    pub backend_session: Option<String>,
    pub carried: usize,
    pub user: usize,
    pub assistant: usize,
    /// What was said that was read and not carried as it was, the oldest, beyond the budget.
    pub omitted: usize,
    /// Who summarized what was not carried as it was (`agent` or `model`), where it was.
    pub summary: Option<String>,
}

/// Wire payload reported under `carried` when a cross-backend transit finishes.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CarriedWire {
    pub turns: usize,
    pub user: usize,
    pub assistant: usize,
    pub omitted: usize,
    pub summary: Option<String>,
}

impl From<&Changed> for CarriedWire {
    fn from(changed: &Changed) -> Self {
        Self {
            turns: changed.carried,
            user: changed.user,
            assistant: changed.assistant,
            omitted: changed.omitted,
            summary: changed.summary.clone(),
        }
    }
}

/// Why a transit did not happen. Nothing changed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Refused {
    /// A turn runs, or messages wait.
    Busy { live: bool, waiting: usize },
    /// A stage failed with a detail message.
    Failed { stage: &'static str, why: String },
}

/// Roster-row projection of an active transit (`transit` field on agent rows).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RunningTransitView {
    pub transit_id: String,
    pub phase: String,
    pub backend: String,
    pub model: String,
}

/// Initial manifest record created when a transit begins.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TransitRecord {
    pub agent_id: String,
    pub session: String,
    pub transit_id: String,
    pub backend: String,
    pub model: String,
    pub phase: String,
    pub error: Option<String>,
    pub previous_backend: String,
    pub previous_model: String,
    pub carried: Option<CarriedWire>,
}

impl TransitRecord {
    /// Builds the initial JSON state payload stored in [`TransitBook`] and broadcast on the hub.
    pub fn to_state_value(&self) -> Value {
        json!({
            "agent_id": self.agent_id,
            "session": self.session,
            "transit_id": self.transit_id,
            "backend": self.backend,
            "model": self.model,
            "phase": self.phase,
            "error": self.error,
            "previous_backend": self.previous_backend,
            "previous_model": self.previous_model,
            "carried": self.carried,
        })
    }
}

/// Bounded in-memory ledger of active and recent agent transits.
#[derive(Debug, Default)]
pub struct TransitBook {
    /// Each change's state as the apps are told it, by its id.
    states: HashMap<String, Value>,
    /// The ids in the order the changes began.
    order: VecDeque<String>,
    /// A change by the agent and the idempotency request_id that began it.
    asked: HashMap<(String, String), String>,
    /// The change that runs now, by the agent's id.
    running: HashMap<String, String>,
}

impl TransitBook {
    /// Creates an empty transit book.
    pub fn new() -> Self {
        Self::default()
    }

    /// Returns an existing transit id for an idempotent `(agent_id, request_id)` pair.
    pub fn find_request(&self, agent_id: &str, request_id: &str) -> Option<&str> {
        self.asked
            .get(&(agent_id.to_string(), request_id.to_string()))
            .map(String::as_str)
    }

    /// Returns `true` if `agent_id` currently has a running transit.
    pub fn is_running(&self, agent_id: &str) -> bool {
        self.running.contains_key(agent_id)
    }

    /// Returns `true` if any transit is currently running.
    pub fn has_running(&self) -> bool {
        !self.running.is_empty()
    }

    /// Records a newly started transit and evicts the oldest finished records above [`KEPT`].
    /// Active (running) transits are never evicted.
    pub fn begin(&mut self, request: Option<(String, String)>, state: Value) {
        let id = state["transit_id"].as_str().unwrap_or_default().to_string();
        let agent = state["agent_id"].as_str().unwrap_or_default().to_string();
        self.running.insert(agent, id.clone());
        if let Some(request) = request {
            self.asked.insert(request, id.clone());
        }
        self.states.insert(id.clone(), state);
        self.order.push_back(id);
        let mut kept = self.order.len();
        let mut at = 0;
        while kept > KEPT && at < self.order.len() {
            let old = self.order[at].clone();
            let finished = !self.running.values().any(|running| *running == old);
            if finished {
                self.order.remove(at);
                self.states.remove(&old);
                self.asked.retain(|_, id| *id != old);
                kept -= 1;
            } else {
                at += 1;
            }
        }
    }

    /// Advances a transit to `phase`, applying extra fields, and removes it from `running`
    /// when `phase` is terminal (`done` or `failed`). Returns the event payload and session value.
    pub fn reach(
        &mut self,
        id: &str,
        phase: &str,
        more: &[(&str, Value)],
    ) -> Option<(Value, Value)> {
        let state = self.states.get_mut(id)?;
        state["phase"] = json!(phase);
        for (key, value) in more {
            state[*key] = value.clone();
        }
        let mut told = state.clone();
        told["type"] = json!("agent-transit");
        let agent = state["agent_id"].as_str().unwrap_or_default().to_string();
        let session = state["session"].clone();
        if is_terminal_phase(phase) {
            self.running.remove(&agent);
        }
        Some((told, session))
    }

    /// Returns the roster-row `transit` projection for `agent_id`, or `Value::Null`.
    pub fn running_of(&self, agent_id: &str) -> Value {
        self.running
            .get(agent_id)
            .and_then(|id| self.states.get(id))
            .map_or(Value::Null, |state| {
                json!({
                    "transit_id": state["transit_id"],
                    "phase": state["phase"],
                    "backend": state["backend"],
                    "model": state["model"],
                })
            })
    }

    /// Only an actual cross-backend switch fences the agent's mailbox.
    pub fn holds_mailbox(&self, agent_id: &str) -> bool {
        self.running
            .get(agent_id)
            .and_then(|id| self.states.get(id))
            .is_some_and(|state| state["backend"] != state["previous_backend"])
    }

    /// Returns a cloned transit state by `transit_id`.
    pub fn state_of(&self, id: &str) -> Option<Value> {
        self.states.get(id).cloned()
    }

    /// Returns a transit state by `transit_id`, filtered by an optional `session` query param.
    pub fn state_for_query(&self, transit_id: &str, session: &str) -> Option<Value> {
        self.state_of(transit_id)
            .filter(|state| matches_query_session(state, session))
    }

    /// Removes an agent from the active running map (for tests and cleanup).
    pub fn mark_finished(&mut self, agent_id: &str) {
        self.running.remove(agent_id);
    }

    /// Number of states currently retained in the book.
    pub fn len(&self) -> usize {
        self.states.len()
    }

    /// Whether the book holds no states.
    pub fn is_empty(&self) -> bool {
        self.states.is_empty()
    }
}
