//! What an app reads and sets of voices: the catalogue its picker shows, the voice of one
//! agent, a preview of a voice, and the record an app keeps of what was said.
//!
//! The catalogue is the Python Host's, field for field ([`clarp_kernel::voices`], held by
//! that Host's own answers): the engines that speak, whether each can be used, each voice
//! with who has it. One thing is this Host's own: an engine it has not built (ElevenLabs,
//! Deepgram, Google's Chirp voices) is told as one that cannot be used here, whatever keys
//! the owner has, so that nobody gives an agent a voice nothing on this Host can speak in.
//!
//! An agent's voice is kept with the agent, as the Python Host keeps it: one voice for each
//! engine it has one for. A voice another agent has is refused.

use std::collections::HashMap;
use std::sync::{Arc, Mutex, OnceLock, PoisonError, Weak};

use axum::body::Bytes;
use axum::extract::{Query, State};
use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Extension, Json, Router};
use clarp_kernel::said::{self, resolve_voice};
use clarp_kernel::voices::{self, Agent, Speech};
use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};
use toml::Table;

use crate::edge::{ApiError, App, Principal};
use crate::fleet::{Amend, Directory};
use crate::media::header_text;
use crate::owner;

/// The engines that speak which are built into this Host.
use crate::voice::{Audition, BUILT};

/// What this desk keeps, declared once (`kept.rs`): the voice timeline's events, one for every
/// event, kept for ever and listed only when shown, judged when read as the JSON row it reads;
/// and their sequence, eight bytes under one key, read by key by the fleet (`append_voice`) and
/// never begun anew.
pub(crate) const KEPT: &[crate::kept::Kind] = &[
    crate::kept::Kind::book(
        crate::fleet::VOICE_EVENTS,
        crate::kept::Key::Plain,
        crate::kept::json,
    )
    .when_read(),
    crate::kept::Kind::book(
        crate::fleet::VOICE_SEQUENCE,
        crate::kept::Key::Plain,
        eight_bytes,
    )
    .when_read(),
];

/// Whether bytes are the voice timeline's sequence as the fleet reads it: eight bytes.
fn eight_bytes(stored: &[u8]) -> bool {
    stored.len() == 8
}

fn bad(why: &str) -> ApiError {
    ApiError::new(StatusCode::BAD_REQUEST, why)
}

/// The agents of the fleet as the catalogue needs them.
fn agents_of(directory: &Directory) -> Vec<Agent<'_>> {
    let members = directory.members.iter();
    members
        .filter(|member| member.record.deleted_at_ms.is_none())
        // On this Host an agent's persona is its name.
        .map(|member| Agent {
            session: &member.record.session,
            name: &member.record.persona,
            persona: &member.record.persona,
            voice_id: &member.record.voice_id,
        })
        .collect()
}

