//! The connection relay's connector: one outbound socket for each configured name.
//!
//! A Host without a public address keeps an outbound WebSocket to a relay for each name.
//! Whatever a phone asks at that name comes down its socket as frames. The rules of the frames are in
//! [`clarp_kernel::connector`]; here is the socket, and what serves a stream.
//!
//! A stream is served by the Host's own router, asked from inside the Host: the same routes,
//! the same checks, the same answers as for a request that came through the door. Such a
//! request has no socket of its own, so nothing about it says "this machine": the
//! administrator's token and the token of an agent's tools, which are taken from this machine
//! only, are never taken from the relay. A phone presents the token of its pairing, as it
//! does from anywhere.
//!
//! The Host is told of its relay by a file it is given by name (`--relay-config`): a file of
//! the Python Host's kind, with `[network] relay_enabled` in it and `relay.json` beside it.
//! Both Hosts read the same two files the same way, so one that takes the other's place
//! keeps its name at the relay, and the phones their pairing. A Host that is told of no file
//! dials nobody. Two Hosts must never dial with one name: the relay gives a name's phones to
//! whoever dialled last. Explicit `--relay-also` files let this Host take over additional
//! former names. They are served by the same router and do not change its pairing URL.

mod serve;

pub use serve::routes;
use serve::serve;
#[cfg(test)]
use serve::{Said, conversation, serve_with_keepalive};

use std::collections::{HashMap, HashSet};
use std::os::unix::fs::PermissionsExt;
use std::panic::AssertUnwindSafe;
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::body::Body;
use axum::extract::State;
use axum::http::{HeaderName, HeaderValue, Method, Request, StatusCode, Uri};
use axum::response::Response;
use axum::routing::get;
use axum::{Json, Router};
use clarp_kernel::connector::{self as rules, Limits, Meta, Settings, Step, Table};
use futures_util::{FutureExt, SinkExt, StreamExt};
use serde_json::{Map, Value, json};
use tokio::sync::{mpsc, oneshot};
use tokio::time::Instant;
use tokio_tungstenite::tungstenite::client::IntoClientRequest as _;
use tokio_tungstenite::tungstenite::protocol::frame::coding::CloseCode;
use tokio_tungstenite::tungstenite::protocol::{CloseFrame, WebSocketConfig};
use tokio_tungstenite::tungstenite::{Error as SocketError, Message};
use tower::ServiceExt;

use crate::config::Config;
use crate::edge::App;
use crate::line::{Carried, Carrier, Heard, Hearer, Line, NotTaken, Told};

type Socket =
    tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>>;
type Sink = futures_util::stream::SplitSink<Socket, Message>;

/// How long the relay's socket is given to take a frame. A socket that takes nothing for so
/// long is lost, whatever it says.
const TAKEN_WITHIN: Duration = Duration::from_secs(rules::PONG_WITHIN_S);
/// OS-level TCP keepalive settings applied to every outbound relay socket so intermediate NAT
/// gateways keep state alive and half-open connections fail promptly even when idle.
const TCP_KEEPALIVE_IDLE: Duration = Duration::from_secs(20);
const TCP_KEEPALIVE_INTERVAL: Duration = Duration::from_secs(10);
const TCP_KEEPALIVE_COUNT: u32 = 3;
/// A connected session shorter than this counts as a rapid flap; repeated consecutive flaps
/// escalate backoff instead of spinning on 300 ms reconnects.
const FLAP_AGE_S: f64 = 5.0;
/// Maximum positive jitter fraction added to reconnect delays (15%) to desynchronize primary
/// and `--relay-also` connectors after outages.
const REDIAL_JITTER_MAX: f64 = 0.15;
/// How many frames may wait for the socket: a stream that answers faster than the relay
/// takes waits here.
const WAITING_MOST: usize = 64;

/// What a Host knows of its relay, and how the connection stands.
pub struct Connector {
    /// Whether the owner's settings turn the relay on.
    enabled: bool,
    /// The relay, when the settings name one.
    settings: Option<Settings>,
    /// Why the relay is not used though it is turned on.
    invalid: Option<String>,
    /// A stand-in for the relay on this machine, by its address. Empty: the relay itself.
    stand_in: String,
    state: Mutex<&'static str>,
    /// What was known of the last session that was lost, or of the last dial that failed.
    last_loss: Mutex<Option<Value>>,
    also: Vec<Arc<Connector>>,
}

