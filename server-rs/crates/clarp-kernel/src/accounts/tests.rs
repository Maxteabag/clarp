//! What the vectors cannot show: the Python coordinator stops a turn before it goes on,
//! and this pool is told when a turn has stopped.

use super::*;

fn starting<'a>(agent: &'a str, trace: &'a str) -> Starting<'a> {
    Starting {
        agent,
        trace,
        model: "m1",
        holds: true,
        ends: true,
    }
}

fn stop(agent: &str) -> Effect {
    Effect::Stop {
        agent: agent.to_string(),
    }
}

fn resume(agent: &str) -> Effect {
    Effect::Resume {
        agent: agent.to_string(),
        relapsed: false,
    }
}

/// Two running turns, one of which failed on its account: the pool as it stands when
/// its first pass has asked for both to be stopped.
fn stopping() -> Pool {
    let mut pool = Pool::new();
    assert!(!pool.register(starting("a", "t-a"), 0).0);
    assert!(!pool.register(starting("b", "t-b"), 0).0);
    assert!(pool.request("a", "t-a", true, false, 0).0);
    let watch = Effect::Timer {
        timer: Timer::Stops,
        after_ms: STOP_WAIT_MS,
    };
    assert_eq!(
        pool.fired(Timer::Recovery, 0),
        vec![stop("a"), stop("b"), watch]
    );
    assert!(pool.checking());
    pool
}

#[test]
fn a_selector_answer_releases_covered_waiters_when_a_new_model_arrives() {
    let mut pool = Pool::for_codex();
    let reset = Some(3_600_000);
    pool.carry_turn(starting("a", "1"), 0, false, reset, 1);
    pool.carry_turn(starting("b", "2"), 0, false, None, 1);
    assert_eq!(
        pool.fired(Timer::Recovery, 2),
        vec![Effect::Ask {
            models: vec!["m1".into()]
        }]
    );
    assert!(pool.register(of_model("c", "3", "m2"), 3).0);
    let effects = pool.answered(Verdict::All, 4);
    assert!(effects.contains(&resume("a")) && effects.contains(&resume("b")));
    assert!(!effects.contains(&resume("c")));
    assert_eq!(pool.waiting(), ["c"]);
    assert!(pool.answered(Verdict::All, 5).is_empty());
}

#[test]
fn a_confirmed_switch_requalifies_waiters_and_discards_the_previous_logins_answer() {
    let mut pool = Pool::for_codex().ending_plans_after(PLAN_CHECKS_HERE);
    pool.carry_turn(starting("a", "1"), 0, false, Some(3_600_000), 1);
    pool.carry_turn(starting("b", "2"), 0, false, None, 1);
    pool.carry_turn(of_model("c", "3", "unsupported"), 0, true, None, 1);
    pool.carry_turn(starting("d", "4"), 0, false, None, 1);
    let first = pool.fired(Timer::Recovery, 2);
    assert!(matches!(first.as_slice(), [Effect::Ask { .. }]));
    pool.answered(Verdict::NoAnswer, 3);
    assert_eq!(pool.recheck_available(true, 4), first);
    assert!(pool.recheck_available(true, 5).is_empty());
    pool.disown("d", 6);
    assert_eq!(pool.answered(Verdict::All, 7), first);
    let effects = pool.answered(Verdict::Only(["m1".into()].into()), 8);
    assert!(effects.contains(&resume("a")) && effects.contains(&resume("b")));
    assert!(effects.contains(&Effect::End { agent: "c".into() }));
    assert!(!effects.contains(&resume("c")) && !effects.contains(&resume("d")));
    assert!(pool.recheck_available(true, 9).is_empty());
}

