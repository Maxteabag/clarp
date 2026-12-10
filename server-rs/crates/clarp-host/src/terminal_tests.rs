#![allow(clippy::unwrap_used, clippy::expect_used)]

use super::*;

#[tokio::test]
async fn a_terminal_pings_and_reaps_its_pty_after_the_client_goes_silent() {
    use futures_util::StreamExt;
    use tokio_tungstenite::tungstenite::Message;

    let heartbeat = Heartbeat {
        ping_every: Duration::from_millis(50),
        idle: Duration::from_millis(600),
    };
    let ended = std::sync::Arc::new(tokio::sync::Notify::new());
    let serving = ended.clone();
    let router = Router::new().route(
        "/terminal",
        get(move |socket: Socket| async move {
            socket
                .with_heartbeat(heartbeat)
                .open(move |line| async move {
                    serve(
                        line,
                        Program {
                            called: "test".into(),
                            argv: vec![
                                "/bin/sh".into(),
                                "-c".into(),
                                "printf '%s\n' \"$$\"; exec sleep 60".into(),
                            ],
                            cwd: std::env::temp_dir(),
                            env_remove: Vec::new(),
                            env: Vec::new(),
                            _agent: None,
                        },
                    )
                    .await;
                    serving.notify_one();
                })
        }),
    );
    let door = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = door.local_addr().unwrap();
    let host = tokio::spawn(async move { axum::serve(door, router).await.unwrap() });
    let (mut client, _) = tokio_tungstenite::connect_async(format!("ws://{address}/terminal"))
        .await
        .unwrap();

    let mut printed = Vec::new();
    let mut pinged = false;
    let active_for = heartbeat.idle + heartbeat.ping_every;
    let observing = async {
        loop {
            match client.next().await.unwrap().unwrap() {
                Message::Ping(_) => pinged = true,
                Message::Binary(bytes) => printed.extend_from_slice(&bytes),
                other => panic!("terminal ended while the client answered pings: {other:?}"),
            }
        }
    };
    assert!(tokio::time::timeout(active_for, observing).await.is_err());
    assert!(pinged, "the terminal should probe the WebSocket");
    let pid: u32 = std::str::from_utf8(&printed)
        .unwrap()
        .trim()
        .parse()
        .unwrap();
    let stamp = crate::process::start_token(pid);
    assert!(crate::process::is_alive(pid, &stamp));

    // Leave the TCP connection open without polling messages or answering pings.
    tokio::time::timeout(Duration::from_secs(4), ended.notified())
        .await
        .unwrap();
    assert!(
        !crate::process::is_alive(pid, &stamp),
        "the PTY child was reaped"
    );
    drop(client);
    host.abort();
}

#[test]
fn a_tool_this_host_does_not_run_has_no_terminal_here() {
    assert!(clarp_backend::program("muse").is_some());
    assert_eq!(
        clarp_kernel::socket::terminal_of("muse", "abc").unwrap(),
        ["--yolo", "resume", "abc"]
    );
    assert!(clarp_backend::program("opencode").is_some());
    assert_eq!(
        clarp_kernel::socket::terminal_of("opencode", "").unwrap(),
        Vec::<String>::new()
    );
    assert_eq!(
        clarp_kernel::socket::terminal_of("opencode", "ses_1").unwrap(),
        ["--session", "ses_1"]
    );
    assert_eq!(
        clarp_kernel::socket::terminal_of("deepseek", "ses_2").unwrap(),
        ["--session", "ses_2"]
    );
    let none = (
        StatusCode::NOT_IMPLEMENTED,
        "no interactive terminal for the scripted backend".to_string(),
    );
    assert_eq!(command_of("scripted", "a-session"), Err(none));
}

