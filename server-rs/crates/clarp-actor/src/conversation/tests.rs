use std::collections::BTreeSet;

use clarp_kernel::agent::AgentEvent;
use clarp_kernel::conversation::{Entry, Reply, TurnEnd};
use clarp_kernel::journal::{coordination_key, kind};
use clarp_kernel::turn::{Origin, TurnEvent, TurnId};
use clarp_ports::log::NewItem;

use super::paging::{Counting, gaps};
use super::*;

#[allow(clippy::unwrap_used)]
fn split_turn_with_note(note_after_steer: bool) -> clarp_kernel::journal::Recorder {
    split_turn(
        if note_after_steer {
            Noted::AfterSteer
        } else {
            Noted::BeforeSteer
        },
        true,
    )
}

/// Where the turn's note to the user is, in a turn for another agent the user wrote into.
#[derive(Clone, Copy, PartialEq)]
enum Noted {
    BeforeSteer,
    AfterSteer,
    AfterReplies,
}

#[allow(clippy::unwrap_used)]
fn split_turn(noted: Noted, ended: bool) -> clarp_kernel::journal::Recorder {
    use clarp_kernel::agent::Command;
    use clarp_kernel::conversation::{Message, Note};
    use clarp_kernel::journal::{Incoming, Recorder};
    use clarp_kernel::steering::Join;
    use clarp_kernel::turn::{Admission, RunOutcome};
    use clarp_ports::log::LogEngine;
    use std::path::Path;

    let log = clarp_store_mem::MemEngine::new()
        .open(
            Path::new("/agents/steer-note"),
            clarp_codec::standard_set("zstd").unwrap(),
        )
        .unwrap();
    let mut recorder = Recorder::open(log).unwrap();
    let accept = |recorder: &mut Recorder, id: &str, origin: Origin, coordination, now| {
        let message = Message {
            id: id.into(),
            text: id.into(),
            origin: origin.clone(),
            ..Message::default()
        };
        recorder
            .accept_message(
                Incoming {
                    key: Some(message.id.clone()),
                    body: serde_json::to_vec(&message).unwrap(),
                    origin,
                    admission: Admission::Queue,
                    coordination,
                    user_word: false,
                },
                now,
            )
            .unwrap()
            .turn
            .unwrap()
    };
    let into = accept(
        &mut recorder,
        "u-peer",
        Origin::Agent {
            agent_id: "peer".into(),
        },
        Some("peer".into()),
        100,
    );
    recorder
        .handle(Command::TurnStarted { turn: into }, 110)
        .unwrap();
    let followup = accept(&mut recorder, "u-steer", Origin::User, None, 120);
    let mut batch = recorder.batch();
    let note = Entry::Note(Note {
        id: "note-user".into(),
        turn: into.0,
        text: "An answer for the user.".into(),
        trace_id: None,
    });
    if noted == Noted::BeforeSteer {
        batch.item(note.to_item(125).unwrap());
    }
    batch
        .command(
            Command::Join {
                turn: followup,
                join: Join {
                    into,
                    uuid: "steer".into(),
                    recovery: None,
                    together: false,
                },
            },
            130,
        )
        .unwrap();
    batch
        .command(Command::JoinRead { turn: followup }, 140)
        .unwrap();
    assert!(split(&mut batch, into, OpenRows::default(), 140).unwrap());
    if noted == Noted::AfterSteer {
        batch.item(note.to_item(145).unwrap());
    }
    for id in ["post-steer", "final-reply"] {
        let reply = Entry::Reply(Reply {
            id: id.into(),
            turn: into.0,
            text: id.into(),
            ..Reply::default()
        });
        batch.item(reply.to_item(150).unwrap());
    }
    if noted == Noted::AfterReplies {
        batch.item(note.to_item(155).unwrap());
    }
    if !ended {
        batch.commit().unwrap();
        return recorder;
    }
    batch
        .command(
            Command::TurnEnded {
                turn: into,
                outcome: RunOutcome::Completed,
            },
            160,
        )
        .unwrap();
    let mut end = TurnEnd::of(batch.agent().last().unwrap(), "final-reply").unwrap();
    end.note_count = 1;
    batch.item(Entry::TurnEnd(end).to_item(160).unwrap());
    batch.commit().unwrap();
    recorder
}

