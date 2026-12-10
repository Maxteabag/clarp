//! Concrete `App` adapter for [`super::routes::JanitorsPort`] and Host built-in janitor installer.

use axum::Json;
use axum::response::{IntoResponse, Response};
use clarp_kernel::janitors::book::{Asked, Config, World};
use clarp_kernel::janitors::{self as rules, Refused};
use clarp_kernel::python;
use futures_util::future::BoxFuture;
use serde_json::{Value, json};

use super::routes::{JanitorsPort, as_sent, bad, changed, fields, no_route, refusal, revision, tool_can_change, unavailable};
use super::{Around, OWN_TOOL, keep};
use crate::agent::Unavailable;
use crate::edge::App;
use crate::fleet::{JanitorSeed, NotMade};

impl JanitorsPort for App {
    fn now_ms(&self) -> i64 {
        self.clock.now_ms()
    }

    fn list_janitors(&self) -> BoxFuture<'_, Result<Vec<Value>, Unavailable>> {
        Box::pin(async move {
            let mut janitors = self
                .janitors
                .read(self, |book, world, now_ms| {
                    let shown = book.listed(world).into_iter();
                    let shown = shown.filter_map(|id| book.shown(&id, world, now_ms).ok());
                    shown.map(as_sent).collect::<Vec<Value>>()
                })
                .await?;
            for janitor in &mut janitors {
                crate::label_checker::show_cadence(self, janitor).await;
            }
            Ok(janitors)
        })
    }

    fn get_janitor(
        &self,
        key: String,
    ) -> BoxFuture<'_, Result<Result<Value, Refused>, Unavailable>> {
        Box::pin(async move {
            let shown = self
                .janitors
                .read(self, |book, world, now_ms| book.shown(&key, world, now_ms))
                .await?;
            match shown {
                Ok(mut janitor) => {
                    crate::label_checker::show_cadence(self, &mut janitor).await;
                    Ok(Ok(as_sent(janitor)))
                }
                Err(refused) => Ok(Err(refused)),
            }
        })
    }

    fn effective_model_chain(
        &self,
        key: String,
    ) -> BoxFuture<'_, Result<Option<Value>, Unavailable>> {
        Box::pin(async move {
            self.janitors
                .read(self, |book, world, _| {
                    let agent = world.agent(&key)?;
                    let config = book.configs.get(&agent.agent_id)?;
                    Some(book.model_policy.effective(&key, &agent, config))
                })
                .await
        })
    }

    fn list_runs(
        &self,
        key: String,
        limit: i64,
    ) -> BoxFuture<'_, Result<Result<Vec<Value>, Refused>, Unavailable>> {
        Box::pin(async move {
            let read = self
                .janitors
                .read(self, |book, world, _| book.runs_of(&key, limit, world))
                .await?;
            match read {
                Ok(mut runs) => {
                    crate::keeper::with_receipts(self, &mut runs).await;
                    Ok(Ok(runs))
                }
                Err(refused) => Ok(Err(refused)),
            }
        })
    }

    fn create_janitor(&self, asked: Asked) -> BoxFuture<'_, Response> {
        Box::pin(async move {
            let key = match asked.get("session") {
                Some(Value::String(session)) => python::strip(session).to_string(),
                Some(Value::Null | Value::Bool(false)) | None => String::new(),
                Some(other) => other.to_string(),
            };
            let mut request = None;
            let key = if key.is_empty() {
                let request_id = asked.get("request_id").cloned().unwrap_or(Value::Null);
                let said = Value::Object(asked.clone());
                let begun = match self.janitors.begin(self, &request_id, &said).await {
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
                    let made = match self.fleet.make_janitor(seed).await {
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
                    if let Err(why) = self
                        .janitors
                        .update(self, |book, _, _| {
                            book.creation_made(&begun.request_id, &made.agent_id);
                        })
                        .await
                    {
                        return unavailable(&why);
                    }
                }
                request = Some(begun.request_id.clone());
                begun.session
            } else {
                key
            };
            let job = fields(&asked, clarp_janitors::CREATE_FIELDS);
            let janitor = match self
                .janitors
                .change(self, &key, |book, world, now_ms| {
                    book.create(&key, &job, world, now_ms)
                })
                .await
            {
                Ok(Ok(janitor)) => janitor,
                Ok(Err(refused)) => return refusal(&refused),
                Err(why) => return unavailable(&why),
            };
            let janitor = match request {
                None => janitor,
                Some(request_id) => match self
                    .janitors
                    .update(self, |book, world, now_ms| {
                        book.complete_creation(&request_id, &key, world, now_ms)
                    })
                    .await
                {
                    Ok((Ok(janitor), _)) => janitor,
                    Ok((Err(refused), _)) => return refusal(&refused),
                    Err(why) => return unavailable(&why),
                },
            };
            changed(self);
            Json(json!({ "janitor": as_sent(janitor) })).into_response()
        })
    }

    fn change_janitor(
        &self,
        key: String,
        action: String,
        asked: Asked,
    ) -> BoxFuture<'_, Response> {
        Box::pin(async move {
            let agent = match self
                .janitors
                .read(self, |book, world, now_ms| book.shown(&key, world, now_ms))
                .await
            {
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
                    let job = fields(&asked, clarp_janitors::CONFIGURE_FIELDS);
                    let another =
                        clarp_janitors::is_backend_change_requested(&job, &agent["backend"]);
                    if another && !tool_can_change(self, &key) {
                        return refusal(&Refused::new(
                            400,
                            "invalid_janitor",
                            "Unsupported Janitor backend",
                        ));
                    }
                    self.janitors
                        .change(self, &key, |book, world, now_ms| {
                            book.configure(&key, &seen, &job, world, now_ms)
                        })
                        .await
                }
                "reset-defaults" => {
                    self.janitors
                        .change(self, &key, |book, world, now_ms| {
                            book.reset_defaults(&key, &seen, world, now_ms)
                        })
                        .await
                }
                "enabled" => {
                    let Some(Value::Bool(on)) = asked.get("enabled") else {
                        return bad("enabled must be true or false");
                    };
                    let on = *on;
                    let seats = self.config.accounts == clarp_kernel::recovery::Accounts::Select
                        && self.seats.told();
                    let job = agent["template_id"].as_str().unwrap_or_default();
                    if on && !rules::runs_here(job, seats) {
                        let why = rules::cannot_run(seats);
                        let told = Refused::new(503, "janitor_runtime_unavailable", why);
                        return refusal(&told);
                    }
                    self.janitors
                        .change(self, &key, |book, world, now_ms| {
                            book.set_enabled(&key, &seen, on, world, now_ms)?;
                            Ok(Vec::new())
                        })
                        .await
                }
                "release" => {
                    let successor = (
                        asked.get("successor_session"),
                        asked.get("successor_revision"),
                    );
                    return match self
                        .janitors
                        .change(self, &key, |book, world, now_ms| {
                            book.release(&key, &seen, successor, world, now_ms)
                        })
                        .await
                    {
                        Ok(Ok(janitor)) => {
                            changed(self);
                            let told = json!({
                                "janitor": as_sent(janitor),
                                "cancellation_pending": false
                            });
                            Json(told).into_response()
                        }
                        Ok(Err(refused)) => refusal(&refused),
                        Err(why) => unavailable(&why),
                    };
                }
                "adopt-options" => {
                    let options = asked.get("options").cloned().unwrap_or(Value::Null);
                    return match self
                        .janitors
                        .change(self, &key, |book, world, now_ms| {
                            book.adopt_options(&key, &seen, &options, world, now_ms)?;
                            Ok(Vec::new())
                        })
                        .await
                    {
                        Ok(Ok(janitor)) => {
                            changed(self);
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
                    changed(self);
                    let pending = janitor["cancellation_pending"] == true;
                    let told = json!({
                        "janitor": as_sent(janitor),
                        "cancellation_pending": pending
                    });
                    Json(told).into_response()
                }
                Ok(Err(refused)) => refusal(&refused),
                Err(why) => unavailable(&why),
            }
        })
    }

    fn remove_janitor(
        &self,
        key: String,
        seen: Value,
    ) -> BoxFuture<'_, Result<Result<Value, Refused>, Unavailable>> {
        Box::pin(async move {
            let removed = self
                .janitors
                .change(self, &key, |book, world, now_ms| {
                    book.remove(&key, &seen, world, now_ms)
                })
                .await?;
            if removed.is_ok() {
                changed(self);
            }
            Ok(removed)
        })
    }

    fn read_run_context(
        &self,
        run_id: String,
    ) -> BoxFuture<'_, Result<Result<Value, Refused>, Unavailable>> {
        Box::pin(async move {
            self.janitors
                .read(self, |book, world, _| book.context(&run_id, world))
                .await
        })
    }

    fn report_run_activity(
        &self,
        run_id: String,
        activity: String,
        summary: String,
    ) -> BoxFuture<'_, Result<Result<Value, Refused>, Unavailable>> {
        Box::pin(async move {
            let (result, _) = self
                .janitors
                .update(self, |book, world, _| {
                    book.report(&run_id, &activity, &summary, world)
                })
                .await?;
            if result.is_ok() {
                changed(self);
            }
            Ok(result)
        })
    }

    fn get_policy(&self) -> BoxFuture<'_, Result<Value, Unavailable>> {
        Box::pin(async move {
            self.janitors
                .read(self, |book, _, _| json!(book.model_policy))
                .await
        })
    }

    fn set_policy(
        &self,
        body: Asked,
    ) -> BoxFuture<'_, Result<Result<Value, Refused>, Unavailable>> {
        Box::pin(async move {
            let configuration = body.get("configuration").unwrap_or(&Value::Null);
            if clarp_janitors::policy_mentions_provider(
                configuration,
                clarp_backend::agy_acp::ID,
                clarp_backend::canonical_id,
            ) {
                self.models.found_once(self.clock.now_ms()).await;
            }
            self.janitors
                .with(self, |book, world, _| {
                    book.model_policy.configure(
                        configuration,
                        body.get("expected_revision").unwrap_or(&Value::Null),
                        world,
                        &book.configs,
                    )
                })
                .await
        })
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
        let recommended = job["recommended_backend"].as_str().unwrap_or(OWN_TOOL);
        let has = clarp_backend::by_id(recommended).is_some();
        let backend = clarp_janitors::resolve_builtin_backend(recommended, has);
        let word = |key: &str| {
            job[key]
                .as_str()
                .filter(|_| has)
                .unwrap_or_default()
                .to_string()
        };
        let (wanted, plain) = clarp_janitors::builtin_execution_candidates(job, backend);
        let execution = rules::execution(role, Some(&wanted), backend)
            .or_else(|_| rules::execution(role, Some(&plain), backend));
        let Ok(execution) = execution else {
            continue;
        };
        let directory = app.fleet.directory();
        let name_taken = directory.anyone(&format!("clarp-{role}")).is_some();
        let session = clarp_janitors::builtin_session_name(role, agent_id, name_taken);
        let seed = JanitorSeed {
            agent_id: Some(agent_id.to_string()),
            session,
            persona: job["name"].as_str().unwrap_or(role).to_string(),
            backend: backend.to_string(),
            cwd: String::new(),
            model: word("recommended_model"),
            effort: word("recommended_effort"),
        };
        let Ok(made) = app.fleet.make_janitor(seed).await? else {
            continue;
        };
        let asked = clarp_janitors::builtin_attachment_seeds(role, job);
        let mut world = Around::new(app);
        let mut keeping = Installing { world: &mut world };
        let Ok(taken) = rules::attachment_values(&json!(asked), &made.agent_id, role, &mut keeping)
        else {
            continue;
        };
        let options = clarp_janitors::builtin_default_options(role, job);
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
