//! SOLID port trait and concrete `App` adapter for the Voice Catalog & Events HTTP router.

use std::collections::HashMap;

use axum::body::Bytes;
use axum::extract::{Extension, Query, RawQuery, State};
use axum::http::{HeaderMap, StatusCode, Uri};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use clarp_voice::profile::SpeechSettingsError;
use futures_util::future::BoxFuture;
use serde_json::{Map, Value};

use super::{
    agent_voice, bad, cartesia_preview, cartesia_voices, catalog, choose_validated,
    controller_narration, engines_told, legacy_preview, preview, settings_voices, timeline,
    voice_events_store,
};
use crate::edge::{ApiError, App, Presented, Principal};
use crate::voice::BUILT;
use crate::voice::central::{self, ENGINE};

/// Narrow port backing `/voice-catalog`, `/tts/providers`, `/voices`, `/agent-voice`,
/// `/voice-preview`, `/cartesia-voices`, `/controller-narration`, `/cartesia-voice-preview`,
/// `/preview`, `/voice-events`, and `/voice-events/utterances`.
pub trait VoiceCatalogPort: Clone + Send + Sync + 'static {
    fn now_ms(&self) -> i64;
    fn google_refusal(&self) -> BoxFuture<'_, Option<&'static str>>;
    fn catalog(&self, query: HashMap<String, String>, headers: HeaderMap)
        -> BoxFuture<'_, Response>;
    fn engines_status(&self) -> BoxFuture<'_, Value>;
    fn save_provider_selection(
        &self,
        changes: Vec<(String, String)>,
    ) -> BoxFuture<'_, Result<Value, ApiError>>;
    fn settings_voices(&self, current: String) -> BoxFuture<'_, Value>;
    fn assign_agent_voice(
        &self,
        principal: Principal,
        headers: HeaderMap,
        session: String,
        voice_id: String,
        provider: String,
    ) -> BoxFuture<'_, Result<Response, ApiError>>;
    fn preview(
        &self,
        query: HashMap<String, String>,
        headers: HeaderMap,
    ) -> BoxFuture<'_, Response>;
    fn cartesia_voices(
        &self,
        query: HashMap<String, String>,
        headers: HeaderMap,
    ) -> BoxFuture<'_, Result<Response, ApiError>>;
    fn controller_narration(&self, text: String, headers: HeaderMap) -> BoxFuture<'_, Response>;
    fn cartesia_preview(
        &self,
        query: HashMap<String, String>,
        headers: HeaderMap,
    ) -> BoxFuture<'_, Response>;
    fn legacy_preview(
        &self,
        session: String,
        voice: String,
        text: String,
    ) -> BoxFuture<'_, Result<Value, ApiError>>;
    fn preview_as(
        &self,
        session: String,
        voice: String,
        text: String,
        _allow_managed: bool,
    ) -> BoxFuture<'_, Result<Value, ApiError>> {
        self.legacy_preview(session, voice, text)
    }
    fn append_voice_events(
        &self,
        rows: Vec<Value>,
        offset: Option<i64>,
    ) -> BoxFuture<'_, Result<Value, ApiError>>;
    fn voice_timeline(
        &self,
        raw_query: Option<String>,
        grouped: bool,
    ) -> BoxFuture<'_, Result<Value, ApiError>>;
}

impl VoiceCatalogPort for App {
    fn now_ms(&self) -> i64 {
        self.clock.now_ms()
    }

    fn google_refusal(&self) -> BoxFuture<'_, Option<&'static str>> {
        Box::pin(async move { self.mouth.google_refusal().await })
    }

