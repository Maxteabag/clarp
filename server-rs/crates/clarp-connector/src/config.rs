//! Relay registration/auth config rules, redial flap-damping & jitter, and stream framing helpers.

use std::collections::HashSet;

/// HTTP status route exposing the relay connector's status.
pub const RELAY_NETWORK_ROUTE: &str = "/network/relay";
/// OS-level TCP keepalive idle threshold (seconds).
pub const TCP_KEEPALIVE_IDLE_S: u64 = 20;
/// OS-level TCP keepalive probe interval (seconds).
pub const TCP_KEEPALIVE_INTERVAL_S: u64 = 10;
/// OS-level TCP keepalive probe retry count.
pub const TCP_KEEPALIVE_COUNT: u32 = 3;
/// A connected session shorter than this counts as a rapid flap.
pub const FLAP_AGE_S: f64 = 5.0;
/// Maximum positive jitter fraction added to reconnect delays (15%).
pub const REDIAL_JITTER_MAX: f64 = 0.15;
/// Maximum queued outbound frames waiting for the relay WebSocket sink.
pub const WAITING_MOST: usize = 64;
/// Maximum number of characters retained from a peer WebSocket close reason.
pub const MAX_CLOSE_REASON_CHARS: usize = 120;

/// Error message when relay networking is enabled on an unauthenticated Host.
pub const RELAY_AUTH_REQUIRED_ERROR: &str = "relay networking requires authentication";
/// Error message when a `--relay-also` config reuses an already registered relay Host ID.
pub const DUPLICATE_HOST_ID_ERROR: &str = "duplicate relay Host ID";

/// Refuses relay networking when the Host has no authentication token configured.
pub fn validate_relay_auth_requirement(has_auth_token: bool) -> Result<(), &'static str> {
    if has_auth_token {
        Ok(())
    } else {
        Err(RELAY_AUTH_REQUIRED_ERROR)
    }
}

/// Inserts `host_id` into `seen`, returning [`DUPLICATE_HOST_ID_ERROR`] if already present.
pub fn validate_unique_host_id(
    seen: &mut HashSet<String>,
    host_id: &str,
) -> Result<(), &'static str> {
    if seen.insert(host_id.to_string()) {
        Ok(())
    } else {
        Err(DUPLICATE_HOST_ID_ERROR)
    }
}

/// Updates the consecutive rapid-flap counter after a session ends or a dial fails.
pub fn next_consecutive_flaps(session_age_s: Option<f64>, consecutive_flaps: u32) -> u32 {
    match session_age_s {
        Some(age) if age < FLAP_AGE_S => consecutive_flaps.saturating_add(1),
        Some(_) => 0,
        None => consecutive_flaps,
    }
}

/// Computes reconnect delay in seconds from `base_s`, damping consecutive rapid flaps
/// exponentially between `redial_min_s` and `redial_max_s` and adding bounded positive jitter
/// (`0..=REDIAL_JITTER_MAX`).
pub fn redial_delay_secs(
    base_s: f64,
    redial_min_s: f64,
    redial_max_s: f64,
    session_age_s: Option<f64>,
    consecutive_flaps: u32,
    jitter_unit: f64,
) -> f64 {
    let damped = if session_age_s.is_some_and(|age| age < FLAP_AGE_S)
        && consecutive_flaps >= 2
        && base_s < redial_min_s
    {
        let shift = consecutive_flaps.saturating_sub(2).min(5);
        (redial_min_s * f64::from(1u32 << shift)).min(redial_max_s)
    } else {
        base_s
    };
    let factor = 1.0 + jitter_unit.clamp(0.0, 1.0) * REDIAL_JITTER_MAX;
    (damped * factor).max(0.0)
}

/// Deterministic per-connector jitter sample in `[0.0, 1.0)` mixing clock nanoseconds,
/// connector `host_id`, and `attempt` count so concurrent connectors diverge.
pub fn jitter_unit_from_nanos(host_id: &str, attempt: u64, subsec_nanos: u32) -> f64 {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325 ^ u64::from(subsec_nanos) ^ attempt.wrapping_mul(0x9e37);
    for byte in host_id.as_bytes() {
        hash ^= u64::from(*byte);
        hash = hash.wrapping_mul(0x0100_0000_01b3);
    }
    f64::from((hash & 0xffff) as u16) / 65536.0
}

/// Truncates a peer WebSocket close reason to [`MAX_CLOSE_REASON_CHARS`] Unicode scalar values.
pub fn extract_close_reason(raw: &str) -> String {
    raw.chars().take(MAX_CLOSE_REASON_CHARS).collect()
}

/// Encodes an outbound WebSocket payload with its leading 1-byte kind tag (`1` for text,
/// `0` for binary).
pub fn encode_ws_frame_payload(is_text: bool, payload: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(1 + payload.len());
    out.push(if is_text { 1u8 } else { 0u8 });
    out.extend_from_slice(payload);
    out
}

/// Returns `true` when an empty body on `POST`, `PUT`, or `PATCH` should carry `Content-Length: 0`.
pub fn is_empty_body_mutation(method: &str, body_len: usize) -> bool {
    body_len == 0 && matches!(method, "POST" | "PUT" | "PATCH")
}

/// Encodes raw header bytes as Latin-1 text (each byte mapped 1:1 to a Unicode code point).
pub fn latin1_header_text(bytes: &[u8]) -> String {
    bytes.iter().map(|byte| char::from(*byte)).collect()
}

/// Decodes a Latin-1 header string back to raw bytes, returning `None` if any character exceeds `0xFF`.
pub fn latin1_header_bytes(text: &str) -> Option<Vec<u8>> {
    text.chars()
        .map(|sign| u8::try_from(u32::from(sign)).ok())
        .collect()
}
