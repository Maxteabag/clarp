//! Making, removing and importing an agent.

use super::*;

/// What the answer to making an agent says of it: the fields of its row that the Python
/// Host answers with.
pub(super) const MADE_FIELDS: [&str; 20] = [
    "agent_id",
    "session",
    "persona",
    "backend",
    "cwd",
    "model",
    "effort",
    "voice_id",
    "avatar_symbol",
    "muted",
    "heartbeat_enabled",
    "parent_agent_id",
    "role",
    "helper_state",
    "alive",
    "latest_state",
    "last_activity",
    "mcp_servers",
    "avatar_url",
    "avatar_generation_status",
];

/// Why an agent was not made, or not started again, as an app is told.
pub(super) fn not_made(why: NotMade) -> (StatusCode, Value) {
    match why {
        NotMade::Refused(why) => (StatusCode::BAD_REQUEST, json!({ "error": why })),
        NotMade::Occupied { owner, session } => {
            (StatusCode::CONFLICT, roster::occupied(&owner, &session))
        }
        NotMade::Told(told) => {
            let status = StatusCode::from_u16(told.status).unwrap_or(StatusCode::BAD_REQUEST);
            (
                status,
                json!({ "error": told.code, "message": told.message }),
            )
        }
    }
}

/// How long an agent's turn is given to end when its agent is started again, and how often
/// that is looked at.
pub(super) const ENDS_WITHIN: Duration = Duration::from_secs(8);
pub(super) const LOOKED_EVERY: Duration = Duration::from_millis(100);

/// Starts an agent again in place (`POST /agents` with `replace_sid`): the same agent under
/// the same session name, as the request says it is to be, with a new conversation with its
/// tool and an empty one for those who read it. What the request asks for is checked before
/// anything of the agent is touched. A turn that runs is stopped first: the Python Host
/// lets it run on, and its answer is then in no conversation anybody reads.
pub(super) async fn started_again(
    app: &App,
    replaces: String,
    request: CreateAgentRequest,
    owner: bool,
) -> Result<Result<AgentRecord, NotMade>, (StatusCode, Value)> {
    // A bound agent's binding is its owner's: anyone else starting it again keeps it.
    if !owner && let Some(member) = app.fleet.directory().by_session(&replaces) {
        let before = &member.record;
        let said = |asked: &Option<String>, had: &String| {
            asked
                .as_deref()
                .map_or_else(|| had.clone(), |said| said.trim().to_string())
        };
        let to = crate::bound_privacy::Binding {
            codex_home: said(&request.codex_home, &before.codex_home),
            codex_provider: said(&request.codex_provider, &before.codex_provider),
            agy_home: said(&request.agy_home, &before.agy_home),
            agy_provider: said(&request.agy_provider, &before.agy_provider),
            cloud_speech: request.cloud_speech.or(before.cloud_speech),
        };
        if crate::bound_privacy::must_ask(&crate::bound_privacy::Reader::Unknown, before, &to) {
            let why = "An agent bound to a model provider of its own keeps its binding when \
                anyone but its owner starts it again. Ask him with pod-admin agent provider.";
            return Err((
                StatusCode::CONFLICT,
                json!({ "error": "own_provider", "message": why }),
            ));
        }
    }
    let unavailable = |why: Unavailable| {
        let why = ApiError::from(why);
        let body = match why.body {
            ErrorBody::Custom(body) => *body,
            _ => json!({ "error": why.error }),
        };
        (why.status, body)
    };
    let checked = app
        .fleet
        .start_again(replaces.clone(), request.clone(), true);
    if let Err(refused) = checked.await.map_err(unavailable)? {
        return Ok(Err(refused));
    }
    let Some(member) = app.fleet.directory().by_session(&replaces).cloned() else {
        let why = "no such agent to replace";
        return Ok(Err(crate::fleet::Told::new(404, why, why).into()));
    };
    // Its log is told first: from there on its conversation is a new one. While a turn of
    // it runs it cannot be: the turn is stopped, its mailbox held meanwhile, and let go
    // again when the agent is started.
    let was_held = member.agent.view().status.paused;
    let mut held = false;
    let mut started = member.agent.start_again().await.map_err(unavailable)?;
    let give_up = tokio::time::Instant::now() + ENDS_WITHIN;
    while !started && tokio::time::Instant::now() < give_up {
        if !held {
            member
                .agent
                .hold(Control::for_relaunch())
                .await
                .map_err(unavailable)?;
            held = true;
        }
        tokio::time::sleep(LOOKED_EVERY).await;
        started = member.agent.start_again().await.map_err(unavailable)?;
    }
    let let_go = || async {
        if held && !was_held {
            let _ = member.agent.resume("relaunch".to_string()).await;
        }
    };
    if !started {
        let_go().await;
        let why = "The agent's turn did not end: the agent was not started again.";
        return Err((
            StatusCode::CONFLICT,
            json!({ "error": "agent_busy", "message": why }),
        ));
    }
    let done = app.fleet.start_again(replaces, request, false);
    let done = done.await.map_err(unavailable);
    let_go().await;
    done
}