    fn catalog(
        &self,
        query: HashMap<String, String>,
        headers: HeaderMap,
    ) -> BoxFuture<'_, Response> {
        Box::pin(catalog(State(self.clone()), Query(query), headers))
    }

    fn engines_status(&self) -> BoxFuture<'_, Value> {
        Box::pin(async move { engines_told(State(self.clone())).await.0 })
    }

    fn save_provider_selection(
        &self,
        changes: Vec<(String, String)>,
    ) -> BoxFuture<'_, Result<Value, ApiError>> {
        Box::pin(choose_validated(self.clone(), changes))
    }

    fn settings_voices(&self, current: String) -> BoxFuture<'_, Value> {
        Box::pin(async move {
            let mut map = HashMap::new();
            if !current.is_empty() {
                map.insert("for".to_string(), current);
            }
            settings_voices(State(self.clone()), Query(map)).await.0
        })
    }

    fn assign_agent_voice(
        &self,
        principal: Principal,
        headers: HeaderMap,
        session: String,
        voice_id: String,
        provider: String,
    ) -> BoxFuture<'_, Result<Response, ApiError>> {
        Box::pin(agent_voice(
            self.clone(),
            principal,
            headers,
            session,
            voice_id,
            provider,
        ))
    }

    fn preview(
        &self,
        query: HashMap<String, String>,
        headers: HeaderMap,
    ) -> BoxFuture<'_, Response> {
        Box::pin(preview(State(self.clone()), Query(query), headers))
    }

    fn cartesia_voices(
        &self,
        query: HashMap<String, String>,
        headers: HeaderMap,
    ) -> BoxFuture<'_, Result<Response, ApiError>> {
        Box::pin(cartesia_voices(State(self.clone()), Query(query), headers))
    }

    fn controller_narration(&self, text: String, headers: HeaderMap) -> BoxFuture<'_, Response> {
        Box::pin(controller_narration(self.clone(), text, headers))
    }

    fn cartesia_preview(
        &self,
        query: HashMap<String, String>,
        headers: HeaderMap,
    ) -> BoxFuture<'_, Response> {
        Box::pin(cartesia_preview(State(self.clone()), Query(query), headers))
    }

    fn legacy_preview(
        &self,
        session: String,
        voice: String,
        text: String,
    ) -> BoxFuture<'_, Result<Value, ApiError>> {
        self.preview_as(session, voice, text, false)
    }

    fn preview_as(
        &self,
        session: String,
        voice: String,
        text: String,
        allow_managed: bool,
    ) -> BoxFuture<'_, Result<Value, ApiError>> {
        Box::pin(legacy_preview(
            self.clone(),
            session,
            voice,
            text,
            allow_managed,
        ))
    }

    fn append_voice_events(
        &self,
        rows: Vec<Value>,
        offset: Option<i64>,
    ) -> BoxFuture<'_, Result<Value, ApiError>> {
        Box::pin(voice_events_store(self.clone(), rows, offset))
    }

    fn voice_timeline(
        &self,
        raw_query: Option<String>,
        grouped: bool,
    ) -> BoxFuture<'_, Result<Value, ApiError>> {
        Box::pin(async move { timeline(self.clone(), raw_query, grouped).await.map(|j| j.0) })
    }
}

async fn h_catalog<P: VoiceCatalogPort>(
    State(port): State<P>,
    Query(asked): Query<HashMap<String, String>>,
    headers: HeaderMap,
) -> Response {
    port.catalog(asked, headers).await
}

async fn h_engines<P: VoiceCatalogPort>(State(port): State<P>) -> Json<Value> {
    Json(port.engines_status().await)
}

fn can_manage(
    principal: Option<Extension<Principal>>,
    presented: Option<Extension<Presented>>,
    headers: &HeaderMap,
) -> bool {
    matches!((principal, presented), (Some(Extension(p)), Some(Extension(source)))
        if central::allowed(&p, source, headers))
}

async fn h_choose<P: VoiceCatalogPort>(
    State(port): State<P>,
    principal: Option<Extension<Principal>>,
    presented: Option<Extension<Presented>>,
    headers: HeaderMap,
    body: Bytes,
) -> Result<Json<Value>, ApiError> {
    let data: Value = serde_json::from_slice(&body).map_err(|_| bad("bad json"))?;
    let is_managed = |key: &str| {
        data[key]
            .as_str()
            .is_some_and(|v| v.trim().eq_ignore_ascii_case(ENGINE))
    };
    if is_managed("fallback") {
        return Err(bad("managed speech cannot be a fallback"));
    }
    if is_managed("provider") {
        if !can_manage(principal, presented, &headers) {
            return Err(ApiError::new(
                StatusCode::FORBIDDEN,
                "full device bearer required",
            ));
        }
        let selected = clarp_voice::profile::validate_provider_selection(&data, None, &[ENGINE])
            .map_err(|_| bad("managed speech requires no fallback"))?;
        return port
            .save_provider_selection(selected.into_directory_changes())
            .await
            .map(Json);
    }
    let google_refusal = port.google_refusal().await;
    let validated =
        clarp_voice::profile::validate_provider_selection(&data, google_refusal, &BUILT).map_err(
            |err| match err {
                SpeechSettingsError::Conflict(code) => ApiError::new(StatusCode::CONFLICT, code),
                SpeechSettingsError::BadRequest(msg) => bad(msg),
            },
        )?;
    port.save_provider_selection(validated.into_directory_changes())
        .await
        .map(Json)
}

async fn h_settings_voices<P: VoiceCatalogPort>(
    State(port): State<P>,
    Query(asked): Query<HashMap<String, String>>,
) -> Json<Value> {
    let current = asked.get("for").map_or("", |s| s.trim()).to_string();
    Json(port.settings_voices(current).await)
}

async fn h_agent_voice<P: VoiceCatalogPort>(
    State(port): State<P>,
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
    let session = crate::edge::body_text(&said, "session")?.to_string();
    let voice = crate::edge::body_text(&said, "voice_id")?.to_string();
    let raw_provider = crate::edge::body_text(&said, "provider")?.to_string();
    if session.is_empty() || voice.is_empty() {
        return Err(bad("session and voice_id required"));
    }
    port.assign_agent_voice(principal, headers, session, voice, raw_provider)
        .await
}

