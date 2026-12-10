//! Port of the C++ client's `SseClient`: one `/events` stream per Host,
//! resumed with `Last-Event-ID`, aborted after a silent watchdog interval and
//! reopened with capped exponential backoff and jitter. A failure on the way
//! to the Host (no answer, a dropped stream, a gateway's 502, 503 or 504) is
//! an `Error`; any other HTTP status is the Host's refusal, `Rejected`.

use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use clarp_core::endpoint::{SseCursor, SseTiming, normalize_base};
use clarp_core::json::Object;
use clarp_core::sse::SseParser;
use reqwest::header::{CACHE_CONTROL, HeaderValue};
use tokio::runtime::Handle;
use tokio::sync::Notify;
use tokio::task::JoinHandle;
use url::Url;

use crate::USER_AGENT;
use crate::api::auth_headers;

/// Minimum connected lifetime required before resetting SSE reconnect backoff
/// when no valid event was received (prevents 200-then-EOF reconnect storms).
pub const HEALTHY_STREAM_UPTIME: Duration = Duration::from_secs(5);

/// Whether a disconnected SSE stream stayed healthy long enough (or delivered
/// at least one valid event) to reset reconnect backoff back to attempt 0.
pub fn should_reset_backoff(uptime: Duration, received_event: bool) -> bool {
    received_event || uptime >= HEALTHY_STREAM_UPTIME
}

#[derive(Debug, Clone, PartialEq)]
pub enum SseSignal {
    /// Emitted only when the connected state actually changes.
    Connected(bool),
    Event(Object),
    /// The way to the Host failed; the stream keeps trying.
    Error(String),
    /// The Host (not a gateway) refused the stream with this status, a 401
    /// for a token it no longer knows; the stream keeps trying.
    Rejected { status: u16, message: String },
    /// A stream reopened by `resubscribe` is answering with its new query
    /// (events between the old stream and this one were not delivered).
    Resubscribed,
}

#[derive(Default)]
struct State {
    base: Option<Url>,
    token: String,
    /// Extra query on `/events` (`live=…`), none when empty.
    query: Vec<(String, String)>,
    /// The next connection answers a `resubscribe`: say so once it does.
    resubscribing: bool,
    cursor: SseCursor,
    connected: bool,
    /// Bumped by stop() and start(); a stream task from an older run may
    /// finish its current await but never emits again.
    run: u64,
}

type Sink = Arc<dyn Fn(SseSignal) + Send + Sync>;

pub struct SseClient {
    state: Arc<Mutex<State>>,
    http: reqwest::Client,
    runtime: Handle,
    timing: SseTiming,
    sink: Sink,
    wake_now: Arc<Notify>,
    task: Option<JoinHandle<()>>,
}

impl SseClient {
    pub fn new(runtime: Handle, timing: SseTiming, sink: impl Fn(SseSignal) + Send + Sync + 'static) -> Self {
        let http = reqwest::Client::builder()
            .user_agent(USER_AGENT)
            .redirect(reqwest::redirect::Policy::none())
            .tcp_nodelay(true)
            .tcp_keepalive(Some(Duration::from_secs(30)))
            .build()
            .expect("HTTP client builds");
        Self { state: Arc::default(), http, runtime, timing, sink: Arc::new(sink), wake_now: Arc::new(Notify::new()), task: None }
    }

    /// Updates reconnect and watchdog timing for subsequent stream starts.
    pub fn set_timing(&mut self, timing: SseTiming) {
        self.timing = timing;
    }

    /// Wakes a sleeping backoff wait immediately and resets the reconnect
    /// attempt counter to zero (e.g. on manual retry, focus, or wake from
    /// sleep). Does nothing while already connected.
    pub fn retry_now(&self) {
        if !self.connected() {
            self.wake_now.notify_one();
        }
    }

    pub fn set_endpoint(&self, base: Url, token: &str) {
        let base = normalize_base(base);
        let mut state = self.state.lock().expect("sse state");
        state.cursor.set_endpoint(&base);
        state.base = Some(base);
        state.token = token.to_owned();
    }

