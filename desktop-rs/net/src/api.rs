//! Port of the C++ client's `ApiClient`.

use std::collections::{BTreeMap, HashMap};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock, RwLock};
use std::time::Duration;

use clarp_core::endpoint::{error_message, normalize_base, redirect_is_no_less_safe, resolve, same_origin};
use clarp_core::json::Object;
use reqwest::header::{ACCEPT, AUTHORIZATION, CONTENT_TYPE, ETAG, HeaderMap, HeaderValue, IF_NONE_MATCH};
use reqwest::{Method, StatusCode, redirect};
use serde_json::Value;
use tokio::runtime::Handle;
use url::Url;

use crate::USER_AGENT;
use clarp_core::tr;

// i18n-screen: errors

mod media_range;
pub use media_range::MediaRange;

const JSON_ACCEPT: &str = "application/json";
const MEDIA_ACCEPT: &str = "image/png,image/jpeg,image/webp,image/gif,image/*";

const JSON_ETAG_MAX_ENTRIES: usize = 128;
const JSON_ETAG_MAX_BYTES: usize = 16 * 1024 * 1024;
const JSON_ETAG_MAX_ITEM_BYTES: usize = 4 * 1024 * 1024;

const MEDIA_ETAG_MAX_ENTRIES: usize = 128;
const MEDIA_ETAG_MAX_BYTES: usize = 32 * 1024 * 1024;
const MEDIA_ETAG_MAX_ITEM_BYTES: usize = 12 * 1024 * 1024;

const CONDITIONAL_ETAG_MAX_ENTRIES: usize = 128;
const CONDITIONAL_ETAG_MAX_BYTES: usize = 64 * 1024;
const CONDITIONAL_ETAG_MAX_ITEM_BYTES: usize = 1024;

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
    NotModified { tag: String },
    Bytes { tag: String, bytes: Vec<u8>, content_type: String },
    Failed { tag: String, message: String, status: u16 },
}

#[derive(Default)]
struct Endpoint {
    base: Option<Url>,
    auth_header: Option<HeaderValue>,
}

#[derive(Clone)]
struct CachedBytes {
    bytes: Vec<u8>,
    content_type: String,
}

struct CachedEntry<V> {
    etag: HeaderValue,
    value: V,
    size_bytes: usize,
    last_used: u64,
}

struct EtagCache<V> {
    entries: HashMap<String, CachedEntry<V>>,
    total_bytes: usize,
    clock: u64,
    max_entries: usize,
    max_bytes: usize,
    max_item_bytes: usize,
}

impl<V: Clone> EtagCache<V> {
    fn new(max_entries: usize, max_bytes: usize, max_item_bytes: usize) -> Self {
        Self {
            entries: HashMap::new(),
            total_bytes: 0,
            clock: 0,
            max_entries,
            max_bytes,
            max_item_bytes,
        }
    }

    fn etag(&self, key: &str) -> Option<HeaderValue> {
        self.entries.get(key).map(|entry| entry.etag.clone())
    }

    fn hit(&mut self, key: &str, refreshed_etag: Option<HeaderValue>) -> Option<V> {
        self.clock += 1;
        let clock = self.clock;
        let entry = self.entries.get_mut(key)?;
        entry.last_used = clock;
        if let Some(etag) = refreshed_etag {
            entry.etag = etag;
        }
        Some(entry.value.clone())
    }

    fn insert(&mut self, key: String, etag: HeaderValue, value: V, size_bytes: usize) {
        if let Some(previous) = self.entries.remove(&key) {
            self.total_bytes = self.total_bytes.saturating_sub(previous.size_bytes);
        }
        if size_bytes > self.max_item_bytes || size_bytes > self.max_bytes {
            return;
        }
        while !self.entries.is_empty()
            && (self.entries.len() >= self.max_entries || self.total_bytes + size_bytes > self.max_bytes)
        {
            let Some(victim) = self
                .entries
                .iter()
                .min_by_key(|(_, entry)| entry.last_used)
                .map(|(k, _)| k.clone())
            else {
                break;
            };
            if let Some(removed) = self.entries.remove(&victim) {
                self.total_bytes = self.total_bytes.saturating_sub(removed.size_bytes);
            }
        }
        self.clock += 1;
        self.total_bytes += size_bytes;
        self.entries.insert(key, CachedEntry { etag, value, size_bytes, last_used: self.clock });
    }

