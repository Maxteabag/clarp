//! Text as the Python Host writes it, where its exact form is part of what an agent reads.

use std::fmt::Write as _;
use std::sync::LazyLock;

use regex::Regex;
use serde_json::{Number, Value};

mod folds;

/// A text with its case folded as Python folds it (`str.casefold()`), by that interpreter's
/// own table: what two names are compared by where their case is not to matter. It is not
/// Rust's lower-casing: a sign with no single small form becomes more than one (`ß` is
/// `ss`), and a sign has the same folding wherever it stands in a word.
pub fn casefold(text: &str) -> String {
    let mut folded = String::with_capacity(text.len());
    for sign in text.chars() {
        match folds::FOLDS.binary_search_by_key(&u32::from(sign), |(from, _)| *from) {
            Ok(at) => folded.push_str(folds::FOLDS[at].1),
            Err(_) => folded.push(sign),
        }
    }
    folded
}

/// Writes a JSON string literal into `out`, escaping only what JSON requires and keeping
/// non-ASCII UTF-8 characters verbatim (matching `serde_json::to_string`).
fn json_str_into(text: &str, out: &mut String) {
    out.push('"');
    let mut start = 0;
    for (i, b) in text.bytes().enumerate() {
        let esc = match b {
            b'"' => "\\\"",
            b'\\' => "\\\\",
            0x08 => "\\b",
            0x0c => "\\f",
            b'\n' => "\\n",
            b'\r' => "\\r",
            b'\t' => "\\t",
            0x00..=0x1f => {
                out.push_str(&text[start..i]);
                let _ = write!(out, "\\u{b:04x}");
                start = i + 1;
                continue;
            }
            _ => continue,
        };
        out.push_str(&text[start..i]);
        out.push_str(esc);
        start = i + 1;
    }
    out.push_str(&text[start..]);
    out.push('"');
}

fn number_into(n: &Number, out: &mut String) {
    match n.as_f64() {
        Some(fraction) if n.is_f64() => out.push_str(&float(fraction)),
        _ => {
            let _ = write!(out, "{n}");
        }
    }
}

fn dumps_into(value: &Value, out: &mut String) {
    match value {
        Value::Null => out.push_str("null"),
        Value::Bool(truth) => out.push_str(if *truth { "true" } else { "false" }),
        Value::Number(written) => {
            let _ = write!(out, "{written}");
        }
        Value::String(written) => json_str_into(written, out),
        Value::Array(items) => {
            out.push('[');
            for (place, item) in items.iter().enumerate() {
                if place > 0 {
                    out.push_str(", ");
                }
                dumps_into(item, out);
            }
            out.push(']');
        }
        Value::Object(fields) => {
            out.push('{');
            for (place, (key, value)) in fields.iter().enumerate() {
                if place > 0 {
                    out.push_str(", ");
                }
                json_str_into(key, out);
                out.push_str(": ");
                dumps_into(value, out);
            }
            out.push('}');
        }
    }
}

/// A value as Python's `json.dumps` writes it: a space after every comma and colon, and
/// letters of every alphabet as themselves.
pub fn dumps(value: &Value) -> String {
    let mut out = String::new();
    dumps_into(value, &mut out);
    out
}

/// A value as Python's `json.dumps` writes it by default: a space after every comma and
/// colon, and nothing but ASCII (every other sign as its number).
pub fn dumps_ascii(value: &Value) -> String {
    let mut out = String::new();
    ascii_into_fmt(value, false, ", ", ": ", &mut out);
    out
}

fn compact_into(value: &Value, sorted: bool, out: &mut String) {
    match value {
        Value::Null => out.push_str("null"),
        Value::Bool(truth) => out.push_str(if *truth { "true" } else { "false" }),
        Value::Number(written) => number_into(written, out),
        Value::String(written) => json_str_into(written, out),
        Value::Array(items) => {
            out.push('[');
            for (place, item) in items.iter().enumerate() {
                if place > 0 {
                    out.push(',');
                }
                compact_into(item, sorted, out);
            }
            out.push(']');
        }
        Value::Object(fields) => {
            out.push('{');
            if sorted {
                let mut pairs: Vec<(&String, &Value)> = fields.iter().collect();
                pairs.sort_by(|a, b| a.0.cmp(b.0));
                for (place, (key, value)) in pairs.into_iter().enumerate() {
                    if place > 0 {
                        out.push(',');
                    }
                    json_str_into(key, out);
                    out.push(':');
                    compact_into(value, true, out);
                }
            } else {
                for (place, (key, value)) in fields.iter().enumerate() {
                    if place > 0 {
                        out.push(',');
                    }
                    json_str_into(key, out);
                    out.push(':');
                    compact_into(value, false, out);
                }
            }
            out.push('}');
        }
    }
}

