//! The REWRITE_PLAN behaviours the desktop must keep, against the fake Host,
//! through the engine the Slint app runs on (SLINT_PARITY.md's behaviour
//! table points here).

mod common;

use std::time::Duration;

use clarp_engine::Change;
use common::{Driver, Host};
use serde_json::json;

#[test]
fn the_roster_comes_from_the_snapshot_and_follows_roster_events() {
    let host = Host::start("roster");
    let mut d = Driver::new(&host.base);
    d.connect();
    let names: Vec<String> = d.engine.roster().agents().iter().map(|a| a.session.clone()).collect();
    assert!(names.contains(&"rachel".into()) && names.contains(&"mike".into()), "{names:?}");
    assert!(!host.requests("GET", "/agents/snapshot").is_empty());
    host.control("/__control/add-agent", json!({"session": "nina", "persona": "Nina"}));
    d.until("a created agent appears", |e| e.roster().find("nina").is_some());
    assert!(d.changes.contains(&Change::Roster));
}

#[test]
fn selecting_focuses_the_host_and_server_focus_moves_with_other_clients() {
    let host = Host::start("focus");
    let mut d = Driver::new(&host.base);
    d.connect();
    d.engine.select("mike");
    d.until("mike opens", |e| e.conversation("mike").is_some_and(|c| !c.rows().is_empty()));
    // The select and the transcript fetch go out together; either may land first.
    let selected = || host.requests("POST", "/select").last().is_some_and(|r| r["body"]["session"] == "mike");
    d.until("the Host is told mike is selected", |_| selected());
    // Another client focuses Rachel: the roster says so.
    host.control("/__control/event", json!({"type": "agent-focus", "session": "rachel"}));
    d.until("focus follows the Host", |e| e.roster().find("rachel").is_some_and(|a| a.focused) && e.roster().find("mike").is_some_and(|a| !a.focused));
}

#[test]
fn a_new_conversation_id_replaces_the_transcript() {
    let host = Host::start("replace");
    let mut d = Driver::new(&host.base);
    d.connect();
    d.until("rachel open", |e| e.conversation("rachel").is_some_and(|c| c.rows().len() == 2));
    host.control("/__control/fill", json!({"session": "rachel", "count": 3, "prefix": "Fresh", "conversation_id": "c-rachel-2"}));
    d.until("replaced, not appended", |e| {
        e.conversation("rachel").is_some_and(|c| c.rows().len() == 3 && c.rows().iter().all(|r| r.text.starts_with("Fresh")))
    });
}

#[test]
fn a_growing_message_is_merged_by_id_and_revision() {
    let host = Host::start("merge");
    let mut d = Driver::new(&host.base);
    d.connect();
    d.until("rachel open", |e| e.conversation("rachel").is_some_and(|c| c.rows().len() == 2));
    for text in ["Partial", "Partial answer", "Partial answer, complete."] {
        host.control("/__control/turns", json!({"session": "rachel", "turns": [
            {"id": "r1", "role": "user", "text": "Hello"},
            {"id": "r2", "role": "assistant", "text": text},
        ]}));
        d.until(text, |e| e.conversation("rachel").is_some_and(|c| c.rows().last().is_some_and(|r| r.text == text)));
        let rows = d.engine.conversation("rachel").unwrap().rows();
        assert_eq!(rows.len(), 2, "no duplicated turns while it grows: {:?}", rows.iter().map(|r| &r.text).collect::<Vec<_>>());
    }
}

