//! Pure Oracle context, roster ranking, cloud-speech privacy, and delegation policies.

use std::cmp::Ordering;

use serde_json::{Value, json};

/// Message substituted when an agent's words must stay off cloud speech providers.
pub const KEPT_OFF_THE_CLOUD: &str =
    "The agent answered. Its words are kept off cloud speech: read them in the app.";

/// Failure reason recorded when a delegation turn ends without a text reply.
pub const SAID_NOTHING: &str = "Agent completed without a text result";

/// How many active top-level user agents are included in the voice prompt roster.
pub const VOICE_ROSTER_MOST: usize = 40;

/// How many active top-level user agents are included in the enriched router roster.
pub const ROUTER_ROSTER_MOST: usize = 25;

/// Compact character cap for personality and each recent message snippet in the router roster.
pub const ROUTER_SNIPPET_SIGNS: usize = 240;

/// Number of newest user/assistant messages to include per agent in the router roster.
pub const ROUTER_RECENT_MESSAGES: usize = 2;

/// How many raw non-automated rows to tail to find up to [`ROUTER_RECENT_MESSAGES`] talk rows.
pub const ROUTER_TAIL_ROWS: usize = 6;

const ROUTER_ROSTER_NOTE: &str = "Top active user agents by recency. Route named agents or clear topic/repo owners via delegate_to_agent; route general requests, new work, or multi-agent coordination via investigate_with_oracle (handled automatically by Oracle's anonymous internal primary assistant).";

/// Whether an agent record is a live top-level user agent eligible for recency-sorted voice and
/// router rosters (excludes archived agents, janitors, helpers, child agents, and the internal
/// Oracle primary agent).
pub fn is_top_level_user_agent(
    archived: bool,
    is_janitor: bool,
    is_oracle_internal: bool,
    is_helper: bool,
    parent_agent_id: Option<&str>,
) -> bool {
    !archived
        && !is_janitor
        && !is_oracle_internal
        && !is_helper
        && parent_agent_id.is_none_or(str::is_empty)
}

/// Canonical recency ordering for voice and router rosters: most recent activity descending,
/// then focused first, then session name ascending.
pub fn compare_roster_rank(
    (a_activity_ms, a_focused, a_session): (i64, bool, &str),
    (b_activity_ms, b_focused, b_session): (i64, bool, &str),
) -> Ordering {
    b_activity_ms
        .cmp(&a_activity_ms)
        .then_with(|| b_focused.cmp(&a_focused))
        .then_with(|| a_session.cmp(b_session))
}

/// Minimal talk message used to build recent-message snippets for the router roster.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TalkMessage<'a> {
    pub role: &'a str,
    pub text: &'a str,
}

/// Filters and truncates up to [`ROUTER_RECENT_MESSAGES`] newest non-empty `user`/`assistant`
/// messages for inclusion in the router roster.
pub fn format_router_recent_messages<'a>(
    rows: &[TalkMessage<'a>],
    strip: impl Fn(&'a str) -> &'a str,
    first_chars: impl Fn(&'a str, usize) -> &'a str,
) -> Vec<Value> {
    let talk: Vec<Value> = rows
        .iter()
        .filter(|row| {
            (row.role == "user" || row.role == "assistant") && !strip(row.text).is_empty()
        })
        .map(|row| {
            let clean = strip(row.text);
            json!({
                "role": row.role,
                "text": first_chars(clean, ROUTER_SNIPPET_SIGNS),
            })
        })
        .collect();
    let start = talk.len().saturating_sub(ROUTER_RECENT_MESSAGES);
    talk[start..].to_vec()
}

/// Masks the anonymous internal Oracle primary session out of public `oracle_contact` fields.
pub fn shown_contact_session<'a>(contact: &'a str, internal_primary_session: &str) -> &'a str {
    if contact.is_empty() || contact == internal_primary_session {
        ""
    } else {
        contact
    }
}

/// Displays `"Oracle"` when a delegation was handled by the anonymous internal primary agent.
pub fn shown_handed_session<'a>(session: &'a str, internal_primary_session: &str) -> &'a str {
    if session == internal_primary_session {
        "Oracle"
    } else {
        session
    }
}

/// Builds the enriched router roster JSON object with contact masking and routing instructions.
pub fn build_router_roster_payload(
    agents: Vec<Value>,
    contact: &str,
    internal_primary_session: &str,
) -> Value {
    let shown = shown_contact_session(contact, internal_primary_session);
    let shown_contact = (!shown.is_empty()).then_some(shown);
    json!({
        "agents": agents,
        "oracle_contact": shown_contact,
        "has_internal_primary": true,
        "note": ROUTER_ROSTER_NOTE,
    })
}

/// Replaces non-empty answer text with [`KEPT_OFF_THE_CLOUD`] when an agent has `cloud_speech`
/// disabled.
pub fn redact_cloud_speech(speaks_to_cloud: bool, text: &mut String) {
    if !speaks_to_cloud && !text.trim().is_empty() {
        *text = KEPT_OFF_THE_CLOUD.to_string();
    }
}

/// Extracts the underlying tool error message below the user-facing summary paragraph when a
/// delegated turn fails.
pub fn extract_delegation_failure_reason(text: &str) -> &str {
    text.split_once("\n\n").map_or(text, |(_, tools)| tools)
}

/// Parses `GET /oracle/delegations?limit=...&all=...` query parameters into `(limit, all)`.
pub fn parse_delegation_list_query(
    limit_raw: Option<&str>,
    all_raw: Option<&str>,
    default_limit: usize,
) -> (usize, bool) {
    let limit = limit_raw
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .and_then(|s| s.parse::<usize>().ok())
        .unwrap_or(default_limit);
    let all = all_raw
        .map(|s| s.to_ascii_lowercase())
        .is_some_and(|s| matches!(s.as_str(), "1" | "true" | "yes"));
    (limit, all)
}
