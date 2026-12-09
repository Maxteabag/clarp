#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::path::Path;

use clarp_kernel::quota;
use serde_json::{Value, json};

use super::rollout::{
    claude_marker, completed_at, keyed, name_of, named, newest_record, taken,
};
use super::rows::{POOL_NOT_KNOWN, POOL_TAKES_IT, Verdicts, judge};
use super::*;

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

#[test]
fn a_waiting_turn_and_a_hard_limit_are_told_by_the_pool_while_its_judgement_holds() {
    use clarp_kernel::quota_near::Failover;
    let desk = Desk::default();
    let judged = |failover, regains, until_ms| {
        let pooled = Pooled {
            failover,
            near: failover,
            regains,
            until_ms,
            seat: Some("a".to_string()),
        };
        let mut all = desk.pooled.lock().unwrap();
        all.insert(CODEX.to_string(), pooled);
    };
    let hard =
        json!({ "type": "provider-limit", "kind": "hard_limit", "provider_id": "codex" });
    // Not judged yet: the tool's word, and the limit told as not known.
    assert_eq!(desk.shown_reset(CODEX, Some(9_000), 0), Some(9_000));
    let told = desk.pooled(CODEX, hard.clone(), 0).unwrap();
    assert_eq!(told["failover"], "unknown");
    // Another seat would take the turn: no reset shown, no hard limit told.
    judged(Failover::Spare, None, 1_000);
    assert_eq!(desk.shown_reset(CODEX, Some(9_000), 0), None);
    assert!(desk.pooled(CODEX, hard.clone(), 0).is_none());
    // Once the judgement no longer holds, it hides nothing.
    assert_eq!(desk.shown_reset(CODEX, Some(9_000), 1_000), Some(9_000));
    assert!(desk.pooled(CODEX, hard.clone(), 1_000).is_some());
    // No seat has room: the first that regains it, where that is sooner.
    judged(Failover::None, Some(5_000), 1_000);
    assert_eq!(desk.shown_reset(CODEX, Some(9_000), 0), Some(5_000));
    assert_eq!(desk.shown_reset(CODEX, Some(4_000), 0), Some(4_000));
    assert_eq!(desk.shown_reset(CODEX, None, 0), Some(5_000));
    let told = desk.pooled(CODEX, hard, 0).unwrap();
    assert_eq!(told["failover"], "none");
    assert_eq!(told["pool_regains_at"], quota::moment(5_000));
    // Another tool's turns are not judged by it.
    assert_eq!(desk.shown_reset(CLAUDE, Some(9_000), 0), Some(9_000));
}

#[test]
fn a_hard_limit_the_pool_took_is_told_once_the_pool_cannot_take_the_turn() {
    use clarp_kernel::quota_near::Failover;
    let desk = Desk::default();
    let pooled = |failover, regains, seat: &str| Pooled {
        failover,
        near: failover,
        regains,
        until_ms: 1_000,
        seat: Some(seat.to_string()),
    };
    let hold = |seat: &str| {
        desk.pooled
            .lock()
            .unwrap()
            .insert(CODEX.to_string(), pooled(Failover::Spare, None, seat));
    };
    let hard = json!({ "type": "provider-limit", "kind": "hard_limit", "provider_id": "codex",
        "resets_at": quota::moment(9_000_000) });
    // Seat A hits its limit while B has room: not told, held as A's.
    hold("a");
    assert!(desk.pooled(CODEX, hard.clone(), 0).is_none());
    // While the tool stays on A and the pool still takes it, nothing; once it cannot, the
    // limit, told once.
    assert!(
        desk.release(CODEX, &pooled(Failover::Spare, None, "a"), 0)
            .is_none()
    );
    let told = desk
        .release(CODEX, &pooled(Failover::None, Some(5_000), "a"), 0)
        .unwrap();
    assert_eq!(
        (&told["kind"], &told["failover"], &told["pool_regains_at"]),
        (
            &json!("hard_limit"),
            &json!("none"),
            &json!(quota::moment(5_000))
        )
    );
    assert!(
        desk.release(CODEX, &pooled(Failover::None, None, "a"), 0)
            .is_none()
    );
    // The switch took the turn to B: judged with B as the seat in use, and B taken as used
    // up, no seat is left; yet the limit was A's, and the tool left it. Nothing is told, and
    // nothing is held any more, also once the tool is back on A.
    hold("a");
    assert!(desk.pooled(CODEX, hard.clone(), 0).is_none());
    assert!(
        desk.release(CODEX, &pooled(Failover::None, None, "b"), 0)
            .is_none()
    );
    assert!(
        desk.release(CODEX, &pooled(Failover::None, None, "a"), 0)
            .is_none()
    );
    // A limit that is over is let go, and one whose window began anew is not told.
    hold("a");
    assert!(desk.pooled(CODEX, hard.clone(), 0).is_none());
    let over = json!({ "type": "provider-limit", "kind": "recovered", "provider_id": "codex" });
    assert!(desk.pooled(CODEX, over, 0).is_some());
    assert!(
        desk.release(CODEX, &pooled(Failover::None, None, "a"), 0)
            .is_none()
    );
    assert!(desk.pooled(CODEX, hard, 0).is_none());
    assert!(
        desk.release(CODEX, &pooled(Failover::Unknown, None, "a"), 9_000_000)
            .is_none()
    );
}

