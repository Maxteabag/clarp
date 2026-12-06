//! The Oracle on this Host: its contact, the voice it speaks with, what it hands to agents,
//! and its calls.
//!
//! The Oracle is the voice a user speaks with hands-free. What it is asked to look into it
//! hands to one agent, its contact: the Host keeps who that is (`GET` and `POST
//! /oracle/contact`), and the owner's choice of voice model a call of it can
//! run on (`GET` and `POST /oracle/voice-provider`). Both are kept among the Host's settings
//! under the names the Python Host keeps them under. The rules are in
//! [`clarp_kernel::oracle`]; the routes answer as the Python Host's
//! (`server/lib/routes/oracle.py`).
//!
//! What calls it can hold it says itself (`GET /oracle/status`): an app offers a call where
//! that says one can be held, and no more than is said there.

use std::sync::Arc;

use axum::body::Bytes;
use axum::extract::{Query, State};
use axum::http::StatusCode;
use axum::routing::get;
use axum::{Json, Router};
use clarp_kernel::oracle::{
    self, Agent, CONTACT_KEY, ELEVEN_MODEL_KEY, ElevenVoice, PRIMARY_BACKEND_KEY,
    PRIMARY_EFFORT_KEY, PRIMARY_MODEL_KEY, VOICE_KEY, Voices,
};
use serde_json::{Value, json};
use tokio::sync::Mutex;

use crate::edge::{ApiError, App};
use crate::fleet::{Directory, Member, NotMade};
use crate::owner::{self, OwnerFile};
use crate::personas::object;

mod call;
pub(crate) mod delegations;
mod elevenlabs;
pub(crate) mod handoffs;
pub(crate) mod memory;
mod router;
mod tools;
mod upstream;

type Answered = Result<Json<Value>, ApiError>;

/// The Oracle's desk: one request at a time reads what is kept of the Oracle and writes it,
/// so that a contact chosen while a stale one is being let go is not let go with it.
#[derive(Default)]
pub struct Desk {
    turn: Mutex<()>,
    /// What the Oracle handed to agents: read from what was kept when it is first asked
    /// for, and read and written by one request at a time.
    delegations: Mutex<Option<clarp_kernel::oracle::delegations::Book>>,
    /// The memory of the Oracle's threads: read from what was kept when it is first asked
    /// for, and asked by one question at a time.
    threads: Mutex<Option<clarp_kernel::oracle::threads::Memory>>,
    /// The calls that are open, by the phone each is of.
    calls: call::Calls,
    /// The handoffs: calls put through to agents, and back.
    handoffs: handoffs::Handoffs,
}

/// What of the Oracle runs by itself from the start of the Host: the deadlines of handoffs.
pub fn run(app: &App) {
    handoffs::run(app);
}

pub(crate) use call::zone_of_this_machine;
pub(crate) use delegations::{acknowledge_live, handed as live_ask, rows_of as live_rows};
pub(crate) use handoffs::put_through;
pub(crate) use router::asked as route_voice;

/// The agents of this Host, as a contact is held against them. Its janitors are apart from
/// its roster and are not among them: a janitor is no agent a contact names.
fn agents(directory: &Directory) -> Vec<Agent<'_>> {
    let roster = directory.members.iter();
    roster
        .map(|member| {
            let record = &member.record;
            let parent = record.parent_agent_id.as_deref();
            Agent {
                session: &record.session,
                persona: &record.persona,
                archived: record.archived_at_ms.is_some(),
                janitor: false,
                helper: record.role == "helper",
                child: parent.is_some_and(|parent| !parent.is_empty()),
            }
        })
        .collect()
}

/// Keeps one thing of the Oracle among the Host's settings. Nothing is kept as an empty
/// text: what reads it takes that for nothing.
async fn keep(app: &App, key: &str, text: String) -> Result<(), ApiError> {
    Ok(app.fleet.set(vec![(key.to_string(), text)]).await?)
}

/// Default backend for the anonymous internal Oracle primary agent when none is stored.
const DEFAULT_PRIMARY_BACKEND: &str = "claude";

/// Reads the stored internal Oracle primary configuration `(backend, model, effort)`.
fn primary_config(directory: &Directory) -> (String, String, String) {
    let stored_backend = directory
        .setting(PRIMARY_BACKEND_KEY)
        .map(str::trim)
        .filter(|b| !b.is_empty())
        .map(clarp_backend::canonical_id)
        .filter(|b| clarp_backend::by_id(b).is_some())
        .unwrap_or(DEFAULT_PRIMARY_BACKEND)
        .to_string();
    let stored_model = directory
        .setting(PRIMARY_MODEL_KEY)
        .map(str::trim)
        .unwrap_or("")
        .to_string();
    let stored_effort = directory
        .setting(PRIMARY_EFFORT_KEY)
        .map(str::trim)
        .and_then(|e| clarp_kernel::roster::effort(e, clarp_backend::efforts(&stored_backend)))
        .unwrap_or_default();
    (stored_backend, stored_model, stored_effort)
}

