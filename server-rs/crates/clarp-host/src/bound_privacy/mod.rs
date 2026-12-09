//! Who may read the words of an agent bound to a model provider of its own (issue 751).
//!
//! Such an agent's turns run on that provider alone, and its words go to no model or service
//! of the Host's. Other agents run on their own providers: what they read of it they may pass
//! to theirs. So its words are read only by:
//!
//! - its owner: the apps (a paired device), and the administrator's token presented without
//!   an agent's turn;
//! - itself, and every agent bound as it is (the same Codex home and the same provider: its
//!   forks, and the helpers made with it as their parent, are bound so);
//! - the agents the owner lets read it, one by one (`readers` on its record). An agent asks
//!   with `clarp-admin agent provider --reader`, and the owner answers on a card.
//!
//! Any other reader (another agent, a tool call that cannot say whose turn it is, another
//! Host, a page of another origin) is told the agent is there, its name and its state, and
//! not what it says. One check decides it ([`may_read`]); one guard ([`guard`]) applies it to
//! every route by the class the route is given in [`CLASSES`], and a test walks the Host's
//! routes so that a route that answers an agent's words cannot be added without a class.
//! The agents' own tools ask the same check ([`reader_of_call`]), as do the messages an agent
//! sends ([`withheld_message`]) and the updates it gives its teams ([`withheld_update`]).
//!
//! What it does not stop: anything run with the administrator's token and no turn reads as
//! the owner (an agent's tool run outside a turn falls back to that token); an agent on the
//! same machine that reads the Host's configuration (its administrator token) or the agent's
//! own files. The Host keeps its words out of what it hands to other agents; the machine's
//! own files are the machine's.

use std::collections::HashSet;

use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use serde_json::{Map, Value, json};

use crate::edge::{App, Principal};
use crate::fleet::AgentRecord;

/// The code a read of a withheld agent's words is refused with.
pub const REFUSED: &str = "bound_conversation";

/// Who reads.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Reader {
    /// The owner: the apps, and the administrator without an agent's turn.
    Owner,
    /// An agent, by its turn: its id, and the tool kind, home and provider it is bound to (empty
    /// where it is not).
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

impl Reader {
    /// The reader an agent is.
    pub fn agent(record: &AgentRecord) -> Self {
        let (kind, home, provider) = record.bound_identity();
        Reader::Agent {
            agent_id: record.agent_id.clone(),
            kind: kind.to_string(),
            home: home.to_string(),
            provider: provider.to_string(),
        }
    }

    /// The agent's id, where the reader is one.
    pub fn agent_id(&self) -> Option<&str> {
        match self {
            Reader::Agent { agent_id, .. } => Some(agent_id),
            _ => None,
        }
    }
}

/// The one check: whether this reader may read what this agent says.
pub fn may_read(reader: &Reader, record: &AgentRecord) -> bool {
    if !record.bound() {
        return true;
    }
    let (rec_kind, rec_home, rec_provider) = record.bound_identity();
    match reader {
        Reader::Owner => true,
        Reader::Agent {
            agent_id,
            kind,
            home,
            provider,
        } => {
            *agent_id == record.agent_id
                || (!rec_home.is_empty()
                    && !rec_provider.is_empty()
                    && kind == rec_kind
                    && home == rec_home
                    && provider == rec_provider)
                || record.readers.iter().any(|reader| reader == agent_id)
        }
        Reader::Unknown | Reader::Elsewhere => false,
    }
}

/// Whether every reader who may read `maker` may read `helper` too. Only then may what the
/// helper says stand in its maker's line (`edge::Families`), which its maker's readers are
/// given in the snapshot, in the one-row read and in an event's `parent` (issue 819). A helper
/// that is not bound is read by everyone; one that is must be bound as its maker is, and read by
/// each agent its maker lets in.
pub fn read_with(helper: &AgentRecord, maker: &AgentRecord) -> bool {
    if !helper.bound() {
        return true;
    }
    let (h_kind, h_home, h_provider) = helper.bound_identity();
    let (m_kind, m_home, m_provider) = maker.bound_identity();
    maker.bound()
        && !h_home.is_empty()
        && !h_provider.is_empty()
        && h_kind == m_kind
        && h_home == m_home
        && h_provider == m_provider
        && maker
            .readers
            .iter()
            .all(|reader| *reader == helper.agent_id || helper.readers.contains(reader))
}

