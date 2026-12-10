use serde_json::json;

use crate::{
    BADGE_COALESCE_MS, BADGE_SPACING_MS, BADGE_SYNC_COLLAPSE_ID, BADGE_WINDOW_MS, BadgeWakePolicy,
    Counted, DeliveryClass, Order, PushPriority, PushType, Rang, Read, Reads, RingAlerts,
    bound_answered_loc_key, classify_apns_status, decision_still_waits, display_name,
    failed_extra_fields, frame_meta, is_live_ring_eligible_row, preview_for_agent,
    retry_backoff_ms, token_preview, validate_device_token,
};

#[test]
fn order_is_monotonic_under_clock_rollback_and_stamps_wire_fields() {
    let mut clock = Order::INITIAL;
    let first = clock.advance(1_000);
    let second = clock.advance(999);
    assert_eq!(first, Order::new(1_000, 1));
    assert_eq!(second, Order::new(1_000, 2));
    assert!(second > first);

    let mut boundary = json!({});
    first.stamp_boundary("epoch-a", &mut boundary);
    assert_eq!(boundary["order_epoch"], "epoch-a");
    assert_eq!(boundary["read_through_ms"], 1_000);
    assert_eq!(boundary["read_through_seq"], 1);

    let mut event = json!({});
    second.stamp_event("epoch-a", &mut event);
    assert_eq!(event["event_at_ms"], 1_000);
    assert_eq!(event["event_seq"], 2);

    // Zero seq stamps nothing.
    let mut empty = json!({});
    Order::default().stamp_event("epoch-a", &mut empty);
    assert_eq!(empty, json!({}));
}

#[test]
fn reads_dedup_tracks_session_boundaries_and_one_shot_decisions_separately() {
    let mut reads = Reads::default();
    let r1 = Read {
        order: Order::new(1_000, 1),
        session: "alpha".into(),
        decision_id: String::new(),
    };
    let r2 = Read {
        order: Order::new(2_000, 2),
        session: "alpha".into(),
        decision_id: String::new(),
    };
    assert!(reads.due(&r1));
    assert!(!reads.due(&r1));
    assert!(reads.opened_since("alpha", Order::new(1_000, 1)));
    assert!(!reads.opened_since("alpha", Order::new(1_500, 2)));
    assert!(reads.due(&r2));
    assert!(!reads.due(&r1));

    let d1 = Read {
        order: Order::new(3_000, 3),
        session: "beta".into(),
        decision_id: "dec-1".into(),
    };
    assert!(reads.due(&d1));
    assert!(!reads.due(&d1));
    assert!(!reads.opened_since("beta", Order::new(0, 1)));
}

#[test]
fn ring_alerts_follow_initial_ring_permission_across_lifecycle_changes() {
    let mut alerts = RingAlerts::default();
    assert!(alerts.pushed("ring", "r1", true));
    assert!(alerts.pushed("missed", "r1", false));
    assert!(!alerts.pushed("ring", "r2", false));
    assert!(!alerts.pushed("cancelled", "r2", true));
    // Unseen ring from before restart passes through.
    assert!(alerts.pushed("answered", "r0", false));
}

#[test]
fn decision_still_waits_validates_status_revision_and_expiry() {
    assert!(decision_still_waits("pending", 1, None, 1, 2_000));
    assert!(decision_still_waits("pending", 1, Some(2_001), 1, 2_000));
    assert!(!decision_still_waits("pending", 1, Some(2_000), 1, 2_000));
    assert!(!decision_still_waits("pending", 2, None, 1, 2_000));
    assert!(!decision_still_waits("resolved", 1, None, 1, 2_000));
}

#[test]
fn badge_wake_policy_coalesces_spaces_and_enforces_hourly_budget() {
    let mut policy = BadgeWakePolicy::default();
    let d1 = policy.next_due_ms(10_000);
    assert_eq!(d1, 10_000 + BADGE_COALESCE_MS);
    policy.record_sent(d1);

    // Second wake enforces 60s spacing.
    let d2 = policy.next_due_ms(d1 + 1_000);
    assert_eq!(d2, d1 + BADGE_SPACING_MS);
    policy.record_sent(d2);

    let d3 = policy.next_due_ms(d2 + 1_000);
    assert_eq!(d3, d2 + BADGE_SPACING_MS);
    policy.record_sent(d3);
    assert_eq!(policy.recent_count(), 3);

    // Fourth wake within the hour waits until first wake ages out of the 1-hour window.
    let d4 = policy.next_due_ms(d3 + 1_000);
    assert_eq!(d4, d1 + BADGE_WINDOW_MS);
}

