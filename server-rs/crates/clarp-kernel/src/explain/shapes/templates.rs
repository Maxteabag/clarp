//! Non-shell activity shaping and parameterized template sentence rendering.

use super::*;

// ---- other tools ---------------------------------------------------------------------------

/// A use as Python shows it sorted by its fields (`repr(sorted(activity.items()))`): what
/// an exact part of a named tool is known by.
fn shown_sorted(activity: &Map<String, Value>) -> String {
    let mut fields: Vec<(&String, &Value)> = activity
        .iter()
        .filter(|(key, _)| *key != "scripts")
        .collect();
    fields.sort_by(|a, b| a.0.cmp(b.0));
    let fields: Vec<String> = fields
        .iter()
        .map(|(key, value)| format!("({}, {})", python::text(key), python::repr(value)))
        .collect();
    format!("[{}]", fields.join(", "))
}

fn tool_part(activity: &Map<String, Value>, key: &str) -> Part {
    let name = said_of(activity.get("name"));
    let tool_kind = said_of(activity.get("kind"));
    let called = if name.is_empty() { &tool_kind } else { &name };
    let program = format!("tool:{called}");
    let program = python::first(&program, 120);
    let whole = shown_sorted(activity);
    if name.is_empty() && tool_kind.is_empty() {
        return exact(activity.clone(), &whole, "malformed", "?", "?", key);
    }
    let opaque = || {
        exact(
            activity.clone(),
            &whole,
            "opaque_input",
            program,
            program,
            key,
        )
    };
    let inputs = activity.get("input").and_then(Value::as_object);
    let given = |under: &str| inputs.and_then(|inputs| inputs.get(under));
    let runs = ["code", "command", "cmd"]
        .iter()
        .any(|under| given(under).is_some_and(python::truthy));
    if activity.get("input").is_some_and(Value::is_string) || runs {
        return opaque();
    }
    let mut shaper = Shaper::default();
    shaper.literal(&name);
    shaper.literal(&tool_kind);
    let operations = activity.get("operations").and_then(Value::as_array);
    for operation in operations.into_iter().flatten().filter_map(Value::as_str) {
        let (label, target) = operation.split_once(": ").unwrap_or((operation, ""));
        if target.is_empty() || !WORD.is_match(&label.to_lowercase()) {
            return opaque();
        }
        shaper.literal(label);
        shaper.slot("path", target, "");
    }
    // What the use says of itself, and over it what it was given: by the fields' names.
    let mut fields: BTreeMap<&str, &str> = BTreeMap::new();
    for source in [Some(activity), inputs].into_iter().flatten() {
        for name in TOOL_FIELDS {
            if let Some(value) = source.get(*name).and_then(Value::as_str) {
                fields.insert(*name, value);
            }
        }
    }
    for (name, value) in fields {
        let free = ["title", "summary", "description", "query", "pattern"].contains(&name);
        shaper.literal(&format!("{name}="));
        match if free { Some("text") } else { kind(value) } {
            None => shaper.literal(value),
            Some(kind) => shaper.slot(kind, value, ""),
        }
    }
    let shape = identity(key, "tool-shape", &json!(shaper.shape));
    Part {
        activity: activity.clone(),
        signature: format!("tool:{called} #{shape}"),
        exact_key: format!("x:{program} #{}", identity(key, "exact", &text(&whole))),
        program: program.to_string(),
        slots: shaper.slots,
        exact: false,
        reason: String::new(),
        cwd: String::new(),
        legacy: Vec::new(),
    }
}

const SHELL_TOOLS: [&str; 4] = ["bash", "shell", "exec_command", "local_shell"];

pub(super) fn shell_command<'a>(activity: &'a Map<String, Value>, tool_kind: &str) -> &'a str {
    match field(activity, &["command", "cmd"]) {
        "" if tool_kind == "command" => activity
            .get("summary")
            .and_then(Value::as_str)
            .map(python::strip)
            .unwrap_or_default(),
        command => command,
    }
}

/// A shell tool's name or description alone says nothing about what it runs (R184).
pub fn lacks_command(activity: &Map<String, Value>) -> bool {
    let name = said_of(activity.get("name"));
    let name = python::strip(&name).to_lowercase();
    let kind = said_of(activity.get("kind"));
    let kind = python::strip(&kind);
    if (!SHELL_TOOLS.contains(&name.as_str()) && kind != "command")
        || !shell_label(activity).is_empty()
    {
        return false;
    }
    let command = shell_command(activity, kind).to_lowercase();
    command.is_empty() || SHELL_TOOLS.contains(&command.as_str()) || command == name
}

