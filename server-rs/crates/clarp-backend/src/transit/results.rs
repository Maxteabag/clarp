//! Tool-call capture, Claude transcript result backfilling, truncation, and quoted rendering.

use std::path::Path;

use serde_json::{Value, json};
use sha2::{Digest as _, Sha256};

use super::Said;

/// How long a tool's result, or its input, is carried at most, in bytes: what is past it is
/// cut, with a line that says how much ([`cut`]).
pub const RESULT_MOST: usize = 8 * 1024;

/// How long a carried call id is at most, in signs: Codex's provider refuses a longer one,
/// and with it every turn of the conversation.
pub const CALL_ID_MOST: usize = 64;

/// One use of a tool by the agent, with what it gave back, as the Host recorded it (or, for
/// a result the Host kept only the start of, as the source tool's own transcript has it).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Used {
    /// The id the source tool gave the call, where it gave one the Host kept.
    pub id: String,
    pub name: String,
    pub input: Value,
    /// What it gave back. `None`: it never returned (its turn was cut off).
    pub output: Option<String>,
    /// It returned an error.
    pub failed: bool,
    /// The Host kept only the start of the result, and nothing has the rest of it.
    pub shortened: bool,
    /// The session of the source tool the call was made in, where the Host knows it: where
    /// a result the Host kept only the start of is looked up whole.
    pub session: Option<String>,
}

impl Used {
    /// The call's input as JSON text, cut past [`RESULT_MOST`].
    pub fn input_text(&self) -> String {
        let input = if self.input.is_null() {
            "{}".to_string()
        } else {
            self.input.to_string()
        };
        cut(&input, RESULT_MOST)
    }

    /// The call's input as an object, which is what a tool call's input must be: anything
    /// else is put under `input`.
    pub fn input_object(&self) -> Value {
        match &self.input {
            Value::Object(_) => self.input.clone(),
            Value::Null => json!({}),
            other => json!({"input": other}),
        }
    }

    /// What is carried of the result: the result, cut past [`RESULT_MOST`], or a line that
    /// says there is none.
    pub fn result(&self) -> String {
        match &self.output {
            None => "[The call never returned: its turn was cut off.]".to_string(),
            Some(output) if self.shortened => format!(
                "{}\n[Clarp kept only the start of this result; the rest was not carried.]",
                cut(output.trim_end_matches('\u{2026}'), RESULT_MOST)
            ),
            Some(output) => cut(output, RESULT_MOST),
        }
    }

    /// A call id the target tools take: letters, digits, `_` and `-`, never empty, at most
    /// [`CALL_ID_MOST`] signs. A longer id (one carried from OpenCode, or a Host row id) becomes
    /// `call_` and the start of the SHA-256 of the whole id, the same on every run, so a call
    /// and its output, both written from this, still pair.
    pub fn call_id(&self, at: usize) -> String {
        let id: String = self
            .id
            .chars()
            .map(|c| {
                if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                    c
                } else {
                    '_'
                }
            })
            .collect();
        if id.is_empty() {
            format!("call_carried_{at}")
        } else if id.len() > CALL_ID_MOST {
            let digest = Sha256::digest(self.id.as_bytes());
            let hex: String = digest[..16].iter().map(|b| format!("{b:02x}")).collect();
            format!("call_{hex}")
        } else {
            id
        }
    }

    /// A tool name the target tools take: letters, digits, `_` and `-`, at most 64 signs.
    pub fn tool_name(&self) -> String {
        let name: String = self
            .name
            .chars()
            .map(|c| {
                if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                    c
                } else {
                    '_'
                }
            })
            .take(64)
            .collect();
        if name.is_empty() {
            "tool".to_string()
        } else {
            name
        }
    }
}

impl Used {
    /// A call as the Host's record has it, made in the source tool's session `session`.
    pub fn recorded(call: &clarp_kernel::conversation::ToolCall, session: Option<String>) -> Self {
        use clarp_kernel::conversation::ToolStatus;
        let output = call
            .output
            .clone()
            .filter(|_| !matches!(call.status, ToolStatus::Running | ToolStatus::Interrupted));
        // A result the record shortened ends in the mark, past as many signs as it keeps.
        let shortened = output.as_deref().is_some_and(|output| {
            output.ends_with('\u{2026}') && output.chars().count() > crate::TOOL_OUTPUT_KEPT
        });
        Self {
            id: call.id.clone(),
            name: call.name.clone(),
            input: call.input.clone(),
            output,
            failed: call.status == ToolStatus::Error,
            shortened,
            session,
        }
    }
}

