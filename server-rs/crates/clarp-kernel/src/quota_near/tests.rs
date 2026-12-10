use super::*;

const NOW: i64 = 1_900_000_000_000;

fn window<'a>(kind: &'a str, used: f64, resets_at: Option<&'a str>, fresh: bool) -> Window<'a> {
    Window {
        kind,
        used,
        resets_at,
        fresh,
        observed_at_ms: NOW - 60_000,
    }
}

#[test]
fn a_window_is_near_from_its_share_until_it_is_all_used() {
    let later = Some("2030-03-17T19:00:00Z");
    assert_eq!(moment(NOW), "2030-03-17T17:46:40Z");
    // Below the five hours' share, at it, and all used.
    assert!(nearest("codex", [window("five_hour", 79.9, later, true)], NOW).is_none());
    let at = nearest("codex", [window("five_hour", 80.0, later, true)], NOW).unwrap();
    assert_eq!(
        at,
        json!({
            "state": "near", "provider_id": "codex", "reason": "usage_limit",
            "window": "five_hour", "used_percentage": 80.0,
            "resets_at": "2030-03-17T19:00:00Z", "observed_at": "2030-03-17T17:45:40Z",
        })
    );
    assert!(nearest("codex", [window("five_hour", 100.0, later, true)], NOW).is_none());
    // The week warns later: at 85 it does not, at 90 it does.
    assert!(nearest("claude", [window("seven_day", 85.0, later, true)], NOW).is_none());
    let week = nearest("claude", [window("seven_day", 90.0, later, true)], NOW).unwrap();
    assert_eq!(week["window"], "seven_day");
    // Of two near, the more used.
    let both = [
        window("five_hour", 82.0, later, true),
        window("seven_day", 95.5, Some("2030-03-20T00:00:00Z"), true),
    ];
    let named = nearest("claude", both, NOW).unwrap();
    assert_eq!(
        (named["window"].as_str(), named["used_percentage"].as_f64()),
        (Some("seven_day"), Some(95.5))
    );
}

#[test]
fn a_near_window_stands_until_it_begins_anew() {
    // Old words of a window whose reset is still ahead stand: what is used only grows.
    let ahead = window("five_hour", 90.0, Some("2030-03-17T19:00:00Z"), false);
    assert!(nearest("codex", [ahead], NOW).is_some());
    // Its reset passed: it is no longer near, fresh or not.
    let passed = window("five_hour", 90.0, Some("2030-03-17T17:46:40Z"), true);
    assert!(nearest("codex", [passed], NOW).is_none());
    // No reset said: it stands while the word is fresh.
    for unsaid in [None, Some("")] {
        assert!(nearest("claude", [window("five_hour", 90.0, unsaid, true)], NOW).is_some());
        assert!(nearest("claude", [window("five_hour", 90.0, unsaid, false)], NOW).is_none());
        let row = nearest("claude", [window("five_hour", 90.0, unsaid, true)], NOW).unwrap();
        assert!(row["resets_at"].is_null());
    }
}

fn desk(enabled: bool, mode: &str, read: Value) -> Value {
    json!({
        "switcher": { "enabled": enabled, "lanes": [{ "provider": "claude", "mode": mode }] },
        "providers": [read],
    })
}

fn read(accounts: Value) -> Value {
    json!({
        "provider": "claude", "inventory": "ok", "stale": false, "read_state": "ok",
        "accounts": accounts,
    })
}

fn seat(active: bool, state: &str, windows: &[(&str, Option<f64>, bool)]) -> Value {
    let windows: Vec<Value> = windows
        .iter()
        .map(|(kind, used, stale)| json!({ "kind": kind, "used_ratio": used, "stale": stale }))
        .collect();
    json!({ "active_default": active, "state": state, "windows": windows })
}

