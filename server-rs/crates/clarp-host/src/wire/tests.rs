use clarp_kernel::conversation::{Imported, Message, Reply, ToolCall};
use clarp_kernel::turn::{Origin, TurnId};
use clarp_protocol::events::{Envelope, Event};
use clarp_protocol::log::LogResponse;
use clarp_protocol::snapshot::AgentSummary;

use clarp_actor::conversation::{Page, Versioned};
use clarp_actor::{LiveStatus, LiveTool, Status, Waiting};
use clarp_kernel::control;
use clarp_kernel::conversation::{Entry, ToolStatus, TurnEnd};
use clarp_kernel::failures;
use clarp_kernel::jobs::Job;
use clarp_kernel::notify;
use clarp_kernel::turn::{Activity, Outcome, Settled};
use clarp_protocol::events::AgentStateKind;
use serde_json::{Value, json};

use crate::fleet::{AgentRecord, Directory};

use super::events::queue_provenance;
use super::messages::{card, turn_end};
use super::*;

/// A goal's wake waits in the queue as a quiet check-in, and keeps the item's own kind.
#[test]
fn a_goals_wake_waits_in_the_queue_as_a_check_in() {
    let waiting = |message_id: &str, text: &str| Waiting {
        turn: TurnId(1),
        message_id: message_id.into(),
        client_id: message_id.into(),
        told_id: String::new(),
        text: text.into(),
        speak: false,
        accepted_at_ms: 1,
        admission: clarp_kernel::turn::Admission::Later,
        status: clarp_actor::QueueItemStatus::Queued,
        origin: Origin::Trigger {
            name: "automation".into(),
        },
        sender_agent_id: None,
        read_together: false,
    };
    let directory = Directory::default();
    let wake = queue_item(
        &waiting(
            "u-task-goal-0123",
            "Continue your durable outcome commitment.",
        ),
        &directory,
    );
    assert_eq!(
        (&wake["text"], &wake["kind"]),
        (&json!("Goal check-in"), &json!("later"))
    );
    let note = queue_item(&waiting("u-9", "[Clarp decision resolved]"), &directory);
    assert_eq!(
        (&note["text"], &note["kind"]),
        (&json!("[Clarp decision resolved]"), &json!("later"))
    );
    let mut watched = waiting("u-8", "poll the queue");
    watched.origin = Origin::Trigger {
        name: "watcher".into(),
    };
    assert_eq!(
        queue_item(&watched, &directory)["text"],
        "poll the queue",
        "only a goal's wake waits under another name"
    );
}

#[test]
fn queue_provenance_uses_the_pythons_item_and_event_shapes() {
    let fixture: Value =
        serde_json::from_str(include_str!("../../tests/fixtures/queue-provenance.json")).unwrap();
    let waiting = |origin: &str, sender_agent_id| Waiting {
        turn: TurnId(1),
        message_id: "u-m2".into(),
        client_id: "m2".into(),
        told_id: "m2".into(),
        text: "old".into(),
        speak: false,
        accepted_at_ms: 1,
        admission: clarp_kernel::turn::Admission::Later,
        status: clarp_actor::QueueItemStatus::Queued,
        origin: Origin::Trigger {
            name: origin.into(),
        },
        sender_agent_id,
        read_together: false,
    };
    for row in fixture["rows"].as_array().unwrap() {
        let origin = row["origin"].as_str().unwrap_or_default();
        let item = waiting(origin, row["sender_agent_id"].as_str().map(str::to_owned));
        let actual = Value::Object(
            queue_provenance(
                &item.origin,
                item.sender_agent_id.as_deref(),
                row["name"].as_str(),
            )
            .into_iter()
            .collect(),
        );
        assert_eq!(actual, row["provenance"], "{row}");
    }
    let record = AgentRecord {
        agent_id: "a".into(),
        session: "s".into(),
        ..record()
    };
    let status = Status {
        queue_depth: 1,
        listed_queue_depth: 1,
        paused: true,
        queue_revision: 7,
        ..status(None, None)
    };
    let edited = waiting("agent", Some("mike".into()));
    let deleted = Waiting {
        told_id: "m1".into(),
        ..waiting("user", None)
    };
    for (name, update) in [
        ("mailbox", QueueUpdate::Mailbox),
        (
            "edited",
            QueueUpdate::Edited {
                item: &edited,
                text: "changed",
                sender_name: Some("Mike"),
            },
        ),
        (
            "deleted",
            QueueUpdate::Deleted {
                item: &deleted,
                sender_name: None,
            },
        ),
    ] {
        let event = queue_updated(&record, &status, update);
        assert_eq!(event, fixture["events"][name]);
    }
    // Both explicit null and a missing field survive the typed event contract.
    for name in ["mailbox", "edited", "deleted", "retired"] {
        let event = &fixture["events"][name];
        let typed: Envelope = serde_json::from_value(event.clone()).unwrap();
        assert_eq!(serde_json::to_value(typed).unwrap(), *event);
    }
}

#[test]
fn a_time_is_read_back_as_it_was_written() {
    for ms in [
        0,
        1_756_791_660_123,
        951_782_400_000,
        1_794_700_800_000,
        -1,
        4_102_444_799_999,
    ] {
        assert_eq!(from_iso(&iso(ms)), Some(ms), "{}", iso(ms));
    }
    assert_eq!(
        from_iso("2026-11-15T04:27:09.698Z"),
        Some(1_794_716_829_698)
    );
    assert_eq!(from_iso("2026-11-15 04:27:09"), Some(1_794_716_829_000));
    assert_eq!(from_iso("2026-11-15T04:27Z"), Some(1_794_716_820_000));
    assert_eq!(from_iso(""), None);
    assert_eq!(from_iso("yesterday"), None);
    assert_eq!(from_iso("2026-13-01T00:00:00Z"), None);
}

#[test]
fn a_row_from_another_host_is_served_as_it_came() {
    let came = json!({"id": "live-abc", "role": "assistant", "text": "from before", "revision": 812,
                      "tools": [{"name": "Bash"}], "phase": "final"});
    let served = row(&version(
        Entry::Imported(clarp_kernel::conversation::Imported {
            id: "live-abc".to_string(),
            row: came.clone(),
        }),
        5 << 20,
        None,
    ));
    assert_eq!(
        served["revision"],
        5 << 20,
        "only the revision is this Host's"
    );
    let mut same = served.clone();
    same["revision"] = json!(812);
    assert_eq!(same, came);
}

#[test]
fn a_time_is_written_as_the_contract_writes_it() {
    assert_eq!(iso(0), "1970-01-01T00:00:00.000Z");
    assert_eq!(iso(1_756_791_660_123), "2025-09-02T05:41:00.123Z");
    assert_eq!(iso(951_782_400_000), "2000-02-29T00:00:00.000Z");
    assert_eq!(iso(1_794_700_800_000), "2026-11-15T00:00:00.000Z");
    assert_eq!(iso(-1), "1969-12-31T23:59:59.999Z");
}

/// The time of an agent's activity is its turn's last move, not the start of the turn: a
/// turn that ran a tool every few seconds was read as quiet since it began. The chat's own
/// clock, what orders the list of chats, stays where it was.
#[test]
fn an_activity_is_as_new_as_the_turns_last_move() {
    let mut moved = status(Some(Activity::Thinking), None);
    if let Some(live) = moved.live.as_mut() {
        live.moved_at_ms = 9_000;
    }
    assert_eq!(activity(&record(), &moved)["ts"], 9_000);
    let row = summary(&record(), &moved, "agy", None, None, false);
    assert_eq!(row["live_activity"]["since_ms"], 9_000);
    assert_eq!(row["live_activity"]["turn_started_ms"], 5_000);
    assert_eq!(row["last_activity"], 5_000);
    // One stamp for the state and its activity: an app that keeps the newest of the two
    // and drops what is older drops neither.
    assert_eq!(state(&record(), &moved, "claude", None)["ts"], 9_000);
    assert_eq!(row["latest_state_ts"], 9_000);
    // A tool that started after the last move, with no move of its own: both are as new
    // as the tool.
    if let Some(live) = moved.live.as_mut() {
        live.tools = vec![LiveTool {
            id: "c-2".to_string(),
            name: "Bash".to_string(),
            category: "exec",
            label: "npm test".to_string(),
            action: "running command".to_string(),
            summary: "Run the tests".to_string(),
            file_path: String::new(),
            started_at_ms: 12_000,
        }];
    }
    assert_eq!(activity(&record(), &moved)["ts"], 12_000);
    assert_eq!(state(&record(), &moved, "claude", None)["ts"], 12_000);
}

