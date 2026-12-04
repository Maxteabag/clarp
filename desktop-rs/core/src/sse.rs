//! Incremental `text/event-stream` parser. Port of
//! the C++ client's `SseParser`: only blocks whose data is a non-empty JSON
//! object are delivered; comments, keep-alives and bad JSON are dropped.

use crate::json::Object;

#[derive(Debug, Clone, Default, PartialEq)]
pub struct SseMessage {
    pub id: String,
    pub event: String,
    pub data: Object,
}

#[derive(Debug, Default)]
pub struct SseParser {
    buffer: Vec<u8>,
}

impl SseParser {
    pub fn feed(&mut self, bytes: &[u8]) -> Vec<SseMessage> {
        if bytes.is_empty() {
            return Vec::new();
        }
        // Fast path: pure LF streams (the common case) avoid copying or
        // reallocating the buffer at all. Only normalize when a CR is present
        // (including a CRLF split across two chunks).
        let had_trailing_cr = self.buffer.last() == Some(&b'\r');
        let start = self.buffer.len();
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
        }

        let mut messages = Vec::new();
        let mut cursor = 0usize;
        while let Some(rel) = find_double_lf(&self.buffer[cursor..]) {
            let block = &self.buffer[cursor..cursor + rel];
            cursor += rel + 2;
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
        }
        messages
    }

    pub fn reset(&mut self) {
        self.buffer.clear();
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
