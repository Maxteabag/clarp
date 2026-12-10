use axum::body::Bytes;
use axum::extract::{Path, Query, State};
use axum::http::StatusCode;
use axum::routing::{delete, get, post};
use axum::{Json, Router};
use clarp_kernel::{python, teams};
use clarp_teams::Error;
use futures_util::future::BoxFuture;
use serde::Deserialize;
use serde_json::{Map, Value, json};

use crate::edge::{ApiError, App};

/// Narrow SOLID port inverting the `/teams*` and `/team-nudging` HTTP router from concrete
/// `clarp_teams::Desk` SQLite persistence and Fleet directory lookups so routes can be tested
/// in-memory with zero disk I/O.
pub(crate) trait TeamsPort: Clone + Send + Sync + 'static {
    fn list_teams(&self) -> BoxFuture<'_, Result<Value, Error>>;
    fn create_team(&self, body: Map<String, Value>) -> BoxFuture<'_, Result<Value, Error>>;
    fn update_team(
        &self,
        id: String,
        body: Map<String, Value>,
    ) -> BoxFuture<'_, Result<Value, Error>>;
    fn add_member(&self, id: String, agent: String) -> BoxFuture<'_, Result<Value, Error>>;
    fn remove_member(&self, id: String, agent: String) -> BoxFuture<'_, Result<Value, Error>>;
    fn remove_team(&self, id: String) -> BoxFuture<'_, Result<Value, Error>>;
    fn set_nudging(&self, id: String, enabled: bool) -> BoxFuture<'_, Result<Value, Error>>;
    fn list_messages(&self, id: String, limit: usize) -> BoxFuture<'_, Result<Value, Error>>;
    fn post_message(&self, id: String, text: String) -> BoxFuture<'_, Result<Value, Error>>;
}

pub(crate) fn routes_for<P: TeamsPort>() -> Router<P> {
    Router::new()
        .route("/teams", get(list::<P>).post(create::<P>))
        .route("/teams/{id}", post(update::<P>).delete(remove_team::<P>))
        .route("/teams/{id}/members", post(add_member::<P>))
        .route("/teams/{id}/members/{agent}", delete(remove_member::<P>))
        .route(
            "/teams/{id}/messages",
            get(messages::<P>).post(post_message::<P>),
        )
        .route("/team-nudging", post(nudge::<P>))
}

pub(super) fn routes() -> Router<App> {
    routes_for::<App>()
}

fn bad(message: &'static str) -> ApiError {
    ApiError::new(StatusCode::BAD_REQUEST, message)
}

fn failed(error: Error) -> ApiError {
    match error {
        Error::Invalid(reason) => bad(reason),
        Error::Missing(reason) => ApiError::new(StatusCode::NOT_FOUND, reason),
        Error::Storage(reason) => unavailable(reason),
    }
}

fn unavailable(reason: impl std::fmt::Display) -> ApiError {
    eprintln!("teamStoreFail {reason}");
    ApiError::new(StatusCode::SERVICE_UNAVAILABLE, "team store unavailable")
}

fn object(raw: &Bytes) -> Result<Map<String, Value>, ApiError> {
    serde_json::from_slice(raw).map_err(|_| bad("bad json"))
}

async fn ask_blocking(
    app: App,
    request: impl FnOnce(&App) -> Result<Value, Error> + Send + 'static,
) -> Result<Value, Error> {
    tokio::task::spawn_blocking(move || request(&app))
        .await
        .map_err(|err| Error::Storage(clarp_ports::kv::StoreError(err.to_string())))?
}