#[test]
fn counted_and_rang_merge_and_serialize_wire_shapes() {
    let mut c = Counted {
        enabled: true,
        sent: 1,
        failed: 0,
        disabled: 0,
    };
    c.merge(Counted {
        enabled: false,
        sent: 2,
        failed: 1,
        disabled: 1,
    });
    assert_eq!(
        c.told(),
        json!({"enabled": true, "sent": 3, "failed": 1, "disabled": 1})
    );

    let rang = Rang {
        calls: Some(json!({"sent": 1})),
        alert: Some(c),
    };
    let wire = rang.told();
    assert_eq!(wire["voip"]["sent"], 1);
    assert_eq!(wire["sent"], 3);
    assert_eq!(wire["disabled"], 1);
}

#[test]
fn framing_meta_bound_previews_and_failed_extra_fields() {
    let bg = frame_meta(true, BADGE_SYNC_COLLAPSE_ID.into());
    assert_eq!(bg.push_type, PushType::Background);
    assert_eq!(bg.priority, PushPriority::Background);
    assert_eq!(bg.push_type.as_str(), "background");
    assert_eq!(bg.priority.as_str(), "5");

    let alert = frame_meta(false, "turn-1".into());
    assert_eq!(alert.push_type.as_str(), "alert");
    assert_eq!(alert.priority.as_str(), "10");

    assert_eq!(display_name("", "sess-1"), "sess-1");
    assert_eq!(display_name("Ada", "sess-1"), "Ada");
    assert_eq!(preview_for_agent(true, "Ada", "sess-1", "secret"), "Ada answered");
    assert_eq!(preview_for_agent(false, "Ada", "sess-1", "hello"), "hello");
    assert_eq!(
        bound_answered_loc_key(true, "Ada", "sess-1"),
        Some(("notify.body.answered", "Ada".into()))
    );

    let extra = failed_extra_fields(&json!({
        "error_kind": "auth",
        "turn_id": "t-9",
        "ignored_secret": "do-not-leak"
    }));
    assert_eq!(extra.get("error_kind"), Some(&json!("auth")));
    assert_eq!(extra.get("turn_id"), Some(&json!("t-9")));
    assert!(!extra.contains_key("ignored_secret"));
}

#[test]
fn device_token_validation_live_ring_eligibility_and_apns_retry_policy() {
    let valid_apns = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";
    assert!(validate_device_token("apns", valid_apns).is_ok());
    assert!(validate_device_token("apns", "not-hex-token-0123456789abcdef012345").is_err());
    assert!(validate_device_token("apns", "abcd").is_err());

    assert!(validate_device_token("fcm", "fcm_token_abc123456789").is_ok());
    assert!(validate_device_token("fcm", "short").is_err());
    assert!(validate_device_token("fcm", "has space in token 12345").is_err());
    assert!(validate_device_token("unknown", valid_apns).is_err());
    assert_eq!(token_preview(valid_apns), "0123456789ab");

    assert!(is_live_ring_eligible_row(
        "fcm",
        "android",
        "device_1",
        true,
        &[],
        r#"["agent_live_v1"]"#
    ));
    assert!(!is_live_ring_eligible_row(
        "fcm",
        "android",
        "device_1",
        true,
        &["device_1".into()],
        r#"["agent_live_v1"]"#
    ));

    assert_eq!(classify_apns_status(200, ""), DeliveryClass::Delivered);
    assert_eq!(classify_apns_status(410, ""), DeliveryClass::DeadToken);
    assert_eq!(
        classify_apns_status(400, "BadDeviceToken"),
        DeliveryClass::DeadToken
    );
    assert_eq!(classify_apns_status(429, "TooManyRequests"), DeliveryClass::Retryable);
    assert_eq!(classify_apns_status(503, "ServiceUnavailable"), DeliveryClass::Retryable);
    assert_eq!(classify_apns_status(400, "PayloadTooLarge"), DeliveryClass::PermanentRefusal);

    assert_eq!(retry_backoff_ms(0), 1_000);
    assert_eq!(retry_backoff_ms(3), 8_000);
    assert_eq!(retry_backoff_ms(10), 32_000);
}
