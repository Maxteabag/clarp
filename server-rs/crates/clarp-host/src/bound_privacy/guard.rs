use std::sync::Arc;

use axum::body::{Body, Bytes};
use axum::extract::{MatchedPath, Request, State};
use axum::http::{StatusCode, header};
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};
use futures_util::StreamExt;
use serde_json::{Value, json};

pub use clarp_privacy::routes::{CLASSES, Class, Names, class_of};
use clarp_privacy::routes::{About, UNKNOWN_AGENT, effective_class, evaluate_named, path_segments};

use super::{REFUSED, Reader, Withheld, reader_of, refused, withheld_of};
use crate::edge::{App, Principal};
use crate::fleet::Member;

use Class::{NoWords, OwnerOnly, Stream, Words};
use Names::{Artifact, Clip, Media, Nobody, Plan, Query, Segment};

/// The guard: every request that reaches a route passes it. The owner passes untouched, as
/// does whatever reaches a route that answers no words, and every other method than a read.
pub async fn guard(State(app): State<App>, request: Request, next: Next) -> Response {
    if request.method() != axum::http::Method::GET && request.method() != axum::http::Method::HEAD {
        return next.run(request).await;
    }
    let route = request
        .extensions()
        .get::<MatchedPath>()
        .map(|path| path.as_str().to_string())
        .unwrap_or_default();
    let class = effective_class(&route);
    if class == NoWords {
        return next.run(request).await;
    }
    let principal = request.extensions().get::<Principal>().cloned();
    let reader = match reader_of(&app, principal.as_ref(), request.headers()).await {
        Ok(reader) => reader,
        Err(refused) => return refused.into_response(),
    };
    let mut response = judged(&app, request, next, class, &reader).await;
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
    if class == Stream {
        let response = next.run(request).await;
        let (parts, body) = response.into_parts();
        return Response::from_parts(parts, sse_filtered(body, app.clone(), reader.clone()));
    }
    let Some(withheld) = withheld_of(app, reader) else {
        return next.run(request).await;
    };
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

fn owner_only() -> Response {
    let body = json!({ "error": REFUSED, "message": clarp_privacy::OWNER_ONLY_MESSAGE });
    (StatusCode::FORBIDDEN, axum::Json(body)).into_response()
}

pub(super) fn collect_asked(
    uri: &axum::http::Uri,
    names: Names,
    resolve_clip: impl FnOnce(u64) -> Option<String>,
    resolve_media: impl FnOnce(&str) -> Option<String>,
    resolve_artifact: impl FnOnce(&str) -> Option<String>,
) -> Vec<String> {
    let query = uri.query().unwrap_or("");
    let mut asked: Vec<String> = Vec::new();
    if matches!(names, Query) {
        for (key, value) in url::form_urlencoded::parse(query.as_bytes()) {
            if key == "session" || key == "agent_id" {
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
    }
    let segments = path_segments(uri.path());
    match names {
        Query | Nobody => {}
        Clip(at) => {
            let clip = segments.get(at).and_then(|clip| clip.parse::<u64>().ok());
            let speaker = clip.and_then(resolve_clip);
            asked.push(speaker.unwrap_or_else(|| UNKNOWN_AGENT.to_string()));
        }
        Media(at) => {
            let asset = segments
                .get(at)
                .map(String::as_str)
                .filter(|s| !s.is_empty() && !s.contains('/'));
            let shown_in = asset.and_then(resolve_media);
            asked.push(shown_in.unwrap_or_else(|| UNKNOWN_AGENT.to_string()));
        }
        Segment(at) => {
            let target = segments
                .get(at)
                .map(|s| s.trim())
                .filter(|s| !s.is_empty() && !s.contains('/'));
            asked.push(
                target
                    .map(str::to_owned)
                    .unwrap_or_else(|| UNKNOWN_AGENT.to_string()),
            );
        }
        Artifact(at) => {
            let maker = segments
                .get(at)
                .map(String::as_str)
                .filter(|id| !id.is_empty() && !id.contains('/'))
                .and_then(resolve_artifact);
            asked.push(maker.unwrap_or_else(|| UNKNOWN_AGENT.to_string()));
        }
        Plan => {
            let owner = url::form_urlencoded::parse(query.as_bytes())
                .find(|(key, _)| key == "plan_id")
                .map(|(_, value)| crate::goaltool::owner_of(&value).to_string())
                .filter(|s| !s.is_empty());
            asked.push(owner.unwrap_or_else(|| UNKNOWN_AGENT.to_string()));
        }
    }
    asked
}

async fn named(app: &App, uri: &axum::http::Uri, names: Names, withheld: &Withheld) -> About {
    let media_owner = match names {
        Media(at) => {
            let segments = path_segments(uri.path());
            match segments
                .get(at)
                .filter(|s| !s.is_empty() && !s.contains('/'))
                .cloned()
            {
                Some(asset) => app
                    .gallery
                    .ask(move |store| store.content(&asset).map(|(image, _)| image.asset.session))
                    .await
                    .ok(),
                None => None,
            }
        }
        _ => None,
    };
    let directory = app.fleet.directory();
    let asked = collect_asked(
        uri,
        names,
        |clip| crate::voice::speaker_of(&directory, clip),
        |_| media_owner,
        |id| crate::library::maker_of(app, id),
    );
    evaluate_named(&asked, withheld, |agent| {
        let everyone = directory.members.iter().chain(directory.janitors.iter());
        everyone
            .map(|member: &Arc<Member>| &member.record)
            .find(|record| record.session == agent || record.agent_id == agent)
            .map(|record| record.persona.clone())
    })
}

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

fn sse_filtered(body: Body, app: App, reader: Reader) -> Body {
    let inner = body.into_data_stream();
    let judged = move |frame: &[u8]| match withheld_of(&app, &reader) {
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
