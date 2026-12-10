use clarp_actor::LiveStatus;
use clarp_kernel::turn::{Activity, Origin, Parked, TurnId};

use super::*;

const NOW: i64 = 1_900_000_000_000;

fn idle() -> Status {
    Status {
        moved: None,
        live: None,
        last: None,
        interrupted_since_ms: None,
        waiting: Vec::new(),
        queue_depth: 0,
        listed_queue_depth: 0,
        paused: false,
        queue_revision: 0,
        stop_generation: 0,
        head_revision: 0,
        backend_session: None,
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

fn running(started_at_ms: i64) -> LiveStatus {
    LiveStatus {
        turn: TurnId(1),
        message_id: "m-1".into(),
        client_id: "c-1".into(),
        trace_id: None,
        origin: Origin::User,
        from_queue: false,
        starting: false,
        activity: Activity::Thinking,
        started_at_ms,
        moved_at_ms: started_at_ms,
        tool_count: 0,
        tools: Vec::new(),
        stopping: false,
        parked: None,
        handoff_retry: None,
        held_for_an_account: false,
        waits_for_its_model: None,
        failed_attempts: 0,
        waits_for_the_network: false,
        network_retry_at_ms: None,
    }
}

fn parked(wait: Wait, kind: &str, since_ms: i64) -> Parked {
    Parked {
        id: TurnId(1),
        message_seq: 1,
        origin: Origin::User,
        accepted_at_ms: since_ms - 10_000,
        started_at_ms: since_ms - 10_000,
        attempts: 1,
        backend_session: None,
        tool_count: 0,
        wait,
        kind: kind.into(),
        reason: String::new(),
        since_ms,
        ran: true,
        account: Default::default(),
        offline: 0,
    }
}

fn decided(status: &Status, quota: &Value, alive: Option<i64>) -> Availability {
    waiting(status, quota, alive, Waits::default())
}

/// As [`decided`], with what keeps a message of the owner's waiting.
fn waiting(
    status: &Status,
    quota: &Value,
    alive: Option<i64>,
    owner_waits: Waits,
) -> Availability {
    decide(&Facts {
        owner_waits,
        status,
        broken: None,
        backend_quota: quota,
        bound: false,
        spare_seat: false,
        last_alive_ms: alive,
        start_ms: START_DEFAULT_MS,
        created_at_ms: 5,
        host_started_ms: 7,
        now_ms: NOW,
    })
}

fn shown_of(availability: &Availability) -> (&'static str, String, usize) {
    (
        availability.state,
        availability.text.clone(),
        availability.queue_ahead,
    )
}

#[test]
fn ordinary_work_keeps_nobody_waiting_and_only_a_turn_the_owner_cannot_reach_says_why() {
    let ok = decided(&idle(), &Value::Null, None);
    assert_eq!((ok.state, ok.text.as_str(), ok.since_ms), ("ok", "", 5));
    assert_eq!(ok.to_json()["back_at_ms"], Value::Null);
    // A healthy turn at work, with other agents' messages queued behind it: the owner's
    // send is read in or takes the turn's place. Nothing replaces the preview.
    let mut status = idle();
    status.live = Some(running(NOW - 1_000));
    status.queue_depth = 25;
    let working = decided(&status, &Value::Null, Some(NOW - 500));
    assert_eq!(
        (
            working.state,
            working.text.as_str(),
            working.queue_ahead,
            working.back_at_ms
        ),
        ("ok", "", 0, None)
    );
    let ahead = |ahead| Waits { why: None, ahead };
    assert_eq!(
        waiting(&status, &Value::Null, None, ahead(2)).to_json()["queue_ahead"],
        0,
        "nothing keeps him waiting, so nothing is ahead of him"
    );
    // A turn that can neither take his word now nor be cut: what it waits for, and what
    // truly runs before it, not the raw queue.
    let blocked = |why, ahead| Waits {
        why: Some(why),
        ahead,
    };
    let compacting = waiting(
        &status,
        &Value::Null,
        Some(NOW - 500),
        blocked(Why::Compacting, 0),
    );
    assert_eq!(
        (
            compacting.state,
            compacting.text.as_str(),
            compacting.queue_ahead,
            compacting.since_ms,
            compacting.back_at_ms
        ),
        ("busy", "Compacting", 0, NOW - 1_000, None)
    );
    assert_eq!(compacting.last_alive_ms, Some(NOW - 500));
    let one = waiting(&status, &Value::Null, None, blocked(Why::Goal, 1));
    assert_eq!(
        (one.text.as_str(), one.queue_ahead),
        ("Working on its goal · 1 message ahead of you", 1)
    );
    let two = waiting(&status, &Value::Null, None, blocked(Why::Moving, 2));
    assert_eq!(
        (two.text.as_str(), two.queue_ahead),
        ("Moving to another backend · 2 messages ahead of you", 2)
    );
    // A move that holds the queue keeps him waiting while nothing runs.
    let held = waiting(&idle(), &Value::Null, None, blocked(Why::Moving, 0));
    assert_eq!(
        (held.state, held.text.as_str(), held.since_ms),
        ("busy", "Moving to another backend", 5)
    );
    // The row takes what the Host's setting says now: under `after_turn` his message waits
    // for the turn by his own choice, which is no reason the agent cannot answer.
    let read = OwnerWaits {
        steer: Some(Why::Compacting),
        after_turn: None,
        take_over: Some(Why::Compacting),
        ahead: 1,
    };
    assert_eq!(read.under(WhileBusy::Steer), blocked(Why::Compacting, 1));
    assert_eq!(read.under(WhileBusy::TakeOver), blocked(Why::Compacting, 1));
    let chosen = read.under(WhileBusy::AfterTurn);
    assert_eq!(chosen, ahead(1));
    assert_eq!(
        shown_of(&waiting(&status, &Value::Null, None, chosen)),
        ("ok", String::new(), 0)
    );
    // Only the turns that cannot be cut are named; any other is not guessed at.
    use clarp_kernel::turn::{COMPACTION, TRANSIT_SUMMARY};
    let trigger = |name: &str| Origin::Trigger { name: name.into() };
    assert_eq!(Why::uncut(&trigger(COMPACTION)), Some(Why::Compacting));
    assert_eq!(Why::uncut(&trigger(TRANSIT_SUMMARY)), Some(Why::Moving));
    assert_eq!(Why::uncut(&Origin::NativeGoal), Some(Why::Goal));
    assert_eq!(Why::uncut(&Origin::User), None);
    assert_eq!(Why::uncut(&trigger("schedule")), None);
}

#[test]
fn a_running_turn_is_unresponsive_after_three_minutes_of_silence() {
    let mut status = idle();
    status.live = Some(running(NOW - 600_000));
    let quiet = NOW - UNRESPONSIVE_AFTER_MS;
    let shown = decided(&status, &Value::Null, Some(quiet));
    assert_eq!(
        (shown.state, shown.text.as_str()),
        ("unresponsive", "Not responding")
    );
    assert_eq!((shown.last_alive_ms, shown.since_ms), (Some(quiet), NOW));
    let just = decided(&status, &Value::Null, Some(quiet + 1));
    assert_eq!(just.state, "ok");
    if let Some(live) = status.live.as_mut() {
        live.activity = Activity::Tool {
            name: "Bash".into(),
        };
    }
    assert_eq!(
        decided(&status, &Value::Null, Some(quiet)).state,
        "unresponsive"
    );
}

#[test]
fn an_account_wait_is_a_usage_limit_or_a_switch_by_what_the_pool_said() {
    let mut status = idle();
    let mut live = running(NOW - 60_000);
    let reset = NOW + 3_600_000;
    let wait = Wait::Account {
        until_ms: NOW + 9_000_000,
        resets_at_ms: Some(reset),
    };
    live.parked = Some(parked(wait, failures::USAGE_LIMIT, NOW - 30_000));
    status.live = Some(live.clone());
    // Seven wait, three of them before the owner's word.
    status.queue_depth = 7;
    let three_ahead = Waits {
        why: None,
        ahead: 3,
    };
    let limit = waiting(&status, &Value::Null, None, three_ahead);
    assert_eq!(
        (
            limit.state,
            limit.text.as_str(),
            limit.since_ms,
            limit.back_at_ms
        ),
        ("usage_limit", "Usage limit", NOW - 30_000, Some(reset))
    );
    assert_eq!(limit.queue_ahead, 3);
    // No reset named: another seat takes the turn, the Host is moving it.
    let wait = Wait::Account {
        until_ms: NOW + 9_000_000,
        resets_at_ms: None,
    };
    live.parked = Some(parked(wait, failures::USAGE_LIMIT, NOW - 30_000));
    status.live = Some(live.clone());
    let switching = decided(&status, &Value::Null, None);
    assert_eq!(
        (
            switching.state,
            switching.text.as_str(),
            switching.back_at_ms
        ),
        ("switching_account", "Switching account (usage limit)", None)
    );
    // ...unless the row says the account is used up with no seat to move to.
    let used_up = json!({"state": "exhausted", "resets_at": "2030-03-17T19:00:00Z"});
    let limit = decided(&status, &used_up, None);
    assert_eq!(limit.state, "usage_limit");
    assert_eq!(
        limit.back_at_ms,
        clarp_kernel::quota::from_text("2030-03-17T19:00:00Z")
    );
    // A sign-in that ran out.
    live.parked = Some(parked(wait_for_sign_in(), failures::AUTH, NOW - 1_000));
    status.live = Some(live);
    let signing = decided(&status, &Value::Null, None);
    assert_eq!(signing.text, "Switching account (sign-in)");
}

fn wait_for_sign_in() -> Wait {
    Wait::Account {
        until_ms: NOW + 600_000,
        resets_at_ms: None,
    }
}

fn refused(kind: &str, reason: &str, ended_at_ms: i64) -> Status {
    let mut status = idle();
    status.last = Some(clarp_kernel::turn::Settled {
        id: TurnId(1),
        message_seq: 1,
        origin: Origin::User,
        outcome: Outcome::Failed {
            reason: reason.into(),
            kind: kind.into(),
        },
        accepted_at_ms: ended_at_ms - 5_000,
        started_at_ms: Some(ended_at_ms - 4_000),
        ended_at_ms,
        tool_count: 0,
        attempts: 1,
        account_waits: 0,
        never_ran: false,
    });
    status
}

#[test]
fn a_turn_that_ended_on_a_usage_limit_shows_the_limit_whatever_its_tool() {
    // A tool the Host keeps no pool of ends the turn failed with the kind.
    let status = refused(failures::USAGE_LIMIT, "Usage limit reached", NOW - 60_000);
    let limit = decided(&status, &Value::Null, None);
    assert_eq!(
        (
            limit.state,
            limit.text.as_str(),
            limit.since_ms,
            limit.back_at_ms
        ),
        ("usage_limit", "Usage limit", NOW - 60_000, None)
    );
    // With the reset where the Host's reading of the tool's account has one.
    let used_up = json!({"state": "exhausted", "resets_at": "2030-03-17T19:00:00Z"});
    let limit = decided(&status, &used_up, None);
    assert_eq!(
        (limit.state, limit.since_ms, limit.back_at_ms),
        (
            "usage_limit",
            NOW - 60_000,
            clarp_kernel::quota::from_text("2030-03-17T19:00:00Z")
        )
    );
    // A log from before the kind was kept is read by its words.
    let words = "You've hit your usage limit. Try again later.";
    let older = refused("", words, NOW - 60_000);
    let expected = if failures::classify_error(words) == failures::USAGE_LIMIT {
        "usage_limit"
    } else {
        "ok"
    };
    assert_eq!(decided(&older, &Value::Null, None).state, expected);
    // Another failure says nothing of the account.
    let other = refused("stalled", "the tool stalled", NOW - 60_000);
    assert_eq!(decided(&other, &Value::Null, None).state, "ok");
    // Long after, with no reset known, the next turn tells again.
    let old = refused(
        failures::USAGE_LIMIT,
        "Usage limit reached",
        NOW - REFUSAL_SHOWN_MS,
    );
    assert_eq!(decided(&old, &Value::Null, None).state, "ok");
    // Where another seat has room, the Host moves the tool to it: a switch, for a while.
    let switch = |ended_at_ms: i64| {
        decide(&Facts {
            owner_waits: Waits::default(),
            status: &refused(failures::USAGE_LIMIT, "Usage limit reached", ended_at_ms),
            broken: None,
            backend_quota: &Value::Null,
            bound: false,
            spare_seat: true,
            last_alive_ms: None,
            start_ms: START_DEFAULT_MS,
            created_at_ms: 5,
            host_started_ms: 7,
            now_ms: NOW,
        })
    };
    let switching = switch(NOW - 10_000);
    assert_eq!(
        (switching.state, switching.text.as_str()),
        ("switching_account", "Switching account (usage limit)")
    );
    assert_eq!(switch(NOW - SWITCH_SHOWN_MS).state, "ok");
}

#[test]
fn an_idle_agent_whose_account_is_used_up_with_no_seat_left_cannot_answer() {
    let used_up = json!({
        "state": "exhausted",
        "resets_at": "2030-03-17T19:00:00Z",
        "observed_at": "2030-03-17T17:45:40Z",
    });
    let limit = decided(&idle(), &used_up, None);
    assert_eq!(limit.state, "usage_limit");
    assert_eq!(
        limit.since_ms,
        clarp_kernel::quota::from_text("2030-03-17T17:45:40Z").unwrap()
    );
    // Near a limit is advice, not a reason it cannot answer; a bound agent has no account.
    let near = json!({"state": "near", "resets_at": "2030-03-17T19:00:00Z"});
    assert_eq!(decided(&idle(), &near, None).state, "ok");
    let bound = decide(&Facts {
        owner_waits: Waits::default(),
        status: &idle(),
        broken: None,
        backend_quota: &used_up,
        bound: true,
        spare_seat: false,
        last_alive_ms: None,
        start_ms: START_DEFAULT_MS,
        created_at_ms: 5,
        host_started_ms: 7,
        now_ms: NOW,
    });
    assert_eq!(bound.state, "ok");
}

#[test]
fn a_process_that_starts_again_is_restarting_with_its_expected_return() {
    let mut status = idle();
    let mut live = running(NOW - 60_000);
    let wait = Wait::Retry {
        until_ms: NOW + 5_000,
        resume: true,
    };
    live.parked = Some(parked(wait, "stalled", NOW - 2_000));
    status.live = Some(live.clone());
    let waiting = decided(&status, &Value::Null, None);
    assert_eq!(
        (waiting.state, waiting.text.as_str(), waiting.back_at_ms),
        (
            "restarting",
            "Restarting",
            Some(NOW + 5_000 + START_DEFAULT_MS)
        )
    );
    live.parked = None;
    live.starting = true;
    live.failed_attempts = 1;
    live.moved_at_ms = NOW - 3_000;
    status.live = Some(live.clone());
    let starting = decided(&status, &Value::Null, None);
    assert_eq!(
        (starting.state, starting.since_ms, starting.back_at_ms),
        (
            "restarting",
            NOW - 3_000,
            Some(NOW - 3_000 + START_DEFAULT_MS)
        )
    );
    // A turn's first start is ordinary work, not a restart.
    live.failed_attempts = 0;
    status.live = Some(live);
    assert_eq!(decided(&status, &Value::Null, None).state, "ok");
    // An agent being opened after the Host started; one made since is not restarting.
    let opening = |created_at_ms: i64| {
        decide(&Facts {
            owner_waits: Waits::default(),
            status: &idle(),
            broken: Some(crate::agent::OPENING),
            backend_quota: &Value::Null,
            bound: false,
            spare_seat: false,
            last_alive_ms: None,
            start_ms: START_DEFAULT_MS,
            created_at_ms,
            host_started_ms: 7,
            now_ms: NOW,
        })
    };
    let reopened = opening(5);
    assert_eq!((reopened.state, reopened.since_ms), ("restarting", 7));
    assert_eq!(opening(8).state, "ok");
}

#[test]
fn a_tools_start_is_estimated_from_its_own_last_starts() {
    assert_eq!(start_estimate("test-tool-a"), START_DEFAULT_MS);
    for took in [4_000, 6_000, 5_000] {
        started("test-tool-a", took);
    }
    assert_eq!(start_estimate("test-tool-a"), 5_000);
}

struct Dir(std::path::PathBuf);

impl Dir {
    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for Dir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

#[test]
fn a_restart_is_measured_from_the_stop_to_the_next_start() {
    let dir = std::env::temp_dir().join(format!("clarp-availability-{}", crate::ids::hex(6)));
    std::fs::create_dir_all(&dir).unwrap();
    let dir = Dir(dir);
    let first = host_updating(NOW, restart_estimate(dir.path()));
    assert_eq!(first["type"], "host-updating");
    assert_eq!(first["text"], "Host updating");
    assert_eq!(first["back_at_ms"], NOW + RESTART_DEFAULT_MS);
    record_stopped(dir.path(), NOW);
    host_started(dir.path(), NOW + 12_000);
    let second = host_updating(NOW + 100_000, restart_estimate(dir.path()));
    assert_eq!(second["back_at_ms"], NOW + 100_000 + 12_000);
    // A stop of an hour was no restart: the measure stays.
    record_stopped(dir.path(), NOW + 100_000);
    host_started(dir.path(), NOW + 100_000 + 3_600_000);
    let third = host_updating(NOW + 200_000, restart_estimate(dir.path()));
    assert_eq!(third["back_at_ms"], NOW + 200_000 + 12_000);
}

#[test]
fn sweep_deadlines_idle_when_all_agents_are_ok_and_track_future_transitions() {
    let ok = decided(&idle(), &Value::Null, None);
    assert_eq!(next_future_transition_ms(&ok, false, None, NOW), None);

    let mut deadlines = HashMap::new();
    assert_eq!(next_sweep_wait(&deadlines, NOW), IDLE_SWEEP_CAP);

    // A live turn transitions to unresponsive at last_alive + UNRESPONSIVE_AFTER_MS.
    let mut status = idle();
    status.live = Some(running(NOW - 30_000));
    let live_ok = decided(&status, &Value::Null, Some(NOW - 20_000));
    let due = next_future_transition_ms(&live_ok, true, Some(NOW - 20_000), NOW);
    assert_eq!(due, Some(NOW - 20_000 + UNRESPONSIVE_AFTER_MS));
    deadlines.insert("a".into(), due.unwrap());
    assert_eq!(next_sweep_wait(&deadlines, NOW), Duration::from_secs(160));

    // Already-elapsed back_at_ms must not spin.
    let past_restart = at_state(
        "restarting",
        "Restarting".into(),
        NOW - 30_000,
        Some(NOW - 5_000),
        0,
    );
    assert_eq!(
        next_future_transition_ms(&past_restart, false, None, NOW),
        None
    );
}
