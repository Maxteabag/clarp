//! End-to-end requests against the in-memory Host.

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
        Extension(Presented::Header),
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
        Extension(Presented::Header),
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
