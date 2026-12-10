//! OpenCode provider probe, background cache refresh, and HTTP route handlers.

use super::*;

/// What OpenCode says of the sign-in methods a phone can complete, with its version.
/// `None`: it did not start or did not answer as expected, and nothing is remembered.
pub(super) fn probe(program: &str, home: &Path) -> Option<(String, Map<String, Value>)> {
    let version = serve::version(program);
    let serve = Serve::start(program, home).ok()?;
    let raw = serve
        .client
        .request("GET", "/provider/auth", None, 20)
        .ok()?;
    drop(serve);
    let raw = if python::truthy(&raw) { raw } else { json!({}) };
    if !raw.is_object() {
        return None;
    }
    rules::usable_methods(&raw).map(|methods| (version, methods))
}

/// Asks OpenCode again for its sign-in methods when what was remembered is old, on a task of
/// its own: the listing does not wait for it. Whether it is old is the desk's to decide, in
/// the same turn as whether a probe runs (see [`Ask::Probe`]); the question is at the desk
/// before the listing is answered.
fn refresh(app: &App, desk: &Arc<Desk>) {
    let Some(program) = program() else {
        return;
    };
    let reading = app.clone();
    let fresh = Box::new(move || {
        #[allow(clippy::cast_precision_loss)]
        let now = reading.clock.now_ms() as f64 / 1000.0;
        rules::fresh(rules::remembered(remembered(&reading).as_deref()).at, now)
    });
    let (reply, granted) = oneshot::channel();
    if desk.asks.send(Ask::Probe { fresh, reply }).is_err() {
        return;
    }
    let (app, desk) = (app.clone(), desk.clone());
    tokio::spawn(async move {
        if granted.await != Ok(true) {
            return;
        }
        let home = desk.home.clone();
        let found = tokio::task::spawn_blocking(move || probe(&program, &home))
            .await
            .ok()
            .flatten();
        if let Some((version, methods)) = found {
            #[allow(clippy::cast_precision_loss)]
            let at = app.clock.now_ms() as f64 / 1000.0;
            let kept = rules::remembered_text(&version, at, &methods);
            // Not kept means OpenCode is asked again at the next listing: said once, not fatal.
            if let Err(why) = app
                .fleet
                .set(vec![(rules::METHODS_KEY.to_string(), kept)])
                .await
            {
                app.fleet.unkept("harness provider methods", &why.0);
            }
        }
        let _ = desk.asks.send(Ask::Probed);
    });
}

fn remembered(app: &App) -> Option<String> {
    app.fleet
        .directory()
        .setting(rules::METHODS_KEY)
        .map(str::to_owned)
}

/// `GET /harness-providers?harness=`: the providers, their credentials' types, the sign-ins
/// that run.
async fn listed(
    State(app): State<App>,
    Extension(desk): Extension<Arc<Desk>>,
    Query(asked): Query<HashMap<String, String>>,
) -> Response {
    let named = json!(asked.get("harness").cloned().unwrap_or_default());
    let harness = match rules::harness_id(&named) {
        Ok(harness) => harness,
        Err(why) => return answer(refusal(&why)),
    };
    let kept = remembered(&app);
    let Some(listing) = desk
        .ask(|reply| Ask::List {
            harness,
            remembered: kept,
            reply,
        })
        .await
    else {
        return unavailable();
    };
    // Only the Host that keeps the tools asks OpenCode anything.
    if app.config.accounts == Accounts::Select {
        refresh(&app, &desk);
    }
    answer((200, listing))
}

/// `GET /harness-providers/models?harness=&provider=`: a provider's models, from the
/// catalogue alone.
async fn models(Query(asked): Query<HashMap<String, String>>) -> Response {
    let field = |name: &str| json!(asked.get(name).cloned().unwrap_or_default());
    let (harness, provider) = (field("harness"), field("provider"));
    let read = tokio::task::spawn_blocking(move || {
        rules::models(&harness, &provider, &catalogue(&crate::config::home()))
    });
    match read.await {
        Ok(Ok(listed)) => answer((200, listed)),
        Ok(Err(why)) => answer(refusal(&why)),
        Err(_) => unavailable(),
    }
}

/// `POST /harness-providers/{login,login-code,logout}`: refused on a Host that does not keep
/// this machine's tools, before anything is read.
async fn change(
    State(app): State<App>,
    Extension(desk): Extension<Arc<Desk>>,
    Asked(action): Asked<String>,
    body: Bytes,
) -> Response {
    if !matches!(action.as_str(), "login" | "login-code" | "logout") {
        return ApiError::plain(StatusCode::NOT_FOUND, "not found").into_response();
    }
    if app.config.accounts != Accounts::Select {
        return answer((409, json!({ "error": rules::NOT_KEPT })));
    }
    let asked = if body.is_empty() {
        Some(Map::new())
    } else {
        match serde_json::from_slice::<Value>(&body) {
            Ok(Value::Object(asked)) => Some(asked),
            _ => None,
        }
    };
    let Some(asked) = asked else {
        return answer((400, json!({ "error": "bad json" })));
    };
    let (kept, shelf) = (remembered(&app), app.models.clone());
    let answered = match action.as_str() {
        "login" if asked.contains_key("key") => {
            desk.ask(|reply| Ask::Save {
                asked,
                remembered: kept,
                shelf,
                reply,
            })
            .await
        }
        "login" => {
            let now_ms = app.clock.now_ms();
            desk.ask(|reply| Ask::Start {
                asked,
                remembered: kept,
                now_ms,
                shelf,
                reply,
            })
            .await
        }
        "logout" => {
            desk.ask(|reply| Ask::Logout {
                asked,
                remembered: kept,
                shelf,
                reply,
            })
            .await
        }
        _ => {
            let field = |name: &str| asked.get(name).unwrap_or(&Value::Null);
            match rules::code(field("harness"), field("provider"), field("code")) {
                Err(why) => Some(refusal(&why)),
                Ok((provider, code)) => {
                    desk.ask(|reply| Ask::Code {
                        provider,
                        code,
                        reply,
                    })
                    .await
                }
            }
        }
    };
    answered.map_or_else(unavailable, answer)
}

pub fn routes() -> Router<App> {
    // How long a sign-in in a browser may take. CLARP_SIGN_IN_TIMEOUT_MS shortens it for a
    // test that waits for one to be given up; the reference's ten minutes otherwise.
    let timeout = std::env::var("CLARP_SIGN_IN_TIMEOUT_MS")
        .ok()
        .and_then(|ms| ms.parse().ok())
        .map_or_else(
            || Duration::from_secs(u64::try_from(rules::LOGIN_TIMEOUT_SECONDS).unwrap_or(600)),
            Duration::from_millis,
        );
    let desk = Desk::new(crate::config::home(), timeout);
    Router::new()
        .route("/harness-providers", get(listed))
        .route("/harness-providers/models", get(models))
        .route("/harness-providers/{action}", post(change))
        .layer(Extension(desk))
}