#[test]
fn a_resumed_turn_refused_again_waits_for_requalification() {
    let mut pool = Pool::for_codex();
    pool.carry_turn(starting("a", "1"), 0, false, None, 1);
    let asking = pool.fired(Timer::Recovery, 2);
    assert_eq!(pool.answered(Verdict::All, 3), [resume("a")]);
    assert!(!pool.register(starting("a", "1"), 4).0);
    assert!(pool.request("a", "1", true, false, 5).0);
    pool.fired(Timer::Recovery, 5);
    pool.stopped("a", 6);
    assert!(pool.recheck_available(false, 7).is_empty());
    assert_eq!(pool.recheck_available(true, 8), asking);
    let again = pool.answered(Verdict::All, 9);
    assert_eq!(
        again,
        [Effect::Resume {
            agent: "a".into(),
            relapsed: true
        }]
    );
    assert!(pool.answered(Verdict::All, 10).is_empty());
}

#[test]
fn on_this_host_a_turn_parked_for_its_plan_ends_on_the_first_answer_without_its_model() {
    let parked = |checks: Option<u32>| {
        let mut pool = match checks {
            Some(checks) => Pool::new().ending_plans_after(checks),
            None => Pool::new(),
        };
        assert!(!pool.register(starting("a", "t-a"), 0).0);
        assert!(pool.request("a", "t-a", true, true, 0).0);
        let stopping = pool.fired(Timer::Recovery, 0);
        assert!(stopping.contains(&stop("a")), "{stopping:?}");
        let asked = pool.stopped("a", 500);
        assert!(
            asked
                .iter()
                .any(|effect| matches!(effect, Effect::Ask { .. })),
            "{asked:?}"
        );
        pool
    };
    let ends = |effects: &[Effect]| {
        effects
            .iter()
            .any(|effect| matches!(effect, Effect::End { agent } if agent == "a"))
    };
    let mut here = parked(Some(PLAN_CHECKS_HERE));
    let answered = here.answered(Verdict::NoAccount, 1_000);
    assert!(ends(&answered), "{answered:?}");
    // A run of the selector that gave no verdict (it ended badly, took too long, said its
    // own error, could not be run) is no answer that leaves the model out: it ends nothing.
    for no_verdict in [Verdict::NoAnswer, Verdict::Failed] {
        let mut here = parked(Some(PLAN_CHECKS_HERE));
        let answered = here.answered(no_verdict.clone(), 1_000);
        assert!(!ends(&answered), "{no_verdict:?}: {answered:?}");
    }
    assert_eq!(read(Some(1), "", &[]), Verdict::NoAnswer);
    assert_eq!(read(None, "", &[]), Verdict::NoAnswer);
    assert_eq!(
        read(Some(0), r#"{"available": false, "error": "boom"}"#, &[]),
        Verdict::NoAnswer
    );
    // The Python coordinator's count waits for three such answers.
    let mut there = parked(None);
    let answered = there.answered(Verdict::NoAccount, 1_000);
    assert!(!ends(&answered), "{answered:?}");
}

#[test]
fn a_turn_told_when_its_account_resets_waits_until_then_and_is_asked_for_less_often() {
    let hour = 3_600_000;
    let reset = 5 * hour;
    let asked = Effect::Ask {
        models: vec!["m1".to_string()],
    };
    let out = || {
        let mut pool = Pool::new();
        assert!(!pool.register(starting("a", "t-a"), 0).0);
        assert!(pool.request("a", "t-a", true, false, 0).0);
        pool.out_until("a", "t-a", reset, 0);
        assert!(pool.fired(Timer::Recovery, 0).contains(&stop("a")));
        assert_eq!(pool.stopped("a", 0), vec![asked.clone()]);
        pool
    };
    // No account has usage, again and again: the turn is not let go at its half hour,
    // and is taken up a minute after the reset its tool said.
    let mut pool = out();
    let (mut now, mut gaps) = (0, Vec::new());
    loop {
        let answered = pool.answered(Verdict::NoAccount, now);
        if let [Effect::Timer { timer, after_ms }] = answered.as_slice() {
            assert_eq!(*timer, Timer::Recovery);
            gaps.push(*after_ms);
            now += after_ms;
            assert_eq!(pool.fired(Timer::Recovery, now), vec![asked.clone()]);
            continue;
        }
        assert_eq!(answered, vec![resume("a")], "at {now}");
        break;
    }
    assert_eq!(now, reset + crate::recovery::RESET_MARGIN_MS);
    assert_eq!(
        gaps[..5],
        [60_000, 120_000, 240_000, 480_000, 480_000],
        "asked a minute later, then twice as far off each time, eight minutes at most"
    );
    assert!(gaps.len() < 45, "{gaps:?}");
    assert!(!pool.recovering());
    // Another account frees up meanwhile: the turn is taken up at once.
    let mut pool = out();
    assert_eq!(pool.answered(Verdict::NoAccount, 0).len(), 1);
    assert_eq!(pool.fired(Timer::Recovery, 60_000), vec![asked.clone()]);
    assert_eq!(pool.answered(Verdict::All, 60_000), vec![resume("a")]);
    // A reset that is over is none: the turn waits its half hour, asked every minute.
    let mut pool = Pool::new();
    assert!(!pool.register(starting("a", "t-a"), 0).0);
    assert!(pool.request("a", "t-a", true, false, 0).0);
    pool.out_until("a", "t-a", -hour, 0);
    pool.fired(Timer::Recovery, 0);
    pool.stopped("a", 0);
    let recheck = Effect::Timer {
        timer: Timer::Recovery,
        after_ms: RECHECK_MS,
    };
    assert_eq!(pool.answered(Verdict::NoAccount, 0), vec![recheck.clone()]);
    pool.fired(Timer::Recovery, RECHECK_MS);
    assert_eq!(pool.answered(Verdict::NoAccount, RECHECK_MS), vec![recheck]);
}

#[test]
fn every_turn_of_the_model_waits_for_the_reset_one_was_told_and_waits_again_if_refused() {
    let reset = 5 * 3_600_000;
    let asked = Effect::Ask {
        models: vec!["m1".to_string()],
    };
    // Two agents run on one model. A is refused, and says when the account resets; B is
    // stopped with it and was told nothing.
    let mut pool = Pool::new();
    assert!(!pool.register(starting("a", "t-a"), 0).0);
    assert!(!pool.register(starting("b", "t-b"), 0).0);
    assert!(pool.request("a", "t-a", true, false, 0).0);
    pool.out_until("a", "t-a", reset, 0);
    let stops = pool.fired(Timer::Recovery, 0);
    assert!(stops.contains(&stop("a")) && stops.contains(&stop("b")));
    assert_eq!(pool.stopped("a", 0), vec![]);
    assert_eq!(pool.stopped("b", 0), vec![asked.clone()]);
    // No account has usage, again and again. While the selector is asked eight minutes
    // apart, C comes, of another agent: it waits too, and the selector is asked for it
    // within a minute.
    let (mut now, mut came) = (0, false);
    loop {
        let answered = pool.answered(Verdict::NoAccount, now);
        let [Effect::Timer { timer, after_ms }] = answered.as_slice() else {
            // At the reset all three go on together.
            assert_eq!(answered, vec![resume("a"), resume("b"), resume("c")]);
            break;
        };
        assert_eq!(*timer, Timer::Recovery);
        if *after_ms == 480_000 && !came {
            came = true;
            now += 1_000;
            let (parked, told) = pool.register(starting("c", "t-c"), now);
            assert!(parked, "{told:?}");
            let soon = told.iter().find_map(|effect| match effect {
                Effect::Timer {
                    timer: Timer::Recovery,
                    after_ms,
                } => Some(*after_ms),
                _ => None,
            });
            assert!(soon.is_some_and(|after| after <= RECHECK_MS), "{told:?}");
            now += soon.unwrap_or(RECHECK_MS);
        } else {
            now += after_ms;
        }
        assert_eq!(
            pool.fired(Timer::Recovery, now),
            vec![asked.clone()],
            "{now}"
        );
    }
    assert!(came);
    assert_eq!(now, reset + crate::recovery::RESET_MARGIN_MS);
    assert!(!pool.recovering());
    // A runs, and the weekly window refuses it now, until two days on: it waits for that
    // reset too, where a turn that waited for none is never parked again.
    let week = now + 2 * 86_400_000;
    assert!(!pool.register(starting("a", "t-a"), now).0);
    assert!(pool.request("a", "t-a", true, false, now).0);
    pool.out_until("a", "t-a", week, now);
}

/// The number of the timer that looks at the held turns, among what the pool wants done.
fn held_timer(effects: &[Effect]) -> Option<u64> {
    effects.iter().find_map(|effect| match effect {
        Effect::Timer {
            timer: Timer::Held(number),
            ..
        } => Some(*number),
        _ => None,
    })
}

#[test]
fn turns_held_for_a_model_an_answer_does_not_serve_still_wait_for_its_reset() {
    let reset = 5 * 3_600_000;
    let on = |agent, trace, model| Starting {
        agent,
        trace,
        model,
        holds: true,
        ends: true,
    };
    // A and B run on one model, C on another. A is refused and says when the account
    // resets; B is stopped with it, and C too.
    let mut pool = Pool::new();
    assert!(!pool.register(on("a", "t-a", "opus"), 0).0);
    assert!(!pool.register(on("b", "t-b", "opus"), 0).0);
    assert!(!pool.register(on("c", "t-c", "sonnet"), 0).0);
    assert!(pool.request("a", "t-a", true, false, 0).0);
    pool.out_until("a", "t-a", reset, 0);
    pool.fired(Timer::Recovery, 0);
    pool.stopped("a", 0);
    pool.stopped("b", 0);
    let asked = pool.stopped("c", 0);
    assert!(
        asked
            .iter()
            .any(|effect| matches!(effect, Effect::Ask { .. })),
        "{asked:?}"
    );
    // The account now active serves the other model only: C goes on, A and B are held.
    let served = Verdict::Only(BTreeSet::from(["sonnet".to_string()]));
    let answered = pool.answered(served, 1_000);
    assert!(
        answered.contains(&resume("c")) && !answered.contains(&resume("b")),
        "{answered:?}"
    );
    assert!(!pool.register(on("c", "t-c", "sonnet"), 1_000).0, "C runs");
    // They are looked at every minute. B is not let go at its half hour: both go on at
    // the reset A was told.
    let mut held = held_timer(&answered)
        .unwrap_or_else(|| panic!("the held turns are looked at: {answered:?}"));
    let mut now = 1_000;
    let back = loop {
        now += RECHECK_MS;
        let looked = pool.fired(Timer::Held(held), now);
        if looked.contains(&resume("b")) {
            break looked;
        }
        held = held_timer(&looked).unwrap_or_else(|| panic!("at {now}: {looked:?}"));
    };
    assert!(back.contains(&resume("a")), "{back:?}");
    let at = reset + crate::recovery::RESET_MARGIN_MS;
    assert!((at..at + RECHECK_MS).contains(&now), "{now}");
    assert!(pool.stood(now).get("resets_until_ms").is_none());
}

#[test]
fn a_reset_before_the_half_hour_or_of_a_turn_not_taken_lets_no_turn_wait_twice() {
    let asked = Effect::Ask {
        models: vec!["m1".to_string()],
    };
    // A's account resets in ten minutes, B was told nothing. No account has usage: both
    // wait their half hour, and neither is parked again.
    let mut pool = Pool::new();
    assert!(!pool.register(starting("a", "t-a"), 0).0);
    assert!(!pool.register(starting("b", "t-b"), 0).0);
    assert!(pool.request("a", "t-a", true, false, 0).0);
    pool.out_until("a", "t-a", 600_000, 0);
    pool.fired(Timer::Recovery, 0);
    pool.stopped("a", 0);
    assert_eq!(pool.stopped("b", 0), vec![asked.clone()]);
    let mut now = 0;
    let released = loop {
        let answered = pool.answered(Verdict::NoAccount, now);
        let [Effect::Timer { after_ms, .. }] = answered.as_slice() else {
            break answered;
        };
        now += after_ms;
        assert_eq!(pool.fired(Timer::Recovery, now), vec![asked.clone()]);
    };
    assert_eq!(now, MAX_PARK_MS);
    assert_eq!(released, vec![resume("a"), resume("b")]);
    for (agent, trace) in [("a", "t-a"), ("b", "t-b")] {
        assert!(!pool.register(starting(agent, trace), now).0);
        assert!(!pool.request(agent, trace, true, false, now).0, "{agent}");
    }
    // A turn the pool does not take waits for nothing, and tells its model nothing.
    let mut pool = Pool::new();
    assert!(!pool.register(starting("a", "t-a"), 0).0);
    assert!(!pool.request("a", "t-a", false, false, 0).0);
    pool.out_until("a", "t-a", 5 * 3_600_000, 0);
    assert!(pool.stood(0).get("resets_until_ms").is_none());
}

/// A turn of the model, of the agent and trace named after it.
fn of_model<'a>(agent: &'a str, trace: &'a str, model: &'a str) -> Starting<'a> {
    Starting {
        agent,
        trace,
        model,
        holds: true,
        ends: true,
    }
}

