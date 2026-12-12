//! One authenticated endpoint per flow. Never put the grant, authorization
//! address or server response body in the tagged event stream or errors.
mod callback;

use super::{ApiClient, JSON_ACCEPT, auth_headers_with_value};
use crate::org::OrgHttpClient;
use reqwest::header::{CONTENT_TYPE, HeaderMap};
use serde::Deserialize;
use serde_json::{Value, json};
use std::sync::{
    Arc,
    atomic::{AtomicU64, Ordering},
};
use std::time::Duration;
use url::Url;

#[derive(Deserialize)]
pub struct Connector {
    pub id: String,
    pub name: String,
    pub url: String,
    pub connected: bool,
    pub scopes: Vec<String>,
    pub expires_at: Option<i64>,
    pub require_approval_for_writes: bool,
}

#[derive(Deserialize, Default)]
pub struct List {
    pub connectors: Vec<Connector>,
    pub can_manage: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Failure {
    Request,
    Browser,
    Denied,
    Timeout,
}

type Result<T> = std::result::Result<T, Failure>;

pub struct Client {
    base: Url,
    headers: HeaderMap,
    host: Option<(Arc<AtomicU64>, u64)>,
}

impl ApiClient {
    pub fn connectors(&self) -> Option<Client> {
        let endpoint = self.endpoint.read().ok()?;
        let base = clarp_core::endpoint::resolve(endpoint.base.as_ref()?, "/connectors")?;
        Some(Client {
            base,
            headers: auth_headers_with_value(Some(endpoint.auth_header.as_ref()?), JSON_ACCEPT),
            host: Some((
                self.generation.clone(),
                self.generation.load(Ordering::SeqCst),
            )),
        })
    }
}

impl OrgHttpClient {
    pub fn connectors(&self) -> Option<Client> {
        let req = self
            .api
            .console_request("GET", "/v1/connectors", None, None)?;
        let mut headers = HeaderMap::new();
        for (name, value) in req.headers {
            headers.insert(
                reqwest::header::HeaderName::from_bytes(name.as_bytes()).ok()?,
                value.parse().ok()?,
            );
        }
        Some(Client {
            base: Url::parse(&req.url).ok()?,
            headers,
            host: None,
        })
    }
}

impl Client {
    /// Re-pairing to the same URL invalidates the previous device's rows too.
    pub fn current(&self) -> bool {
        self.host
            .as_ref()
            .is_none_or(|(generation, expected)| generation.load(Ordering::SeqCst) == *expected)
    }

    pub fn same_session(&self, other: &Self) -> bool {
        match (&self.host, &other.host) {
            (Some((a, x)), Some((b, y))) => Arc::ptr_eq(a, b) && x == y,
            (None, None) => self.base == other.base && self.headers == other.headers,
            _ => false,
        }
    }

    async fn request(&self, mutation: Option<(&str, &str, Value)>) -> Result<Value> {
        if !self.current() {
            return Err(Failure::Request);
        }
        // A redirect must never forward a callback body to another endpoint.
        let http = reqwest::Client::builder()
            .user_agent(crate::USER_AGENT)
            .redirect(reqwest::redirect::Policy::none())
            .timeout(Duration::from_secs(30))
            .build()
            .map_err(|_| Failure::Request)?;
        let mut url = self.base.clone();
        let builder = if let Some((id, action, body)) = mutation {
            if id.trim().is_empty() || matches!(id, "." | "..") {
                return Err(Failure::Request);
            }
            url.path_segments_mut()
                .map_err(|_| Failure::Request)?
                .extend([id, action]);
            http.post(url)
                .header(CONTENT_TYPE, JSON_ACCEPT)
                .body(body.to_string())
        } else {
            http.get(url)
        };
        let response = builder
            .headers(self.headers.clone())
            .send()
            .await
            .map_err(|_| Failure::Request)?;
        if response.status() != 200 {
            return Err(Failure::Request);
        }
        let bytes = response.bytes().await.map_err(|_| Failure::Request)?;
        serde_json::from_slice(&bytes).map_err(|_| Failure::Request)
    }

    pub async fn list(&self) -> Result<List> {
        serde_json::from_value(self.request(None).await?).map_err(|_| Failure::Request)
    }

    pub async fn disconnect(&self, id: &str) -> Result<()> {
        self.request(Some((id, "disconnect", json!({})))).await?;
        Ok(())
    }

    pub async fn policy(&self, id: &str, required: bool) -> Result<()> {
        self.request(Some((
            id,
            "policy",
            json!({"require_approval_for_writes": required}),
        )))
        .await?;
        Ok(())
    }

    pub async fn connect(
        &self,
        id: &str,
        open: impl AsyncFnOnce(&str) -> Result<()>,
    ) -> Result<()> {
        let listener = callback::Listener::bind().await?;
        let start = self
            .request(Some((
                id,
                "connect",
                json!({"redirect_uri":listener.redirect_uri()}),
            )))
            .await?;
        let address = start["authorization_url"]
            .as_str()
            .ok_or(Failure::Request)?;
        let state = start["state"]
            .as_str()
            .filter(|s| !s.trim().is_empty())
            .ok_or(Failure::Request)?;
        let url = Url::parse(address).map_err(|_| Failure::Request)?;
        if !self.current()
            || url.scheme() != "https"
            || !url.username().is_empty()
            || url.password().is_some()
            || address.contains(char::is_control)
        {
            return Err(Failure::Request);
        }
        // Some launchers stay open for the lifetime of the browser window.
        // Process the redirect immediately, but surface a failed launch too.
        let callback = listener.receive(state);
        tokio::pin!(callback);
        let grant = tokio::select! {
            result = open(url.as_str()) => {
                result?;
                callback.await?
            }
            grant = &mut callback => grant?,
        };
        self.request(Some((id, "callback", grant))).await?;
        Ok(())
    }
}

#[cfg(test)]
mod tests;