#[test]
fn another_seat_takes_the_turn_only_where_the_host_moves_to_it_and_it_has_room() {
    let in_use = seat(
        true,
        "ok",
        &[("5h", Some(0.85), false), ("7d", Some(0.2), false)],
    );
    let spare = seat(
        false,
        "ok",
        &[("5h", Some(0.1), false), ("7d", Some(0.3), false)],
    );
    let full = seat(
        false,
        "ok",
        &[("5h", Some(0.81), false), ("7d", Some(0.3), false)],
    );
    let week = seat(
        false,
        "ok",
        &[("5h", Some(0.1), false), ("7d", Some(0.9), false)],
    );
    let out = seat(false, "exhausted", &[]);
    let unread = seat(false, "unknown", &[]);
    let old = seat(
        false,
        "ok",
        &[("5h", Some(0.1), true), ("7d", Some(0.3), false)],
    );
    let select = |desk: &Value, selector: bool| {
        failover(
            Accounts::Select,
            "claude",
            "claude-opus-5-5",
            selector,
            desk,
        )
    };
    let with = |accounts: Value| desk(true, "automatic", read(accounts));
    // The modes that say it without a desk.
    let any = with(json!([in_use, spare]));
    assert_eq!(
        failover(Accounts::None, "claude", "", true, &any),
        Failover::None
    );
    assert_eq!(
        failover(Accounts::Follow, "claude", "", true, &any),
        Failover::Unknown
    );
    // A seat with room, and the switcher moves to it, or the pool's selector does (with a
    // selector the desk is on, whatever the switcher's lane says).
    assert_eq!(select(&any, false), Failover::Spare);
    assert_eq!(
        select(&desk(true, "notify", read(json!([in_use, spare]))), true),
        Failover::Spare
    );
    // Nothing moves the tool: none would, whatever seat has room.
    assert_eq!(
        select(
            &desk(false, "automatic", read(json!([in_use, spare]))),
            false
        ),
        Failover::None
    );
    assert_eq!(
        select(&desk(true, "notify", read(json!([in_use, spare]))), false),
        Failover::None
    );
    // No other seat has room: near its own share, out, or signed out.
    assert_eq!(
        select(&with(json!([in_use, full, week, out])), false),
        Failover::None
    );
    assert_eq!(select(&with(json!([in_use])), false), Failover::None);
    // One that cannot be judged: unknown, unless another has room.
    assert_eq!(
        select(&with(json!([in_use, full, unread])), false),
        Failover::Unknown
    );
    assert_eq!(
        select(&with(json!([in_use, old])), false),
        Failover::Unknown
    );
    assert_eq!(
        select(&with(json!([in_use, unread, spare])), false),
        Failover::Spare
    );
    // A reading that is old, failed or not there: unknown.
    let mut stale = read(json!([in_use, spare]));
    stale["stale"] = json!(true);
    assert_eq!(
        select(&desk(true, "automatic", stale), false),
        Failover::Unknown
    );
    let mut failed = read(json!([in_use, spare]));
    failed["read_state"] = json!("failed");
    assert_eq!(
        select(&desk(true, "automatic", failed), false),
        Failover::Unknown
    );
    assert_eq!(select(&json!({}), true), Failover::Unknown);
    // A reading of no account at all: no other seat.
    let mut empty = read(json!([]));
    empty["inventory"] = json!("empty");
    assert_eq!(
        select(&desk(true, "automatic", empty), false),
        Failover::None
    );
}

#[test]
fn a_seat_whose_window_began_anew_since_it_was_read_has_room() {
    let in_use = seat(true, "ok", &[("5h", Some(0.85), false)]);
    // As the desk serves a window whose reset passed since it was read: no number, stale.
    let anew = json!({ "active_default": false, "state": "ok", "windows": [
        { "kind": "5h", "used_ratio": null, "stale": true, "resets_at": NOW - 1_000 },
        { "kind": "7d", "used_ratio": 0.3, "stale": false, "resets_at": NOW + 1_000_000 },
    ]});
    let mut served = desk(true, "automatic", read(json!([in_use, anew])));
    served["served_at"] = json!(NOW);
    let of = failover(Accounts::Select, "claude", "", false, &served);
    assert_eq!(of, Failover::Spare);
    // Not yet begun anew, and no number: it cannot be judged.
    served["served_at"] = json!(NOW - 2_000);
    let of = failover(Accounts::Select, "claude", "", false, &served);
    assert_eq!(of, Failover::Unknown);
}

