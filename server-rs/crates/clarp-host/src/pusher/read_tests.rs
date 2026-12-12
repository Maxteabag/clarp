use super::*;

fn read(session: &str, decision_id: &str, at: i64) -> Read {
    Read {
        order: Order { at_ms: at, seq: 1 },
        session: session.to_string(),
        decision_id: decision_id.to_string(),
    }
}

#[test]
fn delayed_reads_preserve_the_observed_boundary_and_a_later_decision_escalates() {
    let mut reads = Reads::default();
    let first = read("vera", "", 1000);
    let decision = Order {
        at_ms: 2000,
        seq: 2,
    };
    // A read observed at t1 arrives in the worker at t3, after the decision at t2.
    assert!(reads.due(&first));
    assert!(!reads.opened_since("vera", decision));
    let newer = read("vera", "", 3000);
    assert!(reads.due(&newer));
    assert!(!reads.due(&first));
    assert!(reads.opened_since("vera", newer.order));
}

#[test]
fn wall_clock_rollback_preserves_a_new_alert_and_its_escalation() {
    let last = std::sync::Mutex::new(Order::default());
    let read = Read {
        session: "vera".into(),
        order: allocate_order(&last, || 1000),
        ..Default::default()
    };
    let alert = allocate_order(&last, || 999);
    let mut reads = Reads::default();
    assert!(reads.due(&read));
    assert!(!reads.opened_since("vera", alert));

    let boundary = payload(&Job::Read(read), "host-1", ("", false)).0;
    let shown = payload(
        &Job::Request(Requested {
            session: "vera".into(),
            order: alert,
            ..Default::default()
        }),
        "host-1",
        ("", false),
    )
    .0;
    assert_eq!(shown["order_epoch"], boundary["order_epoch"]);
    let through = (
        boundary["read_through_ms"].as_i64().unwrap(),
        boundary["read_through_seq"].as_u64().unwrap(),
    );
    let event = (
        shown["event_at_ms"].as_i64().unwrap(),
        shown["event_seq"].as_u64().unwrap(),
    );
    assert_eq!(through, (1000, 1));
    assert_eq!(event, (1000, 2));
    assert!(event > through);
}

#[test]
fn delayed_chat_read_leaves_the_newer_alert_even_in_the_same_millisecond() {
    let stamp = |seq| Order { at_ms: 1000, seq };
    let alert = |seq| {
        payload(
            &Job::Turn(
                TurnDone {
                    order: stamp(seq),
                    session: "vera".into(),
                    ..Default::default()
                },
                None,
            ),
            "host-1",
            ("", false),
        )
        .0
    };
    let clear = |id: &str| {
        payload(
            &Job::Read(Read {
                order: stamp(2),
                session: "vera".into(),
                decision_id: id.into(),
            }),
            "host-1",
            ("", false),
        )
        .0
    };
    let (a, b, r) = (alert(1), alert(3), clear(""));
    assert_eq!(a["order_epoch"], r["order_epoch"]);
    assert_eq!(b["order_epoch"], r["order_epoch"]);
    assert_eq!(a["event_at_ms"], r["read_through_ms"]);
    assert_eq!(b["event_at_ms"], r["read_through_ms"]);
    assert_eq!(
        (
            a["event_seq"].as_u64(),
            r["read_through_seq"].as_u64(),
            b["event_seq"].as_u64()
        ),
        (Some(1), Some(2), Some(3))
    );
    let data = |v| clarp_kernel::fcm::data(v, &Value::Null, "", 9999).unwrap();
    assert_eq!(data(&a)["event_seq"], "1");
    assert_eq!(data(&b)["event_seq"], "3");
    assert_eq!(data(&r)["read_through_seq"], "2");
    assert_eq!(data(&r)["read_through_ms"], "1000");
    assert!(clear("d1").get("read_through_seq").is_none());
}

