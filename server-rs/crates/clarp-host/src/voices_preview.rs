use super::*;

/// Resolves the display name of a single built-in voice without constructing the entire
/// multi-provider catalogue or scanning the agent roster.
async fn preview_voice_name(
    app: &App,
    owners: &Table,
    provider: &str,
    voice: &str,
) -> Option<String> {
    if provider == crate::voice::central::ENGINE {
        return (app.mouth.central.available() && app.mouth.central.model() == Some(voice))
            .then(|| voice.to_string());
    }
    if !BUILT.contains(&provider) || !app.mouth.has_key(provider, owners) {
        return None;
    }
    match provider {
        said::CARTESIA => {
            let rows = app.mouth.cartesia_list().await;
            rows.iter()
                .find(|row| row["id"].as_str().unwrap_or("") == voice)
                .map(|row| row["name"].as_str().unwrap_or("").to_owned())
        }
        said::GEMINI => {
            let chosen = owner::voices(owners);
            voices::gemini_voices(&chosen)
                .into_iter()
                .find(|(id, _, _)| id == voice)
                .map(|(_, name, _)| name)
        }
        "google" => {
            voices::google_has(voice).then(|| voice.rsplit('-').next().unwrap_or(voice).to_owned())
        }
        _ => {
            let only_this = |candidate: &str| candidate == provider;
            let catalogue = told(owners, &[], "", &only_this, &[]);
            catalogue["providers"]
                .as_array()?
                .iter()
                .find(|row| row["id"] == provider && row["available"] == true)
                .and_then(|row| row["voices"].as_array())
                .and_then(|rows| rows.iter().find(|listed| listed["id"] == voice))
                .map(|listed| listed["name"].as_str().unwrap_or("").to_owned())
        }
    }
}

/// `GET /voice-preview?provider=&id=`: a voice saying who it is. Made once and kept: the
/// same voice is not paid for twice.
pub(super) async fn preview(
    State(app): State<App>,
    Query(asked): Query<HashMap<String, String>>,
    headers: HeaderMap,
) -> Response {
    let provider = asked
        .get("provider")
        .map_or("", |text| text.trim())
        .to_lowercase();
    let voice = asked.get("id").map_or("", |text| text.trim());
    if provider == "google"
        && let Some(code) = app.mouth.google_refusal().await
    {
        return ApiError::new(StatusCode::CONFLICT, code).into_response();
    }
    let directory = app.fleet.directory();
    let owners = app.mouth.owners_shared(&directory);
    let Some(name) = preview_voice_name(&app, &owners, &provider, voice).await else {
        return ApiError::plain(StatusCode::NOT_FOUND, "voice unavailable").into_response();
    };
    let said = clarp_voice::preview::preview_prompt(&name);
    // What can change the sound is in the name the preview is kept under.
    let mut cache_key = clarp_voice::preview::catalogue_preview_hash_input(&provider, voice, &said);
    if provider == crate::voice::central::ENGINE {
        cache_key.push_str(&app.mouth.central.preview_scope());
    }
    let kept_as: String = Sha256::digest(cache_key.as_bytes())
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect();
    let range = header_text(&headers, "range");
    let cartesia_lang = (provider == said::CARTESIA)
        .then(|| app.mouth.cartesia_preview_language(&directory, &owners));
    let etag = clarp_voice::preview::preview_etag(&kept_as, &provider, cartesia_lang.as_deref());
    if range.is_empty() && crate::voice::etag_matches(&headers, &etag) {
        return crate::voice::preview_not_modified(&etag, crate::tagged::KEEP);
    }
    match app
        .mouth
        .preview_with(
            &owners,
            &provider,
            voice,
            &said,
            Audition::Catalogue(&kept_as),
        )
        .await
    {
        Ok(preview) => preview.send_tagged(&range, &etag, crate::tagged::KEEP),
        Err(why) => {
            eprintln!("clarp-host: a preview of a voice could not be made: {why}");
            ApiError::plain(StatusCode::BAD_GATEWAY, "preview unavailable").into_response()
        }
    }
}