#[test]
fn a_hard_limit_is_held_and_told_through_the_seats_as_a_host_reads_and_switches_them() {
    use clarp_kernel::quota_near::Failover;
    use clarp_kernel::recovery::Accounts;
    use clarp_kernel::seats::Seats;
    // The seats as the owner's tool lists them, read and kept as a Host keeps them; and the
    // desk judged by, as the Host makes it (`seats::judged`).
    let at = 1_899_999_000_000;
    let usage = |used: f64, reset_s: i64| {
        json!({ "status": "allowed", "limited": used >= 1.0, "used_5h": used,
            "reset_5h": reset_s, "used_7d": 0.2, "reset_7d": 1_900_400_000, "scoped": [] })
    };
    let list = |a: f64, b: f64| {
        json!({ "accounts": [
            { "alias": "a", "is_active": true, "usage": usage(a, 1_900_007_200) },
            { "alias": "b", "is_active": false, "usage": usage(b, 1_900_003_600) },
        ]})
    };
    let judged = |seats: &Seats| {
        let desk = seats.judged(true, at);
        judge(Accounts::Select, (CLAUDE, ""), true, &desk, at)
    };
    let hard = json!({ "type": "provider-limit", "kind": "hard_limit", "provider_id": "claude",
        "resets_at": quota::moment(1_900_007_200_000) });
    let hold = |desk: &Desk, seats: &Seats| {
        let pooled = judged(seats);
        assert_eq!(pooled.failover, Failover::Spare, "{pooled:?}");
        assert!(pooled.seat.is_some(), "{pooled:?}");
        desk.pooled
            .lock()
            .unwrap()
            .insert(CLAUDE.to_string(), pooled);
        assert!(desk.pooled(CLAUDE, hard.clone(), at).is_none());
    };

    // Seat a is used up, b has room: the limit is held, as a's.
    let desk = Desk::default();
    let mut seats = Seats::with_salt("a-salt");
    seats.read(CLAUDE, &list(1.0, 0.1), at);
    hold(&desk, &seats);
    // The switch never came, and b filled up too: no seat has room, and the tool is still on
    // a. The limit is told, with when the first seat regains room (b, in an hour).
    let mut stayed = Seats::with_salt("a-salt");
    stayed.read(CLAUDE, &list(1.0, 1.0), at);
    let pooled = judged(&stayed);
    assert_eq!(
        (pooled.failover, pooled.regains),
        (Failover::None, Some(1_900_003_600_000))
    );
    let told = desk.release(CLAUDE, &pooled, at).unwrap();
    assert_eq!(
        (&told["failover"], &told["pool_regains_at"]),
        (&json!("none"), &json!(quota::moment(1_900_003_600_000)))
    );

    // Held again; this time the Host switches to b. Judged on b, with b taken as used up,
    // no seat is left, but the limit was a's and the tool left a: nothing is told, then or
    // later.
    hold(&desk, &seats);
    seats.mark_active(CLAUDE, "b");
    let pooled = judged(&seats);
    assert_eq!(pooled.failover, Failover::None, "{pooled:?}");
    assert!(desk.release(CLAUDE, &pooled, at).is_none());
    assert!(desk.release(CLAUDE, &judged(&stayed), at).is_none());
}

