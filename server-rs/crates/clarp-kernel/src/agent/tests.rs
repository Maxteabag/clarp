use super::*;
use crate::control::Control;
use crate::steering::Join;
use crate::turn::{
    Activity, Admission, COMPACTION, Origin, Outcome, RunOutcome, Turn, TurnEvent, TurnId, Wait,
};

#[test]
fn a_first_turn_only_counts_as_fresh_without_a_session_before_it() {
    let mut fresh = Driven::new();
    fresh.user(1);
    fresh
        .send(Command::TurnBound {
            turn: TurnId(1),
            backend_session: "the-new-session".to_string(),
        })
        .unwrap();
    assert!(fresh.agent.fresh_first_turn());

    let mut resumed = Driven::new();
    resumed
        .send(Command::TakeUp {
            backend_session: "a-kept-session".to_string(),
        })
        .unwrap();
    resumed.user(1);
    assert!(!resumed.agent.fresh_first_turn());
}

/// An agent with its whole history, driven the way the actor will drive it.
struct Driven {
    agent: Agent,
    history: Vec<AgentEvent>,
    started: Vec<TurnId>,
    now_ms: i64,
}

impl Driven {
    fn new() -> Self {
        Self {
            agent: Agent::new(),
            history: Vec::new(),
            started: Vec::new(),
            now_ms: 1_000,
        }
    }

    fn send(&mut self, command: Command) -> Result<Vec<Effect>, Refusal> {
        self.send_with_transit_hold(command, false)
    }

    fn send_with_transit_hold(
        &mut self,
        command: Command,
        transit_held: bool,
    ) -> Result<Vec<Effect>, Refusal> {
        self.now_ms += 10;
        let decision =
            self.agent
                .decide_with_transit_hold(command, self.now_ms, transit_held)?;
        for event in &decision.events {
            self.agent.apply(event).expect("a decided event applies");
        }
        self.history.extend(decision.events);
        for effect in &decision.effects {
            if let Effect::StartTurn { turn, .. } = effect {
                self.started.push(*turn);
            }
        }
        // The state is always what a restart would rebuild.
        assert_eq!(
            Agent::replay(&self.history).expect("the history replays"),
            self.agent
        );
        // One turn at a time.
        assert!(self.agent.live().is_none_or(Turn::is_live));
        Ok(decision.effects)
    }

    /// A message that waits its turn.
    fn user(&mut self, message_seq: u64) -> Vec<Effect> {
        self.send(Command::Accept {
            message_seq,
            origin: Origin::User,
            admission: Admission::Queue,
            coordination: None,
            user_word: false,
        })
        .unwrap()
    }

    /// Work nobody sits waiting for.
    fn background(&mut self, message_seq: u64) -> Vec<Effect> {
        self.send(Command::Accept {
            message_seq,
            origin: Origin::Trigger {
                name: "schedule".to_string(),
            },
            admission: Admission::Background,
            coordination: None,
            user_word: false,
        })
        .unwrap()
    }

    /// A message the user wants answered now.
    fn direct(&mut self, message_seq: u64) -> Vec<Effect> {
        self.send(Command::Accept {
            message_seq,
            origin: Origin::User,
            admission: Admission::Direct,
            coordination: None,
            user_word: false,
        })
        .unwrap()
    }

    fn finish(&mut self, turn: u64) -> Vec<Effect> {
        self.send(Command::TurnEnded {
            turn: TurnId(turn),
            outcome: RunOutcome::Completed,
        })
        .unwrap()
    }

    fn waiting(&self) -> Vec<u64> {
        self.agent.waiting().map(|queued| queued.id.0).collect()
    }

    fn live(&self) -> Option<u64> {
        self.agent.live().map(|turn| turn.id().0)
    }
}

#[test]
fn guidance_recency_is_the_maximum_committed_start_even_after_replay() {
    let mut a = Driven::new();
    assert_eq!(a.agent.latest_turn_start(), 0);
    for (turn, now, expected) in [(1, 50, 60), (2, 10, 60), (3, 80, 90)] {
        a.now_ms = now;
        a.user(turn);
        assert_eq!(a.agent.latest_turn_start(), expected);
        a.send(Command::TurnStarted { turn: TurnId(turn) }).unwrap();
        a.finish(turn);
        assert_eq!(a.agent.latest_turn_start(), expected);
    }
    let mut replay = Agent::new();
    for event in &a.history {
        replay.apply(event).unwrap();
    }
    assert_eq!(replay.latest_turn_start(), 90);
}

#[test]
fn turn_activity_survives_replay_without_counting_unstarted_work() {
    let mut a = Driven::new();
    a.user(1);
    a.send(Command::TurnStarted { turn: TurnId(1) }).unwrap();
    let began = a.agent.latest_turn_start();
    a.now_ms += 7 * 3_600_000;
    a.send(Command::TurnMoved {
        turn: TurnId(1),
        activity: Activity::Responding,
    })
    .unwrap();
    let worked = a.agent.latest_turn_activity().unwrap();
    assert!(worked > began + 6 * 3_600_000);
    a.user(2);
    a.send(Command::Withdraw {
        turn: TurnId(2),
        by: "user".into(),
    })
    .unwrap();
    assert_eq!(a.agent.latest_turn_activity(), Some(worked));
    let mut replay = Agent::new();
    for event in &a.history {
        replay.apply(event).unwrap();
    }
    assert_eq!(replay.latest_turn_activity(), Some(worked));
}

/// The connection of the live turn's tool drops: the turn waits a moment for its next attempt.
/// The user's compaction owes one outcome once its turn has ended, also when it was taken
/// back before it began, and the agent keeps the last one. No other turn owes one, and the
/// outcome is written once, for that turn only.
#[test]
fn a_compaction_owes_one_outcome_and_the_agent_keeps_the_last() {
    use crate::compaction::{self, LastCompaction};
    let compaction = |message_seq| Command::Accept {
        message_seq,
        origin: Origin::Trigger {
            name: COMPACTION.to_string(),
        },
        admission: Admission::Queue,
        coordination: None,
        user_word: false,
    };
    let said = |turn: u64, before: u64| Command::RecordCompaction {
        turn: TurnId(turn),
        said: LastCompaction {
            decided: compaction::outcome(compaction::COMPACTED, Some(before), None, false, ""),
            backend: "claude".to_string(),
            at: 7,
        },
    };
    let mut a = Driven::new();
    assert_eq!(a.agent.last_compaction(), None);
    // A turn of the user's owes nothing, and nothing is written for it.
    a.user(1);
    a.send(Command::TurnStarted { turn: TurnId(1) }).unwrap();
    a.finish(1);
    assert_eq!(a.agent.compaction_owed(), None);
    assert_eq!(
        a.send(said(1, 5)),
        Err(Refusal::NoCompactionOwed(TurnId(1)))
    );
    // The compaction: nothing owed while it runs, one outcome once it ended.
    a.send(compaction(2)).unwrap();
    assert_eq!(
        a.send(said(2, 5)),
        Err(Refusal::NoCompactionOwed(TurnId(2)))
    );
    a.send(Command::TurnStarted { turn: TurnId(2) }).unwrap();
    a.finish(2);
    assert_eq!(
        a.agent.compaction_owed().map(|owed| owed.id),
        Some(TurnId(2))
    );
    a.send(said(2, 41_250)).unwrap();
    assert_eq!(a.agent.compaction_owed(), None);
    assert_eq!(
        a.send(said(2, 5)),
        Err(Refusal::NoCompactionOwed(TurnId(2)))
    );
    let first = a.agent.last_compaction().cloned();
    assert_eq!(
        first.as_ref().and_then(|last| last.decided.before_tokens),
        Some(41_250)
    );
    // Later turns keep it, and so does a restart (`send` replays the history every time).
    a.user(3);
    a.send(Command::TurnStarted { turn: TurnId(3) }).unwrap();
    a.finish(3);
    assert_eq!(a.agent.last_compaction().cloned(), first);
    // One taken back before it began owes one too; the newest is kept.
    a.user(4);
    a.send(compaction(5)).unwrap();
    a.send(Command::Withdraw {
        turn: TurnId(5),
        by: "user".to_string(),
    })
    .unwrap();
    let owed = a.agent.compaction_owed().cloned().unwrap();
    assert_eq!(
        (owed.id, &owed.outcome),
        (
            TurnId(5),
            &Outcome::Withdrawn {
                by: "user".to_string()
            }
        )
    );
    a.send(said(5, 9)).unwrap();
    assert_eq!(
        a.agent
            .last_compaction()
            .and_then(|last| last.decided.before_tokens),
        Some(9)
    );
    // An outcome nothing owes cannot be in the log.
    let mut fresh = Agent::new();
    let stray = AgentEvent::Compacted {
        turn: TurnId(1),
        said: first.unwrap(),
    };
    assert!(fresh.apply(&stray).is_err());
}

fn dropped(turn: u64) -> Command {
    Command::TurnParked {
        turn: TurnId(turn),
        wait: Wait::Retry {
            until_ms: 5_000,
            resume: false,
        },
        kind: "connection".to_string(),
        reason: "read ECONNRESET".to_string(),
    }
}

#[test]
fn a_turn_that_waits_for_its_next_attempt_holds_the_agent_and_is_tried_again() {
    let mut a = Driven::new();
    a.user(10);
    a.user(11);
    a.send(Command::TurnStarted { turn: TurnId(1) }).unwrap();
    // The tool is gone and the turn is not over: nothing else starts.
    assert_eq!(a.send(dropped(1)).unwrap(), vec![]);
    assert_eq!((a.live(), a.waiting()), (Some(1), vec![2]));
    assert!(matches!(a.agent.live(), Some(Turn::Parked(parked)) if parked.attempts == 1));
    // What the attempt that is over still says is late news.
    assert_eq!(
        a.send(Command::TurnEnded {
            turn: TurnId(1),
            outcome: RunOutcome::Completed
        }),
        Err(Refusal::NotLive(TurnId(1)))
    );
    assert_eq!(
        a.send(Command::TurnMoved {
            turn: TurnId(1),
            activity: Activity::Thinking
        }),
        Err(Refusal::NotLive(TurnId(1)))
    );
    // The wait is over: the same turn, its second attempt.
    assert_eq!(
        a.send(Command::TurnRetried { turn: TurnId(1) }).unwrap(),
        vec![Effect::RetryTurn {
            turn: TurnId(1),
            message_seq: 10,
            attempt: 2
        }]
    );
    assert!(matches!(a.agent.live(), Some(Turn::Starting(starting)) if starting.attempt == 2));
    // A turn is tried again only while it waits.
    assert_eq!(
        a.send(Command::TurnRetried { turn: TurnId(1) }),
        Err(Refusal::NotParked(TurnId(1)))
    );
    a.send(Command::TurnStarted { turn: TurnId(1) }).unwrap();
    // It works this time, and the message that waited runs.
    assert_eq!(
        a.finish(1),
        vec![Effect::StartTurn {
            turn: TurnId(2),
            message_seq: 11
        }]
    );
    assert_eq!(a.agent.last().unwrap().outcome, Outcome::Completed);
}

#[test]
fn only_a_turn_that_waits_for_the_network_has_it_come_back_or_stay_gone() {
    let mut a = Driven::new();
    a.user(10);
    a.user(11);
    // A turn that waits a moment, not for the network: neither is taken.
    a.send(dropped(1)).unwrap();
    assert_eq!(
        a.send(Command::NetworkBack { turn: TurnId(1) }),
        Err(Refusal::NotOffline(TurnId(1)))
    );
    assert_eq!(
        a.send(Command::NetworkGone { turn: TurnId(1) }),
        Err(Refusal::NotOffline(TurnId(1)))
    );
    a.send(Command::TurnRetried { turn: TurnId(1) }).unwrap();
    a.send(Command::TurnStarted { turn: TurnId(1) }).unwrap();
    // One that waits for the network: the network back starts the next attempt, which
    // is counted as one that followed an outage.
    a.send(Command::TurnParked {
        turn: TurnId(1),
        wait: Wait::Network {
            until_ms: 905_000,
            resume: true,
        },
        kind: "connection".to_string(),
        reason: "EAI_AGAIN".to_string(),
    })
    .unwrap();
    assert_eq!(
        a.send(Command::NetworkBack { turn: TurnId(1) }).unwrap(),
        vec![Effect::RetryTurn {
            turn: TurnId(1),
            message_seq: 10,
            attempt: 3
        }]
    );
    assert!(matches!(a.agent.live(), Some(Turn::Starting(starting))
        if starting.offline == 1 && starting.resuming));
}

