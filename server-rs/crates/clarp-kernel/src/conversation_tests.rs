use super::*;

/// Issue 732: a goal's wake is told by its origin and its id, here or brought from another
/// Host; a person's message is never one, whatever id it was sent under.
#[test]
fn a_goals_wake_is_told_by_origin_and_id_wherever_it_was_written() {
    let message = |origin: crate::turn::Origin, id: &str| {
        Entry::Message(Message {
            id: id.into(),
            text: "Continue your durable outcome commitment.".into(),
            origin,
            ..Message::default()
        })
    };
    let automation = || crate::turn::Origin::Trigger {
        name: "automation".into(),
    };
    let imported = |role: &str, origin: &str, id: &str| {
        Entry::Imported(Imported {
            id: id.into(),
            row: serde_json::json!({"id": id, "role": role, "origin": origin}),
        })
    };
    assert!(message(automation(), "u-task-goal-1").is_goal_wake());
    assert!(!message(crate::turn::Origin::User, "u-task-goal-1").is_goal_wake());
    assert!(!message(automation(), "u-scheduled").is_goal_wake());
    assert!(imported("user", "automation", "u-task-goal-2").is_goal_wake());
    assert!(!imported("user", "user", "u-task-goal-2").is_goal_wake());
    assert!(!imported("assistant", "automation", "u-task-goal-2").is_goal_wake());
}

/// Issue 729: every end that did not complete says why, in the Host's words; one that
/// completed, or a message taken back, says nothing.
#[test]
fn an_end_that_did_not_complete_says_why() {
    let why = |outcome: Outcome| end_reason(&outcome, "");
    assert_eq!(why(Outcome::Completed), None);
    assert_eq!(why(Outcome::Withdrawn { by: "user".into() }), None);
    assert_eq!(
        why(Outcome::stopped(crate::control::Control::by("user"))),
        Some("Stopped.".into())
    );
    let by_an_agent = Outcome::Stopped {
        by: "agent:rs-transit".into(),
        verified: true,
        reason: "switching model".into(),
    };
    assert_eq!(
        why(by_an_agent),
        Some("Stopped by rs-transit: switching model".into())
    );
    let preempted = Outcome::stopped(crate::control::Control::by(crate::agent::preempted_by(
        crate::turn::TurnId(2),
    )));
    assert_eq!(why(preempted), Some("Stopped for a newer message.".into()));
    let gone = "the turn's process is gone and did not say how it went";
    assert_eq!(
        why(Outcome::Interrupted {
            reason: gone.into()
        }),
        Some(gone.into())
    );
    let moved = why(Outcome::Interrupted {
        reason: crate::agent_moves::MOVED.into(),
    })
    .unwrap();
    assert!(
        moved.starts_with("The agent moved to another Host"),
        "{moved}"
    );
    assert_eq!(
        why(Outcome::Replaced {
            by: crate::turn::TurnId(3),
            trace: None
        }),
        Some("Replaced by the turn of a newer message.".into())
    );
    let failed = why(Outcome::Failed {
        reason: "Claude usage limit reached".into(),
        kind: crate::failures::USAGE_LIMIT.into(),
    })
    .unwrap();
    let told = crate::failures::told(
        crate::failures::USAGE_LIMIT,
        "Claude usage limit reached",
        "",
        crate::failures::Known::default(),
    );
    assert_eq!(failed, told.row, "the words of the failure's row");
}

/// The log keeps a waiting message's send time under its own key, and a message whose turn
/// started at once is written without one, as before issue 491.
#[test]
fn a_message_keeps_its_send_time_under_the_logs_key_only_when_it_waited() {
    let at_once = serde_json::to_value(Message::default()).unwrap();
    assert!(at_once.get(SENT_AT).is_none(), "{at_once}");
    let waited = Message {
        sent_at_ms: Some(1_700),
        ..Message::default()
    };
    let row = serde_json::to_value(&waited).unwrap();
    assert_eq!(row[SENT_AT], 1_700, "{row}");
    assert_eq!(
        SENT_AT, "sent_at_ms",
        "the log's key is permanent once written"
    );
    let read: Message = serde_json::from_value(row).unwrap();
    assert_eq!(read, waited);
}

