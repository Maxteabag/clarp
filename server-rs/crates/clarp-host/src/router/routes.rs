use std::collections::HashMap;

use axum::body::Bytes;
use axum::extract::{Query, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use axum::{Json, Router};
use serde_json::{Value, json};

use crate::agent::Unavailable;
use crate::edge::{ApiError, App};
use super::*;

// ---- the routes an app sets the router by ------------------------------------------------------

fn refusal(status: StatusCode, why: &str) -> Response {
    ApiError::new(status, why).into_response()
}

fn unavailable(why: Unavailable) -> Response {
    ApiError::from(why).into_response()
}

/// The providers a router of this Host can be set to: its tools, each with whether its
/// program is there to be started.
fn providers() -> Value {
    let rows = TOOLS.iter().map(|(tool, label)| {
        let program = clarp_backend::program(tool);
        let catalog_backend = clarp_backend::canonical_id(tool);
        json!({
            "id": tool, "label": label,
            "detail": format!("Runs an isolated {label} request on this Host."),
            "kind": "backend", "catalog_backend": catalog_backend,
            "installed": program.is_some_and(|program| logins::installed(&program)),
            "effort_options": null,
        })
    });
    rows.collect()
}

/// How the router is set, as an app reads it. A Host whose janitor for it is gone answers
/// as one that was never set.
async fn settings_shown(app: &App) -> Result<Value, Unavailable> {
    let janitors = app.janitors.clone();
    let set = janitors.with(app, |book, world, _| flow::settings(book, world));
    Ok(set.await?.unwrap_or_default().shown())
}

/// `GET /orchestrator/settings`: how the router is set, what it can be set to, and what it
/// decided of late.
async fn settings(State(app): State<App>) -> Response {
    let shown = match settings_shown(&app).await {
        Ok(shown) => shown,
        Err(why) => return unavailable(why),
    };
    let desk = app.router.clone();
    let decided = desk.read(&app, |book| {
        (book.recent(5, None), book.recent(20, Some(rules::IGNORED)))
    });
    match decided.await {
        Ok((recent, ignored)) => Json(json!({
            "settings": shown, "providers": providers(), "recent_decisions": recent,
            "ignored_decisions": ignored,
        }))
        .into_response(),
        Err(why) => unavailable(why),
    }
}

/// `POST /orchestrator/settings`: sets the router: on or off, whom it asks, and how it
/// decides. It is the janitor that is set, as its own screen sets it.
async fn set(State(app): State<App>, body: Bytes) -> Response {
    let bad = |why: &str| refusal(StatusCode::BAD_REQUEST, why);
    let Ok(Value::Object(said)) = serde_json::from_slice::<Value>(&body) else {
        return bad("bad json");
    };
    let own = ["enabled", "provider", "model", "effort"];
    if said
        .keys()
        .any(|key| !own.contains(&key.as_str()) && !POLICY.contains(&key.as_str()))
    {
        return bad("Unsupported orchestrator settings");
    }
    let on = match said.get("enabled") {
        None => None,
        Some(Value::Bool(on)) => Some(*on),
        Some(_) => return bad("Enabled must be a boolean"),
    };
    let provider = match said.get("provider") {
        None => None,
        Some(named) => {
            let named = named.as_str().filter(|named| !named.is_empty());
            let provider = rules::provider(Some(named.unwrap_or(rules::DEFAULT_PROVIDER)));
            // Keep saved routing settings and older clients on the provider
            // key while both old and ACP spellings select the ACP runner.
            let provider = if clarp_backend::canonical_id(&provider) == clarp_backend::agy_acp::ID {
                clarp_backend::LEGACY_AGY.to_owned()
            } else {
                provider
            };
            if !TOOLS.iter().any(|(tool, _)| *tool == provider) {
                return bad(&not_a_tool(&provider));
            }
            Some(provider)
        }
    };
    let word = |key: &str| {
        let said = said.get(key)?;
        Some(json!(python::strip(said.as_str().unwrap_or_default())))
    };
    let mut asked = Asked::new();
    for key in ["model", "effort"] {
        if let Some(said) = word(key) {
            asked.insert(key.to_string(), said);
        }
    }
    let options: Map<String, Value> = POLICY
        .iter()
        .filter_map(|key| Some(((*key).to_string(), said.get(*key)?.clone())))
        .collect();
    if !options.is_empty() {
        asked.insert("options".to_string(), Value::Object(options));
    }
    let janitors = app.janitors.clone();
    let owner = janitors.with(&app, |book, world, _| {
        let own = book.builtins.iter().find(|(_, role)| role.as_str() == JOB);
        own.and_then(|(id, _)| world.agent(id))
            .map(|agent| agent.session)
    });
    let session = match owner.await {
        Ok(Some(session)) => session,
        Ok(None) => return bad("The message delegator Janitor is unavailable"),
        Err(why) => return unavailable(why),
    };
    // Another tool for the janitor: only while it has no conversation with the one it has,
    // which a janitor that answers one request at a time never has.
    let tool_now = app
        .fleet
        .directory()
        .janitor(&session)
        .map(|member| member.record.backend.clone());
    let backend = provider.as_deref().map(clarp_backend::canonical_id);
    let another =
        backend.is_some() && backend != tool_now.as_deref().map(clarp_backend::canonical_id);
    if another && !crate::janitors::tool_can_change(&app, &session) {
        let why = "The message delegator has a conversation with its tool: its tool is not changed";
        return refusal(StatusCode::CONFLICT, why);
    }
    let changed = app.janitors.change(&app, &session, |book, world, now_ms| {
        let gone = || Refused::new(404, "janitor_not_found", "Janitor not found");
        let own = book.builtins.iter().find(|(_, role)| role.as_str() == JOB);
        let id = own.map(|(id, _)| id.clone()).ok_or_else(gone)?;
        let kept = book.configs.get(&id).ok_or_else(gone)?;
        let was_on = kept.enabled;
        if let Some(provider) = &provider {
            let set_to = kept.execution.get("provider").and_then(Value::as_str);
            if set_to != Some(provider.as_str()) {
                // Another provider: its own model and effort, unless the request names them.
                for key in ["model", "effort"] {
                    asked.entry(key.to_string()).or_insert_with(|| json!(""));
                }
            }
            let run_by = json!({ "executor": "ephemeral", "provider": provider });
            asked.insert("execution".to_string(), run_by);
            asked.insert(
                "backend".to_string(),
                json!(clarp_backend::canonical_id(provider)),
            );
        }
        let mut effects = Vec::new();
        if !asked.is_empty() {
            // A janitor that is set anew is paused: it is turned on again below, when it
            // is to be on.
            let seen = json!(kept.revision);
            effects = book.configure(&session, &seen, &asked, world, now_ms)?;
        }
        let kept = book.configs.get(&id).ok_or_else(gone)?;
        let on = on.unwrap_or(was_on);
        if kept.enabled != on {
            let seen = json!(kept.revision);
            book.set_enabled(&session, &seen, on, world, now_ms)?;
        }
        Ok(effects)
    });
    match changed.await {
        Ok(Ok(_)) => {}
        Ok(Err(refused)) => {
            let status = StatusCode::from_u16(refused.status).unwrap_or(StatusCode::BAD_REQUEST);
            return refusal(status, &refused.message);
        }
        Err(why) => return unavailable(why),
    }
    match settings_shown(&app).await {
        Ok(shown) => Json(json!({ "ok": true, "settings": shown })).into_response(),
        Err(why) => unavailable(why),
    }
}

/// `GET /orchestrator/decisions?limit=`: what the router decided, the newest first.
async fn decisions(
    State(app): State<App>,
    Query(asked): Query<HashMap<String, String>>,
) -> Response {
    let limit = asked.get("limit").and_then(|limit| python::int(limit));
    let limit = limit.map_or(30, |limit| i64::try_from(limit).unwrap_or(i64::MAX));
    let desk = app.router.clone();
    match desk.read(&app, |book| book.recent(limit, None)).await {
        Ok(decided) => Json(json!({ "decisions": decided })).into_response(),
        Err(why) => unavailable(why),
    }
}

/// `POST /orchestrator/addressing` with `{mode}`: how a message that names nobody finds
/// its agent, as the apps apply it: never by another agent than the open one, by the first
/// name spoken, by the name spoken most, or by a model where no name was spoken. The Host
/// keeps what was chosen.
async fn addressing(State(app): State<App>, body: Bytes) -> Response {
    let Ok(Value::Object(said)) = serde_json::from_slice::<Value>(&body) else {
        return refusal(StatusCode::BAD_REQUEST, "bad json");
    };
    let chosen = python::strip(said.get("mode").and_then(Value::as_str).unwrap_or_default());
    if !MODES.contains(&chosen) {
        let told = json!({ "error": "unknown addressing mode", "modes": MODES });
        return (StatusCode::BAD_REQUEST, Json(told)).into_response();
    }
    let kept = vec![(ADDRESSING.to_string(), chosen.to_string())];
    match app.fleet.set(kept).await {
        Ok(()) => Json(json!({ "ok": true, "mode": chosen, "modes": MODES })).into_response(),
        Err(why) => unavailable(why),
    }
}

pub fn routes() -> Router<App> {
    Router::new()
        .route("/orchestrator/settings", get(settings).post(set))
        .route("/orchestrator/decisions", get(decisions))
        .route("/orchestrator/addressing", axum::routing::post(addressing))
}
