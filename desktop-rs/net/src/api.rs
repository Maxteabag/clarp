//! Port of the C++ client's `ApiClient`.

use std::collections::BTreeMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use std::time::Duration;

use clarp_core::endpoint::{error_message, normalize_base, redirect_is_no_less_safe, resolve, same_origin};
use clarp_core::json::Object;
use reqwest::header::{ACCEPT, AUTHORIZATION, CONTENT_TYPE, HeaderMap, HeaderValue};
use reqwest::{Method, redirect};
use serde_json::Value;
use tokio::runtime::Handle;
use url::Url;

use crate::USER_AGENT;
use clarp_core::tr;

// i18n-screen: errors

mod media_range;
pub use media_range::MediaRange;

/// How long a request waits for its Host to accept the connection. A Host
/// that is off, asleep or out of reach fails within this instead of the
/// operating system's two minutes, so its chats say so soon.
pub const CONNECT_TIMEOUT: Duration = Duration::from_secs(8);

/// How long a media download may go without receiving anything (images,
/// avatars). A large image keeps going while bytes arrive; a stalled one
/// fails instead of leaving its picture loading for good.
pub const MEDIA_READ_TIMEOUT: Duration = Duration::from_secs(30);

#[derive(Debug, Clone, PartialEq)]
pub enum ApiReply {
    Json { tag: String, object: Object },
    Bytes { tag: String, bytes: Vec<u8>, content_type: String },
    Failed { tag: String, message: String, status: u16 },
}

#[derive(Default)]
struct Endpoint {
    base: Option<Url>,
    token: String,
}

type Sink = Arc<dyn Fn(ApiReply) + Send + Sync>;

/// Requests to one of the Updates lists and the bytes they read (after
/// gzip decoding), for the minute's memory line: the 2026-10-13 artifact
/// reloads were found from the Host's log, not the client's.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct Traffic {
    pub requests: u64,
    pub bytes: u64,
}

/// The routes counted: `GET /artifacts`, `GET /artifacts/<id>`,
/// `/attention` and `/background-jobs`.
pub const TRAFFIC_ROUTES: [&str; 4] = ["artifacts", "artifact", "attention", "jobs"];

fn traffic_route(url: &Url) -> Option<&'static str> {
    let segments: Vec<&str> = url.path_segments()?.filter(|s| !s.is_empty()).collect();
    match segments.as_slice() {
        ["artifacts"] => Some("artifacts"),
        ["artifacts", _] => Some("artifact"),
        ["attention"] => Some("attention"),
        ["background-jobs"] => Some("jobs"),
        _ => None,
    }
}

/// Every reply is tagged by the caller. Replies to requests issued before the
/// latest `set_endpoint` are dropped: a slow answer from the previous Host
/// must never land in the new Host's state.
#[derive(Clone)]
pub struct ApiClient {
    endpoint: Arc<RwLock<Endpoint>>,
    generation: Arc<AtomicU64>,
    api: reqwest::Client,
    media: reqwest::Client,
    runtime: Handle,
    sink: Sink,
    traffic: Arc<Mutex<BTreeMap<&'static str, Traffic>>>,
}

enum Body {
    None,
    Json(Value),
    Bytes { body: Vec<u8>, content_type: String, headers: Vec<(String, String)> },
}

impl ApiClient {
    pub fn new(runtime: Handle, sink: impl Fn(ApiReply) + Send + Sync + 'static) -> Self {
        let api = reqwest::Client::builder()
            .user_agent(USER_AGENT)
            .connect_timeout(CONNECT_TIMEOUT)
            .redirect(redirect::Policy::custom(|attempt| {
                let safe = attempt
                    .previous()
                    .last()
                    .is_none_or(|from| redirect_is_no_less_safe(from, attempt.url()));
                if !safe {
                    attempt.error("Refusing a redirect to a less secure URL")
                } else if attempt.previous().len() >= 10 {
                    attempt.error("Too many redirects")
                } else {
                    attempt.follow()
                }
            }))
            .build()
            .expect("HTTP client builds");
        // Media requests carry the credential into a renderer-owned path, so a
        // redirect may never leave the origin, even an "upgrade" to https.
        let media = reqwest::Client::builder()
            .user_agent(USER_AGENT)
            .connect_timeout(CONNECT_TIMEOUT)
            .read_timeout(MEDIA_READ_TIMEOUT)
            .redirect(redirect::Policy::custom(|attempt| {
                let first = attempt.previous().first().cloned();
                match first {
                    Some(origin) if same_origin(attempt.url(), &origin) && attempt.previous().len() < 10 => {
                        attempt.follow()
                    }
                    _ => attempt.error("Refusing cross-origin authenticated media redirect"),
                }
            }))
            .build()
            .expect("HTTP client builds");
        Self {
            endpoint: Arc::default(),
            generation: Arc::default(),
            api,
            media,
            runtime,
            sink: Arc::new(sink),
            traffic: Arc::default(),
        }
    }

