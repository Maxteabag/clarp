use axum::body::{Body, Bytes};
use axum::extract::{Path, Query, State};
use axum::http::{Method, Request, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use axum::{Json, Router};
use clarp_kernel::janitors::book::{Asked, Config, World};
use clarp_kernel::janitors::{self as rules, Refused, runs, schedule};
use clarp_kernel::python;
use serde::Deserialize;
use serde_json::{Map, Value, json};
use tower::ServiceExt as _;

use super::{Around, OWN_TOOL, keep};
use crate::agent::Unavailable;
use crate::edge::App;
use crate::fleet::{JanitorSeed, NotMade};

/// One request of the janitors' own routes, asked inside the Host: for the agents' tool,
/// which does what the Python tool does by asking what it asks. Answers the status and the
/// body.
pub(crate) async fn asked(
    app: &App,
    method: Method,
    path: &str,
    body: Option<&Value>,
) -> (u16, Value) {
    let said = body.map_or_else(Body::empty, |body| Body::from(body.to_string()));
    let Ok(request) = Request::builder().method(method).uri(path).body(said) else {
        return (400, json!({ "error": "Janitor route not found" }));
    };
    let response = match routes().with_state(app.clone()).oneshot(request).await {
        Ok(response) => response,
        Err(never) => match never {},
    };
    let status = response.status().as_u16();
    let bytes = axum::body::to_bytes(response.into_body(), usize::MAX).await;
    let body = serde_json::from_slice(&bytes.unwrap_or_default()).unwrap_or(Value::Null);
    (status, body)
}

/// A janitor as it goes out: with both sides of its scope named, also where what is kept
/// names none (the janitors of the Host's own watch every agent).
pub(super) fn as_sent(mut janitor: Value) -> Value {
    let mut scope = json!({ "agent_ids": [], "exclude_agent_ids": [] });
    if let (Some(whole), Some(kept)) = (scope.as_object_mut(), janitor["scope"].as_object()) {
        whole.extend(kept.clone());
        janitor["scope"] = scope;
    }
    janitor
}

fn refusal(refused: &Refused) -> Response {
    let status = StatusCode::from_u16(refused.status).unwrap_or(StatusCode::BAD_REQUEST);
    (status, Json(refused.told())).into_response()
}

/// What the Python Host answers where it was given something it cannot read.
fn bad(why: &str) -> Response {
    (StatusCode::BAD_REQUEST, Json(json!({ "error": why }))).into_response()
}

fn no_route(what: &str) -> Response {
    let why = json!({ "error": format!("Janitor {what} not found") });
    (StatusCode::NOT_FOUND, Json(why)).into_response()
}

fn unavailable(why: &Unavailable) -> Response {
    let why = json!({ "error": why.0 });
    (StatusCode::SERVICE_UNAVAILABLE, Json(why)).into_response()
}

/// A body as the Python Host reads one: nothing is an empty object, and what is no object
/// is nothing.
fn object(body: &Bytes) -> Option<Asked> {
    if body.is_empty() {
        return Some(Map::new());
    }
    match serde_json::from_slice(body) {
        Ok(Value::Object(fields)) => Some(fields),
        _ => None,
    }
}

/// The revision an app says it saw, as the Python Host reads it (`janitor_http._revision`):
/// a whole number above nothing, also written as a text.
pub(super) fn revision(said: Option<&Value>) -> Result<Value, &'static str> {
    let number = match said {
        Some(Value::Bool(_)) => return Err("expected_revision must be an integer"),
        Some(Value::Number(number)) => match (number.as_i64(), number.as_f64()) {
            (Some(whole), _) => Some((i128::from(whole), false)),
            (None, Some(fraction)) if fraction.is_finite() => {
                Some((fraction.trunc() as i128, fraction.fract() != 0.0))
            }
            _ => None,
        },
        Some(Value::String(written)) => python::int(written).map(|whole| (whole, false)),
        _ => None,
    };
    match number {
        None => Err("expected_revision is required"),
        Some((whole, fraction)) if whole < 1 || fraction => {
            Err("expected_revision must be a positive integer")
        }
        Some((whole, _)) => Ok(json!(u64::try_from(whole).unwrap_or(u64::MAX))),
    }
}

