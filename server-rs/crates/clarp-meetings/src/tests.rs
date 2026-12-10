use serde_json::json;

use crate::floor::{FloorAction, FloorError, Meeting, MeetingEndReason, MeetingState};
use crate::history::{KEPT_ENDED, MeetingBook, PrincipalHistory, STALE_MS};
use crate::roster::{
    MAX_PARTICIPANTS, MeetingContact, ParticipantState, RosterError, normalize_letters,
    resolve_contact, session_stem,
};
use crate::validation::{
    MAX_TOPIC_CHARS, validate_create_meeting, validate_meeting_action, validate_participant_list,
    validate_topic,
};
use crate::is_meeting_event_type;

fn contact(session: &str, persona: &str, helper: bool) -> MeetingContact {
    MeetingContact {
        session: session.to_string(),
        agent_id: format!("id-{session}"),
        persona: persona.to_string(),
        helper,
    }
}

#[test]
fn event_type_classification_matches_meeting_prefixes() {
    assert!(is_meeting_event_type("meeting-started"));
    assert!(is_meeting_event_type("meetings-changed"));
    assert!(is_meeting_event_type("meeting_ended"));
    assert!(!is_meeting_event_type("call-started"));
    assert!(!is_meeting_event_type("meeting"));
}

#[test]
fn roster_resolution_handles_exact_spoken_prefix_helpers_and_tiebreakers() {
    assert_eq!(normalize_letters("Solu-Ops!"), "soluops");
    assert_eq!(session_stem("mike-86db"), "mike");
    assert_eq!(session_stem("plain"), "plain");

    let roster = vec![
        contact("mike-1111", "Mike", false),
        contact("mike-2222", "Mike", false),
        contact("rachel-abcd", "Rachel", false),
        contact("helper-9999", "Mike", true),
    ];

    // Exact session finds even helper contacts.
    assert_eq!(
        resolve_contact("helper-9999", &roster, &[])
            .unwrap()
            .session,
        "helper-9999"
    );
    // Ambiguous persona is broken by in-meeting membership.
    assert_eq!(
        resolve_contact("Mike", &roster, &["mike-2222"])
            .unwrap()
            .session,
        "mike-2222"
    );
    // Without tie-breaker, returns AmbiguousAgent with both candidates (excluding helper).
    match resolve_contact("Mike", &roster, &[]).unwrap_err() {
        RosterError::AmbiguousAgent(candidates) => assert_eq!(candidates.len(), 2),
        other => panic!("expected ambiguous error, got {other:?}"),
    }
    // Spoken prefix match (>= 3 chars) resolves uniquely.
    assert_eq!(
        resolve_contact("rach", &roster, &[]).unwrap().session,
        "rachel-abcd"
    );
    assert_eq!(
        resolve_contact("   ", &roster, &[]),
        Err(RosterError::UnknownAgent)
    );
}

#[test]
fn floor_state_machine_enforces_handoff_hold_transfer_and_empty_end() {
    let a = contact("alpha-1", "Alpha", false);
    let b = contact("beta-2", "Beta", false);
    let c = contact("gamma-3", "Gamma", false);

    let mut meeting = Meeting::start(
        "m-1".into(),
        "h-1".into(),
        "device_1".into(),
        "Standup".into(),
        &[a.clone(), b.clone(), a.clone()],
        1_000,
    )
    .unwrap();
    assert_eq!(meeting.revision, 1);
    assert_eq!(meeting.floor_session.as_deref(), Some("alpha-1"));
    assert_eq!(meeting.present_count(), 2);

    // Putting floor holder on hold moves floor to Beta.
    let t1 = meeting.hold("alpha-1", 2_000).unwrap();
    assert!(t1.changed);
    assert_eq!(t1.previous_floor.as_deref(), Some("alpha-1"));
    assert_eq!(t1.current_floor.as_deref(), Some("beta-2"));
    assert_eq!(meeting.revision, 2);

    // Routing speech to on-hold participant is refused.
    assert_eq!(
        meeting.route_speech("alpha-1", 2_500),
        Err(FloorError::ParticipantOnHold)
    );

    // Resuming Alpha keeps floor with Beta while making Alpha reachable.
    let t2 = meeting.resume("alpha-1", 3_000).unwrap();
    assert!(t2.changed);
    assert_eq!(meeting.floor_session.as_deref(), Some("beta-2"));
    assert_eq!(meeting.reachable_sessions(), vec!["alpha-1", "beta-2"]);

    // Routing speech to Alpha switches floor to Alpha.
    let t3 = meeting.route_speech("alpha-1", 3_500).unwrap();
    assert!(t3.changed);
    assert_eq!(t3.current_floor.as_deref(), Some("alpha-1"));

    // Transferring to Gamma adds Gamma, sets Alpha to Left, and hands Gamma the floor.
    let t4 = meeting.transfer(&c, 4_000).unwrap();
    assert!(t4.changed);
    assert_eq!(t4.current_floor.as_deref(), Some("gamma-3"));
    assert_eq!(
        meeting
            .participants
            .iter()
            .find(|p| p.session == "alpha-1")
            .unwrap()
            .state,
        ParticipantState::Left
    );

    // Removing remaining participants ends the meeting with Empty.
    assert!(!meeting.remove("beta-2", 5_000).unwrap().meeting_ended);
    let end = meeting.remove("gamma-3", 6_000).unwrap();
    assert!(end.meeting_ended);
    assert_eq!(meeting.state, MeetingState::Ended);
    assert_eq!(meeting.reason, Some(MeetingEndReason::Empty));
    assert_eq!(meeting.add(&a, 7_000), Err(FloorError::NotLive));
}