/// A on opus and B on sonnet are both refused, A's account resetting at two hours and B's
/// at five; no account has usage. The pool as it stands when the selector is first asked.
fn two_resets() -> (Pool, i64, i64) {
    let hour = 3_600_000;
    let (opus, sonnet) = (2 * hour, 5 * hour);
    let mut pool = Pool::new();
    assert!(!pool.register(of_model("a", "t-a", "opus"), 0).0);
    assert!(!pool.register(of_model("b", "t-b", "sonnet"), 0).0);
    assert!(pool.request("a", "t-a", true, false, 0).0);
    pool.out_until("a", "t-a", opus, 0);
    assert!(pool.request("b", "t-b", true, false, 0).0);
    pool.out_until("b", "t-b", sonnet, 0);
    let stops = pool.fired(Timer::Recovery, 0);
    assert!(stops.contains(&stop("a")) && stops.contains(&stop("b")));
    assert_eq!(pool.stopped("a", 0), vec![]);
    let asked = Effect::Ask {
        models: vec!["opus".to_string(), "sonnet".to_string()],
    };
    assert_eq!(pool.stopped("b", 0), vec![asked]);
    let margin = crate::recovery::RESET_MARGIN_MS;
    (pool, opus + margin, sonnet + margin)
}

/// Answers no account at each asking until an answer takes a turn up or lets it go: that
/// answer, and when it came.
fn no_account_until_one_goes_on(pool: &mut Pool, mut now: i64) -> (Vec<Effect>, i64) {
    loop {
        let answered = pool.answered(Verdict::NoAccount, now);
        let [Effect::Timer { timer, after_ms }] = answered.as_slice() else {
            return (answered, now);
        };
        assert_eq!(*timer, Timer::Recovery);
        now += after_ms;
        let asked = pool.fired(Timer::Recovery, now);
        assert!(
            matches!(asked.as_slice(), [Effect::Ask { .. }]),
            "at {now}: {asked:?}"
        );
    }
}

