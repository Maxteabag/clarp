//! Snippet parsing, wire response formatting, agent indexability filters, and hub signal parsing.

use std::collections::HashMap;

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::query::Whole;

/// One contiguous segment inside a highlighted search snippet.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SnippetPart {
    pub text: String,
    #[serde(rename = "match")]
    pub matched: bool,
}

/// Splits an FTS5 snippet marked with `\x01` (open) and `\x02` (close) sentinels into parts.
pub fn parse_snippet_parts(snippet: &str) -> Vec<(String, bool)> {
    let mut parts: Vec<(String, bool)> = Vec::new();
    let mut matched = false;
    let mut start = 0usize;
    for (idx, &byte) in snippet.as_bytes().iter().enumerate() {
        let flip = match byte {
            1 => Some(true),
            2 => Some(false),
            _ => None,
        };
        if let Some(now) = flip {
            if idx > start {
                parts.push((snippet[start..idx].to_owned(), matched));
            }
            matched = now;
            start = idx + 1;
        }
    }
    if start < snippet.len() {
        parts.push((snippet[start..].to_owned(), matched));
    }
    parts
}

/// Concatenates highlighted parts into a plain snippet string plus structured wire parts.
pub fn render_snippet_and_parts(parts: &[(String, bool)]) -> (String, Vec<SnippetPart>) {
    let snippet_len: usize = parts.iter().map(|(text, _)| text.len()).sum();
    let mut snippet = String::with_capacity(snippet_len);
    let mut rendered = Vec::with_capacity(parts.len());
    for (text, matched) in parts {
        snippet.push_str(text);
        rendered.push(SnippetPart {
            text: text.clone(),
            matched: *matched,
        });
    }
    (snippet, rendered)
}

/// Minimal agent metadata required to enrich a raw search hit for the HTTP wire response.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SearchAgentMeta {
    pub agent_id: String,
    pub session: String,
    pub name: String,
}

/// Raw hit row returned by the search backend prior to agent metadata enrichment.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SearchHitInput {
    pub agent_id: String,
    pub row_id: String,
    pub role: String,
    pub ts_ms: i64,
    pub revision: u64,
    pub parts: Vec<(String, bool)>,
}

/// One matching message position inside a single-chat search (`positions=1`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SearchPositionInput {
    pub row_id: String,
    pub revision: u64,
    pub ts_ms: i64,
}

/// Aggregate match counts / positions alongside a search hit page.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub enum SearchMatchedWire {
    #[default]
    Not,
    Count(u64),
    Positions {
        total: u64,
        newest: Vec<SearchPositionInput>,
    },
}

impl SearchMatchedWire {
    pub fn total(&self) -> Option<u64> {
        match self {
            Self::Not => None,
            Self::Count(total) | Self::Positions { total, .. } => Some(*total),
        }
    }

    pub fn truncated(&self) -> bool {
        match self {
            Self::Positions { total, newest } => {
                *total > u64::try_from(newest.len()).unwrap_or(u64::MAX)
            }
            Self::Not | Self::Count(_) => false,
        }
    }
}

/// Formats the canonical `GET /search` and `clarp-admin search` JSON payload.
#[allow(clippy::too_many_arguments)]
pub fn format_search_response(
    words: &str,
    hits: &[SearchHitInput],
    next_before: Option<&str>,
    partial: bool,
    whole: Whole,
    matched: &SearchMatchedWire,
    agents: &HashMap<&str, &SearchAgentMeta>,
    format_ts: impl Fn(i64) -> String,
) -> Value {
    let mut wire_hits: Vec<Value> = Vec::with_capacity(hits.len());
    for hit in hits {
        let Some(meta) = agents.get(hit.agent_id.as_str()) else {
            continue;
        };
        let (snippet, parts) = render_snippet_and_parts(&hit.parts);
        wire_hits.push(json!({
            "session": meta.session,
            "agent_id": meta.agent_id,
            "name": meta.name,
            "message_id": hit.row_id,
            "role": hit.role,
            "timestamp": format_ts(hit.ts_ms),
            "revision": hit.revision,
            "snippet": snippet,
            "parts": parts,
        }));
    }
    let mut answer = json!({
        "q": words,
        "hits": wire_hits,
        "next_before": next_before,
        "partial": partial,
    });
    if whole != Whole::Not {
        answer["total"] = json!(matched.total().unwrap_or(0));
    }
    if whole == Whole::Positions {
        let truncated = matched.truncated();
        let newest = match matched {
            SearchMatchedWire::Positions { newest, .. } => newest.as_slice(),
            SearchMatchedWire::Not | SearchMatchedWire::Count(_) => &[],
        };
        let mut positions: Vec<Value> = Vec::with_capacity(newest.len());
        for at in newest {
            positions.push(json!({
                "message_id": at.row_id,
                "revision": at.revision,
                "timestamp": format_ts(at.ts_ms),
            }));
        }
        answer["positions"] = json!(positions);
        answer["positions_truncated"] = json!(truncated);
    }
    answer
}

/// Whether an agent's conversation is eligible for search indexing and querying.
///
/// Maintenance janitors, archived ephemeral helper chats, and moved-away agents are excluded.
pub fn is_agent_indexable(
    is_janitor: bool,
    archived: bool,
    is_helper_chat: bool,
    moved: bool,
) -> bool {
    if is_janitor {
        return false;
    }
    if archived && is_helper_chat {
        return false;
    }
    !moved
}

/// Whether an agent matches an optional `session` query filter (matches session slug or agent_id).
pub fn matches_session_filter(
    session_filter: Option<&str>,
    session: &str,
    agent_id: &str,
) -> bool {
    session_filter.is_none_or(|filter| session == filter || agent_id == filter)
}

/// Whether an agent is resting (no live turn, and no unpaused queued work waiting to run).
pub fn is_agent_resting(has_live: bool, waiting_empty: bool, paused: bool) -> bool {
    !has_live && (waiting_empty || paused)
}

/// Hub event signal relevant to the background search indexer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HubSearchSignal {
    TranscriptUpdated(String),
    RosterChanged,
    Ignore,
}

/// Classifies a raw hub event JSON payload for the search indexer.
pub fn parse_hub_signal(event_json: &str) -> HubSearchSignal {
    if event_json.contains("\"type\":\"transcript-updated\"") {
        #[derive(Deserialize)]
        struct TranscriptEvent<'a> {
            #[serde(borrow)]
            agent_id: Option<&'a str>,
        }
        if let Ok(parsed) = serde_json::from_str::<TranscriptEvent<'_>>(event_json)
            && let Some(agent_id) = parsed.agent_id
        {
            return HubSearchSignal::TranscriptUpdated(agent_id.to_owned());
        }
    } else if event_json.contains("\"type\":\"agent-roster\"") {
        return HubSearchSignal::RosterChanged;
    }
    HubSearchSignal::Ignore
}
