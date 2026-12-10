//! Relay WebSocket multiplexing, keepalive framing, HTTP/SSE forwarding, and status route.

use super::*;

/// What a stream's work says to the session.
pub(super) enum Said {
    /// A frame for the relay.
    Frame {
        sid: u32,
        serial: u64,
        frame: Vec<u8>,
    },
    /// The work is done.
    Done { sid: u32, serial: u64 },
}

/// A stream that is being served.
struct Serving {
    /// Which of the streams that ever had this number it is: what an earlier one still had
    /// to say is not said for a later one.
    serial: u64,
    work: tokio::task::AbortHandle,
    /// Where a request's body goes once it is whole.
    body: Option<oneshot::Sender<Vec<u8>>>,
    /// Where what a phone says on a socket goes.
    heard: Option<Hearer>,
}

/// Hands the relay a message within `within`. `false`: the socket did not take it, and is lost.
async fn put_within(sink: &mut Sink, message: Message, within: Duration) -> bool {
    let taken = tokio::time::timeout(within, sink.send(message)).await;
    matches!(taken, Ok(Ok(())))
}

async fn flush_within(sink: &mut Sink, within: Duration) -> bool {
    let flushed = tokio::time::timeout(within, sink.flush()).await;
    matches!(flushed, Ok(Ok(())))
}

/// Sends both a protocol-level WebSocket Ping (answered by edge proxies) and the relay's `"ping"`
/// text heartbeat (auto-answered with `"pong"` by the relay endpoint without waking idle state)
/// in a single flushed write burst under one deadline.
async fn send_keepalive(sink: &mut Sink, within: Duration) -> bool {
    let work = async {
        sink.feed(Message::Ping(Vec::new().into())).await?;
        sink.send(Message::Text("ping".into())).await
    };
    matches!(tokio::time::timeout(within, work).await, Ok(Ok(())))
}

async fn tell_within(sink: &mut Sink, frame: Vec<u8>, within: Duration) -> bool {
    put_within(sink, Message::Binary(frame.into()), within).await
}

/// One session with the relay, from the socket's first frame to its last. Answers why it
/// ended, and how many requests and WebSockets ended with it.
pub(super) async fn serve(router: &Router, socket: Socket, local: &str) -> (Lost, (usize, usize)) {
    serve_with_keepalive(
        router,
        socket,
        local,
        Duration::from_secs(rules::PING_EVERY_S),
        TAKEN_WITHIN,
    )
    .await
}