impl Default for Connector {
    fn default() -> Self {
        Self {
            enabled: false,
            settings: None,
            invalid: None,
            stand_in: String::new(),
            state: Mutex::new("starting"),
            last_loss: Mutex::new(None),
            also: Vec::new(),
        }
    }
}

/// Whether the owner's file turns the relay on (`[network] relay_enabled`).
fn turned_on(file: &str) -> bool {
    let Ok(file) = file.parse::<toml::Table>() else {
        return false;
    };
    let network = file.get("network").and_then(toml::Value::as_table);
    let switch = network.and_then(|network| network.get("relay_enabled"));
    switch.and_then(toml::Value::as_bool).unwrap_or(false)
}

impl Connector {
    /// What this Host is told of its relay as it starts. Nothing is dialled here.
    pub fn told(config: &Config) -> Self {
        let mut primary = config
            .relay_config
            .as_deref()
            .filter(|file| match std::fs::read_to_string(file) {
                Ok(text) => turned_on(&text),
                Err(error) => {
                    let file = file.display();
                    eprintln!("clarp-host: the relay's settings ({file}) cannot be read: {error}");
                    false
                }
            })
            .map_or_else(Self::default, |file| Self::from_file(config, file));

        let mut names: HashSet<_> = primary
            .settings
            .as_ref()
            .map(|settings| settings.host_id.clone())
            .into_iter()
            .collect();
        for file in &config.relay_also {
            let mut connector = Self::from_file(config, file);
            if let Some(settings) = &connector.settings
                && !names.insert(settings.host_id.clone())
            {
                connector.invalid = Some("duplicate relay Host ID".into());
            }
            primary.also.push(Arc::new(connector));
        }
        primary
    }

    fn from_file(config: &Config, file: &Path) -> Self {
        // The relay's name for this Host and its key are beside the owner's file.
        let credential = file.with_file_name("relay.json");
        let read = std::fs::metadata(&credential).and_then(|about| {
            let text = std::fs::read(&credential)?;
            Ok((text, about.permissions().mode()))
        });
        let settings = match read {
            Ok((text, mode)) => Settings::read(&text, mode),
            Err(_) => Err("the relay credential file cannot be read".to_string()),
        };
        let (settings, mut invalid) = match settings {
            Ok(settings) => (Some(settings), None),
            Err(why) => (None, Some(why)),
        };
        // A Host anybody may speak to is not put where anybody can reach it.
        if invalid.is_none() && config.auth_token.is_empty() {
            invalid = Some("relay networking requires authentication".to_string());
        }
        Self {
            enabled: true,
            settings,
            invalid,
            stand_in: config.relay_stand_in.clone(),
            ..Self::default()
        }
    }

    /// The relay this Host uses, when it uses one.
    fn used(&self) -> Option<&Settings> {
        let usable = self.enabled && self.invalid.is_none();
        self.settings.as_ref().filter(|_| usable)
    }

    /// The address a phone is paired with through the relay, when the relay is used.
    pub fn pairing_url(&self) -> Option<String> {
        self.used().map(Settings::pairing_url)
    }

    /// What an app is told of the relay (`GET /network/relay`).
    pub fn status(&self) -> Value {
        let mut primary = self.connection_status();
        if !self.also.is_empty() {
            let connections: Vec<_> = std::iter::once(primary.clone())
                .chain(self.also.iter().map(|extra| extra.connection_status()))
                .collect();
            primary["connections"] = json!(connections);
        }
        primary
    }

    fn connection_status(&self) -> Value {
        if !self.enabled {
            return json!({ "enabled": false, "state": "disabled" });
        }
        let Some(settings) = self.used() else {
            let mut status = json!({
                "configured": self.settings.is_some(),
                "enabled": true,
                "state": "invalid",
                "error": self.invalid,
            });
            if let Some(settings) = &self.settings {
                status["host_id"] = json!(settings.host_id);
            }
            return status;
        };
        let mut status = settings.status();
        status["enabled"] = json!(true);
        status["state"] = json!(*lock(&self.state));
        if let Some(loss) = lock(&self.last_loss).clone() {
            status["last_loss"] = loss;
        }
        status
    }

    fn is(&self, state: &'static str) {
        *lock(&self.state) = state;
    }
}

