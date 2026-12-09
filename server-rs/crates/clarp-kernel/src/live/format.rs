use clarp_speech::listen::{is_space, strip};
use serde_json::{Value, json};

use super::{
    DIFF_LINES, Fields, LINE_SIGNS, OUTPUT_TAIL_LINES, PREVIEW_FIELDS, TITLE_SIGNS, truthy,
};
use crate::{difflib, python};

/// A one-line headline of what the model thinks: a first line in bold or a heading, else
/// the first sentence. Eighty signs at most.
pub fn reasoning_title(text: &str) -> Option<String> {
    let text = strip(text);
    let first = python::first_line(text)?;
    let title = match bold_title(first).or_else(|| heading_title(first)) {
        Some(title) => strip(title),
        None => strip(first_sentence(first)),
    };
    let cut = python::first(title, TITLE_SIGNS).trim_end_matches(is_space);
    (!cut.is_empty()).then(|| cut.to_string())
}

/// `^\s*\*\*(.+?)\*\*`: what stands between the first two pairs of stars of a line that
/// begins with one.
fn bold_title(line: &str) -> Option<&str> {
    let rest = line.trim_start_matches(is_space).strip_prefix("**")?;
    // At least one sign, which is not a line feed, and as few as there can be.
    let mut signs = rest.char_indices();
    let (_, first) = signs.next()?;
    if first == '\n' {
        return None;
    }
    for (at, sign) in signs {
        if rest[at..].starts_with("**") {
            return Some(&rest[..at]);
        }
        if sign == '\n' {
            return None;
        }
    }
    None
}

/// `^\s*#+\s*(.+)$`: what follows the hashes of a heading. A pattern gives back what it took
/// when it must: a line of hashes alone has its last hash for a title, and hashes with only
/// space after them the last of that space.
fn heading_title(line: &str) -> Option<&str> {
    let line = line.trim_start_matches(is_space);
    let after = line.trim_start_matches('#');
    let hashes = line.len() - after.len();
    if hashes == 0 {
        return None;
    }
    let title = after.trim_start_matches(is_space);
    if !title.is_empty() {
        return Some(title);
    }
    match after.char_indices().next_back() {
        Some((at, _)) => Some(&after[at..]),
        None if hashes >= 2 => Some(&line[hashes - 1..]),
        None => None,
    }
}

/// A line up to the first space that follows the end of a sentence.
fn first_sentence(line: &str) -> &str {
    let mut before = None;
    for (at, sign) in line.char_indices() {
        if is_space(sign) && matches!(before, Some('.' | '!' | '?')) {
            return &line[..at];
        }
        before = Some(sign);
    }
    line
}

/// The short fields of what a tool was given: texts, numbers and yes-or-no, eight at most,
/// none longer than four hundred signs.
pub fn preview(input: &Value) -> Fields {
    let mut shown = Fields::new();
    for (key, value) in input.as_object().into_iter().flatten() {
        let short = match value {
            Value::String(text) => text.chars().count() <= LINE_SIGNS,
            Value::Bool(_) | Value::Number(_) => true,
            _ => false,
        };
        if short {
            shown.insert(key.clone(), value.clone());
        }
        if shown.len() >= PREVIEW_FIELDS {
            break;
        }
    }
    shown
}

/// The last lines of what a tool returned, and how many lines there were in all. What a
/// tool returns is a text, or parts of which each has one.
pub fn output_tail(content: &Value) -> (Vec<String>, i64) {
    let joined;
    let text = match content {
        Value::String(text) => text.as_str(),
        Value::Array(parts) => {
            let texts: Vec<String> = parts
                .iter()
                .map(|part| match part {
                    Value::Object(part) => match part.get("text") {
                        Some(Value::String(text)) => text.clone(),
                        Some(other) if truthy(other) => python::repr(other),
                        _ => String::new(),
                    },
                    Value::String(part) => part.clone(),
                    other => python::repr(other),
                })
                .collect();
            if texts.is_empty() {
                return (Vec::new(), 0);
            }
            joined = texts.join("\n");
            joined.as_str()
        }
        other if truthy(other) => {
            joined = python::repr(other);
            joined.as_str()
        }
        _ => "",
    };
    let lines = python::splitlines(text);
    let total = i64::try_from(lines.len()).unwrap_or(i64::MAX);
    let from = lines.len().saturating_sub(OUTPUT_TAIL_LINES);
    let tail = lines[from..]
        .iter()
        .map(|line| python::first(line, LINE_SIGNS).to_string())
        .collect();
    (tail, total)
}