pub(super) fn creation_backend(backend: &str) -> String {
    let backend = clarp_kernel::python::strip(backend).to_ascii_lowercase();
    match backend.as_str() {
        "open-code" | "opencode-ai" => "opencode".to_string(),
        "deep-seek" => "deepseek".to_string(),
        "muse-code" | "musecode" => "muse".to_string(),
        _ => clarp_backend::canonical_id(&backend).to_string(),
    }
}

/// Makes an agent from what a request said: `POST /agents`, and `clarp-admin agent create`.
/// Answers what the Python Host answers: the new agent's session, its name and its row, or
/// why it was not made. With `replace_sid` the agent of that session is started again in
/// place.
pub(crate) async fn make_agent(
    app: &App,
    asked: &serde_json::Map<String, Value>,
) -> Result<Value, (StatusCode, Value)> {
    make_agent_as(app, asked, false).await
}

/// [`make_agent`], where `owner` says the owner asks: only he starts an agent bound to a
/// provider of its own again with another binding (`bound_privacy`).
pub(crate) async fn make_agent_as(
    app: &App,
    asked: &serde_json::Map<String, Value>,
    owner: bool,
) -> Result<Value, (StatusCode, Value)> {
    let refused = |status: StatusCode, code: &str, message: &str| {
        (status, json!({ "error": code, "message": message }))
    };
    let bad = |why: &str| refused(StatusCode::BAD_REQUEST, why, why);
    // A field that is a text, or says nothing.
    let text = |key: &str, what: &str| match asked.get(key) {
        None => Ok(None),
        Some(Value::Null) => Ok(Some(String::new())),
        Some(Value::String(said)) => Ok(Some(said.clone())),
        Some(_) => Err(bad(&format!("{what} must be a string or null"))),
    };
    let plain = |key: &str| asked.get(key).and_then(Value::as_str).map(str::to_string);
    let presentation = |key: &str| {
        asked.get(key).map(|value| {
            if !clarp_kernel::python::truthy(value) {
                String::new()
            } else if let Some(value) = value.as_str() {
                value.to_owned()
            } else {
                clarp_kernel::python::repr(value)
            }
        })
    };
    for key in ["resume_session_id", "fork_session_id"] {
        match asked.get(key) {
            None | Some(Value::Null) => {}
            Some(Value::String(id))
                if id.is_empty()
                    || clarp_kernel::native_session_name(clarp_kernel::python::strip(id)) => {}
            _ => return Err(bad("invalid session id")),
        }
    }
    let mut request = CreateAgentRequest {
        name: plain("name").unwrap_or_default(),
        test: match asked.get("test") {
            None => None,
            Some(Value::Bool(test)) => Some(*test),
            Some(_) => return Err(bad("test must be a boolean")),
        },
        backend: plain("backend").map(|backend| creation_backend(&backend)),
        cwd: plain("cwd"),
        model: text("model", "model")?,
        effort: text("effort", "effort")?,
        voice_id: plain("voice_id"),
        parent: plain("parent"),
        role: plain("role"),
        session: plain("session"),
        personality: presentation("personality"),
        avatar_symbol: presentation("avatar_symbol"),
        avatar_base64: presentation("avatar_base64"),
        avatar_path: asked.get("avatar_path").cloned(),
        mcp_servers: None,
        codex_home: plain("codex_home"),
        codex_provider: plain("codex_provider"),
        agy_home: plain("agy_home"),
        agy_provider: plain("agy_provider"),
        cloud_speech: match asked.get("cloud_speech") {
            None | Some(Value::Null) => None,
            Some(Value::Bool(on)) => Some(*on),
            Some(_) => return Err(bad("cloud_speech must be a boolean")),
        },
    };
    let mcp_selection = || clarp_kernel::mcp::selection(asked.get("mcp_servers")).map_err(bad);
    let unavailable =
        |why: Unavailable| (StatusCode::SERVICE_UNAVAILABLE, json!({ "error": why.0 }));
    // The agent it names is started again in place; with none named a new agent is made.
    let replaces = plain("replace_sid").map(|said| said.trim().to_string());
    let replaces = replaces.filter(|said| !said.is_empty());
    // A contact asked for (`mint_contact`, `auto_contact`) goes with no other way of naming
    // the agent: started again in place, it has its own.
    if replaces.is_some()
        && let Launch::Refused(status, word) = contacts::launch(asked, None, false)
    {
        let status = StatusCode::from_u16(status).unwrap_or(StatusCode::BAD_REQUEST);
        return Err(refused(status, word, word));
    }
    let anonymous = asked.get("anonymous") == Some(&Value::Bool(true));
    if anonymous && replaces.is_some() {
        return Err(bad("anonymous launch must be fresh"));
    }
    let replacing = replaces.as_deref().and_then(|session| {
        app.fleet
            .directory()
            .by_session(session)
            .map(|member| member.record.clone())
    });
    let gateway = crate::config::EffectiveGateway::for_app(app);
    if gateway.profiles_only()
        && replacing.is_none()
        && request.backend.as_deref().is_none_or(str::is_empty)
    {
        request.backend = Some(clarp_backend::gateway::ID.into());
    }
    let backend = request
        .backend
        .as_deref()
        .filter(|backend| !backend.is_empty())
        .or_else(|| replacing.as_ref().map(|record| record.backend.as_str()))
        .unwrap_or("claude");
    let model = request
        .model
        .as_deref()
        .map(clarp_kernel::python::strip)
        .unwrap_or("");
    let candidate = request
        .model
        .as_deref()
        .or_else(|| {
            replacing
                .as_ref()
                .filter(|r| r.backend == backend)
                .map(|r| r.model.as_str())
        })
        .unwrap_or("");
    if let Err(code) = gateway.selection(backend, candidate) {
        return Err(refused(StatusCode::BAD_REQUEST, code, code));
    }
    // An agent bound to a provider of its own runs on that provider's deployments, which no
    // list of the machine's models has: any name is taken, and with none the tool takes its own.
    let parent_bound = request
        .parent
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .is_some_and(|s| {
            app.fleet
                .directory()
                .named(s)
                .is_some_and(|member| member.record.bound())
        });
    let bound = if request.codex_provider.is_some() || request.agy_provider.is_some() {
        request
            .codex_provider
            .as_deref()
            .is_some_and(|provider| !provider.trim().is_empty())
            || request
                .agy_provider
                .as_deref()
                .is_some_and(|provider| !provider.trim().is_empty())
    } else {
        replacing.as_ref().is_some_and(AgentRecord::bound) || parent_bound
    };
    if !bound
        && !model.is_empty()
        && let Some(detail) = app
            .models
            .model_error(backend, model, app.clock.now_ms())
            .await
    {
        let code = "invalid model for backend";
        let message = detail
            .strip_prefix("Invalid provider model identifier: ")
            .unwrap_or(code);
        return Err(refused(StatusCode::BAD_REQUEST, code, message));
    }
    let default_model = if bound {
        None
    } else if model.is_empty() && (replaces.is_none() || request.model.is_some()) {
        crate::models::default_for(app, backend).await
    } else {
        None
    };
    if replaces.is_some() && request.model.is_some() && model.is_empty() {
        request.model = Some(default_model.clone().unwrap_or_default());
    }
    let record = match replaces {
        Some(replaces) => {
            request.mcp_servers = mcp_selection()?;
            started_again(app, replaces, request, owner)
                .await?
                .map_err(not_made)?
        }
        None => {
            if let Some(parent) = request.parent.as_deref()
                && let Some(member) = app.fleet.directory().named(parent.trim())
            {
                member.agent.accepting_work().map_err(|why| {
                    refused(
                        StatusCode::SERVICE_UNAVAILABLE,
                        crate::agent::REMOVING_CODE,
                        &why.0,
                    )
                })?;
            }
            // A new agent may begin with a session its tool kept: taken up where it left
            // off, or from a copy of it.
            let said_cwd = request.cwd.as_deref().unwrap_or("");
            let home = crate::config::home();
            let cwd =
                crate::config::requested_working_dir(said_cwd, &home, &app.config.default_cwd)
                    .ok_or_else(|| {
                        refused(
                            StatusCode::BAD_REQUEST,
                            "cwd_not_found",
                            "cwd is not a directory",
                        )
                    })?;
            let named_session =
                |key| plain(key).is_some_and(|id| !clarp_kernel::python::strip(&id).is_empty());
            let forks = named_session("fork_session_id");
            // A fork can write its transcript while resolving the native session. Refuse a
            // bad selection before it does. Reopening an existing agent leaves its row alone.
            if forks && !named_session("resume_session_id") && asked.contains_key("mcp_servers") {
                let selection = mcp_selection()?;
                let backend = request
                    .backend
                    .as_deref()
                    .and_then(crate::fleet::non_empty)
                    .unwrap_or_else(|| "claude".into());
                tokio::task::spawn_blocking(move || {
                    crate::mcp::check(&backend, selection.as_deref())
                })
                .await
                .map_err(|error| unavailable(Unavailable::new(error.to_string())))?
                .map_err(|why| not_made(why.into()))?;
            }
            let begins = crate::past::begins(app, asked, &cwd).await?;
            let taken = match begins {
                crate::past::Begins::Afresh => {
                    if request
                        .model
                        .as_deref()
                        .is_none_or(|model| model.trim().is_empty())
                    {
                        request.model = default_model;
                    }
                    None
                }
                // An agent has that session, and the request said to open what is there.
                crate::past::Begins::Open(owner) => {
                    let directory = app.fleet.directory();
                    let Some(member) = directory.by_session(&owner) else {
                        return Err(refused(
                            StatusCode::NOT_FOUND,
                            "agent_not_found",
                            "No such agent",
                        ));
                    };
                    return Ok(made_as(app, &member.record).await);
                }
                crate::past::Begins::With {
                    helpers,
                    session,
                    turns,
                    parent,
                    model,
                } => {
                    let named = |said: &Option<String>| {
                        let said = said.as_deref();
                        said.is_some_and(|said| !said.trim().is_empty())
                    };
                    // Forked from an agent's session, it is that agent's unless the request
                    // names another.
                    if !named(&request.parent) {
                        request.parent = parent;
                    }
                    // It runs on the model the session last ran on, unless the request
                    // names one.
                    if !named(&request.model) && !model.is_empty() {
                        request.model = Some(model);
                    }
                    Some((session, turns, helpers))
                }
            };
            request.mcp_servers = mcp_selection()?;
            // Who it is when the request names no contact of its own: the first free one of
            // its tool's pool, or one minted for it (`agent_lifecycle`, `NeedsContact`). The
            // fleet chooses it in the turn that registers the agent, so that launches at once
            // never take the same one; what is refused is refused here.
            let contact = match contacts::launch(asked, None, false) {
                Launch::AsNamed if anonymous => Some(crate::fleet::ContactAsked::Anonymous),
                Launch::AsNamed => None,
                Launch::Refused(status, word) => {
                    let status = StatusCode::from_u16(status).unwrap_or(StatusCode::BAD_REQUEST);
                    return Err(refused(status, word, word));
                }
                Launch::Pooled(_) | Launch::Minted => Some(crate::fleet::ContactAsked::Pool {
                    mint: asked.get("mint_contact") == Some(&Value::Bool(true)),
                }),
            };
            // An agent that takes a session up has a conversation of its own, under a name
            // of its own: the session may have been another agent's conversation before, and
            // whoever read that one counts from another place. A fork's conversation goes
            // by the name of its copy, which nobody had.
            let forked = taken
                .as_ref()
                .filter(|_| forks)
                .map(|(session, _, _)| session.clone());
            let made = app
                .fleet
                .create_contacted(request, forked, contact, app.mouth.cached_voice_names().0)
                .await
                .map_err(unavailable)?;
            let record = made.map_err(not_made)?;
            if let Some((session, turns, helpers)) = taken {
                let member = app.fleet.directory().named(&record.agent_id).cloned();
                let taken = match member {
                    Some(member) => {
                        let rows = crate::past::rows_of(&record.agent_id, &session, &turns);
                        member.agent.take_up(session, rows, helpers).await
                    }
                    None => Ok(Err("the agent is gone".to_string())),
                };
                if !matches!(taken, Ok(Ok(_))) {
                    // An agent without the session it was to begin with is not what was
                    // asked for: it does not stay.
                    let why = "The session could not be taken up: no agent was made.";
                    let failed = refused(StatusCode::CONFLICT, "resume_failed", why);
                    let session = record.session.clone();
                    return Err(not_to_stay(&app.fleet, session, failed, unavailable).await);
                }
            }
            record
        }
    };
    // A contact without a picture is asked one, where the request gave the agent neither a
    // picture nor a symbol of its own (`agent_lifecycle.create`); nothing waits for it.
    let given = |key: &str| plain(key).is_some_and(|said| !said.trim().is_empty());
    if !record.is_janitor && !given("avatar_base64") && !given("avatar_symbol") {
        crate::pictures::ask(app, &record.persona, "", &record.backend).await;
    }
    Ok(made_as(app, &record).await)
}