/// Tells the apps to read the janitors again.
pub(crate) fn changed(app: &App) {
    let told = json!({ "type": "agent-roster", "kind": "janitor-changed" });
    app.hub.publish(told, app.clock.now_ms());
}

/// `GET /janitors`: the janitors of this Host, and what a Host offers.
async fn list(State(app): State<App>) -> Response {
    let listed = app.janitors.read(&app, |book, world, now_ms| {
        let shown = book.listed(world).into_iter();
        let shown = shown.filter_map(|id| book.shown(&id, world, now_ms).ok());
        shown.map(as_sent).collect::<Vec<Value>>()
    });
    match listed.await {
        Ok(mut janitors) => {
            for janitor in &mut janitors {
                crate::label_checker::show_cadence(&app, janitor).await;
            }
            Json(json!({
                "janitors": janitors,
                "templates": rules::templates(),
                "triggers": rules::triggers(),
                // A scheduled task runs here; turning any other job on is refused in words.
                "runtime_available": true,
                "providers": [],
            }))
            .into_response()
        }
        Err(why) => unavailable(&why),
    }
}

/// `GET /janitors/<session>`.
async fn one(State(app): State<App>, Path(key): Path<String>) -> Response {
    let shown = app
        .janitors
        .read(&app, |book, world, now_ms| book.shown(&key, world, now_ms));
    match shown.await {
        Ok(Ok(mut janitor)) => {
            crate::label_checker::show_cadence(&app, &mut janitor).await;
            Json(json!({ "janitor": as_sent(janitor) })).into_response()
        }
        Ok(Err(refused)) => refusal(&refused),
        Err(why) => unavailable(&why),
    }
}

#[derive(Debug, Deserialize)]
struct Runs {
    limit: Option<String>,
}

/// A count an address carries, as Python's `int()` reads it; `Err` in its words.
fn count(said: Option<&str>, otherwise: i128) -> Result<i128, String> {
    match said {
        None => Ok(otherwise),
        Some(written) => python::int(written).ok_or_else(|| {
            let written = python::text(written);
            format!("invalid literal for int() with base 10: {written}")
        }),
    }
}

/// `GET /janitors/<session>/runs?limit=N`: what a janitor did, the newest run first.
async fn more(
    State(app): State<App>,
    Path((key, what)): Path<(String, String)>,
    Query(query): Query<Runs>,
) -> Response {
    if what == "effective-model-chain" {
        return match app
            .janitors
            .read(&app, |book, world, _| {
                let agent = world.agent(&key)?;
                let config = book.configs.get(&agent.agent_id)?;
                Some(book.model_policy.effective(&key, &agent, config))
            })
            .await
        {
            Ok(Some(chain)) => Json(chain).into_response(),
            Ok(None) => refusal(&Refused::new(404, "not_found", "Janitor unavailable")),
            Err(why) => unavailable(&why),
        };
    }
    let shown = app
        .janitors
        .read(&app, |book, world, now_ms| book.shown(&key, world, now_ms));
    match shown.await {
        Ok(Ok(_)) => {}
        Ok(Err(refused)) => return refusal(&refused),
        Err(why) => return unavailable(&why),
    }
    if what != "runs" {
        return no_route("route");
    }
    let limit = match count(query.limit.as_deref(), i128::from(runs::RUNS_SHOWN)) {
        Ok(limit) => i64::try_from(limit.clamp(1, 100)).unwrap_or(runs::RUNS_SHOWN),
        Err(why) => return bad(&why),
    };
    let read = app
        .janitors
        .read(&app, |book, world, _| book.runs_of(&key, limit, world));
    match read.await {
        Ok(Ok(mut runs)) => {
            // A run of the Goal keeper says what it did with each goal.
            crate::keeper::with_receipts(&app, &mut runs).await;
            Json(json!({ "runs": runs })).into_response()
        }
        Ok(Err(refused)) => refusal(&refused),
        Err(why) => unavailable(&why),
    }
}

