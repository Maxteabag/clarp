use super::*;

#[test]
fn a_turn_is_told_once_a_reason_and_what_is_remembered_is_bounded() {
    let mut outcomes = Outcomes::default();
    assert!(outcomes.tell("a", "t1", NO_VOICE, 0));
    assert!(
        !outcomes.tell("a", "t1", NO_VOICE, 1_000),
        "once a turn and reason"
    );
    assert!(
        outcomes.tell("a", "t1", PROVIDER_FAILED, 1_000),
        "another reason is told"
    );
    assert!(
        outcomes.tell("b", "t1", NO_VOICE, 1_000),
        "another agent is told"
    );
    assert!(
        outcomes.tell("a", "t2", NO_VOICE, 1_000),
        "another turn is told"
    );
    assert!(
        !outcomes.tell("a", "t1", NO_VOICE, TURN_TOLD_MS),
        "within the turn's window"
    );
    assert!(
        outcomes.tell("a", "t1", NO_VOICE, TURN_TOLD_MS + 1),
        "past it, told again"
    );
    // A clip of no turn: once in ten minutes.
    assert!(outcomes.tell("a", "", NO_VOICE, 0));
    assert!(!outcomes.tell("a", "", NO_VOICE, UNTRACED_TOLD_MS));
    assert!(outcomes.tell("a", "", NO_VOICE, UNTRACED_TOLD_MS + 1));
    // Pruned at every write: what is past its window is gone, and never more than the bound.
    let mut outcomes = Outcomes::default();
    outcomes.tell("a", "", NO_VOICE, 0);
    outcomes.tell("a", "t", NO_VOICE, 0);
    outcomes.tell("b", "t", NO_VOICE, UNTRACED_TOLD_MS + 1);
    assert_eq!(
        outcomes.kept().0,
        2,
        "the untraced one is pruned when the next is written"
    );
    for n in 0..(OUTCOMES_KEPT + 10) {
        let trace = format!("t{n}");
        outcomes.tell("a", &trace, NO_VOICE, 5);
        outcomes.spoke("a", &trace, 5);
    }
    assert_eq!(outcomes.kept(), (OUTCOMES_KEPT, OUTCOMES_KEPT));
    assert!(!outcomes.partly("a", "t0", 5), "the oldest went first");
    assert!(outcomes.partly("a", &format!("t{}", OUTCOMES_KEPT + 9), 5));
    assert!(!outcomes.partly(
        "a",
        &format!("t{}", OUTCOMES_KEPT + 9),
        5 + TURN_TOLD_MS + 1
    ));
}
