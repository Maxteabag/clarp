use super::*;

fn failed(kind: &str, attempt: u32) -> Failed<'_> {
    Failed {
        kind,
        attempt,
        account_waits: 0,
        offline: 0,
        account_wait_since_ms: None,
        nothing_done: false,
        busy: false,
        in_call: false,
        resets_at_ms: None,
        now_ms: 10_000,
    }
}

#[test]
fn a_busy_provider_is_waited_for_on_the_same_account_and_the_work_goes_on() {
    for accounts in [Accounts::None, Accounts::Follow, Accounts::Select] {
        let busy = |attempt, nothing_done| Failed {
            busy: true,
            nothing_done,
            ..failed(failures::TRANSIENT, attempt)
        };
        for nothing_done in [true, false] {
            // Nothing of the turn happened: asked the same again. Something did: it goes on.
            let resume = !nothing_done;
            assert_eq!(
                after_failed_attempt(busy(1, nothing_done), accounts),
                Next::Retry {
                    after_ms: 30_000,
                    resume
                }
            );
            assert_eq!(
                after_failed_attempt(busy(2, nothing_done), accounts),
                Next::Retry {
                    after_ms: 60_000,
                    resume
                }
            );
            assert_eq!(
                after_failed_attempt(busy(3, nothing_done), accounts),
                Next::Fail
            );
        }
        // A call's listener is not kept in silence; and a failure whose words do not
        // say the provider is busy ends as before.
        let calling = Failed {
            in_call: true,
            ..busy(1, true)
        };
        assert_eq!(after_failed_attempt(calling, accounts), Next::Fail);
        assert_eq!(
            after_failed_attempt(failed(failures::TRANSIENT, 1), accounts),
            Next::Fail
        );
    }
}

#[test]
fn a_turn_taken_up_after_a_busy_provider_goes_on_from_where_it_stands() {
    let told = continue_prompt("count the files");
    assert!(told.starts_with("<clarp-turn-resumed>\n"));
    assert!(told.contains("or the connection to it was lost"));
    assert!(told.ends_with("\nOriginal request:\ncount the files\n</clarp-turn-resumed>"));
    assert!(told.contains("do not repeat work or external actions already completed"));
}

#[test]
fn a_calls_failure_that_passes_is_tried_three_times_in_all() {
    for accounts in [Accounts::None, Accounts::Follow, Accounts::Select] {
        for kind in [failures::CONNECTION, failures::TIMEOUT] {
            let calling = |attempt| Failed {
                in_call: true,
                ..failed(kind, attempt)
            };
            assert_eq!(
                after_failed_attempt(calling(1), accounts),
                Next::Retry {
                    after_ms: 1_000,
                    resume: false
                }
            );
            assert_eq!(
                after_failed_attempt(calling(2), accounts),
                Next::Retry {
                    after_ms: 2_000,
                    resume: false
                }
            );
            assert_eq!(after_failed_attempt(calling(3), accounts), Next::Fail);
            assert_eq!(after_failed_attempt(calling(4), accounts), Next::Fail);
            // An attempt that has no number was none.
            assert_eq!(after_failed_attempt(calling(0), accounts), Next::Fail);
        }
    }
}

#[test]
fn a_connection_that_fails_makes_the_turn_wait_for_the_network_on_any_host() {
    for accounts in [Accounts::None, Accounts::Follow, Accounts::Select] {
        for kind in [failures::CONNECTION, failures::TIMEOUT] {
            // However often it was tried: whether the network is there says what follows.
            for attempt in [1, 2, 3, 9] {
                for nothing_done in [true, false] {
                    let failure = Failed {
                        nothing_done,
                        ..failed(kind, attempt)
                    };
                    assert_eq!(
                        after_failed_attempt(failure, accounts),
                        Next::Network {
                            until_ms: 10_000 + NETWORK_WAIT_MOST_MS,
                            resume: !nothing_done
                        },
                        "{kind}, attempt {attempt}"
                    );
                }
            }
            assert_eq!(after_failed_attempt(failed(kind, 0), accounts), Next::Fail);
        }
    }
}

fn checked(up: bool, attempt: u32) -> Checked {
    Checked {
        up,
        timed_out: false,
        was_gone: false,
        attempt,
        account_waits: 0,
        offline: 0,
        until_ms: 10_000 + NETWORK_WAIT_MOST_MS,
        resume: true,
        now_ms: 10_000,
    }
}