/// A value in the one form two writers agree on: its fields in the order of their names,
/// nothing between them, a fraction as Python writes one. What a digest of a value is
/// taken of (`json.dumps(value, sort_keys=True, ensure_ascii=False, separators=(',', ':'))`).
pub fn canonical(value: &Value) -> String {
    let mut out = String::new();
    compact_into(value, true, &mut out);
    out
}

/// A value as Python's `json.dumps(value, ensure_ascii=False, separators=(',', ':'))` writes
/// it: its fields in the order they were put in, nothing between them, letters of every
/// alphabet as themselves, a fraction as Python writes one.
pub fn compact(value: &Value) -> String {
    let mut out = String::new();
    compact_into(value, false, &mut out);
    out
}

/// A fraction as Python writes one (`repr(float)`): the fewest digits that are this number
/// and no other, written out between a ten-thousandth and ten thousand million million, and
/// with an exponent of at least two digits and its sign outside of that.
pub fn float(number: f64) -> String {
    if number.is_nan() {
        return "nan".to_string();
    }
    if number.is_infinite() {
        return if number > 0.0 { "inf" } else { "-inf" }.to_string();
    }
    // The fewest digits, as `d.ddde<exponent>`.
    let written = format!("{:e}", number.abs());
    let (mantissa, exponent) = written.split_once('e').unwrap_or((&written, "0"));
    let digits: String = mantissa.chars().filter(char::is_ascii_digit).collect();
    let exponent: i32 = exponent.parse().unwrap_or(0);
    // Where the point is, counted from before the first digit.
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

/// A number as Python writes one: a whole number as it is, a fraction as [`float`] does.
pub fn number(number: &Number) -> String {
    match number.as_f64() {
        Some(fraction) if number.is_f64() => float(fraction),
        _ => number.to_string(),
    }
}

// What Python does not print as itself (`str.isprintable`): the signs Unicode calls Other or
// Separator, the space excepted.
static UNPRINTED: LazyLock<Regex> = LazyLock::new(|| {
    // Written here, not read from anywhere: one that does not compile is a mistake in this
    // file, which the tests of this module would not get past.
    #[allow(clippy::expect_used)]
    Regex::new(r"^[\p{C}\p{Z}]$").expect("a pattern of this module compiles")
});

pub(crate) fn printed(sign: char) -> bool {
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

/// A text as Python shows one (`repr(str)`): between single quotes, or double ones when it
/// has a single quote and no double one; a sign that is not printed as its number.
pub fn text(text: &str) -> String {
    let mut shown = String::new();
    text_into(text, &mut shown);
    shown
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

/// A value as Python shows one (`repr` of what `json.loads` made of it): how a sentence of
/// the Python Host names a value.
pub fn repr(value: &Value) -> String {
    let mut out = String::new();
    repr_into(value, &mut out);
    out
}

/// A text between the quotes of JSON as Python writes it by default: nothing but the signs
/// of ASCII that are printed, every other sign as its number, two numbers for a sign beyond
/// the first sixty-five thousand.
fn ascii_text(text: &str, out: &mut String) {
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
            ' '..='~' => out.push(sign),
            sign => {
                let mut units = [0u16; 2];
                for unit in sign.encode_utf16(&mut units) {
                    let _ = write!(out, "\\u{unit:04x}");
                }
            }
        }
    }
    out.push('"');
}

fn ascii_into_fmt(value: &Value, sorted: bool, item_sep: &str, kv_sep: &str, out: &mut String) {
    match value {
        Value::Null => out.push_str("null"),
        Value::Bool(truth) => out.push_str(if *truth { "true" } else { "false" }),
        Value::Number(written) => number_into(written, out),
        Value::String(written) => ascii_text(written, out),
        Value::Array(items) => {
            out.push('[');
            for (place, item) in items.iter().enumerate() {
                if place > 0 {
                    out.push_str(item_sep);
                }
                ascii_into_fmt(item, sorted, item_sep, kv_sep, out);
            }
            out.push(']');
        }
        Value::Object(fields) => {
            out.push('{');
            if sorted {
                let mut pairs: Vec<(&String, &Value)> = fields.iter().collect();
                pairs.sort_by(|a, b| a.0.cmp(b.0));
                for (place, (key, value)) in pairs.into_iter().enumerate() {
                    if place > 0 {
                        out.push_str(item_sep);
                    }
                    ascii_text(key, out);
                    out.push_str(kv_sep);
                    ascii_into_fmt(value, true, item_sep, kv_sep, out);
                }
            } else {
                for (place, (key, value)) in fields.iter().enumerate() {
                    if place > 0 {
                        out.push_str(item_sep);
                    }
                    ascii_text(key, out);
                    out.push_str(kv_sep);
                    ascii_into_fmt(value, false, item_sep, kv_sep, out);
                }
            }
            out.push('}');
        }
    }
}

/// A value as Python's `json.dumps(value, sort_keys=True, separators=(',', ':'))` writes it:
/// its fields in the order of their names, nothing between them, in ASCII. The form in which
/// answers are kept, weighed and shown to their agent.
pub fn sorted_ascii(value: &Value) -> String {
    let mut out = String::new();
    ascii_into_fmt(value, true, ",", ":", &mut out);
    out
}

/// A value as Python's `json.dumps(value, separators=(',', ':'))` writes it: its fields in
/// the order they were put in, nothing between them, in ASCII.
pub fn compact_ascii(value: &Value) -> String {
    let mut out = String::new();
    ascii_into_fmt(value, false, ",", ":", &mut out);
    out
}

/// All Unicode decimal digit blocks consist of ten consecutive code points.
pub(crate) fn decimal_digit(sign: char) -> Option<u32> {
    if sign.is_ascii() {
        return sign.to_digit(10);
    }
    #[allow(clippy::expect_used)]
    static ZEROES: LazyLock<Vec<u32>> = LazyLock::new(|| {
        serde_json::from_str(include_str!("python/decimal-zeroes.json"))
            .expect("reference Unicode decimal digit blocks")
    });
    let n = u32::from(sign);
    let at = ZEROES.partition_point(|&zero| zero <= n).checked_sub(1)?;
    let digit = n - ZEROES[at];
    (digit < 10).then_some(digit)
}

/// Python's decimal int(text), saturated to the range of the kernel's i128.
/// Only decimal digits count toward the interpreter's 4,300-digit input limit.
pub fn int(text: &str) -> Option<i128> {
    let text = text.trim();
    let (negative, digits) = match text.strip_prefix('-') {
        Some(rest) => (true, rest),
        None => (false, text.strip_prefix('+').unwrap_or(text)),
    };
    let mut value = 0_i128;
    let mut count = 0;
    let mut after_digit = false;
    for sign in digits.chars() {
        if sign == '_' && after_digit {
            after_digit = false;
            continue;
        }
        let digit = i128::from(decimal_digit(sign)?);
        count += 1;
        if count > 4300 {
            return None;
        }
        value = value
            .saturating_mul(10)
            .saturating_add(if negative { -digit } else { digit });
        after_digit = true;
    }
    after_digit.then_some(value)
}

fn is_line_break(sign: char) -> bool {
    matches!(
        sign,
        '\n' | '\r'
            | '\u{b}'
            | '\u{c}'
            | '\u{1c}'
            | '\u{1d}'
            | '\u{1e}'
            | '\u{85}'
            | '\u{2028}'
            | '\u{2029}'
    )
}

/// The first line of `text` without its line ending, matching `splitlines(text).first().copied()`
/// without allocating a vector for the remaining lines.
pub fn first_line(text: &str) -> Option<&str> {
    if text.is_empty() {
        return None;
    }
    for (at, sign) in text.char_indices() {
        if is_line_break(sign) {
            return Some(&text[..at]);
        }
    }
    Some(text)
}

/// The lines of a text without their ends, as Python's `str.splitlines()` gives them: a line
/// ends at a line feed, a carriage return (with the line feed after it, when there is one), and
/// at the rarer signs Python counts as line ends too. A text that ends with a line end has no
/// empty line after it.
pub fn splitlines(text: &str) -> Vec<&str> {
    let mut lines = Vec::new();
    let mut start = 0;
    let mut signs = text.char_indices().peekable();
    while let Some((at, sign)) = signs.next() {
        if !is_line_break(sign) {
            continue;
        }
        lines.push(&text[start..at]);
        start = at + sign.len_utf8();
        if sign == '\r' && signs.peek().is_some_and(|(_, next)| *next == '\n') {
            signs.next();
            start += 1;
        }
    }
    if start < text.len() {
        lines.push(&text[start..]);
    }
    lines
}

/// The bytes a text of base64 stands for, as Python's `base64.b64decode(text, validate=True)`
/// reads it: the standard alphabet and nothing else, in fours, padded with `=` at the end
/// alone. `None`: Python says it is no base64.
pub fn b64decode(text: &str) -> Option<Vec<u8>> {
    let signs = text.as_bytes();
    if !signs.len().is_multiple_of(4) {
        return None;
    }
    let padded = signs.iter().rev().take_while(|sign| **sign == b'=').count();
    if padded > 2 {
        return None;
    }
    let value = |sign: u8| -> Option<u32> {
        Some(u32::from(match sign {
            b'A'..=b'Z' => sign - b'A',
            b'a'..=b'z' => sign - b'a' + 26,
            b'0'..=b'9' => sign - b'0' + 52,
            b'+' => 62,
            b'/' => 63,
            _ => return None,
        }))
    };
    let mut bytes = Vec::with_capacity(signs.len() / 4 * 3);
    let last = signs.len() / 4;
    for (place, four) in signs.chunks(4).enumerate() {
        let mut bits = 0u32;
        // Only the last four signs may end in padding.
        let filled = if place + 1 == last { 4 - padded } else { 4 };
        for (at, sign) in four.iter().enumerate() {
            bits = (bits << 6) | if at < filled { value(*sign)? } else { 0 };
        }
        let whole = [(bits >> 16) as u8, (bits >> 8) as u8, bits as u8];
        bytes.extend_from_slice(&whole[..filled - 1]);
    }
    Some(bytes)
}

/// Bytes as a text of base64, as Python's `base64.b64encode(bytes)` writes them: the
/// standard alphabet, in fours, padded with `=`. What [`b64decode`] reads back.
pub fn b64encode(bytes: &[u8]) -> String {
    const SIGNS: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(bytes.len().div_ceil(3) * 4);
    for three in bytes.chunks(3) {
        let at = |index: usize| u32::from(three.get(index).copied().unwrap_or(0));
        let bits = (at(0) << 16) | (at(1) << 8) | at(2);
        for place in 0..4 {
            if place <= three.len() {
                let six = (bits >> (18 - 6 * place)) & 0x3f;
                out.push(char::from(SIGNS[six as usize]));
            } else {
                out.push('=');
            }
        }
    }
    out
}

/// Whether Python takes a value for something (`bool(value)`, `if value`): not nothing,
/// not false, not zero and not empty.
pub fn truthy(value: &Value) -> bool {
    match value {
        Value::Null => false,
        Value::Bool(yes) => *yes,
        Value::Number(number) => number.as_f64() != Some(0.0),
        Value::String(text) => !text.is_empty(),
        Value::Array(items) => !items.is_empty(),
        Value::Object(fields) => !fields.is_empty(),
    }
}

// The signs Python takes for digits (`str.isdigit`): the decimal digits of every script,
// and the raised, lowered, circled and dotted ones (128 signs, the same since Unicode 6).
static DIGITS: LazyLock<Regex> = LazyLock::new(|| {
    let signs = concat!(
        r"^[\p{Nd}\u{b2}\u{b3}\u{b9}\u{1369}-\u{1371}\u{19da}\u{2070}\u{2074}-\u{2079}",
        r"\u{2080}-\u{2089}\u{2460}-\u{2468}\u{2474}-\u{247c}\u{2488}-\u{2490}\u{24ea}",
        r"\u{24f5}-\u{24fd}\u{24ff}\u{2776}-\u{277e}\u{2780}-\u{2788}\u{278a}-\u{2792}",
        r"\u{10a40}-\u{10a43}\u{10e60}-\u{10e68}\u{11052}-\u{1105a}\u{1f100}-\u{1f10a}]+$",
    );
    // Written here, as the pattern above: one that does not compile is a mistake in this file.
    #[allow(clippy::expect_used)]
    Regex::new(signs).expect("a pattern of this module compiles")
});

/// Whether a text is digits and nothing else, and not empty (`str.isdigit`).
pub fn isdigit(text: &str) -> bool {
    DIGITS.is_match(text)
}

/// Whether Python counts a sign as blank (`str.isspace`, and `\s` in a pattern): what
/// Unicode calls white space, and the four separators of information below the space.
pub fn blank(sign: char) -> bool {
    sign.is_whitespace() || ('\u{1c}'..='\u{1f}').contains(&sign)
}

/// A text without the blanks at its ends (`str.strip`).
pub fn strip(text: &str) -> &str {
    text.trim_matches(blank)
}

/// The first `count` signs of a text, as Python's `text[:count]` cuts it.
pub fn first(text: &str, count: usize) -> &str {
    match text.char_indices().nth(count) {
        Some((at, _)) => &text[..at],
        None => text,
    }
}

/// A word as a shell is given it safely (`shlex.quote`).
pub fn shell_quote(word: &str) -> String {
    let plain = |sign: char| sign.is_ascii_alphanumeric() || "_@%+=:,./-".contains(sign);
    if word.is_empty() {
        "''".to_string()
    } else if word.chars().all(plain) {
        word.to_string()
    } else {
        format!("'{}'", word.replace('\'', "'\"'\"'"))
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn a_text_is_digits_when_python_says_so() {
        for digits in [
            "0",
            "1234567890",
            "\u{663}",
            "\u{b2}",
            "\u{2460}\u{2461}",
            "4\u{2082}",
        ] {
            assert!(isdigit(digits), "{digits}");
        }
        // A fraction, a Roman numeral and a numeral of Han are numbers and no digits.
        for none in [
            "", "-1", "1.5", "1a", " 1", "\u{bd}", "\u{2167}", "\u{4e00}",
        ] {
            assert!(!isdigit(none), "{none}");
        }
    }

    #[test]
    fn base64_is_read_as_python_reads_it_strictly() {
        assert_eq!(b64decode(""), Some(Vec::new()));
        assert_eq!(b64decode("YQ=="), Some(b"a".to_vec()));
        assert_eq!(b64decode("YWI="), Some(b"ab".to_vec()));
        assert_eq!(b64decode("YWJj"), Some(b"abc".to_vec()));
        assert_eq!(
            b64decode("YSBtYWRlLXVwIHBpY3R1cmU="),
            Some(b"a made-up picture".to_vec())
        );
        assert_eq!(b64decode("+/+/"), Some(vec![0xfb, 0xff, 0xbf]));
        for no_base64 in [
            "YQ", "YQ=", "Y===", "YQ==YQ==", "YW Jj", "YWJj\n", "YWJ-", "=YWJ", "YQ=a",
        ] {
            assert_eq!(b64decode(no_base64), None, "{no_base64:?}");
        }
        // And written as Python writes it: what is written is read back as it was.
        assert_eq!(b64encode(b""), "");
        assert_eq!(b64encode(b"a"), "YQ==");
        assert_eq!(b64encode(b"ab"), "YWI=");
        assert_eq!(b64encode(b"abc"), "YWJj");
        assert_eq!(b64encode(b"a made-up picture"), "YSBtYWRlLXVwIHBpY3R1cmU=");
        assert_eq!(b64encode(&[0xfb, 0xff, 0xbf]), "+/+/");
        let every: Vec<u8> = (0..=255).collect();
        for length in [0, 1, 2, 3, 4, 5, 255, 256] {
            let bytes = &every[..length];
            assert_eq!(
                b64decode(&b64encode(bytes)).as_deref(),
                Some(bytes),
                "{length} bytes"
            );
        }
    }

    #[test]
    fn a_text_is_cut_into_lines_where_python_cuts_it() {
        assert_eq!(splitlines(""), Vec::<&str>::new());
        assert_eq!(splitlines("one"), ["one"]);
        assert_eq!(splitlines("one\n"), ["one"]);
        assert_eq!(splitlines("one\n\ntwo"), ["one", "", "two"]);
        assert_eq!(splitlines("a\r\nb\rc\n\rd"), ["a", "b", "c", "", "d"]);
        assert_eq!(
            splitlines("a\u{b}b\u{c}c\u{1c}d\u{1d}e\u{1e}f"),
            ["a", "b", "c", "d", "e", "f"]
        );
        assert_eq!(splitlines("a\u{85}b\u{2028}c\u{2029}"), ["a", "b", "c"]);
        // A tab and the sign before the rarer ends are no ends.
        assert_eq!(splitlines("a\tb\u{1f}c"), ["a\tb\u{1f}c"]);
        assert_eq!(first("héllo", 2), "hé");
        assert_eq!(first("hé", 5), "hé");
        assert_eq!(first("", 3), "");
    }

    #[test]
    fn a_text_is_a_whole_number_when_python_says_so() {
        assert_eq!(int("41"), Some(41));
        assert_eq!(int(" \t+4_1\n"), Some(41));
        assert_eq!(int("-0"), Some(0));
        assert_eq!(int("-12"), Some(-12));
        assert_eq!(int("007"), Some(7));
        assert_eq!(int(&"9".repeat(60)), Some(i128::MAX));
        for no_number in [
            "", " ", "4 1", "41.0", "1e3", "4__1", "_41", "41_", "-", "+-1", "0x1f",
        ] {
            assert_eq!(int(no_number), None, "{no_number:?}");
        }
    }

    #[test]
    fn a_fraction_is_read_as_the_number_it_is_and_written_as_python_writes_it() {
        // Read from JSON and written again: the same digits, in Python's form.
        for written in [
            "9.999999900000001e-05",
            "0.30000000000000004",
            "1.7976931348623157e+308",
            "5e-324",
            "1e+16",
            "1234567890123456.0",
            "1.2345678901234568e+16",
            "0.0001",
            "1e-05",
            "-0.0",
            "2.5",
            "100.0",
        ] {
            let read: Value = serde_json::from_str(written).unwrap();
            assert_eq!(repr(&read), written);
        }
        assert_eq!(
            repr(&json!(18_446_744_073_709_551_615_u64)),
            "18446744073709551615"
        );
        assert_eq!(repr(&json!(-7)), "-7");
    }

    #[test]
    fn a_text_is_shown_between_the_quotes_python_chooses() {
        assert_eq!(text("plain"), "'plain'");
        assert_eq!(text("it's"), "\"it's\"");
        assert_eq!(text("say \"yes\""), "'say \"yes\"'");
        assert_eq!(text("both ' and \""), "'both \\' and \"'");
        assert_eq!(text("tab\there\n"), "'tab\\there\\n'");
        assert_eq!(text("nul\u{0}"), "'nul\\x00'");
        assert_eq!(text("no-break\u{a0}space"), "'no-break\\xa0space'");
        assert_eq!(text("zero\u{200b}width"), "'zero\\u200bwidth'");
        assert_eq!(text("blåbær 🎉"), "'blåbær 🎉'");
        assert_eq!(
            repr(&json!({ "a": [1, 2.0, null, true], "it's": "x" })),
            "{'a': [1, 2.0, None, True], \"it's\": 'x'}"
        );
        assert_eq!(
            sorted_ascii(&json!({ "b": "blåbær 🎉", "a": [1.0, 1e16], "\u{7f}": null })),
            r#"{"a":[1.0,1e+16],"b":"bl\u00e5b\u00e6r \ud83c\udf89","\u007f":null}"#
        );
    }

    #[test]
    fn a_value_has_one_form_for_a_digest() {
        assert_eq!(
            canonical(&json!({ "b": [1, { "z": null, "a": "x" }], "a": true })),
            r#"{"a":true,"b":[1,{"a":"x","z":null}]}"#
        );
    }

    #[test]
    fn a_value_is_written_with_pythons_spaces() {
        assert_eq!(dumps(&json!(null)), "null");
        assert_eq!(
            dumps(&json!({ "key": "build-1", "n": [1, 2.5], "ok": true, "né": "ü" })),
            r#"{"key": "build-1", "n": [1, 2.5], "ok": true, "né": "ü"}"#
        );
        assert_eq!(
            dumps(&json!([["notes.md", 3], {}])),
            r#"[["notes.md", 3], {}]"#
        );
        assert_eq!(
            dumps_ascii(&json!({ "né": "ü\u{0001}", "n": [1, 2.0] })),
            r#"{"n\u00e9": "\u00fc\u0001", "n": [1, 2.0]}"#
        );
        assert_eq!(
            compact(&json!({ "b": "x\t\"y\"\u{0000}", "a": 1.0 })),
            r#"{"b":"x\t\"y\"\u0000","a":1.0}"#
        );
    }

    #[test]
    fn first_line_matches_splitlines_first() {
        for sample in [
            "",
            "single line",
            "\nleading newline",
            "\r\ncrlf leading",
            "first\nsecond\nthird",
            "first\r\nsecond",
            "unicode\u{2028}break",
        ] {
            assert_eq!(first_line(sample), splitlines(sample).first().copied());
        }
    }
}