#[test]
fn a_turn_let_go_at_its_reset_runs_on_while_another_model_waits_for_a_later_one() {
    let (mut pool, opus, sonnet) = two_resets();
    // At A's reset A goes on, and the recovery waits on for B's.
    let (answered, now) = no_account_until_one_goes_on(&mut pool, 0);
    assert_eq!(now, opus);
    assert_eq!(answered.first(), Some(&resume("a")), "{answered:?}");
    assert!(!answered.contains(&resume("b")), "{answered:?}");
    assert!(pool.recovering());
    let gap = answered.iter().find_map(|effect| match effect {
        Effect::Timer {
            timer: Timer::Recovery,
            after_ms,
        } => Some(*after_ms),
        _ => None,
    });
    let gap = gap.unwrap_or_else(|| panic!("the recovery goes on: {answered:?}"));
    // A starts again: it is not parked behind the recovery for B's reset.
    let (parked, told) = pool.register(of_model("a", "t-a", "opus"), now);
    assert!(!parked, "{told:?}");
    assert_eq!(pool.waiting(), vec!["b".to_string()]);
    let mut fresh = pool.clone();
    // Nor is it stopped by the passes that follow, and the selector is asked for B's
    // model alone. B goes on at its own reset.
    let only_b = Effect::Ask {
        models: vec!["sonnet".to_string()],
    };
    let (mut now, mut after) = (now, gap);
    let back = loop {
        now += after;
        assert_eq!(
            pool.fired(Timer::Recovery, now),
            vec![only_b.clone()],
            "{now}"
        );
        let answered = pool.answered(Verdict::NoAccount, now);
        let [Effect::Timer { after_ms, .. }] = answered.as_slice() else {
            break answered;
        };
        after = *after_ms;
    };
    assert_eq!(back, vec![resume("b")]);
    assert_eq!(now, sonnet);
    assert!(!pool.recovering() && pool.waiting().is_empty());
    // A new failure of A's on its account, while the recovery still waits for B: it is
    // taken up again for the next reset its tool names, and waits with B.
    let week = now + 2 * 86_400_000;
    let (taken, did) = fresh.request("a", "t-a", true, false, opus);
    assert!(taken);
    assert_eq!(
        did,
        vec![Effect::Pause {
            agent: "a".to_string()
        }]
    );
    fresh.out_until("a", "t-a", week, opus);
    assert_eq!(fresh.waiting(), vec!["a".to_string(), "b".to_string()]);
    let stood = fresh.stood(opus);
    assert!(stood.get("released_at_reset").is_none(), "{stood}");
    let next = opus + gap;
    let stops = fresh.fired(Timer::Recovery, next);
    assert_eq!(stops.first(), Some(&stop("a")), "{stops:?}");
    let both = Effect::Ask {
        models: vec!["opus".to_string(), "sonnet".to_string()],
    };
    assert_eq!(fresh.stopped("a", next), vec![both]);
}

