use super::*;

async fn of_the_host(
    State(app): State<App>,
    Query(query): Query<HashMap<String, String>>,
    headers: HeaderMap,
    socket: Socket,
) -> Response {
    // A Host without a token is open to whoever is on its machine, and nobody there has
    // said who they are: no shell is opened for that.
    if app.config.auth_token.is_empty() {
        let why = "Server terminal requires authenticated full-device access";
        return ApiError::new(StatusCode::UNAUTHORIZED, why).into_response();
    }
    if !socket.asked() {
        return line::refused(StatusCode::UPGRADE_REQUIRED, NO_SOCKET);
    }
    let reconnect = reconnect_token(&query, &headers);
    if let Some(ref token) = reconnect {
        let key = ("server-home".to_string(), token.clone());
        if let Some(existing) = app.terminals.lookup(&key) {
            return socket
                .with_heartbeat(HEARTBEAT)
                .open(move |line| reattach(line, existing));
        }
    }
    let named = std::env::var("SHELL").ok();
    let shell = named
        .filter(|shell| !shell.is_empty())
        .unwrap_or_else(|| USUAL_SHELL.to_string());
    if !runnable(&shell) {
        let why = "server shell unavailable";
        return line::refused(StatusCode::INTERNAL_SERVER_ERROR, why);
    }
    let program = Program {
        called: "server-home".to_string(),
        argv: vec![shell, "-l".to_string()],
        cwd: crate::config::home(),
        env_remove: Vec::new(),
        env: Vec::new(),
        _agent: None,
    };
    if let Some(token) = reconnect {
        let registry = app.terminals.clone();
        let key = ("server-home".to_string(), token);
        return socket
            .with_heartbeat(HEARTBEAT)
            .open(move |line| serve_resumable(registry, key, line, program));
    }
    socket
        .with_heartbeat(HEARTBEAT)
        .open(move |line| serve(line, program))
}

/// What an agent's tool is started as in a terminal: its program on this machine, and
/// what the Python Host starts that tool with. `Err`: the tool has no terminal (501), in
/// that Host's words, or is not on this machine (500).
pub(super) fn command_of(tool: &str, tool_session: &str) -> Result<Vec<String>, (StatusCode, String)> {
    let started_with = clarp_kernel::socket::terminal_of(tool, tool_session)
        .map_err(|none| (StatusCode::NOT_IMPLEMENTED, none))?;
    // A tool this Host does not run has no terminal here, whatever it has elsewhere.
    let Some(program) = clarp_backend::program(tool) else {
        let none = format!("no interactive terminal for the {tool} backend");
        return Err((StatusCode::NOT_IMPLEMENTED, none));
    };
    if !runnable(&program) {
        let none = format!("{program} not on PATH");
        return Err((StatusCode::INTERNAL_SERVER_ERROR, none));
    }
    Ok(std::iter::once(program).chain(started_with).collect())
}

/// Rejects leading, duplicate, or interior slashes in `/terminal/{*named}` so the route
/// handler always resolves the exact same path segment that `bound_privacy::guard` inspects.
pub(crate) fn terminal_session_param(named: &str) -> Option<&str> {
    if named.starts_with('/') || named.contains("//") {
        return None;
    }
    let session = named.trim_end_matches('/');
    (!session.is_empty() && !session.contains('/')).then_some(session)
}