fn status(live: Option<Activity>, last: Option<Outcome>) -> Status {
    Status {
        moved: None,
        live: live.map(|activity| LiveStatus {
            turn: TurnId(2),
            message_id: "u-m2".to_string(),
            client_id: "m2".to_string(),
            trace_id: Some("trace-2".to_string()),
            origin: Origin::User,
            from_queue: false,
            starting: false,
            activity,
            started_at_ms: 5_000,
            moved_at_ms: 5_000,
            tool_count: 1,
            tools: Vec::new(),
            stopping: false,
            parked: None,
            handoff_retry: None,
            held_for_an_account: false,
            waits_for_its_model: None,
            failed_attempts: 0,
            waits_for_the_network: false,
            network_retry_at_ms: None,
        }),
        last: last.map(|outcome| Settled {
            id: TurnId(1),
            message_seq: 1,
            origin: Origin::User,
            outcome,
            accepted_at_ms: 1_000,
            started_at_ms: Some(1_100),
            ended_at_ms: 4_000,
            tool_count: 0,
            attempts: 1,
            account_waits: 0,
            never_ran: false,
        }),
        interrupted_since_ms: None,
        waiting: vec![TurnId(3)],
        queue_depth: 1,
        listed_queue_depth: 1,
        paused: true,
        queue_revision: 7,
        stop_generation: 0,
        head_revision: 42,
        backend_session: Some("sess-1".to_string()),
        label: String::new(),
        label_at_ms: None,
        resting: None,
        context_tokens: None,
        last_compaction: None,
        completed_at_ms: None,
        answered_by: None,
        arrived: false,
        note: None,
    }
}

#[test]
fn an_agents_state_is_named_as_the_apps_know_it() {
    let name = |live, last| state_name(&state_kind(&status(live, last)));
    let mut new = status(None, None);
    new.head_revision = 0;
    assert_eq!(state_name(&state_kind(&new)), "spawned");
    assert_eq!(
        name(None, None),
        "spawned",
        "it has a conversation and has run no turn: it began with a session its tool kept"
    );
    let mut came = status(None, None);
    came.arrived = true;
    assert_eq!(
        state_name(&state_kind(&came)),
        "idle",
        "it came from another Host, where it had worked, and has run no turn here yet"
    );
    assert_eq!(name(Some(Activity::Thinking), None), "thinking");
    assert_eq!(
        name(Some(Activity::Responding), Some(Outcome::Completed)),
        "thinking"
    );
    assert_eq!(
        name(
            Some(Activity::Tool {
                name: "Bash".to_string()
            }),
            None
        ),
        "tool"
    );
    assert_eq!(name(Some(Activity::Compacting), None), "compacting");
    assert_eq!(name(None, Some(Outcome::Completed)), "done");
    assert_eq!(
        name(None, Some(Outcome::stopped(control::Control::by("user")))),
        "interrupted"
    );
    assert!(state_kind(&status(Some(Activity::Thinking), None)).is_busy());
    assert!(!state_kind(&status(None, Some(Outcome::Completed))).is_busy());
}

fn record() -> AgentRecord {
    AgentRecord {
        agent_id: "a1".to_string(),
        session: "maximus".to_string(),
        persona: "Maximus".to_string(),
        backend: "claude".to_string(),
        cwd: "/work".to_string(),
        model: String::new(),
        effort: String::new(),
        conversation_id: "conv-1".to_string(),
        created_at_ms: 1,
        ..AgentRecord::default()
    }
}

fn version(entry: Entry, revision: u64, turn: Option<TurnEnd>) -> Versioned {
    Versioned {
        turn_number: Some(1),
        turn,
        ..Versioned::of(entry, revision, 0)
    }
}

fn reply(id: &str, text: &str, tools: &[&ToolCall]) -> Entry {
    Entry::Reply(Reply {
        origin: Origin::User,
        id: id.to_string(),
        turn: 1,
        text: text.to_string(),
        trace_id: None,
        tools: tools.iter().map(|call| call.id.clone()).collect(),
        backend_session: None,
    })
}

fn page() -> Page {
    let end = TurnEnd {
        id: "t-1".to_string(),
        turn: 1,
        closes: "r-1".to_string(),
        status: "completed".to_string(),
        never_ran: None,
        replaced_by: None,
        started_at_ms: Some(10),
        ended_at_ms: 40,
        tool_count: 3,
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
    };
    let listed = ToolCall {
        id: "toolu_1".to_string(),
        turn: 1,
        name: "Bash".to_string(),
        input: json!({"command": "ls", "description": "List the files"}),
        status: ToolStatus::Ok,
        output: Some("a.txt".to_string()),
        started_at_ms: 10,
        ended_at_ms: Some(20),
        reply: Some("r-0".to_string()),
        ..ToolCall::default()
    };
    let reading = ToolCall {
        id: "toolu_2".to_string(),
        turn: 1,
        name: "Read".to_string(),
        input: json!({"file_path": "/work/a.txt"}),
        started_at_ms: 22,
        reply: Some("r-quiet".to_string()),
        ..ToolCall::default()
    };
    // A call no message carries: a row by itself, as every call once was.
    let alone = ToolCall {
        id: "toolu_3".to_string(),
        turn: 1,
        name: "Bash".to_string(),
        input: json!({"command": "false"}),
        status: ToolStatus::Error,
        output: Some("Exit code 1".to_string()),
        started_at_ms: 24,
        ended_at_ms: Some(26),
        ..ToolCall::default()
    };
    Page {
        entries: vec![
            version(
                Entry::Message(Message {
                    id: "u-1".to_string(),
                    text: "go".to_string(),
                    origin: Origin::User,
                    trace_id: Some("t-1".to_string()),
                    sender: None,
                    client: None,
                    ..Message::default()
                }),
                1 << 20,
                None,
            ),
            // It said something and called a tool, and tool work came after it.
            Versioned {
                tools: vec![listed.clone()],
                commentary: true,
                ..version(reply("r-0", "I will look.", &[&listed]), 4 << 20, None)
            },
            // It said nothing and calls a tool that still runs.
            Versioned {
                tools: vec![reading.clone()],
                ..version(reply("r-quiet", "", &[&reading]), 5 << 20, None)
            },
            version(Entry::Tool(alone), 6 << 20, None),
            Versioned {
                session_rows: Some(3),
                ..version(reply("r-1", "One file.", &[]), 7 << 20, Some(end))
            },
        ],
        latest_revision: 7 << 20,
        has_more: true,
        head_revision: 7 << 20,
        begins_after: 0,
        ..Page::default()
    }
}

#[test]
fn a_call_of_codex_is_shown_as_its_cell_and_not_as_a_card() {
    let cell = json!({
        "id": "c-m1-item_0", "kind": "command", "title": "Running", "summary": "cargo test",
        "status": "running", "lines": [],
    });
    let call = |status, cell: Option<&Value>| ToolCall {
        id: "c-m1-item_0".to_string(),
        turn: 1,
        name: "shell".to_string(),
        input: json!({"command": "/usr/bin/bash -lc 'cargo test'"}),
        status,
        started_at_ms: 10,
        cell: cell.cloned(),
        ..ToolCall::default()
    };
    let shown = |call: ToolCall| row(&version(Entry::Tool(call), 3 << 20, None));
    let running = shown(call(ToolStatus::Running, Some(&cell)));
    assert_eq!(
        (&running["kind"], &running["tool_name"]),
        (&json!("tool"), &json!("shell"))
    );
    assert_eq!(running["tools"], json!([]), "never both: an app shows each");
    assert_eq!(running["display_cells"], json!([cell]));
    // Its turn was interrupted under it: it runs no longer, and says so.
    let cut = shown(call(ToolStatus::Interrupted, Some(&cell)));
    assert_eq!(
        cut["display_cells"],
        json!([{
            "id": "c-m1-item_0", "kind": "command", "title": "Ran", "summary": "cargo test",
            "status": "recorded",
            "lines": [{ "label": "", "text": "(interrupted)", "kind": "muted" }],
        }])
    );
    // A call of a tool whose reader has no cells is a card, as before.
    let card = shown(call(ToolStatus::Running, None));
    assert_eq!(card["display_cells"], json!([]));
    assert_eq!(card["tools"][0]["name"], "shell");
}

