//! Native forms (`render_spec`, Host feature `render_spec`, issue 428): the
//! closed catalog `clarp.form` versions 1 and 2 as this client draws them,
//! the reading of a published spec, and the one answer the form path takes.
//! A port of the iOS app's `RenderSpec.swift` and `RenderSpecV2.swift`, the
//! reference for every client.
//!
//! The Host's `contract/catalogs/clarp.form.v1.json` and `.v2.json` are the
//! authority; this client checks every spec itself and does not rely on the
//! Host having done so. A catalog, catalog version, component or property
//! this build does not know is [`Reading::NeedsNewer`]; anything broken
//! against the version the spec names is [`Reading::Unreadable`], with a
//! pointer that never names a value.
//!
//! Version 2 (issue 673) is version 1 plus a chart and a table to read and a
//! button that submits the form: a form with buttons has no footer submit,
//! and is sent with intent `button` and the pressed button's action in its
//! state. An element type a later catalog adds slots in as one more [`Kind`]
//! and one more arm of [`Reader::element`]; until then it reads as needing a
//! newer app.

use serde_json::Value;
use sha2::{Digest, Sha256};
use crate::tr;


mod responses;
mod schema;
mod validate;
#[cfg(test)]
mod tests;

pub use responses::{Accepted, Identity, Meaning, Read, Refusal, footnote};
pub use schema::{
    Answer, Button, ButtonStyle, Cell, Chart, ChartKind, Column, Element, Field, Form, Gap, Kind,
    Opt, Point, Series, Submission, Table, TextSource, Values, X,
};
pub use validate::{Reading, read};

// i18n-screen: form card

/// The name this client gives the Host in `X-Clarp-Client`, matched exactly
/// by the Host's per-client tables (`server_identity.CLIENT_NAME`).
pub const CLIENT_NAME: &str = "desktop";

/// The desktop's own client contract series (independent of iOS's and
/// Android's). 1: draws and answers `render_spec` forms of catalog
/// `clarp.form` version 1. 2: also version 2 (chart, table, button; the
/// Host's `render_spec_v2_min_contract` names `desktop = 2`).
pub const CLIENT_CONTRACT: u32 = 2;

/// `X-Clarp-Client`: `<name>/<build> contract=<n>`, the strict form the Host
/// reads (`server_identity.strict_client`).
pub fn client_header(build: &str) -> String {
    let build: String = build.chars().filter(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-')).take(80).collect();
    let build = if build.is_empty() { "0".to_owned() } else { build };
    format!("{CLIENT_NAME}/{build} contract={CLIENT_CONTRACT}")
}

/// The catalog this build draws, and its newest version (every version
/// from 1 up to it is drawn).
pub const CATALOG: &str = "clarp.form";
pub const CATALOG_VERSION: i64 = 2;
/// A button form is sent with this intent; its state names the pressed
/// button's action under [`ACTION_KEY`].
pub const BUTTON_INTENT: &str = "button";
pub const ACTION_KEY: &str = "action";
pub const MAX_ELEMENTS: usize = 200;
pub const MAX_DEPTH: usize = 12;
pub const MAX_SPEC_BYTES: usize = 32_768;
pub const MAX_STATE_BYTES: usize = 4_096;
pub const MAX_ANSWER_BYTES: usize = 16_384;
pub const INTEGER_LIMIT: i64 = 9_007_199_254_740_991;


/// An identifier as the catalog has them: a-z first, then a-z, 0-9 or `_`,
/// 1 to 40 long.
pub fn is_identifier(text: &str) -> bool {
    let bytes = text.as_bytes();
    (1..=40).contains(&bytes.len())
        && bytes[0].is_ascii_lowercase()
        && bytes.iter().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || *b == b'_')
}

/// The Host counts a string's length in Unicode code points.
pub fn length(text: &str) -> usize {
    text.chars().count()
}

// ---- canonical bytes -------------------------------------------------------

/// RFC 8785 bytes for the contract's JSON (no fractions, no exponents): what
/// the Host hashes. None for a value the contract does not allow (a float,
/// an integer past 2^53 - 1).
pub fn canonical(value: &Value) -> Option<Vec<u8>> {
    let mut out = Vec::new();
    write(value, &mut out).then_some(out)
}

fn write(value: &Value, out: &mut Vec<u8>) -> bool {
    match value {
        Value::Null => out.extend_from_slice(b"null"),
        Value::Bool(flag) => out.extend_from_slice(if *flag { b"true" } else { b"false" }),
        Value::Number(number) => match number.as_i64() {
            Some(n) if n.abs() <= INTEGER_LIMIT => out.extend_from_slice(n.to_string().as_bytes()),
            _ => return false,
        },
        Value::String(text) => write_string(text, out),
        Value::Array(items) => {
            out.push(b'[');
            for (index, item) in items.iter().enumerate() {
                if index > 0 {
                    out.push(b',');
                }
                if !write(item, out) {
                    return false;
                }
            }
            out.push(b']');
        }
        Value::Object(fields) => {
            out.push(b'{');
            // RFC 8785 orders keys by UTF-16 code units, not by scalar or byte.
            let mut keys: Vec<&String> = fields.keys().collect();
            keys.sort_by(|a, b| a.encode_utf16().cmp(b.encode_utf16()));
            for (index, key) in keys.into_iter().enumerate() {
                if index > 0 {
                    out.push(b',');
                }
                write_string(key, out);
                out.push(b':');
                if !write(&fields[key], out) {
                    return false;
                }
            }
            out.push(b'}');
        }
    }
    true
}