#[test]
fn after_a_restart_a_turn_let_go_at_its_reset_waits_its_own_half_hour_at_most() {
    // A was let go at its reset two hours in and runs; B waits for its reset at five
    // hours. The Host restarts: what it keeps of the pool's memory is the recovery B
    // waited in, taken up with B's turn and reset. A's turn, found running, is parked
    // with B and stopped. It waits no longer than its own half hour from then, not for
    // B's reset, and is not parked again after.
    let hour = 3_600_000;
    let (opus, sonnet) = (2 * hour, 5 * hour);
    let start = opus + 5 * RECHECK_MS;
    let mut pool = Pool::new();
    let (taken, _) = pool.carried(true, 0, &["b".to_string()], start);
    assert!(taken);
    assert!(pool.register(of_model("b", "t-b", "sonnet"), start).0);
    pool.out_until("b", "t-b", sonnet, start);
    assert!(pool.register(of_model("a", "t-a", "opus"), start).0);
    let asked = Effect::Ask {
        models: vec!["opus".to_string(), "sonnet".to_string()],
    };
    assert_eq!(pool.fired(Timer::Recovery, start), vec![asked]);
    let (answered, now) = no_account_until_one_goes_on(&mut pool, start);
    assert_eq!(now, start + MAX_PARK_MS);
    assert_eq!(answered.first(), Some(&resume("a")), "{answered:?}");
    assert!(!pool.register(of_model("a", "t-a", "opus"), now).0);
    assert!(!pool.request("a", "t-a", true, false, now).0);
    assert_eq!(pool.waiting(), vec!["b".to_string()]);
}

