//! Clients against a scripted local HTTP server. Includes ports of
//! tst_native_core::apiClientRejectsCrossOriginAuthenticatedMedia and
//! apiClientDropsRepliesFromPreviousEndpointGeneration.

use std::sync::{Arc, Mutex};
use std::time::Duration;

use clarp_core::endpoint::SseTiming;
use clarp_net::{ApiClient, ApiReply, SseClient, SseSignal};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::mpsc::{UnboundedReceiver, unbounded_channel};
use tokio::time::timeout;
use url::Url;

async fn read_request(socket: &mut TcpStream) -> String {
    let mut buffer = Vec::new();
    let mut chunk = [0u8; 4096];
    while !buffer.windows(4).any(|w| w == b"\r\n\r\n") {
        match socket.read(&mut chunk).await {
            Ok(0) | Err(_) => break,
            Ok(n) => buffer.extend_from_slice(&chunk[..n]),
        }
    }
    String::from_utf8_lossy(&buffer).into_owned()
}

fn json_response(body: &str) -> String {
    format!(
        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    )
}

fn header<'a>(request: &'a str, name: &str) -> Option<&'a str> {
    request.lines().find_map(|line| {
        let (key, value) = line.split_once(':')?;
        key.eq_ignore_ascii_case(name).then(|| value.trim())
    })
}

async fn listen() -> (TcpListener, Url) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = Url::parse(&format!("http://{}", listener.local_addr().unwrap())).unwrap();
    (listener, url)
}

fn api_client() -> (ApiClient, UnboundedReceiver<ApiReply>) {
    let (tx, rx) = unbounded_channel();
    (ApiClient::new(tokio::runtime::Handle::current(), move |reply| { let _ = tx.send(reply); }), rx)
}

async fn next<T>(rx: &mut UnboundedReceiver<T>) -> T {
    timeout(Duration::from_secs(3), rx.recv()).await.expect("reply within 3s").expect("channel open")
}

#[tokio::test]
async fn api_client_rejects_cross_origin_authenticated_media() {
    let (client, mut replies) = api_client();
    client.set_endpoint(Url::parse("https://clarp.example.test").unwrap(), "secret-token");
    client.get_bytes("avatar:external", "https://evil.example.test/portrait.png");
    match next(&mut replies).await {
        ApiReply::Failed { tag, message, .. } => {
            assert_eq!(tag, "avatar:external");
            assert!(message.contains("cross-origin"), "{message}");
        }
        other => panic!("unexpected {other:?}"),
    }

    // A same-origin request that redirects elsewhere must fail before the
    // credential ever reaches the foreign server.
    let (foreign, foreign_url) = listen().await;
    let foreign_connections = Arc::new(Mutex::new(0));
    let counter = foreign_connections.clone();
    tokio::spawn(async move {
        while let Ok((socket, _)) = foreign.accept().await {
            *counter.lock().unwrap() += 1;
            drop(socket);
        }
    });
    let (redirect, redirect_url) = listen().await;
    let location = foreign_url.join("portrait.png").unwrap();
    tokio::spawn(async move {
        while let Ok((mut socket, _)) = redirect.accept().await {
            read_request(&mut socket).await;
            let response = format!("HTTP/1.1 302 Found\r\nLocation: {location}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n");
            let _ = socket.write_all(response.as_bytes()).await;
        }
    });
    client.set_endpoint(redirect_url, "secret-token");
    client.get_bytes("avatar:redirect", "/avatar.png");
    match next(&mut replies).await {
        ApiReply::Failed { tag, message, .. } => {
            assert_eq!(tag, "avatar:redirect");
            assert!(message.contains("redirect"), "{message}");
        }
        other => panic!("unexpected {other:?}"),
    }
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert_eq!(*foreign_connections.lock().unwrap(), 0);
}

