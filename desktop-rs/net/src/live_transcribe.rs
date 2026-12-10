//! Live streaming transcription WebSocket client (`WS /transcribe/live`).
//!
//! Opens an authenticated WebSocket to the active Host using the same rustls
//! and HTTP/1.1 upgrade transport as `terminal`, sends the initial JSON
//! `start` frame, streams raw 16 kHz mono PCM16 binary chunks while recording,
//! and forwards parsed Host frames (`ready`, `interim`, `segment`, `final`,
//! `error`) or disconnects to a caller-supplied sink.

use std::sync::Arc;
use std::time::Duration;

use clarp_core::transcription::{
    CANCEL_FRAME, END_FRAME, LiveServerFrame, LiveStart, normalize_live_path, parse_server_frame,
};
use futures_util::{SinkExt, StreamExt};
use tokio::runtime::Handle;
use tokio::sync::mpsc::{UnboundedReceiver, UnboundedSender, unbounded_channel};
use tokio_tungstenite::tungstenite::protocol::Message;
use url::Url;

/// Maximum time to wait for the Host WebSocket upgrade before triggering fallback.
const CONNECT_TIMEOUT: Duration = Duration::from_secs(5);

/// Events delivered from the live WebSocket task back to the caller.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LiveEvent {
    /// One parsed JSON text frame from the Host.
    Frame(LiveServerFrame),
    /// Upgrade failed, socket errored, or closed before a terminal frame.
    Disconnected(String),
}

enum Command {
    Audio(Vec<u8>),
    End,
    Cancel,
}

/// Handle to an active `WS /transcribe/live` session running on a Tokio runtime.
#[derive(Clone)]
pub struct LiveTranscribeHandle {
    tx: UnboundedSender<Command>,
}

impl LiveTranscribeHandle {
    /// Spawns a live transcription WebSocket task on `runtime`.
    pub fn start(
        runtime: &Handle,
        base: Url,
        token: String,
        path: String,
        start: LiveStart,
        sink: impl Fn(LiveEvent) + Send + Sync + 'static,
    ) -> Self {
        let (tx, rx) = unbounded_channel();
        let sink = Arc::new(sink);
        runtime.spawn(async move {
            run_session(base, token, path, start, rx, sink).await;
        });
        Self { tx }
    }

    /// Streams one 16 kHz mono PCM16 binary chunk (~3,200 bytes / ~100 ms).
    pub fn send_audio(&self, pcm16: Vec<u8>) {
        if !pcm16.is_empty() {
            let _ = self.tx.send(Command::Audio(pcm16));
        }
    }

    /// Signals end-of-speech (`{"type":"end"}`) so the Host flushes and sends `final`.
    pub fn send_end(&self) {
        let _ = self.tx.send(Command::End);
    }

    /// Cancels the live session immediately (`{"type":"cancel"}`).
    pub fn cancel(&self) {
        let _ = self.tx.send(Command::Cancel);
    }
}

/// Builds the `ws://` or `wss://` URL for `path` on the Host at `base`,
/// preserving any base path prefix.
pub fn live_url(base: &Url, path: &str) -> Result<Url, String> {
    let mut url = base.clone();
    let scheme = match url.scheme() {
        "http" => "ws",
        "https" => "wss",
        other => return Err(format!("unsupported Host scheme for live transcription: {other}")),
    };
    if url.host_str().is_none_or(str::is_empty) {
        return Err("Host URL has no host".to_owned());
    }
    url.set_scheme(scheme)
        .map_err(|()| "failed to switch Host URL to WebSocket scheme".to_owned())?;
    url.set_query(None);
    url.set_fragment(None);
    let normalized = normalize_live_path(path);
    {
        let mut segments = url
            .path_segments_mut()
            .map_err(|()| "Host URL cannot carry a path".to_owned())?;
        segments.pop_if_empty();
        for part in normalized.split('/').filter(|p| !p.is_empty()) {
            segments.push(part);
        }
    }
    Ok(url)
}

async fn run_session(
    base: Url,
    token: String,
    path: String,
    start: LiveStart,
    mut rx: UnboundedReceiver<Command>,
    sink: Arc<dyn Fn(LiveEvent) + Send + Sync>,
) {
    let url = match live_url(&base, &path) {
        Ok(url) => url,
        Err(err) => {
            sink(LiveEvent::Disconnected(err));
            return;
        }
    };
    let mut ws = match tokio::time::timeout(
        CONNECT_TIMEOUT,
        crate::terminal::upgrade_ws(&url, &token),
    )
    .await
    {
        Ok(Ok(stream)) => stream,
        Ok(Err(err)) => {
            sink(LiveEvent::Disconnected(err));
            return;
        }
        Err(_) => {
            sink(LiveEvent::Disconnected(
                "live transcription handshake timed out".to_owned(),
            ));
            return;
        }
    };

    if let Err(err) = ws.send(Message::Text(start.to_json_text().into())).await {
        sink(LiveEvent::Disconnected(format!(
            "failed to send live start frame: {err}"
        )));
        return;
    }

    loop {
        tokio::select! {
            cmd = rx.recv() => {
                match cmd {
                    Some(Command::Audio(bytes)) => {
                        if let Err(err) = ws.send(Message::Binary(bytes.into())).await {
                            sink(LiveEvent::Disconnected(format!("failed to stream audio: {err}")));
                            return;
                        }
                    }
                    Some(Command::End) => {
                        if let Err(err) = ws.send(Message::Text(END_FRAME.into())).await {
                            sink(LiveEvent::Disconnected(format!("failed to send live end frame: {err}")));
                            return;
                        }
                    }
                    Some(Command::Cancel) | None => {
                        let _ = ws.send(Message::Text(CANCEL_FRAME.into())).await;
                        let _ = ws.close(None).await;
                        return;
                    }
                }
            }
            incoming = ws.next() => {
                match incoming {
                    Some(Ok(Message::Text(text))) => {
                        match parse_server_frame(text.as_str()) {
                            Ok(frame) => {
                                let done = matches!(
                                    frame,
                                    LiveServerFrame::Final { .. } | LiveServerFrame::Error { .. }
                                );
                                sink(LiveEvent::Frame(frame));
                                if done {
                                    let _ = ws.close(None).await;
                                    return;
                                }
                            }
                            Err(err) => {
                                sink(LiveEvent::Disconnected(err));
                                let _ = ws.close(None).await;
                                return;
                            }
                        }
                    }
                    Some(Ok(Message::Ping(payload))) => {
                        if let Err(err) = ws.send(Message::Pong(payload)).await {
                            sink(LiveEvent::Disconnected(format!("live pong failed: {err}")));
                            return;
                        }
                    }
                    Some(Ok(Message::Pong(_) | Message::Binary(_) | Message::Frame(_))) => {}
                    Some(Ok(Message::Close(_))) | None => {
                        sink(LiveEvent::Disconnected(
                            "live transcription connection closed".to_owned(),
                        ));
                        return;
                    }
                    Some(Err(err)) => {
                        sink(LiveEvent::Disconnected(format!(
                            "live transcription socket error: {err}"
                        )));
                        return;
                    }
                }
            }
        }
    }
}
