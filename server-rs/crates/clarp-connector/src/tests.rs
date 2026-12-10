use std::collections::HashSet;

use serde_json::json;

use crate::*;

#[test]
fn auth_and_duplicate_host_id_validation_rules() {
    assert!(validate_relay_auth_requirement(true).is_ok());
    assert_eq!(
        validate_relay_auth_requirement(false).unwrap_err(),
        RELAY_AUTH_REQUIRED_ERROR
    );

    let mut seen = HashSet::new();
    assert!(validate_unique_host_id(&mut seen, "host-alpha").is_ok());
    assert!(validate_unique_host_id(&mut seen, "host-beta").is_ok());
    assert_eq!(
        validate_unique_host_id(&mut seen, "host-alpha").unwrap_err(),
        DUPLICATE_HOST_ID_ERROR
    );
}

#[test]
fn redial_delay_damps_consecutive_flaps_with_bounded_jitter() {
    const REDIAL_FAST_S: f64 = 0.3;
    const REDIAL_MIN_S: f64 = 1.0;
    const REDIAL_MAX_S: f64 = 30.0;
    const REDIAL_REPLACED_S: f64 = 5.0;

    let fast_lo = redial_delay_secs(REDIAL_FAST_S, REDIAL_MIN_S, REDIAL_MAX_S, Some(1.0), 1, 0.0);
    let fast_hi = redial_delay_secs(REDIAL_FAST_S, REDIAL_MIN_S, REDIAL_MAX_S, Some(1.0), 1, 1.0);
    assert!((fast_lo - 0.3).abs() < 1e-6);
    assert!((fast_hi - 0.3 * 1.15).abs() < 1e-6);

    let flap2 = redial_delay_secs(REDIAL_FAST_S, REDIAL_MIN_S, REDIAL_MAX_S, Some(1.0), 2, 0.0);
    let flap3 = redial_delay_secs(REDIAL_FAST_S, REDIAL_MIN_S, REDIAL_MAX_S, Some(1.0), 3, 0.0);
    let flap9 = redial_delay_secs(REDIAL_FAST_S, REDIAL_MIN_S, REDIAL_MAX_S, Some(1.0), 9, 0.0);
    assert!((flap2 - 1.0).abs() < 1e-6);
    assert!((flap3 - 2.0).abs() < 1e-6);
    assert!((flap9 - REDIAL_MAX_S).abs() < 1e-6);

    let healthy = redial_delay_secs(REDIAL_FAST_S, REDIAL_MIN_S, REDIAL_MAX_S, Some(30.0), 0, 0.0);
    assert!((healthy - 0.3).abs() < 1e-6);

    let replaced =
        redial_delay_secs(REDIAL_REPLACED_S, REDIAL_MIN_S, REDIAL_MAX_S, Some(1.0), 4, 1.0);
    assert!((replaced - 5.75).abs() < 1e-6);

    assert_eq!(next_consecutive_flaps(Some(2.0), 0), 1);
    assert_eq!(next_consecutive_flaps(Some(10.0), 4), 0);
    assert_eq!(next_consecutive_flaps(None, 3), 3);

    let j1 = jitter_unit_from_nanos("host-a", 1, 12345);
    let j2 = jitter_unit_from_nanos("host-b", 1, 12345);
    assert!((0.0..1.0).contains(&j1));
    assert!((0.0..1.0).contains(&j2));
    assert_ne!(j1, j2);
}

