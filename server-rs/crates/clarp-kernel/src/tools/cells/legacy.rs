use serde_json::{Map, Value, json};

use super::*;

// ---- the older records of a call -----------------------------------------------------------

/// The card of a call as an older record has it (`_codex_tool`).
pub fn card(name: &str, payload: &Map<String, Value>) -> Value {
    let mut out = json!({
        "name": name, "summary": name, "action": name, "file_path": "", "status": "recorded",
    });
    if let Some(id) = some_of(&[payload.get("call_id"), payload.get("id")]) {
        out["id"] = id.clone();
    }
    match name {
        "exec_command" | "shell" | "local_shell" => {
            let command = command_of(payload.get("arguments"));
            out["name"] = Value::from("Bash");
            out["command"] = Value::from(command.as_str());
            out["summary"] = Value::from(head(&command, 80));
            out["action"] = Value::from("run");
        }
        "apply_patch" => {
            if let Some(Value::String(text)) = payload.get("input") {
                let paths = patch_paths(text);
                let edits = patch_edits(text);
                out["name"] = Value::from("Edit");
                out["summary"] = Value::from("apply_patch");
                out["action"] = Value::from("edit");
                out["content"] = Value::from(clip(text, 600));
                if let Some(first) = paths.first() {
                    out["file_path"] = Value::from(*first);
                    let named: Vec<&str> = paths.iter().take(3).copied().collect();
                    out["summary"] = Value::from(named.join(", "));
                }
                match edits.as_slice() {
                    [] => {}
                    [only] => {
                        out["old"] = only["old"].clone();
                        out["new"] = only["new"].clone();
                    }
                    several => {
                        out["name"] = Value::from("MultiEdit");
                        out["edits"] = Value::from(several.to_vec());
                        out["edit_count"] = Value::from(several.len());
                    }
                }
            }
        }
        "web_search" | "web_search_call" => {
            out["name"] = Value::from("WebSearch");
            out["action"] = Value::from("search");
        }
        _ => {
            let words = super::super::summarize(name, &json!({}));
            let or_name = |said: String| {
                if said.is_empty() {
                    name.to_string()
                } else {
                    said
                }
            };
            out["summary"] = Value::from(or_name(words.summary));
            out["action"] = Value::from(or_name(words.action));
        }
    }
    out
}

/// Gives a call what came back for it: its card is over and says a little of it, and its
/// cell shows it (`_attach_output`). A call is known by its id; with none, the last that
/// still waits is meant.
pub fn attach_output(turns: &mut [Value], id: &str, output: &Value) {
    let text = clean_output(output);
    let code = exit_code_in(output);
    let named = |held: &Value| id.is_empty() || held.get("id").and_then(Value::as_str) == Some(id);
    for turn in turns.iter_mut().rev() {
        if let Some(tools) = turn["tools"].as_array_mut() {
            let waits = |tool: &&mut Value| {
                named(tool) && !matches!(tool["status"].as_str(), Some("ok" | "error"))
            };
            if let Some(tool) = tools.iter_mut().rev().find(waits) {
                tool["status"] = Value::from("ok");
                tool["result"] = Value::from(clip(&text, 300));
            }
        }
        let Some(cells) = turn["display_cells"].as_array_mut() else {
            continue;
        };
        let Some(held) = cells.iter_mut().rev().find(|held| named(held)) else {
            continue;
        };
        let own = text_of(&[held.get("id")]);
        *held = match held["kind"].as_str() {
            Some("command") => {
                let ran = text_of(&[held.get("summary")]);
                let id = if own.is_empty() { id } else { &own };
                let mut made = command(&ran, id, Some(&Value::from(text.as_str())), code, false);
                // What a reader marked the cell with stays on it. The Python Host makes the
                // cell anew here and loses the marks of an older record, so that the cell of
                // a call stays beside the cells of what the call ran (its defect R41).
                for (name, mark) in held
                    .as_object()
                    .into_iter()
                    .flatten()
                    .filter(|(name, _)| name.starts_with('_'))
                {
                    made[name.as_str()] = mark.clone();
                }
                made
            }
            Some("subagents") => subagent_answered(held, output),
            Some("patch") => {
                let mut cell = held.clone();
                cell["status"] = Value::from("ok");
                cell
            }
            _ => {
                let mut cell = held.clone();
                cell["status"] = Value::from("ok");
                let title = match held.get("title") {
                    Some(Value::String(title)) if title == "Calling" => Value::from("Called"),
                    Some(title) => title.clone(),
                    None => Value::from("Called"),
                };
                cell["title"] = title;
                cell["lines"] = Value::Array(preview(&Value::from(text.as_str()), OUTPUT_LINES));
                cell
            }
        };
        return;
    }
}