#[test]
fn a_wait_that_does_not_end_well_ends_the_turn_on_the_failure_it_waited_on() {
    let mut a = Driven::new();
    a.user(10);
    a.user(11);
    a.send(dropped(1)).unwrap();
    assert_eq!(
        a.send(Command::WaitOver { turn: TurnId(1) }).unwrap(),
        vec![Effect::StartTurn {
            turn: TurnId(2),
            message_seq: 11
        }]
    );
    assert_eq!(
        a.agent.last().unwrap().outcome,
        Outcome::Failed {
            reason: "read ECONNRESET".to_string(),
            kind: "connection".to_string()
        }
    );
    // Only a turn that waits can give up.
    assert_eq!(
        a.send(Command::WaitOver { turn: TurnId(2) }),
        Err(Refusal::NotParked(TurnId(2)))
    );
}

#[test]
fn a_stop_ends_a_turn_that_waits_at_once_and_a_direct_message_takes_its_place() {
    // A stop: there is no tool to wait for, and what waits is held.
    let mut a = Driven::new();
    a.user(10);
    a.user(11);
    a.send(dropped(1)).unwrap();
    assert_eq!(
        a.send(Command::Stop {
            by: Control::by("user"),
        })
        .unwrap(),
        vec![]
    );
    assert_eq!(
        a.agent.last().unwrap().outcome,
        Outcome::stopped(Control::by("user"))
    );
    assert_eq!((a.live(), a.waiting()), (None, vec![2]));
    assert!(a.agent.is_paused());
    assert_eq!(a.agent.stopping(), None);

    // A direct message: the turn that waits makes way without a word from a tool.
    let mut a = Driven::new();
    a.user(10);
    a.send(dropped(1)).unwrap();
    assert_eq!(
        a.direct(11),
        vec![Effect::StartTurn {
            turn: TurnId(2),
            message_seq: 11
        }]
    );
    assert_eq!(
        a.agent.last().unwrap().outcome,
        Outcome::stopped(Control::by(preempted_by(TurnId(2))))
    );

    // A tool that is told to stop and then drops its connection was stopped: it is not
    // tried again.
    let mut a = Driven::new();
    a.user(10);
    a.send(Command::Stop {
        by: Control::by("user"),
    })
    .unwrap();
    a.send(dropped(1)).unwrap();
    assert_eq!(
        a.agent.last().unwrap().outcome,
        Outcome::stopped(Control::by("user"))
    );
    assert_eq!(a.live(), None);
}

#[test]
fn a_message_to_a_free_agent_starts_at_once_and_the_next_waits_its_turn() {
    let mut a = Driven::new();
    assert_eq!(
        a.user(10),
        vec![Effect::StartTurn {
            turn: TurnId(1),
            message_seq: 10
        }]
    );
    assert_eq!(
        a.user(11),
        vec![],
        "the agent is busy: the second message waits"
    );
    assert_eq!(a.user(12), vec![]);
    assert_eq!((a.live(), a.waiting()), (Some(1), vec![2, 3]));
    a.send(Command::TurnStarted { turn: TurnId(1) }).unwrap();
    assert_eq!(
        a.finish(1),
        vec![Effect::StartTurn {
            turn: TurnId(2),
            message_seq: 11
        }],
        "oldest first"
    );
    assert_eq!(
        a.finish(2),
        vec![Effect::StartTurn {
            turn: TurnId(3),
            message_seq: 12
        }]
    );
    assert_eq!(a.finish(3), vec![]);
    assert_eq!(
        (a.live(), a.waiting(), a.agent.settled()),
        (None, vec![], 3)
    );
    assert_eq!(
        a.started,
        vec![TurnId(1), TurnId(2), TurnId(3)],
        "each accepted message started exactly once"
    );
}

#[test]
fn a_stop_ends_the_live_turn_holds_the_mailbox_and_forgets_nothing() {
    let mut a = Driven::new();
    a.user(10);
    a.send(Command::TurnStarted { turn: TurnId(1) }).unwrap();
    a.user(11);
    a.user(12);
    assert_eq!(
        a.send(Command::Stop {
            by: Control::by("alice"),
        })
        .unwrap(),
        vec![Effect::StopTurn { turn: TurnId(1) }]
    );
    assert!(a.agent.is_paused());
    assert_eq!(
        a.live(),
        Some(1),
        "the turn is live until its process is gone"
    );
    // The process goes; whatever it reports, it went because it was told to.
    assert_eq!(a.finish(1), vec![], "the mailbox is held: nothing starts");
    assert!(
        matches!(a.history.last(), Some(AgentEvent::Turn { change: TurnEvent::Settled { outcome: Outcome::Stopped { by, .. }, .. }, .. }) if by == "alice")
    );
    assert_eq!((a.live(), a.waiting()), (None, vec![2, 3]));
    // Background work that comes now is held with the rest.
    assert_eq!(a.background(13), vec![]);
    assert!(a.agent.is_paused());
    assert!(a.agent.holds(TurnId(2)) && a.agent.holds(TurnId(4)));
    // A resume lets them run, the oldest first.
    assert_eq!(
        a.send(Command::Resume {
            by: "alice".to_string()
        })
        .unwrap(),
        vec![Effect::StartTurn {
            turn: TurnId(2),
            message_seq: 11
        }]
    );
    assert!(!a.agent.is_paused());
    assert_eq!(
        a.finish(2),
        vec![Effect::StartTurn {
            turn: TurnId(3),
            message_seq: 12
        }]
    );
    assert_eq!(
        a.finish(3),
        vec![Effect::StartTurn {
            turn: TurnId(4),
            message_seq: 13
        }]
    );
    a.finish(4);
    assert_eq!(
        a.started,
        vec![TurnId(1), TurnId(2), TurnId(3), TurnId(4)],
        "nothing was left behind by the stop"
    );
}

#[test]
fn the_interruption_clock_comes_from_the_first_failure_even_without_a_poll() {
    let mut a = Driven::new();
    let failure = |turn| Command::TurnEnded {
        turn: TurnId(turn),
        outcome: RunOutcome::Failed {
            reason: "fixture failure".into(),
        },
    };

    a.user(10);
    a.send(failure(1)).unwrap();
    let first = a.now_ms;
    a.user(11);
    a.send(failure(2)).unwrap();
    assert_eq!(a.agent.interrupted_since_ms(), Some(first));

    a.user(12);
    a.finish(3);
    assert_eq!(a.agent.interrupted_since_ms(), None);
    a.user(13);
    a.send(failure(4)).unwrap();
    let after_completion = a.now_ms;
    assert_eq!(a.agent.interrupted_since_ms(), Some(after_completion));

    a.user(14);
    a.send(Command::TurnMoved {
        turn: TurnId(5),
        activity: Activity::Waiting,
    })
    .unwrap();
    assert_eq!(a.agent.interrupted_since_ms(), None);
    a.send(failure(5)).unwrap();
    assert_eq!(a.agent.interrupted_since_ms(), Some(a.now_ms));
}

#[test]
fn an_oracle_send_passes_the_stop_and_releases_users_first_in_queue_order() {
    let mut a = Driven::new();
    a.user(10);
    a.background(11);
    a.user(12);
    a.user(13);
    a.send(Command::Stop {
        by: Control::by("user"),
    })
    .unwrap();
    assert!(a.finish(1).is_empty());
    assert_eq!(a.waiting(), vec![3, 4, 2]);
    assert!(a.agent.is_paused());

    a.send(Command::Accept {
        message_seq: 14,
        origin: Origin::Trigger {
            name: "oracle".into(),
        },
        admission: Admission::Queue,
        coordination: None,
        user_word: false,
    })
    .unwrap();
    assert_eq!(a.live(), Some(5));
    assert!(!a.agent.is_paused());
    for turn in [5, 3, 4, 2] {
        a.finish(turn);
    }
    assert_eq!(a.started, [1, 5, 3, 4, 2].map(TurnId));
}

#[test]
fn a_fresh_send_to_a_busy_stopped_agent_waits_behind_older_user_messages() {
    let oracle = Origin::Trigger {
        name: "oracle".into(),
    };
    for origin in [Origin::User, oracle] {
        let mut a = Driven::new();
        a.user(10);
        a.background(11);
        a.user(12);
        a.user(13);
        a.send(Command::Stop {
            by: Control::by("user"),
        })
        .unwrap();
        assert_eq!(a.live(), Some(1));
        assert!(a.agent.is_paused());
        assert_eq!(a.waiting(), vec![3, 4, 2]);

        let effects = a
            .send(Command::Accept {
                message_seq: 14,
                origin,
                admission: Admission::Queue,
                coordination: None,
                user_word: false,
            })
            .unwrap();
        assert!(effects.is_empty(), "the stopped process has not exited");
        assert!(!a.agent.is_paused());
        assert_eq!(a.waiting(), vec![3, 4, 5, 2]);
        for turn in [1, 3, 4, 5, 2] {
            a.finish(turn);
        }
        assert_eq!(a.started, [1, 3, 4, 5, 2].map(TurnId));
    }
}

#[test]
fn issue_719_stop_releases_unread_user_sends_ahead_of_a_new_send() {
    let mut a = Driven::new();
    a.user(10);
    for (turn, seq) in [(2, 11), (3, 12)] {
        a.user(seq);
        a.send(Command::Join {
            turn: TurnId(turn),
            join: Join {
                into: TurnId(1),
                uuid: format!("unread-{turn}"),
                recovery: None,
                together: false,
            },
        })
        .unwrap();
    }
    a.send(Command::StopAndStartWaiting {
        by: Control::by("user"),
    })
    .unwrap();
    a.finish(1);
    assert_eq!(
        a.live(),
        Some(2),
        "the oldest unread send starts after Stop"
    );
    a.user(13);
    assert_eq!(a.waiting(), vec![3, 4]);
    assert_eq!(
        a.send(Command::Join {
            turn: TurnId(4),
            join: Join {
                into: TurnId(2),
                uuid: "newer".into(),
                recovery: None,
                together: false,
            },
        }),
        Err(Refusal::NotWaiting(TurnId(4))),
        "the new send cannot steer past the second released send"
    );
    for turn in [2, 3, 4] {
        a.finish(turn);
    }
    assert_eq!(a.started, [1, 2, 3, 4].map(TurnId));
    assert!(a.waiting().is_empty());
}

/// Issue 839: a newer message of the user's never steers into the live turn ahead of their
/// older ones that still wait. Those go in first, in the order they were said.
#[test]
fn a_newer_message_steers_in_only_after_the_older_ones_that_wait() {
    let mut a = Driven::new();
    a.user(10);
    a.send(Command::TurnStarted { turn: TurnId(1) }).unwrap();
    for seq in [11, 12, 13, 14, 15] {
        a.user(seq);
    }
    assert_eq!(
        a.agent.older_words_waiting(TurnId(6)),
        [2, 3, 4, 5].map(TurnId)
    );
    let join = |turn: u64| Command::Join {
        turn: TurnId(turn),
        join: Join {
            into: TurnId(1),
            uuid: format!("steer-{turn}"),
            recovery: None,
            together: false,
        },
    };
    assert_eq!(a.send(join(6)), Err(Refusal::NotWaiting(TurnId(6))));
    assert_eq!(a.send(join(3)), Err(Refusal::NotWaiting(TurnId(3))));
    for turn in [2, 3, 4, 5, 6] {
        a.send(join(turn)).unwrap();
    }
    for turn in [2, 3, 4, 5, 6] {
        a.send(Command::JoinRead { turn: TurnId(turn) }).unwrap();
    }
    assert!(a.waiting().is_empty());
    // Another agent's message that waits is not the user's: it does not hold the user back.
    let mut a = Driven::new();
    a.user(10);
    a.send(Command::TurnStarted { turn: TurnId(1) }).unwrap();
    a.send(Command::Accept {
        message_seq: 11,
        origin: Origin::Agent {
            agent_id: "a-peer".into(),
        },
        admission: Admission::Later,
        coordination: None,
        user_word: false,
    })
    .unwrap();
    a.user(12);
    a.send(join(3)).unwrap();
}

