#![allow(clippy::unwrap_used, clippy::expect_used)]

use super::desk::look_at_rings;
use super::*;

#[tokio::test]
async fn ring_timers_report_a_refusal_and_retry_until_the_store_answers() {
    for (name, initial) in [
        ("startup", Duration::ZERO),
        ("expiry", Duration::from_millis(700)),
    ] {
        let place = crate::unkept::at_the_port::place(name);
        let app = place.app().await;
        place.refuse_reads(RINGS);
        let mut delays = Vec::new();
        let tick = look_at_rings(app.clone(), initial, |delay| {
            delays.push(delay);
            if delays
                .iter()
                .filter(|d| **d == Duration::from_secs(1))
                .count()
                == 2
            {
                place.allow_reads();
            }
            assert!(delays.len() <= 3);
            std::future::ready(())
        });
        tick.await;
        let mut expected = Vec::new();
        if !initial.is_zero() {
            expected.push(initial);
        }
        expected.extend([Duration::from_secs(1); 2]);
        assert_eq!(delays, expected);
        assert!(app.calls.books.lock().await.is_some());
        assert_eq!(
            *place.said.lock().unwrap(),
            [
                "clarp-host: the records of the kind ring could not be read: storage failed: read refused here"
            ]
        );
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod said_tests {
use clarp_actor::conversation::Versioned;
use clarp_kernel::conversation::{Entry, Message, Reply, TurnEnd};
use clarp_kernel::turn::Origin;
use serde_json::json;

use super::super::desk::said_in_the_call;

fn trigger(name: &str) -> Origin {
    Origin::Trigger { name: name.into() }
}

fn row(entry: Entry, at: i64) -> Versioned {
    Versioned::of(entry, at as u64, at)
}

fn message(id: &str, origin: Origin, at: i64) -> Versioned {
    row(
        Entry::Message(Message {
            id: id.into(),
            text: id.into(),
            origin,
            ..Message::default()
        }),
        at,
    )
}

fn reply(id: &str, origin: Origin, trace: Option<&str>, at: i64) -> Versioned {
    row(
        Entry::Reply(Reply {
            id: id.into(),
            text: id.into(),
            origin,
            trace_id: trace.map(str::to_owned),
            ..Reply::default()
        }),
        at,
    )
}

/// The row that closed its turn.
fn closing(mut row: Versioned) -> Versioned {
    row.turn = Some(
        serde_json::from_value::<TurnEnd>(json!({
            "id": "t-1", "turn": 1, "closes": row.entry.id(), "status": "completed",
            "ended_at_ms": 0, "tool_count": 0, "note_count": 0,
        }))
        .unwrap(),
    );
    row
}

fn texts(rows: &[Versioned], since: i64) -> Vec<(bool, &str)> {
    said_in_the_call(rows, since)
        .into_iter()
        .map(|(_, by_user, text)| (by_user, text))
        .collect()
}

/// Issues 734 and 735: a call quotes what was said in it. The user's words, and what the
/// agent answered them, also after they joined a turn a goal's wake began; never another
/// agent's message, a goal's wake, or what was answered them before the user joined.
#[test]
fn a_call_quotes_what_was_said_in_it() {
    let opening = format!("{}abc", clarp_kernel::calls::OPENING_TRACE);
    let rows = vec![
        // Before the call began: not quoted.
        message("u-before", Origin::User, 5),
        // The agent rang: its opening line was said.
        message("u-open", trigger("automation"), 10),
        closing(reply("r-open", trigger("automation"), Some(&opening), 11)),
        // The user answered, and was answered.
        message("u-yes", Origin::User, 20),
        closing(reply("r-yes", Origin::User, None, 21)),
        // A goal's wake: what the agent said to it was not said in the call ...
        message("u-task-goal-1", trigger("automation"), 30),
        reply("r-goal", trigger("automation"), Some("task-goal-1"), 31),
        // ... until the user's words joined that turn: spoken from then on, to its end.
        message("u-joined", trigger("oracle"), 32),
        closing(reply(
            "r-joined",
            trigger("automation"),
            Some("task-goal-1"),
            33,
        )),
        // Another agent's message and its answer: no one in the call.
        message(
            "u-peer",
            Origin::Agent {
                agent_id: "a-2".into(),
            },
            40,
        ),
        closing(reply(
            "r-peer",
            Origin::Agent {
                agent_id: "a-2".into(),
            },
            None,
            41,
        )),
        // The conversation fork read the user's words while the agent's own turn worked
        // for another agent: what that turn wrote for the agent was not said in the call.
        message("u-forked", Origin::User, 45),
        {
            let mut for_the_peer = reply(
                "r-for-the-peer",
                Origin::Agent {
                    agent_id: "a-2".into(),
                },
                None,
                46,
            );
            for_the_peer.coordination = Some("a-2".into());
            closing(for_the_peer)
        },
        // A trace that looks like an opening, of another origin: not an opening line.
        closing(reply(
            "r-fake",
            Origin::Agent {
                agent_id: "a-2".into(),
            },
            Some(&opening),
            50,
        )),
    ];
    assert_eq!(
        texts(&rows, 10),
        [
            (false, "r-open"),
            (true, "u-yes"),
            (false, "r-yes"),
            (true, "u-joined"),
            (false, "r-joined"),
            (true, "u-forked"),
        ]
    );
    // Work between a reply's parts is not an answer.
    let mut commentary = reply("r-work", Origin::User, None, 60);
    commentary.commentary = true;
    assert!(
        texts(&[message("u-go", Origin::User, 59), commentary], 0)
            .iter()
            .all(|(by_user, _)| *by_user)
    );
}
}
