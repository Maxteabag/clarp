use super::{meter::Meter, protocol, Account, Config, LIMIT};
use axum::extract::ws::{Message, WebSocket};
use futures_util::{SinkExt, StreamExt};
use http::{header, HeaderValue};
use serde_json::Value;
use std::time::Duration;
use std::{future::Future, sync::Arc};
use tokio::net::TcpStream;
use tokio::time::{interval, timeout, timeout_at, Instant, MissedTickBehavior};
use tokio_tungstenite::{
    connect_async_with_config,
    tungstenite::{client::IntoClientRequest, protocol::WebSocketConfig, Message as Wire},
    MaybeTlsStream, WebSocketStream,
};

type Vertex = WebSocketStream<MaybeTlsStream<TcpStream>>;
const HANDSHAKE: Duration = Duration::from_secs(10);
const WRITE: Duration = Duration::from_secs(5);
const CLOSE: Duration = Duration::from_millis(250);

pub(super) async fn run(
    mut client: WebSocket,
    account: Arc<Account>,
    config: Arc<Config>,
    auth: HeaderValue,
) {
    let deadline = Instant::now() + config.duration();
    let start = open(&mut client, &account, &config, auth);
    if let Ok(Ok(mut vertex)) = timeout_at(deadline.min(Instant::now() + HANDSHAKE), start).await {
        let _ = timeout_at(deadline, pump(&mut client, &mut vertex, &account, &config)).await;
        // Best-effort close handshakes. Never wait for one peer to release the other.
        let _ = tokio::join!(
            timeout(CLOSE, vertex.close(None)),
            timeout(CLOSE, client.close())
        );
    } else {
        let _ = timeout(CLOSE, client.close()).await;
    }
}

async fn open(
    client: &mut WebSocket,
    account: &Arc<Account>,
    config: &Config,
    auth: HeaderValue,
) -> Result<Vertex, ()> {
    loop {
        let message = client.recv().await.ok_or(())?.map_err(|_| ())?;
        if let Some(frame) = parse(client, message).await? {
            if !protocol::setup(&frame) {
                return Err(());
            }
            break;
        }
    }
    let mut request = config.endpoint().into_client_request().map_err(|_| ())?;
    request.headers_mut().insert(header::AUTHORIZATION, auth);
    let limits = WebSocketConfig::default()
        .max_frame_size(Some(LIMIT))
        .max_message_size(Some(LIMIT));
    account.check().await?;
    // Do not keep dialing after a disconnected client. Before setupComplete,
    // only WebSocket control traffic is meaningful on this leg.
    let dial = connect_async_with_config(request, Some(limits), true);
    tokio::pin!(dial);
    let mut vertex = loop {
        tokio::select! {
            result = &mut dial => break result.map_err(|_| ())?.0,
            message = client.recv() => {
                let message = message.ok_or(())?.map_err(|_| ())?;
                if parse(client, message).await?.is_some() {
                    return Err(());
                }
            }
        }
    };
    account.check().await?;
    vertex
        .send(Wire::text(config.setup().to_string()))
        .await
        .map_err(|_| ())?;
    Ok(vertex)
}

async fn bounded_write<E>(operation: impl Future<Output = Result<(), E>>) -> Result<(), ()> {
    timeout(WRITE, operation)
        .await
        .map_err(|_| ())?
        .map_err(|_| ())
}

async fn parse(client: &mut WebSocket, message: Message) -> Result<Option<Value>, ()> {
    let frame = match message {
        Message::Text(text) => serde_json::from_str(&text),
        Message::Binary(bytes) => serde_json::from_slice(&bytes),
        Message::Ping(_) => {
            bounded_write(client.flush()).await?;
            return Ok(None);
        }
        Message::Pong(_) => return Ok(None),
        Message::Close(_) => return Err(()),
    };
    frame.map(Some).map_err(|_| ())
}

async fn pump(
    client: &mut WebSocket,
    vertex: &mut Vertex,
    account: &Arc<Account>,
    config: &Config,
) -> Result<(), ()> {
    let mut meter = Meter::new();
    let mut recheck = interval(Duration::from_secs(1));
    recheck.set_missed_tick_behavior(MissedTickBehavior::Skip);
    let mut ready = false;
    let setup_deadline = Instant::now() + HANDSHAKE;
    loop {
        tokio::select! {
            _ = tokio::time::sleep_until(setup_deadline), if !ready => return Err(()),
            _ = recheck.tick() => account.check().await?,
            message = client.recv() => {
                let message = message.ok_or(())?.map_err(|_| ())?;
                let Some(frame) = parse(client, message).await? else {
                    continue;
                };
                if !ready {
                    return Err(());
                }
                let input = protocol::input(&frame).ok_or(())?;
                account.check().await?;
                bounded_write(vertex.send(Wire::text(input.to_string()))).await?;
            }
            message = vertex.next() => {
                let message = message.ok_or(())?.map_err(|_| ())?;
                let bytes = match message {
                    Wire::Text(text) => text.into(),
                    Wire::Binary(bytes) => bytes,
                    Wire::Ping(_) => {
                        bounded_write(vertex.flush()).await?;
                        continue;
                    }
                    Wire::Pong(_) => continue,
                    _ => return Err(()),
                };
                let frame: Value = serde_json::from_slice(&bytes).map_err(|_| ())?;
                if !frame.is_object() { return Err(()); }
                if let Some(charge) = meter.observe(&frame, &config.prices)? {
                    account.record(charge).await?;
                }
                if frame.get("error").is_some() {
                    return Err(());
                }
                ready |= frame["setupComplete"].is_object() || frame["setup_complete"].is_object();
                account.check().await?;
                let text = String::from_utf8(bytes.to_vec()).map_err(|_| ())?;
                bounded_write(client.send(Message::Text(text.into()))).await?;
            }
        }
    }
}