#[test]
#[allow(clippy::unwrap_used)]
fn a_final_reply_after_steer_stays_hidden_when_a_user_note_followed_the_steer() {
    let recorder = split_turn_with_note(true);
    let log = recorder.log();
    let final_reply = one(log, "final-reply").unwrap().unwrap();
    assert_eq!(final_reply.coordination.as_deref(), Some("peer"));
    let page = tail(log, &[], Span::default(), 20, Which::WithoutCoordination).unwrap();
    let ids: Vec<_> = page.entries.iter().map(|row| row.entry.id()).collect();
    // What the agent said after the note is the agents' again, not only its last words:
    // decided by place, never later.
    assert_eq!(ids, ["u-steer", "note-user"]);
    assert_eq!(page.hidden_after.unwrap().messages, 2);
}

/// Rule FU: whether a reply of a turn the user wrote into is the user's is the same
/// while the turn runs and after it ended, wherever the note is: a row the user was
/// shown is never hidden later, and none is shown and then taken away.
#[test]
#[allow(clippy::unwrap_used)]
fn a_reply_of_a_split_turn_is_shown_or_hidden_the_same_before_and_after_its_end() {
    let seen = |noted: Noted, ended: bool| -> Vec<(String, bool)> {
        let recorder = split_turn(noted, ended);
        let log = recorder.log();
        ["post-steer", "final-reply"]
            .iter()
            .map(|id| {
                let row = one(log, id).unwrap().unwrap();
                ((*id).to_string(), row.coordination.is_none())
            })
            .collect()
    };
    for noted in [Noted::BeforeSteer, Noted::AfterSteer, Noted::AfterReplies] {
        assert_eq!(seen(noted, false), seen(noted, true));
    }
    let both = |shown: bool| {
        vec![
            ("post-steer".to_string(), shown),
            ("final-reply".to_string(), shown),
        ]
    };
    assert_eq!(seen(Noted::AfterSteer, true), both(false));
    assert_eq!(seen(Noted::AfterReplies, true), both(true));
    assert_eq!(seen(Noted::BeforeSteer, true), both(true));
}

#[test]
#[allow(clippy::unwrap_used)]
fn a_final_reply_after_steer_is_shown_when_no_user_note_followed_the_steer() {
    let recorder = split_turn_with_note(false);
    let log = recorder.log();
    let final_reply = one(log, "final-reply").unwrap().unwrap();
    assert!(final_reply.coordination.is_none());
    let page = tail(log, &[], Span::default(), 20, Which::WithoutCoordination).unwrap();
    let ids: Vec<_> = page.entries.iter().map(|row| row.entry.id()).collect();
    assert_eq!(ids, ["note-user", "u-steer", "post-steer", "final-reply"]);
    assert!(page.hidden_after.is_none());
}

