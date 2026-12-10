use super::*;

use crate::agent::{Agent, AgentEvent};
use crate::turn::{Activity, Admission, Origin, Outcome, TurnEvent, TurnId};

fn turn(agent: &mut Agent, at: u64, id: u64, change: TurnEvent) {
    agent.at(at);
    agent
        .apply(&AgentEvent::Turn {
            turn: TurnId(id),
            change,
        })
        .unwrap();
}

fn accepted(id: u64, message_seq: u64, origin: Origin, admission: Admission) -> TurnEvent {
    TurnEvent::Accepted {
        turn: TurnId(id),
        message_seq,
        origin,
        admission,
        at_ms: 1_000,
        coordination: None,
        user_word: None,
    }
}

fn stopped_by(agent: &mut Agent, at: u64, by: &str, verified: bool) {
    agent.at(at);
    let by = by.to_string();
    let reason = String::new();
    let stop = AgentEvent::Paused {
        by,
        verified,
        reason,
        at_ms: 2_000,
    };
    agent.apply(&stop).unwrap();
}

fn paused(agent: &mut Agent, at: u64) {
    stopped_by(agent, at, "user", false);
}

fn told(agent: &mut Agent) -> Vec<(u64, bool, bool, u64, u64)> {
    let changed = agent.deliveries_mut().take();
    changed
        .iter()
        .map(|s| (s.turn, s.fenced, s.handed, s.rev, s.seq))
        .collect()
}

#[test]
fn a_send_is_handed_over_at_its_launch_and_fenced_by_the_users_stop_before_it() {
    let mut agent = Agent::new();
    let thinking = || TurnEvent::Moved {
        activity: Activity::Thinking,
        at_ms: 1_200,
    };
    let completed = || TurnEvent::Settled {
        outcome: Outcome::Completed,
        at_ms: 1_300,
    };
    // A send to an idle agent: admitted, and handed over when its tool is launched.
    turn(
        &mut agent,
        2,
        1,
        accepted(1, 1, Origin::User, Admission::Queue),
    );
    turn(
        &mut agent,
        3,
        1,
        TurnEvent::Started {
            at_ms: 1_100,
            takeover: None,
        },
    );
    assert_eq!(
        told(&mut agent),
        [
            (1, false, false, 1, revision(2, 0)),
            (1, false, true, 2, revision(3, 0))
        ]
    );
    assert_eq!(agent.deliveries_mut().take_launched(), [1]);
    // One behind the busy turn is pending until its tool is launched. One left for later,
    // and an agent's, are not shown.
    turn(
        &mut agent,
        5,
        2,
        accepted(2, 4, Origin::User, Admission::Queue),
    );
    turn(
        &mut agent,
        7,
        3,
        accepted(3, 6, Origin::User, Admission::Later),
    );
    let other = Origin::Agent {
        agent_id: "helper".into(),
    };
    turn(&mut agent, 9, 4, accepted(4, 8, other, Admission::Queue));
    assert_eq!(told(&mut agent), [(2, false, false, 1, revision(5, 0))]);
    // An agent's own Stop, which the Host knows to be that agent's, withdraws nothing of the
    // user's and moves no generation.
    stopped_by(&mut agent, 10, "agent:helper", true);
    assert!(told(&mut agent).is_empty());
    assert_eq!(agent.user_stop_generation(), 0);
    // The user's Stop fences the pending one; the generation moves.
    paused(&mut agent, 10);
    assert_eq!(told(&mut agent), [(2, true, false, 2, revision(10, 0))]);
    assert_eq!(agent.user_stop_generation(), 1);
    // The held one runs after a resume: its launch replaces the fence, and is told.
    turn(&mut agent, 11, 1, thinking());
    turn(&mut agent, 12, 1, completed());
    agent.at(13);
    let by = "user".to_string();
    agent
        .apply(&AgentEvent::Resumed { by, at_ms: 3_000 })
        .unwrap();
    turn(
        &mut agent,
        14,
        2,
        TurnEvent::Started {
            at_ms: 3_200,
            takeover: None,
        },
    );
    assert_eq!(told(&mut agent), [(2, true, true, 3, revision(14, 0))]);
    assert_eq!(agent.deliveries_mut().take_launched(), [2]);
    // A send admitted while nothing runs and stopped before its tool is launched is fenced,
    // and shown stopped.
    turn(&mut agent, 15, 2, thinking());
    turn(&mut agent, 16, 2, completed());
    turn(
        &mut agent,
        17,
        5,
        accepted(5, 17, Origin::User, Admission::Queue),
    );
    paused(&mut agent, 18);
    let fenced = agent.deliveries_mut().take();
    let last = fenced.last().unwrap();
    assert_eq!(
        (last.turn, last.fenced, last.rev, last.seq),
        (5, true, 2, revision(18, 0))
    );
    // A second Stop finds nothing pending: the fenced one is not fenced again.
    paused(&mut agent, 19);
    assert!(told(&mut agent).is_empty());
    let stopped = last.receipt("ag", "m5", "t5");
    assert_eq!(
        project(&stopped, "ag", 2, None, None).unwrap()["state"],
        STOPPED
    );
    // Folding the log tells nothing.
    let mut folded = Agent::new();
    folded.deliveries_mut().folding(true);
    turn(
        &mut folded,
        2,
        1,
        accepted(1, 1, Origin::User, Admission::Queue),
    );
    turn(
        &mut folded,
        3,
        1,
        TurnEvent::Started {
            at_ms: 1_100,
            takeover: None,
        },
    );
    assert!(folded.deliveries_mut().take().is_empty());
    assert!(folded.deliveries_mut().take_launched().is_empty());
    assert_eq!(folded.deliveries().sends().count(), 1);
}

#[test]
fn a_clients_id_is_its_rows_id_with_one_prefix() {
    assert_eq!(message_id("m1"), "u-m1");
    assert_eq!(message_id(" u-m1 "), "u-m1");
    assert_eq!(message_id(""), "u-");
}