/// The catalogue as the Python Host builds it from the owner's file, the agents and
/// Cartesia's own list.
pub fn told(
    owners: &Table,
    agents: &[Agent<'_>],
    current: &str,
    has_key: &dyn Fn(&str) -> bool,
    cartesia: &[Value],
) -> Value {
    let chosen = owner::voices(owners);
    let fallback = match chosen.fallback.as_str() {
        "" => "none",
        fallback => fallback,
    };
    let speech = Speech {
        provider: &chosen.provider,
        fallback,
        has_key,
        google_error: owner::google_voice_error(owners),
        voices: &chosen,
        cartesia,
    };
    voices::catalog(agents, current, &speech)
}

/// The engines that speak, as the old settings screen reads them, by the owner's file.
pub fn engines(owners: &Table, has_key: &dyn Fn(&str) -> bool) -> Value {
    let chosen = owner::voices(owners);
    let fallback = match chosen.fallback.as_str() {
        "" => "none",
        fallback => fallback,
    };
    let speech = Speech {
        provider: &chosen.provider,
        fallback,
        has_key,
        google_error: owner::google_voice_error(owners),
        voices: &chosen,
        cartesia: &[],
    };
    let source = match owners.get("google_tts").and_then(|own| own.as_table()) {
        Some(_) => "google_tts",
        None => "google_stt",
    };
    let mut result = voices::status(&speech, source);
    result["voice"] = json!(owner::text_at(owners, &["local_tts", "voice"]).unwrap_or_default());
    result
}

/// `GET /tts/providers`: the engines that speak, for the old settings screen. An engine
/// this Host has not built cannot be used here, as in the catalogue.
async fn engines_told(State(app): State<App>) -> Json<Value> {
    let directory = app.fleet.directory();
    let owners = app.mouth.owners_shared(&directory);
    let has_key = |provider: &str| app.mouth.has_key(provider, &owners);
    let mut told = engines(&owners, &has_key);
    let refusal = app.mouth.google_refusal().await;
    for row in told["providers"].as_array_mut().into_iter().flatten() {
        let id = row["id"].as_str().unwrap_or("");
        if id == "google"
            && let Some(code) = refusal
        {
            row["error"] = json!(code);
            row["available"] = json!(false);
        } else if id != "none" && !BUILT.contains(&id) {
            row["available"] = json!(false);
        }
    }
    Json(told)
}

/// `POST /tts/providers`: choosing the engine from an app. Who speaks is read from the
/// owner's file here.
async fn choose(State(app): State<App>, body: Bytes) -> Result<Json<Value>, ApiError> {
    let data: Value = serde_json::from_slice(&body).map_err(|_| bad("bad json"))?;
    let word = |key: &str, default: &str| {
        data[key]
            .as_str()
            .filter(|s| !s.is_empty())
            .unwrap_or(default)
            .trim()
            .to_string()
    };
    let provider = word("provider", "").to_lowercase();
    let fallback = word("fallback", "none").to_lowercase();
    if (provider == "google" || fallback == "google")
        && let Some(code) = app.mouth.google_refusal().await
    {
        return Err(ApiError::new(StatusCode::CONFLICT, code));
    }
    if [&provider, &fallback]
        .iter()
        .any(|p| p.as_str() != "none" && !BUILT.contains(&p.as_str()))
    {
        return Err(bad("unsupported TTS provider or fallback"));
    }
    let mut changes = vec![
        ("speech.provider".into(), provider),
        ("speech.fallback".into(), fallback),
    ];
    let voice = word("voice", "");
    if !voice.is_empty() {
        changes.push(("speech.local_voice".into(), voice));
    }
    app.fleet.set(changes).await.map_err(|_| {
        ApiError::new(
            StatusCode::SERVICE_UNAVAILABLE,
            "speech settings could not be saved",
        )
    })?;
    // Every agent's voice may have changed: open apps re-read the agents.
    app.hub
        .publish(crate::profile::changed_for_all(), app.clock.now_ms());
    let Json(mut result) = engines_told(State(app)).await;
    result["restart_scheduled"] = json!(false);
    Ok(Json(result))
}

/// The same catalogue as this Host tells it: an engine it has not built cannot be used
/// here, and whether there is a voice at all is counted again.
fn here(mut catalogue: Value) -> Value {
    let mut speaks = false;
    for row in catalogue["providers"].as_array_mut().into_iter().flatten() {
        let built = row["id"].as_str().is_some_and(|id| BUILT.contains(&id));
        if !built {
            row["available"] = json!(false);
        }
        speaks |= row["available"] == true && (row["selected"] == true || row["fallback"] == true);
    }
    catalogue["voice_available"] = json!(speaks);
    catalogue
}

const CATALOG_CACHE_MAX: usize = 32;
const CARTESIA_LIST_CACHE_MAX: usize = 8;

#[derive(Clone, PartialEq, Eq)]
struct CatalogCacheKey {
    speech_stamp: Option<owner::FileStamp>,
    google_refusal: Option<&'static str>,
    google_error: Option<&'static str>,
    env_keys_mask: u8,
    cartesia_len: usize,
    current: String,
}

struct CachedCatalog {
    mouth: Weak<crate::voice::Mouth>,
    directory: Weak<Directory>,
    cartesia: Weak<Vec<Value>>,
    key: CatalogCacheKey,
    body: Bytes,
    digest: crate::tagged::ExactDigest,
}

type CatalogCache = Mutex<Vec<CachedCatalog>>;

fn catalog_cache() -> &'static CatalogCache {
    static CACHE: OnceLock<CatalogCache> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(Vec::new()))
}

struct CachedCartesiaList {
    mouth: Weak<crate::voice::Mouth>,
    directory: Weak<Directory>,
    cartesia: Weak<Vec<Value>>,
    speech_stamp: Option<owner::FileStamp>,
    env_keys_mask: u8,
    cartesia_len: usize,
    body: Bytes,
    digest: crate::tagged::ExactDigest,
}

type CartesiaListCache = Mutex<Vec<CachedCartesiaList>>;