pub(super) async fn serve_with_keepalive(
    router: &Router,
    socket: Socket,
    local: &str,
    ping_every: Duration,
    pong_within: Duration,
) -> (Lost, (usize, usize)) {
    let (mut sink, mut source) = socket.split();
    let (say, mut saying) = mpsc::channel::<Said>(WAITING_MOST);
    let mut table = Table::new(Limits::default());
    let mut serving: HashMap<u32, Serving> = HashMap::new();
    let mut serial = 0u64;
    let mut received: Option<(u16, String)> = None;
    let mut pings = tokio::time::interval_at(Instant::now() + ping_every, ping_every);
    pings.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    let mut pong_by: Option<Instant> = None;
    let lost = loop {
        let late = pong_by;
        let pong_is_late = async move {
            match late {
                Some(by) => tokio::time::sleep_until(by).await,
                None => std::future::pending().await,
            }
        };
        tokio::select! {
            message = source.next() => {
                let data = match message {
                    Some(Ok(Message::Binary(data))) => data,
                    Some(Ok(Message::Pong(_))) => {
                        pong_by = None;
                        continue;
                    }
                    Some(Ok(Message::Text(text))) if text.as_str() == "pong" => {
                        // The relay's auto-response to our `"ping"` heartbeat confirms end-to-end
                        // liveness beyond the edge proxy.
                        pong_by = None;
                        continue;
                    }
                    Some(Ok(Message::Ping(_))) => {
                        // Flush the Pong that the WebSocket reader queued internally right away
                        // instead of waiting for our next outbound frame or ping tick.
                        if !flush_within(&mut sink, pong_within).await {
                            break Lost::closed(received.take(), None);
                        }
                        continue;
                    }
                    Some(Ok(Message::Close(close))) => {
                        // The socket says why it goes; it is gone with the next reading.
                        received = Some(match close {
                            Some(close) => {
                                let reason = close.reason.as_str().chars().take(120).collect();
                                (u16::from(close.code), reason)
                            }
                            None => (1005, String::new()),
                        });
                        continue;
                    }
                    // Other control or non-binary frames we do not interpret.
                    Some(Ok(_)) => continue,
                    Some(Err(_)) | None => break Lost::closed(received.take(), None),
                };
                let step = match table.take(&data) {
                    Ok(step) => step,
                    Err(violation) => {
                        // What is no frame of the protocol ends the session.
                        let _ = put_within(&mut sink, Message::Close(None), pong_within).await;
                        break Lost::of_kind(violation.class);
                    }
                };
                let told = match step {
                    Step::Nothing | Step::Body { .. } => true,
                    Step::Heard { sid, said } => {
                        let said = match said {
                            rules::Said::Text(text) => Heard::Text(text.to_string()),
                            rules::Said::Bytes(bytes) => Heard::Bytes(bytes.to_vec()),
                        };
                        let line = serving.get(&sid).and_then(|stream| stream.heard.as_ref());
                        match line.map(|line| line.said(said)) {
                            // A phone that says more than its route takes is let go: the
                            // relay's one socket waits for no stream.
                            Some(Err(NotTaken::TooMuch)) => {
                                if let Some(stream) = serving.remove(&sid) {
                                    stream.work.abort();
                                }
                                tell_within(&mut sink, table.heard_too_much(sid), pong_within).await
                            }
                            // Said to a route that is done: its close is on its way.
                            _ => true,
                        }
                    }
                    Step::Request { sid, meta } => {
                        serial += 1;
                        let (body, whole) = oneshot::channel();
                        let work = request(
                            router.clone(),
                            say.clone(),
                            (sid, serial),
                            meta,
                            whole,
                            local.to_string(),
                        );
                        let work = tokio::spawn(work).abort_handle();
                        let stream = Serving {
                            serial,
                            work,
                            body: Some(body),
                            heard: None,
                        };
                        serving.insert(sid, stream);
                        true
                    }
                    Step::Whole { sid } => {
                        let whole = table.body(sid);
                        let waiting = serving.get_mut(&sid).and_then(|stream| stream.body.take());
                        if let Some(waiting) = waiting {
                            let _ = waiting.send(whole);
                        }
                        true
                    }
                    // A phone asks for a socket: the Host's own router is asked for it, with
                    // the line its route will speak on, and the line is carried from then on.
                    Step::Socket { sid, meta } => {
                        serial += 1;
                        let (line, carrier) = Line::new();
                        let heard = carrier.heard.clone();
                        let work = conversation(
                            router.clone(),
                            say.clone(),
                            (sid, serial),
                            meta,
                            (line, carrier),
                            local.to_string(),
                        );
                        let work = tokio::spawn(work).abort_handle();
                        let stream = Serving {
                            serial,
                            work,
                            body: None,
                            heard: Some(heard),
                        };
                        serving.insert(sid, stream);
                        true
                    }
                    Step::Over { sid, tell: last } => {
                        if let Some(stream) = serving.remove(&sid) {
                            stream.work.abort();
                        }
                        match last {
                            Some(frame) => tell_within(&mut sink, frame, pong_within).await,
                            None => true,
                        }
                    }
                    Step::Tell(frame) => tell_within(&mut sink, frame, pong_within).await,
                };
                if !told {
                    break Lost::closed(received.take(), None);
                }
            }
            Some(said) = saying.recv() => match said {
                Said::Frame { sid, serial, frame } => {
                    // What a stream said before it was given up is not said after.
                    let served = serving.get(&sid).is_some_and(|stream| stream.serial == serial);
                    if served && !tell_within(&mut sink, frame, pong_within).await {
                        break Lost::closed(received.take(), None);
                    }
                }
                Said::Done { sid, serial } => {
                    if serving.get(&sid).is_some_and(|stream| stream.serial == serial) {
                        serving.remove(&sid);
                        table.forget(sid);
                    }
                }
            },
            _ = pings.tick() => {
                // Ask the relay whether it is alive at both the WebSocket control-frame layer
                // and the relay endpoint's `"ping"`/`"pong"` auto-response layer.
                if !send_keepalive(&mut sink, pong_within).await {
                    break Lost::closed(received.take(), None);
                }
                pong_by = pong_by.or(Some(Instant::now() + pong_within));
            }
            () = pong_is_late => {
                let why = (1011, "keepalive ping timeout".to_string());
                let close = CloseFrame {
                    code: CloseCode::from(why.0),
                    reason: why.1.as_str().into(),
                };
                let _ = put_within(&mut sink, Message::Close(Some(close)), pong_within).await;
                break Lost::closed(received.take(), Some(why));
            }
        }
    };
    // Every stream of the session ends with it.
    let torn = table.counted();
    for stream in serving.into_values() {
        stream.work.abort();
    }
    (lost, torn)
}

