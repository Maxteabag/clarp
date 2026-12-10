use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

use serde_json::json;

use crate::{
    HeldLimits, LOOKED_EVERY, LoginAccount, LoginProof, Looked, POOL_NOT_KNOWN, POOL_TAKES_IT,
    READ_ASKED_EVERY_MS, ReadBackoff, SeatFailover, VERIFICATION_MS, VerdictPair,
    VerificationCache, claude_oauth_marker, completed_at, earliest_reset_wake,
    extract_chatgpt_tokens, next_look_delay, normalize_used_up, parse_rollout_record, pool_cancels,
    pool_judgment_expiry, round_to_minute, should_wake_sooner, shown_reset_for_pool,
    shown_signature, taken,
};

fn parse_ms(text: &str) -> Option<i64> {
    text.parse::<i64>().ok()
}

fn fmt_ms(ms: i64) -> String {
    format!("ts:{ms}")
}

#[test]
fn read_backoff_doubles_and_caps_at_sixteen_minutes_and_resets_on_fresh() {
    let mut backoff = ReadBackoff::default();
    assert_eq!(backoff.interval_ms(), READ_ASKED_EVERY_MS);
    assert!(backoff.may_read(100_000));
    assert!(!backoff.may_read(159_999));
    assert!(backoff.may_read(160_000));

    backoff.record_result(false);
    assert_eq!(backoff.interval_ms(), READ_ASKED_EVERY_MS * 2);
    assert!(!backoff.may_read(279_999));
    assert!(backoff.may_read(280_000));

    for _ in 0..10 {
        backoff.record_result(false);
    }
    assert_eq!(backoff.interval_ms(), READ_ASKED_EVERY_MS * 16);

    backoff.record_result(true);
    assert_eq!(backoff.interval_ms(), READ_ASKED_EVERY_MS);
}

#[test]
fn next_look_delay_picks_earliest_future_wake_with_one_second_grace_and_clamps() {
    assert_eq!(next_look_delay(None, None, 1_000), LOOKED_EVERY);
    // Past wakes are ignored
    assert_eq!(next_look_delay(Some(500), Some(1_000), 1_000), LOOKED_EVERY);
    // Soonest future wake wins with +1000ms grace
    assert_eq!(
        next_look_delay(Some(50_000), Some(20_000), 10_000),
        Duration::from_millis(11_000)
    );
    // Far future wake clamps to LOOKED_EVERY (300s)
    assert_eq!(
        next_look_delay(Some(1_000_000), None, 10_000),
        LOOKED_EVERY
    );
}

#[test]
fn should_wake_sooner_detects_earlier_or_expired_wakes() {
    assert!(should_wake_sooner(None, Some(5_000), 1_000));
    assert!(!should_wake_sooner(None, Some(1_000), 1_000));
    assert!(should_wake_sooner(Some(10_000), Some(5_000), 1_000));
    assert!(!should_wake_sooner(Some(5_000), Some(10_000), 1_000));
    assert!(should_wake_sooner(Some(500), Some(10_000), 1_000));
}

#[test]
fn pool_cancels_respects_spare_unknown_and_spent_rules() {
    let mut map = BTreeMap::new();
    map.insert(
        "codex".to_string(),
        vec![VerdictPair {
            near: SeatFailover::Spare,
            used_up: SeatFailover::Spare,
        }],
    );
    assert_eq!(pool_cancels(&map, "codex", false), Some(POOL_TAKES_IT));
    assert_eq!(pool_cancels(&map, "codex", true), Some(POOL_TAKES_IT));

    map.insert(
        "claude".to_string(),
        vec![VerdictPair {
            near: SeatFailover::Unknown,
            used_up: SeatFailover::Unknown,
        }],
    );
    // Near warning is suppressed on Unknown, spent limit is NOT suppressed on Unknown.
    assert_eq!(pool_cancels(&map, "claude", false), Some(POOL_NOT_KNOWN));
    assert_eq!(pool_cancels(&map, "claude", true), None);

    // Unlisted provider is never cancelled.
    assert_eq!(pool_cancels(&map, "agy", false), None);
}

#[test]
fn held_limits_keeps_hard_over_warning_and_releases_or_drops_on_seat_switch() {
    let mut held = HeldLimits::default();
    let hard = json!({"type": "provider-limit", "kind": "hard_limit", "resets_at": "50000"});
    let warn = json!({"type": "provider-limit", "kind": "warning", "resets_at": "50000"});

    held.record_outcome("codex", "hard_limit", hard.clone(), Some("s1".into()), false);
    assert!(held.contains("codex"));
    // A warning must not overwrite an existing held hard limit.
    held.record_outcome("codex", "warning", warn, Some("s1".into()), false);

    // While Spare, not released.
    assert!(
        held.take_ready(
            "codex",
            &Some("s1".into()),
            SeatFailover::Spare,
            SeatFailover::Spare,
            10_000,
            parse_ms,
        )
        .is_none()
    );
    assert!(held.contains("codex"));

    // Once failover is None on the same seat before reset, hard limit releases.
    let (released, is_warning) = held
        .take_ready(
            "codex",
            &Some("s1".into()),
            SeatFailover::None,
            SeatFailover::None,
            10_000,
            parse_ms,
        )
        .unwrap();
    assert!(!is_warning);
    assert_eq!(released, hard);
    assert!(!held.contains("codex"));

    // Seat switch drops the held event without releasing it.
    held.record_outcome("codex", "hard_limit", hard, Some("s1".into()), false);
    assert!(
        held.take_ready(
            "codex",
            &Some("s2".into()),
            SeatFailover::None,
            SeatFailover::None,
            10_000,
            parse_ms,
        )
        .is_none()
    );
    assert!(!held.contains("codex"));
}