#[test]
fn a_message_is_filed_under_its_apps_id_and_gives_that_id_back_as_it_was() {
    // An app whose ids come without the mark (the desk), and one whose ids have it
    // (the phone): each finds its message under the id the Python Host files it under,
    // and is told of it by the id it minted.
    for (minted, filed, marked) in [
        ("m1", "u-m1", false),
        (
            "u-6485F414-2894-4ABE-955D-55F4F289747C",
            "u-6485F414-2894-4ABE-955D-55F4F289747C",
            true,
        ),
        ("u-", "u-", true),
        ("U-1", "u-U-1", false),
        ("", "u-", false),
    ] {
        let (id, came_marked) = Message::filed(minted);
        assert_eq!((id.as_str(), came_marked), (filed, marked), "{minted:?}");
        let message = Message {
            id,
            marked: came_marked,
            ..Message::default()
        };
        assert_eq!(message.client_id(), minted);
        // Whether its id came with the mark is kept with the message, and only then.
        let kept = serde_json::to_value(&message).unwrap();
        assert_eq!(kept.get("marked").is_some(), marked, "{kept}");
        let read: Message = serde_json::from_value(kept).unwrap();
        assert_eq!(read, message);
    }
    // A message the Host itself wrote, and every message written before this was kept:
    // the id without the mark.
    let written = serde_json::to_value(Message {
        id: "u-decision-1".to_string(),
        ..Message::default()
    })
    .unwrap();
    assert!(written.get("marked").is_none(), "{written}");
    let old: Message = serde_json::from_value(written).unwrap();
    assert_eq!((old.marked, old.client_id()), (false, "decision-1"));
    // What the Host sent by itself waits under its id, and an app is told none.
    let own = Message {
        unminted: true,
        ..old.clone()
    };
    assert_eq!((own.client_id(), own.told_id()), ("decision-1", ""));
    assert_eq!(old.told_id(), "decision-1");
    let written = serde_json::to_value(&own).unwrap();
    assert_eq!(written["unminted"], true);
    assert!(
        serde_json::to_value(&old)
            .unwrap()
            .get("unminted")
            .is_none()
    );
}

#[test]
fn every_entry_comes_back_from_its_item_under_its_own_id() {
    let entries = [
        Entry::Message(Message {
            id: "u-1".to_string(),
            text: "hello".to_string(),
            origin: Origin::User,
            trace_id: None,
            sender: None,
            client: Some("desktop".to_string()),
            ..Message::default()
        }),
        Entry::Reply(Reply {
            origin: Origin::Trigger {
                name: "automation".to_string(),
            },
            id: "r-msg_1".to_string(),
            turn: 3,
            text: "hi".to_string(),
            trace_id: None,
            tools: vec!["toolu_2".to_string()],
            backend_session: None,
        }),
        Entry::Tool(ToolCall {
            origin: Origin::User,
            id: "toolu_1".to_string(),
            turn: 3,
            name: "Bash".to_string(),
            input: serde_json::json!({"command": "ls"}),
            status: ToolStatus::Ok,
            output: Some("a\nb".to_string()),
            started_at_ms: 10,
            ended_at_ms: Some(20),
            ..ToolCall::default()
        }),
        Entry::Tool(ToolCall {
            id: "toolu_2".to_string(),
            turn: 3,
            name: "Read".to_string(),
            started_at_ms: 12,
            reply: Some("r-msg_1".to_string()),
            ..ToolCall::default()
        }),
        Entry::Commentary(Commentary::of("r-msg_0", 3)),
        Entry::Notice(Notice {
            id: "n-3-limit".to_string(),
            turn: Some(3),
            code: "usage-limit".to_string(),
            text: "The usage limit was reached.".to_string(),
            trace_id: None,
            kind: None,
        }),
        Entry::Imported(Imported {
            id: "live-abc".to_string(),
            row: serde_json::json!({"id": "live-abc", "role": "assistant", "text": "from before"}),
        }),
        Entry::TurnEnd(TurnEnd {
            id: "t-3".to_string(),
            turn: 3,
            closes: "r-msg_1".to_string(),
            status: "completed".to_string(),
            never_ran: None,
            replaced_by: None,
            started_at_ms: Some(5),
            ended_at_ms: 30,
            tool_count: 1,
            trace_id: None,
            model: None,
            tokens_in: None,
            tokens_out: None,
            context_tokens: None,
            cost_micros: None,
            provider_usage: Vec::new(),
            cost_so_far: None,
            total: None,
            limits: None,
            note_count: 0,
            reason: None,
            kind: None,
        }),
    ];
    for (seq, entry) in entries.iter().enumerate() {
        let new = entry.to_item(99).unwrap();
        assert_eq!(new.key.as_deref(), Some(entry.id()));
        assert_eq!(new.turn, entry.turn());
        let stored = Item {
            seq: seq as u64 + 1,
            turn: new.turn,
            kind: new.kind,
            ts_ms: new.ts_ms,
            key: new.key,
            body: new.body,
        };
        assert!(kind::CONVERSATION.has(stored.kind));
        assert_eq!(Entry::from_item(&stored).unwrap().as_ref(), Some(entry));
        // A row's item is of a kind a page is counted in; a part's is not, and names its row.
        assert_eq!(
            kind::ROWS.has(stored.kind),
            entry.part_of().is_none(),
            "{}",
            entry.id()
        );
    }
    let parts: Vec<(&str, Option<&str>)> = entries
        .iter()
        .map(|entry| (entry.id(), entry.part_of()))
        .filter(|(_, row)| row.is_some())
        .collect();
    assert_eq!(
        parts,
        [
            ("toolu_2", Some("r-msg_1")),
            ("c-r-msg_0", Some("r-msg_0")),
            ("t-3", Some("r-msg_1")),
        ]
    );
    let event = Item {
        seq: 9,
        turn: None,
        kind: kind::AGENT_EVENT,
        ts_ms: 1,
        key: None,
        body: b"{}".to_vec(),
    };
    assert_eq!(
        Entry::from_item(&event).unwrap(),
        None,
        "an event is not part of the conversation"
    );
}