#[test]
fn one_event_stream_resumes_after_an_outage_and_ignores_unknown_events() {
    let host = Host::start("stream");
    let mut d = Driver::new(&host.base);
    d.connect();
    // An event the desktop does not know is ignored, not an error.
    host.control("/__control/event", json!({"type": "something-new", "session": "rachel", "extra": {"x": 1}}));
    host.control("/__control/event", json!({"type": "agent-focus", "session": "mike", "new_field": true}));
    d.until("a known event with an extra field applies", |e| e.roster().find("mike").is_some_and(|a| a.focused));
    assert!(d.engine.error().is_empty(), "{:?}", d.engine.error());
    assert_eq!(host.requests("GET", "/events").len(), 1, "one stream");
    host.control("/__control/outage", json!({"seconds": 1.0}));
    // A second's outage is never said: the list stays as it was.
    d.until("the stream drops", |e| !e.connected());
    assert_eq!(d.engine.connection_state(), "live", "quiet within the grace");
    assert!(d.engine.roster().transport_available(), "the rows stay as they were");
    d.until("and comes back", |e| e.connected() && e.connection_state() == "live");
    assert!(d.engine.error().is_empty(), "{:?}", d.engine.error());
    d.settle(Duration::from_millis(300));
    let streams = host.requests("GET", "/events");
    let resumed = streams.last().unwrap();
    assert!(streams.len() >= 2 && resumed["last_event_id"].as_str().is_some_and(|id| !id.is_empty()), "it resumes where it left: {streams:?}");
}

#[test]
fn stopping_a_turn_and_the_states_a_chat_shows() {
    let host = Host::start("states");
    let mut d = Driver::new(&host.base);
    d.connect();
    for state in ["thinking", "waiting", "interrupted", "tool", "idle"] {
        let now = chrono_now();
        host.control("/__control/event", json!({"type": "agent-state", "session": "rachel", "kind": state, "ts": now}));
        d.until(state, |e| e.roster().display_state("rachel").as_deref() == Some(state));
    }
    host.control("/__control/event", json!({"type": "queue-updated", "session": "rachel", "queue_depth": 2, "queue_revision": 5}));
    d.until("the queue shows", |e| e.queue_count("rachel") == 2);
    d.engine.stop_session("rachel");
    d.until("stop sent", |_| !host.requests("POST", "/stop").is_empty());
    assert_eq!(host.requests("POST", "/stop")[0]["body"]["session"], "rachel");
}

#[test]
fn a_stop_says_what_the_host_committed_and_who_stopped_it() {
    let host = Host::start("stop-receipt");
    let mut d = Driver::new(&host.base);
    d.connect();
    host.control("/__control/add-agent", json!({"session": "theo-97e5", "persona": "Theo"}));
    d.until("theo listed", |e| e.roster().find("theo-97e5").is_some());
    host.control("/__control/stop", json!({"respond": {"ok": true, "terminated": 1, "stop_actor": "agent:theo-97e5",
        "stop_actor_verified": true, "stop_reason": "Pebble busy with no process", "queue_paused": true, "goals_paused": 1}}));
    d.engine.stop_session("rachel");
    d.until("the receipt", |e| !e.stop_notice("rachel").is_empty());
    assert_eq!(d.engine.stop_notice("rachel"), "Stopped by Theo: Pebble busy with no process · 1 goal paused", "nothing waits: the queue is not named");
    // Its own state row, trailing the answer, does not replace the effects.
    let detail = json!({"source": "user_stop", "message": "Turn stopped", "stop_actor": "agent:theo-97e5", "stop_actor_verified": true, "stop_reason": "Pebble busy with no process"});
    host.control("/__control/event", json!({"type": "agent-state", "session": "rachel", "kind": "interrupted", "ts": chrono_now(), "detail": detail}));
    d.until("interrupted", |e| e.roster().display_state("rachel").as_deref() == Some("interrupted"));
    assert!(d.engine.stop_notice("rachel").ends_with("1 goal paused"));
    // Work clears it; a Stop from elsewhere shows who and why.
    host.control("/__control/event", json!({"type": "agent-state", "session": "rachel", "kind": "thinking", "ts": chrono_now()}));
    d.until("cleared", |e| e.stop_notice("rachel").is_empty());
    host.control("/__control/event", json!({"type": "agent-state", "session": "rachel", "kind": "interrupted", "ts": chrono_now() + 1, "detail": detail}));
    d.until("the detail's line", |e| !e.stop_notice("rachel").is_empty());
    assert_eq!(d.engine.stop_notice("rachel"), "Stopped by Theo: Pebble busy with no process");
    // An older Host: the effects are unknown, not "not paused".
    host.control("/__control/event", json!({"type": "agent-state", "session": "rachel", "kind": "thinking", "ts": chrono_now() + 2}));
    d.until("cleared again", |e| e.stop_notice("rachel").is_empty());
    host.control("/__control/stop", json!({"respond": {"ok": true, "terminated": 1}}));
    d.engine.stop_session("rachel");
    d.until("the older receipt", |e| !e.stop_notice("rachel").is_empty());
    assert_eq!(d.engine.stop_notice("rachel"), "Stopped · effects unknown");
    // The runtime refused: no line, only the error.
    host.control("/__control/event", json!({"type": "agent-state", "session": "rachel", "kind": "thinking", "ts": chrono_now() + 3}));
    d.until("cleared once more", |e| e.stop_notice("rachel").is_empty());
    host.control("/__control/stop", json!({"respond": {"ok": true, "terminated": 0, "stop_actor": "user", "stop_actor_verified": true, "stop_reason": ""}}));
    d.engine.stop_session("rachel");
    d.until("the error", |e| e.error() == "Stop did not take effect");
    assert!(d.engine.stop_notice("rachel").is_empty());
}