/// The agents whose words a reader may not read, and every agent's names (which stay shown).
#[derive(Debug, Default)]
pub struct Withheld {
    /// By id and by session.
    agents: HashSet<String>,
    /// Every agent's persona and session: a name is no word.
    names: HashSet<String>,
}

impl Withheld {
    /// What this reader may not read on this Host now; `None` where it may read everything.
    pub fn of(app: &App, reader: &Reader) -> Option<Withheld> {
        if *reader == Reader::Owner {
            return None;
        }
        let directory = app.fleet.directory();
        let everyone = directory.members.iter().chain(directory.janitors.iter());
        let records: Vec<&AgentRecord> = everyone.map(|member| &member.record).collect();
        Self::among(records, reader)
    }

    /// What this reader may not read among these agents; `None` where it may read them all.
    pub fn among<'a>(
        records: impl IntoIterator<Item = &'a AgentRecord>,
        reader: &Reader,
    ) -> Option<Withheld> {
        let mut withheld = Withheld::default();
        for record in records {
            withheld.names.insert(record.persona.clone());
            withheld.names.insert(record.session.clone());
            if !may_read(reader, record) {
                withheld.agents.insert(record.agent_id.clone());
                withheld.agents.insert(record.session.clone());
            }
        }
        withheld.agents.remove("");
        (!withheld.agents.is_empty()).then_some(withheld)
    }

    /// Whether this agent (by id or session) is withheld.
    pub fn has(&self, agent: &str) -> bool {
        !agent.is_empty() && self.agents.contains(agent)
    }

    /// Blanks the words of every object in `value` that is of a withheld agent. Answers
    /// whether anything was blanked.
    pub fn walk(&self, value: &mut Value) -> bool {
        match value {
            Value::Object(fields) => {
                if self.names_one(fields) {
                    *value = self.blanked(fields);
                    return true;
                }
                let mut changed = false;
                for child in fields.values_mut() {
                    changed |= self.walk(child);
                }
                changed
            }
            Value::Array(items) => {
                let mut changed = false;
                for item in items {
                    changed |= self.walk(item);
                }
                changed
            }
            _ => false,
        }
    }

    /// Whether an object is of a withheld agent: one of the keys that say whose it is names
    /// one.
    fn names_one(&self, fields: &Map<String, Value>) -> bool {
        WHOSE
            .iter()
            .filter_map(|key| fields.get(*key).and_then(Value::as_str))
            .any(|agent| self.has(agent))
    }

    /// An object of a withheld agent with its words blanked: what says whose it is, what it
    /// is and when stays, and every other text is emptied, all the way down. The rows a
    /// `transcript-updated` carries (feature `events_rows`) are left out whole: their count,
    /// kinds, times and ids are what `/log` refuses such a reader, not words to blank.
    fn blanked(&self, fields: &Map<String, Value>) -> Value {
        let mut kept = Map::new();
        for (key, value) in fields {
            if CARRIED.contains(&key.as_str()) {
                continue;
            }
            kept.insert(key.clone(), self.blank(key, value));
        }
        kept.insert("words_withheld".to_string(), Value::Bool(true));
        Value::Object(kept)
    }

    fn blank(&self, key: &str, value: &Value) -> Value {
        // What a chat list's line holds (feature `chat_preview_parts`) is the agent's words
        // whatever its kind: none at all, as its `last_message` is empty.
        if matches!(key, "last_message_preview" | "preview_parts") {
            return Value::Null;
        }
        // Pending decisions carry the same caller-specific visibility as `/decisions`: a withheld
        // agent exposes no decision ids or count (issue 934).
        if key == "pending_decision_ids" {
            return Value::Array(Vec::new());
        }
        if key == "pending_decision_count" {
            return Value::from(0);
        }
        match value {
            Value::String(text) if self.keeps(key, text) => value.clone(),
            Value::String(_) => Value::String(String::new()),
            Value::Array(items)
                if items.iter().all(Value::is_string)
                    && !kept_key(key)
                    && !key.ends_with("_ids") =>
            {
                Value::Array(Vec::new())
            }
            Value::Array(items) => {
                Value::Array(items.iter().map(|item| self.blank(key, item)).collect())
            }
            Value::Object(fields) => {
                let mut kept = Map::new();
                for (inner, value) in fields {
                    kept.insert(inner.clone(), self.blank(inner, value));
                }
                Value::Object(kept)
            }
            other => other.clone(),
        }
    }

    /// Whether a text under this key is no word of the agent's: an id, a moment, an address,
    /// a name the Host gave, or a value of a short list (a state, a kind).
    fn keeps(&self, key: &str, text: &str) -> bool {
        if NAME_KEYS.contains(&key) {
            return self.names.contains(text);
        }
        // An id is no word, but a reference a card's asker wrote is its words.
        if key == "reference_id" {
            return false;
        }
        if key.ends_with("_id") || key.ends_with("_ids") || key.ends_with("_url") {
            return true;
        }
        if key.ends_with("_at") || key.ends_with("_ms") || key == "timestamp" || key == "ts" {
            return true;
        }
        let named = key.ends_with("session") || key.ends_with("state") || key.ends_with("status");
        (kept_key(key) || named) && is_token(text)
    }

    /// The same SSE frame with every event of a withheld agent blanked.
    fn frame(&self, frame: &[u8]) -> Vec<u8> {
        let Ok(text) = std::str::from_utf8(frame) else {
            return frame.to_vec();
        };
        let mut out = String::with_capacity(text.len());
        for line in text.split_inclusive('\n') {
            let (body, end) = match line.strip_suffix('\n') {
                Some(body) => (body, "\n"),
                None => (line, ""),
            };
            let Some(data) = body.strip_prefix("data:") else {
                out.push_str(line);
                continue;
            };
            let data = data.strip_prefix(' ').unwrap_or(data);
            let mut event = serde_json::from_str::<Value>(data).unwrap_or(Value::Null);
            if self.walk(&mut event) {
                out.push_str("data: ");
                out.push_str(&event.to_string());
                out.push_str(end);
            } else {
                out.push_str(line);
            }
        }
        out.into_bytes()
    }
}

