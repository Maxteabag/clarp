//! HTTP routes for `/audio/*` and `/clips/*`.

use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use axum::body::Bytes;
use axum::extract::{Path, Query, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::Response;
use axum::routing::{get, post};
use axum::{Json, Router};
use clarp_kernel::python;
use clarp_kernel::said;
use clarp_kernel::spoken::{self, Line, LineState, Meant};
use serde_json::{Map, Value, json};
use tokio::time::Instant;

use super::herald::add_opening_tag;
use super::preview::{Preview, preview_not_modified};
use super::serve::{
    as_it_grows, attach_cache_headers, clip_named, clip_of, no_such_clip_response,
    part_as_it_grows, plain, send_clip_async, send_clip_bytes, send_file_async,
};
use super::{AUDIO_IMMUTABLE_CACHE, Made, PHRASE_IMMUTABLE_CACHE, WAITS, etag_matches};
use crate::agent::View;
use crate::edge::{ApiError, App};
use crate::fleet::{AgentRecord, Directory, Member};
use crate::media::header_text;
use crate::wire;

// ---- the routes -------------------------------------------------------------------------------

pub fn routes() -> Router<App> {
    Router::new()
        .route("/audio/", get(nothing_named))
        .route("/audio/{*name}", get(audio))
        .route("/clips/ack", post(ack))
        .route("/clips/recoverable", get(recoverable))
        .route("/clips/message", get(of_message))
        .route("/clips/{clip}/stream", get(clip_stream))
        .route("/clips/{clip}/complete.mp3", get(clip_complete))
}

async fn nothing_named() -> Response {
    plain(StatusCode::FORBIDDEN, "forbidden")
}

/// `GET /audio/<name>`: a clip by the name of its file. One that is being made is sent as
/// it grows; one that is whole is sent as a file, in parts when a player asks for parts.
async fn audio(State(app): State<App>, Path(name): Path<String>, headers: HeaderMap) -> Response {
    // Nothing outside the place where clips are kept is anybody's to fetch.
    if matches!(name.as_str(), "" | ".") || name.split('/').any(|part| part == "..") {
        return plain(StatusCode::FORBIDDEN, "forbidden");
    }
    if name.contains(['/', '\0']) {
        return plain(StatusCode::NOT_FOUND, "not found");
    }
    let range = header_text(&headers, "range");
    if clarp_kernel::router::phrases::blob_name(&name) {
        return match app.router.phrases.audio(&app, &name).await {
            Some(bytes) => {
                if range.is_empty() && etag_matches(&headers, &name) {
                    return preview_not_modified(&name, PHRASE_IMMUTABLE_CACHE);
                }
                Preview::Temporary(bytes.into()).send_tagged(&range, &name, PHRASE_IMMUTABLE_CACHE)
            }
            None => plain(StatusCode::NOT_FOUND, "not found"),
        };
    }
    if let Some(growing) = app.mouth.growing_named(&name) {
        return as_it_grows(growing);
    }
    if let Some((bytes, etag)) = app.mouth.recent_by_name(&name) {
        if range.is_empty()
            && let Some(tag) = etag.as_deref()
            && etag_matches(&headers, tag)
        {
            return preview_not_modified(tag, AUDIO_IMMUTABLE_CACHE);
        }
        return match etag.as_deref() {
            Some(tag) => Preview::Temporary(bytes).send_tagged(&range, tag, AUDIO_IMMUTABLE_CACHE),
            None => {
                let mut response = Preview::Temporary(bytes).send(&range);
                attach_cache_headers(&mut response, None, Some(AUDIO_IMMUTABLE_CACHE));
                response
            }
        };
    }
    send_file_async(
        app.mouth.audio.join(&name),
        range,
        Some(&headers),
        Some(AUDIO_IMMUTABLE_CACHE),
    )
    .await
}

/// `GET /clips/<number>/stream`: a clip by its number, in the shape the player asks for.
/// While it is being made: as a stream, or the part that was asked for as far as the clip
/// has come. Once it is over: its file.
async fn clip_stream(
    State(app): State<App>,
    Path(clip): Path<String>,
    headers: HeaderMap,
) -> Response {
    let Some(number) = python::int(&clip) else {
        return plain(StatusCode::BAD_REQUEST, "bad clip id");
    };
    // A number no clip has is no clip.
    let clip = u64::try_from(number).ok();
    let range = said::clip_range(&header_text(&headers, "range"));
    let growing = clip.and_then(|clip| app.mouth.growing(clip));
    if let Some(growing) = &growing {
        match growing.now().made {
            Made::Making => {
                return match range {
                    Some(range) => part_as_it_grows(growing.clone(), range).await,
                    None => as_it_grows(growing.clone()),
                };
            }
            Made::Whole => {
                if let Some(bytes) = growing.whole_mem() {
                    return send_clip_bytes(bytes, range);
                }
            }
            Made::Failed => {}
        }
    }
    if let Some(bytes) = clip.and_then(|clip| app.mouth.recent_by_clip(clip)) {
        return send_clip_bytes(bytes, range);
    }
    let path = growing.map(|growing| growing.path.clone()).or_else(|| {
        let (_, line) = clip_of(&app.fleet.directory(), clip?)?;
        Some(app.mouth.audio.join(line.clip?))
    });
    match path {
        Some(path) => send_clip_async(path, range).await,
        None => no_such_clip_response(),
    }
}

/// `GET /clips/<number>/complete.mp3`: the whole clip, once it is whole. A player that
/// cannot play a stream asks here and waits.
async fn clip_complete(
    State(app): State<App>,
    Path(clip): Path<String>,
    headers: HeaderMap,
) -> Response {
    let Some(number) = python::int(&clip) else {
        return plain(StatusCode::BAD_REQUEST, "bad clip id");
    };
    let Ok(clip) = u64::try_from(number) else {
        return plain(StatusCode::NOT_FOUND, "not found");
    };
    let range = header_text(&headers, "range");
    if let Some(bytes) = app.mouth.recent_by_clip(clip) {
        return Preview::Temporary(bytes).send(&range);
    }
    let until = Instant::now() + WAITS;
    loop {
        if let Some(growing) = app.mouth.growing(clip) {
            let mut heard = growing.progress.subscribe();
            let over = heard.wait_for(|progress| progress.made != Made::Making);
            let made = match tokio::time::timeout_at(until, over).await {
                Ok(Ok(progress)) => progress.made,
                _ => Made::Making,
            };
            return match made {
                Made::Whole => {
                    if let Some(bytes) = growing.whole_mem() {
                        return Preview::Temporary(bytes).send(&range);
                    }
                    send_file_async(growing.path.clone(), range, None, None).await
                }
                Made::Failed => plain(StatusCode::GONE, "clip failed"),
                Made::Making => plain(StatusCode::GATEWAY_TIMEOUT, "clip not complete"),
            };
        }
        if let Some(bytes) = app.mouth.recent_by_clip(clip) {
            return Preview::Temporary(bytes).send(&range);
        }
        let Some((_, line)) = clip_of(&app.fleet.directory(), clip) else {
            return plain(StatusCode::NOT_FOUND, "not found");
        };
        let whole = match line.state {
            LineState::Failed => return plain(StatusCode::GONE, "clip failed"),
            LineState::Spoken => line.clip.map(|name| app.mouth.audio.join(name)),
            _ => None,
        };
        if let Some(path) = whole
            && tokio::fs::metadata(&path)
                .await
                .is_ok_and(|meta| meta.is_file())
        {
            return send_file_async(path, range, None, None).await;
        }
        if Instant::now() >= until {
            return plain(StatusCode::GATEWAY_TIMEOUT, "clip not complete");
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

fn bad(why: &str) -> ApiError {
    ApiError::new(StatusCode::BAD_REQUEST, why)
}

/// `POST /clips/ack` with `{clip_id, url, status, error}`: an app says what became of a
/// clip in its hands: it has it, it holds it back, it plays it, it played it, it could not.
async fn ack(State(app): State<App>, body: Bytes) -> Result<Json<Value>, ApiError> {
    // No body at all is an empty one, as the Python Host reads it.
    let said: Map<String, Value> = if body.is_empty() {
        Map::new()
    } else {
        match serde_json::from_slice(&body) {
            Ok(Value::Object(said)) => said,
            _ => return Err(bad("bad json")),
        }
    };
    let status = crate::edge::body_text(&said, "status")?;
    let meant = spoken::clip_meant(said.get("clip_id")).map_err(|_| bad("bad clip_id"))?;
    let url = crate::edge::body_text(&said, "url")?;
    let error = crate::edge::body_text(&said, "error")?;
    let error = (!error.is_empty()).then_some(error);
    if !spoken::PLAYED.contains(&status) {
        return Err(bad("bad status"));
    }
    let directory = app.fleet.directory();
    let found = match meant {
        Meant::Clip(clip) => clip_of(&directory, clip),
        // By the name at the end of its address.
        Meant::ByAddress => match url.rsplit('/').next() {
            Some(name) if !name.is_empty() => clip_named(&directory, name),
            _ => None,
        },
        Meant::NoClip => None,
    };
    let played_event = match status {
        "play-start" => Some("play_start"),
        "play-ok" => Some("play_end"),
        "play-fail" => Some("play_fail"),
        _ => None,
    };
    let identity = if matches!(meant, Meant::Clip(_)) {
        found
            .as_ref()
            .map(|(m, line)| (m.record.session.clone(), line.trace_id.clone()))
    } else {
        None
    };
    let updated = match found.and_then(|(member, line)| Some((member, line.clip_id?, line))) {
        Some((member, clip, line)) => {
            let agent = &member.record.agent_id;
            let turn = line.turn;
            app.audio
                .playback(&app)
                .await?
                .record(
                    agent.clone(),
                    member.agent.clone(),
                    line,
                    status.to_string(),
                    error.map(str::to_string),
                    app.clock.now_ms(),
                )
                .await?;
            crate::audio::said(&app, agent, clip, turn, status).await;
            true
        }
        None => false,
    };
    if let Some(event) = played_event {
        let trace = said
            .get("trace_id")
            .filter(|v| clarp_kernel::python::truthy(v))
            .cloned()
            .unwrap_or_else(|| json!(identity.as_ref().and_then(|(_, t)| t.as_ref())));
        crate::voice_timeline::record(
            &app,
            event,
            json!({"trace_id":trace,"session":identity.as_ref().map(|(s,_)|s),
            "detail":{"clip_id":said.get("clip_id").and_then(|v| v.as_i64().or_else(||v.as_str()?.parse().ok())),"url":(!url.is_empty()).then_some(url),"error":error}}),
        );
    }
    Ok(Json(json!({ "ok": true, "updated": updated })))
}

/// The clips of the agents a request is about, with whose they are: every agent's, or one
/// session's.
fn lines_of(directory: &Directory, session: &str) -> Vec<(Arc<Member>, Arc<View>)> {
    if !session.is_empty() {
        return directory
            .by_session(session)
            .map(|member| vec![(member.clone(), member.agent.view())])
            .unwrap_or_default();
    }
    directory
        .members
        .iter()
        .map(|member| (member.clone(), member.agent.view()))
        .collect()
}

/// `GET /clips/recoverable?session=`: the clips an app may have missed, as they were
/// announced. An app that was not listening asks when it listens again.
async fn recoverable(
    State(app): State<App>,
    Query(asked): Query<HashMap<String, String>>,
) -> Result<Json<Value>, ApiError> {
    let session = asked.get("session").map_or("", |session| session.trim());
    let directory = app.fleet.directory();
    let views = lines_of(&directory, session);
    let clips: Vec<(&AgentRecord, &Line)> = views
        .iter()
        .flat_map(|(member, view)| {
            let lines = view.speech.lines().iter();
            lines.map(move |line| (&member.record, line))
        })
        .filter(|(_, line)| line.clip_id.is_some())
        .collect();
    let receipts = app.audio.playback_if_kept(&app).await;
    let shown: Vec<_> = clips
        .iter()
        .map(|(record, line)| {
            receipts.map_or(std::borrow::Cow::Borrowed(*line), |book| {
                book.shown(&record.agent_id, line)
            })
        })
        .collect();
    let lines: Vec<&Line> = shown.iter().map(AsRef::as_ref).collect();
    let mut opening_cache: HashMap<(String, u64), Option<Value>> = HashMap::new();
    let mut events = Vec::new();
    for place in spoken::offered_again(&lines, app.clock.now_ms()) {
        let (record, line) = clips[place];
        if let Some(mut event) = wire::audio_of(record, line) {
            let key = (record.agent_id.clone(), line.turn);
            if !opening_cache.contains_key(&key) {
                let fetched = app
                    .mouth
                    .opening_audio(&record.agent_id, line.turn)
                    .await
                    .ok()
                    .flatten();
                opening_cache.insert(key.clone(), fetched);
            }
            if let Some(Some(tag)) = opening_cache.get(&key) {
                add_opening_tag(&mut event, tag);
            }
            events.push(event);
        }
    }
    Ok(Json(json!({ "events": events })))
}

/// `GET /clips/message?session=&message_id=`: the clips of one reply, to be played again.
/// All of what the reply said aloud, or nothing: half of it is never played.
async fn of_message(
    State(app): State<App>,
    Query(asked): Query<HashMap<String, String>>,
) -> Result<Json<Value>, ApiError> {
    let given = |name: &str| asked.get(name).map_or("", |value| value.trim());
    let (session, message) = (given("session"), given("message_id"));
    let too_long = session.chars().count() > 256 || message.chars().count() > 1024;
    if session.is_empty() || message.is_empty() || too_long {
        return Err(bad("session and message_id required"));
    }
    let unavailable = || {
        ApiError::new(
            StatusCode::NOT_FOUND,
            "Retained audio is unavailable for this message",
        )
    };
    let member = app.member(session).ok_or_else(unavailable)?;
    let view = member.agent.view();
    let lines: Vec<&Line> = view.speech.of_reply(message).collect();
    if lines.is_empty() || lines.len() > 128 {
        return Err(unavailable());
    }
    let mut paths = Vec::with_capacity(lines.len());
    for line in &lines {
        if line.state != LineState::Spoken {
            return Err(unavailable());
        }
        let Some(name) = line.clip.as_ref() else {
            return Err(unavailable());
        };
        paths.push(app.mouth.audio.join(name));
    }
    let all_kept = tokio::task::spawn_blocking(move || paths.iter().all(|path| path.is_file()))
        .await
        .unwrap_or(false);
    if !all_kept {
        return Err(unavailable());
    }
    let mut opening_cache: HashMap<u64, Option<Value>> = HashMap::new();
    let mut events = Vec::with_capacity(lines.len());
    for line in lines {
        let mut event = wire::audio_kept(&member.record, line).ok_or_else(unavailable)?;
        if let std::collections::hash_map::Entry::Vacant(entry) = opening_cache.entry(line.turn) {
            let fetched = app
                .mouth
                .opening_audio(&member.record.agent_id, line.turn)
                .await
                .ok()
                .flatten();
            entry.insert(fetched);
        }
        if let Some(Some(tag)) = opening_cache.get(&line.turn) {
            add_opening_tag(&mut event, tag);
        }
        events.push(event);
    }
    Ok(Json(json!({ "events": events })))
}