/// Fills in, from Claude Code's own transcripts under `projects`, the results of calls made
/// in Claude that the Host kept only the start of, or nothing of (a picture has no text):
/// Claude Code keeps each whole, under the id the Host keeps the call by. A picture is never
/// carried: it is named, with the file it was read from where the call says.
pub fn whole_results(said: &mut [Said], projects: &Path, cwd: &str) {
    use std::collections::{BTreeMap, BTreeSet};
    let mut wanted: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
    for used in said.iter().flat_map(|one| &one.tools) {
        let short = used.shortened || used.output.as_deref().is_some_and(str::is_empty);
        if let Some(session) = used
            .session
            .as_ref()
            .filter(|_| short && !used.id.is_empty())
        {
            wanted
                .entry(session.clone())
                .or_default()
                .insert(used.id.clone());
        }
    }
    let mut found: BTreeMap<String, String> = BTreeMap::new();
    for (session, ids) in wanted {
        let Some(path) = crate::past::claude_transcript(projects, cwd, &session, true) else {
            continue;
        };
        let Ok(file) = std::fs::File::open(path) else {
            continue;
        };
        for line in std::io::BufRead::split(std::io::BufReader::new(file), b'\n') {
            let Ok(line) = line else {
                break;
            };
            // Only a line that holds a result is read whole.
            if !line.windows(11).any(|w| w == b"tool_result") {
                continue;
            }
            let Ok(entry) = serde_json::from_slice::<Value>(&line) else {
                continue;
            };
            for block in entry["message"]["content"].as_array().into_iter().flatten() {
                let id = block["tool_use_id"].as_str().unwrap_or_default();
                if block["type"] == "tool_result" && ids.contains(id) {
                    found.insert(id.to_string(), result_text(&block["content"]));
                }
            }
        }
    }
    for used in said.iter_mut().flat_map(|one| &mut one.tools) {
        if let Some(text) = found.get(&used.id) {
            let file = ["file_path", "path"]
                .iter()
                .find_map(|key| used.input[key].as_str());
            let named = match file {
                Some(file) => format!("[A picture, not carried: it is the file {file}.]"),
                None => "[A picture, not carried.]".to_string(),
            };
            used.output = Some(text.replace(PICTURE, &named));
            used.shortened = false;
        }
    }
}

const PICTURE: &str = "\u{0}picture\u{0}";

/// The text of a result Claude Code kept: its text, or the texts of its parts, a picture
/// as a mark that [`whole_results`] names.
fn result_text(content: &Value) -> String {
    match content {
        Value::String(text) => text.clone(),
        Value::Array(parts) => parts
            .iter()
            .filter_map(|part| match part["type"].as_str() {
                Some("image") => Some(PICTURE.to_string()),
                _ => part["text"].as_str().map(str::to_string),
            })
            .collect::<Vec<_>>()
            .join("\n"),
        _ => String::new(),
    }
}

/// `text` whole where it is no longer than `most` bytes; else its first `most` bytes (never a
/// sign cut in half) and a line that says how many bytes were cut.
pub fn cut(text: &str, most: usize) -> String {
    if text.len() <= most {
        return text.to_string();
    }
    let mut end = most;
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    format!(
        "{}\n[\u{2026} {} more bytes of this were cut when the conversation moved.]",
        &text[..end],
        text.len() - end
    )
}

/// A tool's use as a quoted block in the text, for a target that has no form of its own for
/// it: the tool's name, its input, and what it gave back, each line of the result quoted.
pub fn quoted(used: &Used) -> String {
    let status = if used.failed { " (an error)" } else { "" };
    let result: Vec<String> = used
        .result()
        .lines()
        .map(|line| format!("> {line}"))
        .collect();
    format!(
        "[Tool call: {}]\nInput: {}\nResult{status}:\n{}\n[End of tool call]",
        used.name,
        used.input_text(),
        result.join("\n")
    )
}

/// An answer's text with its tools' uses as quoted blocks after it ([`quoted`]).
pub fn with_quoted(said: &Said) -> String {
    let mut parts: Vec<String> = Vec::new();
    if !said.text.trim().is_empty() {
        parts.push(said.text.clone());
    }
    parts.extend(said.tools.iter().map(quoted));
    parts.join("\n\n")
}
