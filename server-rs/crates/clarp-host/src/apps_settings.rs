use super::*;

/// Whether the owner has the use of tools explained. Where nobody chose it is off on this
/// Host, where the Python Host has it on: a Host that explains asks a model about whatever
/// no template fits and nothing was learned of, on its owner's account, and that is the
/// owner's to turn on. With it off an app shows the tool's own command on the row.
fn explained(app: &App) -> bool {
    let directory = app.fleet.directory();
    let kept = directory
        .setting(EXPLAINED_KEY)
        .map(|kept| kept.trim().to_lowercase());
    kept.is_some_and(|kept| ["1", "true", "yes", "on"].contains(&kept.as_str()))
}

/// Whether the use of a tool is explained in plain words, and for which reader
/// (`docs/live-items.md`, section 6).
pub(crate) fn explanations_told(app: &App) -> Value {
    let directory = app.fleet.directory();
    let kept = directory.setting(DETAIL_LEVEL_KEY);
    let level = kept
        .and_then(|level| level.trim().parse::<i64>().ok())
        .map_or(DETAIL_LEVEL, |level| level.clamp(0, 4));
    json!({ "enabled": explained(app), "detail_level": level })
}

async fn explanations(State(app): State<App>) -> Json<Value> {
    Json(explanations_told(&app))
}

/// `POST /tool-explanations/settings`: a change of a part of it. The rules and the words a
/// change is refused in are the Python Host's.
async fn set_explanations(
    State(app): State<App>,
    body: axum::body::Bytes,
) -> Result<Json<Value>, ApiError> {
    let Ok(Value::Object(changes)) = serde_json::from_slice::<Value>(&body) else {
        return Err(bad("object required"));
    };
    let mut kept = Vec::new();
    match changes.get("enabled") {
        None => {}
        Some(Value::Bool(on)) => kept.push((EXPLAINED_KEY.to_string(), on.to_string())),
        Some(_) => return Err(bad("enabled must be true or false")),
    }
    if let Some(level) = changes.get("detail_level") {
        // A whole number from 0 to 4, and nothing that only reads like one.
        let whole = level.as_i64().filter(|level| (0..=4).contains(level));
        let Some(level) = whole else {
            return Err(bad("detail_level must be an integer from 0 to 4"));
        };
        kept.push((DETAIL_LEVEL_KEY.to_string(), level.to_string()));
    }
    if !kept.is_empty() {
        app.fleet.set(kept).await?;
    }
    Ok(Json(explanations_told(&app)))
}

/// How many of the things an app asks about in one request are answered for.
const EXPLAINED_AT_ONCE: usize = 8;

/// `POST /tool-explanations`: an app asks for the use of tools to be explained in plain
/// words. Where its owner has explaining off nobody is asked, as on the Python Host: each
/// thing that was asked about, the first eight, is answered as `disabled`, and no model is
/// named; an app then shows the tool's own command. Where it is on, the desk answers
/// ([`crate::explain`]).
async fn explain(State(app): State<App>, body: axum::body::Bytes) -> Result<Json<Value>, ApiError> {
    // Nothing at all is an empty object, as on the Python Host.
    let asked = match serde_json::from_slice::<Value>(&body) {
        _ if body.is_empty() => json!({}),
        Ok(asked @ Value::Object(_)) => asked,
        _ => return Err(bad("object required")),
    };
    if explained(&app) {
        let desk = app.explain.clone();
        return Ok(Json(desk.asked(&app, &asked).await?));
    }
    let directory = app.fleet.directory();
    let session = asked["session"].as_str();
    if !session.is_some_and(|session| directory.named(session).is_some()) {
        return Err(ApiError::new(StatusCode::NOT_FOUND, "agent not found"));
    }
    let items = asked["items"].as_array().map_or(&[][..], Vec::as_slice);
    let first = items.iter().take(EXPLAINED_AT_ONCE);
    let answered: Vec<Value> = first
        .filter(|item| item.is_object())
        .map(|item| json!({ "id": item["id"], "status": "disabled" }))
        .collect();
    Ok(Json(json!({
        "detail_level": asked["detail_level"],
        "model": "",
        "items": answered,
    })))
}

/// What of the explaining an app asks to be told about: over how long, in hours or days.
#[derive(serde::Deserialize)]
struct Explained {
    window: Option<String>,
    bucket: Option<String>,
}

/// `GET /tool-explanations/stats`: how the explaining went: how many answers came from
/// each tier, hour by hour or day by day, and what was learned.
async fn explained_how(
    State(app): State<App>,
    axum::extract::Query(asked): axum::extract::Query<Explained>,
) -> Result<Json<Value>, ApiError> {
    let window = asked.window.filter(|window| !window.is_empty());
    let bucket = asked.bucket.filter(|bucket| !bucket.is_empty());
    let (window, bucket) = (
        window.as_deref().unwrap_or("24h"),
        bucket.as_deref().unwrap_or("hour"),
    );
    Ok(Json(app.explain.stats(&app, window, bucket).await?))
}