#[test]
fn a_page_becomes_the_answer_to_log_with_every_field_of_a_row() {
    let answer = log_response(
        &record(),
        &status(None, Some(Outcome::Completed)),
        &page(),
        false,
        true,
    );
    assert_eq!(answer["conversation_id"], "conv-1");
    assert_eq!(answer["latest_revision"], 7 << 20);
    assert_eq!(
        (&answer["has_more"], &answer["missing"]),
        (&json!(true), &json!(false))
    );
    assert_eq!(
        answer["file"], "conv-1.jsonl",
        "Claude Code's own transcript of the session"
    );
    let turns = answer["turns"].as_array().unwrap();
    let said: Vec<(&str, &str, &str)> = turns
        .iter()
        .map(|turn| {
            (
                turn["id"].as_str().unwrap(),
                turn["role"].as_str().unwrap(),
                turn["text"].as_str().unwrap(),
            )
        })
        .collect();
    assert_eq!(
        said,
        vec![
            ("u-1", "user", "go"),
            ("r-0", "assistant", "I will look."),
            ("r-quiet", "assistant", ""),
            ("toolu_3", "assistant", ""),
            ("r-1", "assistant", "One file.")
        ]
    );
    // Every row has the same fields, whatever it is: a decoder can count on them.
    let fields = |turn: &Value| {
        let mut keys: Vec<String> = turn.as_object().unwrap().keys().cloned().collect();
        keys.retain(|key| key != "turn" && key != "session_rows");
        keys
    };
    for turn in turns {
        assert_eq!(fields(&turns[0]), fields(turn), "{}", turn["id"]);
    }
    // 23 with `conversation_id` (Rust contract 153).
    assert_eq!(fields(&turns[0]).len(), 23);
    assert_eq!(turns[0]["view"], "conversation");
    assert_eq!(turns[1]["view"], "session");
    assert_eq!(turns[4]["view"], "conversation");
    assert_eq!(turns[4]["session_rows"], 3);
    assert_eq!(turns[0]["trace_id"], "t-1");
    // None of them is of a turn another agent began: each is the user's.
    assert!(turns.iter().all(|turn| turn["audience"] == "user"));
    assert_eq!(turns[0]["timestamp"], "1970-01-01T00:00:00.000Z");
    // A message of the agent is one row: what it said, and a card for each tool it calls.
    assert_eq!(
        turns[1]["tools"],
        json!([{"name": "Bash", "summary": "List the files", "action": "running command", "file_path": "",
                "status": "ok", "id": "toolu_1", "command": "ls",
                "description": "List the files", "result": "a.txt"}])
    );
    assert_eq!(
        (&turns[1]["kind"], &turns[1]["tool_name"]),
        (&Value::Null, &Value::Null)
    );
    // A tool that still runs is `recorded`, and nothing came back yet.
    let running = &turns[2]["tools"][0];
    assert_eq!(
        (&running["name"], &running["status"], &running["file_path"]),
        (&json!("Read"), &json!("recorded"), &json!("/work/a.txt"))
    );
    assert!(running.get("result").is_none());
    // A call that is a row by itself is shown by its card too.
    assert_eq!(
        (&turns[3]["kind"], &turns[3]["tool_name"]),
        (&json!("tool"), &json!("Bash"))
    );
    let failed = &turns[3]["tools"][0];
    assert_eq!(
        (&failed["status"], &failed["result"]),
        (&json!("error"), &json!("Exit code 1"))
    );
    // A use its turn was interrupted under says so, and shows nothing that came back.
    let cut = card(&ToolCall {
        id: "toolu_4".to_string(),
        name: "Bash".to_string(),
        input: json!({"command": "sleep 99"}),
        status: ToolStatus::Interrupted,
        ended_at_ms: Some(30),
        ..ToolCall::default()
    });
    assert_eq!(cut["status"], "interrupted");
    assert!(cut.get("result").is_none());
    // What was given to a tool whole and what it gave back whole stay on the Host.
    for turn in turns {
        for card in turn["tools"].as_array().unwrap() {
            assert!(card.get("input").is_none() && card.get("output").is_none());
        }
    }
    // What was said before tool work was said along the way; what is said after it is
    // the agent's final word; a row that says nothing has no phase.
    let phases: Vec<&Value> = turns.iter().map(|turn| &turn["phase"]).collect();
    assert_eq!(
        phases,
        [
            &Value::Null,
            &json!("commentary"),
            &Value::Null,
            &Value::Null,
            &json!("final")
        ]
    );
    // The row that closed the turn says how it ended.
    assert!(turns[..4].iter().all(|turn| turn.get("turn").is_none()));
    assert_eq!(
        turns[4]["turn"],
        json!({"turn_id": "1", "status": "completed", "started_at_ms": 10, "ended_at_ms": 40, "worked_ms": 30, "tool_count": 3}),
        "a turn without a trace is named by its number"
    );
    // And it is the contract's shape: it reads as the type the apps are generated from.
    let typed: LogResponse = serde_json::from_value(answer).unwrap();
    assert_eq!(typed.turns.len(), 5);

    let nothing = no_conversation("/home/me");
    assert_eq!(
        (&nothing["missing"], &nothing["conversation_id"]),
        (&json!(true), &json!(""))
    );
    assert!(nothing.get("file").is_none());
    assert_eq!(
        (&nothing["last_message"], &nothing["last_message_preview"]),
        (&json!(""), &Value::Null)
    );
}

#[test]
fn a_conversation_has_no_name_until_it_has_a_message() {
    let mut fresh = status(None, None);
    fresh.backend_session = None;
    fresh.head_revision = 0;
    assert_eq!(conversation_id(&record(), &fresh), "");
    fresh.head_revision = 5;
    assert_eq!(
        conversation_id(&record(), &fresh),
        "conv-1",
        "the name the Host chose"
    );
    fresh.arrived = true;
    assert_eq!(
        state_kind(&fresh),
        AgentStateKind::Idle,
        "an agent that arrived with a conversation is not new"
    );
    assert_eq!(
        conversation_id(&record(), &status(None, None)),
        "conv-1",
        "and it stays that, whatever the tool calls its own session"
    );
}

fn ended() -> TurnEnd {
    TurnEnd {
        id: "t-1".to_string(),
        turn: 1,
        closes: "r-1".to_string(),
        status: "completed".to_string(),
        never_ran: None,
        replaced_by: None,
        started_at_ms: Some(1_100),
        ended_at_ms: 4_000,
        tool_count: 0,
        trace_id: Some("trace-1".to_string()),
        model: Some("fable".to_string()),
        tokens_in: Some(5),
        tokens_out: Some(7),
        context_tokens: None,
        cost_micros: None,
        provider_usage: Vec::new(),
        cost_so_far: None,
        total: None,
        limits: None,
        note_count: 0,
        reason: None,
        kind: None,
    }
}

/// Issue 729: the `turn` of an end that did not complete carries its `reason`, and reads
/// as the contract's type; a completed one carries none.
#[test]
fn an_end_that_did_not_complete_carries_its_reason() {
    let mut done = ended();
    done.reason = Some("left over".to_string());
    assert!(turn_end(&done).get("reason").is_none());
    let mut stopped = ended();
    stopped.status = "interrupted".to_string();
    stopped.reason = Some("Stopped.".to_string());
    let shown = turn_end(&stopped);
    assert_eq!(shown["reason"], json!("Stopped."));
    let typed: clarp_protocol::log::TurnOutcome = serde_json::from_value(shown).unwrap();
    assert_eq!(typed.reason.as_deref(), Some("Stopped."));
    let mut older = ended();
    older.status = "failed".to_string();
    assert!(
        turn_end(&older).get("reason").is_none(),
        "an end written before"
    );
}

#[test]
fn a_status_becomes_a_snapshot_row_with_every_field() {
    let busy = status(
        Some(Activity::Tool {
            name: "Bash".to_string(),
        }),
        Some(Outcome::Completed),
    );
    let newest = version(
        Entry::Message(Message {
            id: "u-9".to_string(),
            text: "newest".to_string(),
            origin: Origin::User,
            trace_id: None,
            sender: None,
            client: None,
            ..Message::default()
        }),
        42,
        None,
    );
    // The gauge and the model are what a turn last said, whichever turn that was.
    let busy = Status {
        context_tokens: Some(5),
        answered_by: Some("fable".to_string()),
        ..busy
    };
    let row = summary(
        &record(),
        &busy,
        "claude",
        Some(&newest),
        Some(&ended()),
        true,
    );
    assert_eq!(row["latest_state"], "tool");
    assert_eq!(
        (&row["busy"], &row["focused"]),
        (&json!(true), &json!(true))
    );
    assert_eq!(
        (
            &row["head_revision"],
            &row["queued_turn_count"],
            &row["queued_turn_revision"],
            &row["queue_paused"]
        ),
        (&json!(42), &json!(1), &json!(7), &json!(true))
    );
    assert_eq!(row["conversation_id"], "conv-1");
    assert_eq!(
        (&row["last_message"], &row["last_message_id"]),
        (&json!("You: newest"), &json!("u-9"))
    );
    assert_eq!(row["activity"]["tool"], "Bash");
    assert_eq!(row["turn_started_at"], 5_000);
    assert_eq!(row["live_activity"]["turn_id"], "trace-2");
    // What it is doing, in the apps' words, for as long as it does it.
    let doing = |activity: Activity| {
        let mut status = busy.clone();
        status.live.as_mut().unwrap().activity = activity;
        let row = summary(&record(), &status, "claude", Some(&newest), None, true);
        (
            row["live_activity"]["state"].clone(),
            row["live_activity"]["headline"].clone(),
            row["latest_state"].clone(),
        )
    };
    assert_eq!(
        doing(Activity::Thinking),
        (json!("thinking"), json!("Thinking"), json!("thinking"))
    );
    assert_eq!(
        doing(Activity::Responding),
        (json!("responding"), json!("Responding"), json!("thinking"))
    );
    assert_eq!(
        doing(Activity::Compacting),
        (
            json!("compacting"),
            json!("Compacting"),
            json!("compacting")
        )
    );
    // A provider that would not answer, asked again by the tool: thinking, to the apps,
    // in words that say why it takes so long.
    assert_eq!(
        doing(Activity::Retrying(clarp_kernel::turn::ProviderRetry {
            attempt: 2,
            of: 10,
            error: "overloaded".to_string(),
            status: Some(529),
        })),
        (
            json!("thinking"),
            json!("API overloaded, retrying 2/10"),
            json!("thinking")
        )
    );
    // A tool it was told of by name alone, and one it follows: the line says what it runs.
    assert_eq!(row["live_activity"]["headline"], "Running Bash");
    assert_eq!(row["live_activity"]["running_tools"], 1);
    let mut followed = busy.clone();
    followed.live.as_mut().unwrap().tools = vec![
        LiveTool {
            id: "c-1".to_string(),
            name: "Read".to_string(),
            category: "read",
            label: "src/main.rs".to_string(),
            action: "reading file".to_string(),
            summary: "src/main.rs".to_string(),
            file_path: "/work/src/main.rs".to_string(),
            started_at_ms: 6_000,
        },
        LiveTool {
            id: "c-2".to_string(),
            name: "Bash".to_string(),
            category: "exec",
            label: "npm test".to_string(),
            action: "running command".to_string(),
            summary: "Run the tests".to_string(),
            file_path: String::new(),
            started_at_ms: 7_000,
        },
    ];
    let with_tools = summary(&record(), &followed, "claude", Some(&newest), None, true);
    let doing = &with_tools["live_activity"];
    assert_eq!(
        (&doing["state"], &doing["headline"], &doing["running_tools"]),
        (&json!("tool"), &json!("Running npm test"), &json!(2))
    );
    assert_eq!(
        (
            &doing["since_ms"],
            &doing["item_id"],
            &doing["turn_started_ms"]
        ),
        (&json!(7_000), &json!("c-2"), &json!(5_000))
    );
    assert_eq!(
        doing["tool"],
        json!({
            "name": "Bash", "call_id": "c-2", "label": "npm test", "category": "exec",
            "item_id": "c-2", "started_at_ms": 7_000,
        })
    );
    // The event of the tool state sums the same call up in its own, older words.
    let event = &with_tools["activity"];
    assert_eq!(
        (&event["action"], &event["summary"], &event["tool"]),
        (
            &json!("running command"),
            &json!("Run the tests"),
            &json!("Bash")
        )
    );
    assert_eq!(
        (&event["call_id"], &event["started_at_ms"], &event["ts"]),
        (&json!("c-2"), &json!(7_000), &json!(7_000))
    );
    assert_eq!(
        (&row["activity"]["action"], &row["activity"]["summary"]),
        (&json!("running command"), &json!("Running shell command"))
    );
    assert_eq!(
        (&row["model"], &row["context_tokens"]),
        (&json!("fable"), &json!(5))
    );
    // Nothing compacted yet: the row says so (compaction_outcome).
    assert_eq!(row["last_compaction"], serde_json::Value::Null);
    // An active agent has no archiver (Rust contract 200, archive_by_anyone).
    assert_eq!(row.get("archived_by"), Some(&serde_json::Value::Null));
    assert_eq!(
        row.as_object().unwrap().len(),
        // The Python Host's 55 minus removed `dreaming_enabled`, plus Rust's `transit`,
        // `archived_by` and `last_message_preview` (contract 219, chat_preview_parts).
        57,
        "the fields of the snapshot row"
    );
    let mut legacy_row = row.clone();
    legacy_row["dreaming_enabled"] = json!(false);
    let typed_legacy: AgentSummary = serde_json::from_value(legacy_row).unwrap();
    assert_eq!(typed_legacy.session, "maximus");
    let typed: AgentSummary = serde_json::from_value(row).unwrap();
    assert_eq!(typed.session, "maximus");
}