#[test]
fn a_seat_blocked_for_the_agents_model_takes_none_of_its_turns() {
    let in_use = seat(true, "ok", &[("5h", Some(0.85), false)]);
    let no_opus = seat(
        false,
        "ok",
        &[
            ("5h", Some(0.1), false),
            ("7d", Some(0.3), false),
            ("model:opus", Some(0.95), false),
        ],
    );
    let desk = desk(true, "automatic", read(json!([in_use, no_opus])));
    let of = |model: &str| failover(Accounts::Select, "claude", model, false, &desk);
    assert_eq!(of("claude-opus-5-5"), Failover::None);
    assert_eq!(of("claude-sonnet-5-5"), Failover::Spare);
    // A model of no family that is known: every family's window bears on it.
    assert_eq!(of(""), Failover::None);
    assert_eq!(of("some-model"), Failover::None);
}

#[test]
fn the_row_says_whether_failover_was_known() {
    let near = nearest(
        "codex",
        [window(
            "five_hour",
            84.0,
            Some("2030-03-17T19:00:00Z"),
            true,
        )],
        NOW,
    )
    .unwrap();
    assert!(row(&near, Failover::Spare).is_null());
    assert_eq!(row(&near, Failover::None)["failover"], "none");
    // Not known whether another seat would take it: no warning.
    assert!(row(&near, Failover::Unknown).is_null());
    assert_eq!(row(&near, Failover::None)["used_percentage"], 84.0);
    // A reset the tool gave with parts of a second or another offset is written in UTC to
    // the second.
    let odd = window(
        "five_hour",
        84.0,
        Some("2030-03-17T21:00:00.597645+02:00"),
        true,
    );
    let near = nearest("claude", [odd], NOW).unwrap();
    assert_eq!(near["resets_at"], "2030-03-17T19:00:00Z");
}

/// A seat whose windows say when they begin anew: (kind, used, resets_at).
fn timed(alias: &str, active: bool, state: &str, windows: &[(&str, f64, i64)]) -> Value {
    let windows: Vec<Value> = windows
        .iter()
        .map(|(kind, used, resets)| {
            json!({ "kind": kind, "used_ratio": used, "stale": false, "resets_at": resets })
        })
        .collect();
    json!({ "alias": alias, "active_default": active, "state": state, "windows": windows })
}

fn served(accounts: Value) -> Value {
    let mut read = read(accounts);
    read["observed_at"] = json!(NOW - 60_000);
    let mut desk = desk(true, "automatic", read);
    desk["served_at"] = json!(NOW);
    desk
}

/// A seat as the switcher reads it: what is left of its five hours and its week, in percent.
fn sw(alias: &str, active: bool, left: Option<i64>, week: Option<i64>) -> Value {
    json!({ "alias": alias, "active": active, "remaining": left, "secondary": week })
}

/// The desk with the switcher's reading of Claude's seats beside it.
fn judged_by(mut desk: Value, seats: Value) -> Value {
    desk["switcher_seats"]["claude"] = seats;
    desk
}

const HOUR: i64 = 3_600_000;

#[test]
fn a_used_up_account_says_nothing_where_the_switcher_would_move_the_turn() {
    let in_use = timed("work", true, "exhausted", &[("5h", 1.0, NOW + 2 * HOUR)]);
    // At 92% of its five hours: too near to spare a warning, room enough to take a turn.
    let nearly = timed(
        "nearly",
        false,
        "ok",
        &[("5h", 0.92, NOW + HOUR), ("7d", 0.4, NOW + 90 * HOUR)],
    );
    let seats = json!([
        sw("work", true, Some(0), Some(60)),
        sw("nearly", false, Some(8), Some(60))
    ]);
    let desk = judged_by(served(json!([in_use, nearly])), seats);
    let model = "claude-opus-5-5";
    assert_eq!(
        failover(Accounts::Select, "claude", model, false, &desk),
        Failover::None
    );
    let (of, regains) = used_up_failover(Accounts::Select, "claude", model, false, &desk);
    assert_eq!((of, regains), (Failover::Spare, None));
    let row = json!({ "state": "exhausted", "resets_at": moment(NOW + 2 * HOUR) });
    assert!(used_up_row(&row, Failover::Spare, None).is_null());
    // No switcher's reading beside the desk: it cannot be told.
    let bare = served(json!([in_use, nearly]));
    assert_eq!(
        used_up_failover(Accounts::Select, "claude", model, false, &bare).0,
        Failover::Unknown
    );
}

