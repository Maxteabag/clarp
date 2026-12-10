use super::*;


pub(super) fn pattern(source: &str) -> Regex {
    // The patterns are written here, not read from anywhere: one that does not compile is a
    // mistake in this file, which the tests of this module would not get past.
    #[allow(clippy::expect_used)]
    Regex::new(source).expect("a pattern of this module compiles")
}

/// A number that is one, and no yes or no.
pub(super) fn number(value: &Value) -> Option<f64> {
    value.as_f64().filter(|_| value.is_number())
}

/// A whole number above nothing, as a moment in milliseconds is kept (`_int_ms`).
pub(super) fn int_ms(value: &Value) -> Option<i64> {
    value.as_i64().filter(|at| *at > 0 && !value.is_f64())
}

/// A used part of the whole, 0 to 1, to four places; nothing for a number that is none, is
/// below nothing or far above the whole (`_ratio`). A missing number is never 0.
pub(super) fn ratio(value: &Value) -> Option<f64> {
    let said = number(value).filter(|said| said.is_finite() && (0.0..=1.5).contains(said))?;
    format!("{:.4}", said.min(1.0)).parse().ok()
}

/// Seconds since 1970 as milliseconds (`_epoch_ms`).
pub(super) fn epoch_ms(seconds: &Value) -> Option<i64> {
    let said = number(seconds).filter(|said| said.is_finite() && *said > 0.0)?;
    Some((said * 1000.0).round_ties_even() as i64)
}

/// A text as Python's `str()` writes a value: what an identity is made of.
pub(super) fn written(value: &Value) -> String {
    match value {
        Value::Null => String::new(),
        Value::String(text) => text.clone(),
        other => crate::python::repr(other),
    }
}

/// HMAC-SHA-256 (RFC 2104) of a message under a key.
pub fn keyed(key: &[u8], message: &[u8]) -> [u8; 32] {
    let mut block = [0u8; 64];
    if key.len() > block.len() {
        block[..32].copy_from_slice(&Sha256::digest(key));
    } else {
        block[..key.len()].copy_from_slice(key);
    }
    let pad = |with: u8| block.map(|byte| byte ^ with);
    let inner = Sha256::new()
        .chain_update(pad(0x36))
        .chain_update(message)
        .finalize();
    let outer = Sha256::new().chain_update(pad(0x5c)).chain_update(inner);
    outer.finalize().into()
}

/// What may be shown for an alias: itself where it is plainly safe, else a redaction
/// (`display_alias`).
pub fn display_alias(alias: &Value) -> String {
    let text = match alias {
        Value::Null => String::new(),
        other if !crate::python::truthy(other) => String::new(),
        other => written(other),
    };
    let text = crate::python::strip(&text);
    if EMAIL.is_match(text) {
        let (local, domain) = text.split_once('@').unwrap_or((text, ""));
        let first = |part: &str| part.chars().take(1).collect::<String>();
        return format!("{}…@{}…", first(local), first(domain));
    }
    let unsafe_marker = ["://", "/", "\\", "~"]
        .iter()
        .any(|mark| text.contains(mark));
    let plain = !text.is_empty()
        && text.chars().count() <= MAX_ALIAS
        && !TOKENISH.is_match(text)
        && !text.contains('@')
        && !unsafe_marker
        && SAFE_ALIAS.is_match(text);
    if plain {
        text.to_string()
    } else {
        "account".to_string()
    }
}

/// A kept alias, looked at once more at the door: this file's own redaction, with its
/// number where two redactions were the same (`_served_alias`).
pub(super) fn served_alias(value: &Value) -> Option<String> {
    if value.is_null() {
        return None;
    }
    let text = written(value);
    Some(match NUMBERED.captures(&text) {
        Some(found) => format!("{} ({})", display_alias(&json!(&found[1])), &found[2]),
        None => display_alias(&json!(text)),
    })
}

pub(super) fn plan(value: &Value) -> Option<&'static str> {
    let said = crate::python::strip(value.as_str()?).to_lowercase();
    PLANS
        .iter()
        .find(|(name, _)| *name == said)
        .map(|(_, shown)| *shown)
}

pub(super) fn plan_label(value: &Value) -> Option<String> {
    let said = crate::python::strip(value.as_str()?);
    PLAN_LABEL
        .is_match(said)
        .then(|| said.chars().take(MAX_LABEL).collect())
}

pub(crate) fn family(model: &Value) -> Option<&'static str> {
    let text = if crate::python::truthy(model) {
        written(model).to_lowercase()
    } else {
        String::new()
    };
    MODEL_FAMILIES
        .into_iter()
        .find(|family| text.contains(family))
}

/// A family's name with its first letter large, as `str.capitalize` writes it.
pub(super) fn capitalized(family: &str) -> String {
    let mut letters = family.chars();
    match letters.next() {
        Some(first) => first
            .to_uppercase()
            .chain(letters.flat_map(char::to_lowercase))
            .collect(),
        None => String::new(),
    }
}

pub(super) fn window(kind: &str, label: &str, used: &Value, reset_ms: Option<i64>, observed_at: i64) -> Value {
    json!({
        "kind": kind, "label": label, "used": ratio(used), "resets_at": reset_ms,
        "observed_at": observed_at, "source": "hotseat-cli",
    })
}

/// How a sample ranks among those of its kind: the one that binds most first (the highest
/// used), one without a number last, the tool's own before any other source, then by label.
pub(super) fn rank(window: &Value) -> (bool, f64, usize, String) {
    let used = window["used"].as_f64();
    let source = match window["source"].as_str() {
        Some("hotseat-cli") => 0,
        Some("usage-worker") => 1,
        _ => 2,
    };
    (
        used.is_none(),
        -used.unwrap_or(0.0),
        source,
        written(&window["label"]),
    )
}

/// One window of a kind: the sample that binds most. Says whether any was dropped.
pub(super) fn unique(windows: Vec<Value>) -> (Vec<Value>, bool) {
    let count = windows.len();
    let mut best: Vec<Value> = Vec::new();
    for sample in windows {
        let held = best.iter_mut().find(|held| held["kind"] == sample["kind"]);
        match held {
            None => best.push(sample),
            Some(held) => {
                let (new, old) = (rank(&sample), rank(held));
                if new.partial_cmp(&old) == Some(std::cmp::Ordering::Less) {
                    *held = sample;
                }
            }
        }
    }
    let dropped = best.len() < count;
    (best, dropped)
}

pub(super) fn numbers(windows: &[Value]) -> bool {
    windows.iter().any(|window| !window["used"].is_null())
}

/// That a login no longer holds is said by a typed field, never by a text.
pub(super) fn typed_auth(row: &Value) -> bool {
    row["error_code"] == "auth_error"
}