#[test]
fn lost_telemetry_preserves_wire_fields_without_leaking_secrets() {
    let dropped = Lost::closed(None, None);
    assert_eq!(
        serde_json::Value::Object(dropped.detail()),
        json!({
            "error_type": "ConnectionClosedError", "code": 1006, "reason": "",
            "rcvd_code": null, "rcvd_reason": null, "sent_code": null, "sent_reason": null,
            "rcvd_then_sent": null,
        })
    );

    let replaced = Lost::closed(Some((1012, "replaced".into())), None);
    assert_eq!(replaced.kind, "ConnectionClosedError");
    assert_eq!(replaced.received(), Some((1012, "replaced")));
    assert_eq!(replaced.detail()["rcvd_then_sent"], json!(true));
    assert_eq!(replaced.detail()["sent_code"], json!(1012));

    let clean = Lost::closed(Some((1000, "done".into())), None);
    assert_eq!(clean.kind, "ConnectionClosedOK");

    let http_err = Lost::from_http_status(503);
    assert_eq!(http_err.detail()["error_type"], "InvalidStatus");
    assert_eq!(http_err.detail()["http_status"], 503);

    let io_err = Lost::from_io_error(IoFailureKind::ConnectionRefused, Some(111));
    assert_eq!(
        serde_json::Value::Object(io_err.detail()),
        json!({"error_type": "ConnectionRefusedError", "errno": 111})
    );

    let ssl_err = Lost::from_io_error(IoFailureKind::InvalidData, None);
    assert_eq!(ssl_err.kind, "SSLError");

    let (payload, age) = clean.loss_payload(Some((3, 12.34)), (2, 1));
    assert_eq!(age, Some(12.3));
    assert_eq!(payload["session"], 3);
    assert_eq!(payload["streams_torn_down"], 3);
    assert_eq!(payload["http_streams"], 2);
    assert_eq!(payload["ws_streams"], 1);
    assert_eq!(or_none(None), "None");
    assert_eq!(or_none(Some(1000)), "1000");
}

#[test]
fn relay_status_wire_handles_disabled_invalid_active_and_multi_identity() {
    let disabled = build_connection_status_wire(false, false, None, None, None, "starting", None);
    assert_eq!(disabled, json!({"enabled": false, "state": "disabled"}));

    let invalid = build_connection_status_wire(
        true,
        true,
        Some("host-1"),
        None,
        Some(RELAY_AUTH_REQUIRED_ERROR),
        "starting",
        None,
    );
    assert_eq!(
        invalid,
        json!({
            "configured": true,
            "enabled": true,
            "state": "invalid",
            "error": RELAY_AUTH_REQUIRED_ERROR,
            "host_id": "host-1",
        })
    );

    let base = json!({
        "configured": true,
        "url": "https://relay.example",
        "host_id": "host-primary",
        "pairing_url": "https://relay.example/h/host-primary",
    });
    let primary = build_connection_status_wire(
        true,
        true,
        Some("host-primary"),
        Some(base),
        None,
        ConnectorState::Connected.as_str(),
        None,
    );
    assert_eq!(primary["state"], "connected");
    assert_eq!(primary["enabled"], true);

    let extra = build_connection_status_wire(
        true,
        true,
        Some("host-extra"),
        Some(json!({"configured": true, "host_id": "host-extra"})),
        None,
        ConnectorState::Reconnecting.as_str(),
        None,
    );
    let combined = compose_relay_status_wire(primary, vec![extra]);
    assert_eq!(combined["connections"].as_array().unwrap().len(), 2);
    assert_eq!(combined["connections"][1]["host_id"], "host-extra");
}

#[test]
fn framing_and_header_codec_helpers() {
    assert_eq!(encode_ws_frame_payload(true, b"hi"), b"\x01hi");
    assert_eq!(encode_ws_frame_payload(false, &[9, 8]), vec![0, 9, 8]);
    assert!(is_empty_body_mutation("POST", 0));
    assert!(is_empty_body_mutation("PUT", 0));
    assert!(is_empty_body_mutation("PATCH", 0));
    assert!(!is_empty_body_mutation("GET", 0));
    assert!(!is_empty_body_mutation("POST", 5));

    let raw = [b'a', 0xe9, b'z'];
    let text = latin1_header_text(&raw);
    assert_eq!(latin1_header_bytes(&text).as_deref(), Some(&raw[..]));
    assert_eq!(latin1_header_bytes("ok\u{2603}"), None);

    let long_reason = "r".repeat(200);
    assert_eq!(extract_close_reason(&long_reason).len(), MAX_CLOSE_REASON_CHARS);
}

#[test]
fn capability_and_opened_telemetry_schemas() {
    let caps = ConnectorCapabilities::default();
    assert_eq!(caps.status_route, "/network/relay");
    assert!(caps.supports_http_multiplexing);
    assert!(caps.supports_ws_multiplexing);
    assert!(caps.supports_multi_identity_takeover);

    let opened = build_opened_telemetry(7, 450);
    assert_eq!(opened, json!({"session": 7, "downtime_ms": 450}));
}