/// Whether agents are told how they speak, as an app is told it.
fn personalities_told(app: &App) -> Value {
    let directory = app.fleet.directory();
    let enabled = crate::telling::personalities(directory.setting(told::PERSONALITIES_KEY));
    json!({ "enabled": enabled })
}

/// `GET /personalities/settings`: whether an agent's tool is told how the agent speaks, or
/// its name alone.
async fn personalities(State(app): State<App>) -> Json<Value> {
    Json(json!({ "settings": personalities_told(&app) }))
}

/// `POST /personalities/settings` with `{enabled}`: turns it on or off, for every agent's
/// next turn. Anything that counts as true in Python turns it on, as there.
async fn set_personalities(
    State(app): State<App>,
    body: axum::body::Bytes,
) -> Result<Json<Value>, ApiError> {
    let given = if body.is_empty() {
        json!({})
    } else {
        serde_json::from_slice::<Value>(&body).unwrap_or(Value::Null)
    };
    let Value::Object(changes) = given else {
        return Err(ApiError::new(StatusCode::BAD_REQUEST, "bad json"));
    };
    if let Some(enabled) = changes.get("enabled") {
        let kept = if clarp_kernel::live::truthy(enabled) {
            "1"
        } else {
            "0"
        };
        let kept = vec![(told::PERSONALITIES_KEY.to_string(), kept.to_string())];
        app.fleet.set(kept).await?;
    }
    Ok(Json(
        json!({ "ok": true, "settings": personalities_told(&app) }),
    ))
}

/// How the owner has set the herald.
fn herald_kept(app: &App) -> clarp_kernel::herald::Settings {
    use clarp_kernel::herald::{BYPASS_KEY, DISABLED_KEY, SHORT_KEY, Settings};
    let directory = app.fleet.directory();
    Settings::stored(
        directory.setting(DISABLED_KEY),
        directory.setting(SHORT_KEY),
        directory.setting(BYPASS_KEY),
    )
}

/// `GET /herald/settings`: whether an agent whose user is with another raises its hand
/// before it is heard, and how short a reply is that is said at once.
async fn herald(State(app): State<App>) -> Json<Value> {
    Json(herald_kept(&app).screen())
}

/// `POST /herald/settings` with `{disabled?, speak_if_short_chars?,
/// short_reply_bypass_enabled?}`: a change of it, for the next clip. The rules and the
/// words a change is refused in are the Python Host's.
async fn set_herald(
    State(app): State<App>,
    body: axum::body::Bytes,
) -> Result<Json<Value>, ApiError> {
    let given = serde_json::from_slice::<Value>(&body).unwrap_or(Value::Null);
    if !given.is_object() {
        return Err(ApiError::new(StatusCode::BAD_REQUEST, "bad json"));
    }
    let changed = herald_kept(&app).changed(&given);
    let changed = changed.map_err(|why| ApiError::new(StatusCode::BAD_REQUEST, why))?;
    // Only what was named is written, as there: a setting nobody touched keeps following
    // what it is when nothing is kept.
    let named = |key: &str| given.get(key).is_some();
    let kept = changed.kept().into_iter().filter(|(key, _)| {
        use clarp_kernel::herald::{BYPASS_KEY, DISABLED_KEY, SHORT_KEY};
        (key == DISABLED_KEY && named("disabled"))
            || (key == SHORT_KEY && named("speak_if_short_chars"))
            || (key == BYPASS_KEY && named("short_reply_bypass_enabled"))
    });
    let kept: Vec<(String, String)> = kept.collect();
    if !kept.is_empty() {
        app.fleet.set(kept).await?;
    }
    Ok(Json(
        json!({ "ok": true, "settings": herald_kept(&app).told() }),
    ))
}

/// How human voices sound on this Host, as the owner's settings keep it.
fn humanness_kept(app: &App) -> Humanness {
    let directory = app.fleet.directory();
    Humanness::stored(
        directory.setting(told::HUMANNESS_KEY),
        directory.setting(told::HUMANNESS_OF_AGENTS_KEY),
    )
}

/// `GET /voice-humanness`: how human spoken answers sound, from 0 to 10: the Host's level
/// and the levels single agents have of their own.
async fn humanness(State(app): State<App>) -> Json<Value> {
    Json(humanness_kept(&app).told())
}