/// Issue 747: the user's Stop lets their waiting messages run and holds the rest. When the
/// last of those messages starts, the hold is still there: it ends with the user's next
/// fresh message, so the queue a Stop leaves is the same whenever it is read.
#[test]
fn issue_747_the_messages_a_stop_lets_through_do_not_end_its_hold() {
    let mut a = Driven::new();
    a.user(10);
    a.user(11);
    a.user(12);
    a.send(Command::StopAndStartWaiting {
        by: Control::by("user"),
    })
    .unwrap();
    assert!(a.agent.is_paused());
    a.finish(1);
    assert_eq!((a.live(), a.waiting()), (Some(2), vec![3]));
    assert!(a.agent.is_paused());
    a.finish(2);
    assert_eq!((a.live(), a.waiting()), (Some(3), vec![]));
    assert!(a.agent.is_paused(), "the last one let through started");
    a.finish(3);
    assert!(a.agent.is_paused() && a.live().is_none());
    assert!(
        !a.history
            .iter()
            .any(|event| matches!(event, AgentEvent::Resumed { .. }))
    );
    // What comes now that is not the user's word waits for them.
    assert!(a.background(13).is_empty());
    assert_eq!(a.waiting(), vec![4]);
    // The user's next message ends the hold, runs first, and the held work follows it.
    a.user(14);
    assert!(!a.agent.is_paused());
    assert_eq!(a.live(), Some(5));
    a.finish(5);
    assert_eq!(a.live(), Some(4));
    assert_eq!(a.started, [1, 2, 3, 5, 4].map(TurnId));
    assert_eq!(Agent::replay(&a.history).unwrap(), a.agent);
}

#[test]
fn a_fresh_follow_up_is_admitted_unpaused_and_an_old_read_repair_does_not_resume() {
    let mut a = Driven::new();
    a.user(10);
    a.user(11);
    a.send(Command::Join {
        turn: TurnId(2),
        join: Join {
            into: TurnId(1),
            uuid: "pre-stop".into(),
            recovery: None,
            together: false,
        },
    })
    .unwrap();
    a.send(Command::Stop {
        by: Control::by("user"),
    })
    .unwrap();
    a.send(Command::JoinRead { turn: TurnId(2) }).unwrap();
    assert!(a.waiting().is_empty());
    assert!(
        a.agent.is_paused(),
        "recovering the old read did not resume the queue"
    );
    a.finish(1);
    a.agent = Agent::replay(&a.history).unwrap();
    assert!(a.agent.is_paused());
    a.user(12);
    assert!(
        !a.agent.is_paused(),
        "the fresh user message also ends an empty hold"
    );

    a.user(13);
    a.user(14);
    a.send(Command::Stop {
        by: Control::by("user"),
    })
    .unwrap();
    a.finish(3);
    a.send(Command::SendNow {
        turn: TurnId(4),
        by: "user".into(),
    })
    .unwrap();
    assert!(
        a.agent.is_paused(),
        "Send Now does not release the other held message"
    );
    a.send(Command::Accept {
        message_seq: 15,
        origin: Origin::Trigger {
            name: "oracle".into(),
        },
        admission: Admission::Queue,
        coordination: None,
        user_word: false,
    })
    .unwrap();
    assert!(
        !a.agent.is_paused(),
        "a fresh send ends the busy agent's pause on admission"
    );
    assert_eq!(a.waiting(), vec![5, 6]);
    let join = |turn: u64, uuid: &str| Command::Join {
        turn: TurnId(turn),
        join: Join {
            into: TurnId(4),
            uuid: uuid.into(),
            recovery: None,
            together: false,
        },
    };
    // The user's older message, no longer held, goes in first (issue 839).
    assert_eq!(
        a.send(join(6, "post-stop")),
        Err(Refusal::NotWaiting(TurnId(6)))
    );
    a.send(join(5, "released")).unwrap();
    a.send(Command::JoinRead { turn: TurnId(5) }).unwrap();
    a.send(join(6, "post-stop")).unwrap();
    a.send(Command::JoinRead { turn: TurnId(6) }).unwrap();
    assert!(!a.agent.is_paused());
    assert!(a.waiting().is_empty());
    assert_eq!(a.live(), Some(4));
}

#[test]
fn what_is_said_after_a_stop_runs_and_what_was_held_stays_held() {
    let mut a = Driven::new();
    a.user(10);
    a.user(11);
    a.send(Command::Stop {
        by: Control::by("alice"),
    })
    .unwrap();
    assert_eq!(a.finish(1), vec![], "held");
    let revision = a.agent.queue_revision();
    // The agent is free and someone speaks: that is its next turn, hold or no hold.
    assert_eq!(
        a.user(12),
        vec![Effect::StartTurn {
            turn: TurnId(3),
            message_seq: 12
        }]
    );
    assert!(a.agent.is_paused(), "the hold stays as it was");
    assert_eq!(
        a.agent.queue_revision(),
        revision,
        "a message that starts at once never waited"
    );
    // While that turn runs, another message comes: it waits behind the turn, not the hold.
    assert_eq!(a.user(13), vec![]);
    assert!(a.agent.holds(TurnId(2)) && !a.agent.holds(TurnId(4)));
    assert_eq!(
        a.finish(3),
        vec![Effect::StartTurn {
            turn: TurnId(4),
            message_seq: 13
        }],
        "it runs past what the hold holds"
    );
    // A second stop holds everything that waits, also what the first one let through.
    a.user(14);
    assert!(!a.agent.holds(TurnId(5)));
    a.send(Command::Stop {
        by: Control::by("alice"),
    })
    .unwrap();
    assert!(a.agent.holds(TurnId(5)));
    assert_eq!(a.finish(4), vec![], "held with the rest");
    assert_eq!(a.waiting(), vec![2, 5]);
    assert_eq!(
        a.send(Command::Resume {
            by: "alice".to_string()
        })
        .unwrap(),
        vec![Effect::StartTurn {
            turn: TurnId(2),
            message_seq: 11
        }],
        "a resume runs them oldest first"
    );
}

#[test]
fn the_words_of_a_waiting_message_are_written_anew_and_it_keeps_its_place() {
    let mut a = Driven::new();
    a.user(10);
    a.user(11);
    a.user(12);
    let revision = a.agent.queue_revision();
    let anew = |turn: u64, message_seq: u64| Command::Reword {
        turn: TurnId(turn),
        message_seq,
    };
    assert_eq!(a.send(anew(2, 20)).unwrap(), vec![]);
    assert_eq!(a.waiting(), vec![2, 3], "it keeps its place");
    assert_eq!(a.agent.queue_revision(), revision + 1);
    // What runs, what has run and what never was has no words to change.
    for turn in [1, 9] {
        assert_eq!(
            a.send(anew(turn, 21)),
            Err(Refusal::NotWaiting(TurnId(turn)))
        );
    }
    // Its turn answers the words as they are now.
    assert_eq!(
        a.finish(1),
        vec![Effect::StartTurn {
            turn: TurnId(2),
            message_seq: 20
        }]
    );
    assert_eq!(a.send(anew(2, 22)), Err(Refusal::NotWaiting(TurnId(2))));
    // Written anew twice, the last words stand; and so they do while a hold holds them.
    a.send(stop()).unwrap();
    a.finish(2);
    a.send(anew(3, 23)).unwrap();
    a.send(anew(3, 24)).unwrap();
    assert!(a.agent.is_paused() && a.agent.holds(TurnId(3)));
    assert_eq!(
        a.send(by_hand(3)).unwrap(),
        vec![Effect::StartTurn {
            turn: TurnId(3),
            message_seq: 24
        }]
    );
}

fn by_hand(turn: u64) -> Command {
    Command::SendNow {
        turn: TurnId(turn),
        by: "alice".to_string(),
    }
}

fn stop() -> Command {
    Command::Stop {
        by: Control::by("alice"),
    }
}

fn take_over(turn: u64) -> Command {
    Command::TakeOver {
        turn: TurnId(turn),
        by: "user".to_string(),
    }
}

#[test]
fn the_owners_waiting_message_takes_over_the_live_turn_and_runs_next_once() {
    let mut a = Driven::new();
    a.user(10);
    a.send(Command::TurnStarted { turn: TurnId(1) }).unwrap();
    a.user(11);
    a.user(12);
    let revision = a.agent.queue_revision();
    assert_eq!(
        a.send(take_over(3)).unwrap(),
        vec![Effect::StopTurn { turn: TurnId(1) }],
        "the live turn is told to make way"
    );
    assert!(!a.agent.is_paused(), "a take-over holds nothing");
    assert_eq!(a.waiting(), vec![3, 2], "ahead of what waits");
    assert!(a.agent.queue_revision() > revision);
    // The old process goes: the turn ended as stopped for the newer message, and the
    // message that took it over runs at once.
    assert_eq!(
        a.finish(1),
        vec![Effect::StartTurn {
            turn: TurnId(3),
            message_seq: 12
        }]
    );
    assert!(a.history.iter().any(|event| matches!(
        event,
        AgentEvent::Turn { turn: TurnId(1), change: TurnEvent::Settled { outcome: Outcome::Stopped { by, .. }, .. } }
            if *by == preempted_by(TurnId(3))
    )));
    assert!(!a.agent.is_paused());
    assert_eq!(a.agent.taking_over, None);
    // What else waited goes on by itself, in its order.
    assert_eq!(
        a.finish(3),
        vec![Effect::StartTurn {
            turn: TurnId(2),
            message_seq: 11
        }]
    );
    a.finish(2);
    assert_eq!(
        a.started,
        vec![TurnId(1), TurnId(3), TurnId(2)],
        "every message ran exactly once"
    );
}

#[test]
fn a_message_that_took_over_runs_ahead_of_what_the_cut_turn_gives_back() {
    let mut a = two_gathered();
    a.user(14);
    assert_eq!(
        a.send(take_over(5)).unwrap(),
        vec![Effect::StopTurn { turn: TurnId(2) }]
    );
    a.send(Command::TurnEnded {
        turn: TurnId(2),
        outcome: RunOutcome::Interrupted {
            reason: "stopped".into(),
        },
    })
    .unwrap();
    assert_eq!(a.live(), Some(5), "the message that took over runs first");
    assert_eq!(
        a.waiting(),
        vec![3, 4],
        "what the cut turn had not begun waits behind it"
    );
    assert!(!a.agent.is_paused());
    // A build that knows only a send by hand replays the same history the same way: the
    // message is sent by hand again in the step that starts it.
    let sent = a
        .history
        .iter()
        .filter(|event| {
            matches!(
                event,
                AgentEvent::SentNow {
                    turn: TurnId(5),
                    ..
                }
            )
        })
        .count();
    assert_eq!(sent, 2);
}

#[test]
fn only_the_owners_message_that_still_waits_takes_over() {
    let mut a = Driven::new();
    a.user(10);
    a.send(Command::TurnStarted { turn: TurnId(1) }).unwrap();
    a.background(11);
    a.user(12);
    assert_eq!(a.send(take_over(9)), Err(Refusal::NotWaiting(TurnId(9))));
    assert_eq!(
        a.send(take_over(1)),
        Err(Refusal::NotWaiting(TurnId(1))),
        "it runs"
    );
    assert_eq!(
        a.send(take_over(2)),
        Err(Refusal::NotTheOwners(TurnId(2))),
        "a schedule's message does not cut a turn"
    );
    // One offered to the live turn's input is on its way into it.
    a.send(Command::Join {
        turn: TurnId(3),
        join: Join {
            into: TurnId(1),
            uuid: "steered-3".into(),
            recovery: None,
            together: false,
        },
    })
    .unwrap();
    assert_eq!(a.send(take_over(3)), Err(Refusal::NotWaiting(TurnId(3))));
    assert!(a.agent.stopping.is_none(), "nothing was cut");
}

#[test]
fn a_stop_after_a_take_over_holds_the_message_and_with_nothing_running_none_is_taken_over() {
    let mut a = Driven::new();
    a.user(10);
    a.send(Command::TurnStarted { turn: TurnId(1) }).unwrap();
    a.user(11);
    a.send(take_over(2)).unwrap();
    // The user's Stop comes after it: the message is held with the rest.
    a.send(stop()).unwrap();
    assert_eq!(a.finish(1), vec![], "held");
    assert!(a.agent.is_paused() && a.agent.holds(TurnId(2)));
    // Nothing runs now: there is nothing to take over, and nothing changes.
    assert_eq!(a.send(take_over(2)), Err(Refusal::NoTurn));
    assert!(a.agent.is_paused() && a.agent.holds(TurnId(2)));
}

/// A turn of the user's with three of the user's messages waiting behind it.
fn three_behind() -> Driven {
    let mut a = Driven::new();
    a.user(10);
    a.send(Command::TurnStarted { turn: TurnId(1) }).unwrap();
    for seq in [11, 12, 13] {
        a.user(seq);
    }
    a
}