impl TeamsPort for App {
    fn list_teams(&self) -> BoxFuture<'_, Result<Value, Error>> {
        let app = self.clone();
        Box::pin(ask_blocking(app, |app| Ok(json!({ "teams": app.teams.list() }))))
    }

    fn create_team(&self, body: Map<String, Value>) -> BoxFuture<'_, Result<Value, Error>> {
        let app = self.clone();
        Box::pin(ask_blocking(app, move |app| {
            let team = app.teams.create(
                format!("team-{}", crate::ids::hex(6)),
                &body,
                app.clock.now_ms(),
            )?;
            Ok(json!({ "ok": true, "team": team }))
        }))
    }

    fn update_team(
        &self,
        id: String,
        body: Map<String, Value>,
    ) -> BoxFuture<'_, Result<Value, Error>> {
        let app = self.clone();
        Box::pin(ask_blocking(app, move |app| {
            let team = app.teams.change(&id, &body, app.clock.now_ms())?;
            Ok(json!({ "ok": true, "team": team }))
        }))
    }

    fn add_member(&self, id: String, agent: String) -> BoxFuture<'_, Result<Value, Error>> {
        let app = self.clone();
        Box::pin(ask_blocking(app, move |app| {
            if app.fleet.directory().by_id(&agent).is_none() {
                return Err(Error::Missing("team or agent not found"));
            }
            let team = app.teams.add(&id, agent, app.clock.now_ms())?;
            Ok(json!({ "ok": true, "team": team }))
        }))
    }

    fn remove_member(&self, id: String, agent: String) -> BoxFuture<'_, Result<Value, Error>> {
        let app = self.clone();
        Box::pin(ask_blocking(app, move |app| {
            let team = app.teams.remove(&id, &agent)?;
            Ok(json!({ "ok": true, "team": team }))
        }))
    }

    fn remove_team(&self, id: String) -> BoxFuture<'_, Result<Value, Error>> {
        let app = self.clone();
        Box::pin(ask_blocking(app, move |app| {
            app.teams.delete(&id)?;
            Ok(json!({ "ok": true }))
        }))
    }

    fn set_nudging(&self, id: String, enabled: bool) -> BoxFuture<'_, Result<Value, Error>> {
        let app = self.clone();
        Box::pin(ask_blocking(app, move |app| {
            let team = app.teams.nudge(&id, enabled, app.clock.now_ms())?;
            Ok(json!({ "ok": true, "team": team }))
        }))
    }

    fn list_messages(&self, id: String, limit: usize) -> BoxFuture<'_, Result<Value, Error>> {
        let app = self.clone();
        Box::pin(ask_blocking(app, move |app| {
            let directory = app.fleet.directory();
            let messages = app.teams.read(|_, deliveries| {
                let mut rows: Vec<_> = deliveries
                    .get(&id)
                    .into_iter()
                    .flat_map(|rows| rows.values())
                    .collect();
                rows.sort_by_key(|row| (row.message.created_at, &row.message.team_message_id));
                rows[rows.len().saturating_sub(limit)..]
                    .iter()
                    .map(|row| {
                        let message = &row.message;
                        let source = directory
                            .shown_as(&message.source_agent_id)
                            .unwrap_or_default();
                        json!({
                            "team_message_id": message.team_message_id,
                            "team_id": message.team_id,
                            "source_agent_id": message.source_agent_id,
                            "source_message_id": message.source_message_id,
                            "trace_id": message.trace_id,
                            "text": message.text,
                            "created_at": message.created_at,
                            "source_name": if message.source_agent_id == teams::USER_SOURCE {
                                "User"
                            } else {
                                &source.0
                            },
                            "source_session": source.1,
                        })
                    })
                    .collect::<Vec<_>>()
            });
            Ok(json!({ "team_id": id, "messages": messages }))
        }))
    }

    fn post_message(&self, id: String, text: String) -> BoxFuture<'_, Result<Value, Error>> {
        let app = self.clone();
        Box::pin(ask_blocking(app, move |app| {
            let message_id = format!("tm-{}", crate::ids::hex(12));
            let mut refusal = None;
            app.teams.deliver(|book| {
                let Some(team) = book.get(&id).filter(|team| team.archived_at.is_none()) else {
                    refusal = Some(Error::Missing("team not found"));
                    return Vec::new();
                };
                if !team.communication_enabled {
                    refusal = Some(Error::Invalid("team communication is disabled"));
                    return Vec::new();
                }
                vec![teams::Delivery {
                    order: 0,
                    message: teams::Message {
                        team_message_id: message_id.clone(),
                        team_id: id.clone(),
                        source_agent_id: teams::USER_SOURCE.into(),
                        source_message_id: String::new(),
                        trace_id: String::new(),
                        text,
                        created_at: app.clock.now_ms(),
                    },
                    inbox: team
                        .members
                        .iter()
                        .map(|member| (member.agent_id.clone(), None))
                        .collect(),
                }]
            })?;
            if let Some(error) = refusal {
                return Err(error);
            }
            Ok(json!({ "ok": true, "team_message_id": message_id }))
        }))
    }
}

