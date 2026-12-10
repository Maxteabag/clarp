//! Who may read the words of an agent bound to a model provider of its own (issue 751).
//!
//! Pure access rules, route classification table, JSON/SSE redaction engine, and owner-approval
//! policy live in [`clarp_privacy`]. This module adapts them to Host types (`App`, `AgentRecord`,
//! `Principal`, Axum middleware, and `ToolCall`).

use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use serde_json::json;

pub use clarp_privacy::{
    AgentPrivacy, AsAgentPrivacy, REFUSED, Reader, Withheld, refusal_words,
};

use crate::edge::{App, Principal};
use crate::fleet::AgentRecord;

impl AsAgentPrivacy for AgentRecord {
    fn as_agent_privacy(&self) -> AgentPrivacy<'_> {
        let (kind, home, provider) = self.bound_identity();
        AgentPrivacy {
            agent_id: &self.agent_id,
            session: &self.session,
            persona: &self.persona,
            bound: self.bound(),
            kind,
            home,
            provider,
            readers: &self.readers,
        }
    }
}

/// The one check: whether this reader may read what this agent says.
pub fn may_read(reader: &Reader, record: &AgentRecord) -> bool {
    clarp_privacy::may_read(reader, &record.as_agent_privacy())
}

/// Whether every reader who may read `maker` may read `helper` too.
pub fn read_with(helper: &AgentRecord, maker: &AgentRecord) -> bool {
    clarp_privacy::read_with(&helper.as_agent_privacy(), &maker.as_agent_privacy())
}

/// What this reader may not read on this Host now; `None` where it may read everything.
pub fn withheld_of(app: &App, reader: &Reader) -> Option<Withheld> {
    if *reader == Reader::Owner {
        return None;
    }
    let directory = app.fleet.directory();
    let everyone = directory.members.iter().chain(directory.janitors.iter());
    withheld_among(everyone.map(|member| &member.record), reader)
}

/// What this reader may not read among these agents; `None` where it may read them all.
pub fn withheld_among<'a>(
    records: impl IntoIterator<Item = &'a AgentRecord>,
    reader: &Reader,
) -> Option<Withheld> {
    Withheld::among(records.into_iter().map(AsAgentPrivacy::as_agent_privacy), reader)
}

// ---- who asks ----------------------------------------------------------------------------------

/// The reader a request is: an agent by the turn it presents (`X-Clarp-Turn`), an agent's tool
/// by its token, another Host by `X-Clarp-Peer`, and otherwise the owner (a paired device,
/// from any page it reads, and the administrator's token without a turn).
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
    Asked, Binding, Change, ReadersChange, answered, ask_binding, asks, binding_of,
    change_readers, let_go, must_ask,
};
pub use tools::{
    TOOL_REFUSED, UNPLACED_UPDATE, tool_blanked, tool_refused, withheld_message, withheld_update,
};