/// `GET /janitor-triggers`.
async fn triggers() -> Json<Value> {
    Json(json!({ "triggers": rules::triggers() }))
}

#[derive(Debug, Deserialize)]
struct Preview {
    cron: Option<String>,
    timezone: Option<String>,
    count: Option<String>,
}

/// `GET /janitor-triggers/preview?cron=&timezone=&count=`: when a schedule would run next,
/// without keeping it.
async fn preview(State(app): State<App>, Query(query): Query<Preview>) -> Response {
    let (expression, zone) = (
        query.cron.unwrap_or_default(),
        query.timezone.unwrap_or_default(),
    );
    let asked = match count(query.count.as_deref(), 3) {
        Ok(asked) => i64::try_from(asked.clamp(1, 10)).unwrap_or(3),
        Err(why) => return bad(&why),
    };
    match schedule::preview(&expression, &zone, app.clock.now_ms(), asked) {
        Ok(next_runs) => Json(json!({ "next_runs": next_runs, "timezone": zone })).into_response(),
        Err(why) => bad(&why),
    }
}

/// The fields of a request that are a janitor's own to say.
fn fields(asked: &Asked, keys: &[&str]) -> Asked {
    let named = keys.iter().filter_map(|key| {
        let value = asked.get(*key)?;
        Some(((*key).to_string(), value.clone()))
    });
    named.collect()
}

/// `POST /janitors`: an agent is made a janitor, paused, with the job a request names.
async fn make(State(app): State<App>, body: Bytes) -> Response {
    let Some(asked) = object(&body) else {
        return bad("Expected a JSON object");
    };
    let key = match asked.get("session") {
        Some(Value::String(session)) => python::strip(session).to_string(),
        Some(Value::Null | Value::Bool(false)) | None => String::new(),
        Some(other) => other.to_string(),
    };
    // A janitor that is made as a new agent: one request however often it is sent. A session
    // is kept for it, its agent is made as a janitor, it is given its job like any other, and
    // what is answered is kept as the answer to the request.
    let mut request = None;
    let key = if key.is_empty() {
        let request_id = asked.get("request_id").cloned().unwrap_or(Value::Null);
        let said = Value::Object(asked.clone());
        let begun = app.janitors.begin(&app, &request_id, &said);
        let begun = match begun.await {
            Ok(Ok(begun)) => begun,
            Ok(Err(refused)) => return refusal(&refused),
            Err(why) => return unavailable(&why),
        };
        if begun.completed {
            let answered = begun.response.unwrap_or(Value::Null);
            return Json(json!({ "janitor": as_sent(answered) })).into_response();
        }
        if begun.agent_id.is_none() {
            let who = &begun.identity;
            let seed = JanitorSeed {
                agent_id: None,
                session: begun.session.clone(),
                persona: who.persona.clone(),
                backend: who.backend.clone(),
                cwd: who.cwd.clone(),
                model: who.model.clone(),
                effort: who.effort.clone(),
            };
            let made = match app.fleet.make_janitor(seed).await {
                Ok(Ok(made)) => made,
                Ok(Err(not_made)) => {
                    let why = match not_made {
                        NotMade::Refused(why) => why,
                        NotMade::Occupied { session, .. } => {
                            format!("The session {session} belongs to another agent")
                        }
                        NotMade::Told(told) => told.message,
                    };
                    return refusal(&Refused::new(409, "creation_conflict", why));
                }
                Err(why) => return unavailable(&why),
            };
            let linked = app.janitors.update(&app, |book, _, _| {
                book.creation_made(&begun.request_id, &made.agent_id);
            });
            if let Err(why) = linked.await {
                return unavailable(&why);
            }
        }
        request = Some(begun.request_id.clone());
        begun.session
    } else {
        key
    };
    let job = fields(
        &asked,
        &[
            "template_id",
            "scope",
            "attachments",
            "options",
            "execution",
        ],
    );
    let made = app.janitors.change(&app, &key, |book, world, now_ms| {
        book.create(&key, &job, world, now_ms)
    });
    let janitor = match made.await {
        Ok(Ok(janitor)) => janitor,
        Ok(Err(refused)) => return refusal(&refused),
        Err(why) => return unavailable(&why),
    };
    let janitor = match request {
        None => janitor,
        Some(request_id) => {
            let finished = app.janitors.update(&app, |book, world, now_ms| {
                book.complete_creation(&request_id, &key, world, now_ms)
            });
            match finished.await {
                Ok((Ok(janitor), _)) => janitor,
                Ok((Err(refused), _)) => return refusal(&refused),
                Err(why) => return unavailable(&why),
            }
        }
    };
    changed(&app);
    Json(json!({ "janitor": as_sent(janitor) })).into_response()
}