#[tokio::test]
async fn a_resumable_terminal_survives_unexpected_disconnect_and_replays_buffered_output() {
    use futures_util::{SinkExt, StreamExt};
    use tokio_tungstenite::tungstenite::Message;

    let registry = Arc::new(Registry::with_grace(Duration::from_secs(5)));
    let reg = registry.clone();
    let router = Router::new().route(
        "/terminal",
        get(
            move |Query(query): Query<HashMap<String, String>>,
                  headers: HeaderMap,
                  socket: Socket| {
                let reg = reg.clone();
                async move {
                    let token = reconnect_token(&query, &headers).unwrap();
                    let key = ("test".to_string(), token);
                    if let Some(existing) = reg.lookup(&key) {
                        return socket.open(move |line| reattach(line, existing));
                    }
                    let program = Program {
                        called: "resumable-test".into(),
                        argv: vec![
                            "/bin/sh".into(),
                            "-c".into(),
                            "printf 'PID=%s\\n' \"$$\"; \
                                 while IFS= read -r line; do \
                                   case \"$line\" in \
                                     delay) (sleep 0.2; printf 'WHILE_DETACHED\\n') & ;; \
                                     ping) printf 'PONG_PID=%s\\n' \"$$\" ;; \
                                     bye) exit 0 ;; \
                                   esac; \
                                 done"
                                .into(),
                        ],
                        cwd: std::env::temp_dir(),
                        env_remove: Vec::new(),
                        env: Vec::new(),
                        _agent: None,
                    };
                    socket.open(move |line| serve_resumable(reg, key, line, program))
                }
            },
        ),
    );
    let door = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = door.local_addr().unwrap();
    let host = tokio::spawn(async move { axum::serve(door, router).await.unwrap() });
    let url = format!("ws://{address}/terminal?reconnect=tok_1");

    async fn read_until(
        client: &mut tokio_tungstenite::WebSocketStream<
            tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>,
        >,
        needle: &str,
    ) -> String {
        let mut buf = String::new();
        tokio::time::timeout(Duration::from_secs(5), async {
            while !buf.contains(needle) {
                match client.next().await.unwrap().unwrap() {
                    Message::Binary(b) => buf.push_str(&String::from_utf8_lossy(&b)),
                    Message::Ping(_) | Message::Pong(_) => {}
                    other => panic!("unexpected frame waiting for {needle}: {other:?}"),
                }
            }
        })
        .await
        .expect("timed out waiting for output");
        buf
    }

    let (mut first, _) = tokio_tungstenite::connect_async(&url).await.unwrap();
    let banner = read_until(&mut first, "PID=").await;
    let pid: u32 = banner
        .split("PID=")
        .nth(1)
        .unwrap()
        .chars()
        .take_while(|c| c.is_ascii_digit())
        .collect::<String>()
        .parse()
        .unwrap();
    let stamp = crate::process::start_token(pid);
    assert!(crate::process::is_alive(pid, &stamp));

    // Ask the shell to print something after 200ms, then drop the TCP socket abruptly.
    first
        .send(Message::Binary(b"delay\n".to_vec().into()))
        .await
        .unwrap();
    tokio::time::sleep(Duration::from_millis(50)).await;
    drop(first);

    // Wait until the delayed output was produced while detached; PTY must still be alive.
    tokio::time::sleep(Duration::from_millis(350)).await;
    assert!(
        crate::process::is_alive(pid, &stamp),
        "PTY must remain alive during reconnect grace window"
    );

    // Reconnect with the same token: receives buffered output and talks to the same PID!
    let (mut second, _) = tokio_tungstenite::connect_async(&url).await.unwrap();
    let replayed = read_until(&mut second, "WHILE_DETACHED").await;
    assert!(replayed.contains("WHILE_DETACHED"), "{replayed}");
    second
        .send(Message::Binary(b"ping\n".to_vec().into()))
        .await
        .unwrap();
    let pong = read_until(&mut second, &format!("PONG_PID={pid}")).await;
    assert!(pong.contains(&format!("PONG_PID={pid}")), "{pong}");

    // Explicit clean close terminates the PTY immediately instead of waiting for grace.
    second.close(None).await.unwrap();
    let dead = tokio::time::timeout(Duration::from_secs(2), async {
        while crate::process::is_alive(pid, &stamp) {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await;
    assert!(dead.is_ok(), "clean close must reap the PTY immediately");
    host.abort();
}

#[tokio::test]
async fn a_resumable_terminal_reaps_its_pty_when_grace_expires() {
    use futures_util::StreamExt;
    use tokio_tungstenite::tungstenite::Message;

    let registry = Arc::new(Registry::with_grace(Duration::from_millis(250)));
    let reg = registry.clone();
    let router = Router::new().route(
        "/terminal",
        get(
            move |Query(query): Query<HashMap<String, String>>,
                  headers: HeaderMap,
                  socket: Socket| {
                let reg = reg.clone();
                async move {
                    let token = reconnect_token(&query, &headers).unwrap();
                    let key = ("expire".to_string(), token);
                    let program = Program {
                        called: "expire-test".into(),
                        argv: vec![
                            "/bin/sh".into(),
                            "-c".into(),
                            "printf 'PID=%s\\n' \"$$\"; exec sleep 60".into(),
                        ],
                        cwd: std::env::temp_dir(),
                        env_remove: Vec::new(),
                        env: Vec::new(),
                        _agent: None,
                    };
                    socket.open(move |line| serve_resumable(reg, key, line, program))
                }
            },
        ),
    );
    let door = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = door.local_addr().unwrap();
    let host = tokio::spawn(async move { axum::serve(door, router).await.unwrap() });
    let (mut client, _) =
        tokio_tungstenite::connect_async(format!("ws://{address}/terminal?reconnect=tok_2"))
            .await
            .unwrap();

    let mut banner = String::new();
    while !banner.contains('\n') {
        if let Message::Binary(b) = client.next().await.unwrap().unwrap() {
            banner.push_str(&String::from_utf8_lossy(&b));
        }
    }
    let pid: u32 = banner.trim().strip_prefix("PID=").unwrap().parse().unwrap();
    let stamp = crate::process::start_token(pid);
    assert!(crate::process::is_alive(pid, &stamp));

    drop(client);
    // Alive briefly during grace, then reaped once grace expires.
    tokio::time::sleep(Duration::from_millis(80)).await;
    assert!(crate::process::is_alive(pid, &stamp));
    let reaped = tokio::time::timeout(Duration::from_secs(3), async {
        while crate::process::is_alive(pid, &stamp) {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await;
    assert!(reaped.is_ok(), "PTY must be reaped after grace expiry");
    host.abort();
}

#[test]
fn a_size_is_read_as_the_python_host_reads_one_and_what_is_none_is_passed_over() {
    // Columns and rows, each by its name.
    assert_eq!(
        resized(r#"{"resize":{"cols":132,"rows":43}}"#),
        Some((132, 43))
    );
    assert_eq!(
        resized(r#"{"resize":{"rows":43,"cols":132},"x":1}"#),
        Some((132, 43))
    );
    // A side that is not named, or named as nothing, is the side a terminal starts with.
    assert_eq!(resized(r#"{"resize":{}}"#), Some((80, 24)));
    assert_eq!(resized(r#"{"resize":{"cols":100}}"#), Some((100, 24)));
    assert_eq!(resized(r#"{"resize":{"rows":50}}"#), Some((80, 50)));
    for nothing in ["0", "null", "\"\"", "false", "[]", "{}", "0.0"] {
        let said = format!(r#"{{"resize":{{"cols":{nothing},"rows":{nothing}}}}}"#);
        assert_eq!(resized(&said), Some((80, 24)), "{said}");
    }
    // A number as Python's int() reads it: the whole part, a text of digits, a true.
    assert_eq!(
        resized(r#"{"resize":{"cols":100.9,"rows":30.2}}"#),
        Some((100, 30))
    );
    assert_eq!(
        resized(r#"{"resize":{"cols":" 90 ","rows":"1_0"}}"#),
        Some((90, 10))
    );
    assert_eq!(
        resized(r#"{"resize":{"cols":true,"rows":true}}"#),
        Some((1, 1))
    );
    // A side below one is one; the largest a terminal has is taken.
    assert_eq!(
        resized(r#"{"resize":{"cols":-5,"rows":-0.5}}"#),
        Some((1, 1))
    );
    assert_eq!(
        resized(r#"{"resize":{"cols":65535,"rows":65535}}"#),
        Some((65535, 65535))
    );
    // What no terminal has, and what is no number, asks for nothing.
    assert_eq!(resized(r#"{"resize":{"cols":65536,"rows":24}}"#), None);
    assert_eq!(resized(r#"{"resize":{"cols":80,"rows":65536}}"#), None);
    assert_eq!(resized(r#"{"resize":{"cols":1e30,"rows":24}}"#), None);
    assert_eq!(resized(r#"{"resize":{"cols":"wide","rows":24}}"#), None);
    assert_eq!(resized(r#"{"resize":{"cols":80,"rows":"12.5"}}"#), None);
    assert_eq!(resized(r#"{"resize":{"cols":[80],"rows":24}}"#), None);
    assert_eq!(resized(r#"{"resize":{"cols":80,"rows":{"n":24}}}"#), None);
    // And what is no asking for a size at all.
    for other in [
        "",
        "{}",
        "not json",
        "[1,2]",
        "7",
        r#""resize""#,
        r#"{"resize":null}"#,
        r#"{"resize":[80,24]}"#,
        r#"{"resize":"80x24"}"#,
        r#"{"size":{"cols":80,"rows":24}}"#,
    ] {
        assert_eq!(resized(other), None, "{other}");
    }
}