#[test]
fn a_turn_whose_network_is_gone_waits_for_it_and_goes_on_when_it_is_back() {
    // Gone: checked again in five seconds.
    assert_eq!(
        after_network_check(checked(false, 1)),
        Next::Offline {
            check_at_ms: 15_000
        }
    );
    // Back after it was gone: tried again at once. A turn that had begun its work goes
    // on from where it stands; one that had done nothing is asked again.
    for resume in [true, false] {
        let back = Checked {
            was_gone: true,
            resume,
            now_ms: 400_000,
            ..checked(true, 1)
        };
        assert_eq!(
            after_network_check(back),
            Next::Retry {
                after_ms: 0,
                resume
            }
        );
    }
    // However often the network was gone before: each time it is back the turn goes on.
    let often = Checked {
        was_gone: true,
        offline: 7,
        ..checked(true, 8)
    };
    assert_eq!(
        after_network_check(often),
        Next::Retry {
            after_ms: 0,
            resume: true
        }
    );
}

#[test]
fn a_turn_waits_a_quarter_of_an_hour_for_the_network_and_then_says_it_was_gone() {
    assert_eq!(NETWORK_WAIT_MOST_MS, 15 * 60_000);
    let until_ms = 10_000 + NETWORK_WAIT_MOST_MS;
    let (mut now, mut checks) = (10_000, 0);
    loop {
        let next = after_network_check(Checked {
            was_gone: checks > 0,
            now_ms: now,
            ..checked(false, 1)
        });
        match next {
            Next::Offline { check_at_ms } => {
                assert!(check_at_ms > now && check_at_ms <= until_ms);
                now = check_at_ms;
                checks += 1;
            }
            Next::NetworkGone => break,
            other => panic!("{other:?}"),
        }
    }
    assert_eq!(now, until_ms, "it ends at the wait's end, and not before");
    assert_eq!(checks, 180, "every five seconds for a quarter of an hour");
    // The network back at the last moment still lets it go on.
    let back = Checked {
        was_gone: true,
        now_ms: until_ms,
        ..checked(true, 1)
    };
    assert_eq!(
        after_network_check(back),
        Next::Retry {
            after_ms: 0,
            resume: true
        }
    );
}

#[test]
fn a_connection_that_fails_while_the_network_is_there_is_tried_for_a_minute() {
    let mut waits = Vec::new();
    for attempt in 1.. {
        match after_network_check(checked(true, attempt)) {
            Next::Retry { after_ms, resume } => {
                assert!(resume);
                waits.push(after_ms);
            }
            Next::Fail => break,
            other => panic!("{other:?}"),
        }
    }
    assert_eq!(waits, vec![2_000, 4_000, 8_000, 16_000, 30_000]);
    assert_eq!(waits.iter().sum::<i64>(), 60_000, "a minute in all");
    // Waits for an account and attempts after the network came back are no tries
    // against a bad line.
    let later = Checked {
        account_waits: 2,
        offline: 3,
        ..checked(true, 6)
    };
    assert_eq!(
        after_network_check(later),
        Next::Retry {
            after_ms: 2_000,
            resume: true
        }
    );
    assert_eq!(after_network_check(checked(true, 0)), Next::Fail);
}

#[test]
fn a_timeout_while_the_network_is_there_is_tried_three_times_and_waits_for_it_when_gone() {
    let timeout = |up, attempt| Checked {
        timed_out: true,
        ..checked(up, attempt)
    };
    // There: three attempts in all, a second and then two apart, as before.
    assert_eq!(
        after_network_check(timeout(true, 1)),
        Next::Retry {
            after_ms: 1_000,
            resume: true
        }
    );
    assert_eq!(
        after_network_check(timeout(true, 2)),
        Next::Retry {
            after_ms: 2_000,
            resume: true
        }
    );
    assert_eq!(after_network_check(timeout(true, 3)), Next::Fail);
    // Gone: it waits for the network as a connection does, and goes on when it is back,
    // and that attempt uses none of the three.
    assert_eq!(
        after_network_check(timeout(false, 3)),
        Next::Offline {
            check_at_ms: 15_000
        }
    );
    let back = Checked {
        was_gone: true,
        ..timeout(true, 3)
    };
    assert_eq!(
        after_network_check(back),
        Next::Retry {
            after_ms: 0,
            resume: true
        }
    );
    let after_it = Checked {
        offline: 1,
        ..timeout(true, 3)
    };
    assert_eq!(
        after_network_check(after_it),
        Next::Retry {
            after_ms: 2_000,
            resume: true
        }
    );
}

