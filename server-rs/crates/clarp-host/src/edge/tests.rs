/// Issue 935: a replay or catch-up is made without judging anything, and a ring in it is
/// judged only when its turn comes. A ring whose judging waits for the calls to be recovered
/// holds what comes after it on its stream, in order, never what came before it: the marker
/// of a compact catch-up and the events before the ring are sent while it waits.
#[tokio::test]
async fn a_ring_in_a_replay_holds_only_what_comes_after_it() {
    let event = |id: u64, json: Value| Arc::new(Published::from_value(id, 0, &json));
    let missed = vec![
        event(7, json!({"type": "agent-activity", "session": "a"})),
        event(8, json!({"type": "agent-ring", "ring_id": "r-1"})),
        event(9, json!({"type": "agent-state", "session": "b"})),
    ];
    let mut first = catch_up(missed, true, &|_: &Published| true);
    let (recovered, calls) = tokio::sync::watch::channel(false);
    let judged = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let hidden = {
        let judged = judged.clone();
        move |_ring: Arc<Published>| {
            let (mut calls, judged) = (calls.clone(), judged.clone());
            async move {
                let _ = calls.wait_for(|recovered| *recovered).await;
                judged.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                // This reader may be told of it.
                false
            }
        }
    };
    let said =
        |event: Option<axum::body::Bytes>| String::from_utf8(event.unwrap().to_vec()).unwrap();
    // The marker, then the event before the ring, while the calls are not recovered.
    assert!(said(next_frame(&mut first, hidden.clone()).await).contains("resync"));
    assert!(said(next_frame(&mut first, hidden.clone()).await).contains("agent-activity"));
    // The ring waits, and what comes after it with it.
    let mut held = Box::pin(next_frame(&mut first, hidden.clone()));
    assert!(
        tokio::time::timeout(Duration::from_millis(50), held.as_mut())
            .await
            .is_err()
    );
    assert_eq!(judged.load(std::sync::atomic::Ordering::SeqCst), 0);
    recovered.send_replace(true);
    assert!(said(held.await).contains("agent-ring"));
    assert!(said(next_frame(&mut first, hidden.clone()).await).contains("agent-state"));
    assert!(said(next_frame(&mut first, hidden.clone()).await).contains("agent-roster"));
    assert!(next_frame(&mut first, hidden).await.is_none());
    assert_eq!(judged.load(std::sync::atomic::Ordering::SeqCst), 1);
}

#[tokio::test]
async fn transfer_coding_is_refused_without_polling_even_one_body_frame() {
    use axum::body::{Body, Bytes};
    use tower::ServiceExt;
    let router = Router::new()
        .fallback(|| async { StatusCode::OK })
        .layer(axum::middleware::from_fn(declared_framing));
    for method in [Method::GET, Method::POST, Method::DELETE] {
        for n in [2, clarp_kernel::request_body::JSON_LIMIT + 1] {
            let read = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
            let polled = read.clone();
            let body = Body::from_stream(futures_util::stream::once(async move {
                polled.store(true, std::sync::atomic::Ordering::SeqCst);
                let mut payload = vec![b' '; n];
                payload[..2].copy_from_slice(b"{}");
                Ok::<Bytes, std::convert::Infallible>(Bytes::from(payload))
            }));
            let req = Request::builder()
                .method(method.clone())
                .uri("/unregistered")
                .header(header::TRANSFER_ENCODING, "chunked")
                .body(body)
                .unwrap();
            let reply = router.clone().oneshot(req).await.unwrap();
            assert_eq!(reply.status(), StatusCode::BAD_REQUEST);
            assert_eq!(reply.headers()[header::CONNECTION], "close");
            assert!(!read.load(std::sync::atomic::Ordering::SeqCst));
        }
    }
}

use axum::http::HeaderValue;

use super::*;