/// The lines an edit adds and removes, counted, with the first of them to show: for a tool
/// that edits or writes a file, or that was given a diff. `None` for any other.
pub fn diff_stats(name: &str, input: &Value) -> Option<Value> {
    let nothing = Fields::new();
    let input = input.as_object().unwrap_or(&nothing);
    let given = |key: &str| input.get(key).filter(|value| truthy(value));
    // A text that is there, an empty one for what is not, and no diff at all for what is
    // there and is no text: the Python Host breaks on that and shows none.
    let text_at = |fields: &'_ Fields, key: &str| -> Option<String> {
        match fields.get(key).filter(|value| truthy(value)) {
            None => Some(String::new()),
            Some(Value::String(text)) => Some(text.clone()),
            Some(_) => None,
        }
    };
    let key = name.to_lowercase();
    let path = match given("file_path")
        .or_else(|| given("filePath"))
        .or_else(|| given("path"))
    {
        Some(Value::String(path)) => path.clone(),
        Some(other) => python::repr(other),
        None => String::new(),
    };
    let (mut added, mut removed) = (0, 0);
    let mut body: Vec<String> = Vec::new();
    let patch = given("diff").or_else(|| given("patch"));
    if matches!(key.as_str(), "edit" | "str_replace") {
        let old = text_at(input, "old_string")?;
        let new = text_at(input, "new_string")?;
        (added, removed, body) = count_diff(&old, &new, DIFF_LINES);
    } else if key == "multiedit" {
        for edit in input
            .get("edits")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
        {
            let Some(edit) = edit.as_object() else {
                continue;
            };
            let old = text_at(edit, "old_string")?;
            let new = text_at(edit, "new_string")?;
            let remaining = DIFF_LINES.saturating_sub(body.len());
            let (more, fewer, lines) = count_diff(&old, &new, remaining);
            added += more;
            removed += fewer;
            body.extend(lines);
        }
    } else if let (true, Some(Value::String(content))) = (
        matches!(key.as_str(), "write" | "create" | "write_file"),
        input.get("content"),
    ) {
        let lines = python::splitlines(content);
        added = lines.len();
        body = lines
            .iter()
            .take(DIFF_LINES)
            .map(|line| format!("+{line}"))
            .collect();
    } else if let Some(Value::String(patch)) = patch {
        let lines = python::splitlines(patch);
        added = lines.iter().filter(|line| marks(line, '+')).count();
        removed = lines.iter().filter(|line| marks(line, '-')).count();
        body = lines
            .iter()
            .filter(|line| !names_a_file(line))
            .take(DIFF_LINES)
            .map(|line| (*line).to_string())
            .collect();
    } else {
        return None;
    }
    let shown: Vec<&str> = body
        .iter()
        .take(DIFF_LINES)
        .map(|line| python::first(line, LINE_SIGNS))
        .collect();
    let files = if path.is_empty() {
        json!([])
    } else {
        json!([{"path": path, "added": added, "removed": removed}])
    };
    Some(json!({"added": added, "removed": removed, "files": files, "preview": shown.join("\n")}))
}

/// Whether a line of a diff adds (`+`) or removes (`-`) a line: it begins with the sign, and
/// not with three of them, which is how a diff names a file.
fn marks(line: &str, sign: char) -> bool {
    let mut chars = line.chars();
    chars.next() == Some(sign) && !(chars.next() == Some(sign) && chars.next() == Some(sign))
}

fn names_a_file(line: &str) -> bool {
    line.starts_with("---") || line.starts_with("+++")
}

/// How many lines the change from one text to another adds and removes, and up to `preview_limit`
/// lines of its diff without the two that name files.
fn count_diff(old: &str, new: &str, preview_limit: usize) -> (usize, usize, Vec<String>) {
    let lines = difflib::unified(&python::splitlines(old), &python::splitlines(new), 1);
    let added = lines.iter().filter(|line| marks(line, '+')).count();
    let removed = lines.iter().filter(|line| marks(line, '-')).count();
    let body = if preview_limit == 0 {
        Vec::new()
    } else {
        lines
            .into_iter()
            .filter(|line| !names_a_file(line))
            .take(preview_limit)
            .collect()
    };
    (added, removed, body)
}