fn cartesia_list_cache() -> &'static CartesiaListCache {
    static CACHE: OnceLock<CartesiaListCache> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(Vec::new()))
}

fn tagged_json_response(
    headers: &HeaderMap,
    body: Bytes,
    digest: crate::tagged::ExactDigest,
) -> Response {
    let tag = crate::tagged::hex16(&digest.0);
    if crate::voice::etag_matches(headers, &tag) {
        return crate::tagged::not_modified(&tag);
    }
    let mut response = ([(header::CONTENT_TYPE, "application/json")], body).into_response();
    if let Ok(value) = HeaderValue::from_str(&format!("W/\"{tag}\"")) {
        response.headers_mut().insert(header::ETAG, value);
        response.headers_mut().insert(
            header::CACHE_CONTROL,
            HeaderValue::from_static(crate::tagged::KEEP),
        );
    }
    response.extensions_mut().insert(digest);
    response
}

fn catalogue_with(
    app: &App,
    owners: &Table,
    directory: &Directory,
    cartesia: &[Value],
    google_refusal: Option<&'static str>,
    current: &str,
) -> Value {
    let agents = agents_of(directory);
    let has_key = |provider: &str| app.mouth.has_key(provider, owners);
    let mut found = told(owners, &agents, current, &has_key, cartesia);
    if let Some(code) = google_refusal
        && let Some(row) = found["providers"]
            .as_array_mut()
            .and_then(|rows| rows.iter_mut().find(|r| r["id"] == "google"))
    {
        row["error"] = json!(code);
        row["available"] = json!(false);
    }
    here(found)
}

/// `GET /voice-catalog?for=<session>`.
async fn catalog(
    State(app): State<App>,
    Query(asked): Query<HashMap<String, String>>,
    headers: HeaderMap,
) -> Response {
    let current = asked.get("for").map_or("", |session| session.trim());
    let directory = app.fleet.directory();
    let (cartesia, google_refusal) =
        tokio::join!(app.mouth.cartesia_list(), app.mouth.google_refusal());
    let speech_stamp = owner::FileStamp::snapshot_stamp(app.config.speech_keys.as_deref());
    let env_mask = crate::voice::env_keys_mask();
    let google_error = app.mouth.google_voice_error_shared();
    if let Some(speech_stamp) = speech_stamp {
        let mouth_ptr = Arc::as_ptr(&app.mouth);
        let dir_ptr = Arc::as_ptr(&directory);
        let cartesia_ptr = Arc::as_ptr(&cartesia);
        let cache = catalog_cache()
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if let Some(hit) = cache.iter().find(|entry| {
            entry.mouth.as_ptr() == mouth_ptr
                && entry.directory.as_ptr() == dir_ptr
                && (cartesia.is_empty() || entry.cartesia.as_ptr() == cartesia_ptr)
                && entry.key.speech_stamp == speech_stamp
                && entry.key.google_refusal == google_refusal
                && entry.key.google_error == google_error
                && entry.key.env_keys_mask == env_mask
                && entry.key.cartesia_len == cartesia.len()
                && entry.key.current == current
        }) {
            return tagged_json_response(&headers, hit.body.clone(), hit.digest);
        }
    }
    let owners = app.mouth.owners_shared(&directory);
    let value = catalogue_with(
        &app,
        &owners,
        &directory,
        &cartesia,
        google_refusal,
        current,
    );
    match serde_json::to_vec(&value) {
        Ok(raw) => {
            let digest = crate::tagged::body_exact_digest(&raw);
            let body = Bytes::from(raw);
            if let Some(speech_stamp) = speech_stamp {
                let key = CatalogCacheKey {
                    speech_stamp,
                    google_refusal,
                    google_error,
                    env_keys_mask: env_mask,
                    cartesia_len: cartesia.len(),
                    current: current.to_owned(),
                };
                let mut cache = catalog_cache()
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner);
                cache.retain(|entry| {
                    entry.mouth.strong_count() > 0 && entry.directory.strong_count() > 0
                });
                let mouth_ptr = Arc::as_ptr(&app.mouth);
                let dir_ptr = Arc::as_ptr(&directory);
                let cartesia_ptr = Arc::as_ptr(&cartesia);
                cache.retain(|entry| {
                    !(entry.mouth.as_ptr() == mouth_ptr
                        && entry.directory.as_ptr() == dir_ptr
                        && (cartesia.is_empty() || entry.cartesia.as_ptr() == cartesia_ptr)
                        && entry.key == key)
                });
                if cache.len() >= CATALOG_CACHE_MAX {
                    cache.remove(0);
                }
                cache.push(CachedCatalog {
                    mouth: Arc::downgrade(&app.mouth),
                    directory: Arc::downgrade(&directory),
                    cartesia: Arc::downgrade(&cartesia),
                    key,
                    body: body.clone(),
                    digest,
                });
            }
            tagged_json_response(&headers, body, digest)
        }
        Err(_) => Json(value).into_response(),
    }
}

