//! An agent's plans and goals, as the apps read them and as the user acts on them.
//!
//! The rules are in [`clarp_kernel::goals`], and an agent keeps its plans with its own tool
//! (`clarp-goal`, [`crate::goaltool`]). Here are the routes the apps have beside it, answered
//! as the Python Host's are (`server/lib/routes/goals.py`): the plan a session works, its
//! plans, a document of a goal, and what the user does to a goal. The user may do what the
//! goal's owner may, and one thing more: set a criterion aside.
//!
//! What is read is read off the books the agents publish. What the user does is carried out
//! on the thread of the agent that owns the plan, the way the agent's own tool is: one
//! writer for a plan, whoever acts on it.

use std::collections::HashMap;
use std::sync::Arc;

use axum::extract::{Extension, Query, State};
use axum::http::{HeaderMap, StatusCode};
use axum::routing::{get, post};
use axum::{Json, Router};
use serde_json::{Value, json};

use crate::edge::{ApiError, App, Principal};
use crate::fleet::Member;
use crate::goaltool::{self, Ask};

type Params = Query<HashMap<String, String>>;

/// The header an agent's turn names itself with. A request that carries one is that agent,
/// not the user.
const TURN_HEADER: &str = "x-clarp-turn";

fn session_of(query: &HashMap<String, String>) -> Result<&str, ApiError> {
    clarp_goals_domain::validation::validate_session_query(query.get("session").map(String::as_str))
        .map_err(|why| ApiError::new(StatusCode::BAD_REQUEST, why))
}

/// The agent a plan belongs to, when the Host has it.
fn owner(app: &App, plan_id: &str) -> Option<Arc<Member>> {
    let agent_id = goaltool::owner_of(plan_id);
    let directory = app.fleet.directory();
    directory
        .members
        .iter()
        .find(|member| member.record.agent_id == agent_id)
        .cloned()
}

/// The plan a session is working, or nothing.
async fn active(State(app): State<App>, Query(query): Params) -> Result<Json<Value>, ApiError> {
    let session = session_of(&query)?;
    let now_ms = app.clock.now_ms();
    let mut plan = match app.member(session) {
        Some(member) => Some(member.agent.goal_show_for_client(now_ms).await?),
        None => None,
    }
    .filter(|plan| plan.as_object().is_some_and(|fields| !fields.is_empty()));
    crate::keeper::tell(&app, plan.iter_mut()).await;
    Ok(Json(json!({ "plan": plan })))
}

/// A session's plans, the last changed first.
async fn plans(State(app): State<App>, Query(query): Params) -> Result<Json<Value>, ApiError> {
    let session = session_of(&query)?;
    let now_ms = app.clock.now_ms();
    let mut plans = match app.member(session) {
        Some(member) => member.agent.goal_list(now_ms).await?,
        None => json!([]),
    };
    crate::keeper::tell(&app, plans.as_array_mut().into_iter().flatten()).await;
    Ok(Json(json!({ "plans": plans })))
}

/// One version of a goal's document: the newest, or the one asked for.
async fn document(State(app): State<App>, Query(query): Params) -> Result<Json<Value>, ApiError> {
    let not_found = |why: String| ApiError::new(StatusCode::NOT_FOUND, why);
    let given = |key: &str| query.get(key).map_or("", String::as_str);
    let revision =
        clarp_goals_domain::validation::parse_document_revision(query.get("revision").map(String::as_str))
            .map_err(not_found)?;
    let plan_id = given("plan_id");
    let Some(member) = owner(&app, plan_id) else {
        return Err(not_found("goal document not found".to_string()));
    };
    match member
        .agent
        .goal_read_document(plan_id.to_owned(), given("name").to_owned(), revision)
        .await?
    {
        Ok(document) => Ok(Json(json!({ "document": document }))),
        Err(why) => Err(not_found(why)),
    }
}

/// What the user does to a goal: `{plan_id, revision, action, data}`. Answers the plan as it
/// then is, or 409 with the rule that refused.
async fn action(
    State(app): State<App>,
    Extension(principal): Extension<Principal>,
    headers: HeaderMap,
    body: axum::body::Bytes,
) -> Result<Json<Value>, ApiError> {
    let conflict = |why: &str| ApiError::new(StatusCode::CONFLICT, why);
    let parsed = clarp_goals_domain::validation::parse_plan_action_request(&body).map_err(|err| {
        match err {
            clarp_goals_domain::validation::PlanRequestError::BadRequest(why) => {
                ApiError::new(StatusCode::BAD_REQUEST, why)
            }
            clarp_goals_domain::validation::PlanRequestError::Conflict(why) => conflict(why),
        }
    })?;
    let plan_id = parsed.plan_id;
    let revision = parsed.revision;
    let action = parsed.action;
    let data = parsed.data;
    let caller = match headers.get(TURN_HEADER) {
        Some(value) => {
            crate::turn_identity::presented(&app, Some(value.to_str().unwrap_or(""))).await?
        }
        None => None,
    };
    let member = owner(&app, &plan_id);
    if principal == Principal::Tools {
        let reader = match &caller {
            Some(caller) => crate::bound_privacy::Reader::agent(&caller.record),
            None => {
                eprintln!(
                    "clarp-host: unattributed agent plan action {action:?} on plan {plan_id}"
                );
                crate::bound_privacy::Reader::Unknown
            }
        };
        if let Some(member) = &member
            && !crate::bound_privacy::may_read(&reader, &member.record)
        {
            return Err(crate::bound_privacy::words_refused(&member.record.persona));
        }
    }
    let (ask, attribution) = match caller {
        Some(who) => (
            Ask::Act {
                plan_id: plan_id.clone(),
                revision,
                action,
                data,
            },
            crate::agent::GoalCaller::Verified(who.record.agent_id.clone()),
        ),
        None => (
            Ask::UserAct {
                plan_id: plan_id.clone(),
                revision,
                action,
                data,
            },
            crate::agent::GoalCaller::Default,
        ),
    };
    let answered = match member {
        Some(member) => member.agent.goal_as(ask, attribution).await?,
        None => goaltool::nobody(&ask, app.clock.now_ms()),
    };
    if answered.exit != 0 {
        return Err(conflict(goaltool::refusal(&answered)));
    }
    let mut plan: Value = serde_json::from_str(answered.stdout.trim()).unwrap_or(Value::Null);
    crate::keeper::tell(&app, std::iter::once(&mut plan)).await;
    Ok(Json(json!({ "plan": plan })))
}

