#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::ffi::OsStr;
use std::os::unix::fs::PermissionsExt as _;
use std::time::{Duration, Instant};

use clarp_kernel::seat_switch::Seat;
use clarp_kernel::seats::Seats;
use serde_json::{Value, json};

use super::ledger::*;
use super::policy::*;
use super::*;

const ORG_A: &str = "00000000-0000-4000-8000-000000000001";
const ORG_B: &str = "00000000-0000-4000-8000-000000000002";
const NOW: i64 = 1_800_000_000_000;

fn seats_with_salt() -> Seats {
    Seats::with_salt("0123456789abcdef0123456789abcdef")
}

fn controller() -> ControllerId {
    ControllerId {
        pid: 4242,
        token: "00000000-0000-0000-0000-000000000001:12345".to_string(),
    }
}

fn auth_error_row(alias: &str, email: &str, org: &str) -> Value {
    json!({
        "alias": alias,
        "email": email,
        "org_uuid": org,
        "is_active": false,
        "error": "Access token expired",
        "error_code": "auth_error",
        "usage": null,
    })
}

fn usable_row(alias: &str, email: &str, org: &str) -> Value {
    json!({
        "alias": alias,
        "email": email,
        "org_uuid": org,
        "is_active": false,
        "error": null,
        "error_code": null,
        "signin_days_left": 25.0,
        "signin_due_soon": false,
        "usage": {
            "status": "allowed",
            "available": true,
            "limited": false,
            "used_5h": 0.2,
            "used_7d": 0.3,
            "blocked_models": [],
            "scoped": [
                { "model": "Fable", "used": 0.4, "exhausted": false }
            ]
        }
    })
}

fn sample_profile(alias: &str) -> RepairProfile {
    RepairProfile {
        alias: alias.to_string(),
        email: format!("{alias}@example.invalid"),
        org_uuid: ORG_A.to_string(),
        reason: RepairReason::AuthError,
        signin_days_left: None,
    }
}

#[test]
fn detects_real_world_provider_error_expired_token_and_overdue_signin() {
    let payload = json!({
        "accounts": [
            {
                "alias": "active-seat",
                "email": "active@example.invalid",
                "org_uuid": ORG_B,
                "is_active": true,
                "error": null,
                "error_code": null,
                "signin_days_left": -5.0,
                "signin_due_soon": true,
                "usage": { "used_5h": 0.1, "used_7d": 0.2 }
            },
            {
                "alias": "saved-expired",
                "email": "expired@example.invalid",
                "org_uuid": ORG_A,
                "is_active": false,
                "error_code": "provider_error",
                "error": "Access token expired; refresh failed: the native CLI removed this login and reported an authentication failure; a browser sign-in is needed",
                "usage": null,
                "signin_due_soon": true,
                "signin_days_left": -2.25
            }
        ]
    });
    let found = repair_candidates(&payload);
    assert_eq!(found.len(), 1);
    assert_eq!(found[0].alias, "saved-expired");
    assert_eq!(found[0].reason, RepairReason::ProviderAuthError);
    assert_eq!(found[0].signin_days_left, Some(-2.25));
    // Privacy: Debug output must redact email and org_uuid.
    let debug = format!("{:?}", found[0]);
    assert!(!debug.contains("expired@example.invalid"), "{debug}");
    assert!(!debug.contains(ORG_A), "{debug}");

    // Same provider_error without signin_due_soon / signin_days_left still triggers.
    let without_signin_fields = json!({
        "accounts": [{
            "alias": "saved-expired",
            "email": "expired@example.invalid",
            "org_uuid": ORG_A,
            "is_active": false,
            "error_code": "provider_error",
            "error": "Access token expired; refresh failed: the native CLI removed this login and reported an authentication failure; a browser sign-in is needed",
            "usage": null
        }]
    });
    let found = repair_candidates(&without_signin_fields);
    assert_eq!(found.len(), 1);
    assert_eq!(found[0].reason, RepairReason::ProviderAuthError);
}