#[test]
fn a_turn_sent_by_hand_past_a_hold_reads_in_only_its_own_message() {
    let mut a = three_behind();
    a.send(stop()).unwrap();
    assert_eq!(a.finish(1), vec![], "held");
    assert_eq!(
        a.send(by_hand(2)).unwrap(),
        vec![Effect::StartTurn {
            turn: TurnId(2),
            message_seq: 11
        }]
    );
    assert!(
        a.agent.waiting_together().is_empty(),
        "nothing the hold keeps"
    );
    assert_eq!(a.waiting(), vec![3, 4]);
    assert!(a.agent.holds(TurnId(3)) && a.agent.holds(TurnId(4)));
}

#[test]
fn a_take_over_after_a_stop_reads_in_only_its_own_message() {
    let mut a = three_behind();
    a.send(stop()).unwrap();
    a.send(take_over(2)).unwrap();
    assert_eq!(
        a.finish(1),
        vec![Effect::StartTurn {
            turn: TurnId(2),
            message_seq: 11
        }]
    );
    assert!(
        a.agent.waiting_together().is_empty(),
        "nothing the hold keeps"
    );
    assert_eq!(a.waiting(), vec![3, 4]);
    assert!(a.agent.holds(TurnId(3)) && a.agent.holds(TurnId(4)));
}

/// The user's Stop lets the user's waiting messages run (issue 747): they are not held,
/// so the first that starts reads the others in with it, as without a Stop, and the pause
/// stays for what comes after them (issue 875: the run that showed three messages in one
/// turn after a Stop).
#[test]
fn the_users_stop_lets_its_waiting_messages_run_read_together() {
    let mut a = three_behind();
    a.send(Command::StopAndStartWaiting {
        by: Control::by("user"),
    })
    .unwrap();
    assert_eq!(
        a.finish(1),
        vec![Effect::StartTurn {
            turn: TurnId(2),
            message_seq: 11
        }]
    );
    assert_eq!(a.agent.waiting_together(), vec![TurnId(3), TurnId(4)]);
    assert!(a.agent.is_paused());
}

#[test]
fn without_a_hold_a_turn_reads_in_the_users_messages_behind_it_as_before() {
    let mut a = three_behind();
    a.finish(1);
    assert_eq!(a.live(), Some(2));
    assert_eq!(a.agent.waiting_together(), vec![TurnId(3), TurnId(4)]);
}

#[test]
fn a_waiting_message_is_sent_by_hand_past_a_hold_and_the_hold_stays_after_the_last() {
    let mut a = Driven::new();
    a.user(10);
    a.user(11);
    a.user(12);
    // A turn runs: nothing that waits is sent past it.
    assert_eq!(a.send(by_hand(3)), Err(Refusal::AtWork));
    a.send(stop()).unwrap();
    assert_eq!(a.finish(1), vec![], "held");
    assert_eq!(a.waiting(), vec![2, 3]);
    let revision = a.agent.queue_revision();
    // The user sends the later of the two by hand: it runs now, and the other stays held.
    assert_eq!(
        a.send(by_hand(3)).unwrap(),
        vec![Effect::StartTurn {
            turn: TurnId(3),
            message_seq: 12
        }]
    );
    assert!(a.agent.is_paused() && a.agent.holds(TurnId(2)));
    assert!(a.agent.live_from_queue());
    assert_eq!(
        a.agent.queue_revision(),
        revision + 2,
        "it was taken out of its place, and it left the queue"
    );
    // What does not wait is not sent, and nothing is while a turn runs.
    assert_eq!(a.send(by_hand(3)), Err(Refusal::NotWaiting(TurnId(3))));
    assert_eq!(a.send(by_hand(9)), Err(Refusal::NotWaiting(TurnId(9))));
    assert_eq!(a.send(by_hand(2)), Err(Refusal::AtWork));
    assert_eq!(
        a.agent.queue_revision(),
        revision + 2,
        "what was refused changed nothing"
    );
    assert_eq!(a.finish(3), vec![], "the hold holds what is left");
    // The last one is sent by hand: nothing waits any more, and the hold stays all the
    // same. A Send Now runs one message past it and ends nothing.
    assert_eq!(
        a.send(by_hand(2)).unwrap(),
        vec![Effect::StartTurn {
            turn: TurnId(2),
            message_seq: 11
        }]
    );
    assert!(a.agent.is_paused() && a.waiting().is_empty());
    assert_eq!(
        a.agent.queue_revision(),
        revision + 4,
        "taken out of its place, and it left"
    );
    assert!(
        !a.history
            .iter()
            .any(|event| matches!(event, AgentEvent::Resumed { .. }))
    );
    a.finish(2);
    // Background work that comes now waits for the user: the hold still holds it.
    assert_eq!(a.background(13), vec![]);
    assert_eq!(a.waiting(), vec![4]);
    assert_eq!(a.started, vec![TurnId(1), TurnId(3), TurnId(2)]);
    assert_eq!(Agent::replay(&a.history).unwrap(), a.agent);
}

#[test]
fn a_hold_ends_when_the_last_thing_it_held_is_taken_back() {
    let mut a = Driven::new();
    a.user(10);
    a.user(11);
    a.user(12);
    a.send(stop()).unwrap();
    a.finish(1);
    let take_back = |turn: u64| Command::Withdraw {
        turn: TurnId(turn),
        by: "alice".to_string(),
    };
    a.send(take_back(2)).unwrap();
    assert!(a.agent.is_paused(), "one still waits");
    let revision = a.agent.queue_revision();
    a.send(take_back(3)).unwrap();
    assert!(!a.agent.is_paused());
    assert_eq!(
        a.agent.queue_revision(),
        revision + 2,
        "taken back, and the hold ended"
    );
    assert!(matches!(a.history.last(), Some(AgentEvent::Resumed { by, .. }) if by == "alice"));
    assert_eq!((a.live(), a.waiting()), (None, vec![]));
    // Taken back where nothing is held, nothing else changes.
    a.user(13);
    a.user(14);
    let revision = a.agent.queue_revision();
    a.send(take_back(5)).unwrap();
    assert_eq!(a.agent.queue_revision(), revision + 1);
    assert!(!a.agent.is_paused());
}

#[test]
fn a_stop_that_holds_nothing_ends_with_the_first_thing_that_goes_through_the_queue() {
    let mut a = Driven::new();
    a.user(10);
    a.send(stop()).unwrap();
    a.finish(1);
    assert!(a.agent.is_paused() && a.waiting().is_empty());
    // What a person says to a free agent never waited: the hold stays.
    a.user(11);
    assert!(a.agent.is_paused());
    a.finish(2);
    assert!(a.agent.is_paused());
    // What is left for later goes through the queue, and past a hold that was placed
    // before it came. Nothing waits behind it: the hold holds nothing, and is over.
    let later = Command::Accept {
        message_seq: 12,
        origin: Origin::User,
        admission: Admission::Later,
        coordination: None,
        user_word: false,
    };
    assert_eq!(
        a.send(later).unwrap(),
        vec![Effect::StartTurn {
            turn: TurnId(3),
            message_seq: 12
        }]
    );
    assert!(!a.agent.is_paused());
    assert!(matches!(a.history.last(), Some(AgentEvent::Resumed { by, .. }) if by == DRAINED));
}

/// Issue 839: the owner's message never waits behind a turn that is not a person's. The
/// Host admits it direct where the kernel says it goes first: the other turn makes way at
/// once and the owner's turn starts; behind the owner's own turn it waits as before.
#[test]
fn the_owners_message_goes_ahead_of_a_turn_that_is_not_a_persons() {
    let from = |origin: Origin, user_word: bool| {
        move |message_seq| Command::Accept {
            message_seq,
            origin: origin.clone(),
            admission: Admission::Later,
            coordination: None,
            user_word,
        }
    };
    let peer = from(
        Origin::Agent {
            agent_id: "a-peer".into(),
        },
        false,
    );
    let mut a = Driven::new();
    a.send(peer(10)).unwrap();
    a.send(Command::TurnStarted { turn: TurnId(1) }).unwrap();
    assert!(a.agent.owner_goes_first(&Origin::User));
    assert!(a.agent.owner_goes_first(&Origin::Trigger {
        name: "oracle".into()
    }));
    // Another agent's message, or the Host's own, still waits its turn.
    assert!(!a.agent.owner_goes_first(&Origin::Agent {
        agent_id: "a-other".into()
    }));
    assert!(!a.agent.owner_goes_first(&Origin::Trigger {
        name: "schedule".into()
    }));
    a.send(peer(11)).unwrap();
    assert_eq!(
        a.direct(12),
        vec![Effect::StopTurn { turn: TurnId(1) }],
        "the other agent's turn is told to make way"
    );
    // Once it is on its way out, a second message of the owner's makes nothing go again.
    assert!(!a.agent.owner_goes_first(&Origin::User));
    // The Host leaves the agent a note to take the cut work up again, behind the owner.
    a.background(13);
    assert_eq!(
        a.finish(1),
        vec![Effect::StartTurn {
            turn: TurnId(3),
            message_seq: 12
        }],
        "the owner's turn starts as soon as the other is gone"
    );
    assert!(a.history.iter().any(|event| matches!(
        event,
        AgentEvent::Turn { turn: TurnId(1), change: TurnEvent::Settled { outcome: Outcome::Stopped { by, .. }, .. } }
            if *by == preempted_by(TurnId(3))
    )));
    assert_eq!(
        a.waiting(),
        vec![2, 4],
        "the rest wait in order, the note last"
    );
    // Behind the owner's own turn the owner's next message waits as before.
    assert!(!a.agent.owner_goes_first(&Origin::User));
    a.finish(3);
    a.finish(2);
    assert_eq!(a.started, vec![TurnId(1), TurnId(3), TurnId(2), TurnId(4)]);

    // A turn that carries the owner's word (a front desk's relay) is the owner's.
    let mut a = Driven::new();
    a.send(from(
        Origin::Agent {
            agent_id: "a-desk".into(),
        },
        true,
    )(10))
        .unwrap();
    assert!(!a.agent.owner_goes_first(&Origin::User));
    // So is the owner's own turn, and a compaction is left to finish.
    let mut a = Driven::new();
    a.user(10);
    assert!(!a.agent.owner_goes_first(&Origin::User));
    let mut a = Driven::new();
    a.send(from(
        Origin::Trigger {
            name: COMPACTION.into(),
        },
        false,
    )(10))
        .unwrap();
    assert!(!a.agent.owner_goes_first(&Origin::User));
    // A trigger's turn (a schedule, a goal's wake, a janitor) makes way like a peer's.
    let mut a = Driven::new();
    a.background(10);
    assert!(a.agent.owner_goes_first(&Origin::User));
    // A Codex native goal's turn is the owner's goal at work: a cut would pause it.
    let mut a = Driven::new();
    a.send(from(Origin::NativeGoal, false)(10)).unwrap();
    assert!(!a.agent.owner_goes_first(&Origin::User));
    // A free agent has nothing to make way.
    assert!(!Driven::new().agent.owner_goes_first(&Origin::User));
}

/// Issue 918: what precedes a message of the owner's said now is what the mailbox puts in
/// front of his word, not every waiting message: another agent's messages and automation
/// wait behind it, his own earlier words and a front desk's relay of them go first, and what
/// a Stop holds does not run before it.
#[test]
fn only_what_goes_before_the_owners_word_is_ahead_of_him() {
    let peer = |message_seq, user_word| Command::Accept {
        message_seq,
        origin: Origin::Agent {
            agent_id: "a-peer".into(),
        },
        admission: Admission::Later,
        coordination: Some("a-peer".into()),
        user_word,
    };
    let mut a = Driven::new();
    assert_eq!(a.agent.ahead_of_owner(), 0, "nothing waits");
    a.background(10);
    a.send(peer(11, false)).unwrap();
    a.send(peer(12, false)).unwrap();
    assert_eq!(a.waiting(), vec![2, 3]);
    assert_eq!(
        a.agent.ahead_of_owner(),
        0,
        "other agents' messages wait behind the owner's word"
    );
    a.user(13);
    assert_eq!(a.waiting(), vec![4, 2, 3]);
    assert_eq!(a.agent.ahead_of_owner(), 1, "his own earlier word");
    a.send(peer(14, true)).unwrap();
    assert_eq!(a.waiting(), vec![4, 5, 2, 3]);
    assert_eq!(
        a.agent.ahead_of_owner(),
        2,
        "and a front desk's relay of it"
    );
    // A Stop holds what waited; a relay of his word after it is not held, and runs first.
    a.send(stop()).unwrap();
    assert!(a.agent.is_paused());
    assert_eq!(a.agent.ahead_of_owner(), 0, "what a Stop holds");
    a.send(peer(15, true)).unwrap();
    assert_eq!(a.waiting(), vec![4, 5, 6, 2, 3]);
    assert_eq!(a.agent.ahead_of_owner(), 1);
}