#[test]
fn a_warning_is_told_through_the_seats_only_where_the_pool_is_near_its_end() {
    use clarp_kernel::quota_near::Failover;
    use clarp_kernel::recovery::Accounts;
    use clarp_kernel::seats::Seats;
    // The seats as the owner's tool lists them, read and kept as a Host keeps them, and the
    // desk judged by as the Host makes it (`seats::judged`).
    let at = 1_899_999_000_000;
    let usage = |five: f64| {
        json!({ "status": "allowed", "limited": false, "used_5h": five,
            "reset_5h": 1_900_007_200, "used_7d": 0.2, "reset_7d": 1_900_400_000, "scoped": [] })
    };
    let list = |a: f64, b: f64| {
        json!({ "accounts": [
            { "alias": "a", "is_active": true, "usage": usage(a) },
            { "alias": "b", "is_active": false, "usage": usage(b) },
        ]})
    };
    let read = |a: f64, b: f64| {
        let mut seats = Seats::with_salt("a-salt");
        seats.read(CLAUDE, &list(a, b), at);
        seats
    };
    let judged = |seats: &Seats, now: i64| {
        let desk = seats.judged(true, now);
        judge(Accounts::Select, (CLAUDE, ""), true, &desk, now)
    };
    let warning = json!({ "type": "provider-limit", "kind": "warning", "provider_id": "claude",
        "resets_at": quota::moment(1_900_007_200_000) });
    let desk = Desk::default();
    let set = |pooled: Pooled| {
        desk.pooled
            .lock()
            .unwrap()
            .insert(CLAUDE.to_string(), pooled);
    };

    // Seat a at 85% of its five hours, b with room: another seat would take the turn, so the
    // warning is not told, and is held as a's.
    let roomy = read(0.85, 0.1);
    let pooled = judged(&roomy, at);
    assert_eq!(pooled.near, Failover::Spare, "{pooled:?}");
    set(pooled);
    assert!(desk.pooled(CLAUDE, warning.clone(), at).is_none());
    assert!(desk.release(CLAUDE, &judged(&roomy, at), at).is_none());
    // b comes near its end too, and the tool is still on a: the pool is near its end, and the
    // warning is told, with failover none.
    let near_end = judged(&read(0.85, 0.9), at);
    assert_eq!(near_end.near, Failover::None, "{near_end:?}");
    let told = desk.release(CLAUDE, &near_end, at).unwrap();
    assert_eq!(
        (&told["kind"], &told["failover"]),
        (&json!("warning"), &json!("none"))
    );
    // A warning while that is known: told at once.
    set(judged(&read(0.85, 0.9), at));
    let told = desk.pooled(CLAUDE, warning.clone(), at).unwrap();
    assert_eq!(told["failover"], "none");

    // The reading of the seats is old: whether another seat would take the turn is not known,
    // and no warning is given, now or while that stays so.
    let old = judged(&read(0.85, 0.9), at + 2 * 3_600_000);
    assert_eq!(old.near, Failover::Unknown, "{old:?}");
    set(old.clone());
    assert!(desk.pooled(CLAUDE, warning, at + 2 * 3_600_000).is_none());
    assert!(desk.release(CLAUDE, &old, at + 2 * 3_600_000).is_none());
}