/// Whether a janitor can be given another tool now: it has no conversation with the tool it
/// has, and no turn of it runs or waits. A janitor that answers one request at a time never
/// has either.
pub(crate) fn tool_can_change(app: &App, key: &str) -> bool {
    let directory = app.fleet.directory();
    let Some(member) = directory.janitor(key) else {
        return false;
    };
    let status = &member.agent.view().status;
    status.backend_session.is_none() && status.live.is_none() && status.waiting.is_empty()
}

/// `POST /janitors/<session>/configure`, `/enabled`, `/reset-defaults`, `/adopt-options`.
async fn change(
    State(app): State<App>,
    Path((key, action)): Path<(String, String)>,
    body: Bytes,
) -> Response {
    let Some(asked) = object(&body) else {
        return bad("Expected a JSON object");
    };
    // The janitor has to be there before anything it is asked is read.
    let there = app
        .janitors
        .read(&app, |book, world, now_ms| book.shown(&key, world, now_ms));
    let agent = match there.await {
        Ok(Ok(janitor)) => janitor,
        Ok(Err(refused)) => return refusal(&refused),
        Err(why) => return unavailable(&why),
    };
    let seen = match revision(asked.get("expected_revision")) {
        Ok(seen) => seen,
        Err(why) => return bad(why),
    };
    let done = match action.as_str() {
        "configure" => {
            let keys = [
                "template_id",
                "scope",
                "attachments",
                "model",
                "effort",
                "execution",
                "backend",
                "options",
            ];
            let job = fields(&asked, &keys);
            // A janitor is given another tool while it has no conversation with the one it
            // has: one that has is started again to change its tool, which this Host does
            // not do yet.
            let another = job.get("backend").filter(|named| !named.is_null());
            let another = another.is_some_and(|named| *named != agent["backend"]);
            if another && !tool_can_change(&app, &key) {
                return refusal(&Refused::new(
                    400,
                    "invalid_janitor",
                    "Unsupported Janitor backend",
                ));
            }
            let configured = app.janitors.change(&app, &key, |book, world, now_ms| {
                book.configure(&key, &seen, &job, world, now_ms)
            });
            configured.await
        }
        "reset-defaults" => {
            let reset = app.janitors.change(&app, &key, |book, world, now_ms| {
                book.reset_defaults(&key, &seen, world, now_ms)
            });
            reset.await
        }
        "enabled" => {
            let Some(Value::Bool(on)) = asked.get("enabled") else {
                return bad("enabled must be true or false");
            };
            let on = *on;
            let seats =
                app.config.accounts == clarp_kernel::recovery::Accounts::Select && app.seats.told();
            let job = agent["template_id"].as_str().unwrap_or_default();
            if on && !rules::runs_here(job, seats) {
                let why = rules::cannot_run(seats);
                let told = Refused::new(503, "janitor_runtime_unavailable", why);
                return refusal(&told);
            }
            let turned = app.janitors.change(&app, &key, |book, world, now_ms| {
                book.set_enabled(&key, &seen, on, world, now_ms)?;
                Ok(Vec::new())
            });
            turned.await
        }
        "release" => {
            let successor = (
                asked.get("successor_session"),
                asked.get("successor_revision"),
            );
            let let_go = app.janitors.change(&app, &key, |book, world, now_ms| {
                book.release(&key, &seen, successor, world, now_ms)
            });
            return match let_go.await {
                Ok(Ok(janitor)) => {
                    changed(&app);
                    let told =
                        json!({ "janitor": as_sent(janitor), "cancellation_pending": false });
                    Json(told).into_response()
                }
                Ok(Err(refused)) => refusal(&refused),
                Err(why) => unavailable(&why),
            };
        }
        "adopt-options" => {
            let options = asked.get("options").cloned().unwrap_or(Value::Null);
            let adopted = app.janitors.change(&app, &key, |book, world, now_ms| {
                book.adopt_options(&key, &seen, &options, world, now_ms)?;
                Ok(Vec::new())
            });
            return match adopted.await {
                Ok(Ok(janitor)) => {
                    changed(&app);
                    Json(json!({ "janitor": as_sent(janitor) })).into_response()
                }
                Ok(Err(refused)) => refusal(&refused),
                Err(why) => unavailable(&why),
            };
        }
        _ => return no_route("action"),
    };
    match done {
        Ok(Ok(janitor)) => {
            changed(&app);
            // A turn that was cut off may still be ending.
            let pending = janitor["cancellation_pending"] == true;
            let told = json!({ "janitor": as_sent(janitor), "cancellation_pending": pending });
            Json(told).into_response()
        }
        Ok(Err(refused)) => refusal(&refused),
        Err(why) => unavailable(&why),
    }
}