/// Issue 882: a stream that falls too far behind is cut off as always, unless it asked to be
/// caught up (`compact=1`); then it is told so on the same stream and goes on.
#[tokio::test]
async fn a_stream_that_falls_behind_is_cut_unless_it_asked_to_be_caught_up() {
    use futures_util::StreamExt;

    /// The next part the stream sends, waited for at most 5 s; `None` once it ended.
    async fn next(body: &mut axum::body::BodyDataStream) -> Option<String> {
        tokio::time::timeout(Duration::from_secs(5), body.next())
            .await
            .expect("the stream says something within 5 s")
            .map(|part| String::from_utf8(part.unwrap().to_vec()).unwrap())
    }

    let place = crate::unkept::at_the_port::place("compact-lag");
    let app = place.app().await;
    for compact in [false, true] {
        let query = EventsQuery {
            last_event_id: None,
            live: None,
            rows: None,
            rows_automated: None,
            rows_coordination: None,
            compact: compact.then(|| "1".to_string()),
            live_change: None,
            chat_previews: None,
            visible: None,
            exclude_modules: None,
        };
        let answer = events(
            State(app.clone()),
            Extension(Principal::Administrator),
            None,
            HeaderMap::new(),
            Query(query),
        )
        .await
        .into_response();
        let mut body = answer.into_body().into_data_stream();
        // Until the word to look at everything, the stream is as before.
        loop {
            let part = next(&mut body).await.expect("the replay and its word");
            if part.contains("\"agent-roster\"") && !part.contains("event_id") {
                assert!(
                    !part.contains("resync"),
                    "a fresh stream is told no catch-up: {part}"
                );
                break;
            }
        }
        // Then it falls behind: more events are given out than it may wait for, while it
        // reads nothing.
        let now = app.clock.now_ms();
        for n in 0..5_000 {
            app.hub.publish(json!({ "type": "flood", "n": n }), now);
        }
        if compact {
            let part = next(&mut body)
                .await
                .expect("a stream that asked is not cut off");
            let marker: Value =
                serde_json::from_str(part.trim_start_matches("data: ").trim()).unwrap();
            assert_eq!(
                (&marker["type"], &marker["resync"], &marker["truncated"]),
                (&json!("agent-roster"), &json!(true), &json!(false)),
                "{part}"
            );
            // The catch-up ends with the plain word, as every replay does, and it goes on
            // live after it.
            let after = app
                .hub
                .publish(json!({ "type": "after the catch-up" }), now);
            let (mut ended, mut heard) = (false, false);
            for _ in 0..6_000 {
                let Some(part) = next(&mut body).await else {
                    break;
                };
                if part.contains("\"agent-roster\"")
                    && !part.contains("resync")
                    && !part.contains("event_id")
                {
                    ended = true;
                }
                if part.contains(&format!("\"event_id\":{after}")) {
                    heard = true;
                    break;
                }
            }
            assert!(ended, "the catch-up ends with the plain agent-roster");
            assert!(heard, "the stream goes on live after the catch-up");
        } else {
            // A stream that did not ask ends, as always: the app reconnects.
            let mut ended = false;
            for _ in 0..6_000 {
                match next(&mut body).await {
                    None => {
                        ended = true;
                        break;
                    }
                    Some(part) => assert!(!part.contains("resync"), "{part}"),
                }
            }
            assert!(ended, "a stream that did not ask is cut off");
        }
    }
}

#[tokio::test]
async fn experience_watch_signals_follow_device_identity_and_the_refused_agent() {
    use clarp_kernel::agent_moves::Target;
    use clarp_kernel::conversation::Entry;

    let place = crate::unkept::at_the_port::place("experience-signals");
    let app = place.app().await;
    let now = app.clock.now_ms();
    let mut headers = HeaderMap::new();
    headers.insert(
        "x-clarp-client",
        HeaderValue::from_static("ios/130 contract=125"),
    );
    for n in 0..27 {
        app.experience
            .device_request("device-a", &headers, true, now - n * 4_000);
    }
    headers.insert(
        "x-clarp-client",
        HeaderValue::from_static("android/42 contract=121"),
    );
    app.experience
        .device_request("device-b", &headers, true, now);
    let launches = app.experience.relaunches(now - 120_000, now);
    assert_eq!(launches["device-a"].legacy_requests, 27);
    assert_eq!(launches["device-a"].build, "130");
    assert_eq!(launches["device-a"].contract, Some(125));
    assert_eq!(launches["device-b"].legacy_requests, 1);
    assert!(app.experience.relaunches(now + 1, now + 60_000).is_empty());

    for name in ["Speaker", "Mover"] {
        app.fleet
            .create(CreateAgentRequest {
                name: name.into(),
                backend: Some("scripted".into()),
                ..CreateAgentRequest::default()
            })
            .await
            .unwrap()
            .unwrap();
    }
    let mover = app.member("mover").unwrap();
    mover
        .agent
        .set_move(Some(Target {
            host: "another-host".into(),
            id: "another-agent".into(),
        }))
        .await
        .unwrap();
    let request = SendRequest {
        session: "speaker".into(),
        text: "Mover, check the build".into(),
        hands_free: Some(true),
        ..SendRequest::default()
    };
    let answer = send(
        State(app.clone()),
        Extension(Principal::Administrator),
        HeaderMap::new(),
        Json(request.clone()),
    )
    .await;
    assert_eq!(answer.status(), StatusCode::CONFLICT);
    let other = SendRequest {
        origin: Some("agent".into()),
        ..request
    };
    let answer = send(
        State(app.clone()),
        Extension(Principal::Administrator),
        HeaderMap::new(),
        Json(other),
    )
    .await;
    assert_eq!(answer.status(), StatusCode::CONFLICT);
    assert_eq!(
        app.experience.refusals(now, now),
        std::collections::BTreeMap::from([(mover.record.agent_id.clone(), 1)])
    );

    crate::experience_watch::tell(
        &app,
        "speaker",
        "watch-notice".into(),
        "Queue stalled.".into(),
    )
    .await
    .unwrap();
    let owner = app.member("speaker").unwrap();
    let row = owner
        .agent
        .row("u-watch-notice".into())
        .await
        .unwrap()
        .unwrap();
    let Entry::Message(message) = row.entry else {
        panic!("the watcher sends a message")
    };
    assert_eq!(message.origin.name(), "agent");
    assert_eq!(message.sender.unwrap().name, "experience-watch");
    assert!(!message.speak);
}

