use clarp_acp::schema;
use serde_json::{Value, json};

use crate::agy;
use super::{shorten, text_of};

const WHOLE: [&str; 3] = ["Content", "CodeContent", "content"];

/// What a tool is called in the conversation: Antigravity's own name of it where the title
/// says one, else what its kind is, else its title.
pub(super) fn tool_name(update: &schema::ToolCall) -> String {
    let title = update.title.as_deref().unwrap_or_default().trim();
    let native = title
        .split(|c: char| !(c.is_ascii_alphanumeric() || c == '_'))
        .find_map(agy::known_tool);
    if let Some(name) = native {
        return name.to_string();
    }
    let raw = update.raw_input.as_ref().unwrap_or(&Value::Null);
    if raw["CommandLine"].is_string() {
        return "Bash".to_string();
    }
    // A call that gives a whole file's content and nothing to replace writes the file.
    let whole = WHOLE.iter().any(|key| raw[*key].is_string());
    if whole && !raw["TargetContent"].is_string() {
        return "Write".to_string();
    }
    let by_kind = match update.kind.as_deref().unwrap_or_default() {
        "execute" => "Bash",
        "read" => "Read",
        "edit" | "delete" | "move" => "Edit",
        "search" => "Grep",
        "fetch" => "WebFetch",
        _ => "",
    };
    match (by_kind, title) {
        ("", "") => "tool".to_string(),
        ("", title) => shorten(title, 80),
        (kind, _) => kind.to_string(),
    }
}

/// What a tool was given, under the names the conversation's tools have; the file of a
/// call that names none in its input is the first place it says it touches.
pub(super) fn tool_input(name: &str, update: &schema::ToolCall) -> Value {
    let mut input = agy::tool_input(name, update.raw_input.as_ref().unwrap_or(&Value::Null));
    let location = update
        .locations
        .as_ref()
        .and_then(|places| places.first())
        .map(|place| place.path.as_str())
        .filter(|path| !path.is_empty());
    if let (Some(path), Some(fields)) = (location, input.as_object_mut())
        && let Some(file) = fields.get_mut("file_path")
        && file.as_str().is_some_and(str::is_empty)
    {
        *file = json!(path);
    }
    // What was written or changed, where the call says it: in its input, or in the diff it
    // shows (the protocol's `{"type": "diff", "path", "oldText", "newText"}`).
    let raw = update.raw_input.as_ref().unwrap_or(&Value::Null);
    let said = |keys: &[&str]| {
        keys.iter()
            .find_map(|key| raw[*key].as_str().map(str::to_string))
    };
    let diff = update
        .content
        .iter()
        .flatten()
        .find(|block| block["type"] == "diff");
    let Some(fields) = input.as_object_mut() else {
        return input;
    };
    let mut fill = |key: &str, value: Option<String>| {
        let empty = fields
            .get(key)
            .is_none_or(|kept| kept.as_str().is_some_and(str::is_empty));
        if let Some(value) = value.filter(|value| !value.is_empty())
            && empty
        {
            fields.insert(key.to_string(), json!(value));
        }
    };
    let new_text = diff
        .and_then(|diff| diff["newText"].as_str())
        .map(str::to_string);
    if let Some(path) = diff.and_then(|diff| diff["path"].as_str()) {
        fill("file_path", Some(path.to_string()));
    }
    match name {
        "Write" => fill("content", said(&WHOLE).or(new_text)),
        "Edit" => {
            let old_text = diff
                .and_then(|diff| diff["oldText"].as_str())
                .map(str::to_string);
            fill(
                "old_string",
                said(&["TargetContent", "old_string"]).or(old_text),
            );
            fill(
                "new_string",
                said(&["ReplacementContent", "new_string"])
                    .or(new_text)
                    .or_else(|| said(&WHOLE)),
            );
        }
        _ => {}
    }
    input
}

/// What a tool gave back, and the code its command ended with where that is said.
pub(super) fn tool_output(update: &schema::ToolCall) -> (String, Option<i64>) {
    let raw = update.raw_output.as_ref().unwrap_or(&Value::Null);
    for key in ["combinedOutput", "combined_output", "output"] {
        if let Some(output) = raw[key].as_str().filter(|output| !output.is_empty()) {
            return agy::came_back(output);
        }
    }
    if let Some(output) = raw.as_str().filter(|output| !output.is_empty()) {
        return agy::came_back(output);
    }
    let mut parts: Vec<String> = Vec::new();
    for block in update.content.iter().flatten() {
        match text_of(&block["type"]) {
            "content" => {
                let text = text_of(&block["content"]["text"]);
                if !text.is_empty() {
                    parts.push(text.to_string());
                }
            }
            "diff" => parts.push(format!("Edited {}", text_of(&block["path"]))),
            _ => {}
        }
    }
    if parts.is_empty() {
        return (String::new(), None);
    }
    agy::came_back(&parts.join("\n"))
}