/// What whoever makes an agent is answered: its session, its name and its row, in the
/// fields the Python Host answers with.
pub(super) async fn made_as(app: &App, record: &AgentRecord) -> Value {
    let directory = app.fleet.directory();
    let row = directory
        .named(&record.agent_id)
        .map(|member| {
            // Whether its tool's account is used up is none of the fields of this answer.
            let (families, unasked) = (Families::of(&directory), crate::quota::Rows::unasked());
            agent_row(
                member,
                &AgentRowContext {
                    routing: &crate::config::EffectiveGateway::for_app(&app),
                    directory: &directory,
                    families: &families,
                    faces: &app.faces,
                    owners: &app.mouth.owners(),
                    quota: &unasked,
                    forks: &crate::conversation_forks::Named::read(),
                    at: &crate::availability::At::of(app),
                },
            )
        })
        .unwrap_or_default();
    // Two of them the Python Host answers as it stores them: a number, 0 or 1.
    let stored = ["muted", "heartbeat_enabled"];
    let agent: serde_json::Map<String, Value> = MADE_FIELDS
        .iter()
        .map(|field| {
            let value = match row[*field].as_bool() {
                Some(truth) if stored.contains(field) => json!(i32::from(truth)),
                _ => row[*field].clone(),
            };
            ((*field).to_string(), value)
        })
        .collect();
    let mut agent = agent;
    if let Some(label) = row.get("model_label") {
        agent.insert("model_label".into(), label.clone());
    }
    agent.insert("alive".into(), json!(true));
    agent.insert("last_activity".into(), json!(record.created_at_ms));
    if record.avatar.is_none()
        && record.avatar_symbol.is_empty()
        && !record.is_janitor
        && app.config.contact_pictures
    {
        let [named, cartesia, gemini] = crate::owner::personas(&app.mouth.owners());
        let owner = clarp_kernel::personas::Owner {
            roster: &named,
            cartesia: &cartesia,
            gemini: &gemini,
        };
        if let Some(persona) = directory.personas.named(&owner, &record.persona)
            && let Some(id) = persona["id"].as_str()
            && let Ok(Some(kept)) = app.fleet.computer_job(crate::pictures::job_id(id)).await
            && kept.job.status.is_active()
        {
            agent.insert(
                "avatar_generation_status".into(),
                json!(kept.job.status.as_str()),
            );
        }
    }
    // How it sounds and is heard, as the snapshot will show it (feature voice_profile).
    if let Some(profile) =
        crate::profile::of_session(&app.mouth, &app.ears, &directory, &record.session)
    {
        agent.insert("voice_profile".into(), profile);
    }
    json!({
        "ok": true,
        "session": record.session,
        "name": record.persona,
        "agent": agent,
    })
}