#[test]
fn a_host_that_tells_the_stop_in_a_sentence_is_shown_its_sentence() {
    let host = Host::start("stop-text");
    host.control("/__control/stop-text", json!({"on": true}));
    let mut d = Driver::new(&host.base);
    d.connect();
    host.control("/__control/stop", json!({"respond": {"ok": true, "terminated": 1, "stop_actor": "user", "stop_actor_verified": true,
        "queue_paused": true, "goals_paused": 0, "text": "Stopped. 1 message waits; send one to go on."}}));
    d.engine.stop_session("rachel");
    d.until("the receipt", |e| !e.stop_notice("rachel").is_empty());
    assert_eq!(d.engine.stop_notice("rachel"), "Stopped. 1 message waits; send one to go on.");
    // A Stop from elsewhere: the detail's sentence.
    host.control("/__control/event", json!({"type": "agent-state", "session": "rachel", "kind": "thinking", "ts": chrono_now()}));
    d.until("cleared", |e| e.stop_notice("rachel").is_empty());
    let detail = json!({"source": "user_stop", "stop_actor": "agent:theo-97e5", "stop_actor_verified": true,
        "stop_reason": "Pebble busy", "stop_text": "Stopped. You can keep chatting."});
    host.control("/__control/event", json!({"type": "agent-state", "session": "rachel", "kind": "interrupted", "ts": chrono_now() + 1, "detail": detail}));
    d.until("the detail's sentence", |e| e.stop_notice("rachel") == "Stopped. You can keep chatting.");
    // An app that missed the state event learns it from the activity.
    host.control("/__control/event", json!({"type": "agent-state", "session": "rachel", "kind": "thinking", "ts": chrono_now() + 2}));
    d.until("cleared again", |e| e.stop_notice("rachel").is_empty());
    host.control("/__control/event", json!({"type": "agent-activity", "session": "rachel", "state": "interrupted", "status": "idle",
        "stop_actor": "user", "stop_text": "Stopped. The message that waits goes on next."}));
    d.until("the activity's sentence", |e| e.stop_notice("rachel") == "Stopped. The message that waits goes on next.");
}

#[test]
fn a_host_without_the_sentence_keeps_the_desktops_own_line() {
    let host = Host::start("stop-no-text");
    let mut d = Driver::new(&host.base);
    d.connect();
    host.control("/__control/stop", json!({"respond": {"ok": true, "terminated": 1, "stop_actor": "user", "stop_actor_verified": true,
        "stop_reason": "", "queue_paused": true, "goals_paused": 2, "text": "Stopped. You can keep chatting."}}));
    d.engine.stop_session("rachel");
    d.until("the receipt", |e| !e.stop_notice("rachel").is_empty());
    assert_eq!(d.engine.stop_notice("rachel"), "2 goals paused");
}

fn chrono_now() -> i64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_millis() as i64).unwrap_or(0)
}

