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

mod requests;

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

#[path = "cache_tests.rs"]
mod cache_tests;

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
