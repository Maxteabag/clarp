//! Schedules at the Host's edge: a prompt an agent is sent at times a cron expression names.
//!
//! The pure rules live in [`clarp_schedules`]. Here is where they are asked: by an app's
//! screen and an agent's own tool (`clarp-admin schedule`), one request at a time; where the
//! schedules are kept (with the fleet, whole); and the runner that looks for what is due,
//! moves each schedule on first and then sends its prompt to its agent, as something the
//! Host sends by itself: nobody is waited for, and nothing is said aloud.

use std::collections::HashMap;
use std::time::Duration;

use axum::body::Bytes;
use axum::extract::{Path, Query, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::routing::{delete, get, post};
use axum::{Json, Router};
use clarp_protocol::requests::SendRequest;
use clarp_schedules::{Made, Schedule, Schedules, request};
use serde_json::{Value, json};

use crate::agent::Unavailable;
use crate::edge::{self, ApiError, App};
use crate::ids;

/// What this desk keeps, declared once (`kept.rs`: the registry walks it at every start).
pub(crate) const KEPT: &[crate::kept::Kind] =
    &[crate::kept::Kind::book(KIND, crate::kept::Key::Plain, fits_book).by_entries(unfit_entries)];

/// The kind of thing the schedules are, among what is left with the fleet, and their name.
const KIND: &str = "schedule";
const ALL: &str = "all";

/// The schedules of this Host. `None` until they were read where they are kept.
#[derive(Default)]
pub struct Desk {
    schedules: tokio::sync::Mutex<Option<Schedules>>,
    /// The schedules kept that are not schedules of this Host's, put back with every save.
    carried: std::sync::Mutex<crate::kept::Carried>,
    /// Wakes the runner when a schedule is created, updated, toggled, or removed.
    wake: tokio::sync::Notify,
}

fn fits_book(stored: &[u8]) -> bool {
    crate::kept::fits_carried::<Vec<Schedule>, Schedule>(stored, &[])
}

fn unfit_entries(stored: &[u8]) -> Vec<String> {
    crate::kept::unfit::<Vec<Schedule>, Schedule>(stored, &[])
}

impl Desk {
    /// One request on the schedules. What it changed is kept before this answers.
    pub async fn ask<T>(
        &self,
        app: &App,
        ask: impl FnOnce(&mut Schedules, i64) -> T,
    ) -> Result<T, Unavailable> {
        let mut held = self.schedules.lock().await;
        if held.is_none() {
            // Through the loader: what cannot be read is no schedule, and nothing is sent on a
            // guess; a schedule that is not one of this Host's is carried through (`kept.rs`).
            let (rows, carried) = app
                .fleet
                .read_book::<Vec<Schedule>, Schedule>(KIND, ALL, &[])
                .await?;
            if let Ok(mut kept) = self.carried.lock() {
                *kept = carried;
            }
            *held = Some(Schedules::kept(rows));
        }
        let Some(schedules) = held.as_mut() else {
            return Err(Unavailable::new(
                "the schedules could not be read".to_string(),
            ));
        };
        let mut next = schedules.clone();
        let answer = ask(&mut next, app.clock.now_ms());
        if next != *schedules {
            let carried = self.carried.lock().map(|c| c.clone()).unwrap_or_default();
            let kept = crate::kept::saved(&next.rows(), &carried);
            app.fleet.keep(KIND, ALL.to_string(), Some(kept)).await?;
            *schedules = next;
            self.wake.notify_one();
        }
        Ok(answer)
    }

    /// Takes any due schedules without cloning or saving when nothing is due.
    async fn take_due(&self, app: &App) -> Result<Vec<(String, String, String)>, Unavailable> {
        let mut held = self.schedules.lock().await;
        if held.is_none() {
            let (rows, carried) = app
                .fleet
                .read_book::<Vec<Schedule>, Schedule>(KIND, ALL, &[])
                .await?;
            if let Ok(mut kept) = self.carried.lock() {
                *kept = carried;
            }
            *held = Some(Schedules::kept(rows));
        }
        let Some(schedules) = held.as_mut() else {
            return Err(Unavailable::new(
                "the schedules could not be read".to_string(),
            ));
        };
        let now = app.clock.now_ms();
        if !schedules.has_due(now) {
            return Ok(Vec::new());
        }
        let mut next = schedules.clone();
        let due = next.run(now);
        if next != *schedules {
            let carried = self.carried.lock().map(|c| c.clone()).unwrap_or_default();
            let kept = crate::kept::saved(&next.rows(), &carried);
            app.fleet.keep(KIND, ALL.to_string(), Some(kept)).await?;
            *schedules = next;
        }
        Ok(due)
    }

    /// A schedule is made for the agent a request names by its session or its id. `Err`:
    /// why not, in words.
    pub async fn create(
        &self,
        app: &App,
        (named, name, cron, prompt): (&str, &str, &str, &str),
        enabled: bool,
    ) -> Result<Result<Value, String>, Unavailable> {
        let directory = app.fleet.directory();
        let by_id = || {
            let mut members = directory.members.iter();
            members.find(|member| member.record.agent_id == named)
        };
        let member = directory.by_session(named).or_else(by_id);
        let agent = member.map(|member| {
            (
                member.record.agent_id.as_str(),
                member.record.session.as_str(),
            )
        });
        let made = Made {
            agent,
            named,
            name,
            cron,
            prompt,
            enabled,
        };
        let new_id = ids::hex(16);
        self.ask(app, |schedules, now| {
            let made = schedules.create(&made, &new_id, now);
            made.map(|schedule| json!(schedule))
        })
        .await
    }

    /// The runner's turn: what is due is moved on, and its prompts are sent.
    async fn run(&self, app: &App) {
        let Ok(due) = self.take_due(app).await else {
            return;
        };
        for (agent_id, _, prompt) in due {
            // To the agent the schedule is for, whatever its session is called now. One
            // that is no more is sent nothing.
            let directory = app.fleet.directory();
            let mut members = directory.members.iter();
            let Some(member) = members.find(|member| member.record.agent_id == agent_id) else {
                continue;
            };
            let request = SendRequest {
                session: member.record.session.clone(),
                text: prompt,
                client_msg_id: Some(format!("schedule-{}", ids::hex(8))),
                synthesize_audio: Some(false),
                hands_free: Some(false),
                force_session: Some(true),
                origin: Some("automation".to_string()),
                ..SendRequest::default()
            };
            if let Err(refused) = edge::send_scheduled_prompt(app, request).await {
                eprintln!(
                    "clarp-host: a scheduled prompt for {} was not sent: {}",
                    member.record.session,
                    refused.message()
                );
            }
        }
    }
}

/// Starts the runner: it looks for what is due every so often, and wakes immediately when
/// schedules are created, updated, or toggled.
pub fn run(app: &App) {
    let app = app.clone();
    let every = Duration::from_millis(request::clamp_poll_interval_ms(
        app.config.schedules_checked_every_ms,
    ));
    tokio::spawn(async move {
        let desk = app.schedules.clone();
        loop {
            let timer_fired = tokio::select! {
                () = tokio::time::sleep(every) => true,
                () = desk.wake.notified() => false,
            };
            if timer_fired {
                crate::request_tool::settle_failed_waits(&app).await;
                desk.run(&app).await;
                crate::turn_retry::run_due(&app).await;
            } else {
                desk.run(&app).await;
            }
        }
    });
}

// ---- SOLID HTTP router port ----------------------------------------------------------------

/// Narrow SOLID port inverting `/agent-schedules*` and `/schedules/*` from concrete Host
/// storage so routes can be tested in-memory with zero disk I/O.
pub(crate) trait SchedulesPort: Clone + Send + Sync + 'static {
    fn list_schedules(
        &self,
        session: String,
        agent_id: String,
    ) -> futures_util::future::BoxFuture<'_, Result<Value, Unavailable>>;

    fn create_schedule(
        &self,
        input: request::CreateInput,
    ) -> futures_util::future::BoxFuture<'_, Result<Result<Value, String>, Unavailable>>;

    fn update_schedule(
        &self,
        schedule_id: String,
        patch: request::PatchInput,
    ) -> futures_util::future::BoxFuture<'_, Result<Result<Option<Value>, String>, Unavailable>>;

    fn delete_schedule(
        &self,
        schedule_id: String,
    ) -> futures_util::future::BoxFuture<'_, Result<bool, Unavailable>>;
}

