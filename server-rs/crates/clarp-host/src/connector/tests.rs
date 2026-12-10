use std::sync::atomic::{AtomicUsize, Ordering};

use super::*;
use crate::line::testing;

/// The work of one socket of the relay's, asked of the route of the tests: what it
/// says to the session, where the phone's words go in, and the work itself.
fn a_conversation(
    served: &Arc<AtomicUsize>,
    path: &str,
) -> (mpsc::Receiver<Said>, Hearer, tokio::task::JoinHandle<()>) {
    async fn broken() -> Response {
        panic!("a route that fails altogether")
    }
    let router = Router::new()
        .route("/echo", testing::echo(served.clone()))
        .route("/broken", get(broken));
    let (say, said) = mpsc::channel::<Said>(WAITING_MOST);
    let meta = Meta {
        path: path.to_string(),
        headers: Map::new(),
        method: json!("GET"),
        passthrough: false,
    };
    let (line, carrier) = Line::new();
    let heard = carrier.heard.clone();
    let local = "127.0.0.1:7690".to_string();
    let work = conversation(router, say, (5, 9), meta, (line, carrier), local);
    (said, heard, tokio::spawn(work))
}

/// The next frame a socket's work says: its kind and what it carries.
async fn frame(said: &mut mpsc::Receiver<Said>) -> (u8, Vec<u8>) {
    match next(said).await {
        Some(Said::Frame { sid, serial, frame }) => {
            assert_eq!((sid, serial), (5, 9));
            let (kind, of, payload) = rules::parsed(&frame).unwrap();
            assert_eq!(of, 5);
            (kind, payload.to_vec())
        }
        Some(Said::Done { .. }) => panic!("the work is done"),
        None => panic!("the work is gone"),
    }
}

/// The next thing a socket's work says, when it says anything in time: a wrong rule
/// fails a test, and does not keep it waiting.
async fn next(said: &mut mpsc::Receiver<Said>) -> Option<Said> {
    let said = tokio::time::timeout(Duration::from_secs(10), said.recv()).await;
    said.expect("the work of a socket says something in time")
}

/// The work says that it is done, and nothing after.
async fn done(said: &mut mpsc::Receiver<Said>) {
    assert!(matches!(
        next(said).await,
        Some(Said::Done { sid: 5, serial: 9 })
    ));
    assert!(next(said).await.is_none());
}

fn closed(code: u16, reason: &str) -> (u8, Vec<u8>) {
    let said = json!({ "code": code, "reason": reason });
    (
        rules::WS_CLOSE,
        rules::json_frame(rules::WS_CLOSE, 5, &said)[5..].to_vec(),
    )
}