async fn list<P: TeamsPort>(State(port): State<P>) -> Result<Json<Value>, ApiError> {
    port.list_teams().await.map(Json).map_err(failed)
}

async fn create<P: TeamsPort>(
    State(port): State<P>,
    raw: Bytes,
) -> Result<Json<Value>, ApiError> {
    let body = object(&raw)?;
    port.create_team(body).await.map(Json).map_err(failed)
}

async fn update<P: TeamsPort>(
    State(port): State<P>,
    Path(id): Path<String>,
    raw: Bytes,
) -> Result<Json<Value>, ApiError> {
    let body = object(&raw)?;
    port.update_team(id, body).await.map(Json).map_err(failed)
}

async fn add_member<P: TeamsPort>(
    State(port): State<P>,
    Path(id): Path<String>,
    raw: Bytes,
) -> Result<Json<Value>, ApiError> {
    let body = object(&raw)?;
    let named = body.get("agent_id").map_or_else(String::new, teams::text);
    let agent = python::strip(&named).to_owned();
    if agent.is_empty() {
        return Err(bad("agent_id required"));
    }
    port.add_member(id, agent).await.map(Json).map_err(failed)
}

async fn remove_member<P: TeamsPort>(
    State(port): State<P>,
    Path((id, agent)): Path<(String, String)>,
) -> Result<Json<Value>, ApiError> {
    port.remove_member(id, agent).await.map(Json).map_err(failed)
}

async fn remove_team<P: TeamsPort>(
    State(port): State<P>,
    Path(id): Path<String>,
) -> Result<Json<Value>, ApiError> {
    port.remove_team(id).await.map(Json).map_err(failed)
}

async fn nudge<P: TeamsPort>(State(port): State<P>, raw: Bytes) -> Result<Json<Value>, ApiError> {
    let body = object(&raw)?;
    let named = body.get("team_id").map_or_else(String::new, teams::text);
    let id = python::strip(&named).to_owned();
    if id.is_empty() {
        return Err(bad("team_id required"));
    }
    let enabled = body
        .get("nudge_enabled")
        .ok_or_else(|| bad("nudge_enabled required"))?;
    let enabled = enabled.as_bool() == Some(true);
    port.set_nudging(id, enabled).await.map(Json).map_err(failed)
}

#[derive(Deserialize)]
struct MessageQuery {
    limit: Option<String>,
}

async fn messages<P: TeamsPort>(
    State(port): State<P>,
    Path(id): Path<String>,
    Query(query): Query<MessageQuery>,
) -> Result<Json<Value>, ApiError> {
    let limit = query
        .limit
        .as_deref()
        .and_then(python::int)
        .filter(|value| *value != 0)
        .unwrap_or(100)
        .clamp(1, 500);
    let limit = usize::try_from(limit).unwrap_or(100);
    port.list_messages(id, limit).await.map(Json).map_err(failed)
}

/// The user's words follow the same delivery and per-member inbox as agent posts.
async fn post_message<P: TeamsPort>(
    State(port): State<P>,
    Path(id): Path<String>,
    raw: Bytes,
) -> Result<Json<Value>, ApiError> {
    let body = object(&raw)?;
    let text = body
        .get("text")
        .and_then(Value::as_str)
        .map_or("", str::trim);
    if text.is_empty() {
        return Err(bad("text required"));
    }
    if text.chars().count() > 10_000 {
        return Err(bad("team message is too long"));
    }
    port.post_message(id, text.to_string())
        .await
        .map(Json)
        .map_err(failed)
}