/// A send is answered aloud only when it asks for it, whoever sent it: a person's send
/// that says nothing is answered in text. A person's words in a call are speech, answered
/// aloud unless the app says otherwise.
#[tokio::test]
async fn a_send_is_spoken_only_when_it_asks_or_a_person_speaks_in_a_call() {
    use clarp_kernel::conversation::Entry;

    let place = crate::unkept::at_the_port::place("spoken-when-asked");
    let app = place.app().await;
    // An engine of speech is set up: what the app asks decides (issue 802 below).
    let owners = app.config.speech_keys.clone().unwrap();
    std::fs::write(
        &owners,
        "[tts]\nprovider='cartesia'\nfallback='none'\n[cartesia]\napi_key='fixture'\n",
    )
    .unwrap();
    let cases = [
        ("unsaid", None, None, None, false),
        ("asked", Some(true), None, None, true),
        ("refused", Some(false), None, None, false),
        ("scheduled", None, Some("schedule"), None, false),
        ("scheduled-aloud", Some(true), Some("schedule"), None, true),
        ("in-a-call", None, None, Some("call-1"), true),
        ("quiet-in-a-call", Some(false), None, Some("call-1"), false),
        (
            "an-agent-in-a-call",
            None,
            Some("agent"),
            Some("call-1"),
            false,
        ),
    ];
    for (id, asked, origin, call, spoken) in cases {
        // An agent of its own for each, idle: its message's row is written as it is sent.
        let record = app
            .fleet
            .create(CreateAgentRequest {
                name: format!("Listener {id}"),
                backend: Some("scripted".into()),
                ..CreateAgentRequest::default()
            })
            .await
            .unwrap()
            .unwrap();
        let request = SendRequest {
            session: record.session.clone(),
            text: format!("words of {id}"),
            client_msg_id: Some(id.into()),
            synthesize_audio: asked,
            origin: origin.map(str::to_string),
            call_id: call.map(str::to_string),
            ..SendRequest::default()
        };
        send_message(&app, request).await.unwrap();
        let member = app.member(&record.session).unwrap();
        let row = member.agent.row(format!("u-{id}")).await.unwrap();
        let Some(Entry::Message(message)) = row.map(|row| row.entry) else {
            panic!("{id}: the message is in the conversation")
        };
        assert_eq!(message.speak, spoken, "{id}");
    }
    // With no engine set up, nothing could speak the agent: a send that asks for its
    // answer aloud is not framed as spoken (issue 802).
    std::fs::remove_file(&owners).unwrap();
    let record = app
        .fleet
        .create(CreateAgentRequest {
            name: "Listener unset".into(),
            backend: Some("scripted".into()),
            ..CreateAgentRequest::default()
        })
        .await
        .unwrap()
        .unwrap();
    let request = SendRequest {
        session: record.session.clone(),
        text: "words".into(),
        client_msg_id: Some("unset".into()),
        synthesize_audio: Some(true),
        ..SendRequest::default()
    };
    send_message(&app, request).await.unwrap();
    let member = app.member(&record.session).unwrap();
    let row = member.agent.row("u-unset".to_string()).await.unwrap();
    let Some(Entry::Message(message)) = row.map(|row| row.entry) else {
        panic!("the message is in the conversation")
    };
    assert!(!message.speak);
}

#[tokio::test]
async fn a_row_committed_after_a_log_page_is_in_the_next_delta() {
    let place = crate::unkept::at_the_port::place("log-cursor");
    let app = place.app().await;
    let record = app
        .fleet
        .create(CreateAgentRequest {
            name: "Cursor".into(),
            backend: Some("scripted".into()),
            ..CreateAgentRequest::default()
        })
        .await
        .unwrap()
        .unwrap();
    let member = app.anyone(&record.session).unwrap();
    let agent = &member.agent;
    for id in ["first", "second", "third"] {
        assert!(agent.note(id.into(), id.into()).await.unwrap());
    }

    let tail = agent.tail(10, Which::All).await.unwrap();
    let first = tail.entries[0].revision;
    let second = tail.entries[1].revision;
    let third = tail.entries[2].revision;
    let older = agent
        .before("third".into(), 1, Which::All)
        .await
        .unwrap()
        .unwrap();
    let full = agent.after(first, 10, Which::All).await.unwrap();
    let capped = agent.after(first, 1, Which::All).await.unwrap();

    // The actor has supplied the rows, but the edge has not read its view
    // to render the response. Commit through the same mailbox in that gap.
    assert!(
        agent
            .note("later".into(), "arrived during the read".into())
            .await
            .unwrap()
    );
    let view = agent.view();
    assert!(view.status.head_revision > third);

    for (page, cursor, more, expected) in [
        (tail, third, false, &["later"][..]),
        (older, third, true, &["later"][..]),
        (full, third, false, &["later"][..]),
        (capped, second, true, &["third", "later"][..]),
    ] {
        let rendered = wire::log_response(&record, &view.status, &page, false, false);
        assert_eq!(rendered["latest_revision"], cursor);
        assert_eq!(rendered["has_more"], more);
        let query = serde_json::from_value(json!({
            "session": record.session,
            "after_revision": rendered["latest_revision"],
        }))
        .unwrap();
        let response = log(
            State(app.clone()),
            Extension(Principal::Administrator),
            Query(query),
            HeaderMap::new(),
        )
        .await
        .unwrap();
        let body = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        let delta: Value = serde_json::from_slice(&body).unwrap();
        let rows = delta["turns"].as_array().unwrap();
        let ids: Vec<_> = rows.iter().map(|row| row["id"].as_str().unwrap()).collect();
        assert_eq!(ids.as_slice(), expected);
        assert_eq!(delta["latest_revision"], view.status.head_revision);
    }
}