#[tokio::test]
async fn a_socket_of_the_relays_is_told_open_carried_and_closed_with_its_routes_code() {
    let served = Arc::new(AtomicUsize::new(0));
    let (mut said, heard, _work) = a_conversation(&served, "/echo");
    // The relay is told that the socket is open, and then what the route tells: each
    // thing with its kind before it, one for a text and nought for bytes.
    assert_eq!(
        frame(&mut said).await,
        (rules::WS_ACCEPT, br#"{"ok":true}"#.to_vec())
    );
    assert_eq!(
        frame(&mut said).await,
        (rules::WS_MSG, b"\x01ready".to_vec())
    );
    heard.said(Heard::Text("hello".into())).unwrap();
    assert_eq!(
        frame(&mut said).await,
        (rules::WS_MSG, b"\x01text: hello".to_vec())
    );
    heard.said(Heard::Bytes(vec![1, 2, 3])).unwrap();
    assert_eq!(frame(&mut said).await, (rules::WS_MSG, vec![0, 3, 2, 1]));
    assert_eq!(served.load(Ordering::SeqCst), 1);
    // The route closes: the phone's socket is closed with the route's code and the
    // connector's own word, and the work is done.
    heard.said(Heard::Text("bye".into())).unwrap();
    assert_eq!(
        frame(&mut said).await,
        closed(4001, "Host connection closed")
    );
    done(&mut said).await;
    testing::nobody_is_served(&served).await;

    // A route that is done without a word is closed as one that ended well.
    let (mut said, heard, _work) = a_conversation(&served, "/echo");
    assert_eq!(frame(&mut said).await.0, rules::WS_ACCEPT);
    assert_eq!(
        frame(&mut said).await,
        (rules::WS_MSG, b"\x01ready".to_vec())
    );
    heard.said(Heard::Text("end".into())).unwrap();
    assert_eq!(
        frame(&mut said).await,
        closed(1000, "Host connection closed")
    );
    done(&mut said).await;

    // What the Host does not open is closed as a socket that failed: a path that is
    // no route, and a route that fails altogether, which fails no other stream.
    for path in ["/nothing-here", "/broken"] {
        let (mut said, _heard, _work) = a_conversation(&served, path);
        assert_eq!(
            frame(&mut said).await,
            closed(1011, "Host WebSocket failed"),
            "{path}"
        );
        done(&mut said).await;
    }

    // The phone goes: the work is ended, and the route hears that nobody is there,
    // also when it listens to nothing.
    for word in ["hello", "deaf"] {
        let (mut said, heard, work) = a_conversation(&served, "/echo");
        assert_eq!(frame(&mut said).await.0, rules::WS_ACCEPT);
        assert_eq!(frame(&mut said).await.0, rules::WS_MSG);
        heard.said(Heard::Text(word.into())).unwrap();
        assert_eq!(frame(&mut said).await.0, rules::WS_MSG);
        assert_eq!(served.load(Ordering::SeqCst), 1);
        work.abort();
        drop(heard);
        testing::nobody_is_served(&served).await;
    }
}

#[test]
fn the_owners_file_turns_the_relay_on_with_one_word() {
    assert!(turned_on("[network]\nrelay_enabled = true\n"));
    assert!(!turned_on("[network]\nrelay_enabled = false\n"));
    assert!(!turned_on("[network]\nmode = \"tailscale\"\n"));
    assert!(!turned_on("[server]\nrelay_enabled = true\n"));
    assert!(!turned_on("relay_enabled = true\n"));
    assert!(!turned_on("[network]\nrelay_enabled = \"true\"\n"));
    assert!(!turned_on(""));
    assert!(!turned_on("no settings at all ["));
}

#[test]
fn a_host_that_is_told_of_no_relay_says_so_and_pairs_through_none() {
    let connector = Connector::default();
    assert_eq!(
        connector.status(),
        json!({ "enabled": false, "state": "disabled" })
    );
    assert_eq!(connector.pairing_url(), None);
}

#[test]
fn a_relay_that_is_turned_on_and_cannot_be_used_says_why() {
    let connector = Connector {
        enabled: true,
        invalid: Some("relay credential file must be private (chmod 600)".to_string()),
        ..Connector::default()
    };
    assert_eq!(
        connector.status(),
        json!({
            "configured": false,
            "enabled": true,
            "state": "invalid",
            "error": "relay credential file must be private (chmod 600)",
        })
    );
    assert_eq!(connector.pairing_url(), None);
}

#[test]
fn a_relay_that_is_used_is_shown_as_the_python_host_shows_it() {
    let key = "ab".repeat(32);
    let settings = Settings::new("https://relay.example/", "workstation-a-test", &key).unwrap();
    let connector = Connector {
        enabled: true,
        settings: Some(settings),
        ..Connector::default()
    };
    connector.is("connected");
    let status = connector.status();
    assert_eq!(
        serde_json::to_string(&status).unwrap(),
        "{\"configured\":true,\"url\":\"https://relay.example\",\"host_id\":\"workstation-a-test\",\
         \"pairing_url\":\"https://relay.example/h/workstation-a-test\",\"enabled\":true,\
         \"state\":\"connected\"}"
    );
    assert!(!status.to_string().contains(&key));
    assert_eq!(
        connector.pairing_url().as_deref(),
        Some("https://relay.example/h/workstation-a-test")
    );
}

#[test]
fn what_is_known_of_a_lost_session_is_written_as_the_python_connector_writes_it() {
    // The socket died without a word.
    let dropped = Lost::closed(None, None);
    assert_eq!(
        Value::Object(dropped.detail()),
        json!({
            "error_type": "ConnectionClosedError", "code": 1006, "reason": "",
            "rcvd_code": null, "rcvd_reason": null, "sent_code": null, "sent_reason": null,
            "rcvd_then_sent": null,
        })
    );
    assert_eq!(dropped.received(), None);
    // Another connector took this Host's name.
    let replaced = Lost::closed(Some((1012, "replaced".to_string())), None);
    assert_eq!(replaced.received(), Some(rules::REPLACED));
    assert_eq!(replaced.kind, "ConnectionClosedError");
    assert_eq!(replaced.detail()["rcvd_then_sent"], json!(true));
    assert_eq!(replaced.detail()["sent_code"], json!(1012));
    // The relay went away in order.
    let away = Lost::closed(Some((1001, String::new())), None);
    assert_eq!(away.kind, "ConnectionClosedOK");
    // The relay stopped answering, and the Host said so before it left.
    let silent = Lost::closed(None, Some((1011, "keepalive ping timeout".to_string())));
    assert_eq!(silent.detail()["code"], json!(1006));
    assert_eq!(silent.detail()["sent_code"], json!(1011));
    assert_eq!(silent.detail()["rcvd_then_sent"], json!(null));
    // A dial the relay refused, and one that never arrived.
    let refused = std::io::Error::from_raw_os_error(111);
    let refused = lost_from_dial(&SocketError::Io(refused));
    assert_eq!(
        Value::Object(refused.detail()),
        json!({ "error_type": "ConnectionRefusedError", "errno": 111 })
    );
    assert_eq!(
        Value::Object(Lost::of_kind("TimeoutError").detail()),
        json!({ "error_type": "TimeoutError" })
    );
}

#[tokio::test]
async fn tcp_keepalive_is_enabled_on_relay_socket() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let accept = tokio::spawn(async move { listener.accept().await.unwrap() });
    let client = tokio::net::TcpStream::connect(addr).await.unwrap();
    let (_server, _) = accept.await.unwrap();

    enable_tcp_keepalive(&client);

    assert!(rustix::net::sockopt::socket_keepalive(&client).unwrap());
    assert_eq!(
        rustix::net::sockopt::tcp_keepidle(&client).unwrap(),
        TCP_KEEPALIVE_IDLE
    );
    assert_eq!(
        rustix::net::sockopt::tcp_keepintvl(&client).unwrap(),
        TCP_KEEPALIVE_INTERVAL
    );
    assert_eq!(
        rustix::net::sockopt::tcp_keepcnt(&client).unwrap(),
        TCP_KEEPALIVE_COUNT
    );
}