#[test]
fn the_switchers_own_reading_decides_what_the_desks_windows_do_not_show() {
    let in_use = timed("work", true, "exhausted", &[("5h", 1.0, NOW + 2 * HOUR)]);
    let roomy = |alias: &str| {
        timed(
            alias,
            false,
            "ok",
            &[("5h", 0.1, NOW + HOUR), ("7d", 0.2, NOW + 90 * HOUR)],
        )
    };
    let desk = served(json!([in_use, roomy("spare")]));
    let of = |seats: Value, model: &str| {
        let desk = judged_by(desk.clone(), seats);
        used_up_failover(Accounts::Select, "claude", model, true, &desk).0
    };
    let work = sw("work", true, Some(0), Some(60));
    // Not available, as the tool said: the switcher reads it as without room.
    let unavailable = json!([work, sw("spare", false, Some(0), Some(80))]);
    assert_eq!(of(unavailable, ""), Failover::None);
    // Closed to Opus: Opus's turn stays, Sonnet's moves.
    let mut blocked = sw("spare", false, Some(90), Some(80));
    blocked["blocked_models"] = json!(["opus"]);
    let closed = json!([work, blocked]);
    assert_eq!(of(closed.clone(), "claude-opus-5-5"), Failover::None);
    assert_eq!(of(closed, "claude-sonnet-5-5"), Failover::Spare);
    // Its week is used, but it may run over: the switcher takes it.
    let mut over = sw("spare", false, Some(90), Some(0));
    over["overage"] = json!(true);
    assert_eq!(of(json!([work, over]), ""), Failover::Spare);
    let over_not = json!([work, sw("spare", false, Some(90), Some(0))]);
    assert_eq!(of(over_not, ""), Failover::None);
    // Read as degraded: of no family can it be told that it has room.
    let mut degraded = sw("spare", false, Some(90), Some(80));
    degraded["degraded"] = json!(true);
    assert_eq!(
        of(json!([work, degraded]), "claude-opus-5-5"),
        Failover::None
    );
    // No seat read as the one in use: it cannot be told.
    let none_active = json!([
        sw("work", false, Some(0), Some(60)),
        sw("spare", false, Some(90), Some(80))
    ]);
    assert_eq!(of(none_active, ""), Failover::Unknown);
}

#[test]
fn where_every_seat_is_used_up_the_row_names_the_soonest_a_seat_for_the_model_regains_room() {
    let in_use = timed("work", true, "exhausted", &[("5h", 1.0, NOW + 3 * HOUR)]);
    // One seat back in an hour, but its Opus week is full for four days; one back in two
    // hours for every model; one signed out.
    let no_opus = timed(
        "no-opus",
        false,
        "exhausted",
        &[
            ("5h", 1.0, NOW + HOUR),
            ("model:opus", 1.0, NOW + 96 * HOUR),
        ],
    );
    let soon = timed(
        "soon",
        false,
        "exhausted",
        &[("5h", 1.0, NOW + 2 * HOUR), ("7d", 0.5, NOW + 90 * HOUR)],
    );
    let out = timed("out", false, "auth_error", &[]);
    let seats = json!([
        sw("work", true, Some(0), Some(50)),
        sw("no-opus", false, Some(0), Some(50)),
        sw("soon", false, Some(0), Some(50)),
        sw("out", false, None, None),
    ]);
    let desk = judged_by(served(json!([in_use, no_opus, soon, out])), seats);
    let of = |model: &str| used_up_failover(Accounts::Select, "claude", model, true, &desk);
    assert_eq!(
        of("claude-opus-5-5"),
        (Failover::None, Some(NOW + 2 * HOUR))
    );
    assert_eq!(of("claude-sonnet-5-5"), (Failover::None, Some(NOW + HOUR)));
    let said = json!({
        "state": "exhausted", "provider_id": "claude", "reason": "usage_limit",
        "window": "five_hour", "used_percentage": 100.0, "resets_at": moment(NOW + 3 * HOUR),
    });
    let row = used_up_row(&said, Failover::None, Some(NOW + 2 * HOUR));
    assert_eq!(
        (
            &row["state"],
            &row["failover"],
            &row["resets_at"],
            &row["window"]
        ),
        (
            &json!("exhausted"),
            &json!("none"),
            &json!(moment(NOW + 2 * HOUR)),
            &json!("five_hour")
        )
    );
    // A moment of the pool later than the tool's own reset leaves the tool's.
    let row = used_up_row(&said, Failover::None, Some(NOW + 5 * HOUR));
    assert_eq!(row["resets_at"], json!(moment(NOW + 3 * HOUR)));
}