#[test]
fn a_chat_opens_from_its_cached_copy_and_asks_only_for_what_is_newer() {
    let host = Host::start("cache-open");
    let cache = host.dir.join("transcripts");
    let rachel_logs = |host: &Host| host.requests("GET", "/log").into_iter().filter(|r| r["query"]["session"] == "rachel").collect::<Vec<_>>();
    let cached = {
        let mut d = Driver::with_transcript_cache(&host.base, &cache);
        d.connect();
        d.until("rachel open", |e| e.conversation("rachel").is_some_and(|c| c.rows().len() == 2 && !e.log_pending("rachel")));
        d.until("rachel cached", |_| std::fs::read_dir(&cache).is_ok_and(|mut files| files.any(|f| f.is_ok_and(|f| f.path().extension().is_some_and(|x| x == "json")))));
        d.engine.conversation("rachel").unwrap().latest_revision()
    };
    assert!(cached > 0);
    let before = rachel_logs(&host).len();
    let mut d = Driver::with_transcript_cache(&host.base, &cache);
    d.engine.start();
    d.until("the cached rows show", |e| e.conversation("rachel").is_some_and(|c| c.rows().len() == 2 && c.latest_revision() == cached));
    d.until("the Host answered", |e| !e.log_pending("rachel") && e.connected());
    let asked = rachel_logs(&host).split_off(before);
    assert!(!asked.is_empty());
    let expected = cached.to_string();
    assert!(asked.iter().all(|r| r["query"]["after_revision"] == expected.as_str()), "only the delta after the cached copy: {asked:?}");
}

/// A cached copy over a page behind is not walked forward a page at a time
/// (the chat showed far in the past while it loaded): the latest page
/// replaces it, and older rows come on scrolling up.
#[test]
fn a_chat_cached_over_a_page_behind_opens_at_its_latest_page() {
    let host = Host::start("cache-far-behind");
    let cache = host.dir.join("transcripts");
    let rachel_logs = |host: &Host| host.requests("GET", "/log").into_iter().filter(|r| r["query"]["session"] == "rachel").collect::<Vec<_>>();
    let cached = {
        let mut d = Driver::with_transcript_cache(&host.base, &cache);
        d.connect();
        d.until("rachel open", |e| e.conversation("rachel").is_some_and(|c| c.rows().len() == 2 && !e.log_pending("rachel")));
        d.until("rachel cached", |_| std::fs::read_dir(&cache).is_ok_and(|mut files| files.any(|f| f.is_ok_and(|f| f.path().extension().is_some_and(|x| x == "json")))));
        d.engine.conversation("rachel").unwrap().latest_revision()
    };
    let backlog: Vec<_> = (0..250).map(|i| json!({"id": format!("n{i:03}"), "role": if i % 2 == 0 { "user" } else { "assistant" }, "text": format!("turn {i}")})).collect();
    host.control("/__control/turns", json!({"session": "rachel", "turns": backlog}));
    host.control("/__control/page-deltas", json!({"on": true}));
    let before = rachel_logs(&host).len();
    let mut d = Driver::with_transcript_cache(&host.base, &cache);
    d.engine.start();
    d.until("the latest page", |e| e.conversation("rachel").is_some_and(|c| c.rows().last().is_some_and(|m| m.id == "n249")) && !e.log_pending("rachel"));
    let rows = d.engine.conversation("rachel").unwrap().rows().iter().map(|m| m.id.clone()).collect::<Vec<_>>();
    assert_eq!(rows.first().map(String::as_str), Some("n150"), "only the latest page: {rows:?}");
    assert_eq!(rows.len(), 100, "{rows:?}");
    assert!(d.engine.conversation("rachel").unwrap().has_more(), "older rows load on scrolling up");
    // One delta after the cached copy, then the latest page: no delta from
    // inside the backlog (one after the latest, a live update, is fine).
    let latest = d.engine.conversation("rachel").unwrap().latest_revision();
    let asked = rachel_logs(&host).split_off(before);
    let walked = asked.iter().filter_map(|r| r["query"]["after_revision"].as_str()?.parse::<i64>().ok()).filter(|after| *after > cached && *after < latest).count();
    assert_eq!(walked, 0, "the backlog was walked forward: {asked:?}");
}