#[test]
fn the_row_of_an_agent_that_never_ran_and_of_one_that_was_stopped() {
    let mut fresh = status(None, None);
    fresh.backend_session = None;
    fresh.head_revision = 0;
    let row = summary(&record(), &fresh, "claude", None, None, false);
    assert_eq!(row["latest_state"], "spawned");
    assert_eq!(
        (
            &row["activity"]["action"],
            &row["activity"]["summary"],
            &row["activity"]["state"]
        ),
        (&json!("started"), &json!("Started"), &json!("idle"))
    );
    assert!(
        row["live_activity"].is_null(),
        "nothing to show of a turn that never was"
    );
    assert_eq!(
        (&row["conversation_id"], &row["last_message"]),
        (&json!(""), &json!(""))
    );
    assert_eq!(
        (&row["last_turn_end"], &row["turn_started_at"]),
        (&json!(0), &json!(0))
    );
    assert_eq!(row["latest_state_ts"], 1, "as it is since it was made");

    let halted = status(None, Some(Outcome::stopped(control::Control::by("user"))));
    let row = summary(&record(), &halted, "claude", None, None, false);
    assert_eq!(row["latest_state"], "interrupted");
    assert_eq!(
        (
            &row["live_activity"]["state"],
            &row["live_activity"]["headline"]
        ),
        (&json!("interrupted"), &json!("Interrupted"))
    );
    assert_eq!(
        row["turn_started_at"], 0,
        "at rest no turn runs, however the last one ended"
    );
    assert_eq!(row["last_turn_end"], 0);

    let done = summary(
        &record(),
        &Status {
            completed_at_ms: Some(4_000),
            ..status(None, Some(Outcome::Completed))
        },
        "claude",
        None,
        Some(&ended()),
        false,
    );
    // A turn that failed or was stopped since does not take that away.
    let later = summary(
        &record(),
        &Status {
            completed_at_ms: Some(4_000),
            answered_by: Some("fable".to_string()),
            ..halted
        },
        "claude",
        None,
        None,
        false,
    );
    assert_eq!(
        (
            &later["last_turn_end"],
            &later["model"],
            &later["latest_state"]
        ),
        (&json!(4_000), &json!("fable"), &json!("interrupted"))
    );
    assert_eq!(
        (&done["last_turn_end"], &done["turn_started_at"]),
        (&json!(4_000), &json!(0))
    );
    assert_eq!(done["live_activity"]["state"], "idle");
    assert!(done["live_activity"]["headline"].is_null());
}

#[test]
fn agent_summary_keeps_chat_timestamps_in_epoch_milliseconds() {
    let completed_at_ms = 1_795_350_123_456;
    let mut completed = status(None, Some(Outcome::Completed));
    completed.last.as_mut().unwrap().ended_at_ms = completed_at_ms;
    completed.completed_at_ms = Some(completed_at_ms);
    let row = summary(&record(), &completed, "claude", None, None, false);
    assert_eq!(row["last_activity"], completed_at_ms);
    assert_eq!(row["last_turn_end"], completed_at_ms);
}

#[test]
fn events_have_the_shapes_the_apps_read() {
    let thinking = status(Some(Activity::Thinking), None);
    let live = thinking.live.clone().unwrap();
    let sent = dispatched(&record(), &live, 1, &WorkingWith::User);
    assert_eq!(
        sent,
        json!({"type": "agent-state", "agent_id": "a1", "session": "maximus", "kind": "thinking",
               "client_msg_id": "m2", "trace_id": "trace-2", "queue_started": false, "queue_remaining": 1,
               "audience": "user"})
    );
    // A turn another agent began works for the agents, and names that agent where this Host
    // has it; an agent of a peer Host is not named.
    let with = WorkingWith::Agents {
        sender: Some(("a2".to_string(), "Boss".to_string())),
    };
    let for_agents = dispatched(&record(), &live, 1, &with);
    assert_eq!(
        (
            &for_agents["audience"],
            &for_agents["sender_agent_id"],
            &for_agents["sender_name"]
        ),
        (&json!("agents"), &json!("a2"), &json!("Boss"))
    );
    let from_a_peer = dispatched(&record(), &live, 1, &WorkingWith::Agents { sender: None });
    assert_eq!(from_a_peer["audience"], "agents");
    assert!(from_a_peer.get("sender_agent_id").is_none());
    assert!(from_a_peer.get("sender_name").is_none());
    // A turn that an answer or a goal began says so, and one that came through the queue.
    let woken = LiveStatus {
        origin: Origin::Trigger {
            name: "automation".to_string(),
        },
        from_queue: true,
        ..live.clone()
    };
    assert_eq!(
        dispatched(&record(), &woken, 0, &WorkingWith::User)["queue_started"],
        true
    );
    let by_itself = Status {
        live: Some(woken),
        ..thinking.clone()
    };
    assert_eq!(
        state(&record(), &by_itself, "claude", None)["detail"]["origin"],
        "automation"
    );
    let told = state(&record(), &thinking, "claude", None);
    assert_eq!(
        (&told["kind"], &told["status_text"]),
        (&json!("thinking"), &json!(""))
    );
    assert_eq!(
        told["detail"],
        json!({"backend_session_id": "sess-1", "dispatch": "claude", "origin": "user", "source": "pwa", "trace_id": "trace-2"})
    );
    let doing = activity(&record(), &thinking);
    assert_eq!(
        (
            &doing["action"],
            &doing["state"],
            &doing["status"],
            &doing["summary"],
            &doing["turn_started_ms"]
        ),
        (
            &json!("thinking"),
            &json!("thinking"),
            &json!("running"),
            &json!("Thinking"),
            &json!(5_000)
        )
    );
    assert!(doing["call_id"].is_null() && doing.get("stop_actor").is_none());

    let done = status(None, Some(Outcome::Completed));
    // Claude Code tells what its session has cost so far: what the turn cost is said with
    // its end, also where that is not known.
    assert_eq!(
        state(&record(), &done, "claude", Some(&ended()))["detail"],
        json!({"dispatch": "clarp", "duration_ms": 2_900, "origin": "user", "trace_id": "trace-1", "tokens_in": 5, "tokens_out": 7, "cost_usd": null})
    );
    let mut costly = ended();
    costly.cost_micros = Some(250_000);
    assert_eq!(
        state(&record(), &done, "claude", Some(&costly))["detail"]["cost_usd"],
        0.25
    );
    assert_eq!(
        state(&record(), &done, "claude", None)["detail"]["cost_usd"],
        Value::Null
    );
    assert!(
        state(&record(), &done, "codex", Some(&costly))["detail"]
            .get("cost_usd")
            .is_none()
    );
    assert_eq!(
        state(&record(), &done, "scripted", None)["detail"]["dispatch"],
        "scripted"
    );
    assert_eq!(activity(&record(), &done)["summary"], "Done");

    let halted = status(None, Some(Outcome::stopped(control::Control::by("user"))));
    let told = state(&record(), &halted, "claude", None);
    assert_eq!(told["kind"], "interrupted");
    assert_eq!(told["detail"]["source"], "user_stop");
    // A Stop names the trace of the turn it stopped, where its end is known, and no other
    // (R92, the Python Host's PR 451): never the trace of a turn before it.
    assert!(told["detail"].get("trace_id").is_none());
    assert_eq!(
        state(&record(), &halted, "claude", Some(&ended()))["detail"]["trace_id"],
        "trace-1"
    );
    let mut earlier = ended();
    earlier.turn = 0;
    let not_of_it = state(&record(), &halted, "claude", Some(&earlier));
    assert!(not_of_it["detail"].get("trace_id").is_none());
    // A failed turn names its trace, first, on every failure.
    let failed = status(
        None,
        Some(Outcome::Failed {
            reason: "stream error: connection reset by peer".to_string(),
            kind: String::new(),
        }),
    );
    let told = state(&record(), &failed, "claude", Some(&ended()));
    assert_eq!(told["detail"]["trace_id"], "trace-1");
    assert_eq!(
        told["detail"]
            .as_object()
            .unwrap()
            .keys()
            .next()
            .map(String::as_str),
        Some("trace_id")
    );
    assert_eq!(
        state(&record(), &failed, "claude", Some(&earlier))["detail"]["trace_id"],
        ""
    );
    let after = activity(&record(), &halted);
    assert_eq!(
        (
            &after["action"],
            &after["status"],
            &after["summary"],
            &after["stop_actor"]
        ),
        (
            &json!("needs attention"),
            &json!("error"),
            &json!("Turn stopped"),
            &json!("user")
        )
    );

    let held = queue_updated(&record(), &thinking, QueueUpdate::Mailbox);
    assert_eq!(
        (
            &held["queue_depth"],
            &held["queue_paused"],
            &held["queue_revision"],
            &held["queue_started"]
        ),
        (&json!(1), &json!(true), &json!(7), &json!(false))
    );
    assert!(held.get("client_msg_id").is_none());
    let left = queue_updated(
        &record(),
        &thinking,
        QueueUpdate::Started(QueueIdentity {
            client_id: "m2",
            origin: &Origin::User,
            sender_agent_id: None,
            sender_name: None,
        }),
    );
    assert_eq!(
        (&left["client_msg_id"], &left["queue_started"]),
        (&json!("m2"), &json!(true))
    );
    // Each is an event of the contract: it reads as the type the apps are generated from.
    for (event, is) in [
        (sent, "agent-state"),
        (doing, "agent-activity"),
        (left, "queue-updated"),
    ] {
        let mut numbered = event;
        numbered["event_id"] = json!(5);
        let typed: Envelope = serde_json::from_value(numbered).unwrap();
        assert_eq!(typed.event_id, Some(5));
        let name = match typed.event {
            Event::AgentState(_) => "agent-state",
            Event::AgentActivity(_) => "agent-activity",
            Event::QueueUpdated(_) => "queue-updated",
            _ => "other",
        };
        assert_eq!(name, is);
    }
}

