use super::*;

/// A fork's record written before its replies were kept by the agent's own rules still
/// loads with them, and is written again under the same names.
#[test]
fn a_question_written_before_keeps_its_open_replies() {
    let before = json!({
        "turn": 4, "message_seq": 9, "stage": "running", "read": true, "offset": 120,
        "last_row": "r-2", "open": ["r-1", "r-2"], "open_worked": true,
        "said": "what is it", "replied": "this", "did": [], "stopped": false,
    });
    let mut asked: Asked = serde_json::from_value(before).unwrap();
    let again = serde_json::to_value(&asked).unwrap();
    assert_eq!(again["open"], json!(["r-1", "r-2"]));
    assert_eq!(again["open_worked"], json!(true));
    assert!(again.get("plan").is_none());
    // Work that comes makes them said along the way.
    assert_eq!(asked.open.work(), ["r-1", "r-2"]);
    // A record with neither, as the first ones were written, loads with nothing open.
    let first = json!({"turn": 1, "message_seq": 2, "stage": "waiting"});
    let asked: Asked = serde_json::from_value(first).unwrap();
    assert!(asked.open.is_empty());
}