fn write_string(text: &str, out: &mut Vec<u8>) {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    out.push(b'"');
    for byte in text.bytes() {
        match byte {
            b'"' => out.extend_from_slice(b"\\\""),
            b'\\' => out.extend_from_slice(b"\\\\"),
            0x08 => out.extend_from_slice(b"\\b"),
            0x09 => out.extend_from_slice(b"\\t"),
            0x0A => out.extend_from_slice(b"\\n"),
            0x0C => out.extend_from_slice(b"\\f"),
            0x0D => out.extend_from_slice(b"\\r"),
            0..0x20 => out.extend_from_slice(&[b'\\', b'u', b'0', b'0', HEX[(byte >> 4) as usize], HEX[(byte & 0x0F) as usize]]),
            _ => out.push(byte),
        }
    }
    out.push(b'"');
}

fn canonical_len(value: &Value) -> usize {
    canonical(value).map_or(usize::MAX, |b| b.len())
}

/// `c1:` and the lowercase hex sha256 of `bytes`.
pub fn hash(bytes: &[u8]) -> String {
    format!("c1:{}", Sha256::digest(bytes).iter().map(|b| format!("{b:02x}")).collect::<String>())
}

// ---- numbers ---------------------------------------------------------------

/// A number as version 2 draws it (issue 673): the integer divided by
/// 10^decimals, with exactly `decimals` digits after `separator`, never
/// grouped (12500 stays 12500). Exact for every integer the contract allows:
/// no floating point on the way.
pub fn number_text(value: i64, decimals: u32, separator: char) -> String {
    let places = decimals.min(6) as usize;
    let digits = value.unsigned_abs().to_string();
    let padded = if digits.len() <= places { format!("{}{digits}", "0".repeat(places + 1 - digits.len())) } else { digits };
    let (whole, fraction) = padded.split_at(padded.len() - places);
    let mut out = String::with_capacity(padded.len() + 2);
    if value < 0 {
        out.push('-');
    }
    out.push_str(whole);
    if places > 0 {
        out.push(separator);
        out.push_str(fraction);
    }
    out
}

/// The decimal separator of a POSIX locale name (`nb_NO.UTF-8`,
/// `de_CH@euro`, `en-US`, `C`), as CLDR has it for the language and, where
/// it differs, the region.
pub fn decimal_separator(locale: &str) -> char {
    let base = locale.split(['.', '@']).next().unwrap_or_default();
    let mut parts = base.split(['_', '-']);
    let language = parts.next().unwrap_or_default().to_ascii_lowercase();
    let region = parts.next().unwrap_or_default().to_ascii_uppercase();
    match (language.as_str(), region.as_str()) {
        ("de" | "it", "CH" | "LI") => '.',
        ("es", "MX" | "US" | "GT" | "HN" | "NI" | "PA" | "PR" | "DO" | "SV" | "PE") => '.',
        ("en", "ZA") => ',',
        (
            "af" | "az" | "be" | "bg" | "bs" | "ca" | "cs" | "da" | "de" | "el" | "es" | "et" | "eu" | "fi" | "fo" | "fr" | "gl" | "hr" | "hu" | "hy" | "id"
            | "is" | "it" | "ka" | "kk" | "ky" | "lt" | "lv" | "mk" | "mn" | "nb" | "nl" | "nn" | "no" | "pl" | "pt" | "ro" | "ru" | "se" | "sk" | "sl"
            | "sq" | "sr" | "sv" | "tr" | "uk" | "uz" | "vi",
            _,
        ) => ',',
        _ => '.',
    }
}

/// The device's decimal separator: the numeric locale the session runs in
/// (`LC_ALL`, then `LC_NUMERIC`, then `LANG`, as POSIX orders them).
pub fn device_decimal_separator() -> char {
    ["LC_ALL", "LC_NUMERIC", "LANG"]
        .iter()
        .find_map(|name| std::env::var(name).ok().filter(|v| !v.is_empty()))
        .map_or('.', |locale| decimal_separator(&locale))
}

/// The compact card's word for an answered form: "Answered · <button
/// label>" once the pressed button is known, "Answered" until then.
pub fn answered_word(label: Option<&str>) -> String {
    match label.filter(|l| !l.is_empty()) {
        // i18n: chat, compact form card once answered; {} is the label of the button the user pressed
        Some(label) => tr!("Answered · {}", label),
        // i18n: chat, compact form card once answered (past participle)
        None => tr!("Answered"),
    }
}