/// The parts of a use of a tool, as it was read. `key`: the Host's own, under which a
/// shape is signed.
pub fn split(activity: &Map<String, Value>, key: &str) -> Vec<Part> {
    if lacks_command(activity) {
        return Vec::new();
    }
    let name = said_of(activity.get("name"));
    let name = python::strip(&name).to_lowercase();
    let tool_kind = said_of(activity.get("kind"));
    let tool_kind = python::strip(&tool_kind);
    let command = shell_command(activity, tool_kind);
    if (SHELL_TOOLS.contains(&name.as_str()) || tool_kind == "command") && !command.is_empty() {
        return shell_parts(command, 0, key);
    }
    let label = shell_label(activity);
    if label.is_empty() {
        return vec![tool_part(activity, key)];
    }
    if label.chars().count() >= LABEL_CLIP {
        // A name that was cut off is not the whole command: it is only ever told as itself.
        let whole = first_program(&label);
        return vec![exact(
            activity.clone(),
            &label,
            "truncated",
            &whole,
            "?",
            key,
        )];
    }
    shell_parts(&label, 0, key)
}

/// A part bound to the scripts it was explained with. What a script holds is part of what
/// the call does, so a script that changed makes another signature; only a digest of what
/// was read of the scripts is kept in it.
pub fn with_scripts(mut part: Part, scripts: &[Value]) -> Part {
    if scripts.is_empty() {
        return part;
    }
    let excerpts: Vec<Value> = scripts
        .iter()
        .map(|script| {
            script
                .get("source_excerpt")
                .cloned()
                .unwrap_or_else(|| text(""))
        })
        .collect();
    let digest: String = Sha256::digest(python::repr(&Value::Array(excerpts)).as_bytes())
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect();
    let mark = format!("~{}", &digest[..12]);
    part.activity
        .insert("scripts".to_string(), Value::Array(scripts.to_vec()));
    part.signature.push_str(&mark);
    if part.exact {
        part.exact_key.clone_from(&part.signature);
    } else {
        part.exact_key.push_str(&mark);
    }
    for (old, new) in &mut part.legacy {
        old.push_str(&mark);
        new.push_str(&mark);
    }
    part
}

// ---- sentences with places for a call's values ---------------------------------------------

/// What a call has in its slots, and what follows from it: the last part of a path
/// (`path1_name`), the host of an address (`url1_host`).
pub fn slot_values(slots: &Map<String, Value>) -> Map<String, Value> {
    let mut values = slots.clone();
    for (name, value) in slots {
        let Some(value) = value.as_str() else {
            continue;
        };
        if name.starts_with("path") {
            let base = last_part(value.trim_end_matches('/'));
            if !base.is_empty() && base != value && base != ".." && base != "~" {
                values.insert(format!("{name}_name"), text(base));
            }
        } else if name.starts_with("url") {
            let host = host_of(value);
            if !host.is_empty() {
                values.insert(format!("{name}_host"), text(&host));
            }
        }
    }
    values
}

/// The places a sentence has for values, each once, in the order they stand.
pub fn placeholders(template: &str) -> Vec<&str> {
    let mut found: Vec<&str> = Vec::new();
    for place in PLACEHOLDER.captures_iter(template) {
        let name = place.get(1).map_or("", |name| name.as_str());
        if !found.contains(&name) {
            found.push(name);
        }
    }
    found
}

/// A sentence with its places filled with a call's values. `None`: a place has no value
/// in this call.
pub fn render(template: &str, slots: &Map<String, Value>) -> Option<String> {
    let values = slot_values(slots);
    let mut said = String::new();
    let mut from = 0;
    for place in PLACEHOLDER.captures_iter(template) {
        let (whole, name) = (place.get(0)?, place.get(1)?);
        said.push_str(&template[from..whole.start()]);
        said.push_str(values.get(name.as_str())?.as_str()?);
        from = whole.end();
    }
    said.push_str(&template[from..]);
    Some(said)
}