#[tokio::test]
async fn serve_keepalive_handles_text_pong_and_flushes_server_ping() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let server = tokio::spawn(async move {
        let (tcp, _) = listener.accept().await.unwrap();
        let mut ws = tokio_tungstenite::accept_async(tcp).await.unwrap();
        // Receive first keepalive burst: protocol Ping + text "ping".
        // Answer only with text "pong" (no protocol Pong) to verify DO auto-response
        // satisfies the keepalive deadline.
        let mut saw_ping = false;
        let mut saw_text_ping = false;
        for _ in 0..4 {
            let msg = tokio::time::timeout(Duration::from_secs(2), ws.next())
                .await
                .unwrap()
                .unwrap()
                .unwrap();
            match msg {
                Message::Ping(_) => saw_ping = true,
                Message::Text(t) if t.as_str() == "ping" => {
                    saw_text_ping = true;
                    ws.send(Message::Text("pong".into())).await.unwrap();
                }
                _ => {}
            }
            if saw_ping && saw_text_ping {
                break;
            }
        }
        assert!(saw_ping && saw_text_ping);
        // Send a server-initiated Ping and verify the connector flushes Pong promptly.
        ws.send(Message::Ping(b"probe".to_vec().into()))
            .await
            .unwrap();
        let mut saw_client_pong = false;
        for _ in 0..6 {
            let msg = tokio::time::timeout(Duration::from_secs(2), ws.next())
                .await
                .unwrap()
                .unwrap()
                .unwrap();
            match msg {
                Message::Pong(payload) if payload.as_ref() == b"probe" => {
                    saw_client_pong = true;
                    break;
                }
                Message::Text(t) if t.as_str() == "ping" => {
                    ws.send(Message::Text("pong".into())).await.unwrap();
                }
                _ => {}
            }
        }
        assert!(saw_client_pong, "connector must flush Pong for server Ping");
        // Wait past pong_within while answering text "pong" to confirm session stayed alive.
        tokio::time::sleep(Duration::from_millis(120)).await;
        ws.close(Some(CloseFrame {
            code: CloseCode::Normal,
            reason: "done".into(),
        }))
        .await
        .unwrap();
    });

    let (socket, _) = tokio_tungstenite::connect_async(format!("ws://{addr}"))
        .await
        .unwrap();
    let (lost, torn) = serve_with_keepalive(
        &Router::new(),
        socket,
        "127.0.0.1:7690",
        Duration::from_millis(40),
        Duration::from_millis(180),
    )
    .await;
    server.await.unwrap();
    assert_eq!(lost.kind, "ConnectionClosedOK");
    assert_eq!(lost.received(), Some((1000, "done")));
    assert_eq!(torn, (0, 0));
}

