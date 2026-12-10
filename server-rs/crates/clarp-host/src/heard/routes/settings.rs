use super::*;

/// The engines of the contract's providers as an app lists them, each with whether it can
/// be used on this Host.
fn cloud_models(ears: &Ears) -> Vec<Value> {
    let mut rows = Vec::new();
    for provider in &PROVIDERS {
        let available = ears.has(provider.id);
        for model in provider.models {
            rows.push(json!({
                "id": model.id, "name": model.name, "provider": provider.id,
                "model": model.model, "weight": "cloud", "available": available,
                "credential": provider.credential, "turn_detection": provider.turn_detection,
                "biasing": model.biasing,
                // Whether it can be handed an agent's set of languages ("no,en").
                "accepts_language_set": languages::SET_PROVIDERS.contains(&provider.id),
                "budget": { "unit": "terms", "capacity": model.capacity,
                            "max_term_chars": model.max_term_chars },
            }));
        }
    }
    rows
}

/// The engines and the language of the agent a clip is for: the agent its user is looking
/// at. Its own engines, in the order they are tried (none: it is heard like every agent),
/// and its own language, else the Host's: what the owner set from an app, else what the
/// Host was started with.
pub(super) fn spoken_to(
    directory: &Directory,
    looked_at: Option<&Arc<crate::fleet::Member>>,
    started_with: &str,
) -> (Vec<String>, String) {
    let who = looked_at.map(|member| Who {
        agent_id: &member.record.agent_id,
        name: &member.record.persona,
        persona: &member.record.persona,
        session: &member.record.session,
    });
    let engines = languages::stored(directory.setting(languages::AGENT_ENGINES_KEY));
    let own = who.and_then(|who| languages::of_agent(&engines, who));
    let spoken = languages::languages(directory.setting(languages::AGENT_LANGUAGES_KEY));
    let language = match who.and_then(|who| languages::of_agent(&spoken, who)) {
        Some(own) => own.to_string(),
        None => languages::selected(directory.setting(languages::LANGUAGE_KEY), started_with),
    };
    (own.map(languages::engines).unwrap_or_default(), language)
}

/// A map of single agents as an app is told it: each name with its text.
fn told_map(entries: Vec<(String, String)>) -> Value {
    let fields = entries.into_iter();
    Value::Object(
        fields
            .map(|(name, text)| (name, Value::String(text)))
            .collect(),
    )
}

/// `GET /transcription-capabilities`: which engines an app may ask for by name, and which
/// one hears a clip nobody named one for.
pub(super) async fn capabilities(State(app): State<App>) -> Result<Json<Value>, ApiError> {
    let ears = &app.ears;
    let mut models = ears.inventory.models();
    let registered: Vec<_> = models
        .iter()
        .filter_map(|r| r["id"].as_str().map(str::to_owned))
        .collect();
    if let (Some(id), Some((_, model))) = (ears.own_id(), &ears.own)
        && !registered.contains(&id)
    {
        models.insert(
            0,
            json!({
                "id": id, "name": heard::label(model), "provider": OWN_PROVIDER, "model": model,
                "weight": heard::weight(model),
            }),
        );
    }
    let usable = |row: &Value| row["available"] == true;
    models.extend(cloud_models(ears).into_iter().filter(usable));
    Ok(Json(json!({
        "available": !models.is_empty(),
        "default_model": ears.own_id().unwrap_or_default(),
        "engine": ears.default_engine(&app.fleet.directory()),
        "turn_taking": turn_taking(&app.fleet.directory()),
        "models": models,
        "catalog": install::catalog(&app.fleet, heard::inventory::catalog(&registered)).await?,
        "adapters": [],
    })))
}

/// How the end of a turn of speech is found, as the owner set it: on the phone (`native`),
/// unless he chose that the engine finds it on a stream (`provider`).
fn turn_taking(directory: &Directory) -> &'static str {
    match directory.setting(TURN_TAKING_KEY) {
        Some("provider") => "provider",
        _ => "native",
    }
}

/// Whether the engine that is chosen is one that finds the ends of turns itself, and
/// whether this Host can use it.
fn finds_turns(ears: &Ears, engine: &str) -> (bool, bool) {
    let chosen = heard::cloud_model(engine);
    let finds = chosen.is_some_and(|(provider, _)| provider.turn_detection == "own");
    let usable = chosen.is_some_and(|(provider, _)| ears.has(provider.id));
    (finds, finds && usable)
}