// ---- a request, served by the Host's own router ----------------------------------------------

/// A header's value as the text Python reads it as: every byte one sign.
fn text_of(value: &HeaderValue) -> String {
    value
        .as_bytes()
        .iter()
        .map(|byte| char::from(*byte))
        .collect()
}

/// The answer of the Host's own router to what a frame asked. `None`: it is no request the
/// Host can be asked.
async fn answer(router: Router, meta: &Meta, local: &str, body: Vec<u8>) -> Option<Response> {
    let path = meta.path.split('?').next().unwrap_or("");
    if let Some(limit) = clarp_kernel::request_body::limit(meta.method.as_str()?, path)
        && body.len() > limit
    {
        return Some(crate::edge::too_large(false));
    }
    asked(router, meta, local, body, None).await
}

/// The same, for a request that may come with the line of a socket.
async fn asked(
    router: Router,
    meta: &Meta,
    local: &str,
    body: Vec<u8>,
    line: Option<Carried>,
) -> Option<Response> {
    let method = Method::from_bytes(meta.method.as_str()?.as_bytes()).ok()?;
    let uri: Uri = meta.path.parse().ok()?;
    let handed = rules::handed_on(&meta.headers, local, body.len(), meta.passthrough)?;
    let empty_post =
        body.is_empty() && matches!(method, Method::POST | Method::PUT | Method::PATCH);
    let mut request = Request::new(Body::from(body));
    if empty_post {
        request.headers_mut().insert(
            axum::http::header::CONTENT_LENGTH,
            HeaderValue::from_static("0"),
        );
    }
    if let Some(line) = line {
        request.extensions_mut().insert(line);
    }
    *request.method_mut() = method;
    *request.uri_mut() = uri;
    for (name, value) in handed {
        let name = HeaderName::from_bytes(name.as_bytes()).ok()?;
        let bytes: Option<Vec<u8>> = value
            .chars()
            .map(|sign| u8::try_from(u32::from(sign)).ok())
            .collect();
        let value = HeaderValue::from_bytes(&bytes?).ok()?;
        request.headers_mut().append(name, value);
    }
    // No socket's address goes with the request: it came from elsewhere, whoever sent it.
    router.oneshot(request).await.ok()
}

