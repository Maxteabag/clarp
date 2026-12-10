//! Pure immutable revision validation, report slugification, size checks, and catalog version rules.

use serde_json::{Map, Value};

use crate::model::HTML_MAX_BYTES;

/// Error returned when revising an existing HTML report fails ownership or immutability checks.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ReportRevisionError {
    WrongOwnerOrNotReadOnly,
    SameVersionConflict,
}

/// Validates whether `target_session` may publish `next_version` as a revision of an existing
/// artifact. Enforces same-session ownership, `read_only == true`, and strict version change
/// (immutable revisions cannot overwrite an existing version label).
pub fn validate_report_revision_update(
    current_session: Option<&str>,
    current_read_only: bool,
    current_version: Option<&str>,
    target_session: &str,
    next_version: &str,
) -> Result<(), ReportRevisionError> {
    if current_session != Some(target_session) || !current_read_only {
        return Err(ReportRevisionError::WrongOwnerOrNotReadOnly);
    }
    if current_version == Some(next_version) {
        return Err(ReportRevisionError::SameVersionConflict);
    }
    Ok(())
}

/// Validates that an HTML report/form page is non-empty and within the byte ceiling.
pub fn validate_html_content(content: &str, max_bytes: usize) -> Result<(), String> {
    if content.trim().is_empty() {
        return Err("report HTML is empty".to_string());
    }
    if content.len() > max_bytes {
        return Err(format!("HTML content exceeds {max_bytes} bytes"));
    }
    Ok(())
}

/// Validates HTML content against the default [`HTML_MAX_BYTES`] ceiling.
pub fn validate_default_html_content(content: &str) -> Result<(), String> {
    validate_html_content(content, HTML_MAX_BYTES)
}

/// Builds the normalized ASCII slug portion of an auto-generated report artifact ID (max 48 chars).
pub fn report_slug(title: &str) -> String {
    let mut slug = String::new();
    let mut gap = false;
    for sign in title.to_lowercase().chars() {
        if sign.is_ascii_lowercase() || sign.is_ascii_digit() {
            if gap && !slug.is_empty() {
                slug.push('-');
            }
            slug.push(sign);
            gap = false;
        } else {
            gap = true;
        }
    }
    let clipped: String = slug.chars().take(48).collect();
    match clipped.trim_matches('-') {
        "" => "report".to_string(),
        trimmed => trimmed.to_string(),
    }
}

/// Extracts the render-spec `catalog_version` from an artifact payload (defaults to `1`).
pub fn catalog_version_of(payload: &Map<String, Value>) -> u64 {
    payload
        .get("catalog_version")
        .map_or(1, |value| value.as_u64().unwrap_or(0))
}

/// Returns whether a client with `(v1, v2)` render-spec access may draw `catalog_version`.
pub const fn access_allows_version(catalog_version: u64, v1: bool, v2: bool) -> bool {
    match catalog_version {
        1 => v1,
        2 => v2,
        _ => false,
    }
}
