use std::sync::Arc;

use axum::body::{Body, Bytes};
use axum::extract::{MatchedPath, Request, State};
use axum::http::{StatusCode, header};
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};
use futures_util::StreamExt;
use serde_json::{Value, json};

use super::{REFUSED, Reader, Withheld, reader_of, refused};
use crate::edge::{App, Principal};
use crate::fleet::Member;

// ---- the routes ----------------------------------------------------------------------------------

/// What a route answers, for the guard.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Class {
    /// No agent's words.
    NoWords,
    /// Agents' words. Refused where the request names a withheld agent (its `session` or
    /// `agent_id`, or what [`Names`] adds); otherwise every object of a withheld agent in its
    /// JSON answer is blanked.
    Words(Names),
    /// A stream of events: every event of a withheld agent is blanked.
    Stream,
    /// Surfaces whose answer cannot be blanked (files, terminals, recordings, sound, sockets):
    /// given where the read names only agents the reader may read (by what [`Names`] says), and
    /// otherwise refused while one agent's words are withheld from the reader.
    OwnerOnly(Names),
}

/// What else names the agent a route of words is about.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Names {
    /// Its query alone.
    Query,
    /// The path's segment at this place (from 0, after the first `/`): a session or an id.
    Segment(usize),
    /// The path's segment at this place is an artifact's id: the agent that made it.
    Artifact(usize),
    /// The query's `plan_id`: the agent whose goal it is.
    Plan,
    /// The path's segment at this place is a clip's number: the agent whose speech it is.
    Clip(usize),
    /// The path's segment at this place is a gallery asset's id: the chat it was shown in.
    Media(usize),
    /// Nothing: the route cannot say whose words it serves.
    Nobody,
}

use Class::{NoWords, OwnerOnly, Stream, Words};
use Names::{Artifact, Clip, Media, Nobody, Plan, Query, Segment};

