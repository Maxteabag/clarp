//! Named-tool classification, parameter validation, template rendering, and lookup.

use super::*;

// ---- named tools ---------------------------------------------------------------------------

/// What a use says under one of several names, in itself or in what it was given: the
/// first that is a text and says something, without the blanks around it.
pub(super) fn field<'a>(activity: &'a Map<String, Value>, keys: &[&str]) -> &'a str {
    let inputs = activity.get("input").and_then(Value::as_object);
    for key in keys {
        for source in [Some(activity), inputs].into_iter().flatten() {
            let said = source.get(*key).and_then(Value::as_str).map(python::strip);
            if let Some(said) = said.filter(|said| !said.is_empty()) {
                return said;
            }
        }
    }
    ""
}

/// What a value says where Python takes it as a text (`str(value or "")`).
pub(super) fn said_of(value: Option<&Value>) -> String {
    match value {
        Some(Value::String(said)) => said.clone(),
        Some(other) if python::truthy(other) => python::repr(other),
        _ => String::new(),
    }
}

/// The shell command the name of a use spells out, where the use is given as nothing
/// else: so the rows of Codex come when an app has only what it showed
/// (`/usr/bin/bash -lc "..."`).
pub fn shell_label(activity: &Map<String, Value>) -> String {
    let name = said_of(activity.get("name"));
    let name = python::strip(&name);
    let of_a_kind = activity.get("kind").is_some_and(python::truthy);
    let commanded = !field(activity, &["command", "cmd"]).is_empty();
    if of_a_kind || commanded || !SHELL_LABEL.is_match(name) {
        return String::new();
    }
    name.to_string()
}

/// The texts among a list of values.
fn texts(value: Option<&Value>) -> Vec<&str> {
    let items = value.and_then(Value::as_array);
    items
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .collect()
}