#[test]
fn history_supersedes_sweeps_stale_and_caps_ended_meetings() {
    let a = contact("alpha-1", "Alpha", false);
    let mut history = PrincipalHistory::with_limit(2);

    let m1 = Meeting::start(
        "m1".into(),
        "h".into(),
        "d1".into(),
        "".into(),
        std::slice::from_ref(&a),
        1_000,
    )
    .unwrap();
    assert!(history.start_live(m1, 1_000).is_none());

    // Starting m2 supersedes m1.
    let m2 = Meeting::start(
        "m2".into(),
        "h".into(),
        "d1".into(),
        "".into(),
        std::slice::from_ref(&a),
        2_000,
    )
    .unwrap();
    assert_eq!(history.start_live(m2, 2_000).as_deref(), Some("m1"));
    assert_eq!(history.ended.len(), 1);
    assert_eq!(history.ended[0].reason, Some(MeetingEndReason::Superseded));

    // Stale sweep ends m2 after STALE_MS.
    assert!(history.sweep_stale(2_000 + STALE_MS - 1, STALE_MS).is_none());
    assert_eq!(
        history.sweep_stale(2_000 + STALE_MS, STALE_MS).as_deref(),
        Some("m2")
    );
    assert!(history.live.is_none());
    assert_eq!(history.ended.len(), 2);
    assert_eq!(history.ended[0].meeting_id, "m2");
    assert_eq!(history.ended[0].reason, Some(MeetingEndReason::Stale));

    // Bounded history cap evicts oldest ended meeting.
    let mut book = MeetingBook::default();
    let m3 = Meeting::start("m3".into(), "h".into(), "d2".into(), "".into(), &[a], 100).unwrap();
    book.principal_mut("d2").start_live(m3, 100);
    assert_eq!(book.sweep_all_stale(100 + STALE_MS, STALE_MS), vec!["m3"]);
    assert_eq!(KEPT_ENDED, 20);
}

#[test]
fn request_validation_checks_topic_participants_and_actions() {
    assert_eq!(validate_topic("  Sync  ").unwrap(), "Sync");
    assert!(validate_topic(&"x".repeat(MAX_TOPIC_CHARS + 1)).is_err());

    let deduped = validate_participant_list(&[
        " alpha ".into(),
        "beta".into(),
        "alpha".into(),
    ])
    .unwrap();
    assert_eq!(deduped, vec!["alpha", "beta"]);
    assert!(validate_participant_list(&[]).is_err());
    assert!(validate_participant_list(&[" ".into()]).is_err());
    let too_many: Vec<String> = (0..=MAX_PARTICIPANTS).map(|i| format!("a{i}")).collect();
    assert!(validate_participant_list(&too_many).is_err());

    let created = validate_create_meeting(&json!({
        "agents": ["alpha", "beta"],
        "topic": "Review",
        "principal": "device_1",
        "request_id": "req-1"
    }))
    .unwrap();
    assert_eq!(created.topic, "Review");
    assert_eq!(created.participants, vec!["alpha", "beta"]);

    let act = validate_meeting_action(
        "switch",
        &json!({"meeting_id": "m-1", "agent": "beta"}),
    )
    .unwrap();
    assert_eq!(act.action, FloorAction::Switch);
    assert_eq!(act.meeting_id, "m-1");
    assert_eq!(act.target_agent, "beta");

    assert!(validate_meeting_action("switch", &json!({"meeting_id": "m-1"})).is_err());
    assert!(validate_meeting_action("end", &json!({"call_id": "m-1"})).is_ok());
    assert!(validate_meeting_action("bogus", &json!({})).is_err());
}