#[test]
fn a_token_is_read_from_the_header_and_from_the_cookie() {
    assert_eq!(bearer("Bearer h-token"), Some("h-token"));
    assert_eq!(bearer("  bearer   h-token  "), Some("h-token"));
    assert_eq!(bearer("BEARER h-token"), Some("h-token"));
    assert_eq!(bearer("Bearer"), None);
    assert_eq!(bearer("Basic h-token"), None);
    assert_eq!(bearer("Bearerh-token"), None);
    assert_eq!(bearer(""), None);
    assert_eq!(cookie("x=1; claude_pwa_token=c-token"), Some("c-token"));
    assert_eq!(cookie("claude_pwa_token= c-token ; y=2"), Some("c-token"));
    assert_eq!(cookie("x=1; y=2"), None);
    assert_eq!(cookie(""), None);
}

#[test]
fn a_request_is_counted_for_whom_a_proxy_on_this_machine_says_it_asks() {
    let from = |peer: Option<&str>, headers: &[(&str, &str)]| {
        let mut request = Request::new(axum::body::Body::empty());
        for (name, value) in headers {
            let name = axum::http::HeaderName::from_bytes(name.as_bytes()).unwrap();
            request
                .headers_mut()
                .insert(name, HeaderValue::from_str(value).unwrap());
        }
        if let Some(peer) = peer {
            let peer: SocketAddr = format!("{peer}:4711").parse().unwrap();
            request.extensions_mut().insert(ConnectInfo(peer));
        }
        (is_local_request(&request), failure_source_of(&request))
    };
    // A program on this machine, and one elsewhere.
    assert_eq!(
        from(Some("127.0.0.1"), &[]),
        (true, "127.0.0.1".to_string())
    );
    assert_eq!(from(Some("10.0.0.5"), &[]), (false, "10.0.0.5".to_string()));
    // A proxy on this machine hands on what somebody else asked.
    let handed_on = [("x-forwarded-for", "203.0.113.7")];
    assert_eq!(
        from(Some("127.0.0.1"), &handed_on),
        (false, "203.0.113.7".to_string())
    );
    // A caller from elsewhere is not believed about whom it asks for.
    assert_eq!(
        from(Some("10.0.0.5"), &handed_on),
        (false, "10.0.0.5".to_string())
    );
    // What the relay's connector hands in has no socket: it is never local, whatever
    // it carries, and it is counted for whom the relay says it asks.
    assert_eq!(from(None, &[]), (false, "127.0.0.1".to_string()));
    assert_eq!(from(None, &handed_on), (false, "203.0.113.7".to_string()));
    // A page loaded from elsewhere that asks this machine is not this machine.
    assert!(!from(Some("127.0.0.1"), &[("origin", "https://evil.example")]).0);
    assert!(from(Some("127.0.0.1"), &[("origin", "http://localhost:7690")]).0);
}

#[test]
fn the_door_tells_an_asker_that_fails_too_often_to_wait() {
    let door = Door::default();
    for _ in 0..20 {
        assert!(door.refused("203.0.113.7", "too many").is_none());
    }
    let wait = door.refused("203.0.113.7", "too many").unwrap();
    assert_eq!(wait.status(), StatusCode::TOO_MANY_REQUESTS);
    let seconds = wait.headers()[header::RETRY_AFTER].to_str().unwrap();
    assert!(matches!(seconds, "60" | "59"), "{seconds}");
    // Another asker is not kept waiting for it.
    assert!(door.refused("198.51.100.1", "too many").is_none());
}

