//! Draft messages and live-item block projection for Claude Code streams.

use std::collections::HashMap;

use clarp_kernel::live::Glimpse;
use serde_json::{Value, json};

use crate::Signal;
use super::text_of;

/// A message of the agent's while it is being written.
pub(super) struct Draft {
    /// The provider's id for the message. Empty when the tool did not say.
    pub(super) id: String,
    /// The text blocks of the message, by their index in it.
    pub(super) blocks: Vec<(u64, String)>,
    /// A keyless draft can ignore its snapshots only while its text stream is current.
    pub(super) streamed_text: bool,
    /// The tools the message calls, by the ids of their uses, in the order it calls them.
    pub(super) tools: Vec<String>,
}

impl Draft {
    pub(super) fn text(&self) -> String {
        let mut text = String::new();
        for (_, block) in &self.blocks {
            if block.is_empty() {
                continue;
            }
            if !text.is_empty() {
                text.push_str("\n\n");
            }
            text.push_str(block);
        }
        text
    }
}

pub(super) struct ResultFacts {
    pub(super) is_error: bool,
    pub(super) text: String,
    /// Why the tool says the turn ended (`completed`, `api_error`, `prompt_too_long`, ...).
    pub(super) terminal_reason: String,
}

/// What the ids of Claude Code's live items begin with.
pub(super) const SHOWN: &str = "cl";


/// What kind of item a block of a message is shown as.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Block {
    Reasoning,
    Message,
    Tool,
}

/// The row a standalone block reader associates with a text block's provider message.
pub(super) type BlockRow<'a> = &'a dyn Fn(&str) -> Option<String>;

/// What those who watch a turn are shown of it: every block of a message as an item of its
/// own, a tool call from the moment its name is known, and what each tool returned.
///
/// The Python Host's `ClaudeLiveItems` (`server/lib/live_claude.py`), held to it by the
/// streams in `clarp-kernel/tests/fixtures/live-vectors.json`.
#[derive(Debug, Default)]
pub(super) struct Shown {
    /// The message being written, by the provider's id.
    message: String,
    /// Its blocks so far, in the order they began: which block, what it is shown as, and
    /// the id of its item.
    blocks: Vec<(i64, Block, String)>,
    /// The text of each message and thought so far, by item.
    texts: HashMap<String, String>,
    /// What each tool call is given, as far as it has arrived, by block.
    inputs: HashMap<i64, String>,
    /// The name of each tool that was called, by the provider's id of the call.
    tools: HashMap<String, String>,
}

impl Shown {
    fn block(&self, index: i64) -> Option<(Block, String)> {
        self.blocks
            .iter()
            .find(|(at, _, _)| *at == index)
            .map(|(_, kind, id)| (*kind, id.clone()))
    }

    fn begin(&mut self, index: i64, kind: Block, id: &str) {
        let block = (index, kind, id.to_string());
        match self.blocks.iter_mut().find(|(at, _, _)| *at == index) {
            Some(held) => *held = block,
            None => self.blocks.push(block),
        }
    }

    /// Takes one event of the stream. Root replies are shown from their draft instead.
    /// A block reader can still show text from a nested stream, which has no parent row.
    pub(super) fn see(&mut self, event: &Value, row: Option<BlockRow<'_>>, out: &mut Vec<Signal>) {
        let piece = match text_of(&event["type"]) {
            "user" => {
                self.returned(&event["message"]["content"], out);
                return;
            }
            "stream_event" if event["event"].is_object() => &event["event"],
            _ => return,
        };
        let index = piece["index"].as_i64();
        match (text_of(&piece["type"]), index) {
            ("message_start", _) => {
                self.message = text_of(&piece["message"]["id"]).to_string();
                self.blocks.clear();
                self.inputs.clear();
            }
            ("message_stop", _) => {
                for (_, kind, id) in &self.blocks {
                    if matches!(kind, Block::Reasoning | Block::Message) {
                        out.push(Signal::Glimpse(Glimpse::Done { id: id.clone() }));
                    }
                }
            }
            ("content_block_start", Some(index)) => {
                self.block_began(index, &piece["content_block"], row, out);
            }
            ("content_block_delta", Some(index)) => self.block_grew(index, &piece["delta"], out),
            ("content_block_stop", Some(index)) => self.block_ended(index, out),
            _ => {}
        }
    }