/// `GET /terminal/<session>`: the agent's own tool in a terminal, taken up on the
/// conversation the agent has with it.
async fn of_an_agent(
    State(app): State<App>,
    Named(named): Named<String>,
    Query(query): Query<HashMap<String, String>>,
    headers: HeaderMap,
    socket: Socket,
) -> Response {
    if !socket.asked() {
        return line::refused(StatusCode::UPGRADE_REQUIRED, NO_SOCKET);
    }
    let Some(session) = terminal_session_param(&named) else {
        return line::refused(StatusCode::NOT_FOUND, "no such agent");
    };
    let Some(member) = app.anyone(session) else {
        return line::refused(StatusCode::NOT_FOUND, "no such agent");
    };
    if member.record.is_janitor {
        return line::refused(StatusCode::FORBIDDEN, LOOKED_AT_ONLY);
    }
    let reconnect = reconnect_token(&query, &headers);
    let scope = format!("agent:{}", member.record.agent_id);
    if let Some(ref token) = reconnect {
        let key = (scope.clone(), token.clone());
        if let Some(existing) = app.terminals.lookup(&key) {
            return socket
                .with_heartbeat(HEARTBEAT)
                .open(move |line| reattach(line, existing));
        }
    }
    let tool = member.record.backend.as_str();
    let facts = match member.agent.terminal_facts().await {
        Ok(facts) => facts,
        Err(why) if why.1.is_some() => return crate::edge::ApiError::from(why).into_response(),
        Err(_) => {
            return line::refused(StatusCode::SERVICE_UNAVAILABLE, "the agent cannot be asked");
        }
    };
    let mut argv = match command_of(tool, facts.tool_session.as_deref().unwrap_or("")) {
        Ok(argv) => argv,
        Err((status, none)) => return line::refused(status, &none),
    };
    let mut env = facts.env;
    let mut env_remove = Vec::new();
    // An agent bound to a model provider of its own is spoken to by hand in its own home and
    // on its provider, as its turns are, or not at all.
    let binding = member.record.binding();
    if let Err(why) = crate::fleet::admitted(&binding) {
        return line::refused(StatusCode::CONFLICT, &why);
    }
    match &binding {
        Ok(Some(crate::fleet::AgentBinding::Codex(own))) => {
            let provider = serde_json::Value::String(own.provider.clone());
            argv.splice(
                1..1,
                ["-c".to_string(), format!("model_provider={provider}")],
            );
            env.push((
                clarp_backend::codex::CODEX_HOME.to_string(),
                own.home.display().to_string(),
            ));
        }
        Ok(Some(crate::fleet::AgentBinding::Agy(own))) => {
            let over_ssh = std::env::var_os("SSH_CONNECTION").is_some();
            let given = match own.child_env(None, over_ssh) {
                Ok(given) => given,
                Err(why) => return line::refused(StatusCode::CONFLICT, &why),
            };
            argv.splice(1..1, given.args);
            env_remove = given.removed;
            for (k, v) in given.set {
                env.push((k.to_string(), v));
            }
        }
        Ok(None) | Err(_) => {}
    }
    // Where the agent works, when that is still there: else the home, as for the Host's
    // own terminal.
    let cwd = if facts.cwd.is_dir() {
        facts.cwd
    } else {
        crate::config::home()
    };
    let lease = match member.agent.open_terminal().await {
        Ok(lease) => lease,
        Err(why) if matches!(why.1, Some(clarp_kernel::agent::Refusal::AtWork)) => {
            return turn_running();
        }
        Err(why) => return ApiError::from(why).into_response(),
    };
    // With the terminal open no turn of the agent's starts; an idle lane leaves first, so the
    // tool here is the conversation's one writer (issue 761). A lane that runs work of its own
    // (a goal's turn the tool started by itself) stays, and the terminal is refused as during
    // any turn (issue #770): the lease goes, and what waited for it goes on.
    let (run_dir, agent_id) = (facts.run_dir, member.record.agent_id.clone());
    let made_way =
        tokio::task::spawn_blocking(move || crate::lane::make_way_if_idle(&run_dir, &agent_id))
            .await
            .unwrap_or(false);
    if !made_way {
        drop(lease);
        return turn_running();
    }
    let program = Program {
        called: session.to_string(),
        argv,
        cwd,
        env_remove,
        env,
        _agent: Some(lease),
    };
    if let Some(token) = reconnect {
        let registry = app.terminals.clone();
        let key = (scope, token);
        return socket
            .with_heartbeat(HEARTBEAT)
            .open(move |line| serve_resumable(registry, key, line, program));
    }
    socket
        .with_heartbeat(HEARTBEAT)
        .open(move |line| serve(line, program))
}

pub fn routes() -> Router<App> {
    Router::new()
        .route("/server-terminal", get(of_the_host))
        .route("/terminal/{*named}", get(of_an_agent))
}