/// `GET /voices?for=<session>`: the ElevenLabs voices of the old settings screen, each with
/// who has it, and what the agent is called.
async fn settings_voices(
    State(app): State<App>,
    Query(asked): Query<HashMap<String, String>>,
) -> Json<Value> {
    let current = asked.get("for").map_or("", |session| session.trim());
    let directory = app.fleet.directory();
    let agents = agents_of(&directory);
    let persona = agents.iter().find(|agent| agent.session == current);
    let persona = persona.map_or("", |agent| agent.name);
    // What the persona of that name is like: its way of speaking, without the word that
    // opens the clause an agent's tool is told.
    let way = clarp_kernel::personas::personality(persona);
    Json(json!({
        "voices": voices::settings_voices(&agents, current),
        "bio": way.strip_prefix("Personality: ").unwrap_or(way),
        "persona": persona,
    }))
}

/// `POST /agent-voice` with `{session, voice_id, provider}`: an agent is given a voice, for
/// one engine when the engine is named. A voice another agent has is refused.
async fn agent_voice(
    State(app): State<App>,
    Extension(principal): Extension<Principal>,
    headers: HeaderMap,
    body: Bytes,
) -> Result<Response, ApiError> {
    let said: Map<String, Value> = if body.is_empty() {
        Map::new()
    } else {
        match serde_json::from_slice(&body) {
            Ok(Value::Object(said)) => said,
            _ => return Err(bad("bad json")),
        }
    };
    let session = crate::edge::body_text(&said, "session")?;
    let voice = crate::edge::body_text(&said, "voice_id")?;
    let provider = crate::edge::body_text(&said, "provider")?.to_lowercase();
    if session.is_empty() || voice.is_empty() {
        return Err(bad("session and voice_id required"));
    }
    let by = crate::controls::MutationCaller::from_request(&app, &principal, &headers).await?;
    let provider = if provider.is_empty() {
        said::infer_provider(voice)
            .unwrap_or(said::ELEVENLABS)
            .to_owned()
    } else {
        provider
    };
    if provider == "google" {
        if let Some(code) = app.mouth.google_refusal().await {
            return Err(ApiError::new(StatusCode::CONFLICT, code));
        }
        if !voices::google_has(voice) {
            return Err(bad("unknown voice"));
        }
    }
    let directory = app.fleet.directory();
    let Some(target) = directory.by_session(session) else {
        return Err(ApiError::new(StatusCode::NOT_FOUND, "no such agent"));
    };
    by.require_readable(&target.record)?;
    match app
        .fleet
        .amend(
            session.to_string(),
            Amend::Voice {
                provider,
                voice: voice.to_string(),
                target_id: target.record.agent_id.clone(),
                by_agent: by.agent_id().map(str::to_owned),
            },
        )
        .await?
    {
        Ok(_) => {}
        Err(crate::fleet::NotAmended::Occupied { owner, session }) => {
            let by = if owner.is_empty() { session } else { owner };
            return Ok((
                StatusCode::CONFLICT,
                Json(json!({ "error": "voice taken", "by": by })),
            )
                .into_response());
        }
        Err(_) => return Err(ApiError::new(StatusCode::NOT_FOUND, "no such agent")),
    }
    // Open apps show the voice the agent now speaks with (its profile is added as it is told).
    let changed = json!({ "type": "agent-roster", "kind": "voice-changed", "session": session });
    app.hub.publish(changed, app.clock.now_ms());
    Ok(Json(json!({ "ok": true })).into_response())
}