/// Every route a `GET` reaches, by the path it is declared with, and what it answers.
pub const CLASSES: &[(&str, Class)] = &[
    ("/", NoWords),
    ("/agent-conversations", Words(Query)),
    ("/agent-file", OwnerOnly(Query)),
    ("/agent-files", OwnerOnly(Query)),
    ("/agent-goal", Words(Query)),
    ("/agent-heartbeat/status", Words(Query)),
    ("/agent-helper-state", NoWords),
    ("/agent-model-options", NoWords),
    ("/agent-portrait-generation", NoWords),
    ("/agent-portraits", NoWords),
    ("/agent-portraits/{id}/content", NoWords),
    ("/agent-schedules", Words(Query)),
    ("/agent-transit", Words(Query)),
    ("/agents/archived", Words(Query)),
    ("/agents/snapshot", Words(Query)),
    // One agent's row: blanked as the snapshot blanks it, never refused (issue 809).
    ("/agents/{session}", Words(Query)),
    ("/agents/{session}/cost", OwnerOnly(Segment(1))),
    ("/agents/{session}/diff", OwnerOnly(Segment(1))),
    ("/agents/{session}/sessions", OwnerOnly(Segment(1))),
    (
        "/agents/{session}/sessions/{history_id}",
        OwnerOnly(Segment(1)),
    ),
    ("/artifact-catalogs/clarp.form/1", NoWords),
    ("/artifact-catalogs/clarp.form/2", NoWords),
    ("/artifacts", Words(Query)),
    ("/artifacts/{*rest}", Words(Artifact(1))),
    ("/attention", Words(Query)),
    ("/attention/inbox", Words(Query)),
    ("/audio/", OwnerOnly(Nobody)),
    ("/audio/{*name}", OwnerOnly(Nobody)),
    ("/automation-settings", NoWords),
    ("/avatar-settings", NoWords),
    ("/avatars/{agent}", NoWords),
    ("/backend-auth", NoWords),
    ("/backend-usage", NoWords),
    ("/background-jobs", Words(Query)),
    ("/background-jobs/{job_id}", Words(Query)),
    ("/calls", Words(Query)),
    ("/calls/ring", Words(Query)),
    ("/calls/ring/device", Words(Query)),
    ("/calls/ring/live", OwnerOnly(Nobody)),
    ("/calls/ring/settings", NoWords),
    ("/cartesia-voice-preview", NoWords),
    ("/cartesia-voices", NoWords),
    ("/client-log", NoWords),
    ("/clips/message", Words(Query)),
    ("/clips/recoverable", Words(Query)),
    ("/clips/{clip}/complete.mp3", OwnerOnly(Clip(1))),
    ("/clips/{clip}/stream", OwnerOnly(Clip(1))),
    ("/controller-actions", Words(Query)),
    ("/controller-actions/audit", Words(Query)),
    ("/controller-narration", NoWords),
    ("/coordination-settings", NoWords),
    ("/dashboards", OwnerOnly(Nobody)),
    ("/dashboards/{id}", OwnerOnly(Nobody)),
    ("/dashboards/{id}/assets/{*path}", OwnerOnly(Nobody)),
    ("/devices/push-tokens", NoWords),
    ("/diagnostics/health", NoWords),
    ("/diagnostics/settings", NoWords),
    ("/dirs", OwnerOnly(Nobody)),
    ("/events", Stream),
    ("/favorite-paths", NoWords),
    ("/goal-ledger", Words(Plan)),
    ("/goal-ledger/delegations", Words(Query)),
    ("/harness-providers", NoWords),
    ("/harness-providers/models", NoWords),
    ("/heartbeat/settings", NoWords),
    ("/herald/settings", NoWords),
    ("/host/start", NoWords),
    ("/hotseat/desk", NoWords),
    ("/hotseat/status", NoWords),
    ("/icon.png", NoWords),
    ("/intentions", OwnerOnly(Nobody)),
    ("/intentions/{id}", OwnerOnly(Nobody)),
    ("/janitor-policy", NoWords),
    ("/janitor-runs/{*rest}", Words(Query)),
    ("/janitor-triggers", Words(Query)),
    ("/janitor-triggers/preview", Words(Query)),
    ("/janitors", Words(Query)),
    ("/janitors/{session}", Words(Segment(1))),
    ("/janitors/{session}/{action}", Words(Segment(1))),
    ("/judgments/settings", NoWords),
    ("/lane-settings", NoWords),
    ("/launch-directories", NoWords),
    ("/live", Words(Query)),
    ("/location", NoWords),
    ("/log", Words(Query)),
    ("/log-row", Words(Query)),
    // A withheld agent is never searched for this reader (`search::find`); one named by its
    // session is refused as its `/log` is.
    ("/search", Words(Query)),
    ("/notification-settings", NoWords),
    ("/send-settings", NoWords),
    ("/managed-skills", NoWords),
    ("/manifest.json", NoWords),
    ("/media", Words(Query)),
    ("/media/", OwnerOnly(Nobody)),
    ("/media/deleted", Words(Query)),
    ("/media/{*asset_id}", OwnerOnly(Media(1))),
    ("/message-tool-details", Words(Query)),
    ("/network/relay", NoWords),
    ("/notification-avatars/{agent}", NoWords),
    ("/oracle/calls/status", Words(Query)),
    ("/oracle/contact", Words(Query)),
    ("/oracle/delegations", Words(Query)),
    ("/oracle/handoff", Words(Query)),
    ("/oracle/primary", NoWords),
    ("/oracle/status", Words(Query)),
    ("/oracle/v2", OwnerOnly(Nobody)),
    ("/oracle/voice-provider", NoWords),
    ("/orchestrator/decisions", Words(Query)),
    ("/orchestrator/settings", NoWords),
    ("/paired-devices", NoWords),
    ("/pairing/identity", NoWords),
    ("/past-sessions", OwnerOnly(Nobody)),
    ("/peers", NoWords),
    ("/peers/snapshot", Words(Query)),
    ("/persona-avatars/{id}", NoWords),
    ("/personalities/settings", NoWords),
    ("/text-turn-ack/settings", NoWords),
    ("/pinned-artifacts", Words(Query)),
    ("/podcast-history", Words(Query)),
    ("/podcast-history/sources", Words(Query)),
    ("/remote-action", NoWords),
    ("/server-info", NoWords),
    ("/server-terminal", OwnerOnly(Nobody)),
    ("/server-update", NoWords),
    ("/static/", NoWords),
    ("/static/{*path}", NoWords),
    ("/status", Words(Query)),
    ("/stt/stream", OwnerOnly(Query)),
    ("/styles.css", NoWords),
    ("/sw.js", NoWords),
    ("/task-plan", Words(Query)),
    ("/task-plan/document", Words(Plan)),
    ("/task-plans", Words(Query)),
    ("/teams", Words(Query)),
    ("/teams/{id}/messages", Words(Query)),
    ("/terminal/{*named}", OwnerOnly(Segment(1))),
    ("/tool-explanations/settings", NoWords),
    ("/tool-explanations/stats", NoWords),
    ("/transcription-audio", OwnerOnly(Nobody)),
    ("/transcription-capabilities", NoWords),
    ("/transcription-guidance", NoWords),
    ("/transcription-providers", NoWords),
    ("/tts/providers", NoWords),
    ("/turn-queue", Words(Query)),
    ("/viz", NoWords),
    ("/vocab/assignments", OwnerOnly(Nobody)),
    ("/vocab/budgets", NoWords),
    ("/vocab/packs", OwnerOnly(Nobody)),
    ("/vocab/preview", OwnerOnly(Nobody)),
    ("/vocab/profile", OwnerOnly(Nobody)),
    ("/vocab/profiles", OwnerOnly(Nobody)),
    ("/vocab/run", OwnerOnly(Nobody)),
    ("/vocab/runs", OwnerOnly(Nobody)),
    ("/vocab/terms", OwnerOnly(Nobody)),
    ("/voice-catalog", NoWords),
    ("/voice-events", Words(Query)),
    ("/voice-events/utterances", Words(Query)),
    ("/voice-humanness", NoWords),
    ("/voice-preview", NoWords),
    ("/voices", NoWords),
];