    pub fn set_endpoint(&self, base: Url, token: &str) {
        self.generation.fetch_add(1, Ordering::SeqCst);
        let mut endpoint = self.endpoint.write().expect("endpoint lock");
        endpoint.base = Some(normalize_base(base));
        endpoint.token = token.to_owned();
    }

    /// The counted routes' requests and bytes since the last call.
    pub fn take_traffic(&self) -> BTreeMap<&'static str, Traffic> {
        std::mem::take(&mut *self.traffic.lock().expect("traffic lock"))
    }

    pub fn resolve(&self, path: &str) -> Option<Url> {
        let endpoint = self.endpoint.read().expect("endpoint lock");
        endpoint.base.as_ref().and_then(|base| resolve(base, path))
    }

    pub fn get(&self, tag: &str, path: &str, query: &[(&str, &str)]) {
        let url = self.resolve(path).map(|mut url| {
            if !query.is_empty() {
                url.query_pairs_mut().clear().extend_pairs(query);
            }
            url
        });
        self.send_json(tag, Method::GET, url, Body::None, None);
    }

    /// A GET that fails with a timeout once `timeout` passes without the
    /// whole reply (body included).
    pub fn get_with_timeout(&self, tag: &str, path: &str, timeout: Duration) {
        self.send_json(tag, Method::GET, self.resolve(path), Body::None, Some(timeout));
    }

    pub fn post_json(&self, tag: &str, path: &str, body: Value, timeout: Option<Duration>) {
        self.send_json(tag, Method::POST, self.resolve(path), Body::Json(body), timeout);
    }

    /// Creates a new artifact on the Host (`POST /artifacts`).
    pub fn create_artifact(&self, tag: &str, body: Value) {
        self.post_json(tag, "/artifacts", body, None);
    }

    pub fn put_json(&self, tag: &str, path: &str, body: Value) {
        self.send_json(tag, Method::PUT, self.resolve(path), Body::Json(body), None);
    }

    pub fn delete(&self, tag: &str, path: &str) {
        self.send_json(tag, Method::DELETE, self.resolve(path), Body::None, None);
    }

    /// A DELETE that says which run it means (a background job's
    /// `expected_generation`).
    pub fn delete_json(&self, tag: &str, path: &str, body: Value) {
        self.send_json(tag, Method::DELETE, self.resolve(path), Body::Json(body), None);
    }

    pub fn post_bytes(&self, tag: &str, path: &str, body: Vec<u8>, content_type: &str, headers: &[(&str, &str)]) {
        let headers = headers.iter().map(|(k, v)| ((*k).to_owned(), (*v).to_owned())).collect();
        let body = Body::Bytes { body, content_type: content_type.to_owned(), headers };
        self.send_json(tag, Method::POST, self.resolve(path), body, None);
    }

    /// Fetch authenticated media (avatars, attachments). Only the Host's own
    /// origin may receive the bearer token.
    pub fn get_bytes(&self, tag: &str, path: &str) {
        let tag = tag.to_owned();
        let (base, token) = self.snapshot();
        let url = self.resolve(path).filter(|url| base.as_ref().is_some_and(|b| same_origin(url, b)));
        let Some(url) = url else {
            (self.sink)(ApiReply::Failed { tag, message: "Refusing cross-origin authenticated media".into(), status: 0 });
            return;
        };
        let generation = self.generation.load(Ordering::SeqCst);
        let request = self
            .media
            .get(url)
            .headers(auth_headers(&token, "image/png,image/jpeg,image/webp,image/gif,image/*"));
        let this = self.clone();
        self.runtime.spawn(async move {
            let reply = match request.send().await {
                Err(error) => ApiReply::Failed { tag, message: error.to_string(), status: 0 },
                Ok(response) => {
                    let status = response.status();
                    let content_type = response
                        .headers()
                        .get(CONTENT_TYPE)
                        .and_then(|v| v.to_str().ok())
                        .unwrap_or_default()
                        .to_owned();
                    match response.bytes().await {
                        Ok(bytes) if status.is_success() => {
                            ApiReply::Bytes { tag, bytes: bytes.to_vec(), content_type }
                        }
                        Ok(_) => ApiReply::Failed { tag, message: http_status_text(status), status: status.as_u16() },
                        Err(error) => ApiReply::Failed { tag, message: error.to_string(), status: status.as_u16() },
                    }
                }
            };
            this.deliver(generation, reply);
        });
    }

    fn snapshot(&self) -> (Option<Url>, String) {
        let endpoint = self.endpoint.read().expect("endpoint lock");
        (endpoint.base.clone(), endpoint.token.clone())
    }

    fn deliver(&self, generation: u64, reply: ApiReply) {
        if generation == self.generation.load(Ordering::SeqCst) {
            (self.sink)(reply);
        }
    }

    fn send_json(&self, tag: &str, method: Method, url: Option<Url>, body: Body, timeout: Option<Duration>) {
        let tag = tag.to_owned();
        let Some(url) = url else {
            // i18n: error banner: no Host address is saved on this computer
            (self.sink)(ApiReply::Failed { tag, message: tr!("No Host endpoint is configured"), status: 0 });
            return;
        };
        let generation = self.generation.load(Ordering::SeqCst);
        let (_, token) = self.snapshot();
        let route = (method == Method::GET).then(|| traffic_route(&url)).flatten();
        let mut request = self.api.request(method, url).headers(auth_headers(&token, "application/json"));
        request = match body {
            Body::None => request,
            Body::Json(value) => request
                .header(CONTENT_TYPE, "application/json")
                .body(serde_json::to_vec(&value).unwrap_or_default()),
            Body::Bytes { body, content_type, headers } => {
                let mut request = request.header(CONTENT_TYPE, content_type).body(body);
                for (name, value) in headers {
                    request = request.header(name, value);
                }
                request
            }
        };
        let timeout = timeout.filter(|t| !t.is_zero());
        if let Some(timeout) = timeout {
            request = request.timeout(timeout);
        }
        let this = self.clone();
        self.runtime.spawn(async move {
            let reply = match request.send().await {
                Err(error) => ApiReply::Failed { tag, message: request_error(&error, timeout), status: 0 },
                Ok(response) => {
                    let status = response.status();
                    let body = response.bytes().await;
                    if let Some(route) = route {
                        let mut traffic = this.traffic.lock().expect("traffic lock");
                        let entry = traffic.entry(route).or_default();
                        entry.requests += 1;
                        entry.bytes += body.as_ref().map_or(0, |b| b.len() as u64);
                    }
                    match body {
                        Err(error) => ApiReply::Failed { tag, message: request_error(&error, timeout), status: status.as_u16() },
                        Ok(body) if !status.is_success() => ApiReply::Failed {
                            message: if tag.starts_with("queue-chip:") {
                                queue_chip_error(&body, &http_status_text(status))
                            } else {
                                error_message(&body, &http_status_text(status))
                            },
                            tag,
                            status: status.as_u16(),
                        },
                        Ok(body) => match serde_json::from_slice::<Value>(&body) {
                            Ok(Value::Object(object)) => ApiReply::Json { tag, object },
                            Ok(_) => ApiReply::Failed {
                                tag,
                                message: "Invalid JSON response: not an object".into(),
                                status: status.as_u16(),
                            },
                            Err(error) => ApiReply::Failed {
                                tag,
                                message: format!("Invalid JSON response: {error}"),
                                status: status.as_u16(),
                            },
                        },
                    }
                }
            };
            this.deliver(generation, reply);
        });
    }
}