/// `GET /transcription-providers`: what the settings of speech in are on this Host, and
/// what could be chosen. Where a turn of speech ends is found on the phone itself, unless
/// the engine that hears finds it on a stream (`listening.rs`).
pub(super) async fn providers(State(app): State<App>) -> Json<Value> {
    Json(status(&app))
}

/// How long a recording is before it would go to a stronger engine, as it is kept: thirty
/// seconds unless the owner set another.
pub(in crate::heard) fn long_form_threshold(directory: &Directory) -> i64 {
    let kept = directory.setting(LONG_FORM_THRESHOLD_KEY);
    kept.and_then(|s| clarp_kernel::python::int(s.trim()))
        .unwrap_or(30)
        .clamp(1, 3600) as i64
}

pub(super) async fn vocabulary_budgets(State(app): State<App>) -> Json<Value> {
    let directory = app.fleet.directory();
    Json(json!({
        "budgets": *clarp_kernel::vocabulary::BUDGETS,
        "engine": app.ears.default_engine(&directory),
        "models": cloud_models(&app.ears),
    }))
}

/// The settings of speech in, as an app's screen draws them.
fn status(app: &App) -> Value {
    let ears = &app.ears;
    let directory = app.fleet.directory();
    let models = cloud_models(ears);
    let listed: Vec<Value> = PROVIDERS
        .iter()
        .map(|provider| {
            json!({
                "id": provider.id, "name": provider.name, "kind": "cloud",
                "credential": provider.credential, "turn_detection": provider.turn_detection,
                "available": ears.has(provider.id),
            })
        })
        .collect();
    let engine = ears.default_engine(&directory);
    let call = call::policy(app, &directory);
    let (finds, usable) = finds_turns(ears, &engine);
    json!({
        "engine": engine,
        "language": languages::selected(directory.setting(languages::LANGUAGE_KEY), &ears.language),
        "agent_languages": told_map(languages::languages(directory.setting(languages::AGENT_LANGUAGES_KEY))),
        "agent_engines": told_map(languages::stored(directory.setting(languages::AGENT_ENGINES_KEY))),
        "call_languages": call.language,
        "call_engines": call.engines.join(","),
        "call_policy_error": call.error,
        "turn_taking": turn_taking(&directory),
        "retain_audio": crate::vocabulary::audio::enabled(&directory),
        "long_form_model":directory.setting(LONG_FORM_MODEL_KEY).unwrap_or("").trim(),
        "long_form_threshold_sec": long_form_threshold(&directory),
        "long_form_threshold_range": { "min": 1, "max": 3600 },
        "stream_path": "/stt/stream",
        "provider_turn_taking_available": usable,
        "turn_taking_options": [
            { "id": "native", "name": "Native (on-device VAD + Smart Turn)", "available": true },
            { "id": "provider", "name": "Provider-owned end of turn", "available": finds },
        ],
        "providers": listed,
        "models": models,
    })
}

