#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::net::SocketAddr;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use futures_util::{SinkExt, StreamExt};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio_tungstenite::tungstenite::Message as Said;

use super::*;

type Client = tokio_tungstenite::WebSocketStream<
    tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>,
>;

/// The route of the tests behind a door of its own: where it listens, and how many
/// sockets it serves.
async fn a_door() -> (SocketAddr, Arc<AtomicUsize>) {
    let served = Arc::new(AtomicUsize::new(0));
    let router = axum::Router::new().route("/echo", testing::echo(served.clone()));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, router).await });
    (address, served)
}

/// No test waits longer than this for what a socket should say: a wrong rule fails a
/// test, and does not keep it waiting.
const PATIENCE: Duration = Duration::from_secs(10);

/// A client whose socket the route opened: it has been told `ready`.
async fn a_client(address: SocketAddr) -> Client {
    let opened = tokio_tungstenite::connect_async(format!("ws://{address}/echo"));
    let opened = tokio::time::timeout(PATIENCE, opened).await;
    let (mut client, _) = opened.expect("the socket is opened in time").unwrap();
    assert_eq!(told(&mut client).await, Said::Text("ready".into()));
    client
}

/// The next thing a client hears of its socket, when it hears anything in time.
async fn next(
    client: &mut Client,
) -> Option<Result<Said, tokio_tungstenite::tungstenite::Error>> {
    let heard = tokio::time::timeout(PATIENCE, client.next()).await;
    heard.expect("the client hears of its socket in time")
}

/// The next thing a client is told, but for the answers to its pings.
async fn told(client: &mut Client) -> Said {
    loop {
        match next(client).await.unwrap().unwrap() {
            Said::Pong(_) => {}
            other => return other,
        }
    }
}

/// What a request written out by hand is answered, to the end of its connection.
async fn answered(address: SocketAddr, headers: &str) -> String {
    let mut stream = tokio::net::TcpStream::connect(address).await.unwrap();
    let request = format!("GET /echo HTTP/1.1\r\nHost: test\r\n{headers}\r\n");
    stream.write_all(request.as_bytes()).await.unwrap();
    let mut answer = String::new();
    let whole = stream.read_to_string(&mut answer);
    let whole = tokio::time::timeout(PATIENCE, whole).await;
    whole
        .expect("the connection is closed after a refusal")
        .unwrap();
    answer
}

#[tokio::test]
async fn a_socket_at_the_door_is_carried_both_ways_and_closed_in_its_routes_words() {
    let (address, served) = a_door().await;
    let mut client = a_client(address).await;
    assert_eq!(served.load(Ordering::SeqCst), 1);

    // A text is heard as a text and bytes as bytes, and each is told in its kind.
    client.send(Said::Text("hello".into())).await.unwrap();
    assert_eq!(told(&mut client).await, Said::Text("text: hello".into()));
    client
        .send(Said::Binary(vec![1, 2, 3].into()))
        .await
        .unwrap();
    assert_eq!(told(&mut client).await, Said::Binary(vec![3, 2, 1].into()));
    // A ping is the library's to answer: the route hears nothing of it.
    client.send(Said::Ping(vec![7].into())).await.unwrap();
    client.send(Said::Text("after".into())).await.unwrap();
    assert_eq!(told(&mut client).await, Said::Text("text: after".into()));
    // The largest message is taken whole.
    let largest = vec![5u8; MESSAGE_MOST];
    client
        .send(Said::Binary(largest.clone().into()))
        .await
        .unwrap();
    assert_eq!(told(&mut client).await, Said::Binary(largest.into()));

    // The route closes the socket in words of its own.
    client.send(Said::Text("bye".into())).await.unwrap();
    let Said::Close(Some(closed)) = told(&mut client).await else {
        panic!("the socket was not closed with a word");
    };
    assert_eq!(
        (u16::from(closed.code), closed.reason.as_str()),
        (4001, "it said bye")
    );
    testing::nobody_is_served(&served).await;

    // A route that is done without a word closes its socket as one that ended well.
    let mut client = a_client(address).await;
    client.send(Said::Text("end".into())).await.unwrap();
    let Said::Close(Some(closed)) = told(&mut client).await else {
        panic!("the socket was not closed with a word");
    };
    assert_eq!(
        (u16::from(closed.code), closed.reason.as_str()),
        (ENDED_WELL, "")
    );
    testing::nobody_is_served(&served).await;

    // A client that closes is answered by the library, and its route hears that
    // nobody is there.
    let mut client = a_client(address).await;
    client.close(None).await.unwrap();
    assert_eq!(told(&mut client).await, Said::Close(None));
    testing::nobody_is_served(&served).await;
    // And so does the route of a client that is gone without a word.
    let client = a_client(address).await;
    assert_eq!(served.load(Ordering::SeqCst), 1);
    drop(client);
    testing::nobody_is_served(&served).await;
}

