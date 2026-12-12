//! OAuth connector broker. Transport adapters provide authenticated identities
//! and the local approval UI. Neither adapter handles provider credentials.
mod catalog;
mod forward;
pub use forward::MemberHost;
mod mcp;
mod net;
mod oauth;
mod policy;
pub use policy::Policy;
mod store;
mod tools;

use axum::{
    http::StatusCode,
    response::{IntoResponse, Response},
    Json,
};
use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine};
use catalog::{load, valid_id, Config};
use oauth::{Grant, Pending};
use ring::{
    digest::SHA256,
    rand::{SecureRandom, SystemRandom},
};
use rusqlite::{Connection, OptionalExtension};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::{
    collections::HashMap,
    future::Future,
    sync::{Arc, Mutex, Weak},
    time::SystemTime,
};
use store::audit;
pub use store::offboard;
use tokio::sync::Mutex as AsyncMutex;

#[derive(Debug)]
pub enum Error {
    Invalid,
    Forbidden,
    Missing,
    Reconnect,
    Upstream,
    Store,
    Conflict,
    Unauthorized,
}
pub type Result<T> = std::result::Result<T, Error>;
impl From<rusqlite::Error> for Error {
    fn from(_: rusqlite::Error) -> Self {
        Self::Store
    }
}
impl From<std::io::Error> for Error {
    fn from(_: std::io::Error) -> Self {
        Self::Store
    }
}
impl From<serde_json::Error> for Error {
    fn from(_: serde_json::Error) -> Self {
        Self::Store
    }
}
impl From<reqwest::Error> for Error {
    fn from(_: reqwest::Error) -> Self {
        Self::Upstream
    }
}
impl IntoResponse for Error {
    fn into_response(self) -> Response {
        let (status, code) = match self {
            Self::Invalid => (StatusCode::BAD_REQUEST, "invalid_connector_request"),
            Self::Forbidden => (StatusCode::FORBIDDEN, "connector_forbidden"),
            Self::Unauthorized => (StatusCode::UNAUTHORIZED, "authentication_required"),
            Self::Missing => (StatusCode::NOT_FOUND, "connector_missing"),
            Self::Reconnect => (StatusCode::FORBIDDEN, "connector_login_required"),
            Self::Upstream => (StatusCode::BAD_GATEWAY, "connector_upstream_failed"),
            Self::Store => (StatusCode::INTERNAL_SERVER_ERROR, "connector_store_failed"),
            Self::Conflict => (StatusCode::CONFLICT, "connector_changed"),
        };
        (status, Json(json!({"error":code}))).into_response()
    }
}
pub struct Identity {
    pub user: String,
    pub origin: String,
    pub manage: bool,
    pub agent: Option<String>,
    pub org: bool,
}
pub trait Access: Sync {
    fn identify(&self, db: &Connection) -> Result<Identity>;
    fn policy(&self, _db: &Connection, _id: &str, _url: &str) -> Result<Policy> {
        Ok(Policy::default())
    }
    fn request(
        &self,
        _session: &str,
        _connector: &str,
        _tool: &str,
        _args: &Value,
    ) -> impl Future<Output = Result<String>> + Send {
        async { Err(Error::Forbidden) }
    }
    fn pending(&self, _session: &str, _id: &str) -> Option<(Value, i64)> {
        None
    }
    fn accepted(&self, _session: &str, _id: &str) -> bool {
        false
    }
}
type Locks = HashMap<(String, String), Weak<AsyncMutex<()>>>;
#[derive(Clone)]
pub struct Broker {
    db: Arc<Mutex<Connection>>,
    key: Arc<store::Key>,
    net: net::Network,
    locks: Arc<Mutex<Locks>>,
    drain: Arc<AsyncMutex<()>>,
}