/// The work of one request: waits for its body, asks the Host, and says the answer to the
/// relay as it comes, so that an answer without an end (a stream of events) flows.
async fn request(
    router: Router,
    say: mpsc::Sender<Said>,
    (sid, serial): (u32, u64),
    meta: Meta,
    whole: oneshot::Receiver<Vec<u8>>,
    local: String,
) {
    let frame = |frame: Vec<u8>| Said::Frame { sid, serial, frame };
    let work = async {
        let within = Duration::from_secs(rules::REQUEST_WHOLE_WITHIN_S);
        let answered = match tokio::time::timeout(within, whole).await {
            Ok(Ok(body)) => answer(router, &meta, &local, body).await,
            _ => None,
        };
        let Some(answered) = answered else {
            let head = json!({ "status": 502, "headers": { "content-type": "application/json" } });
            let failed = [
                rules::json_frame(rules::RES_HEAD, sid, &head),
                rules::frame(rules::RES_BODY, sid, rules::REQUEST_FAILED.as_bytes()),
                rules::frame(rules::RES_END, sid, &[]),
            ];
            for part in failed {
                if say.send(frame(part)).await.is_err() {
                    return;
                }
            }
            return;
        };
        let (parts, body) = answered.into_parts();
        let headers = parts.headers.iter();
        let headers: Vec<(String, String)> = headers
            .map(|(name, value)| (name.as_str().to_string(), text_of(value)))
            .collect();
        let head = rules::head(parts.status.as_u16(), &headers);
        let head = rules::json_frame(rules::RES_HEAD, sid, &head);
        if say.send(frame(head)).await.is_err() {
            return;
        }
        let mut body = body.into_data_stream();
        while let Some(part) = body.next().await {
            let Ok(part) = part else {
                // The head is said: an answer that breaks off is given up, not ended.
                let _ = say.send(frame(rules::frame(rules::ABORT, sid, &[]))).await;
                return;
            };
            for piece in part.chunks(rules::CHUNK) {
                let piece = rules::frame(rules::RES_BODY, sid, piece);
                if say.send(frame(piece)).await.is_err() {
                    return;
                }
            }
        }
        let _ = say
            .send(frame(rules::frame(rules::RES_END, sid, &[])))
            .await;
    };
    // A handler that fails altogether fails its own stream, and no other.
    if AssertUnwindSafe(work).catch_unwind().await.is_err() {
        let _ = say.send(frame(rules::frame(rules::ABORT, sid, &[]))).await;
    }
    let _ = say.send(Said::Done { sid, serial }).await;
}

// ---- a socket, served by the Host's own router -----------------------------------------------

/// The work of one socket: asks the Host for it, and, where the Host opened it, carries
/// what its route tells to the relay until the route is done. A socket the Host does not
/// open is closed in the words for one that failed, whatever the Host answered instead.
/// What the phone says is handed to the line by the session itself, and a phone that goes
/// ends this work: the line's other end then hears that nobody is there.
pub(super) async fn conversation(
    router: Router,
    say: mpsc::Sender<Said>,
    (sid, serial): (u32, u64),
    meta: Meta,
    (line, mut carrier): (Line, Carrier),
    local: String,
) {
    let frame = |frame: Vec<u8>| Said::Frame { sid, serial, frame };
    let work = async {
        let line = Some(Carried::new(line));
        let answered = asked(router, &meta, &local, Vec::new(), line).await;
        let opened =
            answered.is_some_and(|answer| answer.status() == StatusCode::SWITCHING_PROTOCOLS);
        if !opened {
            let failed = rules::closing(sid, rules::SOCKET_FAILED);
            let _ = say.send(frame(failed)).await;
            return;
        }
        let accepted = rules::json_frame(rules::WS_ACCEPT, sid, &json!({ "ok": true }));
        if say.send(frame(accepted)).await.is_err() {
            return;
        }
        // What the route tells, each thing with its kind before it: one for a text, nought
        // for bytes. The route's close, or its end, closes the phone's socket with the
        // route's code and the connector's own word.
        let mut code = crate::line::ENDED_WELL;
        while let Some(told) = carrier.told.recv().await {
            let (kind, said) = match told {
                Told::Text(text) => (1u8, text.into_bytes()),
                Told::Bytes(bytes) => (0u8, bytes),
                Told::Close(with, _) => {
                    code = with;
                    break;
                }
            };
            let mut message = Vec::with_capacity(1 + said.len());
            message.push(kind);
            message.extend_from_slice(&said);
            let message = rules::frame(rules::WS_MSG, sid, &message);
            if say.send(frame(message)).await.is_err() {
                return;
            }
        }
        let closed = rules::closing(sid, (code, rules::SOCKET_CLOSED));
        let _ = say.send(frame(closed)).await;
    };
    // A route that fails altogether fails its own stream, and no other.
    if AssertUnwindSafe(work).catch_unwind().await.is_err() {
        let failed = rules::closing(sid, rules::SOCKET_FAILED);
        let _ = say.send(frame(failed)).await;
    }
    let _ = say.send(Said::Done { sid, serial }).await;
}

// ---- what the apps ask of the relay ----------------------------------------------------------

/// `GET /network/relay`: whether the relay is used, how the connection stands, and the
/// address a phone is paired with through it.
async fn status(State(app): State<App>) -> Json<Value> {
    Json(app.connector.status())
}

pub fn routes() -> Router<App> {
    Router::new().route("/network/relay", get(status))
}