#[test]
fn a_connection_failure_never_waits_for_an_account() {
    for accounts in [Accounts::None, Accounts::Follow, Accounts::Select] {
        for kind in [failures::CONNECTION, failures::TIMEOUT] {
            for in_call in [true, false] {
                let next = after_failed_attempt(
                    Failed {
                        in_call,
                        ..failed(kind, 1)
                    },
                    accounts,
                );
                assert!(
                    !matches!(next, Next::Account { .. } | Next::Pool { .. }),
                    "{next:?}"
                );
            }
        }
    }
}

#[test]
fn every_other_failure_ends_the_turn_on_a_host_that_waits_for_no_account() {
    for kind in [
        failures::TRANSIENT,
        failures::INTERRUPTED,
        failures::USAGE_LIMIT,
        failures::AUTH,
        failures::ACCOUNT_PLAN,
        failures::PROMPT_TOO_LONG,
        failures::RUNNER_EXIT,
        failures::NOT_STARTED,
        failures::UNKNOWN,
        failures::CLEAN,
        "a kind nobody has heard of",
    ] {
        assert_eq!(
            after_failed_attempt(failed(kind, 1), Accounts::None),
            Next::Fail,
            "{kind}"
        );
    }
    // A conversation too long for its model fits no better asked again, also where the
    // turn has done nothing yet.
    for accounts in [Accounts::None, Accounts::Follow, Accounts::Select] {
        let untouched = Failed {
            nothing_done: true,
            ..failed(failures::PROMPT_TOO_LONG, 1)
        };
        assert_eq!(after_failed_attempt(untouched, accounts), Next::Fail);
    }
    // And where one is waited for, a plan without the model still ends the turn: no
    // wait puts a model into a plan. Nor does any account make a conversation fit.
    for kind in [
        failures::ACCOUNT_PLAN,
        failures::TRANSIENT,
        failures::PROMPT_TOO_LONG,
        failures::RUNNER_EXIT,
    ] {
        assert_eq!(
            after_failed_attempt(failed(kind, 1), Accounts::Follow),
            Next::Fail,
            "{kind}"
        );
    }
}

#[test]
fn a_turn_whose_account_is_out_waits_longer_each_time_and_half_an_hour_in_all() {
    let mut now = 10_000;
    let (since, mut waits, mut tried) = (now, 0, Vec::new());
    loop {
        let next = after_failed_attempt(
            Failed {
                kind: failures::USAGE_LIMIT,
                attempt: waits + 1,
                account_waits: waits,
                offline: 0,
                account_wait_since_ms: (waits > 0).then_some(since),
                nothing_done: false,
                busy: false,
                in_call: false,
                resets_at_ms: None,
                now_ms: now,
            },
            Accounts::Follow,
        );
        let Next::Account { until_ms } = next else {
            assert_eq!(next, Next::Fail);
            break;
        };
        tried.push(until_ms - now);
        // The account is still out when the turn is tried.
        now = until_ms;
        waits += 1;
    }
    assert_eq!(
        tried,
        vec![60_000, 120_000, 240_000, 480_000, 480_000, 420_000],
        "a minute, then twice as long each time, eight minutes at most, and no longer \
         than half an hour in all"
    );
    assert_eq!(now - since, ACCOUNT_WAIT_MOST_MS);
    // A sign-in that ran out is waited for in the same way.
    assert_eq!(
        after_failed_attempt(failed(failures::AUTH, 1), Accounts::Follow),
        Next::Account { until_ms: 70_000 }
    );
}

