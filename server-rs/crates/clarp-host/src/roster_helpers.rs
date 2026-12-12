use super::*;

/// The agents a request names under `key` (a list of sessions or ids), each once.
pub(super) fn agents_named(app: &App, asked: &Fields, key: &str) -> Result<Vec<AgentRecord>, Refusal> {
    let named = match asked.get(key) {
        None | Some(Value::Null) => return Ok(Vec::new()),
        Some(Value::Array(named)) => named,
        Some(_) => return Err(bad(&format!("{key} must be a list of sessions"))),
    };
    let directory = app.fleet.directory();
    let mut agents: Vec<AgentRecord> = Vec::new();
    for said in named {
        let Some(said) = said.as_str().map(str::trim).filter(|said| !said.is_empty()) else {
            return Err(bad(&format!("{key} must be a list of sessions")));
        };
        let mut members = directory.members.iter();
        let Some(member) =
            members.find(|member| member.record.session == said || member.record.agent_id == said)
        else {
            return Err(no_such_agent());
        };
        if !agents
            .iter()
            .any(|agent| agent.agent_id == member.record.agent_id)
        {
            agents.push(member.record.clone());
        }
    }
    Ok(agents)
}

#[derive(serde::Serialize)]
struct ArchivedPage<'a> {
    agents: &'a [crate::wire::WireAgentRow],
    next_cursor: &'a Option<String>,
    total: usize,
}

/// `GET /agents/archived?limit=&cursor=`: one page of the agents that are put away, the
/// last put away first, each as its row in the snapshot.
async fn archived(
    State(app): State<App>,
    Extension(principal): Extension<Principal>,
    Query(query): Query<HashMap<String, String>>,
    headers: HeaderMap,
) -> Result<Response, Refusal> {
    let given = |key: &str| query.get(key).map_or("", String::as_str);
    let refused = || bad("invalid archived agents query");
    let limit = rules::page_limit(given("limit")).ok_or_else(refused)?;
    let position = match given("cursor") {
        "" => None,
        cursor => Some(rules::place_of(cursor).ok_or_else(refused)?),
    };
    let directory = app.fleet.directory();
    let order = rules::listed(
        directory
            .members
            .iter()
            .filter_map(|member| {
                let at = member.record.archived_at_ms?;
                Some((at, member.record.agent_id.clone()))
            })
            .collect(),
    );
    let page = rules::page(&order, limit, position.as_ref());
    let families = edge::Families::of(&directory);
    let quota = crate::quota::rows(&app).await;
    let at = crate::availability::At::of(&app);
    let owners = app.mouth.owners_from(&directory);
    let forks = crate::conversation_forks::Named::read();
    // What the snapshot adds to a row of its own, so that the row here is the same one.
    let (live_defaults, live_available) = app.calls.taking(&app).await;
    let teams = app
        .teams
        .read(|teams, _| clarp_kernel::teams::memberships(teams));
    let context = edge::AgentRowContext {
        routing: &crate::config::EffectiveGateway::for_app(&app),
        directory: &directory,
        families: &families,
        faces: &app.faces,
        owners: &owners,
        quota: &quota,
        forks: &forks,
        at: &at,
    };
    if edge::is_owner_reader(&principal, &headers) {
        let agents: Vec<crate::wire::WireAgentRow> = order[page.start..page.end]
            .iter()
            .filter_map(|(_, agent_id)| {
                let member = directory.by_id(agent_id)?;
                let session = &member.record.session;
                let team_ids = teams.get(agent_id).cloned().unwrap_or_default();
                let call_mode = if live_defaults.contains(session) {
                    clarp_kernel::live_call::LIVE
                } else {
                    "classic"
                };
                Some(edge::agent_row_typed(
                    member,
                    &context,
                    team_ids,
                    live_available.contains(session),
                    call_mode,
                ))
            })
            .collect();
        let body = ArchivedPage {
            agents: &agents,
            next_cursor: &page.next_cursor,
            total: page.total,
        };
        if let Ok(serialized) = serde_json::to_vec(&body) {
            return Ok(Response::builder()
                .status(StatusCode::OK)
                .header(axum::http::header::CONTENT_TYPE, "application/json")
                .body(axum::body::Body::from(serialized))
                .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response()));
        }
    }
    let agents: Vec<Value> = order[page.start..page.end]
        .iter()
        .filter_map(|(_, agent_id)| {
            let member = directory.by_id(agent_id)?;
            let mut row = edge::agent_row(member, &context);
            let session = &member.record.session;
            row["team_ids"] = json!(teams.get(agent_id).map_or(&[][..], Vec::as_slice));
            row["live_call_available"] = json!(live_available.contains(session));
            if live_defaults.contains(session) {
                row["call_mode"] = json!(clarp_kernel::live_call::LIVE);
            }
            Some(row)
        })
        .collect();
    Ok(Json(json!({
        "agents": agents,
        "next_cursor": page.next_cursor,
        "total": page.total,
    }))
    .into_response())
}

