//! ACP stream message classification, tool-outliving rules, and markdown paragraph-cut tracking.

use std::collections::BTreeSet;

use clarp_acp::schema;
use serde_json::{Value, json};

/// Whether a tool call may spawn work that outlives its own ACP tool_call_update (subagents,
/// swarms, schedules, or daemon commands), where `session/cancel` could kill the background child.
///
/// Note: `agy acp` sets `title` to the shell command line for `execute` calls (e.g.
/// `sleep 3 && echo swarm-job-done`) or file path for `read`/`edit` calls, so we must not
/// substring-match `"swarm"` / `"subagent"` / `"schedule"` on ordinary command or file titles.
pub(super) fn may_outlive_prompt(call: &schema::ToolCall) -> bool {
    if let Some(input) = call.raw_input.as_ref() {
        if input["IsDaemon"].as_bool() == Some(true) || input["is_daemon"].as_bool() == Some(true) {
            return true;
        }
        if input.get("TypeName").is_some() && input.get("Prompt").is_some() {
            return true;
        }
        if input.get("DurationSeconds").is_some() || input.get("CronExpression").is_some() {
            return true;
        }
        if input.get("action").and_then(Value::as_str) == Some("add")
            && input.get("brief").is_some()
        {
            return true;
        }
        if input.get("CommandLine").is_some() || input.get("command").is_some() {
            return false;
        }
    }
    if matches!(
        call.kind.as_deref(),
        Some("execute" | "read" | "edit" | "delete" | "move" | "search" | "fetch")
    ) {
        return false;
    }
    call.title.as_deref().is_some_and(|title| {
        let lower = title.to_ascii_lowercase();
        lower.contains("invoke_subagent")
            || lower.contains("subagent")
            || lower.contains("swarm")
            || lower.contains("schedule")
    })
}

/// Whether an update is Antigravity at work on its prompt: what it writes, thinks or plans, a
/// tool call it begins, or its own echo of the message. Not what it says by itself of the
/// conversation (its commands, its title, how full it is), and not a tool call begun before:
/// a command started earlier that ends now (a background build) says nothing of the message.
pub(super) fn works(message: &Value, seen_tools: &BTreeSet<String>) -> bool {
    let update = &message["params"]["update"];
    match update["sessionUpdate"].as_str() {
        Some("agent_message_chunk" | "agent_thought_chunk" | "plan" | "user_message_chunk") => true,
        Some("tool_call" | "tool_call_update") => update["toolCallId"]
            .as_str()
            .is_some_and(|id| !id.is_empty() && !seen_tools.contains(id)),
        _ => false,
    }
}

/// What the driver knows of the message being written, for where a paragraph break in it ends.
#[derive(Clone, Default)]
pub(super) struct Written {
    /// How many line breaks the message ends with, at most two.
    breaks: usize,
    /// Inside a code block, by the fence that opened it: three backticks or three tildes first
    /// on a line, after spaces, until a line of the same kind closes it. A blank line in it is
    /// no paragraph break, and no line end in it is a place to cut.
    fence: Option<char>,
    /// The fence characters first on the line being written, after spaces, and their kind.
    ticks: u8,
    line_char: Option<char>,
    /// The line being written is known to be a fence line or not.
    line_known: bool,
}

impl Written {
    /// Takes in a piece of the message: where in it the first paragraph break outside a code
    /// block ends, just after its last line break so that the rest begins with words. None
    /// when the piece holds no such break.
    pub(super) fn take(&mut self, words: &str) -> Option<usize> {
        let mut found = None;
        for (at, c) in words.char_indices() {
            if found.is_none()
                && !matches!(c, '\n' | '\r')
                && self.breaks >= 2
                && self.fence.is_none()
            {
                found = Some(at);
            }
            self.step(c);
        }
        if found.is_none() && self.breaks >= 2 && self.fence.is_none() {
            found = Some(words.len());
        }
        found
    }

    /// Takes in a piece of the message up to its first line end outside a code block: where
    /// that line end ends. None when the piece holds no such line end.
    pub(super) fn line_end(&mut self, words: &str) -> Option<usize> {
        for (at, c) in words.char_indices() {
            let ends = c == '\n' && self.fence.is_none();
            self.step(c);
            if ends {
                return Some(at + 1);
            }
        }
        None
    }

    /// The message stands at the start of a line outside a code block: a cut can come now.
    pub(super) fn at_line_start(&self) -> bool {
        self.breaks > 0 && self.fence.is_none()
    }

    fn step(&mut self, c: char) {
        match c {
            '\n' => {
                self.breaks = (self.breaks + 1).min(2);
                self.ticks = 0;
                self.line_char = None;
                self.line_known = false;
            }
            '\r' => {}
            _ => {
                self.breaks = 0;
                self.first_on_line(c);
            }
        }
    }

    /// A character of the line being written: the third backtick (or tilde) first on it opens
    /// a code block, or closes one that a fence of its kind opened.
    fn first_on_line(&mut self, c: char) {
        if self.line_known || (c == ' ' && self.ticks == 0) {
            return;
        }
        if !matches!(c, '`' | '~') || self.line_char.is_some_and(|kind| kind != c) {
            self.line_known = true;
            return;
        }
        self.line_char = Some(c);
        self.ticks += 1;
        if self.ticks == 3 {
            self.fence = match self.fence {
                None => Some(c),
                Some(open) if open == c => None,
                other => other,
            };
            self.line_known = true;
        }
    }
}

/// A piece of a message with other words: a part of it, printed on its own.
pub(super) fn with_words(message: &Value, words: &str) -> Value {
    let mut part = message.clone();
    part["params"]["update"]["content"]["text"] = json!(words);
    part
}
