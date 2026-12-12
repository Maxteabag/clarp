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
    let gemini_available = ears.has_gemini();
    for model in &heard::GEMINI_TRANSCRIBE_MODELS {
        rows.push(json!({
            "id": model.id, "name": model.name, "provider": "google",
            "model": model.model, "weight": "cloud", "available": gemini_available,
            "credential": "GEMINI_API_KEY", "turn_detection": "native",
            "biasing": model.biasing,
            "accepts_language_set": true,
            "budget": { "unit": "terms", "capacity": model.capacity,
                        "max_term_chars": model.max_term_chars },
        }));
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

/// `GET /transcription-capabilities`: which engines an app may ask for by name, and which
/// one hears a clip nobody named one for.
pub(in crate::heard) async fn capabilities_value(app: &App) -> Result<Value, ApiError> {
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
    let directory = app.fleet.directory();
    let catalog = install::catalog(&app.fleet, heard::inventory::catalog(&registered)).await?;
    let mut caps = clarp_heard::build_capabilities_wire(
        &ears.own_id().unwrap_or_default(),
        &ears.default_engine(&directory),
        turn_taking(&directory),
        models,
        json!(catalog),
    );
    let live_supported = ears.has_gemini();
    let live_enabled = ears.live_streaming_enabled(&directory);
    caps["live_streaming_supported"] = json!(live_supported);
    caps["live_streaming_engine"] = if live_supported {
        json!(GEMINI_TRANSCRIBE_LIVE)
    } else {
        Value::Null
    };
    caps["live_streaming_enabled"] = json!(live_enabled);
    caps["live_streaming_path"] = json!(LIVE_STREAMING_PATH);
    upload::project(app, &directory, &mut caps);
    Ok(caps)
}

/// How the end of a turn of speech is found, as the owner set it: on the phone (`native`),
/// unless he chose that the engine finds it on a stream (`provider`).
fn turn_taking(directory: &Directory) -> &'static str {
    clarp_heard::resolve_turn_taking(directory.setting(TURN_TAKING_KEY))
}

/// Whether the engine that is chosen is one that finds the ends of turns itself, and
/// whether this Host can use it.
fn finds_turns(ears: &Ears, engine: &str) -> (bool, bool) {
    let chosen = heard::cloud_model(engine);
    let finds = chosen.is_some_and(|(provider, _)| provider.turn_detection == "own");
    let usable = chosen.is_some_and(|(provider, _)| ears.has(provider.id));
    (finds, finds && usable)
}

/// How long a recording is before it would go to a stronger engine, as it is kept: thirty
/// seconds unless the owner set another.
pub(in crate::heard) fn long_form_threshold(directory: &Directory) -> i64 {
    clarp_heard::clamp_long_form_threshold(directory.setting(LONG_FORM_THRESHOLD_KEY))
}

pub(in crate::heard) fn vocabulary_budgets_value(app: &App) -> Value {
    let directory = app.fleet.directory();
    clarp_heard::build_vocab_budgets_wire(
        json!(*clarp_kernel::vocabulary::BUDGETS),
        &app.ears.default_engine(&directory),
        cloud_models(&app.ears),
    )
}

/// The settings of speech in, as an app's screen draws them.
pub(in crate::heard) fn status_value(app: &App) -> Value {
    let ears = &app.ears;
    let directory = app.fleet.directory();
    let models = cloud_models(ears);
    let listed: Vec<Value> = PROVIDERS
        .iter()
        .map(|provider| {
            let available = if provider.id == "google" {
                ears.has("google") || ears.has_gemini()
            } else {
                ears.has(provider.id)
            };
            json!({
                "id": provider.id, "name": provider.name, "kind": "cloud",
                "credential": provider.credential, "turn_detection": provider.turn_detection,
                "available": available,
            })
        })
        .collect();
    let engine = ears.default_engine(&directory);
    let call = call::policy(app, &directory);
    let (finds, usable) = finds_turns(ears, &engine);
    let call_engines = call.engines.join(",");
    let live_supported = ears.has_gemini();
    let live_enabled = ears.live_streaming_enabled(&directory);
    let mut status = clarp_heard::build_providers_status_wire(
        &engine,
        &languages::selected(directory.setting(languages::LANGUAGE_KEY), &ears.language),
        languages::languages(directory.setting(languages::AGENT_LANGUAGES_KEY)),
        languages::stored(directory.setting(languages::AGENT_ENGINES_KEY)),
        &call.language,
        &call_engines,
        &call.error,
        turn_taking(&directory),
        crate::vocabulary::audio::enabled(&directory),
        directory.setting(LONG_FORM_MODEL_KEY).unwrap_or("").trim(),
        long_form_threshold(&directory),
        finds,
        usable,
        listed,
        models,
    );
    status["live_streaming"] = json!(live_enabled);
    status["live_streaming_supported"] = json!(live_supported);
    status["live_streaming_enabled"] = json!(live_enabled);
    status["live_streaming_engine"] = if live_supported {
        json!(GEMINI_TRANSCRIBE_LIVE)
    } else {
        Value::Null
    };
    status["live_streaming_path"] = json!(LIVE_STREAMING_PATH);
    upload::project(app, &directory, &mut status);
    status
}