/// What kind of call an older record is, and the tool it stands for: a call that runs
/// other tools inside it (`exec`) stands for the first of them that counts
/// (`_legacy_tool_category`).
pub fn older_kind(name: &str, payload: &Map<String, Value>) -> (&'static str, String) {
    let named = token_of(name);
    let kind = match named.as_str() {
        "exec_command" | "shell" | "local_shell" => "command",
        "apply_patch" => "patch",
        "web_search" | "web_search_call" | "web__run" => "web_search",
        "view_image" | "image_gen__imagegen" => "image",
        "wait" | "write_stdin" => "status",
        "spawn_agent" | "send_message" | "followup_task" | "wait_agent" | "list_agents"
        | "interrupt_agent" => "subagents",
        "exec" => "",
        _ => "tool",
    };
    if !kind.is_empty() {
        return (kind, named);
    }
    let source = text_of(&[payload.get("input"), payload.get("arguments")]);
    let nested: Vec<String> = NESTED_TOOL
        .captures_iter(&source)
        .map(|found| token_of(&found[1]))
        .collect();
    let by_weight = [
        ("apply_patch", "patch"),
        ("exec_command", "command"),
        ("web__run", "web_search"),
        ("view_image", "image"),
        ("image_gen__imagegen", "image"),
        ("write_stdin", "status"),
        ("wait", "status"),
        ("spawn_agent", "subagents"),
        ("send_message", "subagents"),
        ("followup_task", "subagents"),
        ("wait_agent", "subagents"),
    ];
    for (tool, kind) in by_weight {
        if nested.iter().any(|name| name == tool) {
            return (kind, tool.to_string());
        }
    }
    (
        "tool",
        nested
            .into_iter()
            .next()
            .unwrap_or_else(|| "exec".to_string()),
    )
}

/// The cell of a call that runs other tools inside it, while nothing came back yet
/// (`_nested_exec_cell`).
pub fn nested(payload: &Map<String, Value>, id: &str) -> Value {
    let (kind, tool) = older_kind("exec", payload);
    let source = text_of(&[payload.get("input"), payload.get("arguments")]);
    let running = |kind: &str, title: &str, summary: &str| {
        cell(kind, title, summary, "running", id, Vec::new())
    };
    match kind {
        "command" => {
            let found = JSON_COMMAND.captures(&source);
            let written = found.and_then(|found| serde_json::from_str::<Value>(&found[1]).ok());
            let ran = written
                .as_ref()
                .and_then(Value::as_str)
                .filter(|ran| !ran.is_empty());
            command(ran.unwrap_or("command"), id, None, None, true)
        }
        "patch" => running("patch", "Editing", "apply_patch"),
        "web_search" => web_search(id, Some(&Value::from("web")), true),
        "image" => running("image", "Viewing image", &tool),
        "subagents" => running("subagents", "Agent activity", &tool),
        "status" => {
            let title = if tool == "write_stdin" {
                "Continuing command"
            } else {
                "Waiting"
            };
            running("status", title, "background command")
        }
        _ => generic(&tool, payload, "running"),
    }
}

/// The cell of any other call of an older record, by its name (`_legacy_function_cell`).
pub fn older(name: &str, payload: &Map<String, Value>, id: &str) -> Value {
    let named = token_of(name);
    let namespace = token(payload.get("namespace"));
    let given = object_of(payload.get("arguments"));
    let running = |kind: &str, title: &str, summary: &str| {
        cell(kind, title, summary, "running", id, Vec::new())
    };
    match named.as_str() {
        "update_plan" => {
            let steps = any_of(&[given.get("plan")]).and_then(Value::as_array);
            let lines = steps.into_iter().flatten().filter_map(object).map(|step| {
                let status = text_of(&[step.get("status")]);
                line(
                    &text_of(&[step.get("step")]),
                    &titled(&status.replace('_', " ")),
                    "status",
                )
            });
            cell("plan", "Updated plan", "", "ok", id, lines.collect())
        }
        "get_goal" | "create_goal" | "update_goal" => {
            let title = match named.as_str() {
                "get_goal" => "Checked goal",
                "create_goal" => "Created goal",
                _ => "Updated goal",
            };
            let summary = text_of(&[given.get("objective"), given.get("status")]);
            cell("plan", title, &summary, "ok", id, Vec::new())
        }
        "wait" => running("status", "Waiting", "background work"),
        "write_stdin" => {
            let summary = text_of(&[given.get("session_id"), given.get("cell_id")]);
            running("status", "Continuing command", &summary)
        }
        "run" | "web__run" if matches!(namespace.as_str(), "web" | "") => {
            let asked = if given.is_empty() {
                object_of(payload.get("input"))
            } else {
                given
            };
            let first = asked
                .get("search_query")
                .and_then(Value::as_array)
                .and_then(|all| all.first());
            let query = first
                .and_then(Value::as_object)
                .map(|first| text_of(&[first.get("q")]));
            let query = query
                .filter(|query| !query.is_empty())
                .unwrap_or_else(|| "web".to_string());
            web_search(id, Some(&Value::from(query)), true)
        }
        "view_image" | "image_gen__imagegen" => {
            let title = if named == "view_image" {
                "Viewing image"
            } else {
                "Generating image"
            };
            let summary = text_of(&[given.get("path"), given.get("prompt")]);
            running("image", title, &head(&summary, 240))
        }
        "spawn_agent" | "send_message" | "followup_task" | "wait_agent" | "list_agents"
        | "interrupt_agent" => {
            subagent_call(name, payload, true).unwrap_or_else(|| generic(name, payload, "recorded"))
        }
        _ => generic(name, payload, "recorded"),
    }
}