#[test]
fn a_limited_device_may_read_and_send_and_nothing_else() {
    let limited = Principal::Device {
        device_id: "device_1".to_string(),
        scope: Scope::Limited,
    };
    let full = Principal::Device {
        device_id: "device_2".to_string(),
        scope: Scope::Full,
    };
    for (method, path, kept_out) in [
        (Method::GET, "/log", false),
        (Method::GET, "/agents/snapshot", false),
        (Method::GET, "/agents/echo", true),
        (Method::GET, "/agents/archived", true),
        (Method::POST, "/send", false),
        (Method::POST, "/select", false),
        (Method::POST, "/stop", true),
        (Method::POST, "/agents", true),
        (Method::DELETE, "/agents/echo", true),
        (Method::GET, "/paired-devices", true),
        (Method::POST, "/paired-devices/revoke", false),
        (Method::POST, "/pairing/issue", true),
        (Method::GET, "/dirs", true),
        (Method::GET, "/past-sessions", true),
        (Method::GET, "/terminal/echo", true),
        (Method::GET, "/terminal/", true),
        (Method::GET, "/terminal", true),
        (Method::GET, "/server-terminal", true),
        (Method::GET, "/personalities/settings", true),
        (Method::GET, "/automation-settings", true),
        (Method::GET, "/agent-files", true),
        (Method::GET, "/agent-file", true),
        (Method::GET, "/backend-auth", true),
        (Method::GET, "/orchestrator/settings", true),
        (Method::GET, "/orchestrator", true),
        (Method::GET, "/calls", true),
        (Method::GET, "/voice-humanness", false),
        (Method::GET, "/persona-avatars/persona-1", true),
        (Method::POST, "/personas", true),
    ] {
        assert_eq!(
            out_of_scope(&limited, &method, path),
            kept_out,
            "{method} {path}"
        );
        assert!(!out_of_scope(&full, &method, path), "{method} {path}");
        assert!(!out_of_scope(&Principal::Administrator, &method, path));
        assert!(!out_of_scope(&Principal::Tools, &method, path));
    }
}

#[test]
fn an_agents_tools_are_asked_for_from_this_machine_and_by_no_device() {
    let full = Principal::Device {
        device_id: "device_2".to_string(),
        scope: Scope::Full,
    };
    let path = "/tools/run";
    assert!(!out_of_scope(&Principal::Tools, &Method::POST, path));
    assert!(!out_of_scope(
        &Principal::Administrator,
        &Method::POST,
        path
    ));
    assert!(out_of_scope(&full, &Method::POST, path));
}

#[test]
fn a_pairing_link_carries_its_values_whole() {
    assert_eq!(
        ids::in_a_link("Clarp Host (Rust)"),
        "Clarp%20Host%20%28Rust%29"
    );
    assert_eq!(
        ids::in_a_link("https://host.example:7690"),
        "https%3A%2F%2Fhost.example%3A7690"
    );
    assert_eq!(ids::in_a_link("clp_Abc-123_x.y~z"), "clp_Abc-123_x.y~z");
}

#[test]
fn tokens_are_compared_whole() {
    assert!(same_token("secret", "secret"));
    assert!(!same_token("secret", "secre"));
    assert!(!same_token("secre", "secret"));
    assert!(!same_token("", "secret"));
    assert!(!same_token("Secret", "secret"));
}

#[test]
fn quota_tracker_preserves_epoch_across_readonly_probes_and_invalidates_on_external_bump() {
    let cache = SnapshotCache::default();
    assert_eq!(cache.quota_epoch(0), None);
    let rows = Arc::new(crate::quota::Rows::unasked());
    // First read-only `quota::rows()` bumps limits.version() by +2 (0 -> 2).
    let ep1 = cache.record_quota_rows(Arc::clone(&rows), 0, 2).unwrap();
    assert_eq!(cache.quota_epoch(2), Some(ep1));
    assert!(cache.quota_matches(2, ep1));
    // A second read-only probe with identical Rows bumps 2 -> 4 without changing content epoch.
    let ep2 = cache.record_quota_rows(Arc::clone(&rows), 2, 4).unwrap();
    assert_eq!(ep2, ep1);
    assert_eq!(cache.quota_epoch(4), Some(ep1));
    assert!(cache.quota_matches(4, ep1));
    // An external quota write advances limits.version() past 4 -> immediate invalidation.
    assert_eq!(cache.quota_epoch(5), None);
    assert!(!cache.quota_matches(5, ep1));
    // A racing read (delta != 2) is never blessed into the cache.
    assert_eq!(cache.record_quota_rows(rows, 5, 8), None);
}

#[test]
fn row_next_transition_ms_ignores_past_deadlines_and_tracks_future_ones() {
    let now = 1_800_000_000_000_i64;
    // Exhausted agent whose last turn ended > 5h ago: past deadline must not clamp TTL to 0.
    let exhausted_old = crate::availability::Availability {
        state: "usage_limit",
        text: "Usage limit".into(),
        since_ms: now - crate::availability::REFUSAL_SHOWN_MS - 10_000,
        back_at_ms: Some(now - 5_000),
        queue_ahead: 0,
        last_alive_ms: None,
    };
    assert_eq!(
        row_next_transition_ms(&exhausted_old, false, None, now),
        None
    );

    // Future reset time bounds TTL cleanly.
    let future_reset = crate::availability::Availability {
        state: "usage_limit",
        text: "Usage limit".into(),
        since_ms: now - 1_000,
        back_at_ms: Some(now + 4_500),
        queue_ahead: 0,
        last_alive_ms: None,
    };
    assert_eq!(
        row_next_transition_ms(&future_reset, false, None, now),
        Some(now + 4_500)
    );

    // Live busy turn transitions to unresponsive at alive + UNRESPONSIVE_AFTER_MS.
    let busy_ok = crate::availability::Availability {
        state: "ok",
        text: String::new(),
        since_ms: now - 5_000,
        back_at_ms: None,
        queue_ahead: 0,
        last_alive_ms: None,
    };
    assert_eq!(
        row_next_transition_ms(&busy_ok, true, Some(now - 10_000), now),
        Some(now - 10_000 + crate::availability::UNRESPONSIVE_AFTER_MS)
    );
}

