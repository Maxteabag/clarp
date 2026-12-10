//! Pure string normalization, repr formatting, and truthiness helpers for skill manifests.

use std::fmt::Write as _;
use std::sync::LazyLock;

use regex::Regex;
use serde_json::{Number, Value};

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

/// Whether a JSON value evaluates as falsy (null, false, 0.0, or empty string/array/object).
pub fn falsy(value: &Value) -> bool {
    match value {
        Value::Null => true,
        Value::Bool(on) => !on,
        Value::Number(number) => number.as_f64() == Some(0.0),
        Value::String(text) => text.is_empty(),
        Value::Array(items) => items.is_empty(),
        Value::Object(fields) => fields.is_empty(),
    }
}

fn float_repr(number: f64) -> String {
    if number.is_nan() {
        return "nan".to_string();
    }
    if number.is_infinite() {
        return if number > 0.0 { "inf" } else { "-inf" }.to_string();
    }
    let written = format!("{:e}", number.abs());
    let (mantissa, exponent) = written.split_once('e').unwrap_or((&written, "0"));
    let digits: String = mantissa.chars().filter(char::is_ascii_digit).collect();
    let exponent: i32 = exponent.parse().unwrap_or(0);
    let point = exponent + 1;
    let sign = if number.is_sign_negative() { "-" } else { "" };
    if number == 0.0 {
        return format!("{sign}0.0");
    }
    if -4 < point && point <= 16 {
        let zeros = |count: i32| "0".repeat(usize::try_from(count).unwrap_or(0));
        let before = usize::try_from(point).unwrap_or(0);
        let body = if point <= 0 {
            format!("0.{}{digits}", zeros(-point))
        } else if before >= digits.len() {
            format!("{digits}{}.0", "0".repeat(before - digits.len()))
        } else {
            let (whole, part) = digits.split_at(before);
            format!("{whole}.{part}")
        };
        return format!("{sign}{body}");
    }
    let (first, rest) = digits.split_at(1);
    let rest = if rest.is_empty() {
        String::new()
    } else {
        format!(".{rest}")
    };
    let to = point - 1;
    let mark = if to < 0 { '-' } else { '+' };
    format!("{sign}{first}{rest}e{mark}{:02}", to.unsigned_abs())
}

fn number_into(n: &Number, out: &mut String) {
    match n.as_f64() {
        Some(fraction) if n.is_f64() => out.push_str(&float_repr(fraction)),
        _ => {
            let _ = write!(out, "{n}");
        }
    }
}

fn printed(sign: char) -> bool {
    if sign.is_ascii() {
        return (' '..='~').contains(&sign);
    }
    let mut buffer = [0u8; 4];
    !UNPRINTED.is_match(sign.encode_utf8(&mut buffer))
}

fn text_into(text: &str, shown: &mut String) {
    let quote = if text.contains('\'') && !text.contains('"') {
        '"'
    } else {
        '\''
    };
    shown.reserve(text.len() + 2);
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
}

fn repr_into(value: &Value, out: &mut String) {
    match value {
        Value::Null => out.push_str("None"),
        Value::Bool(true) => out.push_str("True"),
        Value::Bool(false) => out.push_str("False"),
        Value::Number(written) => number_into(written, out),
        Value::String(written) => text_into(written, out),
        Value::Array(items) => {
            out.push('[');
            for (place, item) in items.iter().enumerate() {
                if place > 0 {
                    out.push_str(", ");
                }
                repr_into(item, out);
            }
            out.push(']');
        }
        Value::Object(fields) => {
            out.push('{');
            for (place, (key, value)) in fields.iter().enumerate() {
                if place > 0 {
                    out.push_str(", ");
                }
                text_into(key, out);
                out.push_str(": ");
                repr_into(value, out);
            }
            out.push('}');
        }
    }
}

/// Converts a JSON value to its string representation (strings verbatim, other values via repr).
pub fn py_str(value: &Value) -> String {
    match value {
        Value::String(text) => text.clone(),
        other => {
            let mut out = String::new();
            repr_into(other, &mut out);
            out
        }
    }
}