#[test]
fn the_keeper_judges_only_the_tools_with_a_pool_by_it() {
    use clarp_kernel::quota_near::Failover;
    let verdict = |near, used_up| Verdicts { near, used_up };
    let one = |tool: &str, near, used_up| -> BTreeMap<String, Vec<Verdicts>> {
        [(tool.to_string(), vec![verdict(near, used_up)])].into()
    };
    // A tool the Host keeps no pool of: told, runs low or spent.
    for spent in [false, true] {
        let any = one(CLAUDE, Failover::Spare, Failover::Spare);
        assert_eq!(pool_cancels(&any, "agy", spent), None);
    }
    // Not known: a warning is not given; a spent window is.
    let unknown = one(CLAUDE, Failover::Unknown, Failover::Unknown);
    assert_eq!(pool_cancels(&unknown, CLAUDE, false), Some(POOL_NOT_KNOWN));
    assert_eq!(pool_cancels(&unknown, CLAUDE, true), None);
    // Another seat would take the turn: neither.
    let spare = one(CODEX, Failover::Spare, Failover::Spare);
    assert_eq!(pool_cancels(&spare, CODEX, false), Some(POOL_TAKES_IT));
    assert_eq!(pool_cancels(&spare, CODEX, true), Some(POOL_TAKES_IT));
    // No seat would: both are told.
    let none = one(CODEX, Failover::None, Failover::None);
    assert_eq!(pool_cancels(&none, CODEX, false), None);
    assert_eq!(pool_cancels(&none, CODEX, true), None);
    // Each agent's model: told where the turn of any one of them would find no seat; where
    // one would move and another's cannot be told, what is known is that it is not known.
    let both = |first, second| -> BTreeMap<String, Vec<Verdicts>> {
        let all = vec![verdict(first, first), verdict(second, second)];
        [(CLAUDE.to_string(), all)].into()
    };
    let one_left = both(Failover::Spare, Failover::None);
    assert_eq!(pool_cancels(&one_left, CLAUDE, false), None);
    let mixed = both(Failover::Spare, Failover::Unknown);
    assert_eq!(pool_cancels(&mixed, CLAUDE, false), Some(POOL_NOT_KNOWN));
    assert_eq!(
        pool_cancels(&both(Failover::Spare, Failover::Spare), CLAUDE, false),
        Some(POOL_TAKES_IT)
    );
}

#[test]
fn the_seats_are_read_for_an_old_reading_once_a_minute_and_less_often_while_it_stays_old() {
    let desk = Desk::default();
    let minute = 60_000;
    assert!(desk.may_read(0));
    // One read for every tool: a second ask in the same minute reads nothing.
    assert!(!desk.may_read(minute - 1));
    assert!(desk.may_read(minute));
    // Reads that leave the reading old: two minutes, then four, to sixteen at most.
    desk.read_done(false);
    assert!(!desk.may_read(2 * minute + minute - 1));
    assert!(desk.may_read(3 * minute));
    desk.read_done(false);
    assert!(!desk.may_read(3 * minute + 4 * minute - 1));
    assert!(desk.may_read(7 * minute));
    for _ in 0..10 {
        desk.read_done(false);
    }
    assert!(!desk.may_read(7 * minute + 16 * minute - 1));
    assert!(desk.may_read(23 * minute));
    // A read that makes it fresh: once a minute again.
    desk.read_done(true);
    assert!(desk.may_read(24 * minute));
}

#[test]
fn a_warning_held_while_the_reading_is_old_is_told_after_the_next_read_through_the_seats() {
    use clarp_kernel::quota_near::Failover;
    use clarp_kernel::recovery::Accounts;
    use clarp_kernel::seats::Seats;
    // The seats as the owner's tool lists them, read and kept as a Host keeps them, and the
    // desk judged by as the Host makes it (`seats::judged`): a at 85% of its five hours, the
    // seat in use; b at 90%, no room to spare.
    let at = 1_899_999_000_000;
    let usage = |five: f64| {
        json!({ "status": "allowed", "limited": false, "used_5h": five,
            "reset_5h": 1_900_007_200, "used_7d": 0.2, "reset_7d": 1_900_400_000, "scoped": [] })
    };
    let list = json!({ "accounts": [
        { "alias": "a", "is_active": true, "usage": usage(0.85) },
        { "alias": "b", "is_active": false, "usage": usage(0.9) },
    ]});
    let read_at = |when: i64| {
        let mut seats = Seats::with_salt("a-salt");
        seats.read(CLAUDE, &list, when);
        seats
    };
    let judged = |seats: &Seats, now: i64| {
        let desk = seats.judged(true, now);
        judge(Accounts::Select, (CLAUDE, ""), true, &desk, now)
    };
    let warning = json!({ "type": "provider-limit", "kind": "warning", "provider_id": "claude",
        "resets_at": quota::moment(1_900_007_200_000) });
    let desk = Desk::default();
    // Judged on a; then twenty minutes pass with no reading: the judgement no longer holds.
    let first = judged(&read_at(at), at);
    assert!(first.seat.is_some(), "{first:?}");
    desk.pooled
        .lock()
        .unwrap()
        .insert(CLAUDE.to_string(), first);
    let later = at + 20 * 60_000;
    // The warning comes now: not known whether another seat would take the turn, so it is
    // not told, and it is held as a's.
    assert!(desk.pooled(CLAUDE, warning, later).is_none());
    // The seats are read again, the tool still on a, and no seat has room to spare: told,
    // with failover none.
    let again = judged(&read_at(later), later);
    assert_eq!(again.near, Failover::None, "{again:?}");
    let told = desk.release(CLAUDE, &again, later).unwrap();
    assert_eq!(
        (&told["kind"], &told["failover"]),
        (&json!("warning"), &json!("none"))
    );
}