#[test]
fn a_finished_turn_is_told_to_the_user() {
    let reply = version(
        Entry::Reply(Reply {
            origin: Origin::User,
            id: "r-1".to_string(),
            turn: 1,
            text: "All done.".to_string(),
            trace_id: None,
            ..Reply::default()
        }),
        9,
        None,
    );
    let from = |client: &'static str| Asked {
        message_id: "u-1",
        client,
    };
    let told = user_notification(&record(), "pn-abc", &from(""), &reply, 4_000).unwrap();
    assert_eq!(
        (
            &told["type"],
            &told["preview"],
            &told["source_message_id"],
            &told["cause_message_id"]
        ),
        (
            &json!("user-notification"),
            &json!("All done."),
            &json!("r-1"),
            &json!("u-1")
        )
    );
    assert_eq!(
        (&told["badge"], &told["unread"], &told["push"]),
        (&json!(true), &json!(true), &json!(true))
    );
    assert_eq!(told["reason"], "text-reply");

    // A user who asked at the desk is told, and not paged.
    let at_the_desk =
        user_notification(&record(), "pn-abc", &from("desktop"), &reply, 4_000).unwrap();
    assert_eq!(
        (&at_the_desk["reason"], &at_the_desk["push"]),
        (&json!("text-reply-desktop"), &json!(false))
    );
    // What one agent answers another tells nobody.
    let between_agents = version(
        Entry::Reply(Reply {
            origin: Origin::Agent {
                agent_id: "a2".to_string(),
            },
            id: "r-2".to_string(),
            turn: 2,
            text: "Done as you asked.".to_string(),
            trace_id: None,
            ..Reply::default()
        }),
        12,
        None,
    );
    assert_eq!(
        user_notification(&record(), "pn-abc", &from(""), &between_agents, 4_000),
        None
    );
    // What the Host brought the agent for its user (an answer, a goal) is told.
    let by_itself = version(
        Entry::Reply(Reply {
            origin: Origin::Trigger {
                name: "automation".to_string(),
            },
            id: "r-3".to_string(),
            turn: 3,
            text: "The goal is reached.".to_string(),
            trace_id: None,
            ..Reply::default()
        }),
        15,
        None,
    );
    let told = user_notification(&record(), "pn-abc", &from(""), &by_itself, 4_000).unwrap();
    assert_eq!(
        (&told["origin"], &told["push"]),
        (&json!("automation"), &json!(true))
    );
    // A quiet agent (a janitor) tells nobody of a turn, whatever began it: not of the user's
    // own message, not of what the Host brought it.
    let janitor = AgentRecord {
        is_janitor: true,
        ..record()
    };
    assert_eq!(
        user_notification(&janitor, "pn-abc", &from(""), &reply, 4_000),
        None
    );
    assert_eq!(
        user_notification(&janitor, "pn-abc", &from(""), &by_itself, 4_000),
        None
    );
}

#[test]
fn what_an_agent_finished_for_its_user_is_kept_as_the_oracles_voice_is_shown_it() {
    use clarp_kernel::oracle::attention;
    let end = |ended_at_ms: i64| TurnEnd {
        id: "t-1".to_string(),
        turn: 1,
        closes: "r-1".to_string(),
        status: "completed".to_string(),
        never_ran: None,
        replaced_by: None,
        started_at_ms: Some(10),
        ended_at_ms,
        tool_count: 0,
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
    };
    let asked = |origin: Origin| {
        let message = Message {
            id: "u-1".to_string(),
            text: "Is it done?".to_string(),
            origin,
            ..Message::default()
        };
        version(Entry::Message(message), 1, None)
    };
    let answer = |origin: Origin, text: &str| {
        let reply = Reply {
            origin,
            id: "r-1".to_string(),
            turn: 1,
            text: text.to_string(),
            trace_id: None,
            ..Reply::default()
        };
        version(Entry::Reply(reply), 9, Some(end(4_000)))
    };
    let oracle = || Origin::Trigger {
        name: "oracle".to_string(),
    };
    let said = "  All done. <speak>It is done.</speak>  ";
    let (rests, user) = (status(None, Some(Outcome::Completed)), Origin::User);
    let kept = finished(
        &record(),
        &rests,
        &asked(user.clone()),
        &answer(user.clone(), said),
    );
    let kept = kept.unwrap();
    // What the user was told of it, under the name both Hosts tell it by; and the two
    // rows as the conversation has them, in the conversation its tool calls its own.
    assert_eq!(
        kept["notification_id"],
        notify::id("a1", 4_000).as_str(),
        "{kept}"
    );
    assert_eq!(
        (&kept["notify"], &kept["unread"], &kept["written_to_since"]),
        (&json!(true), &json!(true), &json!(false))
    );
    assert_eq!(
        (&kept["answer"], &kept["asked"]),
        (
            &json!({
                "role": "assistant", "agent_id": "a1", "backend_session_id": "sess-1",
                "origin": "user", "text": said,
            }),
            &json!({
                "role": "user", "agent_id": "a1", "backend_session_id": "sess-1",
                "origin": "user", "text": "Is it done?",
            })
        )
    );
    // The rule shows it to a voice, by the agent's name, until it is a day old; and as
    // something old once a quarter of an hour has passed.
    let shown = attention::finished([&kept], 4_000 + 60_000, 20);
    assert_eq!(
        shown,
        [json!({
            "notification_id": notify::id("a1", 4_000), "source_message_id": "r-1",
            "cause_message_id": "u-1", "agent_id": "a1", "agent": "Maximus",
            "session": "maximus", "backend_session_id": "sess-1", "origin": "user",
            "reference_ts": 4_000, "stale": false,
            "source_text": "All done. <speak>It is done.</speak>",
        })]
    );
    let later = attention::finished([&kept], 4_000 + 16 * 60_000, 20);
    assert_eq!(later[0]["stale"], true);
    assert_eq!(
        attention::finished([&kept], 4_001 + 24 * 3_600_000, 20),
        [] as [Value; 0]
    );
    // What the Oracle handed on for the user is the user's own too.
    let handed = finished(
        &record(),
        &rests,
        &asked(oracle()),
        &answer(oracle(), "Found."),
    );
    let shown = attention::finished([&handed.unwrap()], 5_000, 20);
    assert_eq!(shown[0]["origin"], "oracle");
    // An agent that was never told its tool's name for the conversation has the Host's.
    let unnamed = Status {
        backend_session: None,
        ..rests.clone()
    };
    let kept = finished(
        &record(),
        &unnamed,
        &asked(user.clone()),
        &answer(user.clone(), said),
    );
    assert_eq!(kept.unwrap()["backend_session_id"], "conv-1");
    // Nothing is kept of a turn nobody was told the end of: one that said nothing for
    // the user, and what one agent answered another.
    let nothing = answer(user.clone(), "");
    assert_eq!(
        finished(&record(), &rests, &asked(user.clone()), &nothing),
        None
    );
    let other = || Origin::Agent {
        agent_id: "a2".to_string(),
    };
    let between = finished(
        &record(),
        &rests,
        &asked(other()),
        &answer(other(), "Done."),
    );
    assert_eq!(between, None);
    // Nor of a row that closed no turn, or of a turn no message began.
    let open = version(answer(user.clone(), said).entry, 9, None);
    assert_eq!(
        finished(&record(), &rests, &asked(user.clone()), &open),
        None
    );
    let no_message = answer(user.clone(), said);
    assert_eq!(finished(&record(), &rests, &no_message, &no_message), None);
}

