//! A personal Host is one account. Paired devices share it. The request
//! never supplies a user ID, and signed turns cannot substitute a session.
use crate::edge::{App, Presented, Principal};
use axum::{
    Extension, Router,
    body::Bytes,
    extract::{OriginalUri, State},
    http::{HeaderMap, Method},
    response::{IntoResponse, Response},
    routing::get,
};
use pod_oauth::{Access, Broker, Error, Identity, Result};
use serde_json::{Value, json};

struct Owner<'a> {
    app: &'a App,
    session: Option<String>,
    origin: String,
    device: Option<String>,
}
impl Owner<'_> {
    fn current(&self) -> Result<()> {
        if let Some(id) = &self.device
            && !self
                .app
                .fleet
                .directory()
                .devices
                .values()
                .any(|d| d.device_id == *id && d.scope == crate::pairing::Scope::Full)
        {
            return Err(Error::Forbidden);
        }
        if let Some(name) = &self.session
            && self
                .app
                .anyone(name)
                .is_none_or(|m| m.record.agent_id != self.origin)
        {
            return Err(Error::Forbidden);
        }
        Ok(())
    }
}
impl Access for Owner<'_> {
    fn identify(&self, _: &rusqlite::Connection) -> Result<Identity> {
        self.current()?;
        if enrolled(self.app) {
            return Err(Error::Forbidden);
        }
        Ok(Identity {
            origin: self.origin.clone(),
            user: "owner".into(),
            manage: true,
            agent: self.session.clone(),
            org: false,
        })
    }
    async fn request(
        &self,
        session: &str,
        connector: &str,
        tool: &str,
        args: &Value,
    ) -> Result<String> {
        // Preserve markup literally in JSON, including control blocks the
        // decision renderer would otherwise strip from the approval text.
        let context = serde_json::to_string_pretty(args)?
            .replace('<', "\\u003c")
            .replace('>', "\\u003e");
        if clarp_speech::markup::strip_hidden_blocks(&context) != context {
            return Err(Error::Invalid);
        }
        let question = json!({
            "session":session,
            "title":"Connector approval",
            "question":format!("Allow {connector} to run {tool} once?"),
            "context":context,
            "yes_label":"Allow once",
            "no_label":"Deny",
            "payload":{"oauth_connector":connector,"tool":tool},
            "expires_at":self.app.clock.now_ms()+900_000,
            "response_type":"approval",
            "priority_reason":"The connector will not run this tool without your approval.",
            "blocks_progress":true
        });
        let member = self.app.anyone(session).ok_or(Error::Forbidden)?;
        let card = crate::library::asked_of(
            self.app,
            &member,
            question.as_object().ok_or(Error::Invalid)?,
        )
        .await
        .map_err(|_| Error::Invalid)?;
        card["decision"]["decision_id"]
            .as_str()
            .map(str::to_string)
            .ok_or(Error::Store)
    }
    fn pending(&self, session: &str, id: &str) -> Option<(Value, i64)> {
        let view = self.app.anyone(session)?.agent.view();
        let card = view.books.artifacts.of_decision(id)?;
        let decision = card.decision.as_ref()?;
        if decision.status != "pending" || card.deleted_at.is_some() {
            return None;
        }
        Some((
            serde_json::from_str(&decision.context).ok()?,
            decision.revision,
        ))
    }
    fn accepted(&self, session: &str, id: &str) -> bool {
        let Some(member) = self.app.anyone(session) else {
            return false;
        };
        let view = member.agent.view();
        view.books
            .artifacts
            .of_decision(id)
            .and_then(|a| a.decision.as_ref())
            .is_some_and(|d| {
                d.resolved_choice == "accepted"
                    && d.status == "accepted"
                    && d.resolved_by == "user"
                    && d.delivery
                        .as_ref()
                        .is_some_and(|delivery| delivery.hold_until.is_none())
            })
    }
}

pub(crate) fn broker(app: &App) -> &Result<Broker> {
    app.oauth_connectors.get_or_init(|| {
        let loopback = app.config.listen.ip().is_loopback()
            && std::env::var("POD_CONNECTOR_TEST_LOOPBACK").as_deref() == Ok("1");
        let broker = Broker::personal(&app.config.data_dir, loopback).inspect_err(|_| {
            eprintln!("connector database or its private key unavailable");
        })?;
        let worker = broker.clone();
        tokio::spawn(async move { worker.retry_revocations().await });
        Ok(broker)
    })
}

fn enrolled(app: &App) -> bool {
    app.config.org_url.is_some()
        || crate::config::EffectiveGateway::for_app(app).host_mode
            == crate::config::HostMode::Managed
        || std::env::var("POD_HOST_MODE").as_deref() == Ok("managed")
}

pub(crate) fn offered(app: &App) -> bool {
    !app.config.auth_token.is_empty()
        && (!enrolled(app)
            || (app.config.org_url.is_some()
                && app.org.bundle().is_some()
                && crate::org::host_token().is_some()))
}

async fn dispatch(
    State(app): State<App>,
    Extension(principal): Extension<Principal>,
    Extension(presented): Extension<Presented>,
    headers: HeaderMap,
    method: Method,
    OriginalUri(uri): OriginalUri,
    body: Bytes,
) -> Response {
    if app.config.auth_token.is_empty() {
        return Error::Unauthorized.into_response();
    }
    if presented != Presented::Header {
        return Error::Forbidden.into_response();
    }
    let (session, origin) = if principal.is_agent_request(&headers) {
        let token = headers
            .get(crate::turn_identity::HEADER)
            .and_then(|v| v.to_str().ok());
        let Ok(Some(member)) = crate::turn_identity::presented(&app, token).await else {
            return Error::Forbidden.into_response();
        };
        (
            Some(member.record.session.clone()),
            member.record.agent_id.clone(),
        )
    } else {
        (None, "owner".into())
    };
    let device = match principal {
        Principal::Device { device_id, .. } => Some(device_id),
        _ => None,
    };
    let caller = Owner {
        app: &app,
        session,
        origin,
        device,
    };
    if let Err(e) = caller.current() {
        return e.into_response();
    }
    let path = uri
        .path()
        .strip_prefix("/connectors")
        .unwrap_or("")
        .trim_start_matches('/');
    if enrolled(&app) {
        let (Some(bundle), Some(base), Some(token)) = (
            app.org.bundle(),
            app.config.org_url.as_deref().and_then(crate::org::org_base),
            crate::org::host_token(),
        ) else {
            return Error::Forbidden.into_response();
        };
        let agent = caller.device.as_deref().unwrap_or(&caller.origin);
        let member = pod_oauth::MemberHost {
            base: &base,
            token: &token,
            member: &bundle.user_id,
            agent,
            session: caller.session.as_deref().unwrap_or(agent),
        };
        let response = member.forward(method.as_str(), path, &body).await;
        if !app.org.still_verified(Some(&bundle.signature)) || caller.current().is_err() {
            return Error::Forbidden.into_response();
        }
        return response.unwrap_or_else(IntoResponse::into_response);
    }
    if headers.contains_key("x-pod-require-org") {
        return Error::Forbidden.into_response();
    }
    let Ok(broker) = broker(&app) else {
        return Error::Store.into_response();
    };
    broker.respond(&caller, method.as_str(), path, &body).await
}
pub fn routes() -> Router<App> {
    Router::new()
        .route("/connectors", get(dispatch))
        .route(
            "/connectors/{id}",
            get(dispatch).put(dispatch).delete(dispatch).post(dispatch),
        )
        .route("/connectors/{id}/approvals", get(dispatch))
        .route("/connectors/{id}/{action}", get(dispatch).post(dispatch))
}