#[derive(Debug, Deserialize)]
struct Seen {
    expected_revision: Option<String>,
}

/// `DELETE /janitors/<session>?expected_revision=N`: the janitor is paused for good and its
/// agent put away. Who it was and what it did stay.
async fn remove(
    State(app): State<App>,
    Path(key): Path<String>,
    Query(query): Query<Seen>,
) -> Response {
    let said = query.expected_revision.map(Value::String);
    let seen = match revision(said.as_ref()) {
        Ok(seen) => seen,
        Err(why) => return bad(why),
    };
    let removed = app.janitors.change(&app, &key, |book, world, now_ms| {
        book.remove(&key, &seen, world, now_ms)
    });
    match removed.await {
        Ok(Ok(janitor)) => {
            changed(&app);
            let pending = janitor["cancellation_pending"] == true;
            Json(json!({ "ok": true, "cancellation_pending": pending })).into_response()
        }
        Ok(Err(refused)) => refusal(&refused),
        Err(why) => unavailable(&why),
    }
}

/// `GET /janitor-runs/<run>/context`: what a run is given to read when its turn begins.
async fn run_read(State(app): State<App>, Path(rest): Path<String>) -> Response {
    let Some((run_id, "context")) = rest.split_once('/') else {
        return no_route("route");
    };
    let read = app
        .janitors
        .read(&app, |book, world, _| book.context(run_id, world));
    match read.await {
        Ok(Ok(context)) => Json(context).into_response(),
        Ok(Err(refused)) => refusal(&refused),
        Err(why) => unavailable(&why),
    }
}

/// What a request says under a key, as the Python Host makes a text of it (`str(x or "")`):
/// nothing, no, zero and what is empty are no text.
fn text_of(asked: &Asked, key: &str) -> String {
    match asked.get(key) {
        Some(Value::String(text)) => text.clone(),
        None | Some(Value::Null | Value::Bool(false)) => String::new(),
        Some(Value::Number(number)) if number.as_f64() == Some(0.0) => String::new(),
        Some(Value::Array(items)) if items.is_empty() => String::new(),
        Some(Value::Object(fields)) if fields.is_empty() => String::new(),
        Some(other) => python::repr(other),
    }
}