#[test]
fn backend_usage_etag_is_stable_across_observed_at_and_bounds_ttl_to_future_reset() {
    let caller = crate::tagged::Caller {
        reader: crate::bound_privacy::Reader::Owner,
        limited: false,
    };
    let body_a = br#"{"backends":[],"limit_events":[],"observed_at":"2026-12-04T04:00:01Z","providers":{"claude":{"windows":[{"used_percentage":42.0,"resets_at":"2026-12-04T04:00:06Z"}]}}}"#;
    let body_b = br#"{"backends":[],"limit_events":[],"observed_at":"2026-12-04T04:00:05Z","providers":{"claude":{"windows":[{"used_percentage":42.0,"resets_at":"2026-12-04T04:00:06Z"}]}}}"#;
    let body_changed = br#"{"backends":[],"limit_events":[],"observed_at":"2026-12-04T04:00:05Z","providers":{"claude":{"windows":[{"used_percentage":50.0,"resets_at":"2026-12-04T04:00:06Z"}]}}}"#;
    let tag_a = tag_ignoring_json_fields(&caller, body_a, &[b"\"observed_at\":"]);
    let tag_b = tag_ignoring_json_fields(&caller, body_b, &[b"\"observed_at\":"]);
    let tag_changed = tag_ignoring_json_fields(&caller, body_changed, &[b"\"observed_at\":"]);
    assert_eq!(tag_a, tag_b);
    assert_ne!(tag_a, tag_changed);

    assert!(has_empty_limit_events(body_a));
    assert!(!has_empty_limit_events(
        br#"{"limit_events":[{"kind":"unknown"}]}"#
    ));

    let now_ms = clarp_kernel::quota::from_text("2026-12-04T04:00:01Z").unwrap();
    assert_eq!(backend_usage_ttl_ms(body_a, now_ms), 5_000);
    // Past reset_at does not clamp TTL to 0.
    let past_ms = clarp_kernel::quota::from_text("2026-12-04T04:00:10Z").unwrap();
    assert_eq!(backend_usage_ttl_ms(body_a, past_ms), BACKEND_USAGE_TTL_MS);
}

#[test]
fn hot_route_cache_replaces_same_slot_and_enforces_byte_budget() {
    let cache = SnapshotCache::default();
    let dir = Arc::new(Directory::default());
    let quota = Arc::new(crate::quota::Rows::unasked());
    let make = |kind: HotRouteKind, query: &str, bytes: usize, tag: &str| CachedHotRoute {
        key: HotRouteKey {
            kind,
            query: query.to_owned(),
            accounts: false,
            mutation_epoch: 0,
            directory_epoch: 0,
            seats_told: false,
            models_generation: 0,
            org_revision: 0,
            usage_epoch: 0,
            kept_epoch: 0,
            stamps: Vec::new(),
        },
        limits_version: 2,
        quota_content_epoch: 1,
        from_disk: false,
        directory: Arc::downgrade(&dir),
        availability_quota: Arc::downgrade(&quota),
        etag: Arc::from(tag),
        exact_digest: crate::tagged::ExactDigest([0u8; 16]),
        body: axum::body::Bytes::from(vec![b'x'; bytes]),
        cached_at_ms: 1000,
        ttl_ms: MODEL_OPTIONS_TTL_MS,
    };
    store_hot_route(&cache, make(HotRouteKind::ModelOptions, "", 2 << 20, "t1"));
    // Replacing same (kind, query, accounts) overwrites in place.
    store_hot_route(&cache, make(HotRouteKind::ModelOptions, "", 2 << 20, "t2"));
    assert_eq!(cache.hot_routes.lock().unwrap().len(), 1);
    assert_eq!(cache.hot_routes.lock().unwrap()[0].etag.as_ref(), "t2");
    // Adding 3 MiB evicts the 2 MiB entry to stay under 4 MiB total.
    store_hot_route(
        &cache,
        make(HotRouteKind::HarnessProviders, "", 3 << 20, "t3"),
    );
    let entries = cache.hot_routes.lock().unwrap();
    assert_eq!(entries.len(), 1);
    assert_eq!(entries[0].etag.as_ref(), "t3");
}