#[test]
fn a_limit_held_before_any_seat_was_judged_is_of_the_first_seat_judged() {
    use clarp_kernel::quota_near::Failover;
    let desk = Desk::default();
    let warning = json!({ "type": "provider-limit", "kind": "warning", "provider_id": "codex",
        "resets_at": quota::moment(9_000_000) });
    // Nothing judged yet: held, of no seat.
    assert!(desk.pooled(CODEX, warning, 0).is_none());
    let pooled = |near, seat: &str| Pooled {
        failover: near,
        near,
        regains: None,
        until_ms: 9_000,
        seat: Some(seat.to_string()),
    };
    // The first judgement: on a, and another seat would take the turn. Not told, and now
    // held as a's.
    assert!(
        desk.release(CODEX, &pooled(Failover::Spare, "a"), 1_000)
            .is_none()
    );
    // On a still, and no seat would: told, with failover none.
    let told = desk
        .release(CODEX, &pooled(Failover::None, "a"), 2_000)
        .unwrap();
    assert_eq!(
        (&told["kind"], &told["failover"]),
        (&json!("warning"), &json!("none"))
    );
}

#[test]
fn a_warning_that_comes_while_the_judgement_is_old_is_of_the_seat_last_judged() {
    use clarp_kernel::quota_near::Failover;
    let desk = Desk::default();
    let pooled = |near, until_ms| Pooled {
        failover: near,
        near,
        regains: None,
        until_ms,
        seat: Some("a".to_string()),
    };
    // Judged on seat a; that judgement no longer holds when the warning comes.
    desk.pooled
        .lock()
        .unwrap()
        .insert(CODEX.to_string(), pooled(Failover::None, 1_000));
    let warning = json!({ "type": "provider-limit", "kind": "warning", "provider_id": "codex",
        "resets_at": quota::moment(9_000_000) });
    // Not known now: not told, held as a's.
    assert!(desk.pooled(CODEX, warning, 2_000).is_none());
    // The seats are read again, the tool still on a, and no seat would take the turn: told.
    let told = desk
        .release(CODEX, &pooled(Failover::None, 9_000), 3_000)
        .unwrap();
    assert_eq!(
        (&told["kind"], &told["failover"]),
        (&json!("warning"), &json!("none"))
    );
}

#[test]
fn the_keyed_digest_is_hmac_sha_256() {
    // The second case of RFC 4231, and a key longer than a block (Python's `hmac` says
    // the same of both).
    assert_eq!(
        hex(&keyed(b"Jefe", b"what do ya want for nothing?")),
        "5bdcc146bf60754e6a042426089575c75a003f089d2739839dec58b964ec3843"
    );
    assert_eq!(
        hex(&keyed(&[b'k'; 100], b"longer than a block")),
        "0778aaa1a01766e6369f9e44945a2b111ae8cdf21c31421d517915da7bb0eab3"
    );
}