#[test]
fn message_search_finds_loaded_chats_and_chats_only_the_cache_holds() {
    use clarp_core::message_search::Source;
    let host = Host::start("message-search");
    let cache = host.dir.join("transcripts");
    let mut d = Driver::with_transcript_cache(&host.base, &cache);
    let snapshot = json!({"conversation_id": "c-mike", "latest_revision": 1, "has_more": false, "turns": [
        {"id": "m-cached", "role": "assistant", "text": "The quarterly pelican report is ready", "revision": 1, "timestamp": "2026-09-28T09:00:00Z"}]});
    clarp_core::transcript_cache::TranscriptCache::new(&cache).save(d.engine.base_url(), "mike", snapshot.as_object().unwrap()).unwrap();
    d.connect();
    d.until("rachel open", |e| e.conversation("rachel").is_some_and(|c| c.rows().len() == 2 && !e.log_pending("rachel")));
    let first = d.engine.search_messages("pelican", 10);
    assert!(first.cache_reading, "the first search starts reading the cache");
    d.until_change(&Change::Search);
    let found = d.engine.search_messages("PELICAN report", 10);
    assert_eq!(found.hits.iter().map(|h| (h.session.as_str(), h.id.as_str())).collect::<Vec<_>>(), [("mike", "m-cached")]);
    assert_eq!(found.hits[0].source, Source::Cache);
    assert!(!found.cache_reading && found.cache_error.is_empty());
    assert!(found.cached_chats >= 1 && found.loaded_chats >= 1, "{found:?}");
    let help = d.engine.search_messages("can I help", 10);
    assert_eq!(help.hits.first().map(|h| (h.session.as_str(), h.id.as_str(), h.source)), Some(("rachel", "r2", Source::Memory)), "a loaded chat is searched as loaded");
}

/// A failed snapshot keeps the roster, says it is stale (no banner) and is
/// retried on its own; a roster event while it fails is not lost.
#[test]
fn a_failed_snapshot_keeps_the_roster_and_retries_on_its_own() {
    use clarp_engine::roster_freshness::State;
    let host = Host::start("stale-roster");
    let mut d = Driver::new(&host.base);
    d.connect();
    d.until("fresh", |e| e.roster_freshness() == State::Fresh);
    let before = d.engine.roster().agents().len();
    host.control("/__control/fail", json!({"path": "/agents/snapshot", "status": 504, "count": 2}));
    let snapshots = host.requests("GET", "/agents/snapshot").len();
    d.engine.refresh_agents();
    d.until("stale", |e| e.roster_freshness().is_stale());
    assert_eq!(d.engine.roster().agents().len(), before, "the roster is kept");
    assert!(d.engine.error().is_empty(), "no banner for a background refresh: {:?}", d.engine.error());
    // An announced agent while it fails: the event only marks the roster
    // dirty (no request of its own), and the retry brings it.
    host.control("/__control/add-agent", json!({"session": "koko", "persona": "Koko"}));
    std::thread::sleep(Duration::from_millis(500));
    d.until("still waiting", |_| true);
    assert_eq!(host.requests("GET", "/agents/snapshot").len(), snapshots + 1, "no request stacked before the back-off");
    d.until("the second failure", |e| matches!(e.roster_freshness(), State::Stale { failures: 2, .. }));
    d.until("koko after the next retry", |e| e.roster().find("koko").is_some());
    assert_eq!(d.engine.roster_freshness(), State::Fresh);
    let times: Vec<f64> = host.requests("GET", "/agents/snapshot")[snapshots..].iter().map(|r| r["at"].as_f64().unwrap()).collect();
    assert_eq!(times.len(), 3, "a request per try: {times:?}");
    let (first, second) = (times[1] - times[0], times[2] - times[1]);
    assert!((1.8..4.0).contains(&first) && (4.8..8.0).contains(&second), "backed off 2 s then 5 s: {first:.2} {second:.2}");
}