/// `POST /janitor-runs/<run>/activity`: what a run says of itself before it ends:
/// `worked`, `idle` or `failed`, and one line.
async fn run_said(State(app): State<App>, Path(rest): Path<String>, body: Bytes) -> Response {
    let Some(asked) = object(&body) else {
        return bad("Expected a JSON object");
    };
    let Some((run_id, "activity")) = rest.split_once('/') else {
        return no_route("route");
    };
    let (activity, summary) = (text_of(&asked, "activity"), text_of(&asked, "summary"));
    let said = app.janitors.update(&app, |book, world, _| {
        book.report(run_id, &activity, &summary, world)
    });
    match said.await {
        Ok((Ok(activity), _)) => {
            changed(&app);
            Json(json!({ "activity": activity })).into_response()
        }
        Ok((Err(refused), _)) => refusal(&refused),
        Err(why) => unavailable(&why),
    }
}

/// The janitors a Host installs for itself, each once: an agent of its own for each job,
/// under the id and the session name it has on every Host, paused. Run when the Host
/// starts; what is installed already is left as its owner set it.
pub async fn install(app: &App) -> Result<(), Unavailable> {
    let mut held = app.janitors.held(app).await?;
    let Some(book) = held.as_mut() else {
        return Ok(());
    };
    if rules::roles()
        .iter()
        .all(|role| book.builtins.values().any(|installed| installed == role))
    {
        return Ok(());
    }
    let before = book.clone();
    let now_ms = app.clock.now_ms();
    for role in rules::roles() {
        if book.builtins.values().any(|installed| installed == role) {
            continue;
        }
        let Ok(job) = rules::template(role) else {
            continue;
        };
        let Some(agent_id) = rules::own_id(role) else {
            continue;
        };
        // The tool its job recommends, where this Host has it; the model and the effort
        // that go with that tool, and none with another.
        let recommended = job["recommended_backend"].as_str().unwrap_or(OWN_TOOL);
        let has = clarp_backend::by_id(recommended).is_some();
        let backend = if has { recommended } else { OWN_TOOL };
        let word = |key: &str| {
            job[key]
                .as_str()
                .filter(|_| has)
                .unwrap_or_default()
                .to_string()
        };
        let mut wanted = json!({ "executor": "ephemeral", "provider": backend });
        if let (Some(wanted), Some(seed)) =
            (wanted.as_object_mut(), job["seed_execution"].as_object())
        {
            wanted.extend(seed.clone());
        }
        // A way to run that this Host's tools have not (shut off from everything) is left out.
        let plain = json!({ "executor": "ephemeral", "provider": backend });
        let execution = rules::execution(role, Some(&wanted), backend)
            .or_else(|_| rules::execution(role, Some(&plain), backend));
        let Ok(execution) = execution else {
            continue;
        };
        let directory = app.fleet.directory();
        let session = match directory.anyone(&format!("clarp-{role}")) {
            None => format!("clarp-{role}"),
            Some(_) => format!("clarp-{role}-{}", &agent_id[..8]),
        };
        let seed = JanitorSeed {
            agent_id: Some(agent_id.to_string()),
            session,
            persona: job["name"].as_str().unwrap_or(role).to_string(),
            backend: backend.to_string(),
            cwd: String::new(),
            model: word("recommended_model"),
            effort: word("recommended_effort"),
        };
        // An id or a session another member has: this one is not installed, and the Host
        // starts without it.
        let Ok(made) = app.fleet.make_janitor(seed).await? else {
            continue;
        };
        let first = job["default_trigger_id"].as_str().unwrap_or_default();
        let seeds = match job["seed_attachments"].as_array() {
            Some(seeds) => seeds.clone(),
            None => vec![json!({ "trigger_id": first, "config": {} })],
        };
        let asked: Vec<Value> = seeds
            .iter()
            .map(|seed| {
                let trigger = seed["trigger_id"].as_str().unwrap_or_default();
                let id = if trigger == first {
                    format!("builtin-{role}-v1")
                } else {
                    format!("builtin-{role}-{trigger}-v1")
                };
                json!({ "attachment_id": id, "trigger_id": trigger, "config": seed["config"] })
            })
            .collect();
        let mut world = Around::new(app);
        let mut keeping = Installing { world: &mut world };
        let Ok(taken) = rules::attachment_values(&json!(asked), &made.agent_id, role, &mut keeping)
        else {
            continue;
        };
        // The one that finds whom a spoken message is for comes with its options chosen: the
        // Python Host installs it with what its owner had set for the router before there
        // were janitors, which on a Host where nothing was set is what the job has by default.
        let mut options = Map::new();
        if role == "message-delegator" {
            for option in job["options"].as_array().map_or(&[][..], Vec::as_slice) {
                if let Some(key) = option["key"].as_str() {
                    options.insert(key.to_string(), option["default"].clone());
                }
            }
        }
        let config = Config {
            template_id: role.clone(),
            revision: 1,
            generation: 1,
            execution,
            options,
            created_at: now_ms,
            updated_at: now_ms,
            ..Config::default()
        };
        book.install(role, &made.agent_id, config, taken);
    }
    if *book != before {
        keep(app, Some(&before), book, Default::default()).await?;
    }
    Ok(())
}

