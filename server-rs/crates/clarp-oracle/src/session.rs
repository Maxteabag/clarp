//! Pure Oracle live-session query contract validation and handoff principal resolution.

use crate::voice::normalize_transcription_language;

/// Error message when a limited-scope caller attempts an Oracle handoff route.
pub const FULL_HANDOFF_ONLY: &str = "Oracle handoffs require full-device authentication";

/// First-phase query parameters needed to resolve the call's contact before loading vocabulary.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CallIdentityQuery {
    pub strategy_name: Option<String>,
    pub oracle_session: String,
}

/// Second-phase query parameters validated after the contact's vocabulary is checked.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CallOptionsQuery {
    pub thread_id: Option<String>,
    pub fresh: bool,
    pub handoff: bool,
    pub handoff_id: String,
    pub transcription_language: Option<String>,
}

/// Validated query-string parameters for opening an Oracle v2 WebSocket call.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CallQuerySpec {
    pub strategy_name: Option<String>,
    pub oracle_session: String,
    pub thread_id: Option<String>,
    pub fresh: bool,
    pub handoff: bool,
    pub handoff_id: String,
    pub transcription_language: Option<String>,
}

fn query_values<'a>(query: &'a [(String, String)], name: &str) -> Vec<&'a str> {
    query
        .iter()
        .filter(|(key, _)| key == name)
        .map(|(_, value)| value.as_str())
        .collect()
}

/// Validates and extracts `delegation_strategy` and `oracle_session` from a `GET /oracle/v2`
/// query string.
pub fn parse_call_identity_query(query: &[(String, String)]) -> Result<CallIdentityQuery, String> {
    let strategy_name = match query_values(query, "delegation_strategy").as_slice() {
        [] => None,
        [one] => Some((*one).to_string()),
        _ => return Err("Choose one Oracle delegation strategy".to_string()),
    };

    let oracle_session = query_values(query, "oracle_session")
        .first()
        .copied()
        .unwrap_or("")
        .to_string();

    Ok(CallIdentityQuery {
        strategy_name,
        oracle_session,
    })
}

/// Validates and extracts context, handoff, podcast, and transcription language options from a
/// `GET /oracle/v2` query string.
pub fn parse_call_options_query(
    query: &[(String, String)],
    valid_handoff_id: impl Fn(&str) -> bool,
) -> Result<CallOptionsQuery, String> {
    if !query_values(query, "podcast_artifact").is_empty() {
        return Err("Podcast detours are not available on this Host".to_string());
    }

    for name in ["thread_id", "new_conversation"] {
        if query_values(query, name).len() > 1 {
            return Err("Use one Oracle context selection".to_string());
        }
    }

    let fresh = match query_values(query, "new_conversation").first() {
        None | Some(&"0") => false,
        Some(&"1") => true,
        Some(_) => return Err("new_conversation must be 0 or 1".to_string()),
    };

    for name in ["handoff", "handoff_id"] {
        if query_values(query, name).len() > 1 {
            return Err(format!("Use one {name}"));
        }
    }

    let handoff_vals = query_values(query, "handoff");
    if handoff_vals.first().is_some_and(|how| *how != "hands_free") {
        return Err("handoff must be hands_free".to_string());
    }

    let handoff_id = query_values(query, "handoff_id")
        .first()
        .copied()
        .unwrap_or("");
    if !handoff_id.is_empty() && !valid_handoff_id(handoff_id) {
        return Err("Invalid handoff_id".to_string());
    }

    let transcription_language = match query_values(query, "transcription_language").as_slice() {
        [code] => normalize_transcription_language(code),
        _ => None,
    };

    Ok(CallOptionsQuery {
        thread_id: query_values(query, "thread_id")
            .first()
            .map(|id| (*id).to_string()),
        fresh,
        handoff: !handoff_vals.is_empty(),
        handoff_id: handoff_id.to_string(),
        transcription_language,
    })
}

/// Validates and extracts the full query-string contract for `GET /oracle/v2`.
pub fn parse_call_query(
    query: &[(String, String)],
    valid_handoff_id: impl Fn(&str) -> bool,
) -> Result<CallQuerySpec, String> {
    let identity = parse_call_identity_query(query)?;
    let options = parse_call_options_query(query, valid_handoff_id)?;
    Ok(CallQuerySpec {
        strategy_name: identity.strategy_name,
        oracle_session: identity.oracle_session,
        thread_id: options.thread_id,
        fresh: options.fresh,
        handoff: options.handoff,
        handoff_id: options.handoff_id,
        transcription_language: options.transcription_language,
    })
}

/// Resolves the principal inspected by `GET /oracle/handoff`: administrators may query another
/// phone via `?principal=<id>`, while paired devices always inspect their own principal.
pub fn resolve_handoff_principal<'a>(
    caller: &'a str,
    administrator: &str,
    query: &'a [(String, String)],
) -> &'a str {
    if caller == administrator
        && let Some((_, named)) = query
            .iter()
            .find(|(name, said)| name == "principal" && !said.is_empty())
    {
        return named.as_str();
    }
    caller
}