#[test]
fn a_turn_whose_account_resets_at_a_time_it_was_told_waits_until_then_and_no_longer() {
    let hour = 3_600_000;
    let resets = |now_ms: i64, at: i64, waits: u32| Failed {
        account_waits: waits,
        account_wait_since_ms: (waits > 0).then_some(10_000),
        resets_at_ms: Some(at),
        now_ms,
        ..failed(failures::USAGE_LIMIT, waits + 1)
    };
    // Five hours away: the turn is tried a minute after the reset, not now and then.
    let at = 10_000 + 5 * hour;
    assert_eq!(
        after_failed_attempt(resets(10_000, at, 0), Accounts::Follow),
        Next::Account {
            until_ms: at + RESET_MARGIN_MS
        }
    );
    // Out again when it is tried, after it waited far longer than half an hour: it waits
    // for the next reset all the same.
    let later = at + RESET_MARGIN_MS;
    assert_eq!(
        after_failed_attempt(resets(later, later + 2 * hour, 3), Accounts::Follow),
        Next::Account {
            until_ms: later + 2 * hour + RESET_MARGIN_MS
        }
    );
    // A reset that is over, or one beyond a week, is waited for as a limit that said no
    // time: now and then, and half an hour in all.
    for at in [5_000 - RESET_MARGIN_MS, 10_000 + 9 * 24 * hour] {
        assert_eq!(
            after_failed_attempt(resets(10_000, at, 0), Accounts::Follow),
            Next::Account { until_ms: 70_000 },
            "{at}"
        );
    }
    // Said of a sign-in, a time is no reset.
    let auth = Failed {
        kind: failures::AUTH,
        ..resets(10_000, 10_000 + hour, 0)
    };
    assert_eq!(
        after_failed_attempt(auth, Accounts::Follow),
        Next::Account { until_ms: 70_000 }
    );
    // On a Host that waits for no account the turn ends at once, and on one that runs
    // the selector the pool says what follows.
    assert_eq!(
        after_failed_attempt(resets(10_000, at, 0), Accounts::None),
        Next::Fail
    );
    assert_eq!(
        after_failed_attempt(resets(10_000, at, 0), Accounts::Select),
        Next::Pool { plan: false }
    );
    // The turn's own wait in the pool lasts half an hour, or to the reset where that is
    // later.
    assert_eq!(pool_wait_until(None, 0), ACCOUNT_WAIT_MOST_MS);
    assert_eq!(pool_wait_until(Some(60_000), 0), ACCOUNT_WAIT_MOST_MS);
    assert_eq!(
        pool_wait_until(Some(5 * hour), 0),
        5 * hour + RESET_MARGIN_MS
    );
    assert_eq!(after_reset(Some(-RESET_MARGIN_MS), 0), None);
    assert_eq!(after_reset(Some(i64::MAX), 0), None);
}

#[test]
fn on_a_host_that_runs_the_selector_the_pool_says_what_follows_a_failure_on_an_account() {
    for kind in [failures::USAGE_LIMIT, failures::AUTH] {
        // However often the turn has waited: the pool keeps that count.
        for attempt in [1, 2, 9] {
            let next = after_failed_attempt(failed(kind, attempt), Accounts::Select);
            assert_eq!(
                next,
                Next::Pool { plan: false },
                "{kind}, attempt {attempt}"
            );
        }
    }
    // A plan that does not offer the model is the pool's to say as well, and it is told
    // that this is what it is.
    let next = after_failed_attempt(failed(failures::ACCOUNT_PLAN, 1), Accounts::Select);
    assert_eq!(next, Next::Pool { plan: true });
    for kind in [
        failures::TRANSIENT,
        failures::INTERRUPTED,
        failures::PROMPT_TOO_LONG,
        failures::RUNNER_EXIT,
        failures::NOT_STARTED,
        failures::UNKNOWN,
        failures::CLEAN,
    ] {
        let next = after_failed_attempt(failed(kind, 1), Accounts::Select);
        assert_eq!(next, Next::Fail, "{kind}");
    }
}

#[test]
fn waits_for_an_account_use_up_no_tries_against_a_bad_line() {
    // The third attempt of a turn that waited twice for an account is its first try
    // against this failure.
    let after_two_waits = Failed {
        kind: failures::CONNECTION,
        attempt: 3,
        account_waits: 2,
        offline: 0,
        account_wait_since_ms: Some(1_000),
        nothing_done: false,
        busy: false,
        in_call: true,
        resets_at_ms: None,
        now_ms: 500_000,
    };
    assert_eq!(
        after_failed_attempt(after_two_waits, Accounts::Follow),
        Next::Retry {
            after_ms: 1_000,
            resume: false
        }
    );
}

#[test]
fn a_turn_that_is_taken_up_again_is_told_so_in_the_python_hosts_words() {
    let first = resume_prompt("claude", "count the files", false);
    assert_eq!(
        first,
        "<clarp-account-recovery>\nClarp recovered from a claude account usage limit. \
         Continue the unfinished request from the existing conversation. Check the results \
         of interrupted operations before retrying them; do not repeat work or external \
         actions already completed. If the request is already complete, report that and \
         stop.\n\nOriginal request:\ncount the files\n</clarp-account-recovery>"
    );
    let again = resume_prompt("claude", "count the files", true);
    assert_eq!(
        again,
        "<clarp-account-recovery>\nThe account ran out again and Clarp has resumed this \
         turn once more. Carry on from where the conversation stands; check the results of \
         interrupted operations before retrying them. Nothing new is asked.\n\
         </clarp-account-recovery>"
    );
    assert_eq!(Accounts::by_name("follow"), Some(Accounts::Follow));
    assert_eq!(
        Accounts::by_name(Accounts::Select.name()),
        Some(Accounts::Select)
    );
    assert_eq!(
        Accounts::by_name(Accounts::None.name()),
        Some(Accounts::None)
    );
    assert_eq!(Accounts::by_name("lead"), None);
}
