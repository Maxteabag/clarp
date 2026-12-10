//! Exact HTTPS origin allowlist normalization and validation for HTML reports and forms.

use serde_json::Value;

/// Maximum number of exact HTTPS origins permitted in a single `connect_origins` allowlist.
pub const MAX_CONNECT_ORIGINS: usize = 8;

/// Maximum character length permitted for a single origin entry.
pub const MAX_ORIGIN_CHARS: usize = 256;

fn is_label(label: &str) -> bool {
    let bytes = label.as_bytes();
    let plain = |byte: &u8| byte.is_ascii_lowercase() || byte.is_ascii_digit() || *byte == b'-';
    (1..=63).contains(&bytes.len())
        && bytes.iter().all(plain)
        && !label.starts_with('-')
        && !label.ends_with('-')
}

fn is_octet(label: &str) -> bool {
    let written_out = label == "0" || !label.starts_with('0');
    label.len() <= 3
        && written_out
        && label.bytes().all(|byte| byte.is_ascii_digit())
        && label.parse::<u16>().is_ok_and(|number| number <= 255)
}

/// Validates and canonicalizes a JSON array of at most [`MAX_CONNECT_ORIGINS`] exact HTTPS
/// origins (lowercased host, default port 443 stripped, deduplicated in order, no paths,
/// credentials, wildcards, or non-decimal IPv4 shorthands).
pub fn connect_origins(value: &Value) -> Result<Vec<String>, String> {
    let Some(given) = value
        .as_array()
        .filter(|given| given.len() <= MAX_CONNECT_ORIGINS)
    else {
        return Err("connect_origins must be an array of at most 8 exact HTTPS origins".to_string());
    };
    let mut kept: Vec<String> = Vec::new();
    for origin in given {
        let Some(origin) = origin
            .as_str()
            .filter(|origin| origin.chars().count() <= MAX_ORIGIN_CHARS)
        else {
            return Err("invalid connect_origins origin".to_string());
        };
        let host_and_port = origin.strip_prefix("https://").map(|rest| {
            rest.split_once(':')
                .map_or((rest, None), |(host, port)| (host, Some(port)))
        });
        let in_a_host = |byte: u8| byte.is_ascii_alphanumeric() || byte == b'.' || byte == b'-';
        let digits =
            |port: &str| (1..=5).contains(&port.len()) && port.bytes().all(|b| b.is_ascii_digit());
        let Some((host, port)) = host_and_port.filter(|(host, port)| {
            !host.is_empty() && host.bytes().all(in_a_host) && port.is_none_or(digits)
        }) else {
            return Err(
                "connect_origins requires exact HTTPS origins without paths or credentials"
                    .to_string(),
            );
        };
        let host = host.to_lowercase();
        let labels: Vec<&str> = host.split('.').collect();
        if !labels.iter().all(|label| is_label(label)) {
            return Err("invalid connect_origins hostname".to_string());
        }
        let last = labels.last().copied().unwrap_or("");
        let numeric = last.bytes().all(|byte| byte.is_ascii_digit()) || last.starts_with("0x");
        if numeric && !(labels.len() == 4 && labels.iter().all(|label| is_octet(label))) {
            return Err("invalid connect_origins IPv4 address".to_string());
        }
        let number = port.map_or(Some(443), |port| port.parse::<u32>().ok());
        let Some(number) = number.filter(|number| (1..=65_535).contains(number)) else {
            return Err("invalid connect_origins port".to_string());
        };
        let canonical = if number == 443 {
            format!("https://{host}")
        } else {
            format!("https://{host}:{number}")
        };
        if !kept.contains(&canonical) {
            kept.push(canonical);
        }
    }
    Ok(kept)
}