#[test]
fn at_the_moment_a_seat_regains_room_the_row_keeps_that_moment_and_never_a_later_one() {
    // The seat `soon` was used up until NOW - 1s; the reading was taken before, so the desk
    // serves it as no longer known, its window without a number. A stale full week of
    // another seat still counts by its reset.
    let in_use = timed("work", true, "exhausted", &[("5h", 1.0, NOW + 3 * HOUR)]);
    let soon = json!({ "alias": "soon", "active_default": false, "state": "unknown", "windows": [
        { "kind": "5h", "used_ratio": null, "stale": true, "resets_at": NOW - 1_000 },
    ]});
    let week = json!({ "alias": "week", "active_default": false, "state": "exhausted", "windows": [
        { "kind": "5h", "used_ratio": 1.0, "stale": false, "resets_at": NOW + HOUR },
        { "kind": "7d", "used_ratio": 1.0, "stale": true, "resets_at": NOW + 40 * HOUR },
    ]});
    let seats = json!([
        sw("work", true, Some(0), Some(50)),
        sw("soon", false, Some(0), Some(50)),
        sw("week", false, Some(0), Some(0)),
    ]);
    let desk = judged_by(served(json!([in_use, soon, week])), seats);
    let (of, regains) = used_up_failover(Accounts::Select, "claude", "", true, &desk);
    assert_eq!((of, regains), (Failover::None, Some(NOW - 1_000)));
    // Of `week` alone: its last full window, the stale week, not the five hours.
    let desk = judged_by(
        served(json!([timed("work", true, "exhausted", &[]), week])),
        json!([
            sw("work", true, Some(0), Some(50)),
            sw("week", false, Some(0), Some(0))
        ]),
    );
    let (_, regains) = used_up_failover(Accounts::Select, "claude", "", true, &desk);
    assert_eq!(regains, Some(NOW + 40 * HOUR));
    // A seat whose row keeps failing carries windows that reset days before this reading:
    // that moment is no answer, and the row names the next real one.
    let failing = json!({ "alias": "failing", "active_default": false, "state": "unknown", "windows": [
        { "kind": "5h", "used_ratio": null, "stale": true, "resets_at": NOW - 48 * HOUR },
    ]});
    let desk = judged_by(
        served(json!([in_use, failing])),
        json!([
            sw("work", true, Some(0), Some(50)),
            sw("failing", false, None, None)
        ]),
    );
    let (_, regains) = used_up_failover(Accounts::Select, "claude", "", true, &desk);
    assert_eq!(regains, Some(NOW + 3 * HOUR));
    let summary = pool("claude", &desk).unwrap();
    assert_eq!(summary["next_reset_at"], json!(moment(NOW + 3 * HOUR)));
    // Beside it, a seat that really regained room since the reading: its moment is the
    // row's, so the Host reads the seats again for it, and the failing seat's old one does
    // not stand in its way.
    let desk = judged_by(
        served(json!([in_use, failing, soon])),
        json!([
            sw("work", true, Some(0), Some(50)),
            sw("failing", false, None, None),
            sw("soon", false, Some(0), Some(50)),
        ]),
    );
    let (_, regains) = used_up_failover(Accounts::Select, "claude", "", true, &desk);
    assert_eq!(regains, Some(NOW - 1_000));
}