/// Owner rule (25 Nov 2026): the owner's message is steered into a running turn that is not his
/// where that turn can read it now; only where it cannot does the turn make way.
#[test]
fn the_owners_words_steer_into_another_agents_turn_only_where_it_can_take_them() {
    let peer = |message_seq| Command::Accept {
        message_seq,
        origin: Origin::Agent {
            agent_id: "a-peer".into(),
        },
        admission: Admission::Later,
        coordination: None,
        user_word: false,
    };
    // Nothing runs: there is no turn to read them.
    assert!(!Driven::new().agent.live_takes_words());
    let mut a = Driven::new();
    a.send(peer(10)).unwrap();
    a.send(Command::TurnStarted { turn: TurnId(1) }).unwrap();
    assert!(a.agent.owner_goes_first(&Origin::User));
    assert!(a.agent.live_takes_words());
    // An older word of the owner's that waits unread goes in first, or the newer one waits:
    // the turn makes way instead.
    a.user(11);
    assert!(!a.agent.live_takes_words());
    // A turn on its way out reads nothing more.
    let mut a = Driven::new();
    a.send(peer(10)).unwrap();
    a.send(Command::TurnStarted { turn: TurnId(1) }).unwrap();
    a.send(stop()).unwrap();
    assert!(!a.agent.live_takes_words());
}

/// The owner's Stop after a message that went first ends that turn and holds the note
/// the Host left behind it, as any Stop holds background work.
#[test]
fn the_owners_stop_after_going_first_holds_the_note() {
    let mut a = Driven::new();
    a.send(Command::Accept {
        message_seq: 10,
        origin: Origin::Agent {
            agent_id: "a-peer".into(),
        },
        admission: Admission::Later,
        coordination: None,
        user_word: false,
    })
    .unwrap();
    a.send(Command::TurnStarted { turn: TurnId(1) }).unwrap();
    a.direct(11);
    a.background(12);
    a.finish(1);
    assert_eq!(a.live(), Some(2));
    a.send(Command::Stop {
        by: Control::by("user"),
    })
    .unwrap();
    assert_eq!(a.finish(2), vec![], "nothing runs after the owner's Stop");
    assert!(a.agent.is_paused());
    assert!(a.agent.holds(TurnId(3)));
}

#[test]
fn a_direct_message_ends_the_live_turn_and_runs_ahead_of_what_waits() {
    let mut a = Driven::new();
    a.user(10);
    a.send(Command::TurnStarted { turn: TurnId(1) }).unwrap();
    a.user(11);
    assert_eq!(
        a.direct(12),
        vec![Effect::StopTurn { turn: TurnId(1) }],
        "the live turn is told to make way"
    );
    assert!(
        !a.agent.is_paused(),
        "a direct message does not hold the mailbox"
    );
    assert_eq!(a.waiting(), vec![3, 2], "ahead of what waits its turn");
    // A second one before the first has started: behind it, and nothing more to stop.
    assert_eq!(a.direct(13), vec![]);
    assert_eq!(a.waiting(), vec![3, 4, 2]);
    // The old process goes. Whatever it says, it went because it was replaced.
    assert_eq!(
        a.finish(1),
        vec![Effect::StartTurn {
            turn: TurnId(3),
            message_seq: 12
        }]
    );
    assert!(a.history.iter().any(|event| matches!(
        event,
        AgentEvent::Turn { turn: TurnId(1), change: TurnEvent::Settled { outcome: Outcome::Stopped { by, .. }, .. } }
            if *by == preempted_by(TurnId(3))
    )));
    // The second direct message does not end the first: both run, in order, then the queue.
    assert_eq!(
        a.finish(3),
        vec![Effect::StartTurn {
            turn: TurnId(4),
            message_seq: 13
        }]
    );
    assert_eq!(
        a.finish(4),
        vec![Effect::StartTurn {
            turn: TurnId(2),
            message_seq: 11
        }]
    );
    a.finish(2);
    assert_eq!(
        a.started,
        vec![TurnId(1), TurnId(3), TurnId(4), TurnId(2)],
        "every message ran exactly once"
    );
}

#[test]
fn replaying_a_refused_native_session_binding_clears_the_previous_one() {
    let mut a = Driven::new();
    for value in ["kept-id", "_obsolete"] {
        a.send(Command::Adopt {
            from: "elsewhere".to_owned(),
            backend_session: Some(value.to_owned()),
        })
        .unwrap();
    }
    assert_eq!(a.agent.backend_session(), None);
    a.user(10);
    a.send(Command::TurnStarted { turn: TurnId(1) }).unwrap();
    for value in ["kept-id", "_obsolete"] {
        a.send(Command::TurnBound {
            turn: TurnId(1),
            backend_session: value.to_owned(),
        })
        .unwrap();
    }
    a.finish(1);
    assert_eq!(a.agent.backend_session(), None);
}

#[test]
fn an_agent_started_again_no_longer_continues_its_tools_session() {
    let bound = |turn: u64, session: &str| Command::TurnBound {
        turn: TurnId(turn),
        backend_session: session.to_string(),
    };
    let mut a = Driven::new();
    // Never at work, it is started again all the same: there is nothing to forget.
    assert_eq!(a.send(Command::StartAgain).unwrap(), vec![]);
    assert_eq!(a.agent.queue_revision(), 2);
    assert!(!a.agent.is_paused());
    a.user(10);
    a.send(Command::TurnStarted { turn: TurnId(1) }).unwrap();
    a.send(bound(1, "sess-1")).unwrap();
    assert_eq!(a.agent.backend_session(), Some("sess-1"));
    a.user(11);
    // While a turn of it runs it is not started again: that turn is stopped first.
    let revision = a.agent.queue_revision();
    assert_eq!(a.send(Command::StartAgain), Err(Refusal::AtWork));
    assert_eq!(a.agent.queue_revision(), revision);
    a.send(Command::Stop {
        by: Control::for_relaunch(),
    })
    .unwrap();
    assert_eq!(a.agent.queue_revision(), revision + 1);
    a.finish(1);
    assert_eq!((a.live(), a.waiting()), (None, vec![2]));
    assert_eq!(a.send(Command::StartAgain).unwrap(), vec![]);
    assert!(matches!(
        a.history.last(),
        Some(AgentEvent::StartedAgain { .. })
    ));
    assert_eq!(
        a.agent.backend_session(),
        None,
        "its next turn begins a conversation with its tool"
    );
    // What waits still waits, and how the last turn ended is still known.
    assert_eq!(a.waiting(), vec![2]);
    assert!(a.agent.last().is_some());
    assert_eq!(a.agent.queue_revision(), revision + 1);
    // Let go, the waiting message runs, and the session its tool names is the agent's.
    let resumed = a.send(Command::Resume {
        by: "relaunch".to_string(),
    });
    assert_eq!(
        resumed.unwrap(),
        vec![Effect::StartTurn {
            turn: TurnId(2),
            message_seq: 11
        }]
    );
    assert_eq!(a.agent.queue_revision(), revision + 3);
    a.send(Command::TurnStarted { turn: TurnId(2) }).unwrap();
    a.send(bound(2, "sess-2")).unwrap();
    assert_eq!(a.agent.backend_session(), Some("sess-2"));
}

#[test]
fn relaunch_keeps_an_existing_pause_without_counting_another() {
    let mut a = Driven::new();
    a.user(10);
    a.send(Command::TurnStarted { turn: TurnId(1) }).unwrap();
    a.send(Command::Stop {
        by: Control::by("move"),
    })
    .unwrap();
    a.user(11);
    assert!(a.agent.unheld.contains(&TurnId(2)));
    let revision = a.agent.queue_revision();
    a.send(Command::Stop {
        by: Control::for_relaunch(),
    })
    .unwrap();
    a.finish(1);
    a.send(Command::StartAgain).unwrap();
    assert!(a.agent.is_paused());
    assert!(a.agent.unheld.is_empty());
    assert_eq!(a.waiting(), vec![2]);
    assert_eq!(a.agent.queue_revision(), revision);
}

#[test]
fn an_agent_that_arrives_from_another_host_continues_its_tools_session() {
    let mut a = Driven::new();
    a.send(Command::Adopt {
        from: "http://source-host:7682".to_string(),
        backend_session: Some("sess-9".to_string()),
    })
    .unwrap();
    assert_eq!(a.agent.backend_session(), Some("sess-9"));
    a.user(10);
    a.finish(1);
    assert_eq!(
        a.send(Command::Adopt {
            from: "elsewhere".to_string(),
            backend_session: None,
        }),
        Err(Refusal::AlreadyAtWork),
        "an agent arrives once, before it works"
    );
    assert_eq!(a.agent.backend_session(), Some("sess-9"));
    assert!(a.agent.arrived());
}

#[test]
fn agent_transit_only_at_rest_keeps_what_the_agent_was_given() {
    let change = |session: Option<&str>| Command::ChangeTool {
        from: "claude".to_string(),
        backend: "codex".to_string(),
        selection: None,
        backend_session: session.map(str::to_string),
        opening: session.is_none().then(|| "the record".to_string()),
    };
    let bound = |turn: u64, session: &str| Command::TurnBound {
        turn: TurnId(turn),
        backend_session: session.to_string(),
    };
    let mut a = Driven::new();
    a.user(10);
    a.send(Command::TurnStarted { turn: TurnId(1) }).unwrap();
    a.send(bound(1, "claude-1")).unwrap();
    assert_eq!(a.send(change(Some("thread-1"))), Err(Refusal::AtWork));
    a.user(11);
    a.finish(1);
    // The message that waited runs now: still not at rest.
    assert!(a.send(change(Some("thread-1"))).is_err());
    a.send(Command::TurnStarted { turn: TurnId(2) }).unwrap();
    a.finish(2);
    assert_eq!(a.agent.backend_session(), Some("claude-1"));

    a.send(change(Some("thread-1"))).unwrap();
    assert_eq!(a.agent.backend_session(), Some("thread-1"));
    assert_eq!(a.agent.carried_from(), None);
    assert_eq!(a.agent.changed(), Some(("claude", "codex")));

    // Changed with no session of the new tool: its next turn begins one with the record,
    // until a turn names its session.
    a.send(change(None)).unwrap();
    assert_eq!(a.agent.backend_session(), None);
    assert_eq!(a.agent.carried_from(), Some("claude"));
    assert_eq!(a.agent.carried_opening(), Some("the record"));
    a.user(12);
    a.send(Command::TurnStarted { turn: TurnId(3) }).unwrap();
    a.send(bound(3, "fresh-3")).unwrap();
    assert_eq!(a.agent.carried_from(), None);
    assert_eq!(a.agent.carried_opening(), None);
    a.finish(3);

    // Started again, the change is no longer the agent's last word on its tool.
    a.send(Command::StartAgain).unwrap();
    assert_eq!(a.agent.changed(), None);
}

#[test]
fn agent_transit_keeps_a_user_stop_pause_across_the_backend_change() {
    let mut a = Driven::new();
    a.user(10);
    a.send(Command::Stop {
        by: Control::by("user"),
    })
    .unwrap();
    a.send(Command::TurnStarted { turn: TurnId(1) }).unwrap();
    a.finish(1);
    a.background(11);
    assert_eq!(a.live(), None, "a held mailbox starts nothing");
    assert_eq!(a.waiting(), vec![2]);
    a.send_with_transit_hold(
        Command::ChangeTool {
            from: "claude".to_string(),
            backend: "codex".to_string(),
            selection: None,
            backend_session: Some("thread-1".to_string()),
            opening: None,
        },
        true,
    )
    .unwrap();
    a.send(Command::RunWaiting).unwrap();
    assert_eq!(a.agent.changed(), Some(("claude", "codex")));
    assert_eq!(a.live(), None);
    assert_eq!(a.waiting(), vec![2]);
    a.send(Command::Resume { by: "user".into() }).unwrap();
    assert_eq!(a.live(), Some(2));
}

#[test]
fn agent_transit_returns_only_an_unstarted_account_wait_to_the_front() {
    for provider_started in [false, true] {
        let mut a = Driven::new();
        a.user(10);
        a.user(11);
        a.send(Command::TurnParked {
            turn: TurnId(1),
            wait: crate::turn::Wait::account(90_000),
            kind: if provider_started {
                crate::failures::USAGE_LIMIT
            } else {
                crate::failures::NOT_STARTED
            }
            .to_string(),
            reason: "waiting for an account".to_string(),
        })
        .unwrap();

        let hold = Command::HoldUnsentForTransit { turn: TurnId(1) };
        let held = a.send_with_transit_hold(hold, true);
        if provider_started {
            assert_eq!(held, Err(Refusal::UnsentNotProven(TurnId(1))));
            assert_eq!(a.live(), Some(1));
            assert_eq!(a.waiting(), vec![2]);
        } else {
            assert!(held.unwrap().is_empty());
            assert_eq!(a.live(), None);
            assert_eq!(a.waiting(), vec![1, 2]);
            assert_eq!(
                a.send(Command::RunWaiting).unwrap(),
                vec![Effect::StartTurn {
                    turn: TurnId(1),
                    message_seq: 10
                }]
            );
        }
    }
}