#[test]
fn a_pass_goes_on_when_every_running_turn_has_stopped() {
    let mut pool = stopping();
    assert_eq!(pool.stopped("a", 1_000), vec![]);
    assert!(pool.checking() && !pool.parked("b", "t-b") && pool.parked("a", "t-a"));
    // A timer that comes due meanwhile begins no second pass.
    assert_eq!(pool.fired(Timer::Recovery, 2_000), vec![]);
    assert_eq!(pool.fired(Timer::Held(1), 2_000), vec![]);
    let asked = Effect::Ask {
        models: vec!["m1".to_string()],
    };
    assert_eq!(pool.stopped("b", 3_000), vec![asked]);
    assert_eq!(
        pool.answered(Verdict::All, 9_000),
        vec![resume("a"), resume("b")]
    );
    assert!(!pool.checking() && !pool.recovering() && pool.waiting().is_empty());
}

#[test]
fn a_turn_its_user_stops_while_the_pass_waits_for_it_is_not_waited_for() {
    let mut pool = stopping();
    assert_eq!(pool.stopped("a", 1_000), vec![]);
    let asked = Effect::Ask {
        models: vec!["m1".to_string()],
    };
    assert_eq!(pool.disown("b", 2_000), vec![asked]);
    assert_eq!(pool.answered(Verdict::All, 3_000), vec![resume("a")]);
    assert!(!pool.recovering());
}

