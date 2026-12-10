//! Pure relay connector domain: capability/route schemas, registration & auth/relay config
//! validation, reconnect flap-damping & jitter policies, loss telemetry framing, and wire types.
//!
//! Carries zero `clarp-host`, `axum`, or `tokio` dependencies so connector rules compile and
//! test in isolation.

pub mod config;
pub mod status;

pub use config::{
    DUPLICATE_HOST_ID_ERROR, FLAP_AGE_S, MAX_CLOSE_REASON_CHARS, REDIAL_JITTER_MAX,
    RELAY_AUTH_REQUIRED_ERROR, RELAY_NETWORK_ROUTE, TCP_KEEPALIVE_COUNT, TCP_KEEPALIVE_IDLE_S,
    TCP_KEEPALIVE_INTERVAL_S, WAITING_MOST, encode_ws_frame_payload, extract_close_reason,
    is_empty_body_mutation, jitter_unit_from_nanos, latin1_header_bytes, latin1_header_text,
    next_consecutive_flaps, redial_delay_secs, validate_relay_auth_requirement,
    validate_unique_host_id,
};
pub use status::{
    ConnectorCapabilities, ConnectorState, IoFailureKind, Lost, build_connection_status_wire,
    build_opened_telemetry, compose_relay_status_wire, or_none,
};

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests;