fn lock<T>(held: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    held.lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

// ---- what is known of a session that ended ---------------------------------------------------

/// Why a session ended or a dial failed, in what is safe to write down: never the text of an
/// error, which may carry the address that was dialled, and with it the key.
#[derive(Debug, Clone, Default, PartialEq)]
struct Lost {
    /// What the Python connector's telemetry calls the same failure.
    kind: &'static str,
    /// Whether a socket that was up was closed, by either side or by neither.
    closed: bool,
    received: Option<(u16, String)>,
    sent: Option<(u16, String)>,
    http_status: Option<u16>,
    errno: Option<i32>,
}

impl Lost {
    /// A socket that was up is no more.
    fn closed(received: Option<(u16, String)>, sent: Option<(u16, String)>) -> Self {
        // A close the relay sent is answered in kind before the socket goes.
        let sent = sent.or_else(|| received.as_ref().map(|(code, _)| (*code, String::new())));
        let clean = matches!(received, Some((1000 | 1001, _)));
        Self {
            kind: if clean {
                "ConnectionClosedOK"
            } else {
                "ConnectionClosedError"
            },
            closed: true,
            received,
            sent,
            ..Self::default()
        }
    }

    fn of_kind(kind: &'static str) -> Self {
        Self {
            kind,
            ..Self::default()
        }
    }

    /// A dial that failed.
    fn dial(error: &SocketError) -> Self {
        match error {
            SocketError::Http(answer) => Self {
                http_status: Some(answer.status().as_u16()),
                ..Self::of_kind("InvalidStatus")
            },
            SocketError::Io(error) => {
                use std::io::ErrorKind;
                let kind = match (error.kind(), error.raw_os_error()) {
                    (ErrorKind::ConnectionRefused, _) => "ConnectionRefusedError",
                    (ErrorKind::ConnectionReset, _) => "ConnectionResetError",
                    (ErrorKind::ConnectionAborted, _) => "ConnectionAbortedError",
                    (ErrorKind::TimedOut, _) => "TimeoutError",
                    // What TLS refuses comes as data that cannot be read.
                    (ErrorKind::InvalidData | ErrorKind::UnexpectedEof, None) => "SSLError",
                    // And a name nobody answers for comes with no number of the system's.
                    (_, None) => "gaierror",
                    _ => "OSError",
                };
                Self {
                    errno: error.raw_os_error(),
                    ..Self::of_kind(kind)
                }
            }
            SocketError::Tls(_) => Self::of_kind("SSLError"),
            SocketError::Url(_) => Self::of_kind("InvalidURI"),
            _ => Self::of_kind("InvalidHandshake"),
        }
    }

    /// The close the relay sent, as the rule of dialling again reads it.
    fn received(&self) -> Option<(u16, &str)> {
        let received = self.received.as_ref();
        received.map(|(code, reason)| (*code, reason.as_str()))
    }

    /// The fields of the event, as the Python connector writes them.
    fn detail(&self) -> Map<String, Value> {
        let mut detail = Map::new();
        detail.insert("error_type".to_string(), json!(self.kind));
        if self.closed {
            let code = |close: Option<&(u16, String)>| close.map(|close| close.0);
            let reason = |close: Option<&(u16, String)>| close.map(|close| close.1.clone());
            let (received, sent) = (self.received.as_ref(), self.sent.as_ref());
            let shown = reason(received).unwrap_or_default();
            detail.insert("code".into(), json!(code(received).unwrap_or(1006)));
            detail.insert("reason".into(), json!(shown));
            detail.insert("rcvd_code".into(), json!(code(received)));
            detail.insert("rcvd_reason".into(), json!(reason(received)));
            detail.insert("sent_code".into(), json!(code(sent)));
            detail.insert("sent_reason".into(), json!(reason(sent)));
            let both = received.is_some() && sent.is_some();
            detail.insert("rcvd_then_sent".into(), json!(both.then_some(true)));
        } else if let Some(status) = self.http_status {
            detail.insert("http_status".into(), json!(status));
        } else if let Some(errno) = self.errno {
            detail.insert("errno".into(), json!(errno));
        }
        detail
    }
}

/// A number the journal shows as Python shows one that may be missing.
fn or_none(number: Option<u16>) -> String {
    number.map_or_else(|| "None".to_string(), |number| number.to_string())
}

impl Connector {
    /// A session is up: said in the journal, with how long the Host had none.
    fn opened(&self, session: u64, downtime_ms: u128) {
        let detail = json!({ "session": session, "downtime_ms": downtime_ms });
        eprintln!(
            "clarp-host: relay connected (session {session}, after {downtime_ms} ms) \
             relayConnectionOpened {detail}"
        );
    }

    /// A session was lost, or a dial failed: said in the journal with what is known of it,
    /// and kept for whoever asks how the relay stands.
    fn lost(&self, lost: &Lost, session: Option<(u64, f64)>, (requests, sockets): (usize, usize)) {
        let mut detail = lost.detail();
        let age = session.map(|(_, age)| (age * 10.0).round() / 10.0);
        detail.insert("session".into(), json!(session.map(|(number, _)| number)));
        detail.insert("session_age_s".into(), json!(age));
        detail.insert("streams_torn_down".into(), json!(requests + sockets));
        detail.insert("http_streams".into(), json!(requests));
        detail.insert("ws_streams".into(), json!(sockets));
        let detail = Value::Object(detail);
        let kind = lost.kind;
        match age {
            Some(age) => {
                let received = lost.received();
                let code = or_none(lost.closed.then(|| received.map_or(1006, |close| close.0)));
                let reason = received.map_or("", |close| close.1);
                let sent = or_none(lost.sent.as_ref().map(|close| close.0));
                let streams = requests + sockets;
                eprintln!(
                    "clarp-host: relay connection lost ({kind} code={code} reason='{reason}' \
                     sent={sent} age={age:.1}s streams={streams}) relayConnectionLost {detail}"
                );
            }
            None => {
                let more = match (lost.http_status, lost.errno) {
                    (Some(status), _) => format!(" http={status}"),
                    (None, Some(errno)) => format!(" errno={errno}"),
                    (None, None) => String::new(),
                };
                eprintln!(
                    "clarp-host: relay connect failed ({kind}{more}) relayConnectionLost {detail}"
                );
            }
        }
        *lock(&self.last_loss) = Some(detail);
    }
}

// ---- the socket ------------------------------------------------------------------------------

/// How the connector trusts the relay to be the relay: by the authorities the web is trusted
/// by, with nothing of this machine's own added and nothing left to a default.
pub(crate) fn trust_of_the_web() -> Option<tokio_tungstenite::Connector> {
    let mut roots = rustls::RootCertStore::empty();
    roots.extend(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let config = rustls::ClientConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .ok()?
        .with_root_certificates(roots)
        .with_no_client_auth();
    Some(tokio_tungstenite::Connector::Rustls(Arc::new(config)))
}

/// Enables OS-level TCP keepalive probes on the relay's underlying TCP stream.
fn enable_tcp_keepalive(stream: &tokio::net::TcpStream) {
    let _ = rustix::net::sockopt::set_socket_keepalive(stream, true);
    let _ = rustix::net::sockopt::set_tcp_keepidle(stream, TCP_KEEPALIVE_IDLE);
    let _ = rustix::net::sockopt::set_tcp_keepintvl(stream, TCP_KEEPALIVE_INTERVAL);
    let _ = rustix::net::sockopt::set_tcp_keepcnt(stream, TCP_KEEPALIVE_COUNT);
}

fn configure_socket_keepalive(socket: &Socket) {
    match socket.get_ref() {
        tokio_tungstenite::MaybeTlsStream::Plain(tcp) => enable_tcp_keepalive(tcp),
        tokio_tungstenite::MaybeTlsStream::Rustls(tls) => enable_tcp_keepalive(tls.get_ref().0),
        _ => {}
    }
}

/// Computes the actual reconnect delay from the rule's base wait, damping consecutive rapid
/// flaps and adding bounded positive jitter (`0..=REDIAL_JITTER_MAX`) so multiple connectors
/// do not redial in lockstep.
fn redial_delay(
    base_s: f64,
    session_age_s: Option<f64>,
    consecutive_flaps: u32,
    jitter_unit: f64,
) -> Duration {
    let damped = if session_age_s.is_some_and(|age| age < FLAP_AGE_S)
        && consecutive_flaps >= 2
        && base_s < rules::REDIAL_MIN_S
    {
        let shift = consecutive_flaps.saturating_sub(2).min(5);
        (rules::REDIAL_MIN_S * f64::from(1u32 << shift)).min(rules::REDIAL_MAX_S)
    } else {
        base_s
    };
    let factor = 1.0 + jitter_unit.clamp(0.0, 1.0) * REDIAL_JITTER_MAX;
    Duration::from_secs_f64((damped * factor).max(0.0))
}

/// Lightweight per-connector jitter sample in `[0.0, 1.0)` mixing wall-clock nanoseconds with
/// connector identity so concurrent `--relay-also` loops diverge without blocking.
fn jitter_unit(host_id: &str, attempt: u64) -> f64 {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.subsec_nanos());
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325 ^ u64::from(nanos) ^ attempt.wrapping_mul(0x9e37);
    for byte in host_id.as_bytes() {
        hash ^= u64::from(*byte);
        hash = hash.wrapping_mul(0x0100_0000_01b3);
    }
    f64::from(u16::try_from(hash & 0xffff).unwrap_or(0)) / 65536.0
}

/// Starts the connector, where the Host uses a relay: it dials, serves what comes down the
/// socket by the Host's own router, and dials again by itself whenever the socket is lost.
pub fn run(app: &App, router: Router) {
    let primary = &app.connector;
    run_connector(app, router.clone(), primary.clone(), true);
    for extra in &primary.also {
        run_connector(app, router.clone(), extra.clone(), false);
    }
}

fn run_connector(app: &App, router: Router, connector: Arc<Connector>, primary: bool) {
    let Some(settings) = connector.used().cloned() else {
        if let Some(why) = &connector.invalid {
            eprintln!("clarp-host: the relay is turned on and not used: {why}");
        }
        return;
    };
    let Some(trust) = trust_of_the_web() else {
        eprintln!("clarp-host: the relay is not used: TLS cannot be set up");
        return;
    };
    // The key travels in the `Authorization: Bearer <key>` header (never in the URL or logs).
    let address = if connector.stand_in.is_empty() {
        settings.connect_url()
    } else {
        settings.connect_url_at(&connector.stand_in)
    };
    let Ok(authorization) = settings
        .connect_authorization()
        .parse::<tokio_tungstenite::tungstenite::http::HeaderValue>()
    else {
        eprintln!("clarp-host: the relay is not used: authorization header could not be built");
        return;
    };
    // A request that came down the socket is handed to the Host as one for its own door.
    let capture = app.capture.clone();
    let clock = app.clock.clone();
    let local = format!("127.0.0.1:{}", app.config.listen.port());
    eprintln!(
        "clarp-host: the relay is {} and this Host is {} there",
        settings.url, settings.host_id
    );
    tokio::spawn(async move {
        let mut waited: Option<f64> = None;
        let mut without_since = Instant::now();
        let mut session = 0u64;
        let mut attempt = 0u64;
        let mut consecutive_flaps = 0u32;
        loop {
            attempt = attempt.wrapping_add(1);
            connector.is("connecting");
            let limits = WebSocketConfig::default()
                .max_message_size(Some(rules::MESSAGE_MOST))
                .max_frame_size(Some(rules::MESSAGE_MOST));
            let Ok(mut request) = address.as_str().into_client_request() else {
                eprintln!("clarp-host: the relay is not used: dial request could not be built");
                return;
            };
            request.headers_mut().insert(
                tokio_tungstenite::tungstenite::http::header::AUTHORIZATION,
                authorization.clone(),
            );
            let dial = tokio_tungstenite::connect_async_tls_with_config(
                request,
                Some(limits),
                true,
                Some(trust.clone()),
            );
            let within = Duration::from_secs(rules::DIAL_WITHIN_S);
            let (lost, up, torn) = match tokio::time::timeout(within, dial).await {
                Ok(Ok((socket, _))) => {
                    configure_socket_keepalive(&socket);
                    session += 1;
                    let up_since = Instant::now();
                    connector.is("connected");
                    if primary {
                        capture.relay_connected(clock.now_ms(), session);
                    }
                    connector.opened(session, (up_since - without_since).as_millis());
                    let (lost, torn) = serve(&router, socket, &local).await;
                    let age = up_since.elapsed().as_secs_f64();
                    (lost, Some((session, age)), torn)
                }
                Ok(Err(error)) => (Lost::dial(&error), None, (0, 0)),
                Err(_) => (Lost::of_kind("TimeoutError"), None, (0, 0)),
            };
            if primary {
                capture.relay_lost(clock.now_ms(), up.is_some(), torn);
            }
            without_since = Instant::now();
            connector.lost(&lost, up, torn);
            let session_age_s = up.map(|(_, age)| age);
            match session_age_s {
                Some(age) if age < FLAP_AGE_S => {
                    consecutive_flaps = consecutive_flaps.saturating_add(1);
                }
                Some(_) => consecutive_flaps = 0,
                None => {}
            }
            let wait = rules::redial_after(waited, up.is_some(), lost.received());
            waited = Some(wait);
            let delay = redial_delay(
                wait,
                session_age_s,
                consecutive_flaps,
                jitter_unit(&settings.host_id, attempt),
            );
            connector.is("reconnecting");
            tokio::time::sleep(delay).await;
        }
    });
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests;