#[test]
fn detects_proactive_due_soon_and_overdue_signin_and_orders_by_priority() {
    let payload = json!({
        "accounts": [
            {
                "alias": "due-soon-a",
                "email": "due-a@example.invalid",
                "org_uuid": ORG_A,
                "is_active": false,
                "error": null,
                "error_code": null,
                "signin_due_soon": true,
                "signin_days_left": 3.5,
                "usage": { "status": "allowed", "available": true, "limited": false, "used_5h": 0.1, "used_7d": 0.2 }
            },
            {
                "alias": "overdue-b",
                "email": "overdue@example.invalid",
                "org_uuid": ORG_A,
                "is_active": false,
                "error": null,
                "error_code": null,
                "signin_due_soon": false,
                "signin_days_left": -0.5,
                "usage": { "used_5h": 0.1, "used_7d": 0.2 }
            },
            auth_error_row("broken-c", "broken@example.invalid", ORG_A),
            usable_row("healthy-d", "healthy@example.invalid", ORG_A)
        ]
    });
    let found = repair_candidates(&payload);
    let aliases: Vec<&str> = found.iter().map(|p| p.alias.as_str()).collect();
    assert_eq!(aliases, vec!["broken-c", "overdue-b", "due-soon-a"]);
    assert_eq!(found[0].reason, RepairReason::AuthError);
    assert_eq!(found[1].reason, RepairReason::SigninOverdue);
    assert_eq!(found[2].reason, RepairReason::SigninDueSoon);
}

#[test]
fn excludes_active_alias_active_identity_copy_generic_provider_error_and_invalid_fields() {
    // Active profile and an inactive alias sharing the same email+org (case-folded) are excluded.
    let active_overlap = json!({
        "accounts": [
            {
                "alias": "live",
                "email": "Owner@Example.Invalid",
                "org_uuid": ORG_A,
                "is_active": true,
                "error_code": "auth_error",
                "error": "Access token expired",
                "usage": null
            },
            {
                "alias": "saved-copy",
                "email": "owner@example.invalid",
                "org_uuid": ORG_A,
                "is_active": false,
                "error_code": "auth_error",
                "error": "Access token expired",
                "usage": null
            }
        ]
    });
    assert!(repair_candidates(&active_overlap).is_empty());

    // Generic provider_error, timeout, exhausted, non-null usage with auth_error, and bad identity fields are refused.
    let rejected_cases = [
        json!({"error_code": "provider_error", "error": "opaque"}),
        json!({"error_code": "provider_error", "error": "HTTP 502 Bad Gateway"}),
        json!({"error_code": "timeout", "error": "timed out"}),
        json!({"error_code": "exhausted", "error": "limit reached"}),
        json!({"error_code": "auth_error", "error": null}),
        json!({"error_code": "auth_error", "usage": {"status": "rejected", "limited": true, "used_5h": 1.0}}),
        json!({"org_uuid": null}),
        json!({"org_uuid": "Display Org Name"}),
        json!({"org_uuid": "00000000-0000-0000-0000-000000000000"}),
        json!({"email": ""}),
        json!({"email": "not-an-email"}),
        json!({"email": " padded@example.invalid "}),
        json!({"alias": "../saved"}),
        json!({"alias": "UpperAlias"}),
        json!({"is_active": true}),
        json!({"is_active": null}),
    ];
    for patch in rejected_cases {
        let mut row = auth_error_row("saved", "saved@example.invalid", ORG_A);
        for (k, v) in patch.as_object().unwrap() {
            row[k] = v.clone();
        }
        assert!(
            repair_candidates(&json!({ "accounts": [row] })).is_empty(),
            "patch should be rejected: {patch}"
        );
    }

    // Duplicate aliases and >32 accounts are refused.
    let dup = json!({ "accounts": [
        auth_error_row("dup", "a@example.invalid", ORG_A),
        auth_error_row("dup", "b@example.invalid", ORG_B),
    ]});
    assert!(repair_candidates(&dup).is_empty());

    let too_many: Vec<Value> = (0..33)
        .map(|i| auth_error_row(&format!("acct-{i}"), &format!("a{i}@example.invalid"), ORG_A))
        .collect();
    assert!(repair_candidates(&json!({ "accounts": too_many })).is_empty());
}