/// Whoever keeps attachments while the Host's own janitors are installed: no attachment is
/// anybody's yet.
struct Installing<'a, 'b> {
    world: &'a mut Around<'b>,
}

impl rules::Kept for Installing<'_, '_> {
    fn attachment_free(&self, _attachment_id: &str, _agent_id: &str) -> bool {
        true
    }

    fn zone(&self, name: &str) -> bool {
        self.world.zone(name)
    }

    fn draw(&mut self) -> String {
        self.world.draw()
    }
}

/// The job each janitor has, by the agent's id: for whoever shows a janitor's row.
pub async fn jobs(app: &App) -> std::collections::BTreeMap<String, String> {
    let jobs = app.janitors.read(app, |book, _, _| {
        let all = book.configs.iter();
        all.map(|(id, config)| (id.clone(), config.template_id.clone()))
            .collect()
    });
    jobs.await.unwrap_or_default()
}

async fn policy(State(app): State<App>) -> Response {
    match app
        .janitors
        .read(&app, |book, _, _| json!(book.model_policy))
        .await
    {
        Ok(value) => Json(value).into_response(),
        Err(why) => unavailable(&why),
    }
}

async fn set_policy(State(app): State<App>, body: Bytes) -> Response {
    let Some(body) = object(&body) else {
        return bad("Expected a JSON object");
    };
    let configuration = body.get("configuration").unwrap_or(&Value::Null);
    // A policy that names Antigravity can be saved before any client has opened its picker.
    if configuration["model_chain"]
        .as_array()
        .is_some_and(|chain| {
            chain.iter().any(|model| {
                model["provider"].as_str().is_some_and(|provider| {
                    clarp_backend::canonical_id(provider) == clarp_backend::agy_acp::ID
                })
            })
        })
    {
        app.models.found_once(app.clock.now_ms()).await;
    }
    let result = app
        .janitors
        .with(&app, |book, world, _| {
            book.model_policy.configure(
                configuration,
                body.get("expected_revision").unwrap_or(&Value::Null),
                world,
                &book.configs,
            )
        })
        .await;
    match result {
        Ok(Ok(value)) => Json(value).into_response(),
        Ok(Err(why)) if why.code.is_empty() => bad(&why.message),
        Ok(Err(why)) => refusal(&why),
        Err(why) => unavailable(&why),
    }
}

pub fn routes() -> Router<App> {
    Router::new()
        .route("/janitor-policy", get(policy).post(set_policy))
        .route("/janitors", get(list).post(make))
        .route("/janitors/{session}", get(one).delete(remove))
        .route("/janitors/{session}/{action}", get(more).post(change))
        .route("/janitor-triggers", get(triggers))
        .route("/janitor-triggers/preview", get(preview))
        .route("/janitor-runs/{*rest}", get(run_read).post(run_said))
}