#[test]
fn a_login_is_named_without_what_is_in_it() {
    let file = |account: &str, token: &str| {
        json!({ "auth_mode": "chatgpt", "tokens": { "account_id": account, "access_token": token } })
            .to_string()
            .into_bytes()
    };
    let one = named(&file("an-account", "a-token"), b"a key", 7).unwrap();
    // Neither the account nor the token is in the names, and the names are the same
    // whenever they are made of the same login with the same key.
    for name in [&one.generation, &one.account] {
        assert!(
            !name.contains("an-account") && !name.contains("a-token"),
            "{name}"
        );
    }
    assert_eq!(one.generation.len(), "auth-".len() + 24);
    assert_eq!(one.account.len(), "account-".len() + 24);
    assert_eq!(one.since_ms, 7);
    let again = named(&file("an-account", "a-token"), b"a key", 7).unwrap();
    assert_eq!(
        (&again.generation, &again.account),
        (&one.generation, &one.account)
    );
    // The login renewed: another login, the same account.
    let renewed = named(&file("an-account", "another-token"), b"a key", 7).unwrap();
    assert_ne!(renewed.generation, one.generation);
    assert_eq!(renewed.account, one.account);
    // Another account: another of both. Another key: another of both.
    let other = named(&file("another-account", "a-token"), b"a key", 7).unwrap();
    assert!(other.generation != one.generation && other.account != one.account);
    let elsewhere = named(&file("an-account", "a-token"), b"another key", 7).unwrap();
    assert!(elsewhere.generation != one.generation && elsewhere.account != one.account);
    // What is no login of an account.
    let key_of_the_provider = json!({ "auth_mode": "apikey", "OPENAI_API_KEY": "a-key" });
    let no_account = json!({ "auth_mode": "chatgpt", "tokens": { "access_token": "a-token" } });
    let no_token = json!({ "auth_mode": "chatgpt", "tokens": { "account_id": "an-account" } });
    for none in [
        key_of_the_provider,
        no_account,
        no_token,
        json!({}),
        json!("a text"),
    ] {
        assert!(
            named(none.to_string().as_bytes(), b"a key", 7).is_none(),
            "{none}"
        );
    }
    assert!(named(b"not json", b"a key", 7).is_none());
}

