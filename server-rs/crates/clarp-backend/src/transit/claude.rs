//! Claude Code native session writer and validator.

use std::path::Path;

use serde_json::{Value, json};

use super::{Failed, Place, Role, Said, Writer, Written, iso, lines, spoken, uuid4, write_new};

// ---- Claude Code ----------------------------------------------------------------------------

/// Claude Code keeps a session as a file of lines under its project's directory,
/// `<config>/projects/<project of the cwd>/<session>.jsonl`, and resumes it by that name.
pub struct ClaudeWriter;

/// Error description substituted when a failed tool call has empty output: Claude's Messages API
/// rejects a `tool_result` with `is_error: true` and empty `content` with HTTP 400 (issue #938).
const EMPTY_FAILED_TOOL_RESULT: &str = "[The tool call failed with no output.]";

impl ClaudeWriter {
    /// Validates a prepared Claude `.jsonl` session before the Host switches an agent onto it
    /// (issue #938). Catches malformed lines, empty assistant content, unmatched `tool_use_id`s,
    /// and failed `tool_result` blocks with empty content that Claude's API rejects with HTTP 400.
    pub fn validate_file(path: &Path) -> Result<(), Failed> {
        let raw = std::fs::read_to_string(path).map_err(|why| {
            Failed::Translate(format!(
                "could not read prepared Claude session {}: {why}",
                path.display()
            ))
        })?;
        let mut seen_tool_uses = std::collections::HashSet::new();
        let mut messages = 0usize;
        for (idx, line) in raw.lines().enumerate() {
            if line.trim().is_empty() {
                continue;
            }
            let row: Value = serde_json::from_str(line).map_err(|why| {
                Failed::Translate(format!(
                    "prepared Claude session line {} is not valid JSON: {why}",
                    idx + 1
                ))
            })?;
            let Some(obj) = row.as_object() else {
                return Err(Failed::Translate(format!(
                    "prepared Claude session line {} is not a JSON object",
                    idx + 1
                )));
            };
            match obj.get("type").and_then(Value::as_str) {
                Some("assistant") => {
                    messages += 1;
                    let Some(blocks) = row["message"]["content"].as_array() else {
                        return Err(Failed::Translate(format!(
                            "prepared Claude session line {}: assistant message content is not an array",
                            idx + 1
                        )));
                    };
                    if blocks.is_empty() {
                        return Err(Failed::Translate(format!(
                            "prepared Claude session line {}: assistant message has empty content",
                            idx + 1
                        )));
                    }
                    for block in blocks {
                        match block["type"].as_str() {
                            Some("text") => {
                                if block["text"].as_str().is_none_or(|t| t.trim().is_empty()) {
                                    return Err(Failed::Translate(format!(
                                        "prepared Claude session line {}: assistant text block is empty",
                                        idx + 1
                                    )));
                                }
                            }
                            Some("tool_use") => {
                                let Some(id) =
                                    block["id"].as_str().filter(|id| !id.trim().is_empty())
                                else {
                                    return Err(Failed::Translate(format!(
                                        "prepared Claude session line {}: tool_use block has empty id",
                                        idx + 1
                                    )));
                                };
                                if block["name"].as_str().is_none_or(|n| n.trim().is_empty()) {
                                    return Err(Failed::Translate(format!(
                                        "prepared Claude session line {}: tool_use block has empty name",
                                        idx + 1
                                    )));
                                }
                                if !block["input"].is_object() {
                                    return Err(Failed::Translate(format!(
                                        "prepared Claude session line {}: tool_use block input is not an object",
                                        idx + 1
                                    )));
                                }
                                seen_tool_uses.insert(id.to_owned());
                            }
                            other => {
                                return Err(Failed::Translate(format!(
                                    "prepared Claude session line {}: unexpected assistant block type {other:?}",
                                    idx + 1
                                )));
                            }
                        }
                    }
                }
                Some("user") => {
                    messages += 1;
                    if let Some(blocks) = row["message"]["content"].as_array() {
                        for block in blocks {
                            if block["type"].as_str() != Some("tool_result") {
                                continue;
                            }
                            let Some(id) = block["tool_use_id"]
                                .as_str()
                                .filter(|id| !id.trim().is_empty())
                            else {
                                return Err(Failed::Translate(format!(
                                    "prepared Claude session line {}: tool_result has empty tool_use_id",
                                    idx + 1
                                )));
                            };
                            if !seen_tool_uses.contains(id) {
                                return Err(Failed::Translate(format!(
                                    "prepared Claude session line {}: tool_result references unknown tool_use_id {id}",
                                    idx + 1
                                )));
                            }
                            if block["is_error"].as_bool() == Some(true) {
                                let valid_content = match &block["content"] {
                                    Value::String(text) => !text.trim().is_empty(),
                                    Value::Array(items) => !items.is_empty(),
                                    _ => false,
                                };
                                if !valid_content {
                                    return Err(Failed::Translate(format!(
                                        "prepared Claude session line {}: failed tool_result ({id}) has empty content",
                                        idx + 1
                                    )));
                                }
                            }
                        }
                    }
                }
                _ => {}
            }
        }
        if messages == 0 {
            return Err(Failed::Translate(
                "prepared Claude session has no conversation messages".to_owned(),
            ));
        }
        Ok(())
    }