#[test]
fn a_near_seat_is_judged_alike_whatever_order_its_windows_come_in() {
    let in_use = seat(true, "ok", &[("5h", Some(0.85), false)]);
    let full_then_old = seat(
        false,
        "ok",
        &[("5h", Some(0.9), false), ("7d", Some(0.1), true)],
    );
    let old_then_full = seat(
        false,
        "ok",
        &[("7d", Some(0.1), true), ("5h", Some(0.9), false)],
    );
    for other in [full_then_old, old_then_full] {
        let desk = desk(true, "automatic", read(json!([in_use, other])));
        assert_eq!(
            failover(Accounts::Select, "claude", "", false, &desk),
            Failover::None
        );
    }
}

#[test]
fn a_tool_without_a_pool_says_its_used_up_account_as_before() {
    let in_use = timed("work", true, "exhausted", &[("5h", 1.0, NOW + 3 * HOUR)]);
    let spare = timed(
        "spare",
        false,
        "ok",
        &[("5h", 0.1, NOW + HOUR), ("7d", 0.1, NOW + HOUR)],
    );
    let seats = json!([
        sw("work", true, Some(0), Some(60)),
        sw("spare", false, Some(90), Some(90))
    ]);
    let desk = judged_by(served(json!([in_use, spare])), seats);
    // Nothing moves the tool, or nobody switches logins: the row stands, its reset its own.
    let no_switcher = {
        let mut desk = desk.clone();
        desk["switcher"]["enabled"] = json!(false);
        desk
    };
    for (accounts, desk) in [(Accounts::Select, &no_switcher), (Accounts::None, &desk)] {
        assert_eq!(
            used_up_failover(accounts, "claude", "", false, desk),
            (Failover::None, None)
        );
    }
    // Beside another Host that switches: not this Host's to know.
    assert_eq!(
        used_up_failover(Accounts::Follow, "claude", "", true, &desk),
        (Failover::Unknown, None)
    );
    let said = json!({ "state": "exhausted", "resets_at": moment(NOW + 3 * HOUR) });
    let row = used_up_row(&said, Failover::None, None);
    assert_eq!(row["resets_at"], said["resets_at"]);
    assert_eq!(row["failover"], "none");
}

#[test]
fn a_stale_reading_never_hides_a_used_up_account() {
    let in_use = timed("work", true, "exhausted", &[("5h", 1.0, NOW + 3 * HOUR)]);
    let spare = timed(
        "spare",
        false,
        "ok",
        &[("5h", 0.1, NOW + HOUR), ("7d", 0.1, NOW + HOUR)],
    );
    let seats = json!([
        sw("work", true, Some(0), Some(60)),
        sw("spare", false, Some(90), Some(90))
    ]);
    let mut desk = judged_by(served(json!([in_use, spare])), seats);
    desk["providers"][0]["stale"] = json!(true);
    let (of, regains) = used_up_failover(Accounts::Select, "claude", "", true, &desk);
    assert_eq!((of, regains), (Failover::Unknown, None));
    let said = json!({ "state": "exhausted", "resets_at": moment(NOW + 3 * HOUR) });
    let row = used_up_row(&said, of, regains);
    assert_eq!(
        (&row["state"], &row["failover"], &row["resets_at"]),
        (&json!("exhausted"), &json!("unknown"), &said["resets_at"])
    );
    // Nor does it claim room in the pool's summary, or name a seat to move to.
    let summary = pool("claude", &desk).unwrap();
    assert_eq!(
        (
            &summary["stale"],
            &summary["with_room"],
            &summary["regains_room_at"],
            &summary["next_alias"]
        ),
        (&json!(true), &Value::Null, &Value::Null, &Value::Null)
    );
    assert_eq!(summary["seats"], 2);
}

