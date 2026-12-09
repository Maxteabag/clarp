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

/// Reads the stored internal Oracle primary configuration `(backend, model, effort)`.
fn primary_config(directory: &Directory) -> clarp_oracle::PrimaryConfig {
    clarp_oracle::resolve_primary_config(
        directory.setting(PRIMARY_BACKEND_KEY),
        directory.setting(PRIMARY_MODEL_KEY),
        directory.setting(PRIMARY_EFFORT_KEY),
        clarp_backend::canonical_id,
        |b| clarp_backend::by_id(b).is_some(),
        |backend, effort| clarp_kernel::roster::effort(effort, clarp_backend::efforts(backend)),
    )
}

/// JSON payload for `GET /oracle/primary` and `POST /oracle/primary`.
fn primary_payload(directory: &Directory) -> Value {
    clarp_oracle::primary_payload(&primary_config(directory))
}

/// Lazily provisions the anonymous internal Oracle primary agent (`oracle-internal`) with the
/// current `oracle.primary_*` settings, or synchronizes it if its backend/model/effort changed.
pub(super) async fn ensure_internal_primary(app: &App) -> Result<Arc<Member>, String> {
    let cfg = {
        let directory = app.fleet.directory();
        let cfg = primary_config(&directory);
        if let Some(existing) = directory.oracle_internal()
            && existing.record.backend == cfg.backend
            && existing.record.model == cfg.model
            && existing.record.effort == cfg.effort
            && existing.record.archived_at_ms.is_none()
        {
            return Ok(existing.clone());
        }
        cfg
    };
    let ensured = app
        .fleet
        .ensure_oracle_internal(cfg.backend, cfg.model, cfg.effort)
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
    let current = primary_config(&app.fleet.directory());
    let updated = clarp_oracle::validate_primary_update(
        &current,
        &said,
        clarp_backend::canonical_id,
        |b| clarp_backend::by_id(b).is_some(),
        |backend, effort| clarp_kernel::roster::effort(effort, clarp_backend::efforts(backend)),
    )
    .map_err(|err| ApiError::new(StatusCode::BAD_REQUEST, err.message))?;

    app.fleet
        .set(vec![
            (PRIMARY_BACKEND_KEY.to_string(), updated.backend),
            (PRIMARY_MODEL_KEY.to_string(), updated.model),
            (PRIMARY_EFFORT_KEY.to_string(), updated.effort),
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
    fn show(&self, choice: Value) -> Value {
        clarp_oracle::project_voice_picker(self.provider_models.as_deref(), choice)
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

/// `GET /oracle/status`: what calls of the Oracle this Host can hold.
async fn status(State(app): State<App>) -> Json<Value> {
    let has_openai_key = app.ears.key("openai").is_some();
    let voice_choice = voice_told(&app, &app.fleet.directory());
    Json(clarp_oracle::build_status_payload(
        &clarp_oracle::StatusContractInput {
            has_openai_key,
            live_model: app.config.live_model,
            default_voice: oracle::voice::voice(),
            voice_choice: &voice_choice,
        },
    ))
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