    /// The rows of a session `session` that holds `said`, in the shape Claude Code 2.1 writes.
    pub fn rows(said: &[Said], place: &Place, session: &str) -> Result<Vec<Value>, Failed> {
        let version = place.tool_version.clone().unwrap_or_default();
        let model = place.model.clone().unwrap_or_default();
        let mut rows = vec![
            json!({"type": "mode", "mode": "normal", "sessionId": session}),
            json!({"type": "permission-mode", "permissionMode": "bypassPermissions", "sessionId": session}),
        ];
        let mut parent = Value::Null;
        let mut calls = 0usize;
        for one in spoken(said) {
            let id = uuid4()?;
            let envelope = |kind: &str, id: &str, parent: &Value| {
                json!({
                    "parentUuid": parent,
                    "isSidechain": false,
                    "type": kind,
                    "uuid": id,
                    "timestamp": iso(one.at_ms),
                    "userType": "external",
                    "entrypoint": "sdk-cli",
                    "cwd": place.cwd,
                    "sessionId": session,
                    "version": version,
                    "gitBranch": "",
                })
            };
            let mut row = envelope(one.role.name(), &id, &parent);
            // The calls of an answer, each under the id its result names.
            let ids: Vec<String> = one
                .tools
                .iter()
                .map(|used| {
                    calls += 1;
                    used.call_id(calls)
                })
                .collect();
            match one.role {
                // Its content is a list of blocks. Claude Code looks into each block of an
                // answer (`"tool_use_id" in block`); a string it would walk sign by sign, and
                // die on the first. Its text comes first, then the tools it used.
                Role::Assistant => {
                    let mut content: Vec<Value> = Vec::new();
                    if !one.text.trim().is_empty() {
                        content.push(json!({"type": "text", "text": one.text}));
                    }
                    for (used, call) in one.tools.iter().zip(&ids) {
                        content.push(json!({
                            "type": "tool_use", "id": call, "name": used.tool_name(),
                            "input": used.input_object(),
                        }));
                    }
                    let stop = if one.tools.is_empty() {
                        "end_turn"
                    } else {
                        "tool_use"
                    };
                    row["message"] = json!({
                        "model": model,
                        "id": format!("msg_{}", id.replace('-', "")),
                        "type": "message",
                        "role": "assistant",
                        "content": content,
                        "stop_reason": stop,
                        "stop_sequence": null,
                        "usage": {
                            "input_tokens": 0,
                            "cache_creation_input_tokens": 0,
                            "cache_read_input_tokens": 0,
                            "output_tokens": 0,
                        },
                    });
                }
                // A user's words are a plain string.
                Role::User => {
                    row["message"] = json!({"role": "user", "content": one.text});
                    row["permissionMode"] = json!("bypassPermissions");
                    row["promptId"] = json!(uuid4()?);
                    row["promptSource"] = json!("sdk");
                }
            }
            parent = json!(id);
            rows.push(row);
            // What the tools gave back comes in the user's next message, as Claude Code
            // writes it: one block for each call, under the call's id.
            if !one.tools.is_empty() {
                let id = uuid4()?;
                let mut row = envelope("user", &id, &parent);
                let results: Vec<Value> = one
                    .tools
                    .iter()
                    .zip(&ids)
                    .map(|(used, call)| {
                        let is_error = used.failed || used.output.is_none();
                        let raw = used.result();
                        let content = if is_error && raw.trim().is_empty() {
                            EMPTY_FAILED_TOOL_RESULT.to_string()
                        } else {
                            raw
                        };
                        json!({
                            "type": "tool_result", "tool_use_id": call,
                            "content": content,
                            "is_error": is_error,
                        })
                    })
                    .collect();
                row["message"] = json!({"role": "user", "content": results});
                parent = json!(id);
                rows.push(row);
            }
        }
        Ok(rows)
    }
}

impl Writer for ClaudeWriter {
    fn backend(&self) -> &'static str {
        "claude"
    }

    fn write(&self, said: &[Said], place: &Place) -> Result<Written, Failed> {
        let session = uuid4()?;
        let rows = Self::rows(said, place, &session)?;
        let project = crate::past::claude_project(&place.cwd);
        let file = place
            .tool_home
            .join("projects")
            .join(project)
            .join(format!("{session}.jsonl"));
        write_new(&file, &lines(&rows))?;
        Ok(Written {
            session,
            carried: spoken(said).count(),
            files: vec![file],
            dirs: Vec::new(),
            rows: Vec::new(),
        })
    }

    fn validate(&self, written: &Written) -> Result<(), Failed> {
        if written.files.is_empty() {
            return Err(Failed::Translate(
                "prepared Claude session has no session file".to_owned(),
            ));
        }
        for file in &written.files {
            Self::validate_file(file)?;
        }
        Ok(())
    }
}