/// A use of a tool, as it was read, told as one of the kinds there are templates for, or
/// not. `key`: the Host's own, under which the shape of a use nobody listed is signed.
pub fn classify(activity: &Map<String, Value>, key: &str) -> Value {
    let name = said_of(activity.get("name"));
    let name = python::strip(&name);
    let kind = said_of(activity.get("kind"));
    let kind = python::strip(&kind);
    let tool = name.to_lowercase();
    let said = format!("tool:{}", if name.is_empty() { kind } else { name });
    let said = python::first(&said, 120);
    let malformed = || abstain("malformed", "unknown", said, &[]);
    let summary = activity
        .get("summary")
        .and_then(Value::as_str)
        .unwrap_or_default();
    let command = match field(activity, &["command", "cmd"]) {
        "" if kind == "command" => summary,
        command => command,
    };
    let shells = ["bash", "shell", "exec_command", "local_shell"];
    if shells.contains(&tool.as_str()) || kind == "command" {
        return if command.is_empty() {
            malformed()
        } else {
            classify_shell(command, key)
        };
    }
    let label = shell_label(activity);
    if !label.is_empty() {
        return if label.chars().count() >= LABEL_CLIP {
            abstain("truncated", "compound", "shell", &[])
        } else {
            classify_shell(&label, key)
        };
    }
    let file_path = field(activity, &["file_path", "path"]);
    let of_a_file = |id: &str| {
        if file_path.is_empty() {
            malformed()
        } else {
            matched(id, &[("file", file_path)], said)
        }
    };
    match tool.as_str() {
        "read" => return of_a_file("read_file"),
        "edit" | "multiedit" | "notebookedit" => return of_a_file("edit_file"),
        "write" => return of_a_file("write_file"),
        "grep" => {
            let pattern = field(activity, &["pattern"]);
            if pattern.is_empty() {
                return malformed();
            }
            let named = [
                ("pattern", pattern),
                ("directory", field(activity, &["path"])),
            ];
            return matched("search_text", &named, said);
        }
        "glob" => {
            let named = [
                ("pattern", field(activity, &["pattern"])),
                ("directory", field(activity, &["path"])),
            ];
            return matched("find_files", &named, said);
        }
        "ls" => {
            let named = [("directory", field(activity, &["path"]))];
            return matched("list_directory", &named, said);
        }
        "websearch" => {
            let query = field(activity, &["query"]);
            return if query.is_empty() {
                malformed()
            } else {
                matched("web_search", &[("query", query)], said)
            };
        }
        _ => {}
    }
    if kind == "exploration" {
        return classify_exploration(&texts(activity.get("operations")));
    }
    if kind == "patch" {
        let operations = texts(activity.get("operations"));
        if let [operation] = operations[..]
            && let Some((label, path)) = operation.split_once(": ")
        {
            let fits = match label {
                "Edit" => Some(("edit_file", "file")),
                "Add" => Some(("write_file", "file")),
                "Delete" => Some(("delete_path", "path")),
                _ => None,
            };
            if let Some((id, named)) = fits {
                return matched(id, &[(named, path)], &format!("patch:{label}"));
            }
        }
        return abstain("multiple_targets", "edit", "patch", &[]);
    }
    if name.is_empty() && kind.is_empty() {
        return malformed();
    }
    // What the use says in texts, in itself and in what it was given, but for the file it
    // is about: the shape of a tool nobody listed.
    let mut shown: BTreeMap<&str, &Value> = BTreeMap::new();
    let own = activity.iter().filter(|(_, value)| value.is_string());
    shown.extend(own.map(|(key, value)| (key.as_str(), value)));
    let given = activity.get("input").and_then(Value::as_object);
    shown.extend(
        given
            .into_iter()
            .flatten()
            .map(|(key, value)| (key.as_str(), value)),
    );
    let pairs: Vec<Value> = shown
        .iter()
        .filter_map(|(key, value)| Some((key, value.as_str()?)))
        .filter(|(_, value)| *value != file_path)
        .map(|(key, value)| json!([key, value]))
        .collect();
    let signed = format!(
        "{said} #{}",
        identity(key, "tool", &json!([name, kind, pairs]))
    );
    let candidates: Vec<String> = if file_path.is_empty() {
        Vec::new()
    } else {
        vec![file_path.to_string()]
    };
    abstain("unknown_tool", "unknown", &signed, &candidates)
}

/// A row that stands for several looks. Only a single `Read: path` names what it reads.
fn classify_exploration(operations: &[&str]) -> Value {
    let mut once: Vec<&str> = Vec::new();
    for operation in operations {
        if !once.contains(operation) {
            once.push(operation);
        }
    }
    if let [operation] = once[..] {
        let (label, target) = operation.split_once(": ").unwrap_or((operation, ""));
        let begins = target.starts_with(['.', '~']);
        let a_file = target.contains('/') || begins || FILE_LIKE.is_match(target);
        if label == "Read"
            && !target.is_empty()
            && !target.contains(',')
            && !target.chars().any(python::blank)
            && a_file
        {
            return matched("read_file", &[("file", target)], "exploration:Read");
        }
    }
    let reason = if once.len() > 1 {
        "multiple_targets"
    } else {
        "exploration"
    };
    abstain(reason, "read", "exploration", &[])
}

// ---- parameters and sentences --------------------------------------------------------------

/// Everything a use shows in texts: where a parameter has to stand literally.
pub(super) fn evidence(activity: &Map<String, Value>) -> String {
    let mut shown: Vec<&str> = activity.values().filter_map(Value::as_str).collect();
    match activity.get("input") {
        Some(Value::Object(inputs)) => shown.extend(inputs.values().filter_map(Value::as_str)),
        Some(Value::String(input)) => shown.push(input),
        _ => {}
    }
    shown.extend(texts(activity.get("operations")));
    shown.join("\n")
}