/// A timeout says how long it waited; anything else is reqwest's own words.
fn request_error(error: &reqwest::Error, timeout: Option<Duration>) -> String {
    match timeout {
        // i18n: error banner and tooltips: a request to the Host timed out; {} is a number of seconds ("1.5")
        Some(timeout) if error.is_timeout() => tr!("The Host did not answer within {} s", timeout.as_secs_f32()),
        _ => error.to_string(),
    }
}

fn http_status_text(status: reqwest::StatusCode) -> String {
    match status.canonical_reason() {
        Some(reason) => format!("HTTP {} {reason}", status.as_u16()),
        None => format!("HTTP {}", status.as_u16()),
    }
}

/// The header the Host reads a client's name and contract from.
pub const CLIENT_HEADER: &str = "x-clarp-client";

/// `desktop/<version> contract=<n>` (core `render_spec::client_header`).
pub fn client_header() -> String {
    clarp_core::render_spec::client_header(env!("CARGO_PKG_VERSION"))
}

pub(crate) fn auth_headers(token: &str, accept: &'static str) -> HeaderMap {
    let mut headers = HeaderMap::new();
    headers.insert(ACCEPT, HeaderValue::from_static(accept));
    // Who this client is, for the Host's per-client tables (render_spec's
    // minimum client contract among them).
    if let Ok(client) = HeaderValue::from_str(&client_header()) {
        headers.insert(CLIENT_HEADER, client);
    }
    if !token.is_empty()
        && let Ok(value) = HeaderValue::from_str(&format!("Bearer {token}")) {
            headers.insert(AUTHORIZATION, value);
        }
    headers
}

/// The turn-queue endpoints carry a top-level code alongside the Host's words.
fn queue_chip_error(body: &[u8], fallback: &str) -> String {
    let message = error_message(body, fallback);
    let Ok(object) = serde_json::from_slice::<Value>(body) else { return message };
    let Some(code) = object["code"].as_str() else { return message };
    format!("{message} [{code}]")
}

#[cfg(test)]
mod tests {
    use super::traffic_route;
    use url::Url;

    #[test]
    fn the_updates_routes_are_counted_and_nothing_else() {
        let route = |path: &str| traffic_route(&Url::parse(&format!("http://h{path}")).unwrap());
        assert_eq!(route("/artifacts?limit=50&order=updated&representation=flat-v1"), Some("artifacts"));
        assert_eq!(route("/artifacts/a%2Fb?representation=flat-v1"), Some("artifact"));
        assert_eq!(route("/artifacts/a/events"), None);
        assert_eq!(route("/attention"), Some("attention"));
        assert_eq!(route("/background-jobs"), Some("jobs"));
        assert_eq!(route("/background-jobs/j1"), None);
        assert_eq!(route("/log"), None);
    }
}
