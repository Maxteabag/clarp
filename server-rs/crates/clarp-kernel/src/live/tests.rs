#![allow(clippy::unwrap_used, clippy::expect_used)]

use super::*;

#[test]
fn multi_op_apply_event_rolls_back_atomically_on_bad_rev() {
    let mut view = View::new();
    view.apply_snapshot(&json!({
        "epoch": "e1", "lseq": 1, "activity": idle(),
        "turn": {"turn_id": "t1", "status": "running"},
        "items": [{"id": "m1", "kind": "message", "rev": 1, "ordinal": 1, "text": "hello"}],
    }));
    let before = view.clone();
    // Op 1 is valid (rev 2), op 2 has a stale rev (rev 2 instead of 3): view stays untouched.
    let effects = view.apply_event(&json!({
        "epoch": "e1", "lseq": 2,
        "ops": [
            {"op": "append", "id": "m1", "rev": 2, "field": "text", "chunk": " world"},
            {"op": "append", "id": "m1", "rev": 2, "field": "text", "chunk": "!"},
        ],
    }));
    assert_eq!(effects, vec![FETCH_LIVE]);
    assert!(view.awaiting_snapshot());
    assert_eq!(view.lseq(), before.lseq());
    assert_eq!(view.item("m1"), before.item("m1"));
}

#[test]
fn streaming_message_and_reasoning_stay_in_lockstep_with_client_view() {
    let mut hub = Hub::new("e1", "agent-1", "claire");
    let mut client = View::new();
    let mut events = Vec::new();
    events.extend(hub.begin_turn("claire", "c1", "t1", Some(100), "user", 100));
    client.apply_snapshot(&json!({
        "epoch": "e1", "lseq": 0, "activity": idle(), "turn": null, "items": [],
    }));
    let mut text = String::new();
    for (i, word) in ["**Plan**\n", "step 1 ", "step 2 ", "step 3"]
        .iter()
        .enumerate()
    {
        text.push_str(word);
        let now = 110 + (i as i64) * 50;
        events.extend(hub.reasoning_text("r1", &text, Some("t1"), now));
    }
    let mut reply = String::new();
    for (i, chunk) in ["Hello", ", ", "world", "!"].iter().enumerate() {
        reply.push_str(chunk);
        let now = 400 + (i as i64) * 40;
        events.extend(hub.message_text("m1", &reply, (None, None), Some("t1"), now));
    }
    events.extend(hub.fire(1000));
    for event in &events {
        assert!(client.apply_event(event).is_empty(), "{event}");
    }
    let (snap, extra) = hub.snapshot(1000).unwrap();
    assert!(extra.is_empty());
    let mut from_snap = View::new();
    from_snap.apply_snapshot(&snap);
    assert_eq!(client, from_snap);
    assert_eq!(client.item("r1").unwrap()["title"], json!("Plan"));
    assert_eq!(client.item("m1").unwrap()["text"], json!("Hello, world!"));
}