/// How a helper's work stands: `{session, state, by?}` marks it done, failed or working
/// again. `by` names the agent that marks it, which has to be the one that made it;
/// without it the mark is the user's. Answers the state the helper then has.
pub(crate) async fn mark_helper(app: &App, asked: &Fields) -> Result<Value, Refusal> {
    let (session, state) = (text(asked, "session"), text(asked, "state"));
    if session.is_empty() || state.is_empty() {
        return Err(bad("session and state required"));
    }
    let marked = app
        .fleet
        .mark(session.clone(), state, text(asked, "by"))
        .await
        .map_err(|unavailable| Refusal::Plain(unavailable.into()))?;
    match marked {
        Ok(state) => Ok(json!({ "ok": true, "session": session, "helper_state": state })),
        Err(told) => Err(Refusal::Told(
            StatusCode::from_u16(told.status).unwrap_or(StatusCode::CONFLICT),
            json!({ "error": told.code, "message": told.message }),
        )),
    }
}

async fn helper_state_post(
    State(app): State<App>,
    Extension(principal): Extension<Principal>,
    headers: axum::http::HeaderMap,
    body: Bytes,
) -> Answered {
    let mut asked = object(&body)?;
    if principal == Principal::Tools {
        let turn = headers
            .get(crate::turn_identity::HEADER)
            .and_then(|value| value.to_str().ok());
        match crate::turn_identity::presented(&app, turn)
            .await
            .map_err(Refusal::Plain)?
        {
            Some(caller) => {
                asked.insert("by".to_string(), json!(caller.record.session));
            }
            None => {
                eprintln!("clarp-host: unattributed agent POST /agent-helper-state");
                asked
                    .entry("by".to_string())
                    .or_insert_with(|| json!("agent:unattributed"));
            }
        }
    }
    Ok(Json(mark_helper(&app, &asked).await?))
}

/// Who made an agent and how its work stands, without the whole list.
pub(crate) fn lineage(app: &App, session: &str) -> Result<Value, Refusal> {
    let session = session.trim();
    if session.is_empty() {
        return Err(bad("session required"));
    }
    let directory = app.fleet.directory();
    let Some(member) = directory.named(session) else {
        return Err(Refusal::Plain(ApiError::new(
            StatusCode::NOT_FOUND,
            "agent_not_found",
        )));
    };
    let record = &member.record;
    Ok(json!({
        "agent_id": record.agent_id,
        "session": record.session,
        "backend": record.backend,
        "role": record.role(),
        "parent_agent_id": record.parent_agent_id,
        "helper_state": crate::fleet::AboveWork::of(&directory).helper_state(member),
        "helper_completed_at": record.helper_completed_at_ms,
        "archived_at": record.archived_at_ms,
        "archived_by": record.archived_by,
    }))
}

async fn helper_state_get(
    State(app): State<App>,
    Query(query): Query<HashMap<String, String>>,
) -> Answered {
    let session = query.get("session").map_or("", String::as_str);
    Ok(Json(lineage(&app, session)?))
}

pub fn routes() -> Router<App> {
    Router::new()
        .route(
            "/agent-helper-state",
            get(helper_state_get).post(helper_state_post),
        )
        .route("/agent-mute", post(mute))
        .route("/agent-snooze", post(snooze))
        .route("/agent-rename", post(rename))
        .route("/agent-archive", post(archive))
        .route("/agent-llm", post(llm))
        .route("/agent-mcp", post(mcp))
        .route("/agent-provider", post(provider))
        .route("/agent-voice-verbosity", post(narration))
        .route("/agents/archived", get(archived))
}