    fn block_began(
        &mut self,
        index: i64,
        block: &Value,
        row: Option<BlockRow<'_>>,
        out: &mut Vec<Signal>,
    ) {
        let id = format!("{SHOWN}:{}:{index}", self.message);
        match text_of(&block["type"]) {
            "thinking" | "redacted_thinking" => {
                let text = text_of(&block["thinking"]).to_string();
                self.begin(index, Block::Reasoning, &id);
                self.texts.insert(id.clone(), text.clone());
                out.push(Signal::Glimpse(Glimpse::Reasoning { id, text }));
            }
            "text" => {
                if let Some(row) = row {
                    let text = text_of(&block["text"]).to_string();
                    self.begin(index, Block::Message, &id);
                    self.texts.insert(id.clone(), text.clone());
                    let row = row(&self.message);
                    out.push(Signal::Glimpse(Glimpse::Message { id, text, row }));
                }
            }
            "tool_use" | "server_tool_use" if !text_of(&block["id"]).is_empty() => {
                let call_id = text_of(&block["id"]).to_string();
                let name = match text_of(&block["name"]) {
                    "" => "tool",
                    name => name,
                };
                let id = format!("{SHOWN}:{call_id}");
                self.begin(index, Block::Tool, &id);
                self.tools.insert(call_id.clone(), name.to_string());
                self.inputs.insert(index, String::new());
                out.push(Signal::Glimpse(Glimpse::Tool {
                    id,
                    call_id,
                    name: name.to_string(),
                    input: block["input"].clone(),
                    whole: false,
                }));
            }
            _ => {}
        }
    }

    fn block_grew(&mut self, index: i64, delta: &Value, out: &mut Vec<Signal>) {
        let Some((kind, id)) = self.block(index) else {
            return;
        };
        match (kind, text_of(&delta["type"])) {
            (Block::Reasoning, "thinking_delta") => {
                let text = self.texts.entry(id.clone()).or_default();
                text.push_str(text_of(&delta["thinking"]));
                let text = text.clone();
                out.push(Signal::Glimpse(Glimpse::Reasoning { id, text }));
            }
            (Block::Message, "text_delta") => {
                let text = self.texts.entry(id.clone()).or_default();
                text.push_str(text_of(&delta["text"]));
                let text = text.clone();
                out.push(Signal::Glimpse(Glimpse::Message {
                    id,
                    text,
                    row: None,
                }));
            }
            (Block::Tool, "input_json_delta") => {
                self.inputs
                    .entry(index)
                    .or_default()
                    .push_str(text_of(&delta["partial_json"]));
            }
            _ => {}
        }
    }

    fn block_ended(&mut self, index: i64, out: &mut Vec<Signal>) {
        let Some((kind, id)) = self.block(index) else {
            return;
        };
        if kind != Block::Tool {
            out.push(Signal::Glimpse(Glimpse::Done { id }));
            return;
        }
        // What the tool is given is whole now. What is no JSON is taken for nothing given;
        // what is JSON and no object is left alone.
        let given = self.inputs.get(&index).map_or("", String::as_str);
        let input = match given {
            "" => json!({}),
            given => serde_json::from_str::<Value>(given).unwrap_or_else(|_| json!({})),
        };
        if !input.is_object() {
            return;
        }
        let call_id = id.split_once(':').map_or("", |(_, call)| call).to_string();
        let name = self.tools.get(&call_id).map_or("tool", String::as_str);
        out.push(Signal::Glimpse(Glimpse::Tool {
            id,
            name: name.to_string(),
            call_id,
            input,
            whole: true,
        }));
    }

    /// What tools returned: the parts of a message of the user's that are results.
    fn returned(&self, content: &Value, out: &mut Vec<Signal>) {
        for part in content.as_array().into_iter().flatten() {
            if text_of(&part["type"]) != "tool_result" {
                continue;
            }
            out.push(Signal::Glimpse(Glimpse::Returned {
                id: format!("{SHOWN}:{}", text_of(&part["tool_use_id"])),
                content: part["content"].clone(),
                failed: clarp_kernel::live::truthy(&part["is_error"]),
                exit_code: None,
            }));
        }
    }
}
