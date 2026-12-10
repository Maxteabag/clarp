//! Relay connector status schemas, state machine labels, and safe loss telemetry.

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};

use crate::config::RELAY_NETWORK_ROUTE;

/// Lifecycle state reported under `state` in `GET /network/relay`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ConnectorState {
    Disabled,
    Invalid,
    Starting,
    Connecting,
    Connected,
    Reconnecting,
}

impl ConnectorState {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Disabled => "disabled",
            Self::Invalid => "invalid",
            Self::Starting => "starting",
            Self::Connecting => "connecting",
            Self::Connected => "connected",
            Self::Reconnecting => "reconnecting",
        }
    }
}

/// Static capability/route schema descriptor for the relay connector surface.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ConnectorCapabilities {
    pub status_route: &'static str,
    pub supports_http_multiplexing: bool,
    pub supports_ws_multiplexing: bool,
    pub supports_multi_identity_takeover: bool,
}

impl Default for ConnectorCapabilities {
    fn default() -> Self {
        Self {
            status_route: RELAY_NETWORK_ROUTE,
            supports_http_multiplexing: true,
            supports_ws_multiplexing: true,
            supports_multi_identity_takeover: true,
        }
    }
}

/// Normalized I/O error classification for safe relay dial telemetry (never containing secrets).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IoFailureKind {
    ConnectionRefused,
    ConnectionReset,
    ConnectionAborted,
    TimedOut,
    InvalidData,
    UnexpectedEof,
    Other,
}

/// Safe, secret-free telemetry describing why a relay session ended or a dial failed.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Lost {
    pub kind: &'static str,
    pub closed: bool,
    pub received: Option<(u16, String)>,
    pub sent: Option<(u16, String)>,
    pub http_status: Option<u16>,
    pub errno: Option<i32>,
}

impl Lost {
    /// A connected socket ended (clean close 1000/1001 vs error close).
    pub fn closed(received: Option<(u16, String)>, sent: Option<(u16, String)>) -> Self {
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

    pub fn of_kind(kind: &'static str) -> Self {
        Self {
            kind,
            ..Self::default()
        }
    }

    pub fn from_http_status(status: u16) -> Self {
        Self {
            http_status: Some(status),
            ..Self::of_kind("InvalidStatus")
        }
    }

    pub fn from_io_error(kind: IoFailureKind, raw_os_error: Option<i32>) -> Self {
        let error_type = match (kind, raw_os_error) {
            (IoFailureKind::ConnectionRefused, _) => "ConnectionRefusedError",
            (IoFailureKind::ConnectionReset, _) => "ConnectionResetError",
            (IoFailureKind::ConnectionAborted, _) => "ConnectionAbortedError",
            (IoFailureKind::TimedOut, _) => "TimeoutError",
            (IoFailureKind::InvalidData | IoFailureKind::UnexpectedEof, None) => "SSLError",
            (_, None) => "gaierror",
            _ => "OSError",
        };
        Self {
            errno: raw_os_error,
            ..Self::of_kind(error_type)
        }
    }

    /// Borrowed peer close `(code, reason)` tuple for reconnect rules.
    pub fn received(&self) -> Option<(u16, &str)> {
        self.received
            .as_ref()
            .map(|(code, reason)| (*code, reason.as_str()))
    }

    /// Base telemetry JSON object fields.
    pub fn detail(&self) -> Map<String, Value> {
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

    /// Complete `relayConnectionLost` JSON telemetry payload with session age and torn streams.
    pub fn loss_payload(
        &self,
        session: Option<(u64, f64)>,
        (requests, sockets): (usize, usize),
    ) -> (Value, Option<f64>) {
        let mut detail = self.detail();
        let age = session.map(|(_, age)| (age * 10.0).round() / 10.0);
        detail.insert("session".into(), json!(session.map(|(number, _)| number)));
        detail.insert("session_age_s".into(), json!(age));
        detail.insert("streams_torn_down".into(), json!(requests + sockets));
        detail.insert("http_streams".into(), json!(requests));
        detail.insert("ws_streams".into(), json!(sockets));
        (Value::Object(detail), age)
    }
}

/// Formats an optional WebSocket close code as decimal or `"None"` for journal output.
pub fn or_none(number: Option<u16>) -> String {
    number.map_or_else(|| "None".to_string(), |number| number.to_string())
}

/// Builds the `relayConnectionOpened` telemetry JSON object.
pub fn build_opened_telemetry(session: u64, downtime_ms: u128) -> Value {
    json!({ "session": session, "downtime_ms": downtime_ms })
}

/// Builds a single relay connection's status JSON payload for `GET /network/relay`.
pub fn build_connection_status_wire(
    enabled: bool,
    configured: bool,
    host_id: Option<&str>,
    base_settings_status: Option<Value>,
    invalid: Option<&str>,
    state: &str,
    last_loss: Option<Value>,
) -> Value {
    if !enabled {
        return json!({ "enabled": false, "state": ConnectorState::Disabled.as_str() });
    }
    let Some(mut status) = base_settings_status.filter(|_| invalid.is_none()) else {
        let mut status = json!({
            "configured": configured,
            "enabled": true,
            "state": ConnectorState::Invalid.as_str(),
            "error": invalid,
        });
        if let Some(host_id) = host_id {
            status["host_id"] = json!(host_id);
        }
        return status;
    };
    status["enabled"] = json!(true);
    status["state"] = json!(state);
    if let Some(loss) = last_loss {
        status["last_loss"] = loss;
    }
    status
}

/// Composes the top-level `GET /network/relay` JSON object from the primary connection status
/// and any `--relay-also` connection statuses.
pub fn compose_relay_status_wire(mut primary: Value, extras: Vec<Value>) -> Value {
    if !extras.is_empty() {
        let mut connections = Vec::with_capacity(1 + extras.len());
        connections.push(primary.clone());
        connections.extend(extras);
        primary["connections"] = Value::Array(connections);
    }
    primary
}