/// The class of the route a request reached; `None` for one not in [`CLASSES`].
pub fn class_of(route: &str) -> Option<Class> {
    CLASSES
        .iter()
        .find(|(path, _)| *path == route)
        .map(|(_, class)| *class)
}

/// The guard: every request that reaches a route passes it. The owner passes untouched, as
/// does whatever reaches a route that answers no words, and every other method than a read
/// (what an agent writes is no other agent's words; the tools ask [`reader_of_call`]). A read
/// by anyone else is refused where it names an agent whose words are withheld from it, and is
/// answered with every object of such an agent blanked. A route without a class is one only
/// the owner reads while anything is withheld from the reader.
pub async fn guard(State(app): State<App>, request: Request, next: Next) -> Response {
    if request.method() != axum::http::Method::GET && request.method() != axum::http::Method::HEAD {
        return next.run(request).await;
    }
    let route = request
        .extensions()
        .get::<MatchedPath>()
        .map(|path| path.as_str().to_string())
        .unwrap_or_default();
    // A route without a class is refused to every reader but the owner while an agent is
    // withheld from it: what it answers is not known here.
    let class = class_of(&route).unwrap_or(OwnerOnly(Nobody));
    if class == NoWords {
        return next.run(request).await;
    }
    let principal = request.extensions().get::<Principal>().cloned();
    let reader = match reader_of(&app, principal.as_ref(), request.headers()).await {
        Ok(reader) => reader,
        Err(refused) => return refused.into_response(),
    };
    let mut response = judged(&app, request, next, class, &reader).await;
    // Who the answer was made for: a list's tag is its caller's (`tagged.rs`).
    let limited = matches!(
        principal,
        Some(Principal::Device {
            scope: crate::pairing::Scope::Limited,
            ..
        })
    );
    response
        .extensions_mut()
        .insert(crate::tagged::Caller { reader, limited });
    response
}