/// What a `transcript-updated` carries of a chat's rows (feature `events_rows`): left out of a
/// withheld agent's event, never blanked.
const CARRIED: [&str; 4] = ["rows", "rows_latest", "rows_coordination", "hidden_after"];

/// The keys that say whose an object is.
/// An object is the agent's that says it is from it, for it, about it or done by it: its own
/// rows, what was sent or routed to it, what it delegated or was delegated, what it asked and
/// answered. Its parent, leader, janitor or focus name another agent's place, not its words.
const WHOSE: &[&str] = &[
    "session",
    "agent_id",
    "agent_session",
    "source_agent_id",
    "source_session",
    "sender_agent_id",
    "sender_session",
    "requester_agent_id",
    "requested_session",
    "target_agent_id",
    "target_session",
    "delegate_agent_id",
    "delegate_session",
    "principal_agent_id",
    "principal_session",
    "owner_agent_id",
    "owner_session",
    "answer_session",
    "reply_to_agent_id",
    "reply_to_session",
    "actor_agent_id",
    "actor_session",
    "helper_session",
];

/// The keys a name is under: kept where it is an agent's name, as every name is shown.
const NAME_KEYS: &[&str] = &[
    "name",
    "persona",
    "agent_name",
    "display_name",
    "sender_name",
];

