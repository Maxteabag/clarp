//! A socket: what a client says and is told on one connection, whoever carries it.
//!
//! Some of what an app asks of a Host is no request and answer but a conversation: the keys
//! and the screen of a terminal, the stream of speech and what was understood of it. An app
//! holds that conversation over a WebSocket. It reaches a Host in one of two ways: at the
//! Host's own door, as the upgrade of a request, or through the connection relay, as a
//! stream of the one socket the Host keeps to the relay. A route that serves a socket does
//! not know which: it is handed a [`Line`], hears what the client says on it and tells the
//! client things on it, until one of the two is gone.
//!
//! A socket is asked for through the Host's router either way, so the same checks stand
//! before every one: who asks, with what scope, from where. The relay's connector asks with
//! a request that carries the line already (an extension of the request); a route takes its
//! socket with [`Socket`], which finds that line or, where there is none, the upgrade.
//!
//! **A client that says more than its route takes is let go**, by either carrier. A line
//! holds what was said and not heard yet up to [`WAITING_MOST`], counted in bytes so that
//! many small things said at once (keys, pieces of speech after a network stood still) are
//! held like one large thing; what does not fit ends the socket. Neither carrier waits for
//! a route instead: the relay's socket is one for every stream, and a carrier that stopped
//! reading a client would not learn that the client is gone. So a route is always told
//! that nobody is there any more, also while it waits for something else ([`Line::gone`]).

use std::convert::Infallible;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use axum::extract::FromRequestParts;
use axum::extract::ws::{CloseFrame, Message, WebSocket, WebSocketUpgrade};
use axum::http::request::Parts;
use axum::http::{StatusCode, header};
use axum::response::{IntoResponse, Response};
use tokio::sync::{OwnedSemaphorePermit, Semaphore, mpsc};
use tokio::time::Instant;

/// The largest message that is taken on a socket, as the Python Host's connector takes one.
pub const MESSAGE_MOST: usize = clarp_kernel::connector::MESSAGE_MOST;
/// How much a client may have said that its route has not heard yet, as it weighs: the
/// largest message twice.
pub const WAITING_MOST: usize = 2 * MESSAGE_MOST;
/// What a thing that was said weighs beside its own bytes, so that things of no length
/// are bounded as well.
pub const WEIGHS_BESIDE: usize = 256;
/// How many things may wait to be told: a route that tells faster than its client takes
/// waits for the client.
const TOLD_MOST: usize = 64;
/// How long a client is given to take the word that its socket closes.
const CLOSES_WITHIN: Duration = Duration::from_secs(5);
/// The code of a socket that ended as it should.
pub const ENDED_WELL: u16 = 1000;
/// The code and the word a client at the door is let go with when it said too much.
pub const SAID_TOO_MUCH: (u16, &str) = (1008, "more was said than is taken");

/// What a client said.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Heard {
    Text(String),
    Bytes(Vec<u8>),
}

impl Heard {
    /// What it weighs on a line.
    fn weight(&self) -> usize {
        let length = match self {
            Self::Text(text) => text.len(),
            Self::Bytes(bytes) => bytes.len(),
        };
        length + WEIGHS_BESIDE
    }
}

/// What a client is told. After a [`Told::Close`] nothing more is.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Told {
    Text(String),
    Bytes(Vec<u8>),
    /// The socket is closed, with a code and a word of why.
    Close(u16, String),
}

/// A socket, as the route that serves it has it.
pub struct Line {
    /// What was said, each thing with the room it takes until it is heard.
    heard: mpsc::UnboundedReceiver<(Heard, OwnedSemaphorePermit)>,
    told: mpsc::Sender<Told>,
    /// How many signs of life the client gave: what it said, and what its carrier saw of it
    /// beside (a socket's own asking whether the other end is there).
    signs: Arc<AtomicU64>,
    /// Set when the client sent an explicit normal WebSocket Close frame (code 1000 or empty).
    clean_close: Arc<AtomicBool>,
}

/// The same socket, as whoever carries it has it.
pub struct Carrier {
    pub heard: Hearer,
    pub told: mpsc::Receiver<Told>,
}