#[test]
fn the_pool_summary_counts_seats_as_the_switcher_reads_them_and_says_when_one_regains_room() {
    let in_use = timed(
        "work",
        true,
        "exhausted",
        &[("5h", 1.0, NOW + 3 * HOUR), ("7d", 0.2, NOW + 90 * HOUR)],
    );
    let spare = timed(
        "spare",
        false,
        "ok",
        &[("5h", 0.1, NOW + HOUR), ("7d", 0.1, NOW + 90 * HOUR)],
    );
    let week = timed(
        "week",
        false,
        "ok",
        &[("5h", 0.2, NOW + HOUR), ("7d", 1.0, NOW + 40 * HOUR)],
    );
    let out = timed("out", false, "auth_error", &[]);
    let accounts = json!([in_use, spare, week, out]);
    let seats = json!([
        sw("work", true, Some(0), Some(80)),
        sw("spare", false, Some(90), Some(90)),
        sw("week", false, Some(80), Some(0)),
        sw("out", false, None, None),
    ]);
    let summary = pool("claude", &judged_by(served(accounts.clone()), seats)).unwrap();
    assert_eq!(
        summary,
        json!({
            "seats": 4, "with_room": 1, "used_up": 2, "active_alias": "work",
            "next_alias": "spare", "switched": null, "next_reset_at": moment(NOW + 3 * HOUR),
            "regains_room_at": null, "stale": false, "observed_at": moment(NOW - 60_000),
        })
    );
    // A switch this Host made: from which seat to which, and when.
    let mut desk = judged_by(
        served(accounts.clone()),
        json!([sw("work", true, Some(0), Some(80))]),
    );
    desk["actions"] = json!([
        { "provider": "codex", "kind": "switched", "at": NOW, "from_alias": "x", "to_alias": "y" },
        { "provider": "claude", "kind": "switched", "at": NOW - 60_000, "from_alias": "old", "to_alias": "work" },
    ]);
    assert_eq!(
        pool("claude", &desk).unwrap()["switched"],
        json!({ "from_alias": "old", "to_alias": "work", "at": moment(NOW - 60_000) })
    );
    // Of two seats with room, the switcher's choice: more of the five hours left.
    let roomier = timed("roomier", false, "ok", &[("5h", 0.05, NOW + HOUR)]);
    let seats = json!([
        sw("work", true, Some(0), Some(80)),
        sw("spare", false, Some(90), Some(90)),
        sw("roomier", false, Some(95), Some(60)),
    ]);
    let desk = judged_by(served(json!([accounts[0], accounts[1], roomier])), seats);
    assert_eq!(pool("claude", &desk).unwrap()["next_alias"], "roomier");
    // Every seat used up and read: when the first regains room, and no seat to move to.
    let seats = json!([
        sw("work", true, Some(0), Some(80)),
        sw("week", false, Some(80), Some(0))
    ]);
    let desk = judged_by(served(json!([accounts[0], accounts[2]])), seats);
    let summary = pool("claude", &desk).unwrap();
    assert_eq!(
        (
            &summary["with_room"],
            &summary["used_up"],
            &summary["regains_room_at"],
            &summary["next_alias"]
        ),
        (
            &json!(0),
            &json!(2),
            &json!(moment(NOW + 3 * HOUR)),
            &Value::Null
        )
    );
    // A seat that cannot be read: it is not known that every seat is used up.
    let seats = json!([
        sw("work", true, Some(0), Some(80)),
        sw("out", false, None, None)
    ]);
    let desk = judged_by(served(json!([accounts[0], accounts[3]])), seats);
    assert_eq!(
        pool("claude", &desk).unwrap()["regains_room_at"],
        Value::Null
    );
    // No pool read for the tool: no summary.
    assert!(pool("codex", &served(accounts.clone())).is_none());
    assert!(pool("claude", &served(json!([]))).is_none());
}

#[test]
fn a_hard_limit_is_told_only_where_no_seat_of_the_pool_would_take_the_turn() {
    let hard = json!({ "type": "provider-limit", "kind": "hard_limit", "provider_id": "codex",
        "resets_at": moment(NOW + 3 * HOUR) });
    assert!(limit_event(hard.clone(), Failover::Spare, None).is_none());
    let told = limit_event(hard.clone(), Failover::None, Some(NOW + HOUR)).unwrap();
    assert_eq!(
        (
            &told["kind"],
            &told["failover"],
            &told["pool_regains_at"],
            &told["resets_at"]
        ),
        (
            &json!("hard_limit"),
            &json!("none"),
            &json!(moment(NOW + HOUR)),
            &hard["resets_at"]
        )
    );
    let told = limit_event(hard, Failover::Unknown, None).unwrap();
    assert_eq!(
        (&told["failover"], &told["pool_regains_at"]),
        (&json!("unknown"), &Value::Null)
    );
    // A warning, a recovery: as they are, also while a seat has room.
    for kind in ["warning", "recovered", "unknown"] {
        let event = json!({ "type": "provider-limit", "kind": kind });
        assert_eq!(
            limit_event(event.clone(), Failover::Spare, None),
            Some(event)
        );
    }
    // A reading holds until it grows old: ten minutes at least after it was read.
    let desk = served(json!([timed(
        "work",
        true,
        "ok",
        &[("5h", 0.1, NOW + HOUR)]
    )]));
    assert_eq!(fresh_until("claude", &desk), Some(NOW - 60_000 + 600_000));
    assert_eq!(fresh_until("codex", &desk), None);
}

