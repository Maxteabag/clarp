#![allow(clippy::unwrap_used, clippy::expect_used)]

use crate::cron::{date, days_in};
use crate::{Change, Made, Schedules, next_run, parse, request};

#[test]
fn civil_dates_and_leap_years_match_calendar() {
    assert_eq!(date(0), (1970, 1, 1));
    assert_eq!(date(59), (1970, 3, 1));
    assert_eq!(date(11_016), (2000, 2, 29));
    assert_eq!(date(11_017), (2000, 3, 1));
    assert_eq!(date(20_773), (2026, 11, 16));
    assert_eq!(date(21_243), (2028, 2, 29));
    assert_eq!(date(-1), (1969, 12, 31));
    assert_eq!(
        (
            days_in(2028, 2),
            days_in(2026, 2),
            days_in(2100, 2),
            days_in(2000, 2)
        ),
        (29, 28, 28, 29)
    );
}

#[test]
fn oversized_range_and_weekday_wrap_parse_without_looping() {
    let cron = parse("0-999999999999999999/7 * * * *").unwrap();
    assert_eq!(
        cron.minutes.iter().copied().collect::<Vec<_>>(),
        [0, 7, 14, 21, 28, 35, 42, 49, 56]
    );
    assert!(parse("-999999999999-5 * * * *").is_err());
    let late = parse("* * * * 3/2").unwrap();
    assert_eq!(late.weekdays.iter().copied().collect::<Vec<_>>(), [0, 3, 5]);
}

#[test]
fn shortcuts_and_next_run_compute_utc_timestamps() {
    assert_eq!(parse("@hourly").unwrap(), parse("0 * * * *").unwrap());
    assert_eq!(parse("@daily").unwrap(), parse("0 0 * * *").unwrap());
    assert_eq!(parse("@midnight").unwrap(), parse("0 0 * * *").unwrap());
    assert_eq!(parse("@weekly").unwrap(), parse("0 0 * * 0").unwrap());
    assert_eq!(parse("@monthly").unwrap(), parse("0 0 1 * *").unwrap());
    // 1970-01-01T00:00:00Z -> next @hourly is 1970-01-01T01:00:00Z
    assert_eq!(next_run("@hourly", 0).unwrap(), Some(3_600_000));
    // Impossible calendar date (Feb 31) returns Ok(None)
    assert_eq!(next_run("0 0 31 2 *", 0).unwrap(), None);
}

#[test]
fn schedules_crud_due_and_run_lifecycle() {
    let mut book = Schedules::default();
    let made = Made {
        agent: Some(("a-1", "alpha")),
        named: "alpha",
        name: "  Hourly check  ",
        cron: "@hourly",
        prompt: "  Check status  ",
        enabled: true,
    };
    let created = book.create(&made, "0123456789abcdef", 0).unwrap().clone();
    assert_eq!(created.schedule_id, "sched_0123456789ab");
    assert_eq!(created.name, "Hourly check");
    assert_eq!(created.prompt, "Check status");
    assert_eq!(created.next_run_at, Some(3_600_000));
    assert!(!book.has_due(3_599_999));
    assert!(book.has_due(3_600_000));

    let fired = book.run(3_600_000);
    assert_eq!(
        fired,
        vec![("a-1".into(), "alpha".into(), "Check status".into())]
    );
    let after = book.get(&created.schedule_id).unwrap();
    assert_eq!(after.last_run_at, Some(3_600_000));
    assert_eq!(after.next_run_at, Some(7_200_000));

    // Toggle off clears next_run_at
    let off = book
        .update(
            &created.schedule_id,
            &Change {
                enabled: Some(false),
                ..Change::default()
            },
            4_000_000,
        )
        .unwrap()
        .unwrap();
    assert!(!off.enabled);
    assert_eq!(off.next_run_at, None);
    assert!(book.delete(&created.schedule_id));
    assert!(!book.delete(&created.schedule_id));
}

#[test]
fn request_parsers_validate_and_normalize_inputs() {
    assert_eq!(request::parse_create(b"not json"), Err("bad json"));
    assert_eq!(
        request::parse_create(br#"{"session":"a"}"#),
        Err("session, name, cron_expression, and prompt are required")
    );
    let created = request::parse_create(
        br#"{"session":" alpha ","name":"Daily","cron":"@daily","prompt":"run"}"#,
    )
    .unwrap();
    assert_eq!(created.session, "alpha");
    assert_eq!(created.cron, "@daily");
    assert!(created.enabled);

    let toggled = request::parse_toggle(br#"{"schedule_id":"sched_1","enabled":false}"#).unwrap();
    assert_eq!(toggled.schedule_id, "sched_1");
    assert!(!toggled.enabled);
    assert_eq!(
        request::parse_toggle(br#"{"schedule_id":"sched_1","enabled":"yes"}"#),
        Err("schedule_id and enabled boolean required")
    );

    assert_eq!(
        request::parse_delete_id(br#"{"schedule_id":" sched_9 "}"#).unwrap(),
        "sched_9"
    );
    assert_eq!(request::parse_delete_id(b"{}"), Err("schedule_id required"));

    let patch = request::parse_patch(br#"{"name":"New","cron":"@weekly","enabled":true}"#).unwrap();
    assert_eq!(patch.name.as_deref(), Some("New"));
    assert_eq!(patch.cron.as_deref(), Some("@weekly"));
    assert_eq!(patch.enabled, Some(true));
    assert_eq!(patch.prompt, None);

    assert_eq!(request::normalize_path_id("/sched_1/"), "sched_1");
    assert_eq!(request::clamp_poll_interval_ms(10), 50);
    assert_eq!(request::clamp_poll_interval_ms(5_000), 5_000);
}