#[test]
fn strict_receipt_parser_accepts_valid_pairs_and_rejects_malformed_or_unconfirmed() {
    let valid_cases = [
        ("repaired", "identity_verified", true, RepairCode::Repaired),
        ("already_ok", "identity_verified", true, RepairCode::AlreadyOk),
        ("needs_user", "verification_required", true, RepairCode::NeedsUser),
        ("needs_user", "verification_required", false, RepairCode::NeedsUser),
        ("identity_mismatch", "invalid_profile", true, RepairCode::IdentityMismatch),
        ("identity_mismatch", "identity_changed", true, RepairCode::IdentityMismatch),
        ("cooldown", "profile_busy", true, RepairCode::Cooldown),
        ("cooldown", "cleanup_uncertain", false, RepairCode::Cooldown),
        ("transient_failure", "exchange_failed", true, RepairCode::TransientFailure),
        ("transient_failure", "publication_unverified", false, RepairCode::TransientFailure),
        ("transient_failure", "cleanup_uncertain", false, RepairCode::TransientFailure),
    ];
    for (code, detail, cleanup, expected) in valid_cases {
        let raw = json!({
            "schema": REPAIR_SCHEMA,
            "code": code,
            "detail_code": detail,
            "cleanup_confirmed": cleanup,
        })
        .to_string();
        let parsed = parse_repair_receipt(raw.as_bytes()).unwrap();
        assert_eq!(parsed.code, expected);
        assert_eq!(parsed.detail_code, detail);
        assert_eq!(parsed.cleanup_confirmed, cleanup);
    }

    let invalid_raws = [
        // cleanup_confirmed=false on repaired/already_ok
        r#"{"schema":"clarp.claude-login-repair/1","code":"repaired","detail_code":"identity_verified","cleanup_confirmed":false}"#,
        r#"{"schema":"clarp.claude-login-repair/1","code":"already_ok","detail_code":"identity_verified","cleanup_confirmed":false}"#,
        // cleanup_confirmed=true on publication_unverified / cleanup_uncertain
        r#"{"schema":"clarp.claude-login-repair/1","code":"transient_failure","detail_code":"publication_unverified","cleanup_confirmed":true}"#,
        r#"{"schema":"clarp.claude-login-repair/1","code":"transient_failure","detail_code":"cleanup_uncertain","cleanup_confirmed":true}"#,
        r#"{"schema":"clarp.claude-login-repair/1","code":"cooldown","detail_code":"cleanup_uncertain","cleanup_confirmed":true}"#,
        // wrong schema / code / detail_code pair / extra field / missing field / non-bool
        r#"{"schema":"other/1","code":"repaired","detail_code":"identity_verified","cleanup_confirmed":true}"#,
        r#"{"schema":"clarp.claude-login-repair/1","code":"success","detail_code":"identity_verified","cleanup_confirmed":true}"#,
        r#"{"schema":"clarp.claude-login-repair/1","code":"needs_user","detail_code":"identity_verified","cleanup_confirmed":true}"#,
        r#"{"schema":"clarp.claude-login-repair/1","code":"transient_failure","detail_code":"raw stderr","cleanup_confirmed":true}"#,
        r#"{"schema":"clarp.claude-login-repair/1","code":"repaired","detail_code":"identity_verified","cleanup_confirmed":1}"#,
        r#"{"schema":"clarp.claude-login-repair/1","code":"repaired","detail_code":"identity_verified","cleanup_confirmed":true,"extra":1}"#,
        r#"{"schema":"clarp.claude-login-repair/1","code":"repaired","detail_code":"identity_verified"}"#,
        // duplicate keys
        r#"{"schema":"clarp.claude-login-repair/1","code":"repaired","code":"already_ok","detail_code":"identity_verified","cleanup_confirmed":true}"#,
        // trailing output
        "{\"schema\":\"clarp.claude-login-repair/1\",\"code\":\"repaired\",\"detail_code\":\"identity_verified\",\"cleanup_confirmed\":true}\nprivate-output",
    ];
    for raw in invalid_raws {
        assert!(
            parse_repair_receipt(raw.as_bytes()).is_err(),
            "should reject: {raw}"
        );
    }
    assert!(parse_repair_receipt(&vec![b' '; OUTPUT_BYTES + 1]).is_err());
    assert!(parse_repair_receipt(&[0xff]).is_err());
}