#[test]
fn two_cards_in_one_chat_are_each_taken_down_once_and_neither_reads_the_chat() {
    let mut reads = Reads::default();
    assert!(reads.due(&read("vera", "d1", 1_000)));
    assert!(
        reads.due(&read("vera", "d2", 1_100)),
        "another card, at once"
    );
    assert!(
        !reads.due(&read("vera", "d1", 1_200)),
        "the same card again"
    );
    // A card's end is no reading of the chat: a real read after it is still sent, and
    // the chat was not opened by it.
    assert!(!reads.opened_since("vera", Order { at_ms: 0, seq: 1 }));
    assert!(reads.due(&read("vera", "", 1_300)));
    assert!(reads.opened_since(
        "vera",
        Order {
            at_ms: 1_300,
            seq: 1
        }
    ));
}

#[test]
fn a_held_card_reaches_the_phones_unless_its_chat_was_opened_or_it_changed() {
    let mut reads = Reads::default();
    // Card d2 was held for the desk at 1 000; d1 in the same chat was answered after.
    assert!(reads.due(&read("vera", "d1", 1_500)));
    assert!(
        !reads.opened_since(
            "vera",
            Order {
                at_ms: 1_000,
                seq: 1
            }
        ),
        "d2 goes to the phones"
    );
    assert!(waits(("pending", 1, None), 1, 2_000));
    assert!(
        !waits(("pending", 2, None), 1, 2_000),
        "it changed: not this push"
    );
    assert!(!waits(("resolved", 1, None), 1, 2_000));
    assert!(!waits(("pending", 1, Some(1_999)), 1, 2_000), "it ran out");
    assert!(waits(("pending", 1, Some(2_001)), 1, 2_000));
    // Its chat opened after it was held: the desk had it.
    assert!(reads.due(&read("vera", "", 1_800)));
    assert!(reads.opened_since(
        "vera",
        Order {
            at_ms: 1_000,
            seq: 1
        }
    ));
}

#[test]
fn what_became_of_a_ring_follows_it_whatever_the_switch_says_now() {
    let mut rings = RingAlerts::default();
    // Rung while calls were on, then switched off: its end still goes.
    assert!(rings.pushed("ring", "r1", true));
    assert!(rings.pushed("missed", "r1", false));
    // Held back while off: nothing of it goes, also once the switch is back on.
    assert!(!rings.pushed("ring", "r2", false));
    assert!(!rings.pushed("cancelled", "r2", true));
    // A ring from before a restart is told what became of it.
    assert!(rings.pushed("answered", "r0", false));
}

#[test]
fn unnamed_notifications_show_pod_and_explicit_agent_names_survive() {
    for (name, shown) in [
        ("", "Pod"),
        ("   ", "Pod"),
        ("  Design  ", "Design"),
        ("Clarp", "Clarp"),
    ] {
        let finished = Job::Turn(
            TurnDone {
                persona: name.into(),
                session: "work".into(),
                ..Default::default()
            },
            None,
        );
        let decision = Job::Request(Requested {
            persona: name.into(),
            session: "work".into(),
            ..Default::default()
        });
        let call = Job::Ring(Box::new(Rung {
            ring: serde_json::from_value(serde_json::json!({
                "ring_id": "one", "session": "work", "persona": name, "agent_id": "agent",
                "reason": "", "opening_line": "", "state": "missed", "created_at": 1, "expires_at": 2,
            })).unwrap(),
            kind: "missed",
            show_reason: false,
            without: vec![], calls: vec![], calls_asked: false, live_rows: vec![],
        }), None);
        for job in [finished, decision, call] {
            let alert = payload(&job, "host-1", ("", false)).0;
            assert_eq!(alert["session"], "work");
            assert_eq!(alert["persona"], shown);
            assert!(
                alert["aps"]["alert"]["title"]
                    .as_str()
                    .unwrap()
                    .contains(shown)
            );
        }
    }
}