#[test]
fn transit_resumes_parked_work_on_the_target_before_draining_the_queue() {
    let mut a = Driven::new();
    a.user(10);
    a.user(11);
    a.send(Command::TurnStarted { turn: TurnId(1) }).unwrap();
    a.send(Command::TurnMoved {
        turn: TurnId(1),
        activity: Activity::Responding,
    })
    .unwrap();
    let park = |turn| Command::TurnParked {
        turn,
        wait: Wait::account(90_000),
        reason: "source usage exhausted".to_string(),
        kind: crate::failures::USAGE_LIMIT.to_string(),
    };
    a.send(park(TurnId(1))).unwrap();
    let change = Command::ChangeTool {
        from: "claude".into(),
        backend: "codex".into(),
        selection: Some(ToolSelection {
            model: "gpt-6.2-sol".into(),
            effort: "medium".into(),
        }),
        backend_session: Some("new-codex-thread".into()),
        opening: None,
    };
    assert_eq!(a.send(change.clone()), Err(Refusal::AtWork));
    assert!(a.send_with_transit_hold(change, true).unwrap().is_empty());
    assert_eq!(a.agent.transit_resume(), Some(TurnId(1)));
    assert_eq!(a.agent.backend_session(), Some("new-codex-thread"));
    assert_eq!(a.waiting(), vec![2]);

    assert_eq!(
        a.send(Command::TurnRetried { turn: TurnId(1) }).unwrap(),
        vec![Effect::RetryTurn {
            turn: TurnId(1),
            message_seq: 10,
            attempt: 2
        }]
    );
    assert!(a.agent.resumed_by_transit(TurnId(1), 2));
    assert_eq!(a.agent.transit_resume(), None);
    a.send(park(TurnId(1))).unwrap();
    assert_eq!(
        a.agent.transit_resume(),
        None,
        "a new target wait is a distinct wait"
    );
    a.send(Command::TurnRetried { turn: TurnId(1) }).unwrap();
    assert!(!a.agent.resumed_by_transit(TurnId(1), 3));
    a.send(Command::TurnStarted { turn: TurnId(1) }).unwrap();
    assert_eq!(
        a.finish(1),
        vec![Effect::StartTurn {
            turn: TurnId(2),
            message_seq: 11
        }]
    );
}

#[test]
fn an_agent_that_begins_with_a_session_its_tool_kept_continues_it_and_is_new() {
    let mut a = Driven::new();
    a.send(Command::TakeUp {
        backend_session: "kept-1".to_string(),
    })
    .unwrap();
    assert_eq!(a.agent.backend_session(), Some("kept-1"));
    assert!(!a.agent.arrived(), "it has worked nowhere");
    a.user(10);
    a.finish(1);
    assert_eq!(
        a.send(Command::TakeUp {
            backend_session: "kept-2".to_string(),
        }),
        Err(Refusal::AlreadyAtWork),
        "a session is taken up once, before the agent works"
    );
    assert_eq!(a.agent.backend_session(), Some("kept-1"));
}

#[test]
fn the_queue_has_a_revision_that_counts_only_what_waited() {
    let mut a = Driven::new();
    a.user(10);
    assert_eq!(
        a.agent.queue_revision(),
        0,
        "a message that starts at once never waited"
    );
    a.user(11);
    assert_eq!(a.agent.queue_revision(), 1, "a message joined the queue");
    a.send(Command::Stop {
        by: Control::by("alice"),
    })
    .unwrap();
    assert_eq!(a.agent.queue_revision(), 2, "the queue is held");
    a.finish(1);
    assert_eq!(
        a.agent.queue_revision(),
        2,
        "a turn that ends changes nothing about the queue"
    );
    a.send(Command::Resume {
        by: "alice".to_string(),
    })
    .unwrap();
    assert_eq!(
        a.agent.queue_revision(),
        4,
        "let go, and the waiting message left it to run"
    );
    a.user(12);
    a.send(Command::Withdraw {
        turn: TurnId(3),
        by: "alice".to_string(),
    })
    .unwrap();
    assert_eq!(a.agent.queue_revision(), 6, "joined, and was taken back");
}

#[test]
fn what_is_left_for_later_goes_through_the_queue_even_when_nothing_is_in_its_way() {
    let mut a = Driven::new();
    assert_eq!(
        a.background(10),
        vec![Effect::StartTurn {
            turn: TurnId(1),
            message_seq: 10
        }]
    );
    assert_eq!(a.agent.queue_revision(), 2, "it joined, and left to run");
    assert!(a.agent.live_from_queue());
    a.finish(1);
    assert!(!a.agent.live_from_queue(), "no turn is live");
    // What is said to a free agent never waited.
    a.user(11);
    assert_eq!(a.agent.queue_revision(), 2);
    assert!(!a.agent.live_from_queue());
    // What is said to a busy one did.
    a.user(12);
    a.finish(2);
    assert_eq!(a.agent.queue_revision(), 4, "it joined, and left to run");
    assert!(a.agent.live_from_queue());
}

#[test]
fn a_replayed_queue_runs_the_owners_words_before_waiting_agents() {
    let agent = |message_seq| Command::Accept {
        message_seq,
        origin: Origin::Agent {
            agent_id: "peer".to_string(),
        },
        admission: Admission::Later,
        coordination: None,
        user_word: false,
    };
    let mut a = Driven::new();
    a.user(1);
    a.send(agent(2)).unwrap();
    let legacy = AgentEvent::Turn {
        turn: TurnId(3),
        change: TurnEvent::Accepted {
            turn: TurnId(3),
            message_seq: 3,
            origin: Origin::User,
            admission: Admission::Queue,
            at_ms: 3,
            coordination: None,
            user_word: None,
        },
    };
    a.agent.apply(&legacy).unwrap();
    a.history.push(legacy);
    a.send(agent(4)).unwrap();
    a.user(5);
    let waiting: Vec<_> = a.agent.waiting().map(|queued| queued.id).collect();
    assert_eq!(waiting, [TurnId(2), TurnId(3), TurnId(5), TurnId(4)]);
    let ahead = a.agent.ahead_of_owner();
    for (finished, starts) in [(1, 3), (3, 5), (5, 2), (2, 4)] {
        assert_eq!(
            a.finish(finished),
            vec![Effect::StartTurn {
                turn: TurnId(starts),
                message_seq: starts,
            }],
        );
    }
    assert_eq!(ahead, 2);
}

#[test]
fn a_direct_message_runs_past_a_stop_and_leaves_the_rest_held() {
    let mut a = Driven::new();
    a.user(10);
    a.user(11);
    a.send(Command::Stop {
        by: Control::by("alice"),
    })
    .unwrap();
    assert_eq!(a.finish(1), vec![], "held");
    assert_eq!(
        a.direct(12),
        vec![Effect::StartTurn {
            turn: TurnId(3),
            message_seq: 12
        }],
        "the user's next message runs although the mailbox is held"
    );
    assert!(a.agent.is_paused(), "and the hold stays as it was");
    assert_eq!(
        a.finish(3),
        vec![],
        "the held message still waits for a resume"
    );
    assert_eq!(a.waiting(), vec![2]);
    assert_eq!(
        a.send(Command::Resume {
            by: "alice".to_string()
        })
        .unwrap(),
        vec![Effect::StartTurn {
            turn: TurnId(2),
            message_seq: 11
        }]
    );
}

#[test]
fn background_work_does_not_get_past_a_stop_but_a_resume_lets_it_run() {
    let mut a = Driven::new();
    a.send(Command::Stop {
        by: Control::by("alice"),
    })
    .unwrap();
    assert_eq!(a.background(20), vec![], "accepted, and held");
    assert_eq!(a.background(21), vec![]);
    assert_eq!(a.waiting(), vec![1, 2]);
    assert_eq!(a.agent.queue_revision(), 3, "held, and two joined");
    assert_eq!(
        a.send(Command::Resume {
            by: "alice".to_string()
        })
        .unwrap(),
        vec![Effect::StartTurn {
            turn: TurnId(1),
            message_seq: 20
        }]
    );
    assert_eq!(
        a.send(Command::Resume {
            by: "alice".to_string()
        }),
        Err(Refusal::NotPaused)
    );
}

#[test]
fn an_agent_says_what_it_is_busy_with_beyond_its_turns() {
    let mut a = Driven::new();
    a.user(10);
    // In its turn it says that it left something running.
    a.send(Command::Label {
        text: "Building".to_string(),
    })
    .unwrap();
    assert_eq!(
        (a.agent.label(), a.agent.resting()),
        ("Building", Some(Rest::Background))
    );
    a.finish(1);
    assert_eq!(
        a.agent.resting(),
        Some(Rest::Background),
        "the turn is over and the work goes on"
    );
    // Its next turn is a turn like any other; the label stays until it is taken back.
    a.user(11);
    assert_eq!((a.agent.label(), a.agent.resting()), ("Building", None));
    a.send(Command::Label {
        text: String::new(),
    })
    .unwrap();
    a.finish(2);
    assert_eq!((a.agent.label(), a.agent.resting()), ("", Some(Rest::Idle)));
}

#[test]
fn a_label_is_taken_back_only_if_it_is_the_one_set_then() {
    let mut a = Driven::new();
    a.send(Command::Label {
        text: "Building".to_string(),
    })
    .unwrap();
    let first = a.agent.label_at().unwrap();
    // It says something new before the old label is looked at: the new one stands.
    a.send(Command::Label {
        text: "Testing".to_string(),
    })
    .unwrap();
    let second = a.agent.label_at().unwrap();
    assert!(second > first);
    a.send(Command::RetireLabel { set_at_ms: first }).unwrap();
    assert_eq!(
        (a.agent.label(), a.agent.label_at()),
        ("Testing", Some(second))
    );
    // The one that is there, taken back by its own time: the agent rests idle, and a
    // label that is gone has no time.
    a.send(Command::RetireLabel { set_at_ms: second }).unwrap();
    assert_eq!(
        (a.agent.label(), a.agent.label_at(), a.agent.resting()),
        ("", None, Some(Rest::Idle))
    );
    // Nothing to take back: nothing happens.
    a.send(Command::RetireLabel { set_at_ms: second }).unwrap();
    assert_eq!((a.agent.label(), a.agent.resting()), ("", Some(Rest::Idle)));
}

#[test]
fn a_waiting_message_can_be_taken_back_and_a_live_one_cannot() {
    let mut a = Driven::new();
    a.user(10);
    a.user(11);
    a.user(12);
    assert_eq!(
        a.send(Command::Withdraw {
            turn: TurnId(2),
            by: "alice".to_string()
        })
        .unwrap(),
        vec![]
    );
    assert_eq!(a.waiting(), vec![3]);
    assert_eq!(
        a.send(Command::Withdraw {
            turn: TurnId(1),
            by: "alice".to_string()
        }),
        Err(Refusal::NotWaiting(TurnId(1)))
    );
    assert_eq!(
        a.send(Command::Withdraw {
            turn: TurnId(9),
            by: "alice".to_string()
        }),
        Err(Refusal::NotWaiting(TurnId(9)))
    );
    assert_eq!(
        a.finish(1),
        vec![Effect::StartTurn {
            turn: TurnId(3),
            message_seq: 12
        }],
        "the withdrawn turn never starts"
    );
}

#[test]
fn a_signal_about_a_turn_that_is_not_live_changes_nothing() {
    let mut a = Driven::new();
    a.user(10);
    a.finish(1);
    let before = a.agent.clone();
    assert_eq!(
        a.send(Command::TurnEnded {
            turn: TurnId(1),
            outcome: RunOutcome::Completed
        }),
        Err(Refusal::NotLive(TurnId(1)))
    );
    assert_eq!(
        a.send(Command::TurnMoved {
            turn: TurnId(5),
            activity: Activity::Waiting
        }),
        Err(Refusal::NotLive(TurnId(5)))
    );
    assert_eq!(a.agent, before);
}

