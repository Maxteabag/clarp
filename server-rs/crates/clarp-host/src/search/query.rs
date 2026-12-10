use std::collections::HashMap;

use axum::http::StatusCode;
pub use clarp_search::Asking;
use clarp_search::{
    NormalizedQuery, SearchAgentMeta, SearchHitInput, SearchMatchedWire, SearchPositionInput,
    Whole as DomainWhole, format_search_response, matches_session_filter, normalize_query,
};
use clarp_store_sqlite::search::{Matched, SearchError, Whole};
use serde_json::Value;

use crate::bound_privacy::Reader;
use crate::edge::{ApiError, App};
use crate::fleet::Member;
use crate::wire;

use super::indexer::is_indexable;

// ---- searching -------------------------------------------------------------------------------

/// A search as this reader may make it.
pub(crate) async fn find(app: &App, reader: &Reader, asking: Asking) -> Result<Value, ApiError> {
    let normalized = normalize_query(&asking)
        .map_err(|err| ApiError::new(StatusCode::BAD_REQUEST, err.message))?;
    find_normalized(app, reader, normalized).await
}

/// Runs an already-validated [`NormalizedQuery`] as `reader`.
pub(super) async fn find_normalized(
    app: &App,
    reader: &Reader,
    normalized: NormalizedQuery,
) -> Result<Value, ApiError> {
    let whole = match normalized.whole {
        DomainWhole::Not => Whole::Not,
        DomainWhole::Count => Whole::Count,
        DomainWhole::Positions => Whole::Positions,
    };
    let withheld = crate::bound_privacy::withheld_of(app, reader);
    let directory = app.fleet.directory();
    let searched: Vec<&std::sync::Arc<Member>> = directory
        .members
        .iter()
        .filter(|member| is_indexable(member))
        .filter(|member| {
            matches_session_filter(
                normalized.session.as_deref(),
                &member.record.session,
                &member.record.agent_id,
            )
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
        .search(
            normalized.words.clone(),
            agents,
            normalized.limit,
            normalized.before,
            whole,
        )
        .await
        .map_err(|why| match why {
            SearchError::Asked(why) => ApiError::new(StatusCode::BAD_REQUEST, why),
            SearchError::Storage(why) | SearchError::Broken(why) => {
                ApiError::retryable(StatusCode::SERVICE_UNAVAILABLE, format!("search: {why}"))
            }
        })?;
    let metas: Vec<SearchAgentMeta> = searched
        .iter()
        .map(|member| SearchAgentMeta {
            agent_id: member.record.agent_id.clone(),
            session: member.record.session.clone(),
            name: member.record.persona.clone(),
        })
        .collect();
    let by_agent: HashMap<&str, &SearchAgentMeta> = metas
        .iter()
        .map(|meta| (meta.agent_id.as_str(), meta))
        .collect();
    let hits: Vec<SearchHitInput> = found
        .hits
        .into_iter()
        .map(|hit| SearchHitInput {
            agent_id: hit.agent_id,
            row_id: hit.row_id,
            role: hit.role,
            ts_ms: hit.ts_ms,
            revision: hit.revision,
            parts: hit.parts,
        })
        .collect();
    let matched = match found.whole {
        Matched::Not => SearchMatchedWire::Not,
        Matched::Count(total) => SearchMatchedWire::Count(total),
        Matched::Positions { total, newest } => SearchMatchedWire::Positions {
            total,
            newest: newest
                .into_iter()
                .map(|at| SearchPositionInput {
                    row_id: at.row_id,
                    revision: at.revision,
                    ts_ms: at.ts_ms,
                })
                .collect(),
        },
    };
    Ok(format_search_response(
        &normalized.words,
        &hits,
        found.next.as_deref(),
        found.partial,
        normalized.whole,
        &matched,
        &by_agent,
        wire::iso,
    ))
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