impl SchedulesPort for App {
    fn list_schedules(
        &self,
        session: String,
        agent_id: String,
    ) -> futures_util::future::BoxFuture<'_, Result<Value, Unavailable>> {
        Box::pin(async move {
            let desk = self.schedules.clone();
            desk.ask(self, |schedules, _| {
                json!({ "schedules": schedules.list(&session, &agent_id) })
            })
            .await
        })
    }

    fn create_schedule(
        &self,
        input: request::CreateInput,
    ) -> futures_util::future::BoxFuture<'_, Result<Result<Value, String>, Unavailable>> {
        Box::pin(async move {
            let desk = self.schedules.clone();
            desk.create(
                self,
                (&input.session, &input.name, &input.cron, &input.prompt),
                input.enabled,
            )
            .await
        })
    }

    fn update_schedule(
        &self,
        schedule_id: String,
        patch: request::PatchInput,
    ) -> futures_util::future::BoxFuture<'_, Result<Result<Option<Value>, String>, Unavailable>> {
        Box::pin(async move {
            let desk = self.schedules.clone();
            let change = patch.as_change();
            desk.ask(self, |schedules, now| {
                let done = schedules.update(&schedule_id, &change, now);
                done.map(|schedule| schedule.map(|schedule| json!(schedule)))
            })
            .await
        })
    }

    fn delete_schedule(
        &self,
        schedule_id: String,
    ) -> futures_util::future::BoxFuture<'_, Result<bool, Unavailable>> {
        Box::pin(async move {
            let desk = self.schedules.clone();
            desk.ask(self, |schedules, _| schedules.delete(&schedule_id))
                .await
        })
    }
}