/// Where what a client says goes in.
#[derive(Clone)]
pub struct Hearer {
    heard: mpsc::UnboundedSender<(Heard, OwnedSemaphorePermit)>,
    /// The room that is left on the line.
    room: Arc<Semaphore>,
    signs: Arc<AtomicU64>,
    clean_close: Arc<AtomicBool>,
}

/// Why a line did not take what a client said.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NotTaken {
    /// More waits to be heard than a line holds: the client is let go.
    TooMuch,
    /// The route is done.
    NobodyHears,
}

impl Hearer {
    /// The client is there, though it said nothing a route hears: a route that lets a silent
    /// client go does not take this one for gone.
    pub fn alive(&self) {
        self.signs.fetch_add(1, Ordering::Relaxed);
    }

    /// Record that the client explicitly closed the WebSocket cleanly.
    pub fn mark_clean_close(&self) {
        self.clean_close.store(true, Ordering::Release);
    }

    /// Hands the route what its client said. It never waits.
    pub fn said(&self, said: Heard) -> Result<(), NotTaken> {
        self.alive();
        let weight = u32::try_from(said.weight()).unwrap_or(u32::MAX);
        let Ok(room) = self.room.clone().try_acquire_many_owned(weight) else {
            return Err(NotTaken::TooMuch);
        };
        let handed = self.heard.send((said, room));
        handed.map_err(|_| NotTaken::NobodyHears)
    }
}

impl Line {
    /// A socket and its carrier's end.
    pub fn new() -> (Self, Carrier) {
        let (heard_by, heard) = mpsc::unbounded_channel();
        let (told, told_to) = mpsc::channel(TOLD_MOST);
        let signs = Arc::new(AtomicU64::new(0));
        let clean_close = Arc::new(AtomicBool::new(false));
        let hearer = Hearer {
            heard: heard_by,
            room: Arc::new(Semaphore::new(WAITING_MOST)),
            signs: signs.clone(),
            clean_close: clean_close.clone(),
        };
        let carrier = Carrier {
            heard: hearer,
            told: told_to,
        };
        let line = Self {
            heard,
            told,
            signs,
            clean_close,
        };
        (line, carrier)
    }

    /// Whether the client explicitly closed the WebSocket cleanly (normal closure 1000 / empty),
    /// as opposed to dropping unexpectedly (network switch, suspend, timeout).
    pub fn closed_cleanly(&self) -> bool {
        self.clean_close.load(Ordering::Acquire)
    }

    /// How many signs of life the client has given so far. A route that lets a client go
    /// for saying nothing looks whether this grew meanwhile.
    pub fn signs_of_life(&self) -> u64 {
        self.signs.load(Ordering::Relaxed)
    }

    /// The next thing the client said. `None`: the client is gone.
    pub async fn heard(&mut self) -> Option<Heard> {
        // What is heard takes no room on the line any more.
        self.heard.recv().await.map(|(said, _room)| said)
    }

    /// Tells the client something. Whether it could be: `false` when the client is gone.
    pub async fn tell(&self, said: Told) -> bool {
        self.told.send(said).await.is_ok()
    }

    /// A way to tell the client things from elsewhere while the route listens.
    pub fn teller(&self) -> mpsc::Sender<Told> {
        self.told.clone()
    }

    /// Waits until the client is gone: for a route that waits for something else than
    /// what its client says, and must not wait for it when nobody is there any more.
    pub async fn gone(&self) {
        self.told.closed().await;
    }
}

/// A line that came with its request: the relay's connector put it there.
#[derive(Clone)]
pub struct Carried(Arc<Mutex<Option<Line>>>);

impl Carried {
    pub fn new(line: Line) -> Self {
        Self(Arc::new(Mutex::new(Some(line))))
    }

    fn take(&self) -> Option<Line> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner).take()
    }
}

/// How a route takes its socket: the line that came with the request, or the upgrade of a
/// request at the door. A request that asks for no socket has none, and its route says so
/// in its own words: the Python Host's routes do not all say it alike.
pub struct Socket(Option<Asked>, Option<Heartbeat>);

/// Liveness for routes that keep a process open on a direct WebSocket.
#[derive(Clone, Copy)]
pub(crate) struct Heartbeat {
    pub ping_every: Duration,
    pub idle: Duration,
}

enum Asked {
    Door(Box<WebSocketUpgrade>),
    Carried(Line),
}

