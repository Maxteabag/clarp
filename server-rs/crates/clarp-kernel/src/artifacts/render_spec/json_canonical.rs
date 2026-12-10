use super::*;

/// and no client can hold (`request_texts.lone_surrogate`, the Python Host's R79).
pub fn holds_lone(value: &J) -> bool {
    let mut pending = vec![value];
    while let Some(item) = pending.pop() {
        match item {
            J::Text(Text::Lone(_)) => return true,
            J::Array(items) => pending.extend(items),
            J::Object(fields) => {
                for (key, value) in fields.iter() {
                    if matches!(key, Text::Lone(_)) {
                        return true;
                    }
                    pending.push(value);
                }
            }
            _ => {}
        }
    }
    false
}

/// A pointer one step further (`render_spec._path`): an index, a key the contract names, or
/// a key that passes the identifier rule. Any other key is never named: the pointer stays
/// where it was.
pub fn step(path: &str, key: &Text, ident: Option<&Ident>) -> String {
    let named = key.as_str().filter(|key| {
        STRUCTURAL_KEYS.contains(key) || ident.is_some_and(|ident| ident.matches(key))
    });
    match named {
        Some(key) => format!("{path}/{key}"),
        None => path.to_string(),
    }
}

/// A pointer one step further, to an index.
pub fn index(path: &str, at: usize) -> String {
    format!("{path}/{at}")
}

/// The keys of an object in the order of their UTF-16 units. A key that cannot be written in
/// UTF-16 is refused at the root (`render_spec._order`).
pub fn ordered(object: &Obj) -> Result<Vec<&Text>, Refusal> {
    sorted(object.keys())
}

/// Keys in the order of their UTF-16 units.
pub fn sorted<'a>(keys: impl Iterator<Item = &'a Text>) -> Result<Vec<&'a Text>, Refusal> {
    let mut keyed = Vec::new();
    for key in keys {
        let Some(units) = key.units() else {
            return Err(Refusal::new("invalid_json", ""));
        };
        keyed.push((units, key));
    }
    keyed.sort_by(|one, two| one.0.cmp(&two.0));
    Ok(keyed.into_iter().map(|(_, key)| key).collect())
}

/// The canonical bytes of a value (`render_spec.canonical`): refused, with the pointer that
/// starts at `path`, where a number is no whole number a client holds, a text holds half a
/// pair, an object has a key twice, or the value nests deeper than 64.
pub fn canonical(value: &J, path: &str, ident: Option<&Ident>) -> Result<String, Refusal> {
    let mut out = String::new();
    write(value, path, 0, ident, &mut out)?;
    Ok(out)
}

fn write(
    value: &J,
    path: &str,
    depth: usize,
    ident: Option<&Ident>,
    out: &mut String,
) -> Result<(), Refusal> {
    if depth > DEEPEST {
        return Err(Refusal::new("invalid_json", path));
    }
    match value {
        J::Null => out.push_str("null"),
        J::Bool(truth) => out.push_str(if *truth { "true" } else { "false" }),
        J::Int(number) => {
            if number.unsigned_abs() > MAX_INTEGER.unsigned_abs() {
                return Err(Refusal::new("number_form", path));
            }
            let _ = write!(out, "{number}");
        }
        J::Float(_) => return Err(Refusal::new("number_form", path)),
        J::Text(text) => match text.as_str() {
            Some(text) => quoted(text, out),
            None => return Err(Refusal::new("invalid_json", path)),
        },
        J::Array(items) => {
            out.push('[');
            for (at, item) in items.iter().enumerate() {
                if at > 0 {
                    out.push(',');
                }
                write(item, &index(path, at), depth + 1, ident, out)?;
            }
            out.push(']');
        }
        J::Object(fields) => {
            if fields.duplicate {
                return Err(Refusal::new("invalid_object", path));
            }
            out.push('{');
            for (at, key) in ordered(fields)?.into_iter().enumerate() {
                if at > 0 {
                    out.push(',');
                }
                // A key that is ordered is one Rust holds.
                quoted(key.as_str().unwrap_or_default(), out);
                out.push(':');
                if let Some(item) = fields.at(key) {
                    write(item, &step(path, key, ident), depth + 1, ident, out)?;
                }
            }
            out.push('}');
        }
    }
    Ok(())
}

/// A text between quotes as Python's `json.dumps(ensure_ascii=False)` writes it.
pub fn quoted(text: &str, out: &mut String) {
    out.push('"');
    for sign in text.chars() {
        match sign {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            '\u{8}' => out.push_str("\\b"),
            '\u{c}' => out.push_str("\\f"),
            sign if u32::from(sign) < 0x20 => {
                let _ = write!(out, "\\u{:04x}", u32::from(sign));
            }
            sign => out.push(sign),
        }
    }
    out.push('"');
}