fn refuse(status: StatusCode, why: &str) -> Response {
    ApiError::new(status, why).into_response()
}

fn answered<T>(asked: Result<T, Unavailable>, shown: impl FnOnce(T) -> Response) -> Response {
    match asked {
        Ok(answer) => shown(answer),
        Err(unavailable) => ApiError::from(unavailable).into_response(),
    }
}

/// `GET /agent-schedules?session=&agent_id=`: the schedules of one agent, or all of them.
async fn list<P: SchedulesPort>(
    State(port): State<P>,
    Query(asked): Query<HashMap<String, String>>,
) -> Response {
    let (session, agent_id) = request::normalize_list_filter(
        asked.get("session").map(String::as_str),
        asked.get("agent_id").map(String::as_str),
    );
    answered(port.list_schedules(session, agent_id).await, |listed| {
        Json(listed).into_response()
    })
}

/// `POST /agent-schedules` with `{session, name, cron_expression, prompt, enabled}`: a
/// schedule is made.
async fn create<P: SchedulesPort>(State(port): State<P>, bytes: Bytes) -> Response {
    let input = match request::parse_create(&bytes) {
        Ok(input) => input,
        Err(why) => return refuse(StatusCode::BAD_REQUEST, why),
    };
    answered(port.create_schedule(input).await, |made| match made {
        Ok(schedule) => {
            let made = json!({ "ok": true, "schedule": schedule });
            (StatusCode::CREATED, Json(made)).into_response()
        }
        Err(why) => refuse(StatusCode::BAD_REQUEST, &why),
    })
}

/// `POST /agent-schedules/toggle` with `{schedule_id, enabled}`: a schedule is turned off
/// or on.
async fn toggle<P: SchedulesPort>(State(port): State<P>, bytes: Bytes) -> Response {
    let input = match request::parse_toggle(&bytes) {
        Ok(input) => input,
        Err(why) => return refuse(StatusCode::BAD_REQUEST, why),
    };
    let patch = request::PatchInput {
        enabled: Some(input.enabled),
        ..request::PatchInput::default()
    };
    changed(&port, input.schedule_id, patch).await
}