#[test]
fn durable_ledger_enforces_backoff_daily_caps_needs_user_and_privacy() {
    let seats = seats_with_salt();
    let mut ledger = RepairLedger::default();
    let profile = sample_profile("saved-a");
    let day_start = (NOW / DAY_MS) * DAY_MS + HOUR_MS;

    // 1st attempt -> transient_failure -> 6h backoff.
    let c1 = ledger
        .reserve(
            &seats,
            &profile,
            "owner1",
            1,
            "run-1",
            "n1".into(),
            controller(),
            |_| false,
            day_start,
        )
        .unwrap()
        .unwrap();
    assert!(
        ledger
            .finish(&seats, &c1, &controller(), RepairCode::TransientFailure, true, true, day_start)
            .unwrap()
    );
    // Serialized ledger never leaks raw email or org_uuid.
    let persisted = serde_json::to_string(&ledger).unwrap();
    assert!(!persisted.contains(&profile.email), "{persisted}");
    assert!(!persisted.contains(&profile.org_uuid), "{persisted}");
    let mut reloaded: RepairLedger = serde_json::from_str(&persisted).unwrap();

    // Same run_id blocked for any profile; same profile blocked during 6h backoff.
    let other = sample_profile("saved-b");
    assert!(
        reloaded
            .reserve(&seats, &other, "owner1", 1, "run-1", "n2".into(), controller(), |_| false, day_start)
            .unwrap()
            .is_none()
    );
    assert!(
        reloaded
            .reserve(&seats, &profile, "owner1", 1, "run-2", "n2".into(), controller(), |_| false, day_start + HOUR_MS)
            .unwrap()
            .is_none()
    );

    // After 6h -> 2nd attempt -> 24h backoff.
    let after_6h = day_start + FIRST_BACKOFF_MS + 1;
    let c2 = reloaded
        .reserve(&seats, &profile, "owner1", 1, "run-3", "n3".into(), controller(), |_| false, after_6h)
        .unwrap()
        .unwrap();
    assert!(
        reloaded
            .finish(&seats, &c2, &controller(), RepairCode::TransientFailure, true, true, after_6h)
            .unwrap()
    );
    // Midnight rollover does NOT bypass active 24h backoff.
    let next_day = ((after_6h / DAY_MS) + 1) * DAY_MS + 1000;
    assert!(
        reloaded
            .reserve(&seats, &profile, "owner1", 1, "run-4", "n4".into(), controller(), |_| false, next_day)
            .unwrap()
            .is_none()
    );

    // Host daily cap (3/day across distinct profiles).
    let mut cap_ledger = RepairLedger::default();
    for i in 0..3 {
        let p = sample_profile(&format!("cap-{i}"));
        let c = cap_ledger
            .reserve(
                &seats,
                &p,
                "owner1",
                1,
                &format!("cap-run-{i}"),
                format!("cn-{i}"),
                controller(),
                |_| false,
                day_start + i as i64,
            )
            .unwrap()
            .unwrap();
        assert!(
            cap_ledger
                .finish(&seats, &c, &controller(), RepairCode::Cooldown, true, true, day_start + i as i64)
                .unwrap()
        );
    }
    let fourth = sample_profile("cap-fourth");
    assert!(
        cap_ledger
            .reserve(&seats, &fourth, "owner1", 1, "cap-run-4", "cn-4".into(), controller(), |_| false, day_start + 10)
            .unwrap()
            .is_none()
    );

    // needs_user blocks further retries even after 48h.
    let mut nu_ledger = RepairLedger::default();
    let c = nu_ledger
        .reserve(&seats, &profile, "owner1", 1, "nu-1", "nun1".into(), controller(), |_| false, day_start)
        .unwrap()
        .unwrap();
    assert!(
        nu_ledger
            .finish(&seats, &c, &controller(), RepairCode::NeedsUser, true, true, day_start)
            .unwrap()
    );
    assert_eq!(nu_ledger.preview(), "Auth repair: needs_user: 1");
    assert!(
        nu_ledger
            .reserve(&seats, &profile, "owner1", 1, "nu-2", "nun2".into(), controller(), |_| false, day_start + 2 * DAY_MS)
            .unwrap()
            .is_none()
    );
}