/// The prompt a goal's owner is woken with never shows as something the user typed: it is
/// a quiet automated row in every view, on rows kept before this rule and on rows the other
/// Host served, and in the queue while it waits. What the agent answers is shown as ever.
#[test]
fn a_goals_wake_is_the_hosts_own_business_in_every_view() {
    let automation = Origin::Trigger {
        name: "automation".to_string(),
    };
    let prompt = "Continue your durable outcome commitment. Reassess current conditions.";
    let wake = version(
        Entry::Message(Message {
            id: "u-task-goal-0123456789abcdef".to_string(),
            text: prompt.to_string(),
            origin: automation.clone(),
            trace_id: Some("task-goal-0123456789abcdef".to_string()),
            sender: None,
            client: None,
            ..Message::default()
        }),
        1,
        None,
    );
    let shown = row(&wake);
    assert_eq!(
        (
            &shown["role"],
            &shown["text"],
            &shown["automated"],
            &shown["automation_kind"]
        ),
        (
            &json!("user"),
            &json!("Goal check-in"),
            &json!(true),
            &json!("goal")
        )
    );
    assert!(
        !previewed(&wake),
        "no list of chats shows it as the last thing said"
    );
    let answer = version(
        Entry::Reply(Reply {
            origin: automation.clone(),
            id: "r-1".to_string(),
            turn: 1,
            text: "Train GT is live.".to_string(),
            trace_id: None,
            ..Reply::default()
        }),
        2,
        None,
    );
    let answered = row(&answer);
    assert_eq!(
        (&answered["text"], &answered["automated"]),
        (&json!("Train GT is live."), &json!(false)),
        "the agent's answer is shown as ever"
    );
    let carried = version(
        Entry::Imported(Imported {
            id: "u-task-goal-fedcba9876543210".to_string(),
            row: json!({"id": "u-task-goal-fedcba9876543210", "role": "user",
                        "origin": "automation", "text": prompt,
                        "automated": false, "automation_kind": ""}),
        }),
        3,
        None,
    );
    let from_before = row(&carried);
    assert_eq!(
        (
            &from_before["text"],
            &from_before["automated"],
            &from_before["automation_kind"]
        ),
        (&json!("Goal check-in"), &json!(true), &json!("goal"))
    );
    assert!(!previewed(&carried));
    let typed = version(
        Entry::Imported(Imported {
            id: "u-7".to_string(),
            row: json!({"id": "u-7", "role": "user", "text": "Hello", "automated": false}),
        }),
        4,
        None,
    );
    assert_eq!(
        row(&typed)["text"],
        "Hello",
        "what the user typed stays as it was"
    );
}

#[test]
fn what_a_watcher_or_the_hosts_routine_began_is_marked_and_shown_as_such() {
    let from = |name: &str| Origin::Trigger {
        name: name.to_string(),
    };
    let asked = |origin: Origin, text: &str| {
        version(
            Entry::Message(Message {
                id: "u-1".to_string(),
                text: text.to_string(),
                origin,
                trace_id: None,
                sender: None,
                client: None,
                ..Message::default()
            }),
            1,
            None,
        )
    };
    let said = |origin: Origin, text: &str| {
        version(
            Entry::Reply(Reply {
                origin,
                id: "r-1".to_string(),
                turn: 1,
                text: text.to_string(),
                trace_id: None,
                ..Reply::default()
            }),
            2,
            None,
        )
    };
    let event = row(&asked(from("watcher"), "poll the synthetic queue"));
    assert_eq!(
        (
            &event["text"],
            &event["automated"],
            &event["automation_kind"]
        ),
        (
            &json!("Automated watcher event"),
            &json!(true),
            &json!("watcher")
        )
    );
    let nothing = row(&said(from("heartbeat"), "HEARTBEAT_OK"));
    assert_eq!(nothing["text"], "Heartbeat check: no action needed.");
    let something = row(&said(from("heartbeat"), "The disk is full."));
    assert_eq!(
        (&something["text"], &something["automated"]),
        (&json!("The disk is full."), &json!(true))
    );
    // What the Host brings an agent for its user is no routine: shown as it is.
    let brought = row(&asked(from("automation"), "[Clarp decision resolved]"));
    assert_eq!(
        (
            &brought["text"],
            &brought["automated"],
            &brought["automation_kind"]
        ),
        (
            &json!("[Clarp decision resolved]"),
            &json!(false),
            &json!("")
        )
    );
    // A list of chats shows the last thing someone said, and nothing automated.
    assert!(!previewed(&said(from("heartbeat"), "The disk is full.")));
    assert!(!previewed(&asked(from("watcher"), "poll")));
    assert!(previewed(&asked(from("automation"), "The answer is yes.")));
    assert!(previewed(&said(Origin::User, "Done.")));
    assert!(!previewed(&said(Origin::User, "")));
}

#[test]
fn a_notification_says_what_was_said_aloud_or_else_what_was_written() {
    assert_eq!(
        notification_preview(
            "Here is the table.\n<speak>Done, <vox>um,</vox> two files changed.</speak>\n| a | b |"
        ),
        Some(("Done, two files changed.".to_string(), "speak")),
        "what the agent said aloud, as a screen shows it"
    );
    assert_eq!(
        notification_preview("All <break time=\"300ms\"/> done."),
        Some(("All done.".to_string(), "text-reply"))
    );
    assert_eq!(
        notification_preview("<speak>Good. [sigh] Finally done.</speak>"),
        Some(("Good. Finally done.".to_string(), "speak")),
        "what the engine acts out is not shown"
    );
    assert_eq!(notification_preview("HEARTBEAT_OK"), None);
    assert_eq!(
        notification_preview("Heartbeat check: no action needed."),
        None
    );
    assert_eq!(notification_preview("<team>only for the team</team>"), None);
    let long = "word ".repeat(60);
    let (preview, _) = notification_preview(&long).unwrap();
    assert!(preview.chars().count() <= 180, "{preview}");
    assert!(preview.ends_with("word…"), "{preview}");
}

#[test]
fn a_preview_is_one_line_without_markup_and_not_long() {
    let asked_text = |text: &str| {
        version(
            Entry::Message(Message {
                id: "u-1".to_string(),
                text: text.to_string(),
                origin: Origin::User,
                ..Message::default()
            }),
            9,
            None,
        )
    };
    let reply = |text: &str| {
        version(
            Entry::Reply(Reply {
                origin: Origin::User,
                id: "r-1".to_string(),
                turn: 1,
                text: text.to_string(),
                trace_id: None,
                ..Reply::default()
            }),
            9,
            None,
        )
    };
    // What the chat draws of a reply with a spoken gist before its answer: the answer,
    // never the gist (the UX loop's round 3, issue 802).
    assert_eq!(
        preview(&reply(
            "<speak>Hi <vox>um</vox> there.</speak>\n\nSecond line."
        )),
        "Second line."
    );
    let gist = "<speak>Sure <break time=\"350ms\"/> <vox>so</vox>, the gist: Postgres never \
                overwrites rows.</speak>\n\n# PostgreSQL MVCC\n\nEvery row has versions.";
    assert_eq!(
        preview(&reply(gist)),
        "PostgreSQL MVCC Every row has versions."
    );
    // A reply that is only spoken shows its spoken words: there is nothing else.
    assert_eq!(
        preview(&reply("<speak>Done <vox>um</vox>, it is green.</speak>")),
        "Done it is green."
    );
    // A spoken block still arriving is not the written part either.
    assert_eq!(
        preview(&reply("Written first. <speak>And then")),
        "Written first."
    );
    let long = preview(&reply(&"abcdefghi ".repeat(20)));
    assert!(long.chars().count() <= 80, "{long}");
    assert!(long.ends_with("abcdefghi…"), "{long}");
    assert_eq!(preview(&reply("<team>x</team>")), "");
    // What the chat draws, the list names: never the Markdown that draws it.
    let image = reply("![Synthetic picker fixture](clarp-media://asset/asset_AbC_123)");
    assert_eq!(preview(&image), "Image: Synthetic picker fixture");
    // The apps word it in the user's language from its kind and values.
    assert_eq!(
        preview_parts(&image),
        json!({"kind": "image", "caption": "Synthetic picker fixture", "own": false})
    );
    let sent = asked_text(
        "![photo](clarp-media://asset/asset_1)\n![two](clarp-media://asset/asset_2)",
    );
    assert_eq!(preview(&sent), "You: 2 images");
    assert_eq!(
        preview_parts(&sent),
        json!({"kind": "images", "count": 2, "own": true})
    );
    // A row never carries what is metadata.
    let shown = row(&reply("Visible.\n<oai-mem-citation>c</oai-mem-citation>"));
    assert_eq!(shown["text"], "Visible.\n");
}