#[tokio::test]
async fn serve_keepalive_detects_silent_dead_peer_and_closes_1011() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let server = tokio::spawn(async move {
        let (tcp, _) = listener.accept().await.unwrap();
        // Use accept_async with manual read loop that never responds to pings:
        // note tokio-tungstenite auto-queues Pong only when the stream is read/written, so
        // parking the accepted TCP socket without reading simulates a blackholed NAT/peer.
        let _ws = tokio_tungstenite::accept_async(tcp).await.unwrap();
        tokio::time::sleep(Duration::from_secs(3)).await;
    });

    let (socket, _) = tokio_tungstenite::connect_async(format!("ws://{addr}"))
        .await
        .unwrap();
    let started = Instant::now();
    let (lost, torn) = serve_with_keepalive(
        &Router::new(),
        socket,
        "127.0.0.1:7690",
        Duration::from_millis(30),
        Duration::from_millis(90),
    )
    .await;
    assert!(
        started.elapsed() < Duration::from_secs(2),
        "dead peer must be detected promptly, took {:?}",
        started.elapsed()
    );
    assert_eq!(lost.kind, "ConnectionClosedError");
    assert_eq!(
        lost.sent,
        Some((1011, "keepalive ping timeout".to_string()))
    );
    assert_eq!(torn, (0, 0));
    server.abort();
}

#[test]
fn redial_delay_adds_bounded_jitter_and_damps_consecutive_flaps() {
    // First single short drop still uses fast reconnect with bounded jitter (0..15%).
    let fast_lo = redial_delay(rules::REDIAL_FAST_S, Some(1.0), 1, 0.0);
    let fast_hi = redial_delay(rules::REDIAL_FAST_S, Some(1.0), 1, 1.0);
    assert!((fast_lo.as_secs_f64() - 0.3).abs() < 1e-6);
    assert!((fast_hi.as_secs_f64() - 0.3 * 1.15).abs() < 1e-6);

    // Consecutive rapid flaps escalate exponentially up to REDIAL_MAX_S.
    let flap2 = redial_delay(rules::REDIAL_FAST_S, Some(1.0), 2, 0.0);
    let flap3 = redial_delay(rules::REDIAL_FAST_S, Some(1.0), 3, 0.0);
    let flap9 = redial_delay(rules::REDIAL_FAST_S, Some(1.0), 9, 0.0);
    assert!((flap2.as_secs_f64() - 1.0).abs() < 1e-6);
    assert!((flap3.as_secs_f64() - 2.0).abs() < 1e-6);
    assert!((flap9.as_secs_f64() - rules::REDIAL_MAX_S).abs() < 1e-6);

    // Healthy session (>= FLAP_AGE_S) resets flap damping back to fast reconnect.
    let healthy = redial_delay(rules::REDIAL_FAST_S, Some(30.0), 0, 0.0);
    assert!((healthy.as_secs_f64() - 0.3).abs() < 1e-6);

    // Replaced close preserves 5s wait with <=15% jitter (stays in 5.0..5.75s).
    let replaced = redial_delay(rules::REDIAL_REPLACED_S, Some(1.0), 4, 1.0);
    assert!((replaced.as_secs_f64() - 5.75).abs() < 1e-6);
}
