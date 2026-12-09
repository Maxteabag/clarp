use super::helpers::least_receipt;
use super::*;

/// The least receipt, as the Python Host makes it where its first completion fails (its own
/// tests: a refused completion keeps what the first answer said; with the session refused, only
/// the session is left out; with everything refused, the action alone).
#[test]
fn the_least_receipt_keeps_what_the_first_answer_said_where_it_fits() {
    let receipt = json!({
        "summary": "Message routing finished: route", "status": "route",
        "target_agent_id": "id-antoni", "answer_dispatch": "claude", "answer_status": 200,
        "answer_session": "antoni",
    });
    let least = least_receipt(&receipt, "route");
    let kept = json!({
        "status": "route", "target_agent_id": "id-antoni", "answer_status": 200,
        "answer_dispatch": "claude", "answer_session": "antoni",
    });
    assert_eq!(least.to_string(), kept.to_string());
    // A status of failure and the decision id are kept beside it, but the retry flag is not.
    let failed = json!({
        "status": "error", "target_agent_id": "id-antoni", "http_status": 413,
        "reason": RETRYABLE, "decision_id": 7, "answer_status": 413,
        "decision_target": "antoni", "decision_action": "switch",
    });
    let least = least_receipt(&failed, "error");
    let kept = json!({
        "status": "error", "target_agent_id": "id-antoni", "http_status": 413,
        "answer_status": 413, "decision_id": 7,
        "decision_target": "antoni", "decision_action": "switch",
    });
    assert_eq!(least.to_string(), kept.to_string());
    // A session the history does not take is left out; the rest stays.
    let long =
        json!({ "status": "clarify", "answer_status": 200, "answer_session": "s".repeat(501) });
    let least = least_receipt(&long, "clarify");
    assert_eq!(least, json!({ "status": "clarify", "answer_status": 200 }));
    // Where even that does not fit, the action alone.
    let id =
        json!({ "status": "route", "target_agent_id": "i".repeat(501), "answer_status": 200 });
    assert_eq!(least_receipt(&id, "route"), json!({ "status": "route" }));
}