#[test]
fn a_rows_tools_are_one_header_for_an_app_that_opens_cards_itself() {
    let long = "x".repeat(300);
    let mut page = json!({ "turns": [
        { "id": "u-1", "tools": [], "display_cells": [] },
        { "id": "t-1", "display_cells": [], "tools": [
            { "id": "toolu_1", "name": "Bash", "summary": long, "action": "Ran", "status": "ok",
              "command": "echo", "result": "synthetic" },
            { "id": "toolu_2", "name": "Read", "summary": "notes.md", "action": "Read", "status": "ok" },
        ] },
        { "id": "t-2", "tools": [{ "id": "c-1", "name": "Edit", "summary": "notes.md" }, "odd"],
          "display_cells": [
            { "id": "cell-1", "kind": "exec", "title": "Ran", "lines": [1, 2, 3], "more": true },
            { "id": "cell-2", "kind": "patch", "title": "Edited", "lines": [] },
            { "id": "cell-3", "kind": "search", "title": "Searched" },
        ] },
    ] });
    without_tool_details(&mut page);
    let rows = page["turns"].as_array().unwrap();
    // A row without tools says so.
    assert_eq!(
        (
            &rows[0]["tool_details_available"],
            &rows[0]["activity_count"],
            &rows[0]["tools"]
        ),
        (&json!(false), &json!(0), &json!([]))
    );
    // Two cards: one header, cut to what a header holds, and nothing of what the card held.
    assert_eq!(
        (
            &rows[1]["tool_details_available"],
            &rows[1]["activity_count"]
        ),
        (&json!(true), &json!(2))
    );
    let header = &rows[1]["tools"][0];
    assert_eq!(rows[1]["tools"].as_array().unwrap().len(), 1);
    assert_eq!(header["summary"].as_str().unwrap().chars().count(), 240);
    assert!(header["summary"].as_str().unwrap().ends_with('…'));
    assert_eq!(
        (&header["id"], &header["name"], &header["status"]),
        (&json!("toolu_1"), &json!("Bash"), &json!("ok"))
    );
    assert_eq!((header.get("command"), header.get("result")), (None, None));
    // Cells: one header that says how much is behind it; an edit counts as the edit, not
    // as its patch.
    assert_eq!(
        rows[2]["activity_count"], 3,
        "two cells that are no patch, and the edit"
    );
    assert_eq!(
        rows[2]["display_cells"],
        json!([{ "id": "cell-1", "kind": "exec", "title": "Ran", "detail_count": 5 }])
    );
    assert_eq!(
        rows[2]["tools"],
        json!([{ "id": "c-1", "name": "Edit", "summary": "notes.md" }])
    );
}

#[test]
fn compact_log_keeps_failed_entries_as_in_the_python_host() {
    let vectors: Value = serde_json::from_str(include_str!(
        "../../../clarp-kernel/tests/fixtures/compact-log-vectors.json"
    ))
    .unwrap();
    let mut page = json!({ "turns": vectors["full"] });
    without_tool_details(&mut page);
    assert_eq!(page["turns"], vectors["compact"]);
}

/// The other agents a row names are named as the roster has them when the row is read,
/// as the Python Host names them (`tools/roster-names-vectors.py`, from its `list_messages`
/// and `provenance_fields`): the same rows read as they were written, after their sender
/// was renamed, and after it was removed; and a row of an agent the roster never had.
#[test]
fn the_agents_a_row_names_are_named_as_the_python_hosts_roster_has_them_when_it_is_read() {
    let vectors: Value = serde_json::from_str(include_str!(
        "../../../clarp-kernel/tests/fixtures/roster-names-vectors.json"
    ))
    .unwrap();
    const FIELDS: [&str; 6] = [
        "sender_agent_id",
        "sender_name",
        "sender_session",
        "reply_to_agent_id",
        "reply_to_name",
        "reply_to_session",
    ];
    for state in vectors["states"].as_array().unwrap() {
        let roster = &state["roster"];
        let shown_as = |id: &str| -> Option<(String, String)> {
            let agent = roster.get(id)?;
            let text = |key: &str| agent[key].as_str().map(str::to_string);
            Some((text("persona")?, text("session")?))
        };
        let expected = state["rows"].as_array().unwrap();
        // The rows as this Host keeps them: a user's row with its sender as it was when the
        // message was taken, an answer with the id of whom it answers.
        let kept: Vec<Value> = expected
            .iter()
            .enumerate()
            .map(|(n, said)| {
                let entry = if said["role"] == "user" {
                    let agent_id = said["sender_agent_id"].as_str().unwrap().to_string();
                    Entry::Message(Message {
                        id: format!("u-{n}"),
                        text: said["text"].as_str().unwrap().to_string(),
                        origin: Origin::Agent {
                            agent_id: agent_id.clone(),
                        },
                        sender: Some(clarp_kernel::conversation::Sender {
                            agent_id,
                            name: "as it was named when the message was taken".to_string(),
                            session: "a session it had then".to_string(),
                        }),
                        ..Message::default()
                    })
                } else {
                    let agent_id = said["reply_to_agent_id"].as_str().unwrap().to_string();
                    Entry::Reply(Reply {
                        id: format!("r-{n}"),
                        turn: 1,
                        text: said["text"].as_str().unwrap().to_string(),
                        trace_id: None,
                        origin: Origin::Agent { agent_id },
                        tools: Vec::new(),
                        backend_session: None,
                    })
                };
                row(&version(entry, (n as u64 + 1) << 20, None))
            })
            .collect();
        let mut answer = json!({ "turns": kept });
        roster_names(&mut answer, &shown_as);
        for (shown, expected) in answer["turns"].as_array().unwrap().iter().zip(expected) {
            for field in FIELDS {
                assert_eq!(
                    shown[field], expected[field],
                    "{}: {field} of {}",
                    state["state"], expected["text"]
                );
            }
        }
    }
}

fn settled(outcome: Outcome, origin: Origin) -> Settled {
    Settled {
        id: clarp_kernel::turn::TurnId(41),
        message_seq: 3,
        origin,
        outcome,
        accepted_at_ms: 1_000,
        started_at_ms: Some(1_100),
        ended_at_ms: 9_000,
        tool_count: 0,
        attempts: 3,
        account_waits: 0,
        never_ran: false,
    }
}

fn failed(kind: &str) -> Outcome {
    Outcome::Failed {
        reason: "it broke".to_string(),
        kind: kind.to_string(),
    }
}

#[test]
fn a_failed_turn_is_told_once_under_its_turns_id_and_marks_the_chat_unread() {
    let ended = settled(failed(failures::USAGE_LIMIT), Origin::User);
    let turn = FailedTurn {
        model: "opus",
        message_id: "m-1",
        trace_id: "t-1",
    };
    let told = failed_notification(&record(), &ended, &turn).unwrap();
    assert_eq!(told["type"], "user-notification");
    assert_eq!(told["event"], "failed");
    assert_eq!(told["error_kind"], "usage_limit");
    assert_eq!(told["error_code"], "usage_limit");
    assert_eq!(told["cause_message_id"], "m-1");
    assert_eq!(told["title"], "Maximus couldn't finish");
    assert_eq!(told["title_loc_key"], "notify.body.failed_title");
    assert_eq!(told["title_loc_args"], json!(["Maximus"]));
    // The sentence as every app draws it: its key, the arguments its catalog string
    // takes, the English as the fallback.
    let key = told["body_loc_key"].as_str().unwrap();
    assert_eq!(key, "error.usage_limit");
    let wanted = clarp_kernel::turn_error::placeholders(key).len();
    assert_eq!(told["body_loc_args"].as_array().unwrap().len(), wanted);
    assert!(!told["preview"].as_str().unwrap().is_empty());
    // Never the text to copy: only the first action's id, and its moment.
    if let Some(primary) = told["primary_action"].as_object() {
        assert!(primary.keys().all(|key| key == "id" || key == "at_ms"));
    }
    assert_eq!(told["unread"], true);
    assert_eq!(told["badge"], true);
    assert_eq!(told["push"], true);
    // Told again (a client that asks, a second look), the same turn goes by the same id:
    // the phone replaces it, never shows two.
    let again = failed_notification(&record(), &ended, &turn).unwrap();
    assert_eq!(again["notification_id"], told["notification_id"]);
    let next = Settled {
        id: clarp_kernel::turn::TurnId(42),
        ..ended.clone()
    };
    let other = failed_notification(&record(), &next, &turn).unwrap();
    assert_ne!(other["notification_id"], told["notification_id"]);
    // The process went away under it: the same, of its own kind.
    let gone = Outcome::Interrupted {
        reason: "shim gone".to_string(),
    };
    let told = failed_notification(&record(), &settled(gone, Origin::User), &turn).unwrap();
    assert_eq!(told["error_kind"], "interrupted");
    // The push says the same.
    let pushed = crate::pusher::failed(&record(), &told);
    assert_eq!(pushed.body_loc.unwrap().key, told["body_loc_key"]);
    assert_eq!(pushed.preview, told["preview"]);
    assert_eq!(pushed.message_id, "m-1");
}