/// `POST /transcription-providers`: the owner changes the settings of speech in from an
/// app. Only what a save names is changed. The rules, their order and the words a change
/// is refused in are the Python Host's (`stt_providers.update_settings`); what that Host
/// can be set to and this one has not built is refused, and says so.
pub(in crate::heard) async fn set_providers(
    State(app): State<App>,
    body: axum::body::Bytes,
) -> Result<Json<Value>, ApiError> {
    let data = clarp_heard::parse_settings_body(&body)
        .map_err(|why| ApiError::new(StatusCode::BAD_REQUEST, why))?;
    set_providers_map(&app, data).await.map(Json)
}

pub(in crate::heard) async fn set_providers_map(
    app: &App,
    data: serde_json::Map<String, Value>,
) -> Result<Value, ApiError> {
    let bad = |why: &str| ApiError::new(StatusCode::BAD_REQUEST, why);
    let named = |key: &str| data.get(key).filter(|value| !value.is_null());
    let texts = ["engine", "turn_taking"].map(|key| data.get(key));
    if texts.iter().flatten().any(|value| !value.is_string()) {
        return Err(bad("engine and turn_taking must be strings"));
    }
    let _save = app.ears.settings_lock.lock().await;
    let directory = app.fleet.directory();
    let mut settings: Vec<(String, String)> = Vec::new();
    let unknown = |engine: &str| {
        clarp_heard::is_unknown_setting_engine(
            engine,
            heard::cloud_model(engine).is_some(),
            heard::is_cloud(engine),
        )
    };
    let engine = clarp_heard::validate_engine_choice(
        data.get("engine").and_then(Value::as_str),
        unknown,
    )
    .map_err(|why| bad(&why))?;
    if let Some(engine) = &engine {
        settings.push((ENGINE_KEY.to_string(), engine.clone()));
    }
    let strategy = clarp_heard::validate_turn_taking(
        data.get("turn_taking").and_then(Value::as_str),
    )
    .map_err(|why| bad(&why))?;
    if let Some(value) = clarp_heard::validate_retain_audio(named("retain_audio")).map_err(bad)? {
        settings.push((clarp_heard::RETAIN_AUDIO_KEY.into(), value.to_string()));
    }
    if let Some(value) =
        clarp_heard::validate_live_streaming(named("live_streaming")).map_err(bad)?
    {
        settings.push((LIVE_STREAMING_KEY.into(), value.to_string()));
    }
    if let Some(model) =
        clarp_heard::validate_long_form_model(named("long_form_model"), unknown)
            .map_err(|why| bad(&why))?
    {
        settings.push((LONG_FORM_MODEL_KEY.to_string(), model));
    }
    if let Some(seconds) =
        clarp_heard::validate_long_form_threshold(named("long_form_threshold_sec"))
            .map_err(bad)?
    {
        settings.push((LONG_FORM_THRESHOLD_KEY.to_string(), seconds.to_string()));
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
    clarp_heard::validate_provider_turn_taking(found_how, finds_turns(&app.ears, &now).0)
        .map_err(bad)?;
    if let Some(strategy) = strategy {
        settings.push((TURN_TAKING_KEY.to_string(), strategy));
    }
    let call = call::policy(app, &directory);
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
    let mut told = status_value(app);
    told["ok"] = json!(true);
    Ok(told)
}