fn now() -> i64 {
    SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs() as i64
}
fn digest(bytes: &[u8]) -> String {
    URL_SAFE_NO_PAD.encode(ring::digest::digest(&SHA256, bytes))
}
fn random() -> Result<String> {
    let mut bytes = [0; 32];
    SystemRandom::new()
        .fill(&mut bytes)
        .map_err(|_| Error::Store)?;
    Ok(URL_SAFE_NO_PAD.encode(bytes))
}
impl Broker {
    pub async fn respond(
        &self,
        actor: &impl Access,
        method: &str,
        path: &str,
        body: &[u8],
    ) -> Response {
        let mut response = match self.dispatch(actor, method, path, body).await {
            Ok(v) => Json(v).into_response(),
            Err(e) => e.into_response(),
        };
        response.headers_mut().insert(
            "cache-control",
            axum::http::HeaderValue::from_static("no-store"),
        );
        response
    }
    async fn dispatch(
        &self,
        actor: &impl Access,
        method: &str,
        path: &str,
        body: &[u8],
    ) -> Result<Value> {
        let (id, action) = path.split_once('/').unwrap_or((path, ""));
        if (!id.is_empty() && !valid_id(id)) || body.len() > 1_048_576 {
            return Err(Error::Invalid);
        }
        let data = if body.is_empty() {
            json!({})
        } else {
            serde_json::from_slice(body).map_err(|_| Error::Invalid)?
        };
        if method == "GET" && action == "approvals" {
            return self.approvals(actor, id);
        }
        if method == "POST" {
            match action {
                "connect" => return self.begin(actor, id, &data).await,
                "callback" => return self.finish(actor, id, &data).await,
                "cancel" => {
                    return self.authorized(actor, |db, p| {
                        let state =
                            digest(data["state"].as_str().ok_or(Error::Invalid)?.as_bytes());
                        db.execute(
                            "DELETE FROM connector_pending WHERE who=? AND id=? AND state=?",
                            (&p.user, id, state),
                        )?;
                        Ok(json!({"ok":true}))
                    })
                }
                "tools" | "call" => return self.invoke(actor, id, action, &data).await,
                _ => (),
            }
        }
        let mut out = self.catalog(actor, method, id, action, data)?;
        if method != "GET" {
            let who = self.authorized(actor, |_, p| Ok(p.user.clone()))?;
            self.flush_for(&who).await;
            out["revocations_pending"] = json!(self.authorized(actor, |db, p| {
                Ok(db.query_row(
                    "SELECT count(*) FROM connector_revocations WHERE who=?",
                    [&p.user],
                    |r| r.get::<_, i64>(0),
                )?)
            })?);
        }
        Ok(out)
    }
    async fn begin(&self, actor: &impl Access, id: &str, data: &Value) -> Result<Value> {
        let redirect = data["redirect_uri"].as_str().ok_or(Error::Invalid)?;
        if !oauth::valid_redirect(redirect) {
            return Err(Error::Invalid);
        }
        // Reserve before discovery so a disconnect or newer attempt during
        // network I/O cannot be undone by a late discovery response.
        let state = random()?;
        let reservation = format!("starting:{}", random()?);
        let (user, config, policy) = self.authorized(actor, |db, p| {
            let (config, _) = load(db, id)?;
            db.execute(
                "INSERT OR REPLACE INTO connector_pending VALUES(?,?,?,x'',?)",
                (&p.user, id, &reservation, now() + 600),
            )?;
            let policy = actor.policy(db, id, &config.url)?;
            policy.allow_url(&config.url)?;
            Ok((p.user.clone(), config, policy))
        })?;
        let (pending, url) = Pending::begin(self.net, &config, &policy, redirect, &state).await?;
        let secret = self.key.seal(&user, id, "pending", &pending)?;
        self.authorized(actor, |db, p| {
            if user != p.user
                || policy != actor.policy(db, id, &config.url)?
                || db.execute(
                    "UPDATE connector_pending SET state=?, secret=?
                 WHERE who=? AND id=? AND state=?",
                    (digest(state.as_bytes()), secret, &user, id, reservation),
                )? != 1
            {
                return Err(Error::Conflict);
            }
            audit(db, &user, id, "authorization_started")
        })?;
        Ok(json!({"authorization_url":url,"state":state,"redirect_uri":redirect}))
    }
    async fn finish(&self, actor: &impl Access, id: &str, data: &Value) -> Result<Value> {
        let state = digest(data["state"].as_str().ok_or(Error::Invalid)?.as_bytes());
        let claim = format!("claimed:{}", random()?);
        let (user, pending, policy) = self.authorized(actor, |db, p| {
            let blob: Vec<u8> = db
                .query_row(
                    "UPDATE connector_pending SET state=?
                 WHERE who=? AND id=? AND state=? RETURNING secret",
                    (&claim, &p.user, id, &state),
                    |r| r.get(0),
                )
                .optional()?
                .ok_or(Error::Forbidden)?;
            Ok((
                p.user.clone(),
                self.key
                    .open_record::<Pending>(&p.user, id, "pending", &blob)?,
                actor.policy(db, id, &load(db, id)?.0.url)?,
            ))
        })?;
        let exchange = pending.exchange(self.net, &policy, data).await;
        if exchange.is_err() {
            self.write(|db| {
                db.execute(
                    "DELETE FROM connector_pending WHERE who=? AND id=? AND state=?",
                    (&user, id, &claim),
                )?;
                audit(db, &user, id, "authorization_failed")
            })?;
        }
        let grant = exchange?;
        let blob = self.key.seal(&user, id, "grant", &grant)?;
        let result = self.authorized(actor, |db, p| {
            if user != p.user
                || policy != actor.policy(db, id, &grant.resource)?
                || db.execute(
                    "DELETE FROM connector_pending WHERE who=? AND id=? AND state=?",
                    (&user, id, claim),
                )? != 1
            {
                return Err(Error::Forbidden);
            }
            db.execute(
                "DELETE FROM connector_grants WHERE who=? AND id=?",
                (&user, id),
            )?;
            db.execute(
                "INSERT INTO connector_grants(who,id,secret,login) VALUES(?,?,?,?)",
                (&user, id, &blob, random()?),
            )?;
            audit(db, &user, id, "connected")
        });
        if result.is_err() {
            self.discard(&user, id, &blob)?;
        }
        self.flush_for(&user).await;
        result?;
        Ok(json!({"connected":true}))
    }
    fn discard(&self, who: &str, id: &str, blob: &[u8]) -> Result<()> {
        self.write(|db| {
            db.execute(
                "INSERT INTO connector_revocations(who,id,secret) VALUES(?,?,?)",
                (who, id, blob),
            )?;
            Ok(())
        })
    }
}

#[cfg(test)]
mod tests;
