//! Reader identity, bound-agent access policy, and refusal wording.

use serde::{Deserialize, Serialize};

/// The error code returned when a read of a withheld agent's words is refused.
pub const REFUSED: &str = "bound_conversation";

/// The exit code an agent tool returns when reading a withheld agent's words (`EX_NOPERM`).
pub const TOOL_REFUSED: i32 = 77;

/// Team update line used when sender or reader cannot be placed.
pub const UNPLACED_UPDATE: &str =
    "posted an update (words withheld: its sender could not be placed)";

/// Refusal message for routes whose responses cannot be JSON-redacted while an agent is withheld.
pub const OWNER_ONLY_MESSAGE: &str = "Only the owner reads this while the Host has an agent bound to a model \
        provider of its own whose words are not yours to read.";

/// Who is reading.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum Reader {
    /// The owner: paired devices, and the administrator without an agent's turn.
    Owner,
    /// An agent, by its turn: its id, and the tool kind, home, and provider it is bound to
    /// (empty strings when unbound).
    Agent {
        agent_id: String,
        kind: String,
        home: String,
        provider: String,
    },
    /// An agent's tool or script that cannot say whose turn it is.
    Unknown,
    /// Another Host.
    Elsewhere,
}

/// Trait implemented by host/domain agent record types to project into [`AgentPrivacy`].
pub trait AsAgentPrivacy {
    fn as_agent_privacy(&self) -> AgentPrivacy<'_>;
}

impl AsAgentPrivacy for AgentPrivacy<'_> {
    fn as_agent_privacy(&self) -> AgentPrivacy<'_> {
        *self
    }
}

impl Reader {
    /// Constructs a `Reader::Agent` from any [`AsAgentPrivacy`] implementor.
    pub fn agent(record: &impl AsAgentPrivacy) -> Self {
        Self::from_agent(&record.as_agent_privacy())
    }

    /// Constructs a `Reader::Agent` from a pure [`AgentPrivacy`] projection.
    pub fn from_agent(agent: &AgentPrivacy<'_>) -> Self {
        Self::Agent {
            agent_id: agent.agent_id.to_string(),
            kind: agent.kind.to_string(),
            home: agent.home.to_string(),
            provider: agent.provider.to_string(),
        }
    }

    /// The agent's id, when the reader is an agent.
    pub fn agent_id(&self) -> Option<&str> {
        match self {
            Self::Agent { agent_id, .. } => Some(agent_id),
            _ => None,
        }
    }
}

/// Pure read-only projection of an agent's privacy-relevant identity fields.
#[derive(Debug, Clone, Copy)]
pub struct AgentPrivacy<'a> {
    pub agent_id: &'a str,
    pub session: &'a str,
    pub persona: &'a str,
    pub bound: bool,
    pub kind: &'a str,
    pub home: &'a str,
    pub provider: &'a str,
    pub readers: &'a [String],
}

/// The single check: whether `reader` may read what `agent` says.
pub fn may_read(reader: &Reader, agent: &AgentPrivacy<'_>) -> bool {
    if !agent.bound {
        return true;
    }
    match reader {
        Reader::Owner => true,
        Reader::Agent {
            agent_id,
            kind,
            home,
            provider,
        } => {
            agent_id.as_str() == agent.agent_id
                || (!agent.home.is_empty()
                    && !agent.provider.is_empty()
                    && kind.as_str() == agent.kind
                    && home.as_str() == agent.home
                    && provider.as_str() == agent.provider)
                || agent.readers.iter().any(|allowed| allowed == agent_id)
        }
        Reader::Unknown | Reader::Elsewhere => false,
    }
}

/// Whether every reader who may read `maker` may also read `helper`.
/// Only then may helper details appear inline in its maker's snapshot/roster line.
pub fn read_with(helper: &AgentPrivacy<'_>, maker: &AgentPrivacy<'_>) -> bool {
    if !helper.bound {
        return true;
    }
    maker.bound
        && !helper.home.is_empty()
        && !helper.provider.is_empty()
        && helper.kind == maker.kind
        && helper.home == maker.home
        && helper.provider == maker.provider
        && maker
            .readers
            .iter()
            .all(|reader| reader.as_str() == helper.agent_id || helper.readers.contains(reader))
}

/// Refusal message text for a withheld agent.
pub fn refusal_words(persona: &str) -> String {
    format!(
        "{persona} is bound to a model provider of its own, and its words are not read by \
         other agents. Its owner can let an agent read it: pod-admin agent provider \
         --session <its session> --reader <the agent>."
    )
}

/// Message replacement when a bound sender sends a message to a recipient that may not read it.
/// Returns `None` when the recipient is permitted to read the sender.
pub fn withheld_message(sender: &AgentPrivacy<'_>, recipient: &AgentPrivacy<'_>) -> Option<String> {
    if may_read(&Reader::from_agent(recipient), sender) {
        return None;
    }
    Some(format!(
        "{} sent you a message. Its words are withheld: it is bound to a model provider of \
         its own, and you are not one of the agents its owner lets read it.",
        sender.persona
    ))
}

/// Team update replacement when a bound teammate posts an update to a reader that may not read it.
/// Returns `None` when the reader is permitted to read the sender.
pub fn withheld_update(sender: &AgentPrivacy<'_>, reader: &AgentPrivacy<'_>) -> Option<String> {
    if may_read(&Reader::from_agent(reader), sender) {
        return None;
    }
    Some("posted an update (words withheld: bound to a model provider of its own)".to_string())
}

/// Whether a verb of an agent tool reads what an agent wrote (goals, artifacts, stories).
pub fn reads_about(tool: &str, verb: &str) -> bool {
    match tool {
        "pod-goal" | "pod-agent-tasks" | "clarp-goal" | "clarp-agent-tasks" => true,
        "pod-agent-artifacts" | "clarp-agent-artifacts" => matches!(
            verb,
            "list" | "wait" | "form-events" | "report-history" | "attention"
        ),
        "pod-story" | "clarp-story" => matches!(verb, "list" | "delete"),
        _ => false,
    }
}
