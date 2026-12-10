//! Pure text normalization, quoting, and integer helpers for schedule parsing.

use std::fmt::Write as _;
use std::sync::LazyLock;

use regex::Regex;
use serde_json::Value;

static UNPRINTED: LazyLock<Regex> = LazyLock::new(|| {
    #[allow(clippy::expect_used)]
    Regex::new(r"^[\p{C}\p{Z}]$").expect("static regex compiles")
});

/// Whether a character counts as whitespace (Unicode whitespace plus ASCII separators 0x1c..=0x1f).
pub fn blank(sign: char) -> bool {
    sign.is_whitespace() || ('\u{1c}'..='\u{1f}').contains(&sign)
}

/// Trims leading and trailing [`blank`] characters.
pub fn strip(text: &str) -> &str {
    text.trim_matches(blank)
}

/// Parses an unsigned ASCII decimal integer up to 4,300 digits, saturating into `i128`.
pub fn parse_ascii_digits(text: &str) -> Option<i128> {
    if text.is_empty() || text.len() > 4_300 || !text.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let mut value = 0_i128;
    for b in text.bytes() {
        value = value
            .saturating_mul(10)
            .saturating_add(i128::from(b - b'0'));
    }
    Some(value)
}

fn printed(sign: char) -> bool {
    if sign.is_ascii() {
        return (' '..='~').contains(&sign);
    }
    let mut buffer = [0u8; 4];
    !UNPRINTED.is_match(sign.encode_utf8(&mut buffer))
}

/// Formats a string in quoted repr form (single quotes, or double quotes if containing `'` and no `"`).
pub fn repr_text(text: &str) -> String {
    let quote = if text.contains('\'') && !text.contains('"') {
        '"'
    } else {
        '\''
    };
    let mut shown = String::with_capacity(text.len() + 2);
    shown.push(quote);
    for sign in text.chars() {
        match sign {
            '\\' => shown.push_str("\\\\"),
            '\t' => shown.push_str("\\t"),
            '\n' => shown.push_str("\\n"),
            '\r' => shown.push_str("\\r"),
            sign if sign == quote => {
                shown.push('\\');
                shown.push(sign);
            }
            sign if printed(sign) => shown.push(sign),
            sign => {
                let code = u32::from(sign);
                let _ = match code {
                    0..=0xff => write!(shown, "\\x{code:02x}"),
                    0x100..=0xffff => write!(shown, "\\u{code:04x}"),
                    _ => write!(shown, "\\U{code:08x}"),
                };
            }
        }
    }
    shown.push(quote);
    shown
}

/// Whether a JSON value evaluates as truthy (non-null, non-false, non-zero, non-empty).
pub fn truthy(value: &Value) -> bool {
    match value {
        Value::Null => false,
        Value::Bool(yes) => *yes,
        Value::Number(number) => number.as_f64().is_some_and(|number| number != 0.0),
        Value::String(text) => !text.is_empty(),
        Value::Array(list) => !list.is_empty(),
        Value::Object(fields) => !fields.is_empty(),
    }
}

/// Extracts a trimmed string from a JSON object field (accepting string or number values).
pub fn field_text(said: &Value, key: &str) -> String {
    let raw = match &said[key] {
        Value::String(text) => text.clone(),
        Value::Number(number) => number.to_string(),
        _ => String::new(),
    };
    strip(&raw).to_string()
}