#[test]
#[allow(clippy::unwrap_used)]
fn imported_settled_anchors_survive_a_filtered_page_boundary() {
    use clarp_kernel::conversation::Imported;
    use clarp_ports::log::LogEngine;
    use serde_json::json;
    use std::path::Path;

    let mut log = clarp_store_mem::MemEngine::new()
        .open(
            Path::new("/agents/moved"),
            clarp_codec::standard_set("zstd").unwrap(),
        )
        .unwrap();
    let rows = [
        (
            "prompt",
            json!({"role":"user","origin":"user","trace_id":"old"}),
        ),
        (
            "work",
            json!({"role":"assistant","text":"Looking","phase":"commentary","trace_id":"old"}),
        ),
        (
            "answer",
            json!({"role":"assistant","text":"Found it","phase":"final","trace_id":"old"}),
        ),
        (
            "marker",
            json!({"role":"assistant","origin":"system","text":"Stopped",
            "trace_id":"old","turn":{"status":"interrupted"}}),
        ),
        (
            "peer",
            json!({"role":"assistant","audience":"agents","text":"For an agent",
            "trace_id":"peer","turn":{"status":"completed"}}),
        ),
        (
            "empty-prompt",
            json!({"role":"user","origin":"oracle","trace_id":"empty"}),
        ),
        (
            "note",
            json!({"role":"assistant","kind":"note","text":"Posted","trace_id":"empty"}),
        ),
        (
            "tool",
            json!({"role":"assistant","tool_name":"Read","text":"Tool",
            "trace_id":"empty","turn":{"status":"completed"}}),
        ),
        (
            "replaced",
            json!({"role":"assistant","text":"Replaced","phase":"final",
            "trace_id":"replaced","turn":{"status":"replaced"}}),
        ),
        (
            "running",
            json!({"role":"assistant","text":"Still working","phase":"final",
            "trace_id":"running"}),
        ),
    ];
    let items: Vec<_> = rows
        .into_iter()
        .map(|(id, mut row)| {
            row["id"] = json!(id);
            Entry::Imported(Imported {
                id: id.to_owned(),
                row,
            })
            .to_item(0)
            .unwrap()
        })
        .collect();
    let head_revision = log.append(&items).unwrap() * REVISION_STEP;
    let anchors = ImportedAnchors::default();
    let span = Span {
        floor: 0,
        head_revision,
        imported_anchors: Some(&anchors),
        anchor_cache: None,
    };
    let chat = Which::chat(true).conversation_view(true);
    let newest = tail(log.as_ref(), &[], span, 1, chat).unwrap();
    assert_eq!(newest.entries[0].entry.id(), "note");
    assert_eq!(newest.entries[0].session_rows, Some(1));
    assert!(newest.has_more);

    let page = after(log.as_ref(), 2 * REVISION_STEP, &[], span, 1, chat).unwrap();
    assert_eq!(page.entries[0].entry.id(), "answer");
    assert_eq!(page.entries[0].session_rows, Some(1));
    assert!(is_conversation(
        &page.entries[0].entry,
        page.entries[0].session_rows
    ));
    assert_eq!(page.latest_revision, 3 * REVISION_STEP);
    let session = tail(log.as_ref(), &[], span, 20, Which::chat(true)).unwrap();
    for row in session
        .entries
        .iter()
        .filter(|row| matches!(row.entry.id(), "work" | "running" | "replaced"))
    {
        assert!(!is_conversation(&row.entry, row.session_rows));
    }
}

#[test]
#[allow(clippy::unwrap_used)]
fn imported_coordination_is_hidden_and_counted_by_its_source_trace() {
    use clarp_kernel::conversation::Imported;
    use clarp_ports::log::LogEngine;
    use serde_json::json;
    use std::path::Path;

    let mut log = clarp_store_mem::MemEngine::new()
        .open(
            Path::new("/agents/imported"),
            clarp_codec::standard_set("zstd").unwrap(),
        )
        .unwrap();
    let rows = [
        (
            "note",
            json!({"kind": "note", "audience": "user", "role": "assistant",
            "text": "For the user", "trace_id": "source-trace"}),
        ),
        (
            "prompt",
            json!({"audience": "agents", "role": "user", "text": "Question",
            "trace_id": "source-trace", "sender_agent_id": "ivy"}),
        ),
        (
            "tool",
            json!({"audience": "agents", "role": "assistant", "tool_name": "Read",
            "text": "Tool detail", "trace_id": "source-trace"}),
        ),
        (
            "reply",
            json!({"audience": "agents", "role": "assistant", "text": "Answer",
            "trace_id": "source-trace", "reply_to_agent_id": "ivy"}),
        ),
    ];
    let items: Vec<_> = rows
        .into_iter()
        .map(|(id, row)| {
            Entry::Imported(Imported {
                id: id.to_owned(),
                row,
            })
            .to_item(0)
            .unwrap()
        })
        .collect();
    let head = log.append(&items).unwrap() * REVISION_STEP;
    let span = Span {
        floor: 0,
        head_revision: head,
        ..Span::default()
    };
    let show = tail(log.as_ref(), &[], span, 4, Which::chat(true)).unwrap();
    assert_eq!(show.entries.len(), 4);
    assert_eq!(show.entries[1].entry.id(), "prompt");
    assert!(show.hidden_after.is_none());

    let hide = Which::chat(true).hide_coordination();
    let hidden = tail(log.as_ref(), &[], span, 1, hide).unwrap();
    assert_eq!(hidden.entries.len(), 1);
    assert_eq!(hidden.entries[0].entry.id(), "note");
    assert!(!hidden.has_more);
    let gap = hidden.hidden_after.unwrap();
    assert_eq!((gap.messages, gap.exchanges, gap.capped), (2, 1, false));
    assert_eq!(gap.senders, BTreeSet::from(["ivy".to_owned()]));
}