/// A number as the Python Host reads one from an app: a number, never a truth.
pub(super) async fn cartesia_voices(
    State(app): State<App>,
    Query(asked): Query<HashMap<String, String>>,
    headers: HeaderMap,
) -> Result<Response, ApiError> {
    let force = asked
        .get("force")
        .is_some_and(|s| matches!(s.as_str(), "1" | "true"));
    let rows = app.mouth.cartesia_rows(force, false).await.map_err(|_| {
        ApiError::new(
            StatusCode::BAD_GATEWAY,
            "Cartesia voice library unavailable",
        )
    })?;
    let directory = app.fleet.directory();
    let speech_stamp = owner::FileStamp::snapshot_stamp(app.config.speech_keys.as_deref());
    let env_mask = crate::voice::env_keys_mask();
    if let Some(speech_stamp) = speech_stamp {
        let mouth_ptr = Arc::as_ptr(&app.mouth);
        let dir_ptr = Arc::as_ptr(&directory);
        let cartesia_ptr = Arc::as_ptr(&rows);
        let cache = cartesia_list_cache()
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if let Some(hit) = cache.iter().find(|entry| {
            entry.mouth.as_ptr() == mouth_ptr
                && entry.directory.as_ptr() == dir_ptr
                && (rows.is_empty() || entry.cartesia.as_ptr() == cartesia_ptr)
                && entry.speech_stamp == speech_stamp
                && entry.env_keys_mask == env_mask
                && entry.cartesia_len == rows.len()
        }) {
            return Ok(tagged_json_response(&headers, hit.body.clone(), hit.digest));
        }
    }
    let owners = app.mouth.owners_shared(&directory);
    let settings = owner::voices(&owners);
    let available = settings.provider == "cartesia" && app.mouth.has_key("cartesia", &owners);
    let voices = if available {
        let mut occupied = HashMap::new();
        for agent in agents_of(&directory) {
            let voice = resolve_voice(Some(agent.voice_id), "cartesia")
                .or_else(|| settings.cartesia_voice_for(agent.name).map(str::to_string));
            if let Some(id) = voice {
                occupied.insert(id, agent.name);
            }
        }
        rows.iter()
            .filter_map(|r| {
                let id = r["id"].as_str().filter(|s| !s.is_empty())?;
                clarp_voice::catalog::build_cartesia_voice_row(r, occupied.get(id).copied())
            })
            .collect::<Vec<_>>()
    } else {
        Vec::new()
    };
    let payload = json!({"available": available, "voices": voices});
    match serde_json::to_vec(&payload) {
        Ok(raw) => {
            let digest = crate::tagged::body_exact_digest(&raw);
            let body = Bytes::from(raw);
            if let Some(speech_stamp) = speech_stamp {
                let mut cache = cartesia_list_cache()
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner);
                let mouth_ptr = Arc::as_ptr(&app.mouth);
                let dir_ptr = Arc::as_ptr(&directory);
                let cartesia_ptr = Arc::as_ptr(&rows);
                cache.retain(|entry| {
                    entry.mouth.strong_count() > 0
                        && entry.directory.strong_count() > 0
                        && !(entry.mouth.as_ptr() == mouth_ptr
                            && entry.directory.as_ptr() == dir_ptr
                            && (rows.is_empty() || entry.cartesia.as_ptr() == cartesia_ptr)
                            && entry.speech_stamp == speech_stamp
                            && entry.env_keys_mask == env_mask
                            && entry.cartesia_len == rows.len())
                });
                if cache.len() >= CARTESIA_LIST_CACHE_MAX {
                    cache.remove(0);
                }
                cache.push(CachedCartesiaList {
                    mouth: Arc::downgrade(&app.mouth),
                    directory: Arc::downgrade(&directory),
                    cartesia: Arc::downgrade(&rows),
                    speech_stamp,
                    env_keys_mask: env_mask,
                    cartesia_len: rows.len(),
                    body: body.clone(),
                    digest,
                });
            }
            Ok(tagged_json_response(&headers, body, digest))
        }
        Err(_) => Ok(Json(payload).into_response()),
    }
}

pub(super) async fn controller_narration(app: App, text: String, headers: HeaderMap) -> Response {
    use clarp_kernel::controller_narration::{self as narration, PERSONA};
    let directory = app.fleet.directory();
    let owners = app.mouth.owners_shared(&directory);
    let settings = owner::voices(&owners);
    let voice = settings.cartesia_voice_for(PERSONA);
    let Some(voice) = voice.filter(|_| app.mouth.has_key("cartesia", &owners)) else {
        return ApiError::plain(
            StatusCode::SERVICE_UNAVAILABLE,
            "narration voice unavailable",
        )
        .into_response();
    };
    let key = narration::cache_key(&text, voice, &owner::cartesia_model(&owners));
    match app
        .mouth
        .preview_with(&owners, "cartesia", voice, &text, Audition::Narration(&key))
        .await
    {
        Ok(clip) => clip.send(&header_text(&headers, "range")),
        Err(why) if why == "preview cache unavailable" => ApiError::plain(
            StatusCode::INTERNAL_SERVER_ERROR,
            "narration cache unavailable",
        )
        .into_response(),
        Err(_) => ApiError::plain(StatusCode::BAD_GATEWAY, "narration unavailable").into_response(),
    }
}