/// The keys whose short values are no words.
fn kept_key(key: &str) -> bool {
    matches!(
        key,
        "session"
            | "agent_session"
            | "parent"
            | "parent_session"
            | "type"
            | "kind"
            | "state"
            | "status"
            | "op"
            | "event"
            | "role"
            | "backend"
            | "model"
            | "effort"
            | "origin"
            | "view"
            | "audience"
            | "codex_provider"
            | "agy_provider"
            | "voice_id"
            | "coordination_visibility"
            | "helper_state"
            | "chat_view"
    )
}

/// Whether a text is one word of a short list: no space, and short.
fn is_token(text: &str) -> bool {
    text.len() <= 64 && !text.chars().any(char::is_whitespace)
}

// ---- who asks ----------------------------------------------------------------------------------

/// The reader a request is: an agent by the turn it presents (`X-Clarp-Turn`), an agent's tool
/// by its token, another Host by `X-Clarp-Peer`, and otherwise the owner (a paired device,
/// from any page it reads, and the administrator's token without a turn).
/// A key that cannot be read is answered so (503), as the Host answers any turn it cannot place.
pub async fn reader_of(
    app: &App,
    principal: Option<&Principal>,
    headers: &HeaderMap,
) -> Result<Reader, crate::edge::ApiError> {
    let turn = headers
        .get(crate::turn_identity::HEADER)
        .map(|token| token.to_str().unwrap_or_default().trim())
        .filter(|token| !token.is_empty());
    if let Some(token) = turn {
        return by_turn(app, token)
            .await
            .map_err(|why| crate::edge::ApiError::retryable(StatusCode::SERVICE_UNAVAILABLE, why));
    }
    if matches!(principal, Some(Principal::Tools)) {
        return Ok(Reader::Unknown);
    }
    // A paired device is the owner's, whatever page it reads from; another Host says so.
    if crate::coordination::from_a_peer(headers) {
        return Ok(Reader::Elsewhere);
    }
    Ok(Reader::Owner)
}

/// The reader an agent's own tool is: the agent whose turn it carries, the owner where it
/// carries none and was called with the owner's token, and otherwise an agent that cannot
/// say whose turn it is.
pub async fn reader_of_call(
    app: &App,
    call: &crate::tools::ToolCall,
    owner_token: bool,
) -> Result<Reader, String> {
    let turn = call
        .env
        .get(crate::turn_identity::TURN_ENV)
        .map(|token| token.trim())
        .filter(|token| !token.is_empty());
    match turn {
        Some(token) => by_turn(app, token).await,
        None if owner_token => Ok(Reader::Owner),
        None => Ok(Reader::Unknown),
    }
}

async fn by_turn(app: &App, token: &str) -> Result<Reader, String> {
    match crate::turn_identity::caller(app, token).await {
        Ok(Some(member)) => Ok(Reader::agent(&member.record)),
        Ok(None) => Ok(Reader::Unknown),
        Err(why) => Err(why.0),
    }
}

/// The words a refusal says, of the agent it is about.
pub fn refusal_words(persona: &str) -> String {
    format!(
        "{persona} is bound to a model provider of its own, and its words are not read by \
         other agents. Its owner can let an agent read it: clarp-admin agent provider \
         --session <its session> --reader <the agent>."
    )
}

/// The refusal of a read of a withheld agent's words.
pub fn refused(persona: &str) -> Response {
    words_refused(persona).into_response()
}

pub(crate) fn words_refused(persona: &str) -> crate::edge::ApiError {
    let message = refusal_words(persona);
    let body = json!({ "error": REFUSED, "message": message });
    crate::edge::ApiError::custom(StatusCode::FORBIDDEN, message, body)
}


mod guard;
mod policy;
#[cfg(test)]
mod tests;
mod tools;

pub use guard::{CLASSES, Class, Names, class_of, guard};
pub(crate) use policy::KEPT;
pub use policy::{
    Asked, Binding, Change, ReadersChange, answered, ask_binding, asks, change_readers, let_go,
    must_ask,
};
pub use tools::{
    TOOL_REFUSED, UNPLACED_UPDATE, tool_blanked, tool_refused, withheld_message, withheld_update,
};