/// Whether a value is what a parameter of its kind may be.
pub fn valid_parameter(kind: &str, value: &str) -> bool {
    let kinds = ["directory", "path", "pattern", "host", "name", "text"];
    if !kinds.contains(&kind) || value.is_empty() || value != python::strip(value) {
        return false;
    }
    if value.contains("[redacted]") {
        return false;
    }
    let long = value.chars().count();
    match kind {
        "directory" | "path" => {
            long <= 240
                && !value.starts_with('-')
                && !UNSAFE.is_match(value)
                && !value.contains("://")
        }
        "pattern" => long <= 120 && !CONTROL.is_match(value),
        "host" => HOST.is_match(value) && value.contains('.'),
        "name" => NAME.is_match(value),
        _ => long <= 160 && !CONTROL.is_match(value),
    }
}

/// The parameters of a template as they may be said: each of its kind, and each standing
/// literally in what the use shows. `None`: one of them is not.
pub fn validate(
    id: &str,
    parameters: &Value,
    activity: &Map<String, Value>,
) -> Option<Map<String, Value>> {
    let kinds = template(id)?["params"].as_object()?;
    let parameters = parameters.as_object()?;
    let shown = evidence(activity);
    for (key, value) in parameters {
        let kind = kinds.get(key)?.as_str()?;
        let value = value.as_str()?;
        if !valid_parameter(kind, value) || !shown.contains(value) {
            return None;
        }
    }
    Some(parameters.clone())
}

/// What can be said beside the parameters themselves: the last part of a path, and the
/// project a directory is.
fn derived(parameters: &Map<String, Value>) -> Map<String, Value> {
    let mut values = parameters.clone();
    for key in ["directory", "file", "path", "target"] {
        let Some(path) = parameters.get(key).and_then(Value::as_str) else {
            continue;
        };
        let name = last_part(path.trim_end_matches('/'));
        if name.is_empty() || name == ".." || name.starts_with('~') {
            continue;
        }
        let called = if key == "directory" {
            "directory_name"
        } else {
            "file_name"
        };
        if !values.contains_key(called) {
            values.insert(called.to_string(), text(name));
        }
        if key == "directory" && PROJECT.is_match(name) {
            values.insert("project".to_string(), text(name));
        }
    }
    values
}

/// A sentence with its places filled, where everything it names is there.
fn filled(variant: &str, values: &Map<String, Value>) -> Option<String> {
    let mut said = String::new();
    let mut rest = variant;
    while let Some(at) = rest.find('{') {
        said.push_str(&rest[..at]);
        let end = rest[at..].find('}')?;
        said.push_str(values.get(&rest[at + 1..at + end])?.as_str()?);
        rest = &rest[at + end + 1..];
    }
    said.push_str(rest);
    Some(said)
}

/// The sentence of a template at a level of detail: the first of its sentences for that
/// level of which everything it names is there. `None`: the level has none (the first
/// level is the use itself, untranslated), or none can be filled.
pub fn render(id: &str, parameters: &Map<String, Value>, level: u8) -> Option<String> {
    let variants = template(id)?["text"].get(level.to_string())?.as_array()?;
    let values = derived(parameters);
    variants
        .iter()
        .filter_map(Value::as_str)
        .filter_map(|variant| filled(variant, &values))
        .find(|said| said.chars().count() <= 240)
}

/// What is said of a use at a level of detail without asking anybody, and how the use was
/// told: the template that fits with its parameters, or why none does.
pub fn lookup(activity: &Map<String, Value>, level: u8, key: &str) -> (Option<String>, Value) {
    let route = classify(activity, key);
    let Some(id) = route["template_id"].as_str() else {
        return (None, route);
    };
    let Some(parameters) = validate(id, &route["parameters"], activity) else {
        let refused = json!({
            "reason": "invalid_parameters", "action": route["action"],
            "signature": route["signature"],
        });
        return (None, refused);
    };
    (render(id, &parameters, level), route)
}