pub(super) async fn cartesia_preview(
    State(app): State<App>,
    Query(asked): Query<HashMap<String, String>>,
    headers: HeaderMap,
) -> Response {
    let id = asked.get("id").map_or("", |id| id.trim());
    let rows = app
        .mouth
        .cartesia_rows(false, true)
        .await
        .unwrap_or_default();
    let Some(row) = rows.iter().find(|r| r["id"] == id) else {
        return ApiError::plain(StatusCode::NOT_FOUND, "not found").into_response();
    };
    let name = clarp_voice::preview::cartesia_preview_display_name(row["name"].as_str());
    let prompt = clarp_voice::preview::preview_prompt(&name);
    let directory = app.fleet.directory();
    let owners = app.mouth.owners_shared(&directory);
    let model = owner::cartesia_model(&owners);
    let key = format!(
        "{:x}",
        Sha256::digest(
            clarp_voice::preview::cartesia_preview_hash_input(id, &name, &model, &prompt)
                .as_bytes()
        )
    );
    let range = header_text(&headers, "range");
    let lang = app.mouth.cartesia_preview_language(&directory, &owners);
    let etag = clarp_voice::preview::preview_etag(&key, "cartesia", Some(&lang));
    if range.is_empty() && crate::voice::etag_matches(&headers, &etag) {
        return crate::voice::preview_not_modified(&etag, crate::tagged::KEEP);
    }
    match app
        .mouth
        .preview_with(&owners, "cartesia", id, &prompt, Audition::Catalogue(&key))
        .await
    {
        Ok(p) => p.send_tagged(&range, &etag, crate::tagged::KEEP),
        Err(why) if why == "preview cache unavailable" => ApiError::plain(
            StatusCode::INTERNAL_SERVER_ERROR,
            "preview cache unavailable",
        )
        .into_response(),
        Err(_) => ApiError::plain(StatusCode::BAD_GATEWAY, "preview unavailable").into_response(),
    }
}

pub(super) async fn legacy_preview(
    app: App,
    session: String,
    voice: String,
    text: String,
    allow_managed: bool,
) -> Result<Value, ApiError> {
    let default;
    let session = if session.is_empty() {
        let owners = app.mouth.owners_shared(&app.fleet.directory());
        default = owner::text_at(&owners, &["server", "default_session"])
            .unwrap_or_else(|| "claude".into());
        default.as_str()
    } else {
        session.as_str()
    };
    let name = app
        .mouth
        .legacy_preview(session, &voice, &text, allow_managed)
        .await
        .map_err(|e| {
            if let Some(error) = crate::voice::central::preview_error(&e) {
                return error;
            }
            ApiError::new(
                if clarp_voice::preview::legacy_preview_error_is_conflict(&e) {
                    StatusCode::CONFLICT
                } else {
                    StatusCode::INTERNAL_SERVER_ERROR
                },
                &e,
            )
        })?;
    Ok(json!({"ok":true,"url":format!("/audio/{name}")}))
}

pub(super) async fn voice_events_store(
    app: App,
    rows: Vec<Value>,
    offset: Option<i64>,
) -> Result<Value, ApiError> {
    let count = app.fleet.append_voice(rows).await?;
    Ok(json!({"ok":true,"stored":count,"clock_offset_ms":offset,"server_now":app.clock.now_ms()}))
}

pub(super) async fn timeline(app: App, raw: Option<String>, grouped: bool) -> Result<Json<Value>, ApiError> {
    let params: Vec<_> = url::form_urlencoded::parse(raw.as_deref().unwrap_or("").as_bytes())
        .into_owned()
        .filter(|(_, v)| !v.is_empty())
        .collect();
    let q = clarp_kernel::voice_timeline::Query::read(&params);
    let stored = app.fleet.kept_listed(crate::fleet::VOICE_EVENTS).await?;
    tokio::task::spawn_blocking(move || {
        let mut rows = Vec::with_capacity(stored.len());
        for (_, bytes) in stored {
            let row: Value = serde_json::from_slice(&bytes).map_err(|_| {
                ApiError::new(StatusCode::INTERNAL_SERVER_ERROR, "cannot read voice event")
            })?;
            rows.push(row);
        }
        rows.sort_by_cached_key(|r| std::cmp::Reverse((r["ts"].as_i64(), r["event_id"].as_u64())));
        let selected = q.rows(rows.iter(), grouped);
        Ok(Json(if grouped {
            json!({"utterances":q.utterances(&selected)})
        } else {
            json!({"events":selected})
        }))
    })
    .await
    .map_err(|_| {
        ApiError::new(
            StatusCode::INTERNAL_SERVER_ERROR,
            "cannot read voice timeline",
        )
    })?
}

pub fn routes() -> Router<App> {
    routes_for::<App>()
}