#[test]
fn a_start_that_fails_frees_the_agent_for_the_next_message() {
    let mut a = Driven::new();
    a.user(10);
    a.user(11);
    let effects = a
        .send(Command::StartFailed {
            turn: TurnId(1),
            reason: "the tool is not installed".to_string(),
        })
        .unwrap();
    assert_eq!(
        effects,
        vec![Effect::StartTurn {
            turn: TurnId(2),
            message_seq: 11
        }]
    );
    assert_eq!(a.agent.settled(), 1);
}

/// A small deterministic storm of commands. Whatever the order, no accepted message is lost
/// and none starts twice, and the history always rebuilds the state (checked in `send`).
#[test]
fn under_any_order_of_commands_nothing_is_lost_and_nothing_runs_twice() {
    for seed in 1..=200u64 {
        let mut state = seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1;
        let mut next = move |modulo: u64| {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            state % modulo
        };
        let mut a = Driven::new();
        let mut accepted = 0u64;
        for step in 0..120u64 {
            let live = a.live().map(TurnId);
            let command = match next(12) {
                0..=2 => {
                    accepted += 1;
                    let origin = if next(3) == 0 {
                        Origin::Agent {
                            agent_id: "x".to_string(),
                        }
                    } else {
                        Origin::User
                    };
                    let admission = match next(6) {
                        0 => Admission::Direct,
                        1 => Admission::Background,
                        2 => Admission::Later,
                        _ => Admission::Queue,
                    };
                    Command::Accept {
                        message_seq: 100 + step,
                        origin,
                        admission,
                        coordination: None,
                        user_word: false,
                    }
                }
                3 => Command::Stop {
                    by: Control::by("alice"),
                },
                4 => Command::Resume {
                    by: "alice".to_string(),
                },
                5 => Command::Withdraw {
                    turn: TurnId(next(accepted + 2)),
                    by: "alice".to_string(),
                },
                6 => Command::TurnStarted {
                    turn: live.unwrap_or(TurnId(999)),
                },
                7 => Command::TurnMoved {
                    turn: live.unwrap_or(TurnId(999)),
                    activity: Activity::Tool {
                        name: "Bash".to_string(),
                    },
                },
                8 => Command::StartFailed {
                    turn: TurnId(next(accepted + 2)),
                    reason: "no".to_string(),
                },
                9 => Command::SendNow {
                    turn: TurnId(next(accepted + 2)),
                    by: "alice".to_string(),
                },
                10 => Command::Reword {
                    turn: TurnId(next(accepted + 2)),
                    message_seq: 1_000 + step,
                },
                _ => Command::TurnEnded {
                    turn: live.unwrap_or(TurnId(999)),
                    outcome: RunOutcome::Completed,
                },
            };
            let _ = a.send(command);
        }
        // Let everything that is still waiting run to its end.
        if a.agent.is_paused() {
            a.send(Command::Resume {
                by: "the test".to_string(),
            })
            .unwrap();
        }
        while let Some(turn) = a.live() {
            a.finish(turn);
        }
        assert_eq!(
            a.waiting(),
            Vec::<u64>::new(),
            "seed {seed}: nothing is left waiting"
        );
        assert_eq!(
            a.agent.settled(),
            accepted,
            "seed {seed}: every accepted message reached an end"
        );
        let mut started = a.started.clone();
        started.sort();
        started.dedup();
        assert_eq!(
            started.len(),
            a.started.len(),
            "seed {seed}: no turn started twice"
        );
    }
}

/// The turn that is being started takes the user's messages that wait directly behind it,
/// as the actor does: each reserved and read at once.
fn take_together(a: &mut Driven, into: u64) -> Vec<u64> {
    let mut taken = Vec::new();
    for turn in a.agent.waiting_together() {
        a.send(Command::Join {
            turn,
            join: together_join(into, turn.0),
        })
        .unwrap();
        a.send(Command::JoinRead { turn }).unwrap();
        taken.push(turn.0);
    }
    taken
}

fn together_join(into: u64, turn: u64) -> Join {
    Join {
        into: TurnId(into),
        uuid: format!("together-{turn}"),
        recovery: None,
        together: true,
    }
}

fn gathered(a: &Driven, turn: u64) -> Vec<(u64, u64)> {
    a.agent
        .gathered(TurnId(turn))
        .iter()
        .map(|gathered| (gathered.turn.0, gathered.message_seq))
        .collect()
}

#[test]
fn three_waiting_user_messages_are_one_turn_and_every_attempt_is_given_all_of_them() {
    let mut a = Driven::new();
    a.user(10);
    a.send(Command::TurnStarted { turn: TurnId(1) }).unwrap();
    for seq in [11, 12, 13] {
        a.user(seq);
    }
    assert_eq!(a.waiting(), vec![2, 3, 4]);
    // A turn that runs takes nothing into its prompt: that is steering's.
    assert!(a.agent.waiting_together().is_empty());
    assert_eq!(
        a.send(Command::Join {
            turn: TurnId(2),
            join: together_join(1, 2),
        }),
        Err(Refusal::NotWaiting(TurnId(2)))
    );
    a.finish(1);
    assert_eq!(a.live(), Some(2));
    assert_eq!(a.agent.waiting_together(), [3, 4].map(TurnId));
    // Only the next of them, and only once the one before it was read.
    assert_eq!(
        a.send(Command::Join {
            turn: TurnId(4),
            join: together_join(2, 4),
        }),
        Err(Refusal::NotWaiting(TurnId(4)))
    );
    a.send(Command::Join {
        turn: TurnId(3),
        join: together_join(2, 3),
    })
    .unwrap();
    assert_eq!(
        a.send(Command::Join {
            turn: TurnId(4),
            join: together_join(2, 4),
        }),
        Err(Refusal::NotWaiting(TurnId(4)))
    );
    a.send(Command::JoinRead { turn: TurnId(3) }).unwrap();
    assert_eq!(take_together(&mut a, 2), vec![4]);
    assert!(a.waiting().is_empty());
    assert_eq!(gathered(&a, 2), vec![(3, 12), (4, 13)]);

    // The attempt fails on something that passes: its process ended with them read, and
    // the next attempt is given them again, also after a restart.
    a.send(Command::TurnStarted { turn: TurnId(2) }).unwrap();
    for turn in [3, 4] {
        a.send(Command::JoinSettled { turn: TurnId(turn) }).unwrap();
    }
    a.send(dropped(2)).unwrap();
    assert!(a.agent.joins().is_empty());
    assert_eq!(gathered(&a, 2), vec![(3, 12), (4, 13)]);
    let effects = a.send(Command::TurnRetried { turn: TurnId(2) }).unwrap();
    assert!(matches!(
        effects.as_slice(),
        [Effect::RetryTurn {
            turn: TurnId(2),
            attempt: 2,
            ..
        }]
    ));
    let restarted = Agent::replay(&a.history).unwrap();
    assert_eq!(restarted.gathered(TurnId(2)), a.agent.gathered(TurnId(2)));
    // A later attempt takes nothing more: what it is given is what the first took.
    a.user(14);
    assert!(a.agent.waiting_together().is_empty());

    a.finish(2);
    assert!(gathered(&a, 2).is_empty());
    assert_eq!(
        a.live(),
        Some(5),
        "the message sent after it has a turn of its own"
    );
    assert_eq!(a.started, [1, 2, 5].map(TurnId));
    // Turns 1 and 2, and the two read into turn 2.
    assert_eq!(a.agent.settled(), 4);
}

#[test]
fn the_last_turn_keeps_whether_it_carried_the_users_word() {
    let mut a = Driven::new();
    let relay = |a: &mut Driven, message_seq, user_word| {
        a.send(Command::Accept {
            message_seq,
            origin: Origin::Agent {
                agent_id: "desk".into(),
            },
            admission: Admission::Later,
            coordination: Some("desk".into()),
            user_word,
        })
        .unwrap();
    };
    assert!(!a.agent.last_carried_user_word(), "nothing ended yet");
    relay(&mut a, 10, true);
    a.finish(1);
    assert_eq!(a.agent.last().unwrap().id, TurnId(1));
    assert!(
        a.agent.last_carried_user_word(),
        "a front desk's relay of the user's word is the user's"
    );
    relay(&mut a, 11, false);
    a.finish(2);
    assert_eq!(a.agent.last().unwrap().id, TurnId(2));
    assert!(!a.agent.last_carried_user_word(), "an agent's own message");
}

#[test]
fn a_relay_put_back_unsent_still_carries_the_users_word_when_it_ends() {
    let desk = || Origin::Agent {
        agent_id: "desk".into(),
    };
    let from_desk = |a: &mut Driven, message_seq, user_word| {
        a.send(Command::Accept {
            message_seq,
            origin: desk(),
            admission: Admission::Later,
            coordination: Some("desk".into()),
            user_word,
        })
        .unwrap();
    };
    // The desk's relay of the user's word (turn 1, at once), the user (2), the desk's own (3).
    let accepted = || {
        let mut a = Driven::new();
        from_desk(&mut a, 10, true);
        a.user(11);
        from_desk(&mut a, 12, false);
        assert_eq!(a.live(), Some(1));
        a
    };
    // Turn 1, live and never sent to the tool, goes back to the queue: the backend switch
    // puts back an account wait, the Host move a launch it refused.
    let put_back = |a: &mut Driven, transit: bool| {
        if transit {
            a.send(Command::TurnParked {
                turn: TurnId(1),
                wait: Wait::account(90_000),
                kind: crate::failures::NOT_STARTED.to_string(),
                reason: "waiting for an account".to_string(),
            })
            .unwrap();
            let hold = Command::HoldUnsentForTransit { turn: TurnId(1) };
            assert!(a.send_with_transit_hold(hold, true).unwrap().is_empty());
        } else {
            let to = crate::agent_moves::Target {
                host: "other".into(),
                id: "agent".into(),
            };
            a.send(Command::SetMoved { to: Some(to) }).unwrap();
            a.send(Command::HoldUnsentForMove { turn: TurnId(1) })
                .unwrap();
        }
        assert_eq!(a.live(), None);
        assert_eq!(a.waiting(), vec![1, 2, 3], "it goes back to the front");
        let back = a.agent.waiting().next().unwrap();
        assert!(
            !back.user_word,
            "the flag that orders the queue is as before"
        );
    };
    let run_again = |a: &mut Driven, transit: bool| {
        if transit {
            a.send(Command::RunWaiting).unwrap();
        } else {
            a.send(Command::SetMoved { to: None }).unwrap();
        }
        assert_eq!(a.live(), Some(1), "the relay runs again first");
    };
    for transit in [true, false] {
        let mut a = accepted();
        put_back(&mut a, transit);
        run_again(&mut a, transit);
        put_back(&mut a, transit);
        run_again(&mut a, transit);
        a.send(Command::TurnStarted { turn: TurnId(1) }).unwrap();
        assert!(
            a.agent.owner_goes_first(&Origin::User),
            "what may cut the resumed relay is as before"
        );
        assert_eq!(
            a.finish(1),
            vec![Effect::StartTurn {
                turn: TurnId(2),
                message_seq: 11
            }],
            "the queue runs in the same order"
        );
        assert_eq!(a.agent.last().unwrap().id, TurnId(1));
        assert!(
            a.agent.last_carried_user_word(),
            "the relay of the user's word ended without words is still the user's"
        );
        let replayed = Agent::replay(&a.history).unwrap();
        assert!(
            replayed.last_carried_user_word(),
            "and a restart says the same"
        );

        a.finish(2);
        a.send(Command::TurnStarted { turn: TurnId(3) }).unwrap();
        a.finish(3);
        assert_eq!(a.agent.last().unwrap().id, TurnId(3));
        assert!(!a.agent.last_carried_user_word(), "an agent's own message");
        assert!(a.agent.held_user_word.is_empty());

        // Put back and taken back, it can no longer end: nothing is kept for it.
        let mut a = accepted();
        put_back(&mut a, transit);
        run_again(&mut a, transit);
        put_back(&mut a, transit);
        assert!(a.agent.held_user_word.contains(&TurnId(1)));
        a.send(Command::Withdraw {
            turn: TurnId(1),
            by: "user".into(),
        })
        .unwrap();
        assert!(a.agent.held_user_word.is_empty());
    }
}

#[test]
fn a_relay_of_the_users_word_between_two_user_messages_keeps_its_own_turn() {
    let mut a = Driven::new();
    a.user(10);
    a.user(11);
    // The front desk relays a word of the user's: it waits behind the user's own.
    a.send(Command::Accept {
        message_seq: 12,
        origin: Origin::Agent {
            agent_id: "desk".into(),
        },
        admission: Admission::Later,
        coordination: Some("desk".into()),
        user_word: true,
    })
    .unwrap();
    a.user(13);
    assert_eq!(a.waiting(), vec![2, 3, 4]);
    a.finish(1);
    assert_eq!(a.live(), Some(2));
    assert!(
        take_together(&mut a, 2).is_empty(),
        "the relay is not the user's own message, and nothing past it goes either"
    );
    a.finish(2);
    assert_eq!(a.live(), Some(3));
    assert!(take_together(&mut a, 3).is_empty(), "the relay's own turn");
    a.finish(3);
    assert_eq!(a.live(), Some(4));
    assert_eq!(a.started, [1, 2, 3, 4].map(TurnId));
}