#[test]
fn ledger_fails_closed_on_uncertain_cleanup_crashes_clock_rollback_and_salt_change() {
    let seats = seats_with_salt();
    let profile = sample_profile("saved-a");
    let other = sample_profile("saved-b");

    // Crash in Running stays Uncertain forever (no TTL).
    let mut crashed = RepairLedger::default();
    let c = crashed
        .reserve(&seats, &profile, "owner1", 1, "crash-1", "n1".into(), controller(), |_| false, NOW)
        .unwrap()
        .unwrap();
    assert!(crashed.advance_phase(&seats, &c, &controller(), RepairPhase::SpawnPending, NOW).unwrap());
    assert!(crashed.advance_phase(&seats, &c, &controller(), RepairPhase::Running, NOW).unwrap());
    assert!(
        crashed
            .reserve(&seats, &other, "owner1", 1, "crash-2", "n2".into(), controller(), |_| true, NOW + 1000)
            .unwrap()
            .is_none()
    );
    assert_eq!(crashed.active.as_ref().unwrap().phase, RepairPhase::Uncertain);
    assert!(
        crashed
            .reserve(&seats, &other, "owner1", 1, "crash-3", "n3".into(), controller(), |_| true, NOW + 3 * DAY_MS)
            .unwrap()
            .is_none()
    );

    // Crash in Reserved releases active claim and marks interrupted.
    let mut reserved_crash = RepairLedger::default();
    let _ = reserved_crash
        .reserve(&seats, &profile, "owner1", 1, "rc-1", "n1".into(), controller(), |_| false, NOW)
        .unwrap()
        .unwrap();
    let next = reserved_crash
        .reserve(&seats, &other, "owner1", 1, "rc-2", "n2".into(), controller(), |_| true, NOW + 1000)
        .unwrap();
    assert!(next.is_some());

    // cleanup_confirmed=false keeps active Uncertain; late owner loss settles as Interrupted.
    let mut late = RepairLedger::default();
    let c = late
        .reserve(&seats, &profile, "owner1", 1, "late-1", "n1".into(), controller(), |_| false, NOW)
        .unwrap()
        .unwrap();
    assert!(
        late.finish(&seats, &c, &controller(), RepairCode::Repaired, true, false, NOW + 500)
            .unwrap()
    );
    let row = late.profiles.values().next().unwrap();
    assert_eq!(row.status, RepairStatus::Failed);
    assert_eq!(row.last_code, RepairCode::Interrupted);
    assert!(row.unverified);

    // Clock rollback & salt change refuse admission.
    assert_eq!(
        late.reserve(&seats, &other, "owner1", 1, "rb", "n2".into(), controller(), |_| false, NOW),
        Err("clock_rollback")
    );
    let other_seats = Seats::with_salt("fedcba9876543210fedcba9876543210");
    assert_eq!(
        late.reserve(&other_seats, &other, "owner1", 1, "sc", "n2".into(), controller(), |_| false, NOW + 1000),
        Err("invalid_identity_binding")
    );
}