/// JSON payload for `GET /oracle/primary` and `POST /oracle/primary`.
fn primary_payload(directory: &Directory) -> Value {
    let (backend, model, effort) = primary_config(directory);
    json!({
        "backend": backend,
        "model": model,
        "effort": effort,
        "anonymous": true,
        "supported": true,
    })
}

/// Lazily provisions the anonymous internal Oracle primary agent (`oracle-internal`) with the
/// current `oracle.primary_*` settings, or synchronizes it if its backend/model/effort changed.
pub(super) async fn ensure_internal_primary(app: &App) -> Result<Arc<Member>, String> {
    let (backend, model, effort) = {
        let directory = app.fleet.directory();
        let cfg = primary_config(&directory);
        if let Some(existing) = directory.oracle_internal()
            && existing.record.backend == cfg.0
            && existing.record.model == cfg.1
            && existing.record.effort == cfg.2
            && existing.record.archived_at_ms.is_none()
        {
            return Ok(existing.clone());
        }
        cfg
    };
    let ensured = app
        .fleet
        .ensure_oracle_internal(backend, model, effort)
        .await
        .map_err(|why| why.0)?;
    if let Err(why) = ensured {
        let msg = match why {
            NotMade::Refused(msg) => msg,
            NotMade::Occupied { session, .. } => format!("session already occupied: {session}"),
            NotMade::Told(told) => told.message,
        };
        return Err(msg);
    }
    app.fleet
        .directory()
        .oracle_internal()
        .cloned()
        .ok_or_else(|| "internal Oracle primary agent unavailable".to_string())
}

/// `GET /oracle/primary`: configuration of the anonymous internal Oracle primary agent.
async fn primary(State(app): State<App>) -> Json<Value> {
    Json(primary_payload(&app.fleet.directory()))
}

/// `POST /oracle/primary` with optional `{"backend", "model", "effort"}`: validates, persists,
/// and immediately applies changes to the internal Oracle agent if already provisioned.
async fn configure_primary(State(app): State<App>, body: Bytes) -> Answered {
    let said = object(&body)?;
    let _turn = app.oracle.turn.lock().await;
    let (cur_backend, cur_model, cur_effort) = primary_config(&app.fleet.directory());

    let backend = match said.get("backend") {
        None => cur_backend,
        Some(Value::String(raw)) => {
            let trimmed = raw.trim();
            if trimmed.is_empty() {
                return Err(ApiError::new(
                    StatusCode::BAD_REQUEST,
                    "backend must not be empty",
                ));
            }
            let canonical = clarp_backend::canonical_id(trimmed);
            if clarp_backend::by_id(canonical).is_none() {
                return Err(ApiError::new(
                    StatusCode::BAD_REQUEST,
                    format!("unknown backend: {canonical}"),
                ));
            }
            canonical.to_string()
        }
        Some(_) => {
            return Err(ApiError::new(
                StatusCode::BAD_REQUEST,
                "backend must be a string",
            ));
        }
    };

    let model = match said.get("model") {
        None => cur_model,
        Some(Value::Null) => String::new(),
        Some(Value::String(raw)) => raw.trim().to_string(),
        Some(_) => {
            return Err(ApiError::new(
                StatusCode::BAD_REQUEST,
                "model must be a string",
            ));
        }
    };

    let valid_efforts = clarp_backend::efforts(&backend);
    let effort = match said.get("effort") {
        None => {
            if cur_effort.is_empty() {
                String::new()
            } else {
                clarp_kernel::roster::effort(&cur_effort, valid_efforts).unwrap_or_default()
            }
        }
        Some(Value::Null) => String::new(),
        Some(Value::String(raw)) => {
            let trimmed = raw.trim();
            if trimmed.is_empty() {
                String::new()
            } else {
                clarp_kernel::roster::effort(trimmed, valid_efforts).ok_or_else(|| {
                    ApiError::new(StatusCode::BAD_REQUEST, "invalid effort for backend")
                })?
            }
        }
        Some(_) => {
            return Err(ApiError::new(
                StatusCode::BAD_REQUEST,
                "effort must be a string",
            ));
        }
    };

    app.fleet
        .set(vec![
            (PRIMARY_BACKEND_KEY.to_string(), backend),
            (PRIMARY_MODEL_KEY.to_string(), model),
            (PRIMARY_EFFORT_KEY.to_string(), effort),
        ])
        .await?;

    let has_internal = app.fleet.directory().oracle_internal().is_some();
    if has_internal && let Err(why) = ensure_internal_primary(&app).await {
        return Err(ApiError::new(StatusCode::INTERNAL_SERVER_ERROR, why));
    }

    Ok(Json(primary_payload(&app.fleet.directory())))
}