/// Resolves the display name of a single built-in voice without constructing the entire
/// multi-provider catalogue or scanning the agent roster.
async fn preview_voice_name(
    app: &App,
    owners: &Table,
    provider: &str,
    voice: &str,
) -> Option<String> {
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
async fn preview(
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
    let said = format!("Hello, I'm {name}. This is how I'll sound in Clarp.");
    // What can change the sound is in the name the preview is kept under.
    let kept_as: String = Sha256::digest(format!("v3\0{provider}\0{voice}\0\0{said}").as_bytes())
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect();
    let range = header_text(&headers, "range");
    let etag = if provider == said::CARTESIA {
        format!(
            "{kept_as}-{}",
            app.mouth.cartesia_preview_language(&directory, &owners)
        )
    } else {
        kept_as.clone()
    };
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
async fn cartesia_voices(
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
                let mut row = json!({
                    "id": id,
                    "name": r["name"].as_str().filter(|s| !s.is_empty()).unwrap_or(id),
                    "taken_by": occupied.get(id),
                    "selection_value": json!({"cartesia": id}).to_string()
                });
                let mut quoted = String::with_capacity(id.len());
                use std::fmt::Write as _;
                for byte in id.bytes() {
                    if byte.is_ascii_alphanumeric() || b"-_.~/".contains(&byte) {
                        quoted.push(byte.into());
                    } else {
                        let _ = write!(quoted, "%{byte:02X}");
                    }
                }
                row["preview_url"] = json!(format!("/cartesia-voice-preview?id={quoted}"));
                for key in ["tagline", "description", "gender", "language", "country"] {
                    row[key] = json!(r[key].as_str().unwrap_or(""));
                }
                Some(row)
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

async fn controller_narration(
    State(app): State<App>,
    uri: axum::http::Uri,
    headers: HeaderMap,
) -> Response {
    use clarp_kernel::controller_narration::{self as narration, PERSONA};
    let Some(text) = narration::text(uri.query().unwrap_or_default()) else {
        return ApiError::plain(
            StatusCode::BAD_REQUEST,
            "text required (at most 240 characters)",
        )
        .into_response();
    };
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

async fn cartesia_preview(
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
    let name: String = row["name"]
        .as_str()
        .filter(|s| !s.is_empty())
        .unwrap_or("this voice")
        .chars()
        .take(80)
        .collect();
    let prompt = format!("Hello, I'm {name}. This is how I'll sound in Clarp.");
    let directory = app.fleet.directory();
    let owners = app.mouth.owners_shared(&directory);
    let model = owner::cartesia_model(&owners);
    let key = format!(
        "{:x}",
        Sha256::digest(format!("v1\0{id}\0{name}\0{model}\0{prompt}").as_bytes())
    );
    let range = header_text(&headers, "range");
    let etag = format!(
        "{key}-{}",
        app.mouth.cartesia_preview_language(&directory, &owners)
    );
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

async fn legacy_preview(State(app): State<App>, body: Bytes) -> Result<Json<Value>, ApiError> {
    let data = crate::personas::object(&body)?;
    let voice = crate::edge::body_text(&data, "voice_id")?;
    let text = crate::edge::body_text(&data, "text")?;
    let session = crate::edge::body_text(&data, "session")?;
    if voice.is_empty() {
        return Err(bad("voice_id required"));
    }
    let text = if text.is_empty() {
        "Hi there, this is what I sound like."
    } else {
        text
    };
    let default;
    let session = if session.is_empty() {
        let owners = app.mouth.owners_shared(&app.fleet.directory());
        default = owner::text_at(&owners, &["server", "default_session"])
            .unwrap_or_else(|| "claude".into());
        &default
    } else {
        session
    };
    let name = app
        .mouth
        .legacy_preview(session, voice, clarp_kernel::python::first(text, 200))
        .await
        .map_err(|e| {
            ApiError::new(
                if matches!(e.as_str(), "google_id_collision" | "google_id_unverifiable")
                    || e == crate::voice::CLOUD_SPEECH_OFF
                {
                    StatusCode::CONFLICT
                } else {
                    StatusCode::INTERNAL_SERVER_ERROR
                },
                &e,
            )
        })?;
    Ok(Json(json!({"ok":true,"url":format!("/audio/{name}")})))
}

async fn voice_events(State(app): State<App>, body: Bytes) -> Result<Json<Value>, ApiError> {
    let data = Value::Object(crate::personas::object(&body)?);
    let batch =
        clarp_kernel::voice_timeline::batch(&data, app.clock.now_ms()).map_err(|(code, why)| {
            ApiError::new(
                StatusCode::from_u16(code).unwrap_or(StatusCode::BAD_REQUEST),
                why,
            )
        })?;
    let count = app.fleet.append_voice(batch.rows).await?;
    Ok(Json(
        json!({"ok":true,"stored":count,"clock_offset_ms":batch.offset,"server_now":app.clock.now_ms()}),
    ))
}

async fn timeline(app: App, raw: Option<String>, grouped: bool) -> Result<Json<Value>, ApiError> {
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

async fn event_rows(
    State(app): State<App>,
    axum::extract::RawQuery(query): axum::extract::RawQuery,
) -> Result<Json<Value>, ApiError> {
    timeline(app, query, false).await
}

async fn utterance_rows(
    State(app): State<App>,
    axum::extract::RawQuery(query): axum::extract::RawQuery,
) -> Result<Json<Value>, ApiError> {
    timeline(app, query, true).await
}

pub fn routes() -> Router<App> {
    Router::new()
        .route("/voice-catalog", get(catalog))
        .route("/tts/providers", get(engines_told).post(choose))
        .route("/voices", get(settings_voices))
        .route("/agent-voice", post(agent_voice))
        .route("/voice-preview", get(preview))
        .route("/cartesia-voices", get(cartesia_voices))
        .route("/controller-narration", get(controller_narration))
        .route("/cartesia-voice-preview", get(cartesia_preview))
        .route("/preview", post(legacy_preview))
        .route("/voice-events", get(event_rows).post(voice_events))
        .route("/voice-events/utterances", get(utterance_rows))
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;

    /// The Python Host's own answers (`server-rs/tools/catalog-vectors.py`).
    fn vectors() -> Value {
        let written = include_str!("../../clarp-kernel/tests/fixtures/catalog-vectors.json");
        serde_json::from_str(written).unwrap()
    }

    #[test]
    fn the_catalogue_of_voices_is_the_python_hosts() {
        let vectors = vectors();
        let cases = vectors["cases"].as_array().unwrap();
        assert!(cases.len() >= 7);
        for case in cases {
            let owners: Table = case["config"].as_str().unwrap().parse().unwrap();
            // An agent has a name, a persona, both or neither; one that is nothing has none.
            let fleet = case["agents"].as_object().unwrap();
            let text = |agent: &Value, name: &str| agent[name].as_str().unwrap_or("").to_string();
            let held: Vec<(String, String, String, String)> = fleet
                .iter()
                .map(|(session, agent)| {
                    let (name, persona) = (text(agent, "name"), text(agent, "persona"));
                    (session.clone(), name, persona, text(agent, "voice_id"))
                })
                .collect();
            let agents: Vec<Agent<'_>> = held
                .iter()
                .map(|(session, name, persona, voice_id)| Agent {
                    session,
                    name,
                    persona,
                    voice_id,
                })
                .collect();
            // The keys a config has, as the Python Host finds them.
            let has_key = |provider: &str| {
                let section = match provider {
                    "gemini" => "gemini_tts",
                    other => other,
                };
                owner::text_at(&owners, &[section, "api_key"]).is_some()
            };
            // Cartesia's list is fetched with its key: without one there is none.
            let live = case["cartesia_live"].as_array().unwrap();
            let live: &[Value] = if has_key("cartesia") { live } else { &[] };
            let current = case["session"].as_str().unwrap();
            let ours = told(&owners, &agents, current, &has_key, live);
            assert_eq!(ours, case["answer"], "{}", case["name"]);
            // And the engines as the old settings screen reads them.
            assert_eq!(
                engines(&owners, &has_key),
                case["engines"],
                "the engines of {}",
                case["name"]
            );
        }
    }

    #[test]
    fn configured_builtin_engines_are_available_in_the_catalogue() {
        let vectors = vectors();
        let chosen = vectors["cases"].as_array().unwrap().iter();
        let case = chosen
            .clone()
            .find(|case| case["name"] == "an engine nobody has is chosen")
            .unwrap();
        // The Python Host with keys for everything: every engine could be used.
        let mut all = case["answer"].clone();
        for row in all["providers"].as_array_mut().unwrap() {
            row["available"] = json!(true);
        }
        let ours = here(all);
        let usable: Vec<&str> = ours["providers"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|row| row["available"] == true)
            .map(|row| row["id"].as_str().unwrap())
            .collect();
        assert_eq!(
            usable,
            ["cartesia", "elevenlabs", "gemini", "deepgram", "google"]
        );
        // ElevenLabs was chosen, with Deepgram as its fallback.
        assert_eq!(ours["voice_available"], true);
    }
}