pub(super) async fn create_agent(
    State(app): State<App>,
    Extension(principal): Extension<Principal>,
    headers: HeaderMap,
    body: axum::body::Bytes,
) -> Response {
    let asked = if body.is_empty() {
        json!({})
    } else {
        serde_json::from_slice(&body).unwrap_or(Value::Null)
    };
    let Some(asked) = asked.as_object() else {
        return ApiError::new(StatusCode::BAD_REQUEST, "bad json").into_response();
    };
    if let Err(why) = crate::fleet::delegations::lineage(
        &app,
        asked.get("parent").and_then(Value::as_str).unwrap_or(""),
        turn_of(&headers),
    )
    .await
    {
        return why.into_response();
    }
    let reader = crate::bound_privacy::reader_of(&app, Some(&principal), &headers).await;
    let owner = match reader {
        Ok(reader) => reader == crate::bound_privacy::Reader::Owner,
        Err(refused) => return refused.into_response(),
    };
    match make_agent_as(&app, asked, owner).await {
        Ok(made) => {
            let directory = app.fleet.directory();
            crate::process::warn_nofile_pressure_once(
                directory.members.len() + directory.janitors.len(),
            );
            Json(made).into_response()
        }
        Err((status, why)) => (status, Json(why)).into_response(),
    }
}

/// `DELETE /agents/<session>`: an agent is removed. Answered as the Python Host answers it:
/// that it is done, or that there is no such agent, in a word for the reason and in words.
pub(super) async fn remove_agent(State(app): State<App>, Path(session): Path<String>) -> Response {
    match app.fleet.remove(session.clone()).await {
        Ok(true) => Json(json!({ "ok": true })).into_response(),
        Ok(false) => {
            let why = format!("No active agent session: {session}");
            let told = json!({ "error": "agent_not_found", "message": why });
            (StatusCode::NOT_FOUND, Json(told)).into_response()
        }
        Err(why) => ApiError::from(why).into_response(),
    }
}


mod import;
pub use import::MovedPlan;
pub(crate) use import::not_to_stay;
pub(super) use import::import_agent;