/// `GET /oracle/contact`: the contact, held against the agents there are now. One that
/// names no agent any more is let go and said to be stale, once.
async fn contact(State(app): State<App>) -> Answered {
    let _turn = app.oracle.turn.lock().await;
    let directory = app.fleet.directory();
    let kept = directory.setting(CONTACT_KEY).unwrap_or("");
    let (told, let_go) = oracle::contact(kept, &agents(&directory));
    if let_go {
        keep(&app, CONTACT_KEY, String::new()).await?;
        let gone = &told.stale;
        eprintln!(
            "clarp-host: the Oracle's contact is no agent any more oracleContactStale cleared={gone:?}"
        );
    }
    Ok(Json(told.told()))
}

/// `POST /oracle/contact` with `{"session": "<a session, a name, or nothing>"}`: the contact
/// is chosen, or cleared. A name that is no one agent's is refused, and what was kept stays.
async fn choose_contact(State(app): State<App>, body: Bytes) -> Answered {
    let said = object(&body)?;
    let _turn = app.oracle.turn.lock().await;
    let directory = app.fleet.directory();
    let named = said.get("session").unwrap_or(&Value::Null);
    let chosen = oracle::choose_contact(named, &agents(&directory));
    let (told, kept) = chosen.map_err(|why| ApiError::new(StatusCode::CONFLICT, why))?;
    keep(&app, CONTACT_KEY, kept.unwrap_or_default()).await?;
    let session = Some(told.session.as_str()).filter(|session| !session.is_empty());
    let session = session.unwrap_or("-");
    eprintln!("clarp-host: the Oracle's contact is chosen oracleContactSet session={session}");
    Ok(Json(told.told()))
}

/// What is told of the voice a call of the Oracle runs on: the choice a phone made over the
/// owner's file and which provider keys this Host has. The owner's file is read now.
fn voice_told(app: &App, directory: &Directory) -> Value {
    let owners = OwnerFile::new(app.config.speech_keys.clone());
    let file = owners.read().unwrap_or_default();
    let text = |name: &str| owner::text_at(&file, &["oracle", name]);
    let (configured, model, voice) = (
        text("voice_provider"),
        text("gemini_model"),
        text("gemini_voice"),
    );
    let said = owner::voices(&file);
    let eleven_model = text("elevenlabs_model");
    let eleven_voice = text("elevenlabs_voice");
    let voices = Voices {
        kept: directory.setting(VOICE_KEY),
        configured: configured.as_deref(),
        has_gemini_key: owners.key("gemini").is_some(),
        model: model.as_deref().unwrap_or(""),
        voice: voice.as_deref().unwrap_or(""),
        of_oracle: said.gemini_voice_for("Oracle"),
        usual: &said.gemini_voice,
        elevenlabs: eleven_realtime_enabled(&file).then(|| ElevenVoice {
            has_key: OwnerFile::key_from(Some(&file), "elevenlabs").is_some(),
            model: directory
                .setting(ELEVEN_MODEL_KEY)
                .and_then(oracle::eleven_model)
                .or_else(|| eleven_model.as_deref().and_then(oracle::eleven_model))
                .unwrap_or(oracle::ELEVEN_MODELS[0]),
            voice: eleven_voice.as_deref().unwrap_or(oracle::ELEVEN_VOICE),
        }),
    };
    voices.status()
}

/// The release owner enables this only on a Host qualified for the new voice.
fn eleven_realtime_enabled(file: &toml::Table) -> bool {
    file.get("oracle")
        .and_then(|oracle| oracle.get("eleven_realtime_enabled"))
        .and_then(toml::Value::as_bool)
        == Some(true)
}

#[derive(serde::Deserialize)]
struct VoicePicker {
    provider_models: Option<String>,
}

impl VoicePicker {
    fn show(&self, mut choice: Value) -> Value {
        if self.provider_models.as_deref() == Some("1") {
            return choice;
        }
        // Earlier pickers render any effective provider other than Gemini as OpenAI.
        // Keep the actual provider and hide their two-provider control when it cannot
        // represent the current choice. This only projects the settings reply.
        if choice["provider"] == "elevenlabs" {
            choice["available"] = json!(["elevenlabs"]);
        } else if let Some(available) = choice["available"].as_array_mut() {
            available.retain(|provider| provider.as_str() != Some("elevenlabs"));
        }
        if let Some(fields) = choice.as_object_mut() {
            fields.remove("elevenlabs");
        }
        choice
    }
}

/// `GET /oracle/voice-provider`: which voice model a call of the Oracle runs on.
async fn voice(State(app): State<App>, Query(picker): Query<VoicePicker>) -> Json<Value> {
    Json(picker.show(voice_told(&app, &app.fleet.directory())))
}