/// The answer to a read of this class, as this reader may have it.
async fn judged(
    app: &App,
    request: Request,
    next: Next,
    class: Class,
    reader: &Reader,
) -> Response {
    if *reader == Reader::Owner {
        return next.run(request).await;
    }
    // A stream is judged frame by frame, against the fleet as it is when each event is sent:
    // an agent bound after it opened is withheld from then on, and a reader the owner stops
    // reads no more.
    if class == Stream {
        let response = next.run(request).await;
        let (parts, body) = response.into_parts();
        return Response::from_parts(parts, sse_filtered(body, app.clone(), reader.clone()));
    }
    let Some(withheld) = Withheld::of(app, reader) else {
        return next.run(request).await;
    };
    // Owned: the body a request holds may not be shared across what the guard waits for.
    let uri = request.uri().clone();
    match class {
        NoWords => next.run(request).await,
        OwnerOnly(names) => {
            if named(app, &uri, names, &withheld).await == About::Readable {
                return next.run(request).await;
            }
            owner_only()
        }
        Stream => next.run(request).await,
        Words(names) => {
            let about = named(app, &uri, names, &withheld).await;
            if let About::Withheld(persona) = &about {
                return refused(persona);
            }
            let response = next.run(request).await;
            blanked(response, &withheld, about == About::Readable).await
        }
    }
}

/// Which agent a read names.
#[derive(Debug, PartialEq, Eq)]
enum About {
    /// None.
    Nobody,
    /// Only agents whose words the reader may read.
    Readable,
    /// One whose words are withheld from it, by its name.
    Withheld(String),
}

/// The refusal of a read only the owner makes while an agent's words are withheld from the
/// reader: files, terminals, recordings, sound, sockets.
fn owner_only() -> Response {
    let message = "Only the owner reads this while the Host has an agent bound to a model \
        provider of its own whose words are not yours to read.";
    let body = json!({ "error": REFUSED, "message": message });
    (StatusCode::FORBIDDEN, axum::Json(body)).into_response()
}

/// Which agents a request names: one whose words are withheld from the reader, by its name,
/// before any other.
async fn named(app: &App, uri: &axum::http::Uri, names: Names, withheld: &Withheld) -> About {
    let query = uri.query().unwrap_or("");
    let mut asked: Vec<String> = Vec::new();
    for (key, value) in url::form_urlencoded::parse(query.as_bytes()) {
        if names != Nobody && (key == "session" || key == "agent_id") {
            let trimmed = value.trim();
            if key == "session"
                && let Some((a, b)) = crate::pairs::parse_pair_session(trimmed)
            {
                asked.push(a);
                asked.push(b);
            } else {
                asked.push(trimmed.to_string());
            }
        }
    }
    let segments: Vec<String> = uri
        .path()
        .trim_start_matches('/')
        .split('/')
        .map(decoded)
        .collect();
    match names {
        Query | Nobody => {}
        Clip(at) => {
            let clip = segments.get(at).and_then(|clip| clip.parse::<u64>().ok());
            let speaker =
                clip.and_then(|clip| crate::voice::speaker_of(&app.fleet.directory(), clip));
            asked.push(speaker.unwrap_or_else(|| UNKNOWN.to_string()));
        }
        Media(at) => {
            let asset = segments.get(at).cloned().unwrap_or_default();
            let shown_in = app
                .gallery
                .ask(move |store| store.content(&asset).map(|(image, _)| image.asset.session))
                .await
                .ok();
            asked.push(shown_in.unwrap_or_else(|| UNKNOWN.to_string()));
        }
        Segment(at) => asked.extend(segments.get(at).cloned()),
        Artifact(at) => {
            let maker = segments
                .get(at)
                .and_then(|id| crate::library::maker_of(app, id));
            asked.extend(maker);
        }
        Plan => {
            let plan = url::form_urlencoded::parse(query.as_bytes())
                .find(|(key, _)| key == "plan_id")
                .map(|(_, value)| value.into_owned());
            asked.extend(plan.map(|plan| crate::goaltool::owner_of(&plan).to_string()));
        }
    }
    asked.retain(|agent| !agent.is_empty());
    if asked.iter().any(|agent| agent == UNKNOWN) {
        return About::Nobody;
    }
    let directory = app.fleet.directory();
    let withheld = asked
        .iter()
        .filter(|agent| withheld.has(agent))
        .find_map(|agent| {
            let everyone = directory.members.iter().chain(directory.janitors.iter());
            everyone
                .map(|member: &Arc<Member>| &member.record)
                .find(|record| record.session == *agent || record.agent_id == *agent)
                .map(|record| record.persona.clone())
        });
    match withheld {
        Some(persona) => About::Withheld(persona),
        None if asked.is_empty() => About::Nobody,
        None => About::Readable,
    }
}