/// `POST /transcription-providers`: the owner changes the settings of speech in from an
/// app. Only what a save names is changed. The rules, their order and the words a change
/// is refused in are the Python Host's (`stt_providers.update_settings`); what that Host
/// can be set to and this one has not built is refused, and says so.
pub(in crate::heard) async fn set_providers(
    State(app): State<App>,
    body: axum::body::Bytes,
) -> Result<Json<Value>, ApiError> {
    let bad = |why: &str| ApiError::new(StatusCode::BAD_REQUEST, why);
    // No body at all is an empty save.
    let data = match body.is_empty() {
        true => serde_json::Map::new(),
        false => match serde_json::from_slice::<Value>(&body) {
            Ok(Value::Object(data)) => data,
            _ => return Err(bad("bad json")),
        },
    };
    let named = |key: &str| data.get(key).filter(|value| !value.is_null());
    let texts = ["engine", "turn_taking"].map(|key| data.get(key));
    if texts.iter().flatten().any(|value| !value.is_string()) {
        return Err(bad("engine and turn_taking must be strings"));
    }
    let _save = app.ears.settings_lock.lock().await;
    let directory = app.fleet.directory();
    let mut settings: Vec<(String, String)> = Vec::new();
    // An engine the contract lists is one that can be named, whether this Host can use it
    // or not; a name with a colon that the contract does not list is a model of the
    // Host's own kind, which nobody checks here.
    let unknown = |engine: &str| {
        heard::cloud_model(engine).is_none() && (heard::is_cloud(engine) || !engine.contains(':'))
    };
    let engine = data.get("engine").and_then(Value::as_str).map(|engine| {
        let engine = engine.trim();
        if engine.is_empty() { "local" } else { engine }.to_string()
    });
    if let Some(engine) = &engine {
        if engine != "local" && unknown(engine) {
            return Err(bad(&format!("unknown transcription engine: {engine}")));
        }
        settings.push((ENGINE_KEY.to_string(), engine.clone()));
    }
    let strategy = data
        .get("turn_taking")
        .and_then(Value::as_str)
        .map(|strategy| {
            let strategy = strategy.trim();
            if strategy.is_empty() {
                "native"
            } else {
                strategy
            }
            .to_string()
        });
    if let Some(strategy) = &strategy
        && !matches!(strategy.as_str(), "native" | "provider")
    {
        return Err(bad(&format!("unknown turn-taking strategy: {strategy}")));
    }
    match named("retain_audio") {
        Some(Value::Bool(value)) => {
            settings.push(("transcription.retain_audio".into(), value.to_string()))
        }
        None => {}
        Some(_) => return Err(bad("retain_audio must be boolean")),
    }
    match named("long_form_model") {
        None => {}
        Some(Value::String(model)) => {
            let model = model.trim();
            if !model.is_empty() && unknown(model) {
                return Err(bad(&format!("unknown transcription engine: {model}")));
            }
            settings.push((LONG_FORM_MODEL_KEY.to_string(), model.to_string()));
        }
        Some(_) => return Err(bad("long_form_model must be a string")),
    }
    match named("long_form_threshold_sec") {
        None => {}
        Some(Value::Number(seconds)) if seconds.is_i64() || seconds.is_u64() => {
            let Some(seconds) = seconds
                .as_i64()
                .filter(|seconds| (1..=3600).contains(seconds))
            else {
                return Err(bad("long_form_threshold_sec must be between 1 and 3600"));
            };
            settings.push((LONG_FORM_THRESHOLD_KEY.to_string(), seconds.to_string()));
        }
        Some(_) => return Err(bad("long_form_threshold_sec must be an integer")),
    }
    if let Some(language) = named("language") {
        let language = languages::code(language).map_err(bad)?;
        settings.push((languages::LANGUAGE_KEY.to_string(), language));
    }
    let ids_for = |key: &str| {
        languages::ids_for(
            directory.members.iter().map(|member| {
                let row = &member.record;
                Who {
                    agent_id: &row.agent_id,
                    persona: &row.persona,
                    session: &row.session,
                    ..Who::default()
                }
            }),
            key,
        )
    };
    if let Some(change) = named("agent_engines") {
        let known = |engine: &str| heard::cloud_model(engine).is_some();
        let kept = directory.setting(languages::AGENT_ENGINES_KEY);
        let changed = languages::engines_changed_for(kept, change, &known, ids_for)
            .map_err(|why| bad(&why))?;
        settings.push((languages::AGENT_ENGINES_KEY.to_string(), changed));
    }
    if let Some(change) = named("agent_languages") {
        let kept = directory.setting(languages::AGENT_LANGUAGES_KEY);
        let changed =
            languages::languages_changed_for(kept, change, ids_for).map_err(|why| bad(&why))?;
        settings.push((languages::AGENT_LANGUAGES_KEY.to_string(), changed));
    }
    // The engine and how a turn's end is found are looked at together, each as this save
    // names it or else as it is kept: the engine finds the ends of turns only where it is
    // one that can.
    let now = engine.unwrap_or_else(|| app.ears.default_engine(&directory));
    let found_how = strategy.as_deref().unwrap_or(turn_taking(&directory));
    if found_how == "provider" && !finds_turns(&app.ears, &now).0 {
        return Err(bad(
            "provider-owned turn taking needs an engine that detects turns",
        ));
    }
    if let Some(strategy) = strategy {
        settings.push((TURN_TAKING_KEY.to_string(), strategy));
    }
    let call = call::policy(&app, &directory);
    let (lang, models) = call
        .change(named("call_languages"), named("call_engines"), &now)
        .map_err(|why| bad(&why))?;
    for (key, value) in [
        (clarp_kernel::call_transcription::LANGUAGES, lang),
        (clarp_kernel::call_transcription::ENGINES, models),
    ] {
        if let Some(v) = value {
            settings.push((key.into(), v));
        }
    }
    app.fleet.set(settings).await?;
    // Every agent's hearing may have changed: open apps re-read the agents.
    app.hub
        .publish(crate::profile::changed_for_all(), app.clock.now_ms());
    let mut told = status(&app);
    told["ok"] = json!(true);
    Ok(Json(told))
}