/// Whether a sentence with places may be said of other values than this call's: the
/// sentence itself, or why not. It has to come out as exactly what was said of this call,
/// and may repeat none of this call's values outside a place, nor a number where the call
/// has numbers: either would be wrong for the next call of the same shape.
pub fn parameterise<'a>(
    said: &str,
    template: Option<&'a str>,
    slots: &Map<String, Value>,
) -> Result<&'a str, &'static str> {
    let Some(template) = template.filter(|template| !python::strip(template).is_empty()) else {
        return Err("no_template");
    };
    let values = slot_values(slots);
    if placeholders(template)
        .iter()
        .any(|place| !values.contains_key(*place))
    {
        return Err("unknown_slot");
    }
    if render(template, slots).as_deref() != Some(said) {
        return Err("mismatch");
    }
    let bare = PLACEHOLDER.replace_all(template, "").to_lowercase();
    let repeated = |value: &str| value.chars().count() >= 2 && bare.contains(&value.to_lowercase());
    if values.values().filter_map(Value::as_str).any(repeated) {
        return Err("literal_value");
    }
    let counts = slots.keys().any(|name| name.starts_with("num"));
    if counts && (DIGIT.is_match(&bare) || NUMBER_WORDS.is_match(&bare)) {
        return Err("literal_number");
    }
    let fixed = PLACEHOLDER.replace_all(template, " ");
    if specific_literal(&fixed) {
        return Err("specific_literal");
    }
    Ok(template)
}

static FIXED_WORD: LazyLock<Regex> = LazyLock::new(|| pattern(r#"[^\s\x1c-\x1f,;:()\[\]{}"'`]+"#));
static DOTTED: LazyLock<Regex> = LazyLock::new(|| pattern(r"[A-Za-z0-9]\.[A-Za-z0-9]"));
static IDENTIFIER: LazyLock<Regex> =
    LazyLock::new(|| pattern(r"[A-Za-z0-9]+(?:[-_.][A-Za-z0-9]+)+|\d+"));

fn specific_literal(fixed: &str) -> bool {
    FIXED_WORD.find_iter(fixed).any(|word| {
        let word = word.as_str().trim_end_matches(['.', '!', '?']);
        word.contains('/')
            || word.starts_with('~')
            || DIGIT.is_match(word)
            || word.contains('_')
            || DOTTED.is_match(word)
            || word.matches('-').nth(1).is_some()
    })
}

/// An older reusable sentence can carry values that belong to another call.
pub(in crate::explain) fn foreign(template: &str, evidence: &str) -> bool {
    let fixed = PLACEHOLDER.replace_all(template, " ");
    let evidence = evidence.to_lowercase();
    let bytes = evidence.as_bytes();
    IDENTIFIER.find_iter(&fixed).any(|word| {
        let word = word.as_str();
        let specific =
            DIGIT.is_match(word) || word.matches('-').nth(1).is_some() || word.contains(['_', '.']);
        let word = word.to_lowercase();
        specific
            && !evidence.match_indices(word.as_str()).any(|(at, token)| {
                let before = at.checked_sub(1).and_then(|at| bytes.get(at));
                let after = bytes.get(at + token.len());
                !before.is_some_and(u8::is_ascii_alphanumeric)
                    && !after.is_some_and(u8::is_ascii_alphanumeric)
            })
    })
}

/// One sentence of a call from what was said of its parts, in their order.
pub fn join(said: &[&str]) -> String {
    let mut unique: Vec<&str> = Vec::new();
    for sentence in said.iter().map(|sentence| python::strip(sentence)) {
        if !sentence.is_empty() && unique.last() != Some(&sentence) {
            unique.push(sentence);
        }
    }
    let mut sentences: Vec<String> = Vec::new();
    for (place, sentence) in unique.iter().enumerate() {
        if place == 0 {
            sentences.push((*sentence).to_string());
            continue;
        }
        let mut signs = sentence.chars();
        let first = signs.next();
        // A sentence goes on in small letters, but a name or a word in capitals stays.
        let goes_on = signs.next().is_some_and(char::is_lowercase);
        let rest = sentence
            .get(first.map_or(0, char::len_utf8)..)
            .unwrap_or_default();
        match first.filter(|_| goes_on) {
            Some(first) => sentences.push(format!("Then {}{rest}", first.to_lowercase())),
            None => sentences.push(format!("Then {sentence}")),
        }
    }
    let mut joined = sentences.join(" ");
    while joined.chars().count() > 240 && sentences.len() > 1 {
        sentences.pop();
        let left = unique.len() - sentences.len();
        let steps = if left == 1 { "step" } else { "steps" };
        joined = format!("{} Then {left} more {steps}.", sentences.join(" "));
    }
    python::first(&joined, 240).to_string()
}