#[tokio::test]
async fn a_client_at_the_door_that_says_more_than_its_route_takes_is_let_go() {
    let (address, served) = a_door().await;
    let mut client = a_client(address).await;
    client.send(Said::Text("deaf".into())).await.unwrap();
    assert_eq!(told(&mut client).await, Said::Text("deaf".into()));
    // The route hears nothing more. What the client says waits on the line as far
    // as the line holds it, and then the client is let go with a word.
    let piece = 64 * 1024;
    let fit = WAITING_MOST / (piece + WEIGHS_BESIDE);
    assert_eq!(fit, 31);
    for _ in 0..fit {
        let said = Said::Binary(vec![9u8; piece].into());
        client.send(said).await.unwrap();
    }
    let quiet = tokio::time::timeout(Duration::from_millis(300), client.next());
    assert!(
        quiet.await.is_err(),
        "so much is taken, and nothing is said of it"
    );
    assert_eq!(served.load(Ordering::SeqCst), 1);
    client
        .send(Said::Binary(vec![9u8; piece].into()))
        .await
        .unwrap();
    let Said::Close(Some(closed)) = told(&mut client).await else {
        panic!("the socket was not closed with a word");
    };
    assert_eq!(
        (u16::from(closed.code), closed.reason.as_str()),
        SAID_TOO_MUCH
    );
    // And the route, which listens to nothing, learns that nobody is there.
    testing::nobody_is_served(&served).await;

    // So does the route of a client that goes without a word while its route listens
    // to nothing.
    let mut client = a_client(address).await;
    client.send(Said::Text("deaf".into())).await.unwrap();
    assert_eq!(told(&mut client).await, Said::Text("deaf".into()));
    assert_eq!(served.load(Ordering::SeqCst), 1);
    drop(client);
    testing::nobody_is_served(&served).await;

    // A message larger than the largest is not taken: the socket is given up.
    let mut client = a_client(address).await;
    let too_large = vec![5u8; MESSAGE_MOST + 1];
    let _ = client.send(Said::Binary(too_large.into())).await;
    let after = next(&mut client).await;
    assert!(
        !matches!(after, Some(Ok(Said::Binary(_) | Said::Text(_)))),
        "{after:?}"
    );
    testing::nobody_is_served(&served).await;
}

#[tokio::test]
async fn what_asks_for_no_socket_is_told_so_in_the_routes_words() {
    let (address, served) = a_door().await;
    let key = "Sec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\n";
    let version = "Sec-WebSocket-Version: 13\r\n";
    let upgrade = "Upgrade: websocket\r\nConnection: Upgrade\r\n";
    for (what, headers) in [
        ("a plain request", String::new()),
        // What the Python Host does not read as a request for a socket is none here,
        // though the library would open it: a key that is blank, a `Connection` that
        // only resembles, a header said again otherwise.
        (
            "a blank key",
            format!("{upgrade}Sec-WebSocket-Key:   \r\n{version}"),
        ),
        (
            "a connection that resembles",
            format!("Upgrade: websocket\r\nConnection: upgraded\r\n{key}{version}"),
        ),
        (
            "an upgrade said again otherwise",
            format!("{upgrade}Upgrade: h2c\r\n{key}{version}"),
        ),
        // And what the library cannot open is none either.
        ("no version", format!("{upgrade}{key}")),
    ] {
        let answer = answered(address, &headers).await;
        let (head, body) = answer.split_once("\r\n\r\n").unwrap();
        let head = head.to_lowercase();
        assert!(head.starts_with("http/1.1 426 "), "{what}: {answer}");
        assert!(
            head.contains("\r\ncontent-type: text/plain\r\n"),
            "{what}: {head}"
        );
        assert!(head.contains("\r\nconnection: close"), "{what}: {head}");
        assert_eq!(body, testing::NO_SOCKET, "{what}");
    }
    assert_eq!(served.load(Ordering::SeqCst), 0);
    // The same request with all of it is opened.
    let mut stream = tokio::net::TcpStream::connect(address).await.unwrap();
    let request = format!("GET /echo HTTP/1.1\r\nHost: test\r\n{upgrade}{key}{version}\r\n");
    stream.write_all(request.as_bytes()).await.unwrap();
    let mut head = [0u8; 12];
    let read = tokio::time::timeout(PATIENCE, stream.read_exact(&mut head)).await;
    read.expect("the request is answered in time").unwrap();
    assert_eq!(&head, b"HTTP/1.1 101");
}

