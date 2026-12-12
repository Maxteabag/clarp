//! SSE framing is independent of network chunks. Never release [DONE] until
//! the usage event has committed. Continue metering a disconnected request.
use super::{access::Call, bad_upstream, meter::Units, response::Completion};
use axum::body::{Body, Bytes};
use axum::response::{IntoResponse, Response};
use futures_util::stream::unfold;
use http::header;
use org_core::ApiError;
use std::{io, sync::Arc, time::Duration};
use tokio::sync::mpsc;

const EVENT_LIMIT: usize = 4 * 1024 * 1024;

#[derive(Default)]
struct Decoder {
    line: Vec<u8>,
    data: Option<Vec<u8>>,
    after_cr: bool,
}

impl Decoder {
    fn push(&mut self, byte: u8) -> Result<Option<Vec<u8>>, ApiError> {
        let cr = self.after_cr;
        self.after_cr = byte == b'\r';
        if cr && byte == b'\n' {
            return Ok(None);
        }
        if !matches!(byte, b'\r' | b'\n') {
            if self.line.len() == EVENT_LIMIT {
                return Err(bad_upstream());
            }
            self.line.push(byte);
        } else if self.line.is_empty() {
            return Ok(self.data.take());
        } else {
            if let Some(value) = self.line.strip_prefix(b"data:") {
                let data = self.data.get_or_insert_with(Vec::new);
                if !data.is_empty() {
                    data.push(b'\n');
                }
                if data.len() + value.len() > EVENT_LIMIT {
                    return Err(bad_upstream());
                }
                data.extend_from_slice(value.strip_prefix(b" ").unwrap_or(value));
            }
            self.line.clear();
        }
        Ok(None)
    }
}

enum Frame {
    Data(Bytes),
    Done,
}

struct Relay {
    call: Arc<Call>,
    sender: Option<mpsc::Sender<Frame>>,
    billed: Option<Units>,
}

impl Relay {
    async fn publish(&mut self, frame: Frame) {
        if let Some(sender) = &self.sender {
            // Backpressure must never strand a bill in the provider socket.
            if sender.is_closed()
                || sender
                    .send_timeout(frame, Duration::from_secs(10))
                    .await
                    .is_err()
            {
                self.sender = None;
            }
        }
    }

    async fn event(&mut self, data: &[u8]) -> Result<bool, ApiError> {
        if data.trim_ascii() == b"[DONE]" {
            if self.billed.is_none() {
                return Err(bad_upstream());
            }
            self.publish(Frame::Done).await;
            return Ok(true);
        }
        let chunk = Completion::parse(data, &self.call)?;
        if let Some(usage) = chunk.usage {
            let units = usage.units().ok_or_else(bad_upstream)?;
            if let Some(previous) = self.billed {
                if previous == units && chunk.choices.is_empty() {
                    return Ok(false);
                }
                return Err(bad_upstream());
            }
            self.call.settle(units).await?;
            self.billed = Some(units);
        } else if self.billed.is_some() {
            // Usage is final. Do not silently pass additional unmetered text.
            return Err(bad_upstream());
        }
        if self.sender.is_some() {
            match chunk.encoded(&self.call) {
                Ok(json) => {
                    self.publish(Frame::Data(format!("data: {json}\n\n").into()))
                        .await
                }
                Err(_) => self.sender = None,
            }
        }
        Ok(false)
    }

    async fn run(mut self, mut upstream: reqwest::Response) -> Result<(), ApiError> {
        let mut decoder = Decoder::default();
        while let Some(chunk) = upstream.chunk().await.map_err(|_| bad_upstream())? {
            for &byte in &chunk {
                if let Some(data) = decoder.push(byte)? {
                    if self.event(&data).await? {
                        return Ok(());
                    }
                }
            }
        }
        Err(bad_upstream())
    }
}

pub(super) fn response(upstream: reqwest::Response, call: Arc<Call>) -> Response {
    let (tx, rx) = mpsc::channel(8);
    let delivery = call.delivery();
    let relay = Relay {
        call,
        sender: Some(tx),
        billed: None,
    };
    tokio::spawn(async move {
        // Any abnormal end drops the sender without a success sentinel. Never
        // include a provider error or fragment of a prompt in the stream.
        let _ = relay.run(upstream).await;
    });
    // An authorization check before enqueue can go stale behind a slow
    // consumer. Check on delivery, including the final success marker. An
    // idle upstream cannot keep a revoked device subscribed indefinitely.
    let body = Body::from_stream(unfold(Some((rx, delivery)), |state| async move {
        let (mut rx, delivery) = state?;
        loop {
            let frame = tokio::time::timeout(Duration::from_secs(1), rx.recv()).await;
            if delivery.check().await.is_err() {
                return Some((Err(io::Error::other("incomplete gateway stream")), None));
            }
            match frame {
                Ok(Some(Frame::Data(bytes))) => return Some((Ok(bytes), Some((rx, delivery)))),
                Ok(Some(Frame::Done)) => {
                    return Some((Ok(Bytes::from_static(b"data: [DONE]\n\n")), None))
                }
                Ok(None) => {
                    return Some((Err(io::Error::other("incomplete gateway stream")), None))
                }
                Err(_) => continue,
            }
        }
    }));
    (
        [
            (header::CONTENT_TYPE, "text/event-stream"),
            (http::HeaderName::from_static("x-accel-buffering"), "no"),
        ],
        body,
    )
        .into_response()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn split_utf8_comments_multiline_and_mixed_newlines() {
        let mut decoder = Decoder::default();
        let input = ": heartbeat\r\nevent: message\ndata: {\"delta\":\r\ndata:\"ø\"}\r\n\r\ndata: [DONE]\r\r";
        let records: Vec<_> = input
            .bytes()
            .filter_map(|b| decoder.push(b).unwrap())
            .collect();
        assert_eq!(records[0], "{\"delta\":\n\"ø\"}".as_bytes());
        assert_eq!(records[1], b"[DONE]");
        assert_eq!(records.len(), 2);
    }

    #[test]
    fn oversized_lines_and_events_are_rejected() {
        let mut decoder = Decoder {
            line: vec![b'x'; EVENT_LIMIT],
            ..Decoder::default()
        };
        assert!(decoder.push(b'x').is_err());
        let mut decoder = Decoder {
            line: b"data: more".to_vec(),
            data: Some(vec![b'x'; EVENT_LIMIT]),
            ..Decoder::default()
        };
        assert!(decoder.push(b'\n').is_err());
    }
}