    /// The query `/events` is opened with from the next connection on
    /// (`[("live", "rachel,mike")]`); empty for none.
    pub fn set_query(&self, query: Vec<(String, String)>) {
        self.state.lock().expect("sse state").query = query;
    }

    pub fn query(&self) -> Vec<(String, String)> {
        self.state.lock().expect("sse state").query.clone()
    }

    /// Reopens a running stream with the current query, resuming from the
    /// last event id. Unlike stop and start it reports no disconnect: the
    /// stream is only changing what it asks for.
    pub fn resubscribe(&mut self) {
        let Some(task) = self.task.take() else { return };
        task.abort();
        let run = {
            let mut state = self.state.lock().expect("sse state");
            state.run += 1;
            state.resubscribing = true;
            state.run
        };
        self.wake_now = Arc::new(Notify::new());
        let (state, http, timing, sink, wake_now) = (self.state.clone(), self.http.clone(), self.timing, self.sink.clone(), self.wake_now.clone());
        self.task = Some(self.runtime.spawn(stream_loop(state, http, timing, sink, wake_now, run)));
    }

    pub fn connected(&self) -> bool {
        self.state.lock().expect("sse state").connected
    }

    /// Whether the stream is meant to be running: started and not stopped.
    /// `Connected(false)` reaches the sink after `stop()` returns, so callers
    /// use this to tell a deliberate stop from a dropped stream.
    pub fn running(&self) -> bool {
        self.task.is_some()
    }

    pub fn last_event_id(&self) -> String {
        self.state.lock().expect("sse state").cursor.last_event_id().to_owned()
    }

    pub fn set_last_event_id(&self, id: &str) {
        self.state.lock().expect("sse state").cursor.set_last_event_id(id);
    }

    pub fn start(&mut self) {
        self.stop();
        let run = {
            let mut state = self.state.lock().expect("sse state");
            state.run += 1;
            state.run
        };
        self.wake_now = Arc::new(Notify::new());
        let (state, http, timing, sink, wake_now) = (self.state.clone(), self.http.clone(), self.timing, self.sink.clone(), self.wake_now.clone());
        self.task = Some(self.runtime.spawn(stream_loop(state, http, timing, sink, wake_now, run)));
    }

    /// Stop streaming. Emits `Connected(false)` if it was connected; no event
    /// from the stopped stream is delivered afterwards.
    pub fn stop(&mut self) {
        if let Some(task) = self.task.take() {
            task.abort();
        }
        let was_connected = {
            let mut state = self.state.lock().expect("sse state");
            state.run += 1;
            std::mem::replace(&mut state.connected, false)
        };
        if was_connected {
            (self.sink)(SseSignal::Connected(false));
        }
    }
}

impl Drop for SseClient {
    fn drop(&mut self) {
        if let Some(task) = self.task.take() {
            task.abort();
        }
    }
}

/// Emit while holding the state lock so stop() cannot interleave between the
/// run check and the delivery.
fn emit(state: &Mutex<State>, sink: &Sink, run: u64, signal: impl FnOnce(&mut State) -> Option<SseSignal>) -> bool {
    let mut guard = state.lock().expect("sse state");
    if guard.run != run {
        return false;
    }
    if let Some(signal) = signal(&mut guard) {
        sink(signal);
    }
    true
}

fn set_connected(state: &Mutex<State>, sink: &Sink, run: u64, connected: bool) -> bool {
    emit(state, sink, run, |s| (std::mem::replace(&mut s.connected, connected) != connected).then_some(SseSignal::Connected(connected)))
}