/// `POST /voice-humanness` with `{default?, agents?: {name: level or nothing}}`: a change
/// of it, for every spoken turn that starts afterwards. The rules and the words a change
/// is refused in are the Python Host's.
async fn set_humanness(
    State(app): State<App>,
    body: axum::body::Bytes,
) -> Result<Json<Value>, ApiError> {
    // No body is an empty change; what is no JSON is refused as what is no object.
    let given = if body.is_empty() {
        json!({})
    } else {
        serde_json::from_slice::<Value>(&body).unwrap_or(Value::Null)
    };
    let after = humanness_kept(&app)
        .changed(&given)
        .map_err(|why| ApiError::new(StatusCode::BAD_REQUEST, why))?;
    let (usual, of_agents) = after.kept();
    let kept = vec![
        (told::HUMANNESS_KEY.to_string(), usual),
        (told::HUMANNESS_OF_AGENTS_KEY.to_string(), of_agents),
    ];
    app.fleet.set(kept).await?;
    Ok(Json(humanness_kept(&app).told()))
}

/// `GET /dirs?path=`: the directories a path that is being typed can go on with, for the
/// field an app has for where an agent works.
async fn dirs(Query(query): Query<HashMap<String, String>>) -> Json<Value> {
    let asked = query.get("path").cloned().unwrap_or_default();
    let looked = move || crate::config::directories(&asked, &crate::config::home());
    let (base, matches) = tokio::task::spawn_blocking(looked)
        .await
        .unwrap_or_default();
    Json(json!({ "base": base, "matches": matches }))
}

const AUTOMATION_SPECIAL_TREATMENT_KEY: &str = "automation.special_treatment";

fn automation_special_treatment(app: &App) -> bool {
    let directory = app.fleet.directory();
    directory
        .setting(AUTOMATION_SPECIAL_TREATMENT_KEY)
        .map(|kept| kept.trim().to_lowercase())
        .is_some_and(|kept| ["1", "true", "yes", "on"].contains(&kept.as_str()))
}

async fn automation_settings(State(app): State<App>) -> Json<Value> {
    Json(json!({ "special_treatment": automation_special_treatment(&app) }))
}

async fn set_automation_settings(
    State(app): State<App>,
    body: axum::body::Bytes,
) -> Result<Json<Value>, ApiError> {
    let given = if body.is_empty() {
        json!({})
    } else {
        serde_json::from_slice::<Value>(&body).unwrap_or(Value::Null)
    };
    let Value::Object(changes) = given else {
        return Err(ApiError::new(StatusCode::BAD_REQUEST, "bad json"));
    };
    if let Some(enabled) = changes.get("special_treatment") {
        let kept = if clarp_kernel::live::truthy(enabled) {
            "1"
        } else {
            "0"
        };
        app.fleet
            .set(vec![(
                AUTOMATION_SPECIAL_TREATMENT_KEY.to_string(),
                kept.to_string(),
            )])
            .await?;
    }
    Ok(Json(json!({
        "ok": true,
        "special_treatment": automation_special_treatment(&app),
    })))
}

async fn remote_post(
    State(app): State<App>,
    body: axum::body::Bytes,
) -> Result<Json<Value>, ApiError> {
    let now = app.clock.now_ms();
    let event = clarp_kernel::remote_action::post(&body, now, || ids::secret(12))
        .map_err(|why| bad(&why))?;
    let receipt = clarp_kernel::remote_action::receipt(&event);
    app.hub.ephemeral(event, now);
    Ok(Json(receipt))
}

async fn remote_get(
    State(app): State<App>,
    axum::extract::RawQuery(query): axum::extract::RawQuery,
) -> Result<impl axum::response::IntoResponse, ApiError> {
    let now = app.clock.now_ms();
    let event = clarp_kernel::remote_action::get(query.as_deref().unwrap_or_default(), now)
        .map_err(|why| bad(&why))?;
    app.hub.ephemeral(event, now);
    Ok((
        [(axum::http::header::CONTENT_TYPE, "text/html")],
        clarp_kernel::remote_action::PAGE,
    ))
}

pub fn routes() -> Router<App> {
    Router::new()
        .route("/status", get(status))
        .route("/focus", post(focus))
        .route("/application-activity", post(activity))
        .route("/upload", post(upload))
        .route("/clog", post(crate::diagnostics::clog))
        .route("/client-log", get(crate::client_events::read))
        .route("/crash", post(app_diagnostics))
        .route(
            "/automation-settings",
            get(automation_settings).post(set_automation_settings),
        )
        .route("/dirs", get(dirs))
        .route(
            "/personalities/settings",
            get(personalities).post(set_personalities),
        )
        .route(
            "/text-turn-ack/settings",
            get(crate::text_turn_ack::get).post(crate::text_turn_ack::set),
        )
        .route("/voice-humanness", get(humanness).post(set_humanness))
        .route("/herald/settings", get(herald).post(set_herald))
        .route(
            "/tool-explanations/settings",
            get(explanations).post(set_explanations),
        )
        .route("/tool-explanations", post(explain))
        .route("/tool-explanations/stats", get(explained_how))
        .route("/remote-action", get(remote_get).post(remote_post))
        .merge(crate::controller_actions::routes())
}