#[test]
fn a_queue_a_stop_holds_is_not_taken_together() {
    let mut a = Driven::new();
    a.user(10);
    a.user(11);
    a.user(12);
    a.send(Command::Stop {
        by: Control::by("user"),
    })
    .unwrap();
    a.finish(1);
    assert_eq!(a.live(), None);
    a.send(Command::SendNow {
        turn: TurnId(2),
        by: "user".into(),
    })
    .unwrap();
    assert_eq!(a.live(), Some(2));
    assert!(a.agent.is_paused());
    assert!(a.agent.waiting_together().is_empty());
    assert_eq!(
        a.send(Command::Join {
            turn: TurnId(3),
            join: together_join(2, 3),
        }),
        Err(Refusal::NotWaiting(TurnId(3)))
    );
    a.finish(2);
    assert_eq!(a.waiting(), vec![3], "the held message still waits");

    // A fresh message of the user's lets the hold go, but the older held message is not
    // put behind it in its prompt: the order would be wrong.
    a.user(13);
    assert_eq!(a.live(), Some(4));
    assert!(a.agent.waiting_together().is_empty());
}

/// Turn 1 runs; three of the user's messages wait behind it; turn 2 starts and takes the
/// two behind its own.
fn two_gathered() -> Driven {
    let mut a = Driven::new();
    a.user(10);
    a.send(Command::TurnStarted { turn: TurnId(1) }).unwrap();
    for seq in [11, 12, 13] {
        a.user(seq);
    }
    a.finish(1);
    assert_eq!(take_together(&mut a, 2), vec![3, 4]);
    a.send(Command::TurnStarted { turn: TurnId(2) }).unwrap();
    a
}

/// The process of turn 2 ends after a Stop, its joins settled as the actor settles them.
fn ended_after_a_stop(a: &mut Driven, by: Option<Control>) {
    for turn in [3, 4] {
        a.send(Command::JoinSettled { turn: TurnId(turn) }).unwrap();
    }
    if let Some(by) = by {
        a.send(Command::Stop { by }).unwrap();
    }
    a.send(Command::TurnEnded {
        turn: TurnId(2),
        outcome: RunOutcome::Interrupted {
            reason: "the tool was ended by signal 15".into(),
        },
    })
    .unwrap();
}

fn an_agent() -> Control {
    Control {
        actor: "agent:hazel".into(),
        verified: true,
        reason: "wrong direction".into(),
    }
}

#[test]
fn a_turn_that_took_the_users_messages_is_not_taken_over_on_a_later_attempt() {
    let mut a = two_gathered();
    a.send(dropped(2)).unwrap();
    a.send(Command::TurnRetried { turn: TurnId(2) }).unwrap();
    assert!(a.agent.joins().is_empty(), "the park let go of the joins");
    a.user(14);
    assert_eq!(a.waiting(), vec![5]);
    assert!(
        !a.agent.can_take_over(TurnId(2), TurnId(5), 2),
        "a takeover would give the tool turn 2's own words and the new ones, not 3 and 4"
    );
    assert_eq!(
        a.send(Command::SelectTakeover {
            selected: crate::takeover::Selection {
                into: TurnId(5),
                attempt: 2,
                fence: 0,
                trace: None,
                start: crate::takeover::Start {
                    from: TurnId(2),
                    session: "s".into(),
                    input: crate::takeover::Input::Agy {
                        first: "words".into(),
                    },
                },
            },
        })
        .map(|_| ()),
        Err(Refusal::TakeoverStale)
    );
    assert_eq!(
        gathered(&a, 2),
        vec![(3, 12), (4, 13)],
        "all kept for attempt 2"
    );
    a.finish(2);
    assert_eq!(a.live(), Some(5), "the new message waited for the turn");
}

#[test]
fn an_agents_stop_gives_the_users_unanswered_messages_back_to_the_queue_in_order() {
    let mut a = two_gathered();
    ended_after_a_stop(&mut a, Some(an_agent()));
    assert_eq!(
        a.waiting(),
        vec![3, 4],
        "back in the queue, in order, held by the Stop as all that waits"
    );
    assert!(a.agent.is_paused());
    assert!(a.agent.waiting().all(|queued| queued.attempt == 1
        && queued.admission == Admission::Queue
        && queued.user_word));
    assert_eq!(Agent::replay(&a.history).unwrap(), a.agent);
    a.send(Command::Resume { by: "user".into() }).unwrap();
    assert_eq!(a.live(), Some(3));
    assert_eq!(
        take_together(&mut a, 3),
        vec![4],
        "they go to the tool together again"
    );
}

#[test]
fn a_lost_process_or_a_newer_message_gives_them_back_and_the_users_stop_does_not() {
    // The process went away under the turn: they run again at once.
    let mut lost = two_gathered();
    ended_after_a_stop(&mut lost, None);
    assert_eq!(lost.live(), Some(3));
    assert_eq!(lost.waiting(), vec![4]);

    // A direct message took the turn's place: it runs first, they wait behind it.
    let mut newer = two_gathered();
    newer.user(14);
    newer.direct(15);
    newer
        .send(Command::TurnEnded {
            turn: TurnId(2),
            outcome: RunOutcome::Interrupted {
                reason: "stopped".into(),
            },
        })
        .unwrap();
    assert_eq!(newer.live(), Some(6));
    assert_eq!(newer.waiting(), vec![3, 4, 5]);

    // The user's own Stop ends them with the turn.
    let mut theirs = two_gathered();
    ended_after_a_stop(&mut theirs, Some(Control::by("user")));
    assert!(theirs.waiting().is_empty());
    assert!(gathered(&theirs, 2).is_empty());

    // A turn that had begun to answer them ends them with it, whoever stopped it.
    let mut answered = two_gathered();
    answered
        .send(Command::TurnMoved {
            turn: TurnId(2),
            activity: Activity::Responding,
        })
        .unwrap();
    ended_after_a_stop(&mut answered, Some(an_agent()));
    assert!(answered.waiting().is_empty());

    // So does one that only used a tool for them, in an attempt before this one: what it
    // did (a send, a commit) is not done a second time from nothing.
    let mut worked = two_gathered();
    worked
        .send(Command::TurnMoved {
            turn: TurnId(2),
            activity: Activity::Tool {
                name: "Bash".into(),
            },
        })
        .unwrap();
    worked.send(dropped(2)).unwrap();
    worked
        .send(Command::TurnRetried { turn: TurnId(2) })
        .unwrap();
    worked
        .send(Command::TurnStarted { turn: TurnId(2) })
        .unwrap();
    worked.send(Command::Stop { by: an_agent() }).unwrap();
    worked
        .send(Command::TurnEnded {
            turn: TurnId(2),
            outcome: RunOutcome::Interrupted {
                reason: "the tool was ended by signal 15".into(),
            },
        })
        .unwrap();
    assert!(worked.waiting().is_empty(), "nothing given back");
    assert!(gathered(&worked, 2).is_empty());
}

/// How often each waiting message was given back, in queue order.
fn given_back(a: &Driven) -> Vec<(u64, u32)> {
    a.agent
        .waiting()
        .map(|queued| (queued.id.0, queued.given_back))
        .collect()
}

/// The live turn takes what waits behind it, its process starts, and is gone before its
/// tool did anything: its joins settled as the actor settles them.
fn lost_with_nothing_done(a: &mut Driven, turn: u64) -> Vec<u64> {
    let taken = take_together(a, turn);
    a.send(Command::TurnStarted { turn: TurnId(turn) }).unwrap();
    for one in &taken {
        a.send(Command::JoinSettled { turn: TurnId(*one) }).unwrap();
    }
    a.send(Command::TurnEnded {
        turn: TurnId(turn),
        outcome: RunOutcome::Interrupted {
            reason: "the turn's process is gone and did not say how it went".into(),
        },
    })
    .unwrap();
    taken
}

/// Turn 1 runs and four of the user's messages (turns 2 to 5) wait behind it; it ends, and
/// turn 2 is being started.
fn four_waiting() -> Driven {
    let mut a = Driven::new();
    a.user(10);
    a.send(Command::TurnStarted { turn: TurnId(1) }).unwrap();
    for seq in [11, 12, 13, 14] {
        a.user(seq);
    }
    a.finish(1);
    assert_eq!(a.live(), Some(2));
    a
}

#[test]
fn a_message_taken_into_three_turns_in_a_row_that_did_nothing_ends_with_the_third() {
    let mut a = four_waiting();
    assert_eq!(lost_with_nothing_done(&mut a, 2), vec![3, 4, 5]);
    // Given back fewer times than the limit: back in the queue, first, in order.
    assert_eq!(a.live(), Some(3));
    assert_eq!(given_back(&a), vec![(4, 1), (5, 1)]);
    assert_eq!(lost_with_nothing_done(&mut a, 3), vec![4, 5]);
    assert_eq!(a.live(), Some(4));
    assert_eq!(given_back(&a), vec![(5, 2)]);
    assert_eq!(take_together(&mut a, 4), vec![5]);
    assert_eq!(a.agent.gathered(TurnId(4))[0].given_back, 2);
    // The count is the log's: the state a restart rebuilds holds it.
    let restarted = Agent::replay(&a.history).unwrap();
    assert_eq!(restarted.gathered(TurnId(4)), a.agent.gathered(TurnId(4)));
    a.send(Command::TurnStarted { turn: TurnId(4) }).unwrap();
    a.send(Command::JoinSettled { turn: TurnId(5) }).unwrap();
    a.send(Command::TurnEnded {
        turn: TurnId(4),
        outcome: RunOutcome::Interrupted {
            reason: "the turn's process is gone and did not say how it went".into(),
        },
    })
    .unwrap();
    // The third turn that took it for nothing: it ends with that turn, not given back.
    assert!(a.waiting().is_empty(), "message 5 is over");
    assert_eq!(a.live(), None);
    assert!(gathered(&a, 4).is_empty());
    assert!(!a.agent.deliveries().holds(5));
    a.user(15);
    assert_eq!(a.live(), Some(6), "the agent takes new work as ever");
}

#[test]
fn a_message_given_back_twice_ends_with_a_turn_that_worked_or_the_users_stop() {
    for how in ["worked", "stopped"] {
        let mut a = four_waiting();
        lost_with_nothing_done(&mut a, 2);
        lost_with_nothing_done(&mut a, 3);
        assert_eq!(given_back(&a), vec![(5, 2)]);
        assert_eq!(take_together(&mut a, 4), vec![5]);
        a.send(Command::TurnStarted { turn: TurnId(4) }).unwrap();
        if how == "worked" {
            a.send(Command::TurnMoved {
                turn: TurnId(4),
                activity: Activity::Responding,
            })
            .unwrap();
            a.send(Command::Stop { by: an_agent() }).unwrap();
        } else {
            a.send(Command::Stop {
                by: Control::by("user"),
            })
            .unwrap();
        }
        a.send(Command::JoinSettled { turn: TurnId(5) }).unwrap();
        a.send(Command::TurnEnded {
            turn: TurnId(4),
            outcome: RunOutcome::Interrupted {
                reason: "the tool was ended by signal 15".into(),
            },
        })
        .unwrap();
        assert!(a.waiting().is_empty(), "{how}: nothing given back");
    }
}

#[test]
fn a_message_given_back_fewer_times_goes_back_again_ahead_of_newer_work() {
    let mut a = four_waiting();
    lost_with_nothing_done(&mut a, 2);
    a.user(15);
    assert_eq!(take_together(&mut a, 3), vec![4, 5, 6]);
    a.send(Command::TurnStarted { turn: TurnId(3) }).unwrap();
    a.user(16);
    for turn in [4, 5, 6] {
        a.send(Command::JoinSettled { turn: TurnId(turn) }).unwrap();
    }
    a.send(Command::TurnEnded {
        turn: TurnId(3),
        outcome: RunOutcome::Interrupted {
            reason: "the turn's process is gone and did not say how it went".into(),
        },
    })
    .unwrap();
    // Each counted on its own, and all of them ahead of the message sent after.
    assert_eq!(a.live(), Some(4));
    assert_eq!(given_back(&a), vec![(5, 2), (6, 1), (7, 0)]);
}
