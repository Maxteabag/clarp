use std::collections::HashMap;

use axum::body::Bytes;
use axum::extract::{Query, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Extension, Json, Router};
use clarp_kernel::calls::{ADMINISTRATOR, Asker, Refused};
use clarp_kernel::rings;
use serde_json::{Value, json};

use super::{FULL_ONLY, live, opening};
use crate::agent::Unavailable;
use crate::edge::{ApiError, App, Principal};
use crate::pairing::Scope;

/// Who asks, as the calls know a caller: a phone by its id, or the administrator. A phone
/// that may only read and send has no call.
pub fn caller(principal: &Principal) -> Result<String, ApiError> {
    match principal {
        Principal::Administrator => Ok(ADMINISTRATOR.to_string()),
        Principal::Tools => {
            eprintln!("clarp-host: agent token accessed call route");
            Ok(ADMINISTRATOR.to_string())
        }
        Principal::Device {
            device_id,
            scope: Scope::Full,
        } => Ok(device_id.clone()),
        Principal::Device { .. } => Err(ApiError::new(StatusCode::UNAUTHORIZED, FULL_ONLY)),
    }
}

pub(super) fn answered(asked: Result<Result<Value, Refused>, Unavailable>) -> Response {
    match asked {
        Ok(Ok(answer)) => Json(answer).into_response(),
        Ok(Err(refused)) => {
            let status = StatusCode::from_u16(refused.status).unwrap_or(StatusCode::CONFLICT);
            (status, Json(refused.body)).into_response()
        }
        Err(unavailable) => ApiError::from(unavailable).into_response(),
    }
}

/// A field as the text the Python Host makes of it (`str(value or "")`).
pub(super) fn text(said: &Value, key: &str) -> String {
    match &said[key] {
        Value::String(text) => text.clone(),
        Value::Number(number) => number.to_string(),
        _ => String::new(),
    }
}

/// The agent a change is made by, when the request names one this Host has: its session.
fn by(app: &App, said: &Value) -> String {
    let named = text(said, "by");
    let directory = app.fleet.directory();
    let member = directory.named(named.trim());
    member.map_or_else(String::new, |member| member.record.session.clone())
}

/// What a request says. Nothing at all is an empty object, as on the Python Host; what is
/// no object is told so by whoever asks for one.
fn body(bytes: &Bytes) -> Value {
    if bytes.is_empty() {
        return json!({});
    }
    serde_json::from_slice(bytes).unwrap_or(Value::Null)
}

/// `GET /calls`: the call that is up for the phone that asks, or none. The administrator
/// may name the phone (`?principal=`).
async fn snapshot(
    State(app): State<App>,
    Extension(principal): Extension<Principal>,
    Query(asked): Query<HashMap<String, String>>,
) -> Response {
    let caller = match caller(&principal) {
        Ok(caller) => caller,
        Err(refused) => return refused.into_response(),
    };
    let named = match caller.as_str() {
        ADMINISTRATOR => asked.get("principal").cloned().unwrap_or_default(),
        _ => String::new(),
    };
    let asker = Asker {
        caller: &caller,
        principal: &named,
        ..Asker::default()
    };
    let desk = app.calls.clone();
    answered(
        desk.ask_public_light(&app, |calls, at, _, out| calls.snapshot(asker, at, out))
            .await,
    )
}

/// `POST /calls` with `{agents: [...], request_id?, principal?, by?}`: a call with one to
/// eight agents; the first has the floor.
async fn start(
    State(app): State<App>,
    Extension(principal): Extension<Principal>,
    bytes: Bytes,
) -> Response {
    let caller = match caller(&principal) {
        Ok(caller) => caller,
        Err(refused) => return refused.into_response(),
    };
    let said = body(&bytes);
    if said.get("mode").is_some_and(|mode| mode != "normal") {
        return ApiError::new(StatusCode::BAD_REQUEST, "mode_not_supported_here").into_response();
    }
    let Some(agents) = said["agents"].as_array() else {
        return ApiError::new(StatusCode::BAD_REQUEST, "agents must be a list").into_response();
    };
    let agents: Vec<String> = agents
        .iter()
        .map(|agent| match agent {
            Value::String(name) => name.clone(),
            Value::Number(number) => number.to_string(),
            _ => String::new(),
        })
        .collect();
    let (request_id, named, by) = (
        text(&said, "request_id"),
        text(&said, "principal"),
        by(&app, &said),
    );
    let asker = Asker {
        caller: &caller,
        principal: &named,
        by: &by,
        ..Asker::default()
    };
    let desk = app.calls.clone();
    let asked = desk.ask_public(&app, |calls, at, with, out| {
        calls.start(asker, (&agents, &request_id, None), with, at, out)
    });
    answered(asked.await)
}