/// A schedule is changed, and shown as it is now.
async fn changed<P: SchedulesPort>(
    port: &P,
    schedule_id: String,
    patch: request::PatchInput,
) -> Response {
    answered(port.update_schedule(schedule_id, patch).await, |done| match done {
        Ok(Some(schedule)) => Json(json!({ "ok": true, "schedule": schedule })).into_response(),
        Ok(None) => refuse(StatusCode::NOT_FOUND, "schedule not found"),
        Err(why) => refuse(StatusCode::BAD_REQUEST, &why),
    })
}

/// `POST /agent-schedules/delete` with `{schedule_id}`: a schedule is removed; the answer
/// says whether there was one.
async fn remove<P: SchedulesPort>(State(port): State<P>, bytes: Bytes) -> Response {
    let schedule_id = match request::parse_delete_id(&bytes) {
        Ok(id) => id,
        Err(why) => return refuse(StatusCode::BAD_REQUEST, why),
    };
    answered(port.delete_schedule(schedule_id).await, |removed| {
        Json(json!({ "ok": removed })).into_response()
    })
}

/// `DELETE /schedules/<id>`: a schedule is removed.
async fn remove_named<P: SchedulesPort>(
    State(port): State<P>,
    Path(schedule_id): Path<String>,
) -> Response {
    let schedule_id = request::normalize_path_id(&schedule_id).to_string();
    answered(port.delete_schedule(schedule_id).await, |removed| {
        if removed {
            Json(json!({ "ok": true })).into_response()
        } else {
            refuse(StatusCode::NOT_FOUND, "schedule not found")
        }
    })
}

/// `PATCH /schedules/<id>` with any of `{enabled, name, cron_expression, prompt}`: a
/// schedule is changed. What is given empty is left as it is.
async fn change_named<P: SchedulesPort>(
    State(port): State<P>,
    Path(schedule_id): Path<String>,
    bytes: Bytes,
) -> Response {
    let patch = match request::parse_patch(&bytes) {
        Ok(patch) => patch,
        Err(why) => return refuse(StatusCode::BAD_REQUEST, why),
    };
    changed(&port, request::normalize_path_id(&schedule_id).to_string(), patch).await
}

pub(crate) fn routes_for<P: SchedulesPort>() -> Router<P> {
    Router::new()
        .route("/agent-schedules", get(list::<P>).post(create::<P>))
        .route("/agent-schedules/toggle", post(toggle::<P>))
        .route("/agent-schedules/delete", post(remove::<P>))
        .route(
            "/schedules/{*schedule_id}",
            delete(remove_named::<P>).patch(change_named::<P>),
        )
}

pub fn routes() -> Router<App> {
    routes_for::<App>()
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod due_work_tests {
    use super::*;

    #[tokio::test]
    async fn the_cached_book_matches_what_the_store_accepted() {
        let place = crate::unkept::at_the_port::place("schedules-kept");
        let app = place.app().await;
        let desk = &app.schedules;
        let made = Made {
            agent: Some(("agent-id", "agent")),
            named: "agent",
            name: "weekly",
            cron: "0 12 * * 1",
            prompt: "weekly report",
            enabled: true,
        };
        let id = desk
            .ask(&app, |rows, now| {
                rows.create(&made, "schedule-id", now)
                    .map(|row| row.schedule_id.clone())
            })
            .await
            .unwrap()
            .unwrap();
        let read = |rows: &mut Schedules, _now| rows.get(&id).is_some();
        place.refuse_writes(Some(KIND));
        let refused = desk.ask(&app, |rows, _| rows.delete(&id)).await;
        assert!(refused.unwrap_err().0.contains("refused here"));
        assert!(desk.ask(&app, read).await.unwrap());
        assert!(Desk::default().ask(&app, read).await.unwrap());
        place.refuse_writes(None);
        assert!(desk.ask(&app, |rows, _| rows.delete(&id)).await.unwrap());
        assert!(!desk.ask(&app, read).await.unwrap());
        assert!(!Desk::default().ask(&app, read).await.unwrap());
    }
}