/// What a clip or an asset no agent can be found for names: nobody the reader may read.
const UNKNOWN: &str = "\0unknown";

/// A segment of a path as it reads, its escapes undone.
fn decoded(segment: &str) -> String {
    let pair = format!("x={}", segment.replace('+', "%2B"));
    url::form_urlencoded::parse(pair.as_bytes())
        .next()
        .map(|(_, value)| value.into_owned())
        .unwrap_or_default()
}

/// The answer with every object of a withheld agent blanked, where it is JSON. Any other
/// answer of a route of words is given only where the read named agents the reader may read
/// (an artifact's page, of an agent it reads), and refused otherwise, as nothing in it can
/// be told apart.
async fn blanked(response: Response, withheld: &Withheld, readable: bool) -> Response {
    let json = response
        .headers()
        .get(header::CONTENT_TYPE)
        .and_then(|kind| kind.to_str().ok())
        .is_some_and(|kind| kind.starts_with("application/json"));
    if !json {
        if response.status().is_success() && !readable {
            return owner_only();
        }
        return response;
    }
    let (mut parts, body) = response.into_parts();
    let Ok(bytes) = axum::body::to_bytes(body, usize::MAX).await else {
        return (
            StatusCode::INTERNAL_SERVER_ERROR,
            "answer could not be read",
        )
            .into_response();
    };
    let Ok(mut value) = serde_json::from_slice::<Value>(&bytes) else {
        return Response::from_parts(parts, Body::from(bytes));
    };
    if !withheld.walk(&mut value) {
        return Response::from_parts(parts, Body::from(bytes));
    }
    parts.headers.remove(header::CONTENT_LENGTH);
    Response::from_parts(parts, Body::from(value.to_string()))
}

/// A stream of events with every event of an agent withheld from `reader` blanked, frame by
/// frame, each judged against the fleet as it is then.
fn sse_filtered(body: Body, app: App, reader: Reader) -> Body {
    let inner = body.into_data_stream();
    let judged = move |frame: &[u8]| match Withheld::of(&app, &reader) {
        Some(withheld) => withheld.frame(frame),
        None => frame.to_vec(),
    };
    let frames = futures_util::stream::unfold(
        (inner, Vec::<u8>::new(), judged, false),
        |(mut inner, mut held, judged, done)| async move {
            if done {
                return None;
            }
            loop {
                if let Some(end) = held.windows(2).position(|pair| pair == b"\n\n") {
                    let frame: Vec<u8> = held.drain(..end + 2).collect();
                    let out = Bytes::from(judged(&frame));
                    return Some((Ok(out), (inner, held, judged, false)));
                }
                match inner.next().await {
                    Some(Ok(chunk)) => held.extend_from_slice(&chunk),
                    Some(Err(why)) => return Some((Err(why), (inner, held, judged, true))),
                    None if held.is_empty() => return None,
                    None => {
                        let rest = std::mem::take(&mut held);
                        let out = Bytes::from(judged(&rest));
                        return Some((Ok(out), (inner, held, judged, true)));
                    }
                }
            }
        },
    );
    Body::from_stream(frames)
}