async fn h_preview<P: VoiceCatalogPort>(
    State(port): State<P>,
    principal: Option<Extension<Principal>>,
    presented: Option<Extension<Presented>>,
    Query(asked): Query<HashMap<String, String>>,
    headers: HeaderMap,
) -> Response {
    if asked
        .get("provider")
        .is_some_and(|p| p.trim().eq_ignore_ascii_case(ENGINE))
        && !can_manage(principal, presented, &headers)
    {
        return ApiError::new(StatusCode::FORBIDDEN, "full device bearer required").into_response();
    }
    port.preview(asked, headers).await
}

async fn h_cartesia_voices<P: VoiceCatalogPort>(
    State(port): State<P>,
    Query(asked): Query<HashMap<String, String>>,
    headers: HeaderMap,
) -> Result<Response, ApiError> {
    port.cartesia_voices(asked, headers).await
}

async fn h_controller_narration<P: VoiceCatalogPort>(
    State(port): State<P>,
    uri: Uri,
    headers: HeaderMap,
) -> Response {
    let Some(text) = clarp_kernel::controller_narration::text(uri.query().unwrap_or_default())
    else {
        return ApiError::plain(
            StatusCode::BAD_REQUEST,
            "text required (at most 240 characters)",
        )
        .into_response();
    };
    port.controller_narration(text, headers).await
}

async fn h_cartesia_preview<P: VoiceCatalogPort>(
    State(port): State<P>,
    Query(asked): Query<HashMap<String, String>>,
    headers: HeaderMap,
) -> Response {
    port.cartesia_preview(asked, headers).await
}

async fn h_legacy_preview<P: VoiceCatalogPort>(
    State(port): State<P>,
    principal: Option<Extension<Principal>>,
    presented: Option<Extension<Presented>>,
    headers: HeaderMap,
    body: Bytes,
) -> Result<Json<Value>, ApiError> {
    let data = crate::personas::object(&body)?;
    let voice = crate::edge::body_text(&data, "voice_id")?.to_string();
    let text = crate::edge::body_text(&data, "text")?;
    let session = crate::edge::body_text(&data, "session")?.to_string();
    if voice.is_empty() {
        return Err(bad("voice_id required"));
    }
    let text = if text.is_empty() {
        clarp_voice::preview::LEGACY_PREVIEW_DEFAULT_TEXT
    } else {
        text
    };
    let clipped =
        clarp_kernel::python::first(text, clarp_voice::preview::LEGACY_PREVIEW_MAX_CHARS).into();
    port.preview_as(
        session,
        voice,
        clipped,
        can_manage(principal, presented, &headers),
    )
    .await
    .map(Json)
}

async fn h_voice_events<P: VoiceCatalogPort>(
    State(port): State<P>,
    body: Bytes,
) -> Result<Json<Value>, ApiError> {
    let data = Value::Object(crate::personas::object(&body)?);
    let batch =
        clarp_kernel::voice_timeline::batch(&data, port.now_ms()).map_err(|(code, why)| {
            ApiError::new(
                StatusCode::from_u16(code).unwrap_or(StatusCode::BAD_REQUEST),
                why,
            )
        })?;
    port.append_voice_events(batch.rows, batch.offset)
        .await
        .map(Json)
}

async fn h_event_rows<P: VoiceCatalogPort>(
    State(port): State<P>,
    RawQuery(query): RawQuery,
) -> Result<Json<Value>, ApiError> {
    port.voice_timeline(query, false).await.map(Json)
}

async fn h_utterance_rows<P: VoiceCatalogPort>(
    State(port): State<P>,
    RawQuery(query): RawQuery,
) -> Result<Json<Value>, ApiError> {
    port.voice_timeline(query, true).await.map(Json)
}

/// Generic SOLID router for voice catalog, provider settings, previews, and voice timeline.
pub fn routes_for<P: VoiceCatalogPort>() -> Router<P> {
    Router::new()
        .route("/voice-catalog", get(h_catalog::<P>))
        .route(
            "/tts/providers",
            get(h_engines::<P>).post(h_choose::<P>),
        )
        .route("/voices", get(h_settings_voices::<P>))
        .route("/agent-voice", post(h_agent_voice::<P>))
        .route("/voice-preview", get(h_preview::<P>))
        .route("/cartesia-voices", get(h_cartesia_voices::<P>))
        .route("/controller-narration", get(h_controller_narration::<P>))
        .route("/cartesia-voice-preview", get(h_cartesia_preview::<P>))
        .route("/preview", post(h_legacy_preview::<P>))
        .route(
            "/voice-events",
            get(h_event_rows::<P>).post(h_voice_events::<P>),
        )
        .route("/voice-events/utterances", get(h_utterance_rows::<P>))
}