#[tokio::test]
async fn api_client_drops_replies_from_previous_endpoint_generation() {
    let (old, old_url) = listen().await;
    let (current, current_url) = listen().await;
    let (release_tx, release_rx) = tokio::sync::oneshot::channel::<()>();
    let (accepted_tx, accepted_rx) = tokio::sync::oneshot::channel::<()>();
    tokio::spawn(async move {
        let (mut socket, _) = old.accept().await.unwrap();
        read_request(&mut socket).await;
        let _ = accepted_tx.send(());
        let _ = release_rx.await;
        let _ = socket.write_all(json_response(r#"{"source":"stale"}"#).as_bytes()).await;
    });
    tokio::spawn(async move {
        while let Ok((mut socket, _)) = current.accept().await {
            read_request(&mut socket).await;
            let _ = socket.write_all(json_response(r#"{"source":"current"}"#).as_bytes()).await;
        }
    });
    let (client, mut replies) = api_client();
    client.set_endpoint(old_url, "");
    client.get("old", "/slow", &[]);
    timeout(Duration::from_secs(2), accepted_rx).await.unwrap().unwrap();
    client.set_endpoint(current_url, "");
    release_tx.send(()).unwrap();
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert!(replies.try_recv().is_err(), "stale reply must be dropped");

    client.get("current", "/now", &[]);
    match next(&mut replies).await {
        ApiReply::Json { tag, object } => {
            assert_eq!(tag, "current");
            assert_eq!(object["source"], "current");
        }
        other => panic!("unexpected {other:?}"),
    }
}

#[tokio::test]
async fn api_requests_carry_auth_and_report_host_errors() {
    let (server, url) = listen().await;
    let requests = Arc::new(Mutex::new(Vec::new()));
    let seen = requests.clone();
    tokio::spawn(async move {
        let mut index = 0;
        while let Ok((mut socket, _)) = server.accept().await {
            let request = read_request(&mut socket).await;
            seen.lock().unwrap().push(request);
            let response = match index {
                0 => json_response(r#"{"ok":true}"#),
                1 => {
                    let body = r#"{"message":"agent is busy"}"#;
                    format!("HTTP/1.1 409 Conflict\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len())
                }
                _ => json_response("[1,2]"),
            };
            index += 1;
            let _ = socket.write_all(response.as_bytes()).await;
        }
    });
    let (client, mut replies) = api_client();
    client.set_endpoint(url.join("base").unwrap(), "tok");
    client.post_json("send", "/send", serde_json::json!({"text": "hi"}), Some(Duration::from_secs(5)));
    assert!(matches!(next(&mut replies).await, ApiReply::Json { tag, .. } if tag == "send"));
    client.delete("stop", "stop");
    match next(&mut replies).await {
        ApiReply::Failed { message, status, .. } => assert_eq!((message.as_str(), status), ("agent is busy", 409)),
        other => panic!("unexpected {other:?}"),
    }
    client.get("list", "/log", &[("session", "rachel"), ("limit", "50")]);
    assert!(matches!(next(&mut replies).await, ApiReply::Failed { message, .. } if message.contains("not an object")));
    let requests = requests.lock().unwrap();
    assert!(requests[0].starts_with("POST /base/send "), "{}", requests[0]);
    assert_eq!(header(&requests[0], "authorization"), Some("Bearer tok"));
    assert_eq!(header(&requests[0], "content-type"), Some("application/json"));
    assert!(requests[1].starts_with("DELETE /base/stop "));
    assert!(requests[2].starts_with("GET /base/log?session=rachel&limit=50 "), "{}", requests[2]);
}

fn fast_timing() -> SseTiming {
    SseTiming {
        watchdog: Duration::from_millis(300),
        initial_reconnect: Duration::from_millis(20),
        maximum_reconnect: Duration::from_millis(100),
    }
}

fn sse_client() -> (SseClient, UnboundedReceiver<SseSignal>) {
    let (tx, rx) = unbounded_channel();
    (SseClient::new(tokio::runtime::Handle::current(), fast_timing(), move |s| { let _ = tx.send(s); }), rx)
}

const SSE_HEADERS: &str = "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nCache-Control: no-cache\r\n\r\n";

#[tokio::test]
async fn sse_reconnects_and_resumes_from_the_last_event_id() {
    let (server, url) = listen().await;
    let requests = Arc::new(Mutex::new(Vec::new()));
    let seen = requests.clone();
    tokio::spawn(async move {
        let mut index = 0;
        while let Ok((mut socket, _)) = server.accept().await {
            let request = read_request(&mut socket).await;
            seen.lock().unwrap().push(request);
            let body = if index == 0 {
                ": connected\n\nid: 1\ndata: {\"type\":\"agent-state\"}\n\nid: 2\ndata: {\"type\":\"transcript-updated\"}\n\n"
            } else {
                "id: 3\ndata: {\"type\":\"agent-roster\"}\n\n"
            };
            index += 1;
            let _ = socket.write_all(format!("{SSE_HEADERS}{body}").as_bytes()).await;
            if index > 1 {
                // Keep the resumed stream open.
                tokio::time::sleep(Duration::from_secs(5)).await;
            }
        }
    });
    let (mut client, mut signals) = sse_client();
    client.set_endpoint(url, "tok");
    client.start();
    let mut events = Vec::new();
    let mut connects = 0;
    while events.len() < 3 {
        match next(&mut signals).await {
            SseSignal::Event(event) => events.push(event["event_id"].clone()),
            SseSignal::Connected(true) => connects += 1,
            _ => {}
        }
    }
    assert_eq!(events, [1, 2, 3]);
    assert_eq!(connects, 2);
    assert_eq!(client.last_event_id(), "3");
    let requests = requests.lock().unwrap();
    assert!(requests[0].starts_with("GET /events "));
    assert_eq!(header(&requests[0], "accept"), Some("text/event-stream"));
    assert_eq!(header(&requests[0], "authorization"), Some("Bearer tok"));
    assert_eq!(header(&requests[0], "last-event-id"), None);
    assert_eq!(header(&requests[1], "last-event-id"), Some("2"));
    drop(requests);
    client.stop();
}

#[tokio::test]
async fn sse_watchdog_reopens_a_silent_stream() {
    let (server, url) = listen().await;
    let connections = Arc::new(Mutex::new(0));
    let counter = connections.clone();
    tokio::spawn(async move {
        while let Ok((mut socket, _)) = server.accept().await {
            read_request(&mut socket).await;
            *counter.lock().unwrap() += 1;
            let _ = socket.write_all(SSE_HEADERS.as_bytes()).await;
            tokio::spawn(async move {
                tokio::time::sleep(Duration::from_secs(10)).await;
                drop(socket);
            });
        }
    });
    let (mut client, mut signals) = sse_client();
    client.set_endpoint(url, "");
    client.start();
    assert_eq!(next(&mut signals).await, SseSignal::Connected(true));
    assert_eq!(next(&mut signals).await, SseSignal::Connected(false));
    assert!(matches!(next(&mut signals).await, SseSignal::Error(m) if m.contains("silent")));
    assert_eq!(next(&mut signals).await, SseSignal::Connected(true));
    assert!(*connections.lock().unwrap() >= 2);
    client.stop();
}

#[tokio::test]
async fn stopped_stream_reports_disconnect_once_and_never_delivers_late_events() {
    let (server, url) = listen().await;
    tokio::spawn(async move {
        while let Ok((mut socket, _)) = server.accept().await {
            read_request(&mut socket).await;
            let _ = socket.write_all(SSE_HEADERS.as_bytes()).await;
            tokio::time::sleep(Duration::from_millis(150)).await;
            let _ = socket.write_all(b"id: 9\ndata: {\"type\":\"late\"}\n\n").await;
            tokio::time::sleep(Duration::from_secs(5)).await;
        }
    });
    let (mut client, mut signals) = sse_client();
    client.set_endpoint(url, "");
    assert!(!client.running());
    client.start();
    assert!(client.running());
    assert_eq!(next(&mut signals).await, SseSignal::Connected(true));
    client.stop();
    assert!(!client.connected() && !client.running());
    assert_eq!(next(&mut signals).await, SseSignal::Connected(false));
    tokio::time::sleep(Duration::from_millis(400)).await;
    assert!(signals.try_recv().is_err(), "no signal after stop");
    // Stopping again is silent.
    client.stop();
    assert!(signals.try_recv().is_err());
}

#[tokio::test]
async fn refused_connections_back_off_and_report_errors() {
    let (server, url) = listen().await;
    drop(server);
    let (mut client, mut signals) = sse_client();
    client.set_endpoint(url, "");
    client.start();
    let started = tokio::time::Instant::now();
    for _ in 0..3 {
        assert!(matches!(next(&mut signals).await, SseSignal::Error(_)));
    }
    // 20 + 40 ms of backoff between the three attempts.
    assert!(started.elapsed() >= Duration::from_millis(60));
    assert!(!client.connected());
    client.stop();
}

/// A gateway's 502 while the Host restarts is a transient error that resumes
/// from `Last-Event-ID`; the Host's own 401/403 refusal emits `Rejected` and
/// stops the stream cleanly instead of spinning forever.
#[tokio::test]
async fn gateway_failures_resume_and_401_stops_stream_cleanly() {
    let (server, url) = listen().await;
    let requests = Arc::new(Mutex::new(Vec::new()));
    let seen = requests.clone();
    tokio::spawn(async move {
        let mut index = 0;
        while let Ok((mut socket, _)) = server.accept().await {
            let request = read_request(&mut socket).await;
            seen.lock().unwrap().push(request);
            let reply = match index {
                0 => format!("{SSE_HEADERS}id: 7\ndata: {{\"type\":\"agent-state\"}}\n\n"),
                1 | 2 => "HTTP/1.1 502 Bad Gateway\r\nContent-Length: 0\r\n\r\n".to_owned(),
                3 => "HTTP/1.1 401 Unauthorized\r\nContent-Length: 0\r\n\r\n".to_owned(),
                _ => format!("{SSE_HEADERS}id: 8\ndata: {{\"type\":\"agent-roster\"}}\n\n"),
            };
            index += 1;
            let _ = socket.write_all(reply.as_bytes()).await;
            if index > 4 {
                tokio::time::sleep(Duration::from_secs(5)).await;
            }
        }
    });
    let (mut client, mut signals) = sse_client();
    client.set_endpoint(url, "tok");
    client.start();
    let mut seen_signals = Vec::new();
    loop {
        let signal = next(&mut signals).await;
        let done = matches!(&signal, SseSignal::Rejected { status: 401, .. });
        seen_signals.push(signal);
        if done {
            break;
        }
    }
    // Wait briefly to prove SseClient stopped and does NOT spin after 401.
    tokio::time::sleep(Duration::from_millis(120)).await;
    let count_after_401 = requests.lock().unwrap().len();
    assert_eq!(count_after_401, 4, "stream must stop after 401 without spinning");

    let errors: Vec<&SseSignal> = seen_signals.iter().filter(|s| matches!(s, SseSignal::Error(_) | SseSignal::Rejected { .. })).collect();
    assert!(matches!(errors[0], SseSignal::Error(m) if m.contains("closed")), "{errors:?}");
    assert!(matches!(errors[1], SseSignal::Error(m) if m.contains("HTTP 502")), "{errors:?}");
    assert!(matches!(errors[2], SseSignal::Error(m) if m.contains("HTTP 502")), "{errors:?}");
    assert!(matches!(errors[3], SseSignal::Rejected { status: 401, .. }), "{errors:?}");
    for resumed in &requests.lock().unwrap()[1..] {
        assert_eq!(header(resumed, "last-event-id"), Some("7"));
    }

    // Re-starting after re-authentication resumes cleanly from event 7.
    client.start();
    loop {
        let signal = next(&mut signals).await;
        if matches!(&signal, SseSignal::Event(e) if e["event_id"] == 8) {
            break;
        }
    }
    assert_eq!(header(&requests.lock().unwrap()[4], "last-event-id"), Some("7"));
    client.stop();
}

/// Returning HTTP 200 and closing immediately with zero events must NOT reset
/// backoff (prevents tight 200-then-EOF reconnect storms).
#[tokio::test]
async fn immediate_200_eof_does_not_reset_reconnect_backoff() {
    use clarp_net::{HEALTHY_STREAM_UPTIME, should_reset_backoff};
    assert!(!should_reset_backoff(Duration::from_millis(100), false));
    assert!(should_reset_backoff(Duration::from_millis(10), true));
    assert!(should_reset_backoff(HEALTHY_STREAM_UPTIME, false));

    let (server, url) = listen().await;
    tokio::spawn(async move {
        for _ in 0..3 {
            if let Ok((mut socket, _)) = server.accept().await {
                let _ = read_request(&mut socket).await;
                let _ = socket.write_all(SSE_HEADERS.as_bytes()).await;
            }
        }
    });
    let (mut client, mut signals) = sse_client();
    client.set_endpoint(url, "tok");
    let started = std::time::Instant::now();
    client.start();
    let mut closes = 0;
    while closes < 3 {
        if matches!(next(&mut signals).await, SseSignal::Error(m) if m.contains("closed")) {
            closes += 1;
        }
    }
    // Attempt 0 sleeps 20ms, attempt 1 sleeps 40ms => >= 60ms (would be ~40ms if reset to 20ms each time).
    assert!(started.elapsed() >= Duration::from_millis(55), "elapsed: {:?}", started.elapsed());
    client.stop();
}

/// The Host gzips JSON for clients that accept it (a `/log` page shrinks
/// about 4x); the API client asks for gzip and reads the compressed reply.
#[tokio::test]
async fn api_client_asks_for_gzip_and_reads_a_compressed_reply() {
    let (listener, url) = listen().await;
    let (client, mut replies) = api_client();
    client.set_endpoint(url, "token");
    client.get("log", "/log", &[("session", "rachel")]);
    let (mut socket, _) = listener.accept().await.unwrap();
    let request = read_request(&mut socket).await;
    assert!(
        header(&request, "accept-encoding").is_some_and(|v| v.contains("gzip")),
        "the request accepts gzip: {request}"
    );
    let body = include_bytes!("fixtures/log.json.gz");
    let head = format!(
        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Encoding: gzip\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        body.len()
    );
    socket.write_all(head.as_bytes()).await.unwrap();
    socket.write_all(body).await.unwrap();
    match next(&mut replies).await {
        ApiReply::Json { tag, object } => {
            assert_eq!(tag, "log");
            assert_eq!(object["latest_revision"], 7);
            assert_eq!(object["turns"].as_array().map(Vec::len), Some(20));
        }
        other => panic!("expected the decompressed JSON, got {other:?}"),
    }
}

#[tokio::test]
async fn a_get_with_a_timeout_fails_when_the_body_stalls() {
    let (server, url) = listen().await;
    tokio::spawn(async move {
        while let Ok((mut socket, _)) = server.accept().await {
            read_request(&mut socket).await;
            // The headers come at once; the megabyte never finishes.
            let _ = socket.write_all(b"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: 1000000\r\n\r\n{\"agents\":[").await;
            tokio::time::sleep(Duration::from_secs(10)).await;
        }
    });
    let (client, mut replies) = api_client();
    client.set_endpoint(url, "");
    client.get_with_timeout("snapshot:1", "/agents/snapshot", Duration::from_millis(300));
    match next(&mut replies).await {
        ApiReply::Failed { tag, message, .. } => {
            assert_eq!(tag, "snapshot:1");
            assert!(message.contains("did not answer within 0.3 s"), "{message}");
        }
        other => panic!("unexpected {other:?}"),
    }
}

#[tokio::test]
async fn api_client_uses_etag_and_returns_cached_body_on_304() {
    let (server, url) = listen().await;
    let seen_inm = Arc::new(Mutex::new(Vec::new()));
    let recorded = seen_inm.clone();
    tokio::spawn(async move {
        let mut index = 0;
        while let Ok((mut socket, _)) = server.accept().await {
            let request = read_request(&mut socket).await;
            recorded.lock().unwrap().push(header(&request, "if-none-match").map(str::to_owned));
            let response = if index == 0 {
                let body = r#"{"items":[{"id":"d1"}]}"#;
                format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nETag: \"v1\"\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                )
            } else {
                "HTTP/1.1 304 Not Modified\r\nETag: \"v1\"\r\nContent-Length: 0\r\nConnection: close\r\n\r\n".to_owned()
            };
            index += 1;
            let _ = socket.write_all(response.as_bytes()).await;
        }
    });
    let (client, mut replies) = api_client();
    client.set_endpoint(url, "tok");
    client.get("att:1", "/attention", &[]);
    match next(&mut replies).await {
        ApiReply::Json { tag, object } => {
            assert_eq!(tag, "att:1");
            assert_eq!(object["items"][0]["id"], "d1");
        }
        other => panic!("unexpected {other:?}"),
    }
    let first = client.take_traffic();
    assert_eq!(first["attention"].requests, 1);
    assert!(first["attention"].bytes > 0);

    client.get("att:2", "/attention", &[]);
    match next(&mut replies).await {
        ApiReply::Json { tag, object } => {
            assert_eq!(tag, "att:2");
            assert_eq!(object["items"][0]["id"], "d1");
        }
        other => panic!("unexpected {other:?}"),
    }
    let second = client.take_traffic();
    assert_eq!(second["attention"].requests, 1);
    assert_eq!(second["attention"].bytes, 0, "304 reads zero body bytes");
    let headers = seen_inm.lock().unwrap();
    assert_eq!(headers.as_slice(), &[None, Some("\"v1\"".to_owned())]);
}

#[tokio::test]
async fn api_client_coalesces_concurrent_poll_gets_and_shares_one_request() {
    let (server, url) = listen().await;
    let count = Arc::new(Mutex::new(0usize));
    let seen = count.clone();
    let (accepted_tx, accepted_rx) = tokio::sync::oneshot::channel::<()>();
    let (release_tx, release_rx) = tokio::sync::oneshot::channel::<()>();
    tokio::spawn(async move {
        let mut accepted_tx = Some(accepted_tx);
        let mut release_rx = Some(release_rx);
        while let Ok((mut socket, _)) = server.accept().await {
            read_request(&mut socket).await;
            *seen.lock().unwrap() += 1;
            if let Some(tx) = accepted_tx.take() {
                let _ = tx.send(());
            }
            if let Some(rx) = release_rx.take() {
                let _ = rx.await;
            }
            let _ = socket.write_all(json_response(r#"{"agents":[]}"#).as_bytes()).await;
        }
    });
    let (client, mut replies) = api_client();
    client.set_endpoint(url, "tok");
    client.get("snap:1", "/agents/snapshot", &[]);
    timeout(Duration::from_secs(2), accepted_rx).await.unwrap().unwrap();
    client.get("snap:2", "/agents/snapshot", &[]);
    release_tx.send(()).unwrap();
    let mut tags = Vec::new();
    for _ in 0..2 {
        match next(&mut replies).await {
            ApiReply::Json { tag, object } => {
                assert_eq!(object["agents"], serde_json::json!([]));
                tags.push(tag);
            }
            other => panic!("unexpected {other:?}"),
        }
    }
    tags.sort();
    assert_eq!(tags, ["snap:1", "snap:2"]);
    assert_eq!(*count.lock().unwrap(), 1, "both callers shared one HTTP request");
}

#[tokio::test]
async fn api_client_keeps_etag_on_same_endpoint_reconnect_and_clears_on_token_change() {
    let (server, url) = listen().await;
    let seen_inm = Arc::new(Mutex::new(Vec::new()));
    let recorded = seen_inm.clone();
    tokio::spawn(async move {
        let mut index = 0;
        while let Ok((mut socket, _)) = server.accept().await {
            let request = read_request(&mut socket).await;
            recorded.lock().unwrap().push(header(&request, "if-none-match").map(str::to_owned));
            let response = if index == 1 {
                "HTTP/1.1 304 Not Modified\r\nETag: \"row-v1\"\r\nContent-Length: 0\r\nConnection: close\r\n\r\n".to_owned()
            } else {
                let body = r#"{"session":"rachel","persona":"Rachel"}"#;
                format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nETag: \"row-v1\"\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                )
            };
            index += 1;
            let _ = socket.write_all(response.as_bytes()).await;
        }
    });
    let (client, mut replies) = api_client();
    client.set_endpoint(url.clone(), "tok-1");
    client.get("row:1", "/agents/rachel", &[]);
    assert!(matches!(next(&mut replies).await, ApiReply::Json { tag, .. } if tag == "row:1"));

    // Reconnecting to the same Host and token keeps the cached ETag.
    client.set_endpoint(url.clone(), "tok-1");
    client.get("row:2", "/agents/rachel", &[]);
    match next(&mut replies).await {
        ApiReply::Json { tag, object } => {
            assert_eq!(tag, "row:2");
            assert_eq!(object["persona"], "Rachel");
        }
        other => panic!("unexpected {other:?}"),
    }

    // Rotating the token clears the cache so no prior credential's entry is reused.
    client.set_endpoint(url, "tok-2");
    client.get("row:3", "/agents/rachel", &[]);
    assert!(matches!(next(&mut replies).await, ApiReply::Json { tag, .. } if tag == "row:3"));

    let headers = seen_inm.lock().unwrap();
    assert_eq!(headers.as_slice(), &[None, Some("\"row-v1\"".to_owned()), None]);
}

#[tokio::test]
async fn api_client_conditional_get_returns_not_modified_and_resets_on_clear_or_token_change() {
    let (server, url) = listen().await;
    let seen_inm = Arc::new(Mutex::new(Vec::new()));
    let recorded = seen_inm.clone();
    tokio::spawn(async move {
        let mut index = 0;
        while let Ok((mut socket, _)) = server.accept().await {
            let request = read_request(&mut socket).await;
            let inm = header(&request, "if-none-match").map(str::to_owned);
            recorded.lock().unwrap().push(inm.clone());
            let response = if inm.as_deref() == Some("W/\"snap-1\"") && index < 3 {
                "HTTP/1.1 304 Not Modified\r\nETag: W/\"snap-1\"\r\nContent-Length: 0\r\nConnection: close\r\n\r\n".to_owned()
            } else {
                let body = r#"{"agents":[],"archived_count":42}"#;
                format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nETag: W/\"snap-1\"\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                )
            };
            index += 1;
            let _ = socket.write_all(response.as_bytes()).await;
        }
    });

    let (client, mut replies) = api_client();
    client.set_endpoint(url.clone(), "tok-1");

    // 1. Cold fetch: 200 OK with ETag.
    client.get_if_modified_with_timeout("snap:1", "/agents/snapshot?include_archived=false", Duration::from_secs(2));
    match next(&mut replies).await {
        ApiReply::Json { tag, object } => {
            assert_eq!(tag, "snap:1");
            assert_eq!(object["archived_count"], 42);
        }
        other => panic!("unexpected {other:?}"),
    }

    // 2. Refresh: sends If-None-Match and returns NotModified (0 JSON decode).
    client.get_if_modified_with_timeout("snap:2", "/agents/snapshot?include_archived=false", Duration::from_secs(2));
    assert_eq!(next(&mut replies).await, ApiReply::NotModified { tag: "snap:2".into() });

    // 3. Same-endpoint reconnect keeps conditional ETag.
    client.set_endpoint(url.clone(), "tok-1");
    client.get_if_modified_with_timeout("snap:3", "/agents/snapshot?include_archived=false", Duration::from_secs(2));
    assert_eq!(next(&mut replies).await, ApiReply::NotModified { tag: "snap:3".into() });

    // 4. Clearing the ETag forces a full 200 OK without If-None-Match.
    client.clear_conditional_etag("/agents/snapshot?include_archived=false");
    client.get_if_modified_with_timeout("snap:4", "/agents/snapshot?include_archived=false", Duration::from_secs(2));
    assert!(matches!(next(&mut replies).await, ApiReply::Json { tag, .. } if tag == "snap:4"));

    // 5. Rotating the token clears all conditional ETags.
    client.set_endpoint(url, "tok-2");
    client.get_if_modified_with_timeout("snap:5", "/agents/snapshot?include_archived=false", Duration::from_secs(2));
    assert!(matches!(next(&mut replies).await, ApiReply::Json { tag, .. } if tag == "snap:5"));

    let headers = seen_inm.lock().unwrap();
    assert_eq!(
        headers.as_slice(),
        &[
            None,
            Some("W/\"snap-1\"".to_owned()),
            Some("W/\"snap-1\"".to_owned()),
            None,
            None,
        ]
    );
}

#[tokio::test]
async fn api_client_list_intentions_with_options_sends_include_uncaptured_query() {
    let (server, url) = listen().await;
    let seen_paths = Arc::new(Mutex::new(Vec::new()));
    let recorded = seen_paths.clone();
    tokio::spawn(async move {
        while let Ok((mut socket, _)) = server.accept().await {
            let request = read_request(&mut socket).await;
            let first = request.lines().next().unwrap_or_default();
            let path = first.split_whitespace().nth(1).unwrap_or_default().to_owned();
            recorded.lock().unwrap().push(path);
            let _ = socket.write_all(json_response(r#"{"items":[],"uncaptured_activity":[]}"#).as_bytes()).await;
        }
    });
    let (client, mut replies) = api_client();
    client.set_endpoint(url, "tok");
    client.list_intentions_with_options("int:1", false);
    assert!(matches!(next(&mut replies).await, ApiReply::Json { tag, .. } if tag == "int:1"));
    client.list_intentions_with_options("int:2", true);
    assert!(matches!(next(&mut replies).await, ApiReply::Json { tag, .. } if tag == "int:2"));
    assert_eq!(seen_paths.lock().unwrap().as_slice(), &["/intentions?include_uncaptured=false", "/intentions"]);
}
