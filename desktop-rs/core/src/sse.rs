//! Incremental `text/event-stream` parser. Port of
//! the C++ client's `SseParser`: only blocks whose data is a non-empty JSON
//! object are delivered; comments, keep-alives and bad JSON are dropped.

use std::fmt;

use crate::json::Object;

/// Maximum buffered bytes for a single incomplete SSE event (8 MiB, matching iOS & Android).
pub const MAX_EVENT_BYTES: usize = 8 * 1024 * 1024;

/// Returned when an incoming SSE stream exceeds [`SseParser::max_bytes`] without terminating an event.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct EventTooLarge;

impl fmt::Display for EventTooLarge {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("event stream frame exceeded maximum size")
    }
}

impl std::error::Error for EventTooLarge {}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct SseMessage {
    pub id: String,
    pub event: String,
    pub data: Object,
}

#[derive(Debug)]
pub struct SseParser {
    buffer: Vec<u8>,
    scan_pos: usize,
    max_bytes: usize,
}

impl Default for SseParser {
    fn default() -> Self {
        Self::with_max_bytes(MAX_EVENT_BYTES)
    }
}

impl SseParser {
    pub fn with_max_bytes(max_bytes: usize) -> Self {
        Self {
            buffer: Vec::new(),
            scan_pos: 0,
            max_bytes: max_bytes.max(64),
        }
    }

    pub fn max_bytes(&self) -> usize {
        self.max_bytes
    }

    /// Feeds incoming SSE chunk bytes, returning parsed messages or [`EventTooLarge`]
    /// if the buffered incomplete frame exceeds `max_bytes`.
    pub fn try_feed(&mut self, bytes: &[u8]) -> Result<Vec<SseMessage>, EventTooLarge> {
        if bytes.is_empty() {
            return Ok(Vec::new());
        }
        // Fast path: pure LF streams (the common case) avoid copying or
        // reallocating the buffer at all. Only normalize when a CR is present
        // (including a CRLF split across two chunks).
        let had_trailing_cr = self.buffer.last() == Some(&b'\r');
        let start = self.buffer.len();
        if start.saturating_add(bytes.len()) > self.max_bytes {
            // Even if chunks contain multiple events, reject single-chunk or buffered
            // overflows above the cap if no terminator appears within the allowed budget.
            // Append only when within cap, or process bounded prefix if bytes itself is huge.
            if bytes.len() > self.max_bytes && find_double_lf(bytes).is_none() {
                self.reset();
                return Err(EventTooLarge);
            }
        }
        self.buffer.extend_from_slice(bytes);
        if had_trailing_cr || bytes.contains(&b'\r') {
            let scan_from = start.saturating_sub(usize::from(had_trailing_cr));
            let mut read = scan_from;
            let mut write = scan_from;
            let len = self.buffer.len();
            while read < len {
                if self.buffer[read] == b'\r' && read + 1 < len && self.buffer[read + 1] == b'\n' {
                    read += 1;
                    continue;
                }
                self.buffer[write] = self.buffer[read];
                write += 1;
                read += 1;
            }
            self.buffer.truncate(write);
            if self.scan_pos > scan_from {
                self.scan_pos = scan_from;
            }
        }

        let mut messages = Vec::new();
        let mut cursor = 0usize;
        let mut search_from = self.scan_pos;
        while search_from < self.buffer.len() {
            let Some(rel) = find_double_lf(&self.buffer[search_from..]) else {
                break;
            };
            let end = search_from + rel;
            if end - cursor > self.max_bytes {
                self.reset();
                return Err(EventTooLarge);
            }
            let block = &self.buffer[cursor..end];
            cursor = end + 2;
            search_from = cursor;
            let message = parse_block(block);
            if !message.data.is_empty() {
                messages.push(message);
            }
        }
        if cursor > 0 {
            if cursor == self.buffer.len() {
                self.buffer.clear();
            } else {
                self.buffer.drain(..cursor);
            }
            self.scan_pos = 0;
        }
        if self.buffer.len() > self.max_bytes {
            self.reset();
            return Err(EventTooLarge);
        }
        // Keep one trailing byte in the scan window in case `\n\n` spans two chunks.
        self.scan_pos = self.buffer.len().saturating_sub(1);
        Ok(messages)
    }

    pub fn feed(&mut self, bytes: &[u8]) -> Vec<SseMessage> {
        self.try_feed(bytes).unwrap_or_default()
    }

    pub fn reset(&mut self) {
        self.buffer.clear();
        self.scan_pos = 0;
    }
}

fn find_double_lf(bytes: &[u8]) -> Option<usize> {
    bytes.windows(2).position(|w| w == b"\n\n")
}

fn parse_block(block: &[u8]) -> SseMessage {
    let mut message = SseMessage::default();
    let mut first_data: Option<&[u8]> = None;
    let mut multi_data: Vec<u8> = Vec::new();
    let mut has_multi = false;
    for line in block.split(|b| *b == b'\n') {
        if line.is_empty() || line[0] == b':' {
            continue;
        }
        let (field, mut value) = match line.iter().position(|b| *b == b':') {
            Some(separator) => (&line[..separator], &line[separator + 1..]),
            None => (line, &[][..]),
        };
        if value.first() == Some(&b' ') {
            value = &value[1..];
        }
        match field {
            b"id" => message.id = String::from_utf8_lossy(value).into_owned(),
            b"event" => message.event = String::from_utf8_lossy(value).into_owned(),
            b"data" => {
                if has_multi {
                    multi_data.push(b'\n');
                    multi_data.extend_from_slice(value);
                } else if let Some(first) = first_data {
                    has_multi = true;
                    multi_data.reserve(first.len() + 1 + value.len());
                    multi_data.extend_from_slice(first);
                    multi_data.push(b'\n');
                    multi_data.extend_from_slice(value);
                } else {
                    first_data = Some(value);
                }
            }
            _ => {}
        }
    }
    let payload: &[u8] = if has_multi {
        &multi_data
    } else if let Some(first) = first_data {
        first
    } else {
        return message;
    };
    if let Ok(serde_json::Value::Object(object)) = serde_json::from_slice(payload) {
        message.data = object;
    }
    message
}