#[test]
fn the_newest_record_of_a_rollout_is_read_from_its_end() {
    let dir = std::env::temp_dir().join(format!("clarp-quota-{}", crate::ids::hex(6)));
    std::fs::create_dir_all(&dir).unwrap();
    let rollout = dir.join("rollout.jsonl");
    let count = |at: &str, used: f64| {
        json!({
            "timestamp": at, "ordinal": 1, "type": "event_msg",
            "payload": {
                "type": "token_count",
                "info": { "total_token_usage": { "input_tokens": 5 } },
                "rate_limits": {
                    "limit_id": "codex",
                    "primary": { "used_percent": used, "window_minutes": 10_080, "resets_at": 1_900_400_000 },
                    "secondary": null,
                },
            },
        })
        .to_string()
    };
    // Lines that are no record: another event, a count of tokens without a record, a
    // record in an event that is no count of tokens, a line that is no event at all.
    let other = json!({ "timestamp": "2030-03-17T17:46:42.000Z", "type": "response_item", "payload": { "type": "message" } }).to_string();
    let bare = json!({ "timestamp": "2030-03-17T17:46:43.000Z", "type": "event_msg", "payload": { "type": "token_count", "info": null, "rate_limits": null } }).to_string();
    let elsewhere = json!({ "timestamp": "2030-03-17T17:46:44.000Z", "type": "event_msg", "payload": { "type": "other", "rate_limits": { "primary": {} } } }).to_string();
    let lines = [
        count("2030-03-17T17:46:40.000Z", 10.0),
        count("2030-03-17T17:46:41.500Z", 12.5),
        other,
        bare,
        elsewhere,
        "\"rate_limits\" and no event".to_string(),
    ];
    std::fs::write(&rollout, lines.join("\n") + "\n").unwrap();
    let (record, written_ms) = newest_record(&rollout).unwrap();
    assert_eq!(record["primary"]["used_percent"], 12.5);
    assert_eq!(written_ms, 1_900_000_001_500);
    // A rollout longer than what is read of it: the newest record is found all the same,
    // and one that lies before what is read is not looked for.
    let filler = format!("{}\n", "x".repeat(1023)).repeat(1100);
    std::fs::write(&rollout, format!("{}\n{filler}{}\n", lines[0], lines[1])).unwrap();
    assert_eq!(newest_record(&rollout).unwrap().1, 1_900_000_001_500);
    std::fs::write(&rollout, format!("{}\n{filler}", lines[0])).unwrap();
    assert!(newest_record(&rollout).is_none());
    assert!(newest_record(&dir.join("none.jsonl")).is_none());
    std::fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn a_record_is_taken_once_and_only_of_the_login_that_is_there() {
    // Written after the login was, nothing kept: taken, as seen when it was written.
    assert_eq!(taken(1_000, 900, None, 5_000), Some(1_000));
    // A clock ahead: no later than now.
    assert_eq!(taken(9_000, 900, None, 5_000), Some(5_000));
    // Written before the login file was: of the login before.
    assert_eq!(taken(1_000, 1_001, None, 5_000), None);
    assert_eq!(taken(1_000, 1_000, None, 5_000), Some(1_000));
    // No newer than the newest kept: read before.
    assert_eq!(taken(1_000, 900, Some(1_000), 5_000), None);
    assert_eq!(taken(1_000, 900, Some(2_000), 5_000), None);
    assert_eq!(taken(1_001, 900, Some(1_000), 5_000), Some(1_001));
}

#[test]
fn a_turn_completes_after_the_word_of_its_account_it_gave() {
    // Its end line in the same millisecond as its word: after the word all the same.
    assert_eq!(completed_at(1_000, Some(1_000), 5_000), 1_001);
    // An end after its word, or a turn that gave none: when it ended.
    assert_eq!(completed_at(1_200, Some(1_000), 5_000), 1_200);
    assert_eq!(completed_at(1_000, None, 5_000), 1_000);
    // A clock ahead: no later than now, but for the moment after its word.
    assert_eq!(completed_at(9_000, None, 5_000), 5_000);
    assert_eq!(completed_at(9_000, Some(5_000), 5_000), 5_001);
}

#[test]
fn a_claude_account_is_told_by_who_claude_code_says_is_logged_in() {
    let above = std::env::temp_dir().join(format!("clarp-claude-who-{}", crate::ids::hex(6)));
    let config = above.join("claude");
    std::fs::create_dir_all(config.join("profiles")).unwrap();
    let write = |file: &Path, said: Value| std::fs::write(file, said.to_string()).unwrap();
    // Nothing says who: no marker.
    assert_eq!(claude_marker(&config), None);
    // The login file itself says who, where nothing else does.
    let login = json!({ "accessToken": "a-token", "accountUuid": "acct-1" });
    write(
        &config.join(".credentials.json"),
        json!({ "claudeAiOauth": login }),
    );
    assert_eq!(claude_marker(&config).unwrap(), "cred:acct-1\0\0");
    // The profile that is in place counts before that.
    std::fs::write(config.join("profiles/.current_profile"), " work \n").unwrap();
    assert_eq!(claude_marker(&config).unwrap(), "profile:work");
    // Claude Code's own file counts before both: beside its directory, and in it first.
    let who = json!({ "accountUuid": " acct-2 ", "organizationUuid": "org-2", "emailAddress": "Someone@Example.Org" });
    write(&above.join(".claude.json"), json!({ "oauthAccount": who }));
    let beside = "oauth:acct-2\0org-2\0someone@example.org";
    assert_eq!(claude_marker(&config).unwrap(), beside);
    write(
        &config.join(".claude.json"),
        json!({ "oauthAccount": { "organizationUuid": "org-3" } }),
    );
    assert_eq!(claude_marker(&config).unwrap(), "oauth:\0org-3\0");
    // A file that names nobody is passed over for the next.
    write(&config.join(".claude.json"), json!({ "oauthAccount": {} }));
    assert_eq!(claude_marker(&config).unwrap(), beside);
    write(&config.join(".claude.json"), json!({ "numStartups": 4 }));
    assert_eq!(claude_marker(&config).unwrap(), beside);
    std::fs::write(config.join(".claude.json"), "not json").unwrap();
    assert_eq!(claude_marker(&config).unwrap(), beside);
    // The name made of a marker says nothing of it, and is the same for the same.
    let named = name_of(
        b"a key",
        "claude-account",
        &format!("claude-account\0{beside}"),
    );
    assert_eq!(named.len(), "claude-account-".len() + 24);
    assert!(
        !named.contains("acct") && !named.contains("someone"),
        "{named}"
    );
    assert_eq!(
        named,
        name_of(
            b"a key",
            "claude-account",
            &format!("claude-account\0{beside}")
        )
    );
    assert_ne!(
        named,
        name_of(
            b"another key",
            "claude-account",
            &format!("claude-account\0{beside}")
        )
    );
    std::fs::remove_dir_all(&above).unwrap();
}