#[test]
fn verification_cache_honors_ttl_and_preserves_described_expiry() {
    let mut cache = VerificationCache::default();
    let stamp = [7u8; 32];
    let acct = LoginAccount {
        account: "acct-1".into(),
        method: "oauth",
    };
    cache.keep("claude", stamp, 1_000, LoginProof::Described(acct.clone()));
    assert_eq!(cache.result("claude", stamp, 1_000 + VERIFICATION_MS - 1), Some(true));
    assert_eq!(cache.result("claude", stamp, 1_000 + VERIFICATION_MS), None);

    // A usage refresh must not overwrite a current Described entry's original timestamp.
    cache.keep_usage("claude", stamp, 30_000, true);
    let (at, proof) = cache.proof("claude", stamp, 30_000).unwrap();
    assert_eq!(at, 1_000);
    assert_eq!(proof, LoginProof::Described(acct));

    // A failed usage verification replaces it immediately.
    cache.keep_usage("claude", stamp, 30_000, false);
    assert_eq!(cache.result("claude", stamp, 30_000), Some(false));
}

#[test]
fn shown_reset_and_judgment_expiry_rules() {
    assert_eq!(
        shown_reset_for_pool(SeatFailover::Spare, Some(200), Some(500)),
        None
    );
    assert_eq!(
        shown_reset_for_pool(SeatFailover::None, Some(200), Some(500)),
        Some(200)
    );
    assert_eq!(
        shown_reset_for_pool(SeatFailover::None, Some(800), Some(500)),
        Some(500)
    );
    assert_eq!(
        shown_reset_for_pool(SeatFailover::Unknown, Some(200), Some(500)),
        Some(500)
    );

    assert_eq!(pool_judgment_expiry(10_000, Some(50_000)), 50_000);
    assert_eq!(pool_judgment_expiry(10_000, Some(999_999)), 310_000);
    assert_eq!(pool_judgment_expiry(10_000, None), 310_000);
}

#[test]
fn normalize_used_up_and_shown_signature_and_earliest_wake() {
    let raw = Some(json!({
        "state": "used_up",
        "window": "5h",
        "resets_at": "120000"
    }));
    let norm = normalize_used_up(raw, |_| Some(142.5), parse_ms, fmt_ms).unwrap();
    assert_eq!(norm["used_percentage"], json!(100.0));
    assert_eq!(norm["resets_at"], json!("ts:120000"));

    let mut near = BTreeMap::new();
    near.insert(
        "codex".to_string(),
        json!({"state": "near", "window": "5h", "used_percentage": 84.9, "resets_at": "185000"}),
    );
    let looked = Looked {
        used_up: Arc::new(BTreeMap::new()),
        near: Arc::new(near),
        meter: Arc::new(BTreeMap::new()),
    };
    let sig = shown_signature(&looked, "codex", parse_ms).unwrap();
    assert_eq!(sig.0, json!("near"));
    assert_eq!(sig.1, json!("5h"));
    assert_eq!(sig.2, Some(round_to_minute(185_000)));
    assert_eq!(sig.3, json!(84.0));
    assert_eq!(earliest_reset_wake(&looked, 100_000, parse_ms), Some(185_000));
}

#[test]
fn rollout_timestamps_and_record_and_token_parsers() {
    assert_eq!(completed_at(5_000, Some(5_000), 6_000), 5_001);
    assert_eq!(completed_at(9_000, None, 6_000), 6_000);

    assert_eq!(taken(5_000, 4_000, Some(4_500), 6_000), Some(5_000));
    assert_eq!(taken(3_000, 4_000, None, 6_000), None);
    assert_eq!(taken(5_000, 4_000, Some(5_000), 6_000), None);

    let line = r#"{"type":"event_msg","timestamp":"12345","payload":{"type":"token_count","rate_limits":{"primary":{"used_percent":42}}}}"#;
    let (rec, ts) = parse_rollout_record(line, parse_ms).unwrap();
    assert_eq!(ts, 12345);
    assert_eq!(rec["primary"]["used_percent"], 42);
    assert!(parse_rollout_record(r#"{"type":"other"}"#, parse_ms).is_none());

    let auth = br#"{"auth_mode":"chatgpt","tokens":{"access_token":" tok ","account_id":" acct "}}"#;
    assert_eq!(
        extract_chatgpt_tokens(auth),
        Some(("tok".into(), "acct".into()))
    );
    assert!(extract_chatgpt_tokens(br#"{"auth_mode":"api_key"}"#).is_none());

    let marker = claude_oauth_marker(
        &json!({"accountUuid": "u1", "organizationUuid": "o1", "emailAddress": "User@Example.COM"}),
        "oauth",
    )
    .unwrap();
    assert_eq!(marker, "oauth:u1\0o1\0user@example.com");
    assert!(claude_oauth_marker(&json!({}), "oauth").is_none());
}