impl<S: Send + Sync> FromRequestParts<S> for Socket {
    type Rejection = Infallible;

    async fn from_request_parts(parts: &mut Parts, state: &S) -> Result<Self, Self::Rejection> {
        let carried = parts.extensions.get::<Carried>().and_then(Carried::take);
        if let Some(line) = carried {
            return Ok(Self(Some(Asked::Carried(line)), None));
        }
        // At the door a socket is asked for as the Python Host reads a request for one,
        // and is there when the connection can become one.
        if !clarp_kernel::socket::asked_for(&crate::edge::headers_of(&parts.headers)) {
            return Ok(Self(None, None));
        }
        let upgrade = WebSocketUpgrade::from_request_parts(parts, state).await;
        Ok(Self(
            upgrade.ok().map(|upgrade| Asked::Door(Box::new(upgrade))),
            None,
        ))
    }
}

impl Socket {
    /// Whether the request asked for a socket.
    pub fn asked(&self) -> bool {
        self.0.is_some()
    }

    /// A relay stream has no WebSocket control frames. Its connector owns disconnects.
    pub(crate) fn with_heartbeat(mut self, heartbeat: Heartbeat) -> Self {
        self.1 = Some(heartbeat);
        self
    }

    /// Opens the socket and has `serve` serve it; the answer says that it was opened. The
    /// socket is closed when `serve` is done, if it has not closed it itself.
    pub fn open<F, Served>(self, serve: F) -> Response
    where
        F: FnOnce(Line) -> Served + Send + 'static,
        Served: Future<Output = ()> + Send + 'static,
    {
        match self.0 {
            Some(Asked::Door(upgrade)) => {
                let upgrade = upgrade.max_message_size(MESSAGE_MOST);
                upgrade.on_upgrade(move |socket| async move {
                    let (line, carrier) = Line::new();
                    tokio::join!(carried_at_the_door(socket, carrier, self.1), serve(line));
                })
            }
            Some(Asked::Carried(line)) => {
                tokio::spawn(serve(line));
                StatusCode::SWITCHING_PROTOCOLS.into_response()
            }
            None => refused(StatusCode::UPGRADE_REQUIRED, "upgrade required (websocket)"),
        }
    }
}

/// What a route of sockets answers a request it does not open one for: a status and plain
/// words, on a connection that is closed after them (`http_utils.py`,
/// `send_plain_http_error`).
pub fn refused(status: StatusCode, words: &str) -> Response {
    let headers = [
        (header::CONTENT_TYPE, "text/plain"),
        (header::CONNECTION, "close"),
    ];
    (status, headers, words.to_string()).into_response()
}

/// Carries a line over a WebSocket at the door: what the client says goes to the route,
/// what the route tells goes to the client, until one of them is gone or the route closes
/// the socket.
async fn carried_at_the_door(
    mut socket: WebSocket,
    carrier: Carrier,
    heartbeat: Option<Heartbeat>,
) {
    let Carrier { heard, mut told } = carrier;
    let mut last_read = Instant::now();
    let mut ping_at = heartbeat.map(|policy| last_read + policy.ping_every);
    let last = loop {
        let idle_at = heartbeat.map(|policy| last_read + policy.idle);
        tokio::select! {
            () = sleep_to(idle_at) => break closing(1001, "terminal idle timeout"),
            () = sleep_to(ping_at) => {
                ping_at = heartbeat.map(|policy| Instant::now() + policy.ping_every);
                if !send_before(&mut socket, Message::Ping(Vec::new().into()), idle_at).await {
                    return;
                }
            }
            said = socket.recv() => {
                if matches!(said, Some(Ok(_))) {
                    last_read = Instant::now();
                }
                let said = match said {
                    Some(Ok(Message::Text(text))) => Heard::Text(text.as_str().to_string()),
                    Some(Ok(Message::Binary(bytes))) => Heard::Bytes(bytes.to_vec()),
                    // The library answers a ping by itself, and a close: the next reading
                    // sends its answer and says that the client is gone. A client that asks
                    // whether the Host is there is there itself.
                    Some(Ok(Message::Ping(_) | Message::Pong(_))) => {
                        heard.alive();
                        continue;
                    }
                    Some(Ok(Message::Close(frame))) => {
                        if frame.as_ref().is_none_or(|f| f.code == ENDED_WELL) {
                            heard.mark_clean_close();
                        }
                        continue;
                    }
                    // The client is gone: the route learns of it by both ends of its line.
                    Some(Err(_)) | None => return,
                };
                match heard.said(said) {
                    // A route that is done hears nothing: what it still told is carried.
                    Ok(()) | Err(NotTaken::NobodyHears) => {}
                    Err(NotTaken::TooMuch) => break closing(SAID_TOO_MUCH.0, SAID_TOO_MUCH.1),
                }
            }
            said = told.recv() => {
                let message = match said {
                    Some(Told::Text(text)) => Message::Text(text.into()),
                    Some(Told::Bytes(bytes)) => Message::Binary(bytes.into()),
                    Some(Told::Close(code, reason)) => break closing(code, &reason),
                    // The route is done: the socket is closed as one that ended well.
                    None => break closing(ENDED_WELL, ""),
                };
                if !send_before(&mut socket, message, idle_at).await {
                    return;
                }
            }
        }
    };
    // Let the route clean up its program even if the close frame takes time to send.
    drop((heard, told));
    let closes = socket.send(Message::Close(Some(last)));
    let _ = tokio::time::timeout(CLOSES_WITHIN, closes).await;
}