/// `POST /oracle/voice-provider`: a phone chooses the voice of the calls to come. An invalid
/// Eleven Realtime model is refused before keeping any part of the choice.
async fn choose_voice(
    State(app): State<App>,
    Query(picker): Query<VoicePicker>,
    body: Bytes,
) -> Answered {
    let said = object(&body)?;
    let named = said.get("provider").unwrap_or(&Value::Null);
    let chosen = oracle::choose_voice(named);
    let chosen = chosen.map_err(|why| ApiError::new(StatusCode::BAD_REQUEST, why))?;
    let mut settings = vec![(VOICE_KEY.to_string(), chosen.to_string())];
    if chosen == "elevenlabs"
        && let Some(model) = said.get("model")
    {
        let model = model
            .as_str()
            .and_then(oracle::eleven_model)
            .ok_or_else(|| {
                ApiError::new(StatusCode::BAD_REQUEST, "Unknown Eleven Realtime model")
            })?;
        settings.push((ELEVEN_MODEL_KEY.to_string(), model.to_string()));
    }
    let _turn = app.oracle.turn.lock().await;
    if chosen == "elevenlabs"
        && !OwnerFile::new(app.config.speech_keys.clone())
            .read()
            .as_ref()
            .is_some_and(eleven_realtime_enabled)
    {
        return Err(ApiError::new(
            StatusCode::CONFLICT,
            "Eleven Realtime is disabled on this Host",
        ));
    }
    app.fleet.set(settings).await?;
    let told = voice_told(&app, &app.fleet.directory());
    let (selected, effective) = (&told["selected"], &told["provider"]);
    eprintln!(
        "clarp-host: the Oracle's voice is chosen oracleVoiceProvider selected={selected} \
         effective={effective}"
    );
    Ok(Json(picker.show(told)))
}

/// The model and the voice of the first kind of call, as the Python Host names them where
/// its owner wrote nothing else. This Host holds no call of that kind.
const FIRST_KIND: (&str, &str) = ("gpt-realtime-2.1", "cedar");

/// `GET /oracle/status`: what calls of the Oracle this Host can hold.
///
/// The calls of the second kind (`GET /oracle/v2`) are built: they go on in the thread of
/// their owner and contact, begin anew where that is asked, and go to the contact alone
/// where that is asked. Routing requires the owner's OpenAI key.
/// The owner can select another provider when its key is present. Podcast detours, the
/// first kind of call, WebRTC and the other engine of the second kind are not built,
/// and nothing of them is claimed.
async fn status(State(app): State<App>) -> Json<Value> {
    let key = app.ears.key("openai").is_some();
    // The model is the one a call opens with (`app.config.live_model`): one value, one place.
    let (model, voice) = (app.config.live_model, oracle::voice::voice());
    let choice = voice_told(&app, &app.fleet.directory());
    let selected = &choice[choice["provider"].as_str().unwrap_or_default()];
    Json(json!({
        "available": false,
        "internal_primary": true,
        "model": FIRST_KIND.0,
        "voice": FIRST_KIND.1,
        "transport": "clarp-websocket-proxy",
        "webrtc": false,
        "v2": {
            "context_memory": true,
            "context_reset": true,
            "direct_contact": true,
            "direct_contact_available": key,
            "internal_primary": true,
            "available": key,
            "model": selected["model"].as_str().unwrap_or(model),
            "voice": selected["voice"].as_str().unwrap_or(voice),
            "podcast": false,
            "podcast_history": false,
            "voice_provider": choice["provider"],
            "voice_providers": choice["available"],
        },
        "v2_tinkered": {
            "context_memory": false,
            "context_reset": false,
            "direct_contact": false,
            "direct_contact_available": false,
            "available": false,
            "model": model,
            "voice": voice,
            "mode": "api",
            "webrtc": false,
            "router": "api",
            "podcast": false,
            "podcast_history": false,
        },
    }))
}

pub fn routes() -> Router<App> {
    Router::new()
        .route("/oracle/status", get(status))
        .route("/oracle/contact", get(contact).post(choose_contact))
        .route("/oracle/primary", get(primary).post(configure_primary))
        .route("/oracle/voice-provider", get(voice).post(choose_voice))
        .merge(delegations::routes())
        .merge(handoffs::routes())
        .merge(call::routes())
}

/// Read the same fleet status or transcript the Oracle would show. The live
/// call has already selected this session from its own frozen team.
pub(crate) async fn live_read(
    app: &App,
    principal: &str,
    tool: &str,
    session: &str,
    limit: usize,
) -> Value {
    tools::execute(
        app,
        (principal, ""),
        (tool, &json!({"agent":session,"limit":limit}), ""),
    )
    .await
    .receipt
    .unwrap_or_else(|| json!({"error":"agent not running"}))
}
