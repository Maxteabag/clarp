use std::collections::HashMap;

use axum::Json;
use axum::extract::{Extension, Query, State};
use axum::http::{HeaderMap, StatusCode};
use clarp_store_sqlite::search::{Matched, SearchError, Whole};
use serde::Deserialize;
use serde_json::{Value, json};

use crate::bound_privacy::Reader;
use crate::edge::{ApiError, App, Principal};
use crate::fleet::Member;
use crate::wire;

use super::LIMIT;
use super::indexer::is_indexable;

// ---- searching -------------------------------------------------------------------------------

#[derive(Debug, Default, Deserialize)]
pub(crate) struct Asking {
    q: Option<String>,
    session: Option<String>,
    limit: Option<usize>,
    before: Option<String>,
    /// `1`: with `session`, where each matching row of that chat stands.
    positions: Option<String>,
}

/// `GET /search`: the rows of the conversations this caller may read that have every word of
/// `q`, newest first, a page at a time.
pub(crate) async fn route(
    State(app): State<App>,
    Extension(principal): Extension<Principal>,
    headers: HeaderMap,
    Query(asking): Query<Asking>,
) -> Result<Json<Value>, ApiError> {
    let reader = crate::bound_privacy::reader_of(&app, Some(&principal), &headers).await?;
    find(&app, &reader, asking).await.map(Json)
}

/// A search as this reader may make it.
pub(crate) async fn find(app: &App, reader: &Reader, asking: Asking) -> Result<Value, ApiError> {
    let words = asking.q.unwrap_or_default();
    if words.trim().is_empty() {
        return Err(ApiError::new(StatusCode::BAD_REQUEST, "q is required"));
    }
    let limit = asking
        .limit
        .unwrap_or(LIMIT)
        .clamp(1, clarp_store_sqlite::search::MOST);
    let session = asking
        .session
        .map(|session| session.trim().to_string())
        .filter(|session| !session.is_empty());
    let positions = match asking.positions.as_deref().map(str::trim) {
        None | Some("" | "0" | "false") => false,
        Some("1" | "true") => true,
        Some(_) => {
            return Err(ApiError::new(
                StatusCode::BAD_REQUEST,
                "positions must be 1 or 0",
            ));
        }
    };
    if positions && session.is_none() {
        return Err(ApiError::new(
            StatusCode::BAD_REQUEST,
            "positions needs session",
        ));
    }
    // One chat's search counts its matches; with `positions`, it says where each stands.
    let whole = match (session.is_some(), positions) {
        (false, _) => Whole::Not,
        (true, false) => Whole::Count,
        (true, true) => Whole::Positions,
    };
    let withheld = crate::bound_privacy::withheld_of(app, reader);
    let directory = app.fleet.directory();
    let searched: Vec<&std::sync::Arc<Member>> = directory
        .members
        .iter()
        .filter(|member| is_indexable(member))
        .filter(|member| {
            session.as_ref().is_none_or(|session| {
                member.record.session == *session || member.record.agent_id == *session
            })
        })
        .filter(|member| {
            withheld
                .as_ref()
                .is_none_or(|withheld| !withheld.has(&member.record.agent_id))
        })
        .collect();
    let agents = searched
        .iter()
        .map(|member| member.record.agent_id.clone())
        .collect();
    let found = app
        .search
        .search(words.clone(), agents, limit, asking.before, whole)
        .await
        .map_err(|why| match why {
            SearchError::Asked(why) => ApiError::new(StatusCode::BAD_REQUEST, why),
            SearchError::Storage(why) | SearchError::Broken(why) => {
                ApiError::retryable(StatusCode::SERVICE_UNAVAILABLE, format!("search: {why}"))
            }
        })?;
    let by_agent: HashMap<&str, &std::sync::Arc<Member>> = searched
        .iter()
        .map(|member| (member.record.agent_id.as_str(), *member))
        .collect();
    let mut hits: Vec<Value> = Vec::with_capacity(found.hits.len());
    for hit in &found.hits {
        let Some(member) = by_agent.get(hit.agent_id.as_str()) else {
            continue;
        };
        let snippet_len: usize = hit.parts.iter().map(|(text, _)| text.len()).sum();
        let mut snippet = String::with_capacity(snippet_len);
        let mut parts: Vec<Value> = Vec::with_capacity(hit.parts.len());
        for (text, matched) in &hit.parts {
            snippet.push_str(text);
            parts.push(json!({ "text": text, "match": matched }));
        }
        hits.push(json!({
            "session": member.record.session,
            "agent_id": member.record.agent_id,
            "name": member.record.persona,
            "message_id": hit.row_id,
            "role": hit.role,
            "timestamp": wire::iso(hit.ts_ms),
            "revision": hit.revision,
            "snippet": snippet,
            "parts": parts,
        }));
    }
    let mut answer = json!({
        "q": words,
        "hits": hits,
        "next_before": found.next,
        "partial": found.partial,
    });
    // A chat the Host does not have, or one moved away, has none. An index not made yet has
    // none so far, and says `partial`.
    if whole != Whole::Not {
        answer["total"] = json!(found.whole.total().unwrap_or(0));
    }
    if whole == Whole::Positions {
        let truncated = found.whole.truncated();
        let newest = match found.whole {
            Matched::Positions { newest, .. } => newest,
            Matched::Not | Matched::Count(_) => Vec::new(),
        };
        let mut positions: Vec<Value> = Vec::with_capacity(newest.len());
        for at in &newest {
            positions.push(json!({
                "message_id": at.row_id,
                "revision": at.revision,
                "timestamp": wire::iso(at.ts_ms),
            }));
        }
        answer["positions"] = json!(positions);
        answer["positions_truncated"] = json!(truncated);
    }
    Ok(answer)
}

/// `clarp-admin search WORDS... [--session S] [--limit N] [--before CURSOR] [--positions]`:
/// the same search for an agent, as the reader its turn is.
pub(crate) async fn tool(
    app: &App,
    call: &crate::tools::ToolCall,
    args: &[String],
    owner_token: bool,
) -> crate::tools::ToolAnswer {
    use crate::tools::ToolAnswer;
    // One word or more, as many as were typed.
    let names: Vec<&str> = std::iter::once("words")
        .chain(std::iter::repeat_n("[words]", args.len()))
        .collect();
    let parsed = match crate::artifact_tool::parse(
        args,
        &["--session", "--limit", "--before"],
        &["--positions"],
        &names,
    ) {
        Ok(parsed) => parsed,
        Err(why) => return ToolAnswer::said(2, format!("clarp-admin search: error: {why}")),
    };
    let limit = match parsed.whole("--limit") {
        Ok(limit) => limit.map(|limit| usize::try_from(limit.max(1)).unwrap_or(1)),
        Err(why) => return ToolAnswer::said(2, format!("clarp-admin search: error: {why}")),
    };
    let reader = crate::bound_privacy::reader_of_call(app, call, owner_token)
        .await
        .unwrap_or(Reader::Unknown);
    let asking = Asking {
        q: Some(parsed.positional.join(" ")),
        session: parsed.option("--session").map(str::to_string),
        limit,
        before: parsed.option("--before").map(str::to_string),
        positions: parsed
            .flags
            .contains("--positions")
            .then(|| "1".to_string()),
    };
    match find(app, &reader, asking).await {
        Ok(found) => {
            let mut answer = ToolAnswer::code(0);
            answer.stdout = serde_json::to_string_pretty(&found).unwrap_or_default();
            answer.stdout.push('\n');
            answer
        }
        Err(why) => ToolAnswer::said(1, format!("clarp-admin search: {}", why.message())),
    }
}