/// A `stream` event (feature `events_live_change`) names the stream that
/// was opened with `opened`: the event carries that query as
/// `opened_query`, so the app knows which followed and visible chats the
/// Host applies from it on, even when a newer query was set meanwhile.
fn stamped(mut event: Object, opened: &[(String, String)]) -> Object {
    if event.get("type").and_then(serde_json::Value::as_str) == Some("stream") {
        let query: Object = opened.iter().map(|(k, v)| (k.clone(), serde_json::Value::from(v.clone()))).collect();
        event.insert("opened_query".into(), serde_json::Value::Object(query));
    }
    event
}

async fn stream_loop(state: Arc<Mutex<State>>, http: reqwest::Client, timing: SseTiming, sink: Sink, wake_now: Arc<Notify>, run: u64) {
    let mut attempt = 0u32;
    loop {
        let (request, opened) = {
            let guard = state.lock().expect("sse state");
            if guard.run != run {
                return;
            }
            let Some(mut url) = guard.base.as_ref().and_then(|base| base.join("events").ok()) else {
                return;
            };
            if !guard.query.is_empty() {
                url.query_pairs_mut().extend_pairs(guard.query.iter());
            }
            let mut headers = auth_headers(&guard.token, "text/event-stream");
            headers.insert(CACHE_CONTROL, HeaderValue::from_static("no-cache"));
            let last = guard.cursor.last_event_id();
            if !last.is_empty()
                && let Ok(value) = HeaderValue::from_str(last) {
                    headers.insert("Last-Event-ID", value);
                }
            (http.get(url).headers(headers), guard.query.clone())
        };
        let mut reset_backoff = false;
        let failure = match tokio::time::timeout(timing.watchdog, request.send()).await {
            Err(_) => Some(SseSignal::Error("Event stream timed out".to_owned())),
            Ok(Err(error)) => Some(SseSignal::Error(error.to_string())),
            Ok(Ok(response)) if !response.status().is_success() => {
                let status = response.status().as_u16();
                let message = format!("Event stream failed: HTTP {}", response.status().as_u16());
                Some(if clarp_core::outage::transient(status) { SseSignal::Error(message) } else { SseSignal::Rejected { status, message } })
            }
            Ok(Ok(mut response)) => {
                if !set_connected(&state, &sink, run, true) {
                    return;
                }
                if !emit(&state, &sink, run, |s| std::mem::take(&mut s.resubscribing).then_some(SseSignal::Resubscribed)) {
                    return;
                }
                let connected_at = Instant::now();
                let mut received_event = false;
                let mut parser = SseParser::default();
                let outcome = loop {
                    match tokio::time::timeout(timing.watchdog, response.chunk()).await {
                        Err(_) => break Some(SseSignal::Error("Event stream went silent".to_owned())),
                        Ok(Err(error)) => break Some(SseSignal::Error(error.to_string())),
                        Ok(Ok(None)) => break Some(SseSignal::Error("Event stream closed".to_owned())),
                        Ok(Ok(Some(bytes))) => match parser.try_feed(&bytes) {
                            Ok(messages) => {
                                for message in messages {
                                    received_event = true;
                                    let alive = emit(&state, &sink, run, |s| Some(SseSignal::Event(stamped(s.cursor.accept_named(message), &opened))));
                                    if !alive {
                                        return;
                                    }
                                }
                            }
                            Err(err) => break Some(SseSignal::Error(format!("Event stream error: {err}"))),
                        },
                    }
                };
                reset_backoff = should_reset_backoff(connected_at.elapsed(), received_event);
                outcome
            }
        };
        if !set_connected(&state, &sink, run, false) {
            return;
        }
        let fatal_rejection = matches!(failure, Some(SseSignal::Rejected { status: 401 | 403, .. }));
        if let Some(signal) = failure
            && !emit(&state, &sink, run, |_| Some(signal)) {
                return;
            }
        if fatal_rejection {
            return;
        }
        if reset_backoff {
            attempt = 0;
        }
        tokio::select! {
            () = tokio::time::sleep(timing.offline_jittered_delay(attempt)) => {
                attempt = attempt.saturating_add(1);
            }
            () = wake_now.notified() => {
                attempt = 0;
            }
        }
    }
}