/// `POST /calls/<action>` with `{agent, call_id?, principal?, by?}`: add, remove, hold,
/// resume, switch to or transfer to one agent; and `POST /calls/end`.
async fn change(
    State(app): State<App>,
    Extension(principal): Extension<Principal>,
    action: String,
    bytes: Bytes,
) -> Response {
    let caller = match caller(&principal) {
        Ok(caller) => caller,
        Err(refused) => return refused.into_response(),
    };
    let said = body(&bytes);
    if !said.is_object() {
        return ApiError::new(StatusCode::BAD_REQUEST, "bad json").into_response();
    }
    let (call_id, named, by) = (
        text(&said, "call_id"),
        text(&said, "principal"),
        by(&app, &said),
    );
    let agent = text(&said, "agent");
    let asker = Asker {
        caller: &caller,
        call_id: &call_id,
        principal: &named,
        by: &by,
    };
    let desk = app.calls.clone();
    let asked = if action == "end" {
        desk.ask_public_light(&app, |calls, at, _, out| calls.end(asker, at, out))
            .await
    } else {
        desk.ask_public(&app, |calls, at, (roster, _), out| {
            calls.change(asker, (action.as_str(), &agent), roster, at, out)
        })
        .await
    };
    answered(asked)
}

// ---- rings ---------------------------------------------------------------------------------

/// Who asks about a ring, and what the request says: an object, or the refusal.
pub(super) fn ring_asked(principal: &Principal, bytes: &Bytes) -> Result<(String, Value), ApiError> {
    let caller = caller(principal)?;
    let said = body(bytes);
    if !said.is_object() {
        return Err(ApiError::new(StatusCode::BAD_REQUEST, "bad json"));
    }
    Ok((caller, said))
}

/// `POST /calls/ring` with `{reason, opening_line, agent}`: the owner's own tools ring for
/// the agent they name. (An agent rings as itself with its own tool, `clarp-admin call ring`.)
async fn ring(
    State(app): State<App>,
    Extension(principal): Extension<Principal>,
    bytes: Bytes,
) -> Response {
    let said = match ring_asked(&principal, &bytes) {
        Ok((_, said)) => said,
        Err(refused) => return refused.into_response(),
    };
    let desk = app.calls.clone();
    answered(desk.ring(&app, "", &said).await)
}

/// `GET /calls/ring`: the ring that rings now, or with `?ring_id=` that one, and the
/// owner's switches.
async fn ring_look(
    State(app): State<App>,
    Extension(principal): Extension<Principal>,
    Query(asked): Query<HashMap<String, String>>,
) -> Response {
    let caller = match caller(&principal) {
        Ok(caller) => caller,
        Err(refused) => return refused.into_response(),
    };
    let ring_id = asked.get("ring_id").cloned().unwrap_or_default();
    let desk = app.calls.clone();
    // What a client is shown is what it may be told of: a live ring only a phone that can
    // hold one, a call the user started only its own phone.
    if let Err(why) = desk.recover_openings(&app).await {
        return ApiError::from(why).into_response();
    }
    let looked = desk.rings_light(&app, |rings, _, with, (out, _)| {
        rings.look_as((&ring_id, &caller), &with.world, with.at.now_ms, out)
    });
    answered(looked.await)
}

/// `POST /calls/ring/answer` with `{ring_id}`: the user takes the call. A call starts with
/// the agent on the floor, and the answer hands back the opening line to play first.
async fn ring_answer(
    State(app): State<App>,
    Extension(principal): Extension<Principal>,
    headers: axum::http::HeaderMap,
    bytes: Bytes,
) -> Response {
    let (caller, said) = match ring_asked(&principal, &bytes) {
        Ok(asked) => asked,
        Err(refused) => return refused.into_response(),
    };
    let ring_id = text(&said, "ring_id");
    let desk = app.calls.clone();
    let asked = rings::Answer {
        principal: &caller,
        ring_id: &ring_id,
        conversation_mode: &said["conversation_mode"],
        opening_mode: said.get("opening_mode"),
        request_id: &said["request_id"],
        client_nonce: &said["client_nonce"],
        // A live call's model is chosen for the client that answers.
        client: crate::render_spec::client(&headers),
    };
    // A ring is answered as it was placed: with a call, or with the grant of a live one.
    let names = live::Names::new();
    let taken = desk.rings(&app, |rings, calls, with, effects| {
        let given = rings::Given {
            roster: with.roster,
            new_id: with.new_id,
            minted: names.minted(),
        };
        rings.answer_projected(
            calls,
            &asked,
            (given, |calls, answer| {
                crate::heard::call::project(&app, calls, answer)
            }),
            &with.world,
            with.at,
            effects,
        )
    });
    answered(taken.await)
}

