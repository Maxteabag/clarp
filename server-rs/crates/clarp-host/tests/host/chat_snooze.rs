//! Host-side chat snooze (`POST /agent-snooze`, `snoozed_until` on agent rows, `snooze-changed`
//! SSE events, auto-clear on expiry and on a new agent reply; issue #871, feature `chat_snooze`).

use super::*;

fn snapshot_row(host: &Host, session: &str) -> Value {
    host.get("/agents/snapshot")["agents"]
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["session"] == session)
        .cloned()
        .unwrap()
}

fn now_ms() -> i64 {
    i64::try_from(
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_millis(),
    )
    .unwrap()
}

fn find_event(
    heard: &Arc<Mutex<Vec<Value>>>,
    from: usize,
    predicate: impl Fn(&Value) -> bool,
) -> Option<(usize, Value)> {
    let list = heard.lock().unwrap();
    list.iter()
        .enumerate()
        .skip(from)
        .find(|(_, ev)| predicate(ev))
        .map(|(idx, ev)| (idx + 1, ev.clone()))
}

#[test]
fn chat_snooze_syncs_via_host_clears_on_reply_and_expires() {
    let place = Place::new("chat-snooze");
    let host = place.start_with_token("snooze-owner-token");

    let features = host.get("/server-info")["contract"]["features"].clone();
    assert_eq!(features["chat_snooze"], 234, "{features}");

    let session = host.new_agent("Snoozer");
    assert!(snapshot_row(&host, &session).get("snoozed_until").is_none());

    // Invalid payloads are refused cleanly.
    let (bad_code, _) = host.ask(
        "POST",
        "/agent-snooze",
        Some(&json!({ "session": session, "snoozed_until": -5 })),
    );
    assert_eq!(bad_code, 400);
    let (missing_code, _) = host.ask(
        "POST",
        "/agent-snooze",
        Some(&json!({ "session": session })),
    );
    assert_eq!(missing_code, 400);

    // Limited device is refused.
    let (limited_token, _) = pair(&host, "Limited", "limited");
    let refused = fetch(
        &host,
        &limited_token,
        "POST",
        "/agent-snooze",
        &[("content-type", "application/json")],
        json!({ "session": session, "snoozed_until": now_ms() + 60_000 })
            .to_string()
            .as_bytes(),
    );
    assert_eq!(refused.status, 403, "{}", refused.text());

    // Subscribe to /events and snooze the chat for 10 minutes.
    let events = host.listen_at("/events?token=snooze-owner-token");
    wait_for("event stream open", || {
        events
            .lock()
            .unwrap()
            .iter()
            .any(|ev| ev["type"] == "agent-roster")
    });
    let mut cursor = events.lock().unwrap().len();

    let future = now_ms() + 600_000;
    let (code, set_resp) = host.ask(
        "POST",
        "/agent-snooze",
        Some(&json!({ "session": session, "snoozed_until": future })),
    );
    assert_eq!(code, 200, "{set_resp}");
    assert_eq!(set_resp["ok"], true);
    assert_eq!(set_resp["snoozed_until"], future);
    assert_eq!(snapshot_row(&host, &session)["snoozed_until"], future);
    assert_eq!(
        host.get(&format!("/agents/{session}"))["snoozed_until"],
        future
    );
    wait_for("snooze-changed set event", || {
        find_event(&events, cursor, |ev| {
            ev["type"] == "agent-roster"
                && ev["kind"] == "snooze-changed"
                && ev["session"] == session
                && ev["snoozed_until"] == future
                && ev["fields"]["snoozed_until"] == future
        })
        .is_some()
    });
    let (next_cursor, _) = find_event(&events, cursor, |ev| {
        ev["type"] == "agent-roster"
            && ev["kind"] == "snooze-changed"
            && ev["session"] == session
            && ev["snoozed_until"] == future
    })
    .unwrap();
    cursor = next_cursor;

    // A new reply from the agent clears the snooze automatically and broadcasts snooze-changed.
    host.send(&session, "wake up now", "snooze-wake-1");
    wait_for("agent reply clears snooze", || {
        snapshot_row(&host, &session).get("snoozed_until").is_none()
    });
    wait_for("snooze-changed cleared by reply", || {
        find_event(&events, cursor, |ev| {
            ev["type"] == "agent-roster"
                && ev["kind"] == "snooze-changed"
                && ev["session"] == session
                && ev["snoozed_until"].is_null()
                && ev["fields"]["snoozed_until"].is_null()
        })
        .is_some()
    });
    let (next_cursor, _) = find_event(&events, cursor, |ev| {
        ev["type"] == "agent-roster"
            && ev["kind"] == "snooze-changed"
            && ev["session"] == session
            && ev["snoozed_until"].is_null()
    })
    .unwrap();
    cursor = next_cursor;

    // Short snooze expires automatically when the deadline passes.
    let short_deadline = now_ms() + 350;
    let (short_code, _) = host.ask(
        "POST",
        "/agent-snooze",
        Some(&json!({ "session": session, "snoozed_until": short_deadline })),
    );
    assert_eq!(short_code, 200);
    wait_for("short snooze expires automatically", || {
        snapshot_row(&host, &session).get("snoozed_until").is_none()
    });
    wait_for("snooze-changed cleared by expiry", || {
        find_event(&events, cursor, |ev| {
            ev["type"] == "agent-roster"
                && ev["kind"] == "snooze-changed"
                && ev["session"] == session
                && ev["snoozed_until"].is_null()
                && ev["fields"]["snoozed_until"].is_null()
        })
        .is_some()
    });

    // Explicit clear with null works.
    let later = now_ms() + 600_000;
    assert_eq!(
        host.ask(
            "POST",
            "/agent-snooze",
            Some(&json!({ "session": session, "snoozed_until": later })),
        )
        .0,
        200
    );
    assert_eq!(snapshot_row(&host, &session)["snoozed_until"], later);
    let (clear_code, clear_resp) = host.ask(
        "POST",
        "/agent-snooze",
        Some(&json!({ "session": session, "snoozed_until": null })),
    );
    assert_eq!(clear_code, 200, "{clear_resp}");
    assert!(clear_resp["snoozed_until"].is_null());
    assert!(snapshot_row(&host, &session).get("snoozed_until").is_none());
}
