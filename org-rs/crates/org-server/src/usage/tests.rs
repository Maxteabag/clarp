use super::*;
use org_core::{create_test_user_and_token, verify_audit_chain, Role};
use rusqlite::params;
use serde_json::json;
use std::sync::{Arc, Barrier};

fn fixture() -> (AppState, String) {
    let state = AppState::new_in_memory("usage").unwrap();
    let (id, _) = create_test_user_and_token(
        &state,
        "member@example.invalid",
        "Member",
        Role::Member,
        &["team", "shared"],
        &[],
    )
    .unwrap();
    (state, id)
}

fn cap(state: &AppState, target: serde_json::Value, enforcement: &str, amount: &str) {
    let mut target = target;
    target["monthly_usd"] = serde_json::from_str(amount).unwrap();
    target["enforcement"] = json!(enforcement);
    let update = serde_json::from_str(&target.to_string()).unwrap();
    transaction(state, TransactionBehavior::Immediate, |conn, now| {
        budgets::upsert(conn, now, "admin", update)
    })
    .unwrap();
}

#[test]
fn live_preflight_rechecks_membership_and_policy() {
    let (state, id) = fixture();
    check_live_budget(&state, &id).unwrap();
    let denied = || assert_eq!(check_live_budget(&state, &id).unwrap_err().status, 403);
    state
        .db
        .set_meta("org_policy", r#"{"require_local_stt":true}"#)
        .unwrap();
    denied();
    state.db.set_meta("org_policy", "{}").unwrap();
    for sql in [
        r#"UPDATE groups SET policy_json='{"require_local_stt":true}' WHERE slug='team'"#,
        "UPDATE groups SET policy_json='{}', data_classification='confidential_local'",
        "UPDATE groups SET data_classification='internal'; UPDATE users SET role='external_guest'",
        "UPDATE users SET role='member', active=0",
    ] {
        state
            .db
            .with_conn(|conn| Ok(conn.execute_batch(sql)?))
            .unwrap();
        denied();
    }
    assert!(check_live_budget(&state, "missing").is_err());
    // The last in-flight bill is still due after revocation.
    assert!(!record_live_usage(&state, &id, "last", 1, 0, 0, 1, 1).unwrap());
    denied();
    assert!(record_live_usage(&state, "missing", "last", 1, 0, 0, 1, 1).is_err());
}

#[test]
fn soft_does_not_stop_voice_and_zero_hard_stops_even_before_first_unit() {
    let (state, id) = fixture();
    cap(&state, json!({"group_slug":"team"}), "soft", "0");
    check_live_budget(&state, &id).unwrap();
    assert!(!record_live_usage(&state, &id, "first", 1, 2, 3, 1, 5).unwrap());
    cap(&state, json!({"user_id":id}), "hard", "0.000002");
    check_live_budget(&state, &id).unwrap();
    assert!(record_live_usage(&state, &id, "second", 5, 1, 0, 1, 5).unwrap());
    assert_eq!(check_live_budget(&state, &id).unwrap_err().status, 429);
    cap(&state, json!({"user_id":id}), "hard", "2");
    check_live_budget(&state, &id).unwrap();
    cap(&state, json!({"group_slug":"shared"}), "hard", "0");
    assert_eq!(check_live_budget(&state, &id).unwrap_err().status, 429);
    let (other, _) = create_test_user_and_token(
        &state,
        "other@example.invalid",
        "Other",
        Role::Member,
        &[],
        &[],
    )
    .unwrap();
    cap(&state, json!({"user_id":other}), "hard", "0");
    assert_eq!(check_live_budget(&state, &other).unwrap_err().status, 429);
}

#[test]
fn concurrent_live_retries_cross_hard_limit_once() {
    let (state, id) = fixture();
    cap(&state, json!({"group_slug":"shared"}), "hard", "0.000005");
    check_live_budget(&state, &id).unwrap();
    let barrier = Arc::new(Barrier::new(8));
    std::thread::scope(|threads| {
        for _ in 0..8 {
            threads.spawn(|| {
                barrier.wait();
                assert!(record_live_usage(&state, &id, "same", 2, 3, 1, 7, 31).unwrap());
            });
        }
    });
    assert_eq!(
        record_live_usage(&state, &id, "same", 2, 3, 1, 7, 32)
            .unwrap_err()
            .status,
        409
    );
    assert!(record_live_usage(&state, &id, "negative", 0, 0, 0, -1, 0).is_err());
    assert!(record_live_usage(&state, &id, "negative", 0, -1, 0, 0, 0).is_err());
    state
        .db
        .with_conn(|conn| {
            let row: (i64, i64, i64) = conn.query_row(
                "SELECT COUNT(*),SUM(cost_usd_micros),SUM(cost_nok_micros)
             FROM usage_ledger WHERE service='live_voice'",
                [],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )?;
            assert_eq!(row, (1, 7, 31));
            let count: i64 = conn.query_row(
                "SELECT COUNT(*) FROM usage_monthly_spend WHERE spent_usd_micros=7",
                [],
                |r| r.get(0),
            )?;
            assert_eq!(count, 3);
            assert_eq!(verify_audit_chain(conn)?, (true, 2));
            Ok(())
        })
        .unwrap();
    assert_eq!(check_live_budget(&state, &id).unwrap_err().status, 429);
}

#[test]
fn utc_month_reset_and_instant_window_have_distinct_boundaries() {
    let (state, id) = fixture();
    let now = 1_735_689_600_000_i64; // 2025-01-01T00:00:00Z
    let day = 86_400_000;
    let (_, token) = create_test_user_and_token(
        &state,
        "owner@example.invalid",
        "Owner",
        Role::OrgOwner,
        &[],
        &[],
    )
    .unwrap();
    cap(&state, json!({"user_id":id}), "hard", "0.000001");
    transaction(&state, TransactionBehavior::Immediate, |conn, _| {
        let principal = authenticate_token(conn, &token)?;
        for (key, time) in [
            ("boundary", now - 30 * day),
            ("before", now - 1),
            ("now", now),
            ("future", now + 31 * day + 1),
        ] {
            ledger::Event {
                event_id: key,
                user_id: &id,
                group_slug: None,
                service: "live_voice",
                input_units: i64::MAX,
                output_units: 0,
                cached_units: 0,
                usd: 1,
                nok: 2,
            }
            .record(conn, Source::Live, time)?;
        }
        let summary = summary::read(
            conn,
            now,
            &principal,
            serde_json::from_str(r#"{"window":"30d"}"#)?,
        )?;
        let raw = serde_json::to_string(&summary)?;
        assert!(raw.contains("\"input_units\":18446744073709551614"));
        assert!(raw.contains("\"cost_usd\":0.000002"));
        for (instant, amount) in [(now - 1, 2), (now, 1), (now + 62 * day, 0)] {
            let accounts = budgets::accounts(conn, &id, &budgets::month(conn, instant)?)?;
            assert_eq!(
                accounts.iter().any(budgets::Account::hard_exhausted),
                amount > 0
            );
            let raw = serde_json::to_string(&budgets::list(conn, instant)?)?;
            assert!(raw.contains(&format!("\"spent_usd\":0.{amount:06}")));
        }
        Ok(())
    })
    .unwrap();
}

#[test]
fn ledger_projection_and_audit_roll_back_together() {
    let (state, id) = fixture();
    state
        .db
        .with_conn(|conn| {
            conn.execute_batch(
                "CREATE TRIGGER fail BEFORE INSERT ON audit_log
            BEGIN SELECT RAISE(ABORT,'test rollback'); END;",
            )?;
            Ok(())
        })
        .unwrap();
    assert!(record_live_usage(&state, &id, "fail", 1, 2, 3, 4, 5).is_err());
    state
        .db
        .with_conn(|conn| {
            let count: i64 = conn.query_row(
                "SELECT (SELECT COUNT(*) FROM usage_ledger)
            + (SELECT COUNT(*) FROM usage_monthly_spend)",
                [],
                |r| r.get(0),
            )?;
            assert_eq!(count, 0);
            conn.execute_batch("DROP TRIGGER fail")?;
            Ok(())
        })
        .unwrap();
    assert!(!record_live_usage(&state, &id, "max", 1, 2, 3, i64::MAX, 0).unwrap());
    assert!(record_live_usage(&state, &id, "overflow", 1, 2, 3, 1, 0).is_err());
    state
        .db
        .with_conn(|conn| {
            let spent: i64 = conn.query_row(
                "SELECT spent_usd_micros FROM usage_monthly_spend
            WHERE target_id=?1",
                params![id],
                |r| r.get(0),
            )?;
            assert_eq!(spent, i64::MAX);
            assert_eq!(verify_audit_chain(conn)?, (true, 1));
            Ok(())
        })
        .unwrap();
}

#[test]
fn independent_connections_compete_for_one_shared_reservation() {
    let dir = std::env::temp_dir().join(format!("org-reserve-{}", uuid::Uuid::new_v4()));
    let (state, _) = AppState::open(&dir, Some("budget test"), None).unwrap();
    let (a, _) = create_test_user_and_token(
        &state,
        "a@example.invalid",
        "A",
        Role::Member,
        &["team"],
        &[],
    )
    .unwrap();
    let (b, _) = create_test_user_and_token(
        &state,
        "b@example.invalid",
        "B",
        Role::Member,
        &["team"],
        &[],
    )
    .unwrap();
    cap(&state, json!({"group_slug":"team"}), "hard", "0.000001");
    cap(&state, json!({"user_id":a}), "hard", "0.000001");
    let gate = Arc::new(Barrier::new(8));
    let mut threads = Vec::new();
    for i in 0..8 {
        let db = org_core::Db::open(&dir.join("org.db")).unwrap();
        let gate = gate.clone();
        let user = if i % 2 == 0 { a.clone() } else { b.clone() };
        threads.push(std::thread::spawn(move || {
            gate.wait();
            Reservation::acquire(&db, &user, std::time::Duration::from_secs(120))
        }));
    }
    let mut winners = Vec::new();
    for thread in threads {
        match thread.join().unwrap() {
            Ok(hold) => winners.push(hold),
            Err(error) => assert_eq!(error.status, 429),
        }
    }
    assert_eq!(winners.len(), 1);
    let submit = || {
        transaction(&state, TransactionBehavior::Immediate, |conn, now| {
            Event {
                event_id: "direct",
                user_id: &a,
                group_slug: None,
                service: "tts",
                input_units: 1,
                output_units: 0,
                cached_units: 0,
                usd: 1,
                nok: 1,
            }
            .record(conn, Source::Host, now)
        })
        .unwrap()
    };
    assert!(matches!(submit(), Outcome::Denied));
    drop(winners);
    assert!(matches!(submit(), Outcome::Accepted(_)));
    assert!(matches!(
        submit(),
        Outcome::Accepted(ledger::Receipt {
            duplicate: true,
            ..
        })
    ));
    assert!(
        matches!(Reservation::acquire(&state.db, &b, std::time::Duration::from_secs(120)), Err(e) if e.status == 429)
    );
    drop(state);
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn soft_holds_do_not_serialize_and_new_hard_caps_see_pending_bills() {
    let (state, user) = fixture();
    let reserve = || Reservation::acquire(&state.db, &user, std::time::Duration::from_secs(120));
    cap(&state, json!({"user_id":user}), "soft", "0");
    let first = reserve().unwrap();
    let second = reserve().unwrap();
    cap(&state, json!({"user_id":user}), "hard", "1");
    drop(first);
    assert!(matches!(reserve(), Err(e) if e.status == 429));
    state
        .db
        .write(|conn| {
            conn.execute("UPDATE usage_inflight SET expires_ms=0", [])?;
            Ok(())
        })
        .unwrap();
    let current = reserve().unwrap();
    drop(second);
    assert!(matches!(reserve(), Err(e) if e.status == 429));
    drop(current);
    reserve().unwrap();
}