#[test]
#[allow(clippy::unwrap_used)]
fn revealing_a_turn_sends_its_old_rows_through_a_delta() {
    use clarp_kernel::conversation::Message;
    use clarp_kernel::journal::{Incoming, Recorder};
    use clarp_kernel::turn::Admission;
    use clarp_ports::log::LogEngine;
    use std::path::Path;

    let engine = clarp_store_mem::MemEngine::new();
    let log = engine
        .open(
            Path::new("/agents/recipient"),
            clarp_codec::standard_set("zstd").unwrap(),
        )
        .unwrap();
    let mut recorder = Recorder::open(log).unwrap();
    let message = Message {
        id: "u-request".into(),
        text: "Look at this".into(),
        origin: Origin::Agent {
            agent_id: "sender".into(),
        },
        ..Message::default()
    };
    recorder
        .accept_message(
            Incoming {
                key: Some(message.id.clone()),
                body: serde_json::to_vec(&message).unwrap(),
                origin: message.origin.clone(),
                admission: Admission::Queue,
                coordination: Some("sender".into()),
                user_word: false,
            },
            100,
        )
        .unwrap();
    let mut batch = recorder.batch();
    let reply = Entry::Reply(Reply {
        id: "assistant-row".into(),
        turn: 1,
        text: "Using a tool".into(),
        ..Reply::default()
    });
    batch.item(reply.to_item(200).unwrap());
    batch.commit().unwrap();
    let cursor = recorder.conversation_seq() * REVISION_STEP;
    assert_eq!(
        mark_of(recorder.log(), 1).unwrap().as_deref(),
        Some("sender")
    );

    let mut batch = recorder.batch();
    let writes = loosen_from(batch.log(), TurnId(1), Some(1), 300).unwrap();
    assert!(!writes.is_empty());
    for item in writes {
        batch.item(item);
    }
    batch.commit().unwrap();
    let span = Span {
        floor: 0,
        head_revision: recorder.conversation_seq() * REVISION_STEP,
        ..Span::default()
    };
    let first = after(recorder.log(), cursor, &[], span, 1, Which::All).unwrap();
    assert!(first.has_more);
    assert_eq!(first.entries[0].entry.id(), "u-request");
    assert_eq!(first.entries[0].ts_ms, 100);
    assert!(first.entries[0].coordination.is_none());
    let next = after(
        recorder.log(),
        first.latest_revision,
        &[],
        span,
        1,
        Which::All,
    )
    .unwrap();
    assert!(!next.has_more);
    assert_eq!(next.entries[0].entry.id(), "assistant-row");
    assert_eq!(next.entries[0].ts_ms, 200);
    assert!(next.entries[0].coordination.is_none());
    assert_eq!(
        original_mark(recorder.log(), 1).unwrap().as_deref(),
        Some("sender")
    );
    assert!(
        loosen_from(recorder.log(), TurnId(1), Some(1), 400)
            .unwrap()
            .is_empty()
    );
}

#[test]
#[allow(clippy::unwrap_used)]
fn counted_runs_match_the_python_host_at_both_caps() {
    use clarp_kernel::conversation::Imported;
    use serde_json::{Value, json};
    let vectors: Value = serde_json::from_str(include_str!(
        "../../../clarp-kernel/tests/fixtures/hidden-coordination-vectors.json"
    ))
    .unwrap();
    let cases = vectors["counts"].as_array().unwrap();
    for case in cases {
        let mut counting = Counting::default();
        for (turn, kind) in (1..).zip(case["nearest"].as_str().unwrap().chars()) {
            let entry = Entry::Imported(Imported {
                id: format!("row-{turn}"),
                row: json!({
                    "role": "assistant",
                    "text": if kind == 'm' { "words" } else { "" },
                    "tool_name": if kind == 't' { "Bash" } else { "" },
                }),
            });
            counting.push(&entry, Some(turn), "agent-2".to_owned());
            if counting.run.capped {
                break;
            }
        }
        if let Some(run) = counting.finish() {
            assert_eq!(json!(run.messages), case["answer"]["messages"]);
            assert_eq!(json!(run.exchanges), case["answer"]["exchanges"]);
            assert_eq!(json!(run.capped), case["answer"]["capped"]);
            assert!(run.senders.contains("agent-2"));
        } else {
            assert!(case["answer"].is_null(), "{case}");
        }
    }
    assert_eq!(cases.len(), 7);
}