    fn remove(&mut self, key: &str) {
        if let Some(removed) = self.entries.remove(key) {
            self.total_bytes = self.total_bytes.saturating_sub(removed.size_bytes);
        }
    }

    fn clear(&mut self) {
        self.entries.clear();
        self.total_bytes = 0;
    }
}

type Sink = Arc<dyn Fn(ApiReply) + Send + Sync>;
type JsonInFlightKey = (u64, String, Option<Duration>, bool);
type BytesInFlightKey = (u64, String);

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
    let mut segments = url.path_segments()?.filter(|s| !s.is_empty());
    match (segments.next()?, segments.next(), segments.next()) {
        ("artifacts", None, None) => Some("artifacts"),
        ("artifacts", Some(_), None) => Some("artifact"),
        ("attention", None, None) => Some("attention"),
        ("background-jobs", None, None) => Some("jobs"),
        _ => None,
    }
}

/// Poll/read GET endpoints whose concurrent identical requests can share one
/// in-flight HTTP round trip. Boundary-fenced routes (`/live`, `/log`) and
/// versioned artifact hydrations (`/artifacts/<id>`, which may be retired and
/// re-fetched mid-flight when a row moves on) stay independent.
fn is_coalesceable_get(url: &Url) -> bool {
    let Some(mut segments) = url.path_segments().map(|s| s.filter(|seg| !seg.is_empty())) else {
        return false;
    };
    let Some(first) = segments.next() else { return false };
    let second = segments.next();
    let third = segments.next();
    matches!(
        (first, second, third),
        ("agents", Some(_), None)
            | ("artifacts", None, None)
            | ("attention", None, None)
            | ("attention", Some("inbox"), None)
            | ("background-jobs", None, None)
            | ("agent-model-options", None, None)
            | ("backend-usage", None, None)
            | ("agent-conversations", None, None)
            | ("server-info", None, None)
            | ("tool-explanations", Some("settings"), None)
            | ("notification-settings", None, None)
            | ("coordination-settings", None, None)
            | ("lane-settings", None, None)
            | ("send-settings", None, None)
            | ("orchestrator", Some("settings"), None)
            | ("voices", None, None)
            | ("teams", None, None)
            | ("intentions", None, None)
            | ("dashboards", None, None)
            | ("diagnostics", Some("health"), None)
            | ("transcription-capabilities", None, None)
            | ("tts", Some("providers"), None)
    )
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
    json_etag: Arc<Mutex<EtagCache<Object>>>,
    conditional_etags: Arc<Mutex<EtagCache<()>>>,
    bytes_etag: Arc<Mutex<EtagCache<CachedBytes>>>,
    in_flight_json: Arc<Mutex<HashMap<JsonInFlightKey, Vec<String>>>>,
    in_flight_bytes: Arc<Mutex<HashMap<BytesInFlightKey, Vec<String>>>>,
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
            .tcp_nodelay(true)
            .tcp_keepalive(Some(Duration::from_secs(30)))
            .pool_max_idle_per_host(16)
            .pool_idle_timeout(Some(Duration::from_secs(90)))
            .http2_keep_alive_interval(Some(Duration::from_secs(30)))
            .http2_keep_alive_timeout(Duration::from_secs(10))
            .http2_keep_alive_while_idle(true)
            .http2_adaptive_window(true)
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
            .tcp_nodelay(true)
            .tcp_keepalive(Some(Duration::from_secs(30)))
            .pool_max_idle_per_host(16)
            .pool_idle_timeout(Some(Duration::from_secs(90)))
            .http2_keep_alive_interval(Some(Duration::from_secs(30)))
            .http2_keep_alive_timeout(Duration::from_secs(10))
            .http2_keep_alive_while_idle(true)
            .http2_adaptive_window(true)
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
            json_etag: Arc::new(Mutex::new(EtagCache::new(
                JSON_ETAG_MAX_ENTRIES,
                JSON_ETAG_MAX_BYTES,
                JSON_ETAG_MAX_ITEM_BYTES,
            ))),
            conditional_etags: Arc::new(Mutex::new(EtagCache::new(
                CONDITIONAL_ETAG_MAX_ENTRIES,
                CONDITIONAL_ETAG_MAX_BYTES,
                CONDITIONAL_ETAG_MAX_ITEM_BYTES,
            ))),
            bytes_etag: Arc::new(Mutex::new(EtagCache::new(
                MEDIA_ETAG_MAX_ENTRIES,
                MEDIA_ETAG_MAX_BYTES,
                MEDIA_ETAG_MAX_ITEM_BYTES,
            ))),
            in_flight_json: Arc::default(),
            in_flight_bytes: Arc::default(),
        }
    }

    pub fn set_endpoint(&self, base: Url, token: &str) {
        self.generation.fetch_add(1, Ordering::SeqCst);
        let normalized = normalize_base(base);
        let auth_header = (!token.is_empty())
            .then(|| HeaderValue::from_str(&format!("Bearer {token}")).ok())
            .flatten();
        let changed = {
            let mut endpoint = self.endpoint.write().expect("endpoint lock");
            let same = endpoint.base.as_ref() == Some(&normalized) && endpoint.auth_header == auth_header;
            endpoint.base = Some(normalized);
            endpoint.auth_header = auth_header;
            !same
        };
        if changed {
            self.json_etag.lock().expect("etag lock").clear();
            self.conditional_etags.lock().expect("etag lock").clear();
            self.bytes_etag.lock().expect("etag lock").clear();
        }
        self.in_flight_json.lock().expect("in-flight lock").clear();
        self.in_flight_bytes.lock().expect("in-flight lock").clear();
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
        self.send_json(tag, Method::GET, url, Body::None, None, false);
    }

    /// A GET that fails with a timeout once `timeout` passes without the
    /// whole reply (body included).
    pub fn get_with_timeout(&self, tag: &str, path: &str, timeout: Duration) {
        self.send_json(tag, Method::GET, self.resolve(path), Body::None, Some(timeout), false);
    }

    /// A conditional GET that stores only the response's `ETag` (never a
    /// duplicate parsed JSON DOM) and answers `ApiReply::NotModified` on HTTP
    /// 304 so callers that already hold the applied state skip JSON decoding
    /// and state diffing altogether.
    pub fn get_if_modified_with_timeout(&self, tag: &str, path: &str, timeout: Duration) {
        self.send_json(tag, Method::GET, self.resolve(path), Body::None, Some(timeout), true);
    }

    /// Drops the stored conditional `ETag` for `path`, forcing the next
    /// conditional GET to fetch a full `200 OK` body.
    pub fn clear_conditional_etag(&self, path: &str) {
        if let Some(url) = self.resolve(path) {
            self.conditional_etags.lock().expect("etag lock").remove(url.as_str());
        }
    }

    /// Drops all stored conditional `ETag`s for this client.
    pub fn clear_conditional_etags(&self) {
        self.conditional_etags.lock().expect("etag lock").clear();
    }

    pub fn post_json(&self, tag: &str, path: &str, body: Value, timeout: Option<Duration>) {
        self.send_json(tag, Method::POST, self.resolve(path), Body::Json(body), timeout, false);
    }

    /// Creates a new artifact on the Host (`POST /artifacts`).
    pub fn create_artifact(&self, tag: &str, body: Value) {
        self.post_json(tag, "/artifacts", body, None);
    }

    /// Lists explicit Story artifacts on the Host (`GET /artifacts?type=story`).
    pub fn list_story_artifacts(&self, tag: &str, flat: bool, timeout: Duration) {
        let mut path = String::from("/artifacts?type=story&limit=50&order=updated");
        if flat {
            path.push_str("&representation=flat-v1");
        }
        self.get_if_modified_with_timeout(tag, &path, timeout);
    }

    // ---- intentions --------------------------------------------------------

    /// Lists tracked intentions, projected uncaptured activity, and summary (`GET /intentions`).
    pub fn list_intentions(&self, tag: &str) {
        self.get(tag, "/intentions", &[]);
    }

    /// Lists tracked intentions, optionally omitting projected `uncaptured_activity` rows.
    pub fn list_intentions_with_options(&self, tag: &str, include_uncaptured: bool) {
        if include_uncaptured {
            self.get(tag, "/intentions", &[]);
        } else {
            self.get(tag, "/intentions", &[("include_uncaptured", "false")]);
        }
    }

    /// Loads one intention by id (`GET /intentions/{id}`).
    pub fn get_intention(&self, tag: &str, id: &str) {
        let path = format!("/intentions/{}", clarp_core::endpoint::percent_encode_segment(id));
        self.get(tag, &path, &[]);
    }

    /// Creates or updates a tracked intention (`PUT /intentions/{id}`).
    pub fn upsert_intention(&self, tag: &str, id: &str, body: Value) {
        let path = format!("/intentions/{}", clarp_core::endpoint::percent_encode_segment(id));
        self.put_json(tag, &path, body);
    }

    /// Deletes a tracked intention (`DELETE /intentions/{id}`).
    pub fn delete_intention(&self, tag: &str, id: &str) {
        let path = format!("/intentions/{}", clarp_core::endpoint::percent_encode_segment(id));
        self.delete(tag, &path);
    }

    /// Merges a fragment intention into a target intention (`POST /intentions/merge`).
    pub fn merge_intentions(&self, tag: &str, body: Value) {
        self.post_json(tag, "/intentions/merge", body, None);
    }

    /// Promotes an uncaptured projected goal/plan into a tracked intention (`POST /intentions/promote`).
    pub fn promote_intention(&self, tag: &str, body: Value) {
        self.post_json(tag, "/intentions/promote", body, None);
    }

    // ---- dashboards --------------------------------------------------------

    /// Lists all custom dashboards served by this Host (`GET /dashboards`).
    pub fn list_dashboards(&self, tag: &str) {
        self.get(tag, "/dashboards", &[]);
    }

    /// Loads a custom dashboard's live payload (`GET /dashboards/{id}`).
    pub fn get_dashboard(&self, tag: &str, id: &str) {
        let path = format!("/dashboards/{}", clarp_core::endpoint::percent_encode_segment(id));
        self.get(tag, &path, &[]);
    }

    /// Runs a dashboard's `action_command` (`POST /dashboards/{id}/action`).
    pub fn run_dashboard_action(&self, tag: &str, id: &str, body: Value) {
        let path = format!("/dashboards/{}/action", clarp_core::endpoint::percent_encode_segment(id));
        self.post_json(tag, &path, body, None);
    }

    /// Deletes a custom dashboard (`DELETE /dashboards/{id}`).
    pub fn delete_dashboard(&self, tag: &str, id: &str) {
        let path = format!("/dashboards/{}", clarp_core::endpoint::percent_encode_segment(id));
        self.delete(tag, &path);
    }

    pub fn put_json(&self, tag: &str, path: &str, body: Value) {
        self.send_json(tag, Method::PUT, self.resolve(path), Body::Json(body), None, false);
    }

    pub fn delete(&self, tag: &str, path: &str) {
        self.send_json(tag, Method::DELETE, self.resolve(path), Body::None, None, false);
    }

    /// A DELETE that says which run it means (a background job's
    /// `expected_generation`).
    pub fn delete_json(&self, tag: &str, path: &str, body: Value) {
        self.send_json(tag, Method::DELETE, self.resolve(path), Body::Json(body), None, false);
    }

    pub fn post_bytes(&self, tag: &str, path: &str, body: Vec<u8>, content_type: &str, headers: &[(&str, &str)]) {
        let headers = headers.iter().map(|(k, v)| ((*k).to_owned(), (*v).to_owned())).collect();
        let body = Body::Bytes { body, content_type: content_type.to_owned(), headers };
        self.send_json(tag, Method::POST, self.resolve(path), body, None, false);
    }

    /// Fetch authenticated media (avatars, attachments). Only the Host's own
    /// origin may receive the bearer token.
    pub fn get_bytes(&self, tag: &str, path: &str) {
        let tag = tag.to_owned();
        let (base, auth) = self.snapshot();
        let url = self.resolve(path).filter(|url| base.as_ref().is_some_and(|b| same_origin(url, b)));
        let Some(url) = url else {
            (self.sink)(ApiReply::Failed { tag, message: "Refusing cross-origin authenticated media".into(), status: 0 });
            return;
        };
        let generation = self.generation.load(Ordering::SeqCst);
        let cache_key = url.as_str().to_owned();
        let coalescing_key: BytesInFlightKey = (generation, cache_key.clone());
        {
            let mut in_flight = self.in_flight_bytes.lock().expect("in-flight lock");
            if let Some(waiters) = in_flight.get_mut(&coalescing_key) {
                waiters.push(tag);
                return;
            }
            in_flight.insert(coalescing_key.clone(), vec![tag]);
        }
        let cached_etag = self.bytes_etag.lock().expect("etag lock").etag(&cache_key);
        let this = self.clone();
        self.runtime.spawn(async move {
            let reply = this.execute_get_bytes(url, auth, &cache_key, cached_etag).await;
            let waiters = this.in_flight_bytes.lock().expect("in-flight lock").remove(&coalescing_key).unwrap_or_default();
            this.deliver_all(generation, waiters, reply);
        });
    }

    async fn execute_get_bytes(
        &self,
        url: Url,
        auth: Option<HeaderValue>,
        cache_key: &str,
        mut cached_etag: Option<HeaderValue>,
    ) -> ApiReply {
        let mut retried_miss = false;
        loop {
            let mut headers = auth_headers_with_value(auth.as_ref(), MEDIA_ACCEPT);
            if let Some(etag) = cached_etag.take() {
                headers.insert(IF_NONE_MATCH, etag);
            }
            let response = match self.media.get(url.clone()).headers(headers).send().await {
                Err(error) => return ApiReply::Failed { tag: String::new(), message: error.to_string(), status: 0 },
                Ok(response) => response,
            };
            let status = response.status();
            let etag = response.headers().get(ETAG).cloned();
            if status == StatusCode::NOT_MODIFIED {
                if let Some(cached) = self.bytes_etag.lock().expect("etag lock").hit(cache_key, etag) {
                    return ApiReply::Bytes {
                        tag: String::new(),
                        bytes: cached.bytes,
                        content_type: cached.content_type,
                    };
                }
                if !retried_miss {
                    retried_miss = true;
                    continue;
                }
                return ApiReply::Failed {
                    tag: String::new(),
                    message: http_status_text(status),
                    status: status.as_u16(),
                };
            }
            let content_type = response
                .headers()
                .get(CONTENT_TYPE)
                .and_then(|v| v.to_str().ok())
                .unwrap_or_default()
                .to_owned();
            return match response.bytes().await {
                Ok(bytes) if status.is_success() => {
                    let bytes = bytes.to_vec();
                    if let Some(etag) = etag {
                        self.bytes_etag.lock().expect("etag lock").insert(
                            cache_key.to_owned(),
                            etag,
                            CachedBytes { bytes: bytes.clone(), content_type: content_type.clone() },
                            bytes.len(),
                        );
                    }
                    ApiReply::Bytes { tag: String::new(), bytes, content_type }
                }
                Ok(_) => ApiReply::Failed {
                    tag: String::new(),
                    message: http_status_text(status),
                    status: status.as_u16(),
                },
                Err(error) => ApiReply::Failed {
                    tag: String::new(),
                    message: error.to_string(),
                    status: status.as_u16(),
                },
            };
        }
    }

    fn snapshot(&self) -> (Option<Url>, Option<HeaderValue>) {
        let endpoint = self.endpoint.read().expect("endpoint lock");
        (endpoint.base.clone(), endpoint.auth_header.clone())
    }

    fn deliver(&self, generation: u64, reply: ApiReply) {
        if generation == self.generation.load(Ordering::SeqCst) {
            (self.sink)(reply);
        }
    }

    fn deliver_all(&self, generation: u64, tags: Vec<String>, reply: ApiReply) {
        if generation != self.generation.load(Ordering::SeqCst) || tags.is_empty() {
            return;
        }
        let last = tags.len() - 1;
        let mut reply = Some(reply);
        for (index, tag) in tags.into_iter().enumerate() {
            let mut item = if index == last {
                reply.take().expect("reply present")
            } else {
                reply.as_ref().expect("reply present").clone()
            };
            match &mut item {
                ApiReply::Json { tag: t, .. }
                | ApiReply::NotModified { tag: t }
                | ApiReply::Bytes { tag: t, .. }
                | ApiReply::Failed { tag: t, .. } => *t = tag,
            }
            (self.sink)(item);
        }
    }

    fn record_traffic(&self, route: Option<&'static str>, bytes: u64) {
        if let Some(route) = route {
            let mut traffic = self.traffic.lock().expect("traffic lock");
            let entry = traffic.entry(route).or_default();
            entry.requests += 1;
            entry.bytes += bytes;
        }
    }

    fn send_json(&self, tag: &str, method: Method, url: Option<Url>, body: Body, timeout: Option<Duration>, tag_only: bool) {
        let tag = tag.to_owned();
        let Some(url) = url else {
            // i18n: error banner: no Host address is saved on this computer
            (self.sink)(ApiReply::Failed { tag, message: tr!("No Host endpoint is configured"), status: 0 });
            return;
        };
        let generation = self.generation.load(Ordering::SeqCst);
        let (_, auth) = self.snapshot();
        let is_get = method == Method::GET;
        let route = is_get.then(|| traffic_route(&url)).flatten();
        let timeout = timeout.filter(|t| !t.is_zero());
        let cache_key = is_get.then(|| url.as_str().to_owned());
        let coalescing_key = (is_get && is_coalesceable_get(&url))
            .then(|| (generation, cache_key.clone().expect("GET has cache key"), timeout, tag_only));
        if let Some(ref key) = coalescing_key {
            let mut in_flight = self.in_flight_json.lock().expect("in-flight lock");
            if let Some(waiters) = in_flight.get_mut(key) {
                waiters.push(tag);
                return;
            }
            in_flight.insert(key.clone(), vec![tag.clone()]);
        }
        let cached_etag = cache_key.as_deref().and_then(|key| {
            if tag_only {
                self.conditional_etags.lock().expect("etag lock").etag(key)
            } else {
                self.json_etag.lock().expect("etag lock").etag(key)
            }
        });
        let this = self.clone();
        self.runtime.spawn(async move {
            let reply = if is_get {
                let key = cache_key.as_deref().expect("GET has cache key");
                this.execute_get_json(&tag, url, auth, key, cached_etag, route, timeout, tag_only).await
            } else {
                this.execute_mutate_json(&tag, method, url, auth, body, timeout).await
            };
            if let Some(key) = coalescing_key {
                let waiters = this.in_flight_json.lock().expect("in-flight lock").remove(&key).unwrap_or_default();
                this.deliver_all(generation, waiters, reply);
            } else {
                this.deliver(generation, reply);
            }
        });
    }

    #[allow(clippy::too_many_arguments)]
    async fn execute_get_json(
        &self,
        tag: &str,
        url: Url,
        auth: Option<HeaderValue>,
        cache_key: &str,
        mut cached_etag: Option<HeaderValue>,
        route: Option<&'static str>,
        timeout: Option<Duration>,
        tag_only: bool,
    ) -> ApiReply {
        let mut retried_miss = false;
        loop {
            let mut headers = auth_headers_with_value(auth.as_ref(), JSON_ACCEPT);
            if let Some(etag) = cached_etag.take() {
                headers.insert(IF_NONE_MATCH, etag);
            }
            let mut request = self.api.get(url.clone()).headers(headers);
            if let Some(timeout) = timeout {
                request = request.timeout(timeout);
            }
            let response = match request.send().await {
                Err(error) => {
                    return ApiReply::Failed {
                        tag: tag.to_owned(),
                        message: request_error(&error, timeout),
                        status: 0,
                    };
                }
                Ok(response) => response,
            };
            let status = response.status();
            let etag = response.headers().get(ETAG).cloned();
            if status == StatusCode::NOT_MODIFIED {
                self.record_traffic(route, 0);
                if tag_only {
                    let _ = self.conditional_etags.lock().expect("etag lock").hit(cache_key, etag);
                    return ApiReply::NotModified { tag: tag.to_owned() };
                }
                if let Some(object) = self.json_etag.lock().expect("etag lock").hit(cache_key, etag) {
                    return ApiReply::Json { tag: tag.to_owned(), object };
                }
                if !retried_miss {
                    retried_miss = true;
                    continue;
                }
                return ApiReply::Failed {
                    tag: tag.to_owned(),
                    message: http_status_text(status),
                    status: status.as_u16(),
                };
            }
            let body = response.bytes().await;
            self.record_traffic(route, body.as_ref().map_or(0, |b| b.len() as u64));
            return match body {
                Err(error) => ApiReply::Failed {
                    tag: tag.to_owned(),
                    message: request_error(&error, timeout),
                    status: status.as_u16(),
                },
                Ok(body) if !status.is_success() => ApiReply::Failed {
                    message: if tag.starts_with("queue-chip:") {
                        queue_chip_error(&body, &http_status_text(status))
                    } else {
                        error_message(&body, &http_status_text(status))
                    },
                    tag: tag.to_owned(),
                    status: status.as_u16(),
                },
                Ok(body) => match serde_json::from_slice::<Value>(&body) {
                    Ok(Value::Object(object)) => {
                        if let Some(etag) = etag {
                            if tag_only {
                                let size = etag.as_bytes().len();
                                self.conditional_etags.lock().expect("etag lock").insert(
                                    cache_key.to_owned(),
                                    etag,
                                    (),
                                    size,
                                );
                            } else {
                                self.json_etag.lock().expect("etag lock").insert(
                                    cache_key.to_owned(),
                                    etag,
                                    object.clone(),
                                    body.len(),
                                );
                            }
                        }
                        ApiReply::Json { tag: tag.to_owned(), object }
                    }
                    Ok(_) => ApiReply::Failed {
                        tag: tag.to_owned(),
                        message: "Invalid JSON response: not an object".into(),
                        status: status.as_u16(),
                    },
                    Err(error) => ApiReply::Failed {
                        tag: tag.to_owned(),
                        message: format!("Invalid JSON response: {error}"),
                        status: status.as_u16(),
                    },
                },
            };
        }
    }

    async fn execute_mutate_json(
        &self,
        tag: &str,
        method: Method,
        url: Url,
        auth: Option<HeaderValue>,
        body: Body,
        timeout: Option<Duration>,
    ) -> ApiReply {
        let mut request = self.api.request(method, url).headers(auth_headers_with_value(auth.as_ref(), JSON_ACCEPT));
        request = match body {
            Body::None => request,
            Body::Json(value) => request
                .header(CONTENT_TYPE, JSON_ACCEPT)
                .body(serde_json::to_vec(&value).unwrap_or_default()),
            Body::Bytes { body, content_type, headers } => {
                let mut request = request.header(CONTENT_TYPE, content_type).body(body);
                for (name, value) in headers {
                    request = request.header(name, value);
                }
                request
            }
        };
        if let Some(timeout) = timeout {
            request = request.timeout(timeout);
        }
        match request.send().await {
            Err(error) => ApiReply::Failed {
                tag: tag.to_owned(),
                message: request_error(&error, timeout),
                status: 0,
            },
            Ok(response) => {
                let status = response.status();
                match response.bytes().await {
                    Err(error) => ApiReply::Failed {
                        tag: tag.to_owned(),
                        message: request_error(&error, timeout),
                        status: status.as_u16(),
                    },
                    Ok(body) if !status.is_success() => ApiReply::Failed {
                        message: if tag.starts_with("queue-chip:") {
                            queue_chip_error(&body, &http_status_text(status))
                        } else {
                            error_message(&body, &http_status_text(status))
                        },
                        tag: tag.to_owned(),
                        status: status.as_u16(),
                    },
                    Ok(body) => match serde_json::from_slice::<Value>(&body) {
                        Ok(Value::Object(object)) => ApiReply::Json { tag: tag.to_owned(), object },
                        Ok(_) => ApiReply::Failed {
                            tag: tag.to_owned(),
                            message: "Invalid JSON response: not an object".into(),
                            status: status.as_u16(),
                        },
                        Err(error) => ApiReply::Failed {
                            tag: tag.to_owned(),
                            message: format!("Invalid JSON response: {error}"),
                            status: status.as_u16(),
                        },
                    },
                }
            }
        }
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

fn cached_client_header() -> Option<HeaderValue> {
    static VALUE: OnceLock<Option<HeaderValue>> = OnceLock::new();
    VALUE.get_or_init(|| HeaderValue::from_str(&client_header()).ok()).clone()
}

fn auth_headers_with_value(auth: Option<&HeaderValue>, accept: &'static str) -> HeaderMap {
    let mut headers = HeaderMap::with_capacity(3);
    headers.insert(ACCEPT, HeaderValue::from_static(accept));
    // Who this client is, for the Host's per-client tables (render_spec's
    // minimum client contract among them).
    if let Some(client) = cached_client_header() {
        headers.insert(CLIENT_HEADER, client);
    }
    if let Some(value) = auth {
        headers.insert(AUTHORIZATION, value.clone());
    }
    headers
}

pub(crate) fn auth_headers(token: &str, accept: &'static str) -> HeaderMap {
    let auth = (!token.is_empty())
        .then(|| HeaderValue::from_str(&format!("Bearer {token}")).ok())
        .flatten();
    auth_headers_with_value(auth.as_ref(), accept)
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
    use super::{EtagCache, is_coalesceable_get, traffic_route};
    use reqwest::header::HeaderValue;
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

    #[test]
    fn coalesceable_routes_exclude_boundary_fenced_reads() {
        let ok = |path: &str| is_coalesceable_get(&Url::parse(&format!("http://h{path}")).unwrap());
        assert!(ok("/agents/snapshot"));
        assert!(ok("/agents/rachel"));
        assert!(ok("/artifacts?limit=50"));
        assert!(!ok("/artifacts/a1"));
        assert!(ok("/attention"));
        assert!(ok("/attention/inbox"));
        assert!(ok("/background-jobs"));
        assert!(ok("/agent-model-options"));
        assert!(ok("/backend-usage"));
        assert!(ok("/notification-settings"));
        assert!(ok("/coordination-settings"));
        assert!(ok("/lane-settings"));
        assert!(ok("/send-settings"));
        assert!(ok("/orchestrator/settings"));
        assert!(ok("/voices?for=rachel"));
        assert!(ok("/teams"));
        assert!(ok("/intentions"));
        assert!(ok("/dashboards"));
        assert!(!ok("/dashboards/fleet-health"));
        assert!(!ok("/live?session=rachel"));
        assert!(!ok("/log?session=rachel&limit=100"));
        assert!(!ok("/search?q=hello"));
    }

    #[test]
    fn etag_cache_evicts_lru_and_enforces_byte_budget() {
        let mut cache = EtagCache::new(2, 10, 8);
        cache.insert("a".into(), HeaderValue::from_static("\"1\""), 1u32, 4);
        cache.insert("b".into(), HeaderValue::from_static("\"2\""), 2u32, 4);
        assert_eq!(cache.hit("a", None), Some(1));
        // Inserting c (4 bytes) exceeds both max_entries and max_bytes; b is LRU.
        cache.insert("c".into(), HeaderValue::from_static("\"3\""), 3u32, 4);
        assert_eq!(cache.etag("b"), None);
        assert_eq!(cache.etag("a"), Some(HeaderValue::from_static("\"1\"")));
        assert_eq!(cache.etag("c"), Some(HeaderValue::from_static("\"3\"")));
        // Oversized entry is never cached and removes stale key if present.
        cache.insert("a".into(), HeaderValue::from_static("\"big\""), 9u32, 9);
        assert_eq!(cache.etag("a"), None);
    }
}