#[test]
fn every_turn_stopped_by_its_user_while_the_pass_waits_ends_the_recovery() {
    let mut pool = stopping();
    assert_eq!(pool.disown("a", 1_000), vec![]);
    assert_eq!(pool.disown("b", 1_000), vec![]);
    assert!(!pool.checking() && !pool.recovering());
    assert_eq!(pool.parked_since_ms(), None);
}

#[test]
fn a_turn_that_ends_by_itself_while_the_pass_waits_for_it_is_not_waited_for() {
    let mut pool = stopping();
    assert_eq!(pool.stopped("a", 1_000), vec![]);
    let asked = Effect::Ask {
        models: vec!["m1".to_string()],
    };
    // It was over before the stop reached it.
    assert_eq!(pool.discard("b", "t-b", 2_000), vec![asked]);
    assert_eq!(pool.answered(Verdict::All, 3_000), vec![resume("a")]);
}

#[test]
fn a_turn_that_takes_the_place_of_one_the_pass_waits_for_waits_with_the_rest() {
    let mut pool = stopping();
    assert_eq!(pool.stopped("a", 1_000), vec![]);
    // The agent's turn is replaced by a new one: that one is parked before it starts.
    let (waits, did) = pool.register(starting("b", "t-next"), 2_000);
    let paused = Effect::Pause {
        agent: "b".to_string(),
    };
    let asked = Effect::Ask {
        models: vec!["m1".to_string()],
    };
    assert!(waits);
    assert_eq!(did, vec![paused, asked]);
    assert_eq!(
        pool.answered(Verdict::All, 3_000),
        vec![resume("a"), resume("b")]
    );
}

#[test]
fn a_turn_that_does_not_stop_in_time_leaves_the_others_waiting_for_a_later_pass() {
    let mut pool = stopping();
    assert_eq!(pool.stopped("a", 1_000), vec![]);
    // The wait for the stops is over, and b still runs: nobody is asked.
    let later = Effect::Timer {
        timer: Timer::Recovery,
        after_ms: RECHECK_MS,
    };
    assert_eq!(pool.fired(Timer::Stops, STOP_WAIT_MS), vec![later]);
    assert!(!pool.checking() && pool.recovering());
    // The next pass stops what still runs, and waits again.
    let again = pool.fired(Timer::Recovery, STOP_WAIT_MS + RECHECK_MS);
    assert_eq!(again[0], stop("b"));
    let asked = Effect::Ask {
        models: vec!["m1".to_string()],
    };
    assert_eq!(
        pool.stopped("b", STOP_WAIT_MS + RECHECK_MS + 1),
        vec![asked]
    );
    // A timer for stops that is no longer waited for does nothing.
    assert_eq!(
        pool.fired(Timer::Stops, STOP_WAIT_MS + RECHECK_MS + 2),
        vec![]
    );
    assert!(pool.checking());
}

#[test]
fn turns_that_never_stop_are_let_go_at_the_half_hour_all_the_same() {
    let mut pool = stopping();
    let did = pool.fired(Timer::Stops, MAX_PARK_MS);
    assert_eq!(did, vec![resume("a"), resume("b")]);
    assert!(!pool.recovering() && !pool.checking());
}

#[test]
fn an_answer_nobody_asked_for_changes_nothing() {
    let mut pool = Pool::new();
    assert_eq!(pool.answered(Verdict::All, 0), vec![]);
    let mut pool = stopping();
    assert_eq!(pool.answered(Verdict::NoAccount, 0), vec![]);
    assert!(pool.checking() && pool.recovering());
    assert_eq!(pool.parked_since_ms(), Some(0));
}