#[test]
#[allow(clippy::unwrap_used)]
fn gaps_limit_the_look_back_for_a_tail_or_delta() {
    use clarp_kernel::conversation::Imported;
    use clarp_kernel::turn::Admission;
    use clarp_ports::log::LogEngine;
    use serde_json::{Value, json};

    let vectors: Value = serde_json::from_str(include_str!(
        "../../../clarp-kernel/tests/fixtures/hidden-coordination-vectors.json"
    ))
    .unwrap();
    let cases = vectors["look_back"].as_array().unwrap();
    for case in cases {
        let mut log = clarp_store_mem::MemEngine::new()
            .open(
                std::path::Path::new("/agents/recipient"),
                clarp_codec::standard_set("zstd").unwrap(),
            )
            .unwrap();
        let tail = case["tail"].as_bool().unwrap();
        let nearest = case["nearest"].as_str().unwrap();
        let order = if tail {
            nearest.to_owned()
        } else {
            nearest.chars().rev().collect()
        };
        let mut items = Vec::new();
        for (number, symbol) in (1..).zip(order.chars()) {
            let turn = TurnId(number);
            let accepted = AgentEvent::Turn {
                turn,
                change: TurnEvent::Accepted {
                    turn,
                    message_seq: 0,
                    origin: Origin::Agent {
                        agent_id: "agent-2".into(),
                    },
                    admission: Admission::Queue,
                    at_ms: 0,
                    coordination: Some("agent-2".into()),
                    user_word: Some(false),
                },
            };
            items.push(
                NewItem::new(kind::AGENT_EVENT, 0, serde_json::to_vec(&accepted).unwrap())
                    .keyed(coordination_key(number)),
            );
            let id = format!("h-{number}");
            let row = Imported {
                id: id.clone(),
                row: json!({"role": "assistant", "text": if symbol == 'm' { "words" } else { "" }}),
            };
            items.push(
                NewItem::new(kind::IMPORTED, 0, serde_json::to_vec(&row).unwrap())
                    .in_turn(number)
                    .keyed(id),
            );
        }
        if !tail {
            let row = Imported {
                id: "visible".into(),
                row: json!({"role":"user","text":"visible"}),
            };
            items.push(
                NewItem::new(kind::IMPORTED, 0, serde_json::to_vec(&row).unwrap())
                    .keyed("visible"),
            );
        }
        log.append(&items).unwrap();
        let entries: Vec<_> = one(log.as_ref(), "visible").unwrap().into_iter().collect();
        let (before, after) = gaps(
            log.as_ref(),
            &entries,
            &[],
            Span::default(),
            Which::WithoutCoordination,
            tail,
            tail,
        )
        .unwrap();
        let run = if tail {
            after.as_ref()
        } else {
            before.get("visible")
        }
        .unwrap();
        assert_eq!(json!(run.messages), case["answer"]["messages"], "{case}");
        assert_eq!(json!(run.exchanges), case["answer"]["exchanges"], "{case}");
        assert_eq!(json!(run.capped), case["answer"]["capped"], "{case}");
    }
    assert_eq!(cases.len(), 2);
}

#[test]
fn a_reader_is_told_its_conversation_ended_above_the_head_and_at_or_below_where_it_begins() {
    let page = Page {
        head_revision: 9 * REVISION_STEP,
        begins_after: 4 * REVISION_STEP,
        ..Page::default()
    };
    assert!(page.ended_for(9 * REVISION_STEP + 1), "above the head");
    assert!(!page.ended_for(9 * REVISION_STEP), "at the head");
    assert!(
        !page.ended_for(4 * REVISION_STEP + 1),
        "just after the floor"
    );
    assert!(page.ended_for(4 * REVISION_STEP), "at the floor");
    assert!(page.ended_for(REVISION_STEP), "below the floor");
    // An agent that was never started again: only above the head.
    let page = Page {
        head_revision: 3 * REVISION_STEP,
        ..Page::default()
    };
    assert!(!page.ended_for(1));
    assert!(!page.ended_for(3 * REVISION_STEP));
    assert!(page.ended_for(3 * REVISION_STEP + 1));
}