#[test]
fn quarantine_and_independent_verification_protect_unverified_seats() {
    let seats = seats_with_salt();
    let profile = sample_profile("saved-a");
    let mut ledger = RepairLedger::default();
    let c = ledger
        .reserve(&seats, &profile, "owner1", 1, "v-1", "n1".into(), controller(), |_| false, NOW)
        .unwrap()
        .unwrap();
    assert!(
        ledger
            .finish(&seats, &c, &controller(), RepairCode::Repaired, true, true, NOW + 100)
            .unwrap()
    );

    let make_accounts = || {
        vec![
            Seat {
                alias: "active-seat".into(),
                active: true,
                remaining: Some(10),
                secondary: Some(50),
                weekly_used: None,
                blocked_models: vec![],
                scoped_remaining: Default::default(),
                degraded: false,
                overage: false,
            },
            Seat {
                alias: "saved-a".into(),
                active: false,
                remaining: Some(80),
                secondary: Some(70),
                weekly_used: None,
                blocked_models: vec![],
                scoped_remaining: Default::default(),
                degraded: false,
                overage: false,
            },
        ]
    };

    // Read-only quarantine (OFF mode) withholds unverified inactive alias without mutating ledger.
    let mut off_accounts = make_accounts();
    ledger.quarantine_readonly(&seats, &mut off_accounts, NOW + 200).unwrap();
    assert_eq!(off_accounts[0].remaining, Some(10));
    assert_eq!(off_accounts[1].remaining, None);

    // Wrong org_uuid or stale read does NOT lift quarantine.
    let mut bad_accounts = make_accounts();
    let mut bad_payload = json!({
        "generated_at": (NOW + 500) as f64 / 1000.0,
        "accounts": [usable_row("saved-a", "saved-a@example.invalid", ORG_B)]
    });
    assert!(
        !ledger
            .verify_and_quarantine(&seats, &mut bad_accounts, &bad_payload, "Fable", NOW + 500, NOW + 600)
            .unwrap()
    );
    assert_eq!(bad_accounts[1].remaining, None);

    // Fresh exact identity + usable quota lifts quarantine and marks Verified.
    bad_payload["accounts"][0]["org_uuid"] = json!(ORG_A);
    let mut good_accounts = make_accounts();
    assert!(
        ledger
            .verify_and_quarantine(&seats, &mut good_accounts, &bad_payload, "Fable", NOW + 500, NOW + 600)
            .unwrap()
    );
    assert_eq!(good_accounts[1].remaining, Some(80));
    let row = ledger.profiles.values().next().unwrap();
    assert_eq!(row.status, RepairStatus::Repaired);
    assert_eq!(row.last_code, RepairCode::Verified);
    assert!(!row.unverified);
}

fn write_script(dir: &std::path::Path, name: &str, body: &str) -> std::path::PathBuf {
    let path = dir.join(name);
    std::fs::write(&path, format!("#!/bin/sh\n{body}\n")).unwrap();
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
    path
}