#[tokio::test]
async fn a_line_carries_what_is_said_both_ways_and_ends_with_either_end() {
    let (mut line, mut carrier) = Line::new();
    carrier.heard.said(Heard::Text("one".into())).unwrap();
    carrier.heard.said(Heard::Bytes(vec![2])).unwrap();
    assert_eq!(line.heard().await, Some(Heard::Text("one".into())));
    assert_eq!(line.heard().await, Some(Heard::Bytes(vec![2])));
    assert!(line.tell(Told::Text("three".into())).await);
    let teller = line.teller();
    teller.send(Told::Bytes(vec![4])).await.unwrap();
    assert_eq!(carrier.told.recv().await, Some(Told::Text("three".into())));
    assert_eq!(carrier.told.recv().await, Some(Told::Bytes(vec![4])));

    // A line holds so much that was said and not heard, by its weight, and no more:
    // the largest message twice is too much, since each weighs a little beside its
    // bytes, and things of no length are bounded by that little.
    let largest = || Heard::Bytes(vec![0; MESSAGE_MOST]);
    assert_eq!(carrier.heard.said(largest()), Ok(()));
    assert_eq!(carrier.heard.said(largest()), Err(NotTaken::TooMuch));
    let nothing = || Heard::Text(String::new());
    let fit = (WAITING_MOST - MESSAGE_MOST - WEIGHS_BESIDE) / WEIGHS_BESIDE;
    assert_eq!(fit, 4095);
    for _ in 0..fit {
        assert_eq!(carrier.heard.said(nothing()), Ok(()));
    }
    assert_eq!(carrier.heard.said(nothing()), Err(NotTaken::TooMuch));
    // What is heard makes room again, and from another place the same line is spoken
    // to in the same way.
    assert_eq!(line.heard().await, Some(largest()));
    let elsewhere = carrier.heard.clone();
    assert_eq!(elsewhere.said(largest()), Ok(()));
    assert_eq!(elsewhere.said(nothing()), Err(NotTaken::TooMuch));
    assert_eq!(carrier.heard.said(nothing()), Err(NotTaken::TooMuch));

    // The carrier gone, the route hears what was said and then that nobody is there,
    // and can tell nothing more; the route gone, the carrier is told nothing more and
    // what a client says is taken by nobody.
    let waits = tokio::time::timeout(Duration::from_millis(50), line.gone());
    assert!(waits.await.is_err(), "nobody is gone yet");
    let Carrier { heard, mut told } = carrier;
    drop((heard, elsewhere));
    for _ in 0..=fit {
        assert!(line.heard().await.is_some());
    }
    assert_eq!(line.heard().await, None);
    let (other, others) = Line::new();
    let Carrier {
        heard: said,
        told: nobody,
    } = others;
    drop(nobody);
    other.gone().await;
    assert!(!other.tell(Told::Text("nobody hears this".into())).await);
    drop(other);
    assert_eq!(said.said(nothing()), Err(NotTaken::NobodyHears));
    drop((line, teller));
    assert_eq!(told.recv().await, None);

    // A line that came with a request is taken once.
    let (line, _carrier) = Line::new();
    let carried = Carried::new(line);
    assert!(carried.clone().take().is_some());
    assert!(carried.take().is_none());
}