/// `POST /calls/ring/decline` with `{ring_id}`: the user does not take the call.
async fn ring_decline(
    State(app): State<App>,
    Extension(principal): Extension<Principal>,
    bytes: Bytes,
) -> Response {
    let (caller, said) = match ring_asked(&principal, &bytes) {
        Ok(asked) => asked,
        Err(refused) => return refused.into_response(),
    };
    let ring_id = text(&said, "ring_id");
    let desk = app.calls.clone();
    let declined = desk.rings_light(&app, |rings, _, with, (out, _)| {
        rings.decline((&caller, &ring_id), with.at.now_ms, out)
    });
    answered(declined.await)
}

/// `POST /calls/ring/cancel` with `{ring_id}`: the ring is taken back before the user
/// answers, by the owner's own tools. (An agent takes back its own with its own tool.)
async fn ring_cancel(
    State(app): State<App>,
    Extension(principal): Extension<Principal>,
    bytes: Bytes,
) -> Response {
    let said = match ring_asked(&principal, &bytes) {
        Ok((_, said)) => said,
        Err(refused) => return refused.into_response(),
    };
    let ring_id = text(&said, "ring_id");
    let desk = app.calls.clone();
    let cancelled = desk.rings_light(&app, |rings, _, with, (out, _)| {
        rings.cancel(("", &ring_id), with.at.now_ms, out)
    });
    answered(cancelled.await)
}

/// `GET /calls/ring/settings`: the owner's switches for rings, and the newest of the trail.
async fn ring_settings(
    State(app): State<App>,
    Extension(principal): Extension<Principal>,
) -> Response {
    if let Err(refused) = caller(&principal) {
        return refused.into_response();
    }
    let desk = app.calls.clone();
    let shown = desk.read_rings(&app, |rings| Ok(rings.shown()));
    answered(shown.await)
}

/// `POST /calls/ring/settings` with `{enabled}` or `{show_reason}`: the owner turns rings
/// on or off, or says whether a locked phone shows why an agent calls.
async fn ring_settings_change(
    State(app): State<App>,
    Extension(principal): Extension<Principal>,
    bytes: Bytes,
) -> Response {
    let said = match ring_asked(&principal, &bytes) {
        Ok((_, said)) => said,
        Err(refused) => return refused.into_response(),
    };
    // The ring switch is the `call` event of the owner's notification choices: a change of it
    // is one change of those, with a version of its own, and every app is told the choices.
    let switched = said.get("enabled").is_some();
    let _writing = if switched {
        Some(app.notification_writer.lock().await)
    } else {
        None
    };
    if switched && let Err(unkept) = crate::notify_settings::next_version(&app).await {
        return answered(Err(unkept));
    }
    let desk = app.calls.clone();
    let changed = desk.rings_light(&app, |rings, _, with, (out, _)| {
        rings.change(&said, with.at.now_ms, out)
    });
    let changed = changed.await;
    if switched && matches!(changed, Ok(Ok(_))) {
        crate::notify_settings::tell_changed(&app).await;
    }
    answered(changed)
}

/// `POST /calls/ring/voip-token` with `{token, environment}`: a phone leaves the token an
/// incoming call would be pushed to. It is kept; this Host has no key of its own to push a
/// call with, so a ring reaches the phone as a notification that breaks through Focus.
async fn ring_voip_token(
    State(app): State<App>,
    Extension(principal): Extension<Principal>,
    bytes: Bytes,
) -> Response {
    let (caller, said) = match ring_asked(&principal, &bytes) {
        Ok(asked) => asked,
        Err(refused) => return refused.into_response(),
    };
    let (token, environment) = (text(&said, "token"), text(&said, "environment"));
    let desk = app.calls.clone();
    let left = desk.rings_light(&app, |rings, _, with, (out, _)| {
        let modes = &said["supported_conversation_modes"];
        rings.voip_token(&caller, (&token, &environment, modes), with.at.now_ms, out)
    });
    answered(left.await)
}

pub fn routes() -> Router<App> {
    // A route for each change there is: anything else under `/calls/` is no route, as on
    // the Python Host.
    let changes = [
        "add", "remove", "hold", "resume", "switch", "transfer", "end",
    ];
    let router = Router::new()
        .route("/calls", get(snapshot).post(start))
        .route("/calls/ring", get(ring_look).post(ring))
        .route("/calls/ring/answer", post(ring_answer))
        .route("/calls/ring/opening", post(opening::claim))
        .route("/calls/ring/decline", post(ring_decline))
        .route("/calls/ring/cancel", post(ring_cancel))
        .route(
            "/calls/ring/settings",
            get(ring_settings).post(ring_settings_change),
        )
        .route("/calls/ring/voip-token", post(ring_voip_token));
    let router = live::routes(router);
    changes.iter().fold(router, |router, action| {
        let (path, action) = (format!("/calls/{action}"), (*action).to_string());
        let change = move |app: State<App>, principal: Extension<Principal>, bytes: Bytes| {
            change(app, principal, action.clone(), bytes)
        };
        router.route(&path, post(change))
    })
}

