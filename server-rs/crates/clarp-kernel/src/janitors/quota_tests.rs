use super::*;

#[test]
fn a_receipt_waits_for_its_card_only_while_its_recovery_awaits_one_and_names_none() {
    let owner = ("k-1", 3);
    let receipt = |agent: &str, generation: u64, recovery: Value| json!({ "agent_id": agent, "owner_generation": generation, "recovery": recovery });
    let awaiting = json!({ "status": "awaiting_approval" });
    assert!(unasked(&receipt("k-1", 3, awaiting.clone()), owner));
    let named = json!({ "status": "awaiting_approval", "artifact_id": "decision-1" });
    assert!(!unasked(&receipt("k-1", 3, named), owner));
    let unnamed = json!({ "status": "awaiting_approval", "artifact_id": null });
    assert!(unasked(&receipt("k-1", 3, unnamed), owner));
    // Another keeper, or this one set anew since: its card is not this keeper's to ask.
    assert!(!unasked(&receipt("k-2", 3, awaiting.clone()), owner));
    assert!(!unasked(&receipt("k-1", 2, awaiting), owner));
    // A recovery that runs, or none at all, waits for no card.
    let running = json!({ "status": "recovering" });
    assert!(!unasked(&receipt("k-1", 3, running), owner));
    assert!(!unasked(
        &json!({ "agent_id": "k-1", "owner_generation": 3 }),
        owner
    ));
}

#[test]
fn a_number_is_written_as_python_writes_it_with_g() {
    for (number, written) in [
        (20.0, "20"),
        (9.5, "9.5"),
        (0.5, "0.5"),
        (100.0 - 99.99, "0.01"),
        (100.0, "100"),
        (0.0001, "0.0001"),
        (0.00001, "1e-05"),
        (1_234_567.0, "1.23457e+06"),
        (25.000_000_1, "25"),
        (33.333_333_333, "33.3333"),
    ] {
        assert_eq!(general(number), written, "{number}");
    }
}

#[test]
fn a_look_is_due_at_its_moment_or_when_the_janitors_changed() {
    assert!(due(None, 0, 0));
    assert!(!due(Some((1_000, 7)), 999, 7));
    assert!(due(Some((1_000, 7)), 1_000, 7));
    // Nobody keeps: nothing is due until a janitor changes, and then at once.
    assert!(!due(Some((i64::MAX, 7)), 5_000, 7));
    assert!(due(Some((i64::MAX, 7)), 5_000, 8));
}

#[test]
fn a_quotient_is_taken_down_as_python_takes_it() {
    assert_eq!(floor_div(119.9, 60.0), 1.0);
    assert_eq!(floor_div(120.0, 60.0), 2.0);
    assert_eq!(floor_div(-0.5, 60.0), -1.0);
}