#[test]
fn the_seat_in_use_is_named_by_its_tag() {
    let mut a = sw("a", false, Some(0), Some(50));
    a["tag"] = json!("tag-a");
    let mut b = sw("b", true, Some(40), Some(50));
    b["tag"] = json!("tag-b");
    let desk = judged_by(served(json!([])), json!([a, b]));
    assert_eq!(seat_in_use("claude", &desk).as_deref(), Some("tag-b"));
    assert_eq!(seat_in_use("codex", &desk), None);
}

#[test]
fn the_host_reads_the_seats_first_where_it_switches_them_and_its_reading_is_old() {
    let fresh = served(json!([timed(
        "work",
        true,
        "ok",
        &[("5h", 0.85, NOW + HOUR)]
    )]));
    let mut old = fresh.clone();
    old["providers"][0]["stale"] = json!(true);
    assert!(!needs_reading(Accounts::Select, "claude", true, &fresh));
    assert!(needs_reading(Accounts::Select, "claude", true, &old));
    assert!(needs_reading(Accounts::Select, "claude", true, &json!({})));
    // Only where this Host switches the seats: by the selector, or by the automatic lane.
    assert!(needs_reading(Accounts::Select, "claude", false, &old));
    let mut no_lane = old.clone();
    no_lane["switcher"]["enabled"] = json!(false);
    assert!(!needs_reading(Accounts::Select, "claude", false, &no_lane));
    assert!(!needs_reading(Accounts::Follow, "claude", true, &old));
    assert!(!needs_reading(Accounts::None, "claude", true, &old));
}

#[test]
fn a_warning_is_told_only_where_no_seat_would_take_the_turn() {
    let warning =
        json!({ "type": "provider-limit", "kind": "warning", "provider_id": "codex" });
    assert!(warning_event(warning.clone(), Failover::Spare).is_none());
    assert!(warning_event(warning.clone(), Failover::Unknown).is_none());
    let told = warning_event(warning, Failover::None).unwrap();
    assert_eq!(
        (&told["kind"], &told["failover"]),
        (&json!("warning"), &json!("none"))
    );
}

#[test]
fn a_tool_with_no_pool_this_host_switches_is_one_account_and_its_whole_pool() {
    let in_use = seat(true, "ok", &[("5h", Some(0.85), false)]);
    let desk = desk(true, "automatic", read(json!([in_use])));
    // Antigravity: no selector and no lane, so no pool: none would take the turn, and the
    // near row is said.
    let of = |provider: &str, selector: bool, desk: &Value| {
        failover(Accounts::Select, provider, "", selector, desk)
    };
    assert_eq!(of("agy", false, &desk), Failover::None);
    assert!(!needs_reading(Accounts::Select, "agy", false, &desk));
    // A tool with the owner's selector that the seat tool does not list, while it lists
    // Claude: one account, its whole pool, and nothing to read again for it.
    let mut listed = desk.clone();
    listed["providers"].as_array_mut().unwrap().push(
        json!({ "provider": "codex", "read_state": "never", "stale": true, "accounts": [] }),
    );
    assert_eq!(of("codex", true, &listed), Failover::None);
    assert!(!needs_reading(Accounts::Select, "codex", true, &listed));
    // Where nothing is fresh at all, it cannot be known: no near, and the seats are read.
    let mut none_fresh = listed.clone();
    none_fresh["providers"][0]["stale"] = json!(true);
    assert_eq!(of("codex", true, &none_fresh), Failover::Unknown);
    assert!(needs_reading(Accounts::Select, "codex", true, &none_fresh));
}