pub(crate) async fn ledger_page(
    app: &App,
    plan_id: &str,
    after: i64,
    limit: i128,
) -> Result<Value, ApiError> {
    let limit = clarp_goals_domain::validation::clamp_ledger_limit(limit);
    let (events, more) = match owner(app, plan_id) {
        None => app.fleet.past_ledger(plan_id.into(), after, limit).await?,
        Some(member) => {
            member
                .agent
                .goal_events(plan_id.into(), after, limit)
                .await?
        }
    };
    let mut sessions = HashMap::from([(String::new(), String::new())]);
    let next = events.last().map_or(after, |e| e.event_id);
    let mut rows = Vec::with_capacity(events.len());
    for event in events {
        let name = match sessions.entry(event.actor_agent_id.clone()) {
            std::collections::hash_map::Entry::Occupied(e) => e.into_mut(),
            std::collections::hash_map::Entry::Vacant(e) => {
                let session = app
                    .fleet
                    .stored_agent(event.actor_agent_id.clone())
                    .await?
                    .map(|r| r.session)
                    .unwrap_or_default();
                e.insert(session)
            }
        };
        let mut row = json!(event);
        row["actor_session"] = json!(name);
        rows.push(row);
    }
    Ok(json!({"plan_id":plan_id,"events":rows,"has_more":more,"next_after":next}))
}

async fn ledger(State(app): State<App>, Query(query): Params) -> Result<Json<Value>, ApiError> {
    let id = query.get("plan_id").map_or("", |s| s.trim());
    if id.is_empty() {
        return Err(ApiError::new(StatusCode::BAD_REQUEST, "plan_id required"));
    }
    let integer = |key: &str, default| {
        query
            .get(key)
            .filter(|s| !s.is_empty())
            .map_or(Some(default), |s| clarp_kernel::python::int(s))
            .ok_or_else(|| ApiError::new(StatusCode::BAD_REQUEST, "after and limit are integers"))
    };
    let after = i64::try_from(integer("after", 0)?).map_err(|_| {
        ApiError::new(
            StatusCode::BAD_REQUEST,
            "after outside signed integer range",
        )
    })?;
    Ok(Json(
        ledger_page(
            &app,
            id,
            after,
            integer("limit", clarp_goals_domain::validation::DEFAULT_LEDGER_LIMIT)?,
        )
        .await?,
    ))
}

async fn delegation_enable(
    State(app): State<App>,
    Json(body): Json<Value>,
) -> Result<Json<Value>, ApiError> {
    let field = |k| clarp_kernel::control::field(body.get(k));
    app.fleet
        .goal_delegation(crate::fleet::delegations::Request::Enable {
            principal: field("principal"),
            delegate: field("delegate"),
            reason: field("reason"),
        })
        .await
        .map(Json)
}
async fn delegation_stop(
    State(app): State<App>,
    Json(body): Json<Value>,
) -> Result<Json<Value>, ApiError> {
    let field = |k| clarp_kernel::control::field(body.get(k));
    app.fleet
        .goal_delegation(crate::fleet::delegations::Request::Stop {
            id: field("delegation_id"),
            reason: field("reason"),
        })
        .await
        .map(Json)
}
async fn delegation_list(
    State(app): State<App>,
    Query(query): Params,
) -> Result<Json<Value>, ApiError> {
    app.fleet
        .goal_delegation(crate::fleet::delegations::Request::List(
            query.get("session").map_or("", |s| s.trim()).into(),
        ))
        .await
        .map(Json)
}
pub fn routes() -> Router<App> {
    Router::new()
        .route(
            "/goal-ledger/delegations",
            get(delegation_list).post(delegation_enable),
        )
        .route("/goal-ledger/delegations/stop", post(delegation_stop))
        .route("/goal-ledger", get(ledger))
        .route("/task-plan", get(active))
        .route("/task-plans", get(plans))
        .route("/task-plan/document", get(document))
        .route("/task-plan/action", post(action))
}