#[tokio::test]
async fn invoke_repair_verifies_argv_outcomes_overflow_and_timeout_cleanup() {
    let dir = std::env::temp_dir().join(format!("clarp-repair-invoke-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let profile = sample_profile("saved-one");

    // Exact argv & valid repaired receipt.
    let argv_file = dir.join("argv.txt");
    let ok_script = write_script(
        &dir,
        "ok-repair",
        &format!(
            "printf '%s\\n' \"$@\" > '{}'\nprintf '%s\\n' '{{\"schema\":\"clarp.claude-login-repair/1\",\"code\":\"repaired\",\"detail_code\":\"identity_verified\",\"cleanup_confirmed\":true}}'",
            argv_file.display()
        ),
    );
    let receipt = invoke_repair(
        ok_script.as_os_str(),
        &profile,
        Duration::from_secs(5),
        Duration::from_secs(1),
        || async { true },
    )
    .await;
    assert_eq!(receipt.code, RepairCode::Repaired);
    assert!(receipt.cleanup_confirmed);
    let argv = std::fs::read_to_string(&argv_file).unwrap();
    assert_eq!(
        argv.lines().collect::<Vec<_>>(),
        vec![
            "repair",
            "saved-one",
            "--expected-email",
            "saved-one@example.invalid",
            "--expected-org",
            ORG_A,
            "--json"
        ]
    );

    // Non-zero exit even with valid JSON -> transient_failure, cleanup_confirmed=false.
    let nonzero = write_script(
        &dir,
        "nonzero-repair",
        r#"printf '%s\n' '{"schema":"clarp.claude-login-repair/1","code":"repaired","detail_code":"identity_verified","cleanup_confirmed":true}'
exit 1"#,
    );
    let r = invoke_repair(
        nonzero.as_os_str(),
        &profile,
        Duration::from_secs(5),
        Duration::from_secs(1),
        || async { true },
    )
    .await;
    assert_eq!(r.code, RepairCode::TransientFailure);
    assert!(!r.cleanup_confirmed);

    // Malformed stdout & stderr mentioning "needs_user" must NEVER infer needs_user.
    let malformed = write_script(
        &dir,
        "malformed-repair",
        "echo needs_user >&2\necho 'not json at all'",
    );
    let r = invoke_repair(
        malformed.as_os_str(),
        &profile,
        Duration::from_secs(5),
        Duration::from_secs(1),
        || async { true },
    )
    .await;
    assert_eq!(r.code, RepairCode::TransientFailure);
    assert!(!r.cleanup_confirmed);

    // Overflow >4096 bytes rejected.
    let overflow = write_script(
        &dir,
        "overflow-repair",
        "head -c 5000 /dev/zero | tr '\\0' a",
    );
    let r = invoke_repair(
        overflow.as_os_str(),
        &profile,
        Duration::from_secs(5),
        Duration::from_secs(1),
        || async { true },
    )
    .await;
    assert_eq!(r.code, RepairCode::TransientFailure);
    assert!(!r.cleanup_confirmed);

    // Timeout kills process group and never returns cleanup_confirmed=true.
    let marker = dir.join("late-child");
    let slow = write_script(
        &dir,
        "slow-repair",
        &format!("(sleep 4; echo late > '{}') &\nwait", marker.display()),
    );
    let began = Instant::now();
    let r = invoke_repair(
        slow.as_os_str(),
        &profile,
        Duration::from_millis(400),
        Duration::from_millis(200),
        || async { true },
    )
    .await;
    assert_eq!(r.code, RepairCode::TransientFailure);
    assert_eq!(r.detail_code, "timeout");
    assert!(!r.cleanup_confirmed);
    assert!(began.elapsed() < Duration::from_secs(3));
    tokio::time::sleep(Duration::from_millis(400)).await;
    assert!(!marker.exists(), "child process group survived timeout");

    // Missing binary fails cleanly without wedging cleanup_confirmed.
    let missing = dir.join("does-not-exist");
    let r = invoke_repair(
        OsStr::new(&missing),
        &profile,
        Duration::from_secs(5),
        Duration::from_secs(1),
        || async { true },
    )
    .await;
    assert_eq!(r.code, RepairCode::TransientFailure);
    assert!(r.cleanup_confirmed);

    std::fs::remove_dir_all(&dir).unwrap();
}
