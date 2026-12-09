#![allow(clippy::unwrap_used, clippy::expect_used)]

use super::*;

#[test]
fn a_retry_wait_an_older_host_wrote_gives_the_message_anew() {
    let older: Wait = serde_json::from_str(r#"{"for":"retry","until_ms":5}"#).unwrap();
    assert_eq!(
        older,
        Wait::Retry {
            until_ms: 5,
            resume: false
        }
    );
    // Written as before where nothing is new, so an older Host reads it as it was.
    assert_eq!(
        serde_json::to_string(&older).unwrap(),
        r#"{"for":"retry","until_ms":5}"#
    );
    let goes_on = Wait::Retry {
        until_ms: 5,
        resume: true,
    };
    let written = serde_json::to_string(&goes_on).unwrap();
    assert_eq!(written, r#"{"for":"retry","until_ms":5,"resume":true}"#);
    assert_eq!(serde_json::from_str::<Wait>(&written).unwrap(), goes_on);
}

#[test]
fn a_wait_for_the_network_is_kept_and_an_attempt_after_it_came_back_is_counted() {
    let wait = Wait::Network {
        until_ms: 901_300,
        resume: true,
    };
    let written = serde_json::to_string(&wait).unwrap();
    assert_eq!(
        written,
        r#"{"for":"retry","until_ms":901300,"resume":true,"network":true}"#
    );
    assert_eq!(serde_json::from_str::<Wait>(&written).unwrap(), wait);
    // A build from before the network wait reads it as a retry at the wait's end: it
    // waits until then and tries the turn once more. Its own enum, as it was.
    #[derive(Debug, PartialEq, Deserialize)]
    #[serde(tag = "for", rename_all = "kebab-case")]
    enum OlderWait {
        Retry {
            until_ms: i64,
            #[serde(default)]
            resume: bool,
        },
        Account {
            until_ms: i64,
            #[serde(default)]
            resets_at_ms: Option<i64>,
        },
    }
    assert_eq!(
        serde_json::from_str::<OlderWait>(&written).unwrap(),
        OlderWait::Retry {
            until_ms: 901_300,
            resume: true
        }
    );
    // And the waits it wrote itself are read as they were.
    for (older, now) in [
        (
            r#"{"for":"retry","until_ms":5}"#,
            Wait::Retry {
                until_ms: 5,
                resume: false,
            },
        ),
        (r#"{"for":"account","until_ms":7}"#, Wait::account(7)),
    ] {
        assert_eq!(serde_json::from_str::<Wait>(older).unwrap(), now);
        assert_eq!(serde_json::to_string(&now).unwrap(), older);
    }
    assert_eq!(
        serde_json::from_str::<OlderWait>(r#"{"for":"account","until_ms":7}"#).unwrap(),
        OlderWait::Account {
            until_ms: 7,
            resets_at_ms: None
        }
    );
    assert!(wait.is_for_the_network() && !wait.is_for_an_account());
    assert_eq!((wait.until_ms(), wait.resets_at_ms()), (901_300, None));
    // A retry is written as before where the network was not gone.
    let retried = TurnEvent::Retried {
        at_ms: 5,
        network_back: false,
    };
    assert_eq!(
        serde_json::to_string(&retried).unwrap(),
        r#"{"event":"retried","at_ms":5}"#
    );
    let older: TurnEvent = serde_json::from_str(r#"{"event":"retried","at_ms":5}"#).unwrap();
    assert_eq!(older, retried);

    let (queued, accepted) = accepted();
    let (starting, started) = queued.start(1_100);
    let (running, moved) = starting.running(1_200);
    let (parked, parked_event) = running.park(
        wait,
        crate::failures::CONNECTION.to_owned(),
        "EAI_AGAIN".into(),
        1_300,
    );
    let (next, back) = parked.retry_as(60_000, true);
    assert_eq!((next.offline, next.resuming, next.attempt), (1, true, 2));
    assert_eq!(
        serde_json::to_string(&back).unwrap(),
        r#"{"event":"retried","at_ms":60000,"network_back":true}"#
    );
    // A build from before reads that retry as any other: what it does not know is left.
    #[derive(Debug, PartialEq, Deserialize)]
    #[serde(tag = "event", rename_all = "kebab-case")]
    enum OlderEvent {
        Retried { at_ms: i64 },
    }
    assert_eq!(
        serde_json::from_str::<OlderEvent>(&serde_json::to_string(&back).unwrap()).unwrap(),
        OlderEvent::Retried { at_ms: 60_000 }
    );
    // The count survives a restart: the log says it.
    let replayed = Turn::replay([&accepted, &started, &moved, &parked_event, &back]).unwrap();
    assert_eq!(replayed.as_ref().map(Turn::offline), Some(1));
}

#[test]
fn a_turn_whose_work_had_begun_is_taken_up_and_not_given_its_message_anew() {
    for resume in [true, false] {
        let (queued, _) = accepted();
        let (starting, _) = queued.start(1_100);
        let (running, _) = starting.running(1_200);
        let (parked, _) = running.park(
            Wait::Retry {
                until_ms: 31_300,
                resume,
            },
            crate::failures::TRANSIENT.to_owned(),
            "API Error: 529 Overloaded".into(),
            1_300,
        );
        let (next, _) = parked.retry(31_300);
        assert_eq!((next.resuming, next.recovering), (resume, false));
        assert_eq!(next.attempt, 2);
    }
}

#[test]
fn a_goals_wake_is_filed_as_the_hosts_own_whatever_its_origin() {
    assert_eq!(
        message_automation_kind("automation", "u-task-goal-0123"),
        GOAL_WAKE
    );
    assert_eq!(
        message_automation_kind("user", "u-task-goal-0123"),
        "",
        "a person's message is never a wake, whatever its id"
    );
    assert_eq!(message_automation_kind("automation", "u-1"), "");
    assert!(names_a_goal_wake("task-goal-0123"));
    assert!(names_a_goal_wake("u-task-goal-0123"));
    assert!(!names_a_goal_wake("m2"));
    assert_eq!(message_automation_kind("heartbeat", "u-1"), "heartbeat");
    assert_eq!(
        message_automation_kind("automation", "task-goal-0123"),
        "",
        "a wake's id is the message's"
    );
}

fn accepted() -> (Queued, TurnEvent) {
    Queued::accept(TurnId(7), 41, Origin::User, Admission::Queue, 1_000)
}

#[test]
fn a_final_launch_refusal_keeps_the_delivery_fact_from_earlier_attempts() {
    use crate::failures::{CONNECTION, NOT_STARTED};

    for first_failure in [CONNECTION, NOT_STARTED] {
        let (queued, accepted) = accepted();
        let (starting, started) = queued.start(1_100);
        let (running, moved) = starting.running(1_200);
        let (parked, parked_event) = running.park(
            Wait::Retry {
                until_ms: 2_000,
                resume: false,
            },
            first_failure.to_owned(),
            "first attempt".into(),
            1_300,
        );
        let (retry, retried) = parked.retry(2_000);
        let (ended, end) = retry.settle(
            StartOutcome::Failed {
                reason: "missing tool".into(),
            },
            2_100,
        );
        assert_eq!(ended.never_ran, first_failure == NOT_STARTED);
        assert_eq!(
            Turn::replay(&[accepted, started, moved, parked_event, retried, end]).unwrap(),
            Some(Turn::Settled(ended))
        );
    }
}

#[test]
fn a_turn_waits_between_two_attempts_and_is_the_same_turn_after() {
    let (queued, accepted) = accepted();
    let (starting, started) = queued.start(1_100);
    assert_eq!(starting.attempt, 1);
    let (running, moved) = starting.running(1_200);
    assert_eq!(
        running.moved_at_ms, 1_200,
        "its activity is as old as its start"
    );
    let (running, bound) = running.bind("sess-1".to_string());
    let (running, tool) = running.moved(
        Activity::Tool {
            name: "Bash".to_string(),
        },
        1_250,
    );
    assert_eq!(running.moved_at_ms, 1_250, "and as new as its last move");
    // A Host that starts again rebuilds the same time from the log.
    let replayed = Turn::replay([&accepted, &started, &moved, &bound, &tool]).unwrap();
    assert!(
        matches!(&replayed, Some(Turn::Running(again)) if again.moved_at_ms == 1_250),
        "{replayed:?}"
    );
    // The connection drops: the turn is not over.
    let (parked, dropped) = running.park(
        Wait::Retry {
            until_ms: 2_300,
            resume: false,
        },
        "connection".to_string(),
        "read ECONNRESET".to_string(),
        1_300,
    );
    assert_eq!(
        (parked.attempts, parked.tool_count, parked.since_ms),
        (1, 1, 1_300)
    );
    let waiting = Turn::Parked(parked.clone());
    assert!(waiting.is_live(), "it holds the agent");
    assert!(!waiting.has_process(), "and no tool works for it");
    // The next attempt is the same turn: counted from its first start, on the tool's
    // session, with the tools that ran.
    let (again, retried) = parked.clone().retry(2_300);
    assert_eq!(
        (again.attempt, again.started_at_ms, again.tool_count),
        (2, 1_100, 1)
    );
    assert_eq!(
        again.moved_at_ms, 2_300,
        "a new attempt is a change, never a step back"
    );
    assert_eq!(again.backend_session.as_deref(), Some("sess-1"));
    let (running, moved_again) = again.running(2_400);
    assert_eq!(
        (
            running.attempt,
            running.tool_count,
            running.backend_session.as_deref()
        ),
        (2, 1, Some("sess-1"))
    );
    let (settled, done) = running.settle(RunOutcome::Completed, 2_900);
    assert_eq!(
        (
            settled.started_at_ms,
            settled.ended_at_ms,
            settled.tool_count
        ),
        (Some(1_100), 2_900, 1)
    );
    let history = [
        accepted.clone(),
        started.clone(),
        moved.clone(),
        bound.clone(),
        tool.clone(),
        dropped.clone(),
        retried,
        moved_again,
        done,
    ];
    assert_eq!(
        Turn::replay(&history).unwrap(),
        Some(Turn::Settled(settled))
    );

    // A wait that does not end well ends the turn on the failure it waited on.
    let (gave_up, failed) = parked.clone().give_up(9_000);
    assert_eq!(
        gave_up.outcome,
        Outcome::Failed {
            reason: "read ECONNRESET".to_string(),
            kind: "connection".to_string()
        }
    );
    let waited = [accepted, started, moved, bound, tool, dropped];
    let mut ended = waited.to_vec();
    ended.push(failed);
    assert_eq!(Turn::replay(&ended).unwrap(), Some(Turn::Settled(gave_up)));
    // And a stop ends it at once: there is no tool to wait for.
    let (stopped, by_hand) = parked.stop("user".to_string(), 1_500);
    assert_eq!(
        stopped.outcome,
        Outcome::stopped(crate::control::Control::by("user"))
    );
    let mut halted = waited.to_vec();
    halted.push(by_hand);
    assert_eq!(Turn::replay(&halted).unwrap(), Some(Turn::Settled(stopped)));
    // Nothing completes a turn that waits, and nothing moves it but its next attempt.
    for illegal in [
        TurnEvent::Settled {
            outcome: Outcome::Completed,
            at_ms: 1_400,
        },
        TurnEvent::Moved {
            activity: Activity::Thinking,
            at_ms: 1_400,
        },
        TurnEvent::Started {
            at_ms: 1_400,
            takeover: None,
        },
    ] {
        let mut wrong = waited.to_vec();
        wrong.push(illegal);
        assert!(Turn::replay(&wrong).is_err());
    }
}

#[test]
fn a_failed_turn_keeps_the_kind_it_was_read_as() {
    let (queued, accepted) = accepted();
    let (starting, started) = queued.start(1_100);
    let (running, moved) = starting.running(1_200);
    let (settled, failed) = running.settle(
        RunOutcome::Failed {
            reason: "read ECONNRESET".to_string(),
        },
        1_300,
    );
    // Read when it happened.
    assert_eq!(
        settled.outcome,
        Outcome::Failed {
            reason: "read ECONNRESET".to_string(),
            kind: "connection".to_string()
        }
    );
    // A log says how a turn ended, and is not read again: wordings change, what
    // happened does not.
    let kept = TurnEvent::Settled {
        outcome: Outcome::Failed {
            reason: "read ECONNRESET".to_string(),
            kind: "as it was read then".to_string(),
        },
        at_ms: 1_300,
    };
    let Some(Turn::Settled(replayed)) =
        Turn::replay(&[accepted.clone(), started.clone(), moved.clone(), kept]).unwrap()
    else {
        panic!("the turn has ended");
    };
    assert_eq!(
        replayed.outcome,
        Outcome::Failed {
            reason: "read ECONNRESET".to_string(),
            kind: "as it was read then".to_string()
        }
    );
    // A log from before the kind was kept has none, and reads as it was written.
    let old: TurnEvent = serde_json::from_str(
        r#"{"event":"settled","outcome":{"outcome":"failed","reason":"boom"},"at_ms":1300}"#,
    )
    .unwrap();
    assert_eq!(
        old,
        TurnEvent::Settled {
            outcome: Outcome::Failed {
                reason: "boom".to_string(),
                kind: String::new()
            },
            at_ms: 1_300
        }
    );
    assert_eq!(
        serde_json::to_string(&old).unwrap(),
        r#"{"event":"settled","outcome":{"outcome":"failed","reason":"boom"},"at_ms":1300}"#
    );
    assert_eq!(
        Turn::replay(&[accepted, started, moved, failed]).unwrap(),
        Some(Turn::Settled(settled))
    );
}

/// Drives a whole turn with the typed transitions and returns the end state with its events.
fn a_completed_turn() -> (Settled, Vec<TurnEvent>) {
    let mut events = Vec::new();
    let (queued, e) = accepted();
    events.push(e);
    let (starting, e) = queued.start(1_100);
    events.push(e);
    let (running, e) = starting.running(1_200);
    events.push(e);
    let (running, e) = running.bind("backend-session-1".to_string());
    events.push(e);
    let (running, e) = running.moved(
        Activity::Tool {
            name: "Bash".to_string(),
        },
        1_300,
    );
    events.push(e);
    let (running, e) = running.moved(Activity::Thinking, 1_400);
    events.push(e);
    let (running, e) = running.moved(
        Activity::Tool {
            name: "Read".to_string(),
        },
        1_500,
    );
    events.push(e);
    let (settled, e) = running.settle(RunOutcome::Completed, 1_600);
    events.push(e);
    (settled, events)
}

#[test]
fn replaying_the_events_gives_the_state_the_typed_transitions_reached() {
    let (settled, events) = a_completed_turn();
    assert_eq!(settled.tool_count, 2);
    assert_eq!(settled.started_at_ms, Some(1_100));
    assert_eq!(settled.ended_at_ms, 1_600);
    assert_eq!(Turn::replay(&events).unwrap(), Some(Turn::Settled(settled)));
    // And at every prefix the replay is the state the turn was in then.
    let after_two = Turn::replay(&events[..2]).unwrap().unwrap();
    assert_eq!(after_two.state_name(), "starting");
    assert!(after_two.is_live());
    let after_four = Turn::replay(&events[..4]).unwrap().unwrap();
    assert!(
        matches!(after_four, Turn::Running(ref r) if r.backend_session.as_deref() == Some("backend-session-1"))
    );
    assert_eq!(Turn::replay(&[]).unwrap(), None);
}

#[test]
fn events_survive_the_log() {
    let (_, events) = a_completed_turn();
    let text = serde_json::to_string(&events).unwrap();
    let back: Vec<TurnEvent> = serde_json::from_str(&text).unwrap();
    assert_eq!(back, events);
    assert!(
        text.contains(r#""event":"accepted""#)
            && text.contains(r#""from":"user""#)
            && text.contains(r#""outcome":"completed""#),
        "{text}"
    );
}

#[test]
fn a_retry_is_kept_as_thinking_that_an_older_host_reads() {
    // The activity as a build from before retries were kept has it.
    #[derive(Debug, PartialEq, Deserialize)]
    #[serde(tag = "activity", rename_all = "kebab-case")]
    enum Before {
        Thinking,
        Responding,
        Tool { name: String },
        Waiting,
        Compacting,
    }
    let retry = ProviderRetry {
        attempt: 2,
        of: 10,
        error: "overloaded".to_string(),
        status: Some(529),
    };
    let moved = TurnEvent::Moved {
        activity: Activity::Retrying(retry.clone()),
        at_ms: 5,
    };
    let line = serde_json::to_value(&moved).unwrap();
    assert_eq!(
        line["activity"],
        serde_json::json!({
            "activity": "thinking",
            "retry": {"attempt": 2, "of": 10, "error": "overloaded", "status": 529}
        })
    );
    assert_eq!(
        serde_json::from_value::<TurnEvent>(line.clone()).unwrap(),
        moved
    );
    assert_eq!(
        serde_json::from_value::<Before>(line["activity"].clone()).unwrap(),
        Before::Thinking,
        "an older Host reads the retry as thinking"
    );
    // Every other activity is written as it was before, and what was written then reads.
    for (activity, before) in [
        (Activity::Thinking, Before::Thinking),
        (Activity::Responding, Before::Responding),
        (
            Activity::Tool {
                name: "Bash".to_string(),
            },
            Before::Tool {
                name: "Bash".to_string(),
            },
        ),
        (Activity::Waiting, Before::Waiting),
        (Activity::Compacting, Before::Compacting),
    ] {
        let written = serde_json::to_value(&activity).unwrap();
        assert_eq!(
            serde_json::from_value::<Before>(written.clone()).unwrap(),
            before
        );
        assert_eq!(
            serde_json::from_value::<Activity>(written).unwrap(),
            activity
        );
    }
    assert_eq!(
        serde_json::to_string(&Activity::Thinking).unwrap(),
        r#"{"activity":"thinking"}"#
    );
}

#[test]
fn a_retry_says_why_and_which_try_it_is() {
    let retry = |error: &str, status: Option<u16>, attempt: u32, of: u32| {
        ProviderRetry {
            attempt,
            of,
            error: error.to_string(),
            status,
        }
        .headline()
    };
    assert_eq!(
        retry("overloaded", Some(529), 2, 10),
        "API overloaded, retrying 2/10"
    );
    assert_eq!(
        retry("rate_limit", Some(429), 1, 2),
        "API rate limited, retrying 1/2"
    );
    assert_eq!(
        retry("server_error", Some(500), 3, 10),
        "An API error, retrying 3/10"
    );
    assert_eq!(
        retry("unknown", Some(503), 4, 10),
        "API error 503, retrying 4/10"
    );
    assert_eq!(retry("", None, 1, 0), "An API error, retrying (1)");
}

#[test]
fn a_queued_turn_can_be_withdrawn_and_a_failed_start_is_a_failure() {
    let (queued, accepted) = accepted();
    let (settled, withdrawn) = queued.withdraw("peter".to_string(), 1_050);
    assert_eq!(
        settled.started_at_ms, None,
        "a withdrawn turn never started"
    );
    assert_eq!(
        Turn::replay(&[accepted.clone(), withdrawn]).unwrap(),
        Some(Turn::Settled(settled))
    );

    let (queued, _) =
        super::Queued::accept(TurnId(7), 41, Origin::User, Admission::Queue, 1_000);
    let (starting, started) = queued.start(1_100);
    let (settled, failed) = starting.settle(
        StartOutcome::Failed {
            reason: "the tool is not installed".to_string(),
        },
        1_150,
    );
    assert_eq!(
        settled.outcome,
        Outcome::not_started("the tool is not installed".to_string())
    );
    assert_eq!(
        Turn::replay(&[accepted, started, failed]).unwrap(),
        Some(Turn::Settled(settled))
    );
}

#[test]
fn a_log_that_makes_no_sense_is_refused() {
    let (_, accepted) = accepted();
    let started = TurnEvent::Started {
        at_ms: 2,
        takeover: None,
    };
    let thinking = TurnEvent::Moved {
        activity: Activity::Thinking,
        at_ms: 3,
    };
    let completed = TurnEvent::Settled {
        outcome: Outcome::Completed,
        at_ms: 4,
    };
    let withdrawn = TurnEvent::Settled {
        outcome: Outcome::Withdrawn {
            by: "x".to_string(),
        },
        at_ms: 4,
    };
    let illegal: Vec<(&str, Vec<TurnEvent>)> = vec![
        ("a turn does not begin with a start", vec![started.clone()]),
        (
            "a queued turn cannot complete",
            vec![accepted.clone(), completed.clone()],
        ),
        (
            "a queued turn does not move",
            vec![accepted.clone(), thinking.clone()],
        ),
        (
            "a turn that is starting cannot complete",
            vec![accepted.clone(), started.clone(), completed.clone()],
        ),
        (
            "a turn that is starting cannot be withdrawn",
            vec![accepted.clone(), started.clone(), withdrawn.clone()],
        ),
        (
            "a running turn cannot be withdrawn",
            vec![
                accepted.clone(),
                started.clone(),
                thinking.clone(),
                withdrawn,
            ],
        ),
        (
            "a running turn does not start again",
            vec![
                accepted.clone(),
                started.clone(),
                thinking.clone(),
                started.clone(),
            ],
        ),
        (
            "a settled turn does not move",
            vec![
                accepted.clone(),
                started.clone(),
                thinking.clone(),
                completed.clone(),
                thinking.clone(),
            ],
        ),
        (
            "a settled turn does not settle twice",
            vec![
                accepted.clone(),
                started.clone(),
                thinking.clone(),
                completed.clone(),
                completed,
            ],
        ),
        ("a turn is accepted once", vec![accepted.clone(), accepted]),
    ];
    for (why, events) in illegal {
        let refused = Turn::replay(&events);
        assert!(refused.is_err(), "{why}");
    }
}

#[test]
fn the_refusal_names_the_turn_the_state_and_the_event() {
    let (_, accepted) = accepted();
    let error = Turn::replay(&[
        accepted,
        TurnEvent::Settled {
            outcome: Outcome::Completed,
            at_ms: 9,
        },
    ])
    .unwrap_err();
    assert_eq!(
        error,
        IllegalTransition {
            turn: TurnId(7),
            state: "queued",
            event: "settled"
        }
    );
    assert_eq!(
        error.to_string(),
        "turn 7: `settled` cannot follow the state `queued`"
    );
}

#[test]
fn a_wait_for_an_account_keeps_its_reset_and_reads_a_log_from_before_it() {
    let parked = |wait: Wait| TurnEvent::Parked {
        wait,
        kind: "usage_limit".to_string(),
        reason: "out".to_string(),
        at_ms: 5,
    };
    let told = parked(Wait::Account {
        until_ms: 70,
        resets_at_ms: Some(60),
    });
    let written = serde_json::to_string(&told).unwrap();
    assert!(written.contains(r#""resets_at_ms":60"#), "{written}");
    assert_eq!(serde_json::from_str::<TurnEvent>(&written).unwrap(), told);
    // Without a reset it is written as before, and a line from before reads as one
    // without.
    let before = r#"{"event":"parked","wait":{"for":"account","until_ms":70},"kind":"usage_limit","reason":"out","at_ms":5}"#;
    let untold = parked(Wait::account(70));
    assert_eq!(serde_json::to_string(&untold).unwrap(), before);
    assert_eq!(serde_json::from_str::<TurnEvent>(before).unwrap(), untold);
    assert_eq!(Wait::account(70).resets_at_ms(), None);
    assert_eq!(
        Wait::Retry {
            until_ms: 70,
            resume: false
        }
        .resets_at_ms(),
        None
    );
}