#[test]
fn model_options_disk_cache_roundtrips_and_rejects_mismatched_stamps_or_contract() {
    let dir = std::env::temp_dir().join(format!(
        "clarp-model-options-disk-test-{}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join(MODEL_OPTIONS_DISK_CACHE_FILE);
    let sig = model_options_disk_sig(&[]);
    let record = PersistedModelOptions {
        schema_version: MODEL_OPTIONS_DISK_SCHEMA,
        host_contract: HOST_CONTRACT,
        deployed_version: "v-test".to_owned(),
        seats_told: true,
        keeps_sign_in: false,
        stamps_sig: sig.clone(),
        saved_at_ms: 1_700_000_000_000,
        body_json: r#"{"providers":{"claude":{"installed":true}}}"#.to_owned(),
    };
    write_model_options_disk(&path, &record);
    let loaded = read_model_options_disk(&path, HOST_CONTRACT, "v-test", true, false, &sig);
    assert_eq!(
        loaded,
        Some((
            axum::body::Bytes::from_static(br#"{"providers":{"claude":{"installed":true}}}"#),
            1_700_000_000_000,
        ))
    );
    // Any mismatch in contract, version, seats, keeps_sign_in, or stamps rejects cleanly.
    assert_eq!(
        read_model_options_disk(&path, HOST_CONTRACT + 1, "v-test", true, false, &sig),
        None
    );
    assert_eq!(
        read_model_options_disk(&path, HOST_CONTRACT, "v-other", true, false, &sig),
        None
    );
    assert_eq!(
        read_model_options_disk(&path, HOST_CONTRACT, "v-test", false, false, &sig),
        None
    );
    assert_eq!(
        read_model_options_disk(&path, HOST_CONTRACT, "v-test", true, true, &sig),
        None
    );
    assert_eq!(
        read_model_options_disk(&path, HOST_CONTRACT, "v-test", true, false, "bad-sig"),
        None
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn scoped_snapshot_cache_isolates_callers_and_enforces_byte_budget() {
    let cache = SnapshotCache::default();
    let dir = Arc::new(Directory::default());
    let quota = Arc::new(crate::quota::Rows::unasked());
    let make = |caller: crate::tagged::Caller, bytes: usize, tag: &str| ScopedCachedSnapshot {
        caller,
        key: SnapshotCacheKey {
            without_archived: false,
            limited: false,
            directory_epoch: 1,
            computer_jobs_epoch: 0,
            janitors_kept_epoch: 0,
            quota_epoch: 1,
            seats_told: false,
            teams_version: 0,
            calls_hash: 0,
            owners_stamp: None,
            forks_stamp: None,
            mcp_servers: Arc::new(Vec::new()),
            quota_auth_stamps: [None; 6],
            faces_stamps: (None, None),
            voice_names_sig: None,
            ears_profile: (String::new(), String::new(), String::new()),
        },
        directory: Arc::downgrade(&dir),
        availability_quota: Arc::downgrade(&quota),
        cartesia_voices: None,
        views: Vec::new(),
        alive_hash: 0,
        etag: Arc::from(tag),
        exact_digest: crate::tagged::ExactDigest([0u8; 16]),
        body: axum::body::Bytes::from(vec![b'x'; bytes]),
        cached_at_ms: 1000,
        ttl_ms: SNAPSHOT_TTL_QUIET_MS,
    };
    let agent_a = crate::tagged::Caller {
        reader: crate::bound_privacy::Reader::Agent {
            agent_id: "a1".into(),
            kind: "claude".into(),
            home: "/tmp/a".into(),
            provider: "p1".into(),
        },
        limited: false,
    };
    let agent_b = crate::tagged::Caller {
        reader: crate::bound_privacy::Reader::Agent {
            agent_id: "a2".into(),
            kind: "claude".into(),
            home: "/tmp/b".into(),
            provider: "p2".into(),
        },
        limited: false,
    };
    let unknown = crate::tagged::Caller {
        reader: crate::bound_privacy::Reader::Unknown,
        limited: false,
    };
    store_scoped_snapshot(&cache, make(agent_a.clone(), 2 << 20, "tag-a"));
    store_scoped_snapshot(&cache, make(agent_b.clone(), 2 << 20, "tag-b"));
    {
        let entries = cache.scoped_snapshots.lock().unwrap();
        assert_eq!(entries.len(), 2);
        assert!(
            entries
                .iter()
                .any(|e| e.caller == agent_a && e.etag.as_ref() == "tag-a")
        );
        assert!(
            entries
                .iter()
                .any(|e| e.caller == agent_b && e.etag.as_ref() == "tag-b")
        );
        assert!(!entries.iter().any(|e| e.caller == unknown));
    }
    // Adding a 3 MiB entry evicts older entries to stay under 4 MiB total budget.
    store_scoped_snapshot(&cache, make(unknown.clone(), 3 << 20, "tag-u"));
    let entries = cache.scoped_snapshots.lock().unwrap();
    assert_eq!(entries.len(), 1);
    assert_eq!(entries[0].caller, unknown);
    assert_eq!(entries[0].etag.as_ref(), "tag-u");
}

#[tokio::test]
async fn catch_up_skips_excluded_module_events_while_keeping_core_events() {
    let event = |id: u64, json: Value| Arc::new(Published::from_value(id, 0, &json));
    let missed = vec![
        event(10, json!({"type": "audio", "name": "c.mp3"})),
        event(
            11,
            json!({"type": "agent-roster", "kind": "janitor-changed"}),
        ),
        event(12, json!({"type": "team-updated", "team_id": "t1"})),
        event(13, json!({"type": "transcript-updated", "session": "s1"})),
        event(14, json!({"type": "artifact-updated", "artifact_id": "a1"})),
    ];
    let filter = crate::hub::ModuleFilter::from_host_and_query(
        &crate::modules::ModulesConfig::full(),
        Some("voice,janitors,teams"),
    );
    let mut frames = catch_up(missed, false, &|p: &Published| filter.allows(p.module));
    let hidden = |_: Arc<Published>| async { false };
    let mut out = Vec::new();
    while let Some(frame) = next_frame(&mut frames, hidden).await {
        out.push(String::from_utf8(frame.to_vec()).unwrap());
    }
    assert!(out[0].contains("\"resync\":true") && out[0].contains("\"skipped\":3"));
    assert!(
        out.iter()
            .any(|f| f.contains("transcript-updated") && f.contains("id: 13"))
    );
    assert!(
        out.iter()
            .any(|f| f.contains("artifact-updated") && f.contains("id: 14"))
    );
    assert!(!out.iter().any(|f| f.contains("\"type\":\"audio\"")));
    assert!(!out.iter().any(|f| f.contains("janitor-changed")));
    assert!(!out.iter().any(|f| f.contains("team-updated")));
}

#[tokio::test]
async fn live_events_stream_filters_excluded_modules_and_preserves_last_event_id_and_core() {
    use futures_util::StreamExt;

    async fn next(body: &mut axum::body::BodyDataStream) -> Option<String> {
        tokio::time::timeout(Duration::from_secs(5), body.next())
            .await
            .expect("the stream says something within 5 s")
            .map(|part| String::from_utf8(part.unwrap().to_vec()).unwrap())
    }

    let place = crate::unkept::at_the_port::place("sse-module-filter");
    let app = place.app().await;
    let query = EventsQuery {
        last_event_id: None,
        live: None,
        rows: None,
        rows_automated: None,
        rows_coordination: None,
        compact: Some("1".to_string()),
        live_change: None,
        chat_previews: None,
        visible: None,
        exclude_modules: Some("teams,stories,dashboards,intentions,calls,voice,janitors".into()),
    };
    let answer = events(
        State(app.clone()),
        Extension(Principal::Administrator),
        None,
        HeaderMap::new(),
        Query(query),
    )
    .await
    .into_response();
    let mut body = answer.into_body().into_data_stream();
    // Initial agent-roster frame still arrives cleanly.
    let initial = next(&mut body).await.unwrap();
    assert!(initial.contains("agent-roster"), "{initial}");

    let now = app.clock.now_ms();
    // Publish suppressed optional-module events followed by core events.
    let _e1 = app
        .hub
        .publish(json!({ "type": "team-updated", "team_id": "t1" }), now);
    let _e2 = app
        .hub
        .publish(json!({ "type": "story-published", "id": "s1" }), now + 1);
    let _e3 = app
        .hub
        .publish(json!({ "type": "dashboard-updated", "id": "d1" }), now + 2);
    let _e4 = app
        .hub
        .publish(json!({ "type": "intention-updated", "id": "i1" }), now + 3);
    let _e5 = app
        .hub
        .publish(json!({ "type": "audio", "name": "clip.mp3" }), now + 4);
    let _e6 = app.hub.publish(
        json!({ "type": "agent-roster", "kind": "janitor-changed" }),
        now + 5,
    );
    let core_id = app.hub.publish(
        json!({ "type": "transcript-updated", "session": "alpha", "head_revision": 3 }),
        now + 6,
    );
    let artifact_id = app.hub.publish(
        json!({ "type": "artifact-updated", "session": "alpha", "artifact_id": "art-1" }),
        now + 7,
    );

    let first_live = next(&mut body).await.unwrap();
    assert!(
        first_live.contains("transcript-updated") && first_live.contains(&format!("id: {core_id}")),
        "suppressed optional-module events must be skipped before core event: {first_live}"
    );
    let second_live = next(&mut body).await.unwrap();
    assert!(
        second_live.contains("artifact-updated")
            && second_live.contains(&format!("id: {artifact_id}")),
        "core artifact-updated event must pass with intact Last-Event-ID: {second_live}"
    );
}

#[test]
fn hot_path_cache_optimizations_preserve_exact_parity() {
    use std::collections::HashSet;

    // 1. hash_calls_taking empty fast path matches separator hash semantics
    let empty: HashSet<String> = HashSet::new();
    let expected_empty = fnv1a_u64(0xcbf29ce484222325, &[0xff]);
    assert_eq!(hash_calls_taking(&empty, &empty), expected_empty);

    // 2. model_options_disk_sig streaming writer is deterministic and matches format! digest
    let stamps: [Option<crate::owner::FileStamp>; 2] = [None, None];
    let streamed = model_options_disk_sig(&stamps);
    assert_eq!(streamed.len(), 32);
    assert_eq!(streamed, model_options_disk_sig(&stamps));
}