async fn sleep_to(at: Option<Instant>) {
    match at {
        Some(at) => tokio::time::sleep_until(at).await,
        None => std::future::pending().await,
    }
}

async fn send_before(socket: &mut WebSocket, message: Message, at: Option<Instant>) -> bool {
    let sent = socket.send(message);
    match at {
        Some(at) => matches!(tokio::time::timeout_at(at, sent).await, Ok(Ok(()))),
        None => sent.await.is_ok(),
    }
}

fn closing(code: u16, reason: &str) -> CloseFrame {
    CloseFrame {
        code,
        reason: reason.into(),
    }
}

/// A route for the tests of what carries a socket.
#[cfg(test)]
pub(crate) mod testing {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    use axum::routing::{MethodRouter, get};

    use super::*;

    /// What the route says to a request that asks for no socket.
    pub(crate) const NO_SOCKET: &str = "this route is a socket";

    /// A route that says `ready` and then says back what it hears: a text with `text: `
    /// before it, bytes in reverse. Told `bye` it closes in words of its own, told `end`
    /// it ends without a word, and told `deaf` it hears nothing more until its client is
    /// gone. `served` counts the sockets it serves at the moment.
    pub(crate) fn echo(served: Arc<AtomicUsize>) -> MethodRouter {
        get(move |socket: Socket| {
            let served = served.clone();
            async move {
                if !socket.asked() {
                    return refused(StatusCode::UPGRADE_REQUIRED, NO_SOCKET);
                }
                socket.open(move |mut line| async move {
                    served.fetch_add(1, Ordering::SeqCst);
                    line.tell(Told::Text("ready".into())).await;
                    while let Some(heard) = line.heard().await {
                        let told = match heard {
                            Heard::Text(text) if text == "bye" => {
                                let why = "it said bye".to_string();
                                line.tell(Told::Close(4001, why)).await;
                                break;
                            }
                            Heard::Text(text) if text == "end" => break,
                            Heard::Text(text) if text == "deaf" => {
                                line.tell(Told::Text("deaf".into())).await;
                                line.gone().await;
                                break;
                            }
                            Heard::Text(text) => Told::Text(format!("text: {text}")),
                            Heard::Bytes(mut bytes) => {
                                bytes.reverse();
                                Told::Bytes(bytes)
                            }
                        };
                        if !line.tell(told).await {
                            break;
                        }
                    }
                    served.fetch_sub(1, Ordering::SeqCst);
                })
            }
        })
    }

    /// Waits until the route serves no socket any more.
    pub(crate) async fn nobody_is_served(served: &AtomicUsize) {
        let waited = tokio::time::timeout(Duration::from_secs(10), async {
            while served.load(Ordering::SeqCst) != 0 {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        });
        assert!(waited.await.is_ok(), "a socket is still served");
    }
}

#[cfg(test)]
#[path = "line_tests.rs"]
mod tests;