#[test]
fn a_stop_a_helper_a_quiet_agent_and_talk_between_agents_tell_no_failure() {
    let user = Origin::User;
    let stopped = Outcome::Stopped {
        by: "user".to_string(),
        verified: true,
        reason: String::new(),
    };
    assert!(
        failed_notification(
            &record(),
            &settled(stopped, user.clone()),
            &FailedTurn::default()
        )
        .is_none()
    );
    assert!(
        failed_notification(
            &record(),
            &settled(Outcome::Completed, user.clone()),
            &FailedTurn::default()
        )
        .is_none()
    );
    // A kind the user is not told of.
    let unknown = settled(failed(failures::UNKNOWN), user.clone());
    assert!(failed_notification(&record(), &unknown, &FailedTurn::default()).is_none());
    let ended = settled(failed(failures::AUTH), user);
    let helper = AgentRecord {
        role: "helper".to_string(),
        ..record()
    };
    assert!(failed_notification(&helper, &ended, &FailedTurn::default()).is_none());
    let janitor = AgentRecord {
        is_janitor: true,
        ..record()
    };
    assert!(failed_notification(&janitor, &ended, &FailedTurn::default()).is_none());
    let from_an_agent = Origin::Agent {
        agent_id: "a2".to_string(),
    };
    let between = settled(failed(failures::AUTH), from_an_agent);
    assert!(failed_notification(&record(), &between, &FailedTurn::default()).is_none());
    let scheduled = Origin::Trigger {
        name: "heartbeat".to_string(),
    };
    assert!(
        failed_notification(
            &record(),
            &settled(failed(failures::AUTH), scheduled),
            &FailedTurn::default()
        )
        .is_none()
    );
    // A muted agent's failure marks the chat unread and pages nobody.
    let muted = AgentRecord {
        muted: true,
        ..record()
    };
    assert_eq!(
        failed_notification(&muted, &ended, &FailedTurn::default()).unwrap()["push"],
        false
    );
}

fn job(kind: &str, status: &str) -> Job {
    serde_json::from_value(json!({
        "id": "job-1", "kind": kind, "title": "Nightly build", "status": status,
        "generation": 2, "revision": 9, "started_at_ms": 1, "updated_at_ms": 2,
        "heartbeat_timeout_ms": 60_000,
    }))
    .unwrap()
}

#[test]
fn a_job_that_ended_is_told_once_per_run_and_end_and_never_a_helpers_mirror() {
    let told = job_notification(&record(), &job("worker", "succeeded"), 5).unwrap();
    assert_eq!(told["event"], "job_done");
    assert_eq!(told["notification_id"], "job-job-1-2-succeeded");
    assert_eq!(told["preview"], "Finished: Nightly build");
    assert_eq!(told["body_loc_key"], "notify.body.job_succeeded");
    assert_eq!(told["body_loc_args"], json!(["Nightly build"]));
    assert_eq!(told["unread"], false);
    let failed = job_notification(&record(), &job("worker", "failed"), 5).unwrap();
    assert_eq!(failed["preview"], "Failed: Nightly build");
    for (kind, status) in [
        ("worker", "running"),
        ("worker", "cancelled"),
        ("sub-agent", "failed"),
    ] {
        assert!(
            job_notification(&record(), &job(kind, status), 5).is_none(),
            "{kind} {status}"
        );
    }
}

#[test]
fn zero_alloc_serialized_json_len_matches_serde_json_to_vec_exactly() {
    let samples = [
        json!(null),
        json!({"id": "row-1", "text": "Hello \"world\" \n\t — æøå 🚀", "nested": [1, 2.5, true, {"a": "b"}]}),
        json!({"turns": [{"text": "a".repeat(20_000), "tools": [{"output": "é".repeat(5_000)}]}]}),
    ];
    for sample in &samples {
        assert_eq!(
            messages::serialized_json_len(sample),
            serde_json::to_vec(sample).unwrap().len()
        );
    }
}

#[test]
fn log_budget_in_place_truncation_and_header_compaction_preserve_utf8_wire_parity() {
    // 140 KiB of 2-byte UTF-8 chars triggers >128 KiB preview truncation across a UTF-8 boundary.
    let big_utf8 = "ø".repeat(75_000);
    let mut response = json!({
        "has_more": false,
        "turns": [
            { "id": "old", "text": "x".repeat(120_000), "tools": [], "display_cells": [] },
            { "id": "mid", "text": "y".repeat(120_000), "tools": [], "display_cells": [] },
            {
                "id": "huge",
                "text": big_utf8,
                "tools": [{ "output": "z".repeat(30_000) }],
                "display_cells": [{ "detail": "w".repeat(30_000) }]
            }
        ]
    });
    let expected_huge_full = serde_json::to_vec(&response["turns"][2]).unwrap().len();
    apply_log_budget(&mut response, false);
    assert_eq!(response["has_more"], true);
    let turns = response["turns"].as_array().unwrap();
    let huge = turns.last().unwrap();
    assert_eq!(huge["id"], "huge");
    assert_eq!(huge["truncated"], true);
    assert_eq!(huge["full_bytes"], expected_huge_full);
    assert!(huge["text"].as_str().unwrap().len() <= LOG_ROW_PREVIEW_FIELD_LIMIT_BYTES);
    assert!(huge["tools"][0]["output"].as_str().unwrap().len() <= LOG_ROW_PREVIEW_FIELD_LIMIT_BYTES);
    assert!(
        huge["display_cells"][0]["detail"].as_str().unwrap().len()
            <= LOG_ROW_PREVIEW_FIELD_LIMIT_BYTES
    );

    // Compact header preserves exact 240-char cap with trailing space trimmed and ellipsis appended.
    let long_summary = format!("{}   extra", "å".repeat(236));
    let mut details = json!({
        "turns": [{
            "tools": [{
                "id": "t1",
                "name": "Bash",
                "summary": long_summary,
                "action": "run",
                "status": "ok"
            }],
            "display_cells": []
        }]
    });
    without_tool_details(&mut details);
    let summary = details["turns"][0]["tools"][0]["summary"].as_str().unwrap();
    assert!(summary.ends_with('…'));
    assert_eq!(summary.chars().count(), 237);
    assert_eq!(summary, format!("{}…", "å".repeat(236)));
}

#[test]
fn typed_activity_and_live_activity_borrow_static_strings_with_exact_json_parity() {
    use std::borrow::Cow;

    let rec = AgentRecord {
        agent_id: "a1".into(),
        session: "ada".into(),
        persona: "Ada".into(),
        backend: "codex".into(),
        ..Default::default()
    };
    let spawned = status(None, None);
    let typed_spawned = activity_typed(&rec, &spawned, None);
    assert!(matches!(typed_spawned.kind, Cow::Borrowed("spawned")));
    assert!(matches!(typed_spawned.action, Cow::Borrowed("started")));
    assert!(matches!(typed_spawned.summary, Cow::Borrowed("Started")));
    assert!(matches!(typed_spawned.tool, Cow::Borrowed("")));
    assert!(matches!(typed_spawned.file_path, Cow::Borrowed("")));
    assert_eq!(
        serde_json::to_value(&typed_spawned).unwrap(),
        json!({
            "type": "agent-activity",
            "agent_id": "a1",
            "session": "ada",
            "persona": "Ada",
            "kind": "spawned",
            "phase": "spawned",
            "action": "started",
            "state": "idle",
            "status": "ok",
            "summary": "Started",
            "ts": 0,
        })
    );

    let done = status(None, Some(Outcome::Completed));
    let typed_done = activity_typed(&rec, &done, None);
    assert!(matches!(typed_done.kind, Cow::Borrowed("done")));
    assert!(matches!(typed_done.action, Cow::Borrowed("done")));
    assert!(matches!(typed_done.summary, Cow::Borrowed("Done")));
    let done_json = serde_json::to_value(&typed_done).unwrap();
    let legacy_done = activity(&rec, &done);
    for key in ["type", "agent_id", "session", "persona", "kind", "phase", "action", "state", "status", "summary", "ts"] {
        assert_eq!(done_json[key], legacy_done[key], "mismatch on key {key}");
    }

    let thinking = status(Some(Activity::Thinking), None);
    let live = live_activity_typed(&rec, &thinking, "codex", None, None).unwrap();
    assert!(matches!(live.headline, Some(Cow::Borrowed("Thinking"))));
    let live_json = serde_json::to_value(&live).unwrap();
    let expected = summary(&rec, &thinking, "codex", None, None, false);
    for key in ["state", "headline", "since_ms", "turn_id", "turn_started_ms", "running_tools"] {
        assert_eq!(live_json[key], expected["live_activity"][key], "mismatch on live_activity.{key}");
    }
}
