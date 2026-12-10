//! Strict runtime instance payload validation against an [`ArtifactTypeSpec`].

use std::collections::HashSet;

use serde_json::Value;

use super::schema::{ArtifactFieldDef, ArtifactFieldKind, ArtifactTypeSpec};
use super::validate::{ValidationError, ValidationErrors, is_valid_currency_code};
use super::{
    MAX_CHECKLIST_ITEMS, MAX_CHECKLIST_LABEL_LEN, MAX_MARKDOWN_VALUE_LEN, MAX_REF_LEN,
    MAX_TAG_LEN, MAX_TAGS, MAX_TEXT_VALUE_LEN, MAX_URL_VALUE_LEN,
};
use crate::model::SAFE_INTEGER;

/// Strictly validates an artifact instance JSON payload against its [`ArtifactTypeSpec`].
///
/// Checks object shape, rejects undeclared keys, enforces required fields, and verifies every
/// field value against its [`ArtifactFieldKind`], enum options, numeric bounds, date/datetime
/// calendar validity, and safe size limits.
pub fn validate_instance_payload(
    spec: &ArtifactTypeSpec,
    payload: &Value,
) -> Result<(), ValidationErrors> {
    let mut errors = Vec::new();
    let Some(obj) = payload.as_object() else {
        errors.push(ValidationError::new(
            "payload_not_object",
            "$",
            "instance payload must be a JSON object",
        ));
        return Err(ValidationErrors { violations: errors });
    };

    let known_keys: HashSet<&str> = spec.fields.iter().map(|f| f.key.as_str()).collect();
    for key in obj.keys() {
        if !known_keys.contains(key.as_str()) {
            errors.push(ValidationError::new(
                "unknown_field",
                key.as_str(),
                format!("field '{key}' is not declared on type '{}'", spec.type_id),
            ));
        }
    }

    for field in &spec.fields {
        match obj.get(&field.key) {
            None | Some(Value::Null) => {
                if field.required {
                    errors.push(ValidationError::new(
                        "missing_required_field",
                        field.key.as_str(),
                        format!("required field '{}' is missing", field.key),
                    ));
                }
            }
            Some(value) => {
                validate_field_value(field, value, &field.key, &mut errors);
            }
        }
    }

    if errors.is_empty() {
        Ok(())
    } else {
        Err(ValidationErrors { violations: errors })
    }
}

/// Validates a single typed field value (shared by instance validation and spec `default_value`).
pub(crate) fn validate_field_value(
    field: &ArtifactFieldDef,
    value: &Value,
    path: &str,
    errors: &mut Vec<ValidationError>,
) {
    match &field.kind {
        ArtifactFieldKind::Text => {
            validate_string_value(value, path, MAX_TEXT_VALUE_LEN, field.required, errors);
        }
        ArtifactFieldKind::Markdown => {
            validate_string_value(value, path, MAX_MARKDOWN_VALUE_LEN, field.required, errors);
        }
        ArtifactFieldKind::Number => {
            validate_number_value(field, value, path, errors);
        }
        ArtifactFieldKind::Currency => {
            validate_currency_value(field, value, path, errors);
        }
        ArtifactFieldKind::Date => match value.as_str() {
            Some(raw) if is_valid_iso_date(raw) => {}
            _ => errors.push(ValidationError::new(
                "invalid_date",
                path,
                "date must be a valid ISO-8601 YYYY-MM-DD calendar date",
            )),
        },
        ArtifactFieldKind::DateTime => match value.as_str() {
            Some(raw) if is_valid_iso_datetime(raw) => {}
            _ => errors.push(ValidationError::new(
                "invalid_datetime",
                path,
                "date_time must be a valid ISO-8601 timestamp with timezone (e.g. 2026-12-10T09:30:00Z)",
            )),
        },
        ArtifactFieldKind::Enum { options } => match value.as_str() {
            Some(selected) if options.iter().any(|opt| opt == selected) => {}
            Some(selected) => errors.push(ValidationError::new(
                "invalid_enum_value",
                path,
                format!("value '{selected}' is not in allowed enum options"),
            )),
            None => errors.push(ValidationError::new(
                "invalid_field_type",
                path,
                "enum value must be a string",
            )),
        },
        ArtifactFieldKind::Tags => validate_tags_value(value, path, errors),
        ArtifactFieldKind::Boolean => {
            if !value.is_boolean() {
                errors.push(ValidationError::new(
                    "invalid_field_type",
                    path,
                    "boolean field must be true or false",
                ));
            }
        }
        ArtifactFieldKind::Url => match value.as_str() {
            Some(raw) if is_valid_http_url(raw) => {}
            _ => errors.push(ValidationError::new(
                "invalid_url",
                path,
                "url must be a valid http:// or https:// URL without whitespace",
            )),
        },
        ArtifactFieldKind::FileRef => validate_file_ref_value(value, path, errors),
        ArtifactFieldKind::Checklist => validate_checklist_value(value, path, errors),
        ArtifactFieldKind::Relation { .. } => match value.as_str() {
            Some(id) if is_safe_ref_token(id) => {}
            _ => errors.push(ValidationError::new(
                "invalid_relation_value",
                path,
                "relation must be a non-empty safe artifact ID string",
            )),
        },
    }
}

fn validate_string_value(
    value: &Value,
    path: &str,
    max_chars: usize,
    require_non_blank: bool,
    errors: &mut Vec<ValidationError>,
) {
    let Some(s) = value.as_str() else {
        errors.push(ValidationError::new(
            "invalid_field_type",
            path,
            "expected a string value",
        ));
        return;
    };
    if require_non_blank && s.trim().is_empty() {
        errors.push(ValidationError::new(
            "empty_required_string",
            path,
            "required string field cannot be blank",
        ));
    }
    if s.chars().count() > max_chars {
        errors.push(ValidationError::new(
            "string_too_long",
            path,
            format!("string exceeds maximum length of {max_chars} characters"),
        ));
    }
}

fn extract_finite_number(value: &Value) -> Option<f64> {
    let num = value.as_number()?;
    if let Some(i) = num.as_i64()
        && i.abs() > SAFE_INTEGER
    {
        return None;
    }
    if let Some(u) = num.as_u64()
        && u > SAFE_INTEGER as u64
    {
        return None;
    }
    let f = num.as_f64()?;
    f.is_finite().then_some(f)
}

fn check_numeric_bounds(
    field: &ArtifactFieldDef,
    num: f64,
    path: &str,
    errors: &mut Vec<ValidationError>,
) {
    if let Some(min) = field.min
        && num < min
    {
        errors.push(ValidationError::new(
            "number_below_min",
            path,
            format!("value {num} is below minimum {min}"),
        ));
    }
    if let Some(max) = field.max
        && num > max
    {
        errors.push(ValidationError::new(
            "number_above_max",
            path,
            format!("value {num} exceeds maximum {max}"),
        ));
    }
}

fn validate_number_value(
    field: &ArtifactFieldDef,
    value: &Value,
    path: &str,
    errors: &mut Vec<ValidationError>,
) {
    match extract_finite_number(value) {
        Some(n) => check_numeric_bounds(field, n, path, errors),
        None => errors.push(ValidationError::new(
            "invalid_field_type",
            path,
            "expected a finite safe JSON number",
        )),
    }
}

fn validate_currency_value(
    field: &ArtifactFieldDef,
    value: &Value,
    path: &str,
    errors: &mut Vec<ValidationError>,
) {
    if let Some(n) = extract_finite_number(value) {
        check_numeric_bounds(field, n, path, errors);
        return;
    }
    let Some(obj) = value.as_object() else {
        errors.push(ValidationError::new(
            "invalid_currency",
            path,
            "currency must be a finite number or { amount, currency } object",
        ));
        return;
    };
    for key in obj.keys() {
        if key != "amount" && key != "currency" {
            errors.push(ValidationError::new(
                "invalid_currency",
                format!("{path}.{key}"),
                format!("unexpected currency field '{key}'"),
            ));
        }
    }
    match obj.get("amount").and_then(extract_finite_number) {
        Some(amount) => check_numeric_bounds(field, amount, &format!("{path}.amount"), errors),
        None => errors.push(ValidationError::new(
            "invalid_currency",
            format!("{path}.amount"),
            "currency.amount must be a finite safe number",
        )),
    }
    match obj.get("currency").and_then(Value::as_str) {
        Some(code) if is_valid_currency_code(code) => {
            if let Some(expected) = &field.currency_code
                && code != expected
            {
                errors.push(ValidationError::new(
                    "currency_code_mismatch",
                    format!("{path}.currency"),
                    format!("expected currency '{expected}', got '{code}'"),
                ));
            }
        }
        _ => errors.push(ValidationError::new(
            "invalid_currency_code",
            format!("{path}.currency"),
            "currency.currency must be a 3-letter uppercase ISO-4217 code",
        )),
    }
}

fn validate_tags_value(value: &Value, path: &str, errors: &mut Vec<ValidationError>) {
    let Some(items) = value.as_array() else {
        errors.push(ValidationError::new(
            "invalid_field_type",
            path,
            "tags must be an array of strings",
        ));
        return;
    };
    if items.len() > MAX_TAGS {
        errors.push(ValidationError::new(
            "too_many_tags",
            path,
            format!("tags exceeds maximum of {MAX_TAGS} entries"),
        ));
    }
    let mut seen = HashSet::with_capacity(items.len());
    for (idx, item) in items.iter().enumerate() {
        let ip = format!("{path}[{idx}]");
        match item.as_str() {
            Some(tag)
                if !tag.trim().is_empty()
                    && tag.trim() == tag
                    && tag.chars().count() <= MAX_TAG_LEN =>
            {
                if !seen.insert(tag) {
                    errors.push(ValidationError::new(
                        "duplicate_tag",
                        ip,
                        format!("duplicate tag '{tag}'"),
                    ));
                }
            }
            _ => errors.push(ValidationError::new(
                "invalid_tag",
                ip,
                format!("each tag must be a trimmed non-empty string <= {MAX_TAG_LEN} chars"),
            )),
        }
    }
}

fn validate_file_ref_value(value: &Value, path: &str, errors: &mut Vec<ValidationError>) {
    if let Some(raw) = value.as_str() {
        if !is_safe_file_ref(raw) {
            errors.push(ValidationError::new(
                "invalid_file_ref",
                path,
                "file_ref must be a safe non-empty asset ID or relative path without '..'",
            ));
        }
        return;
    }
    let Some(obj) = value.as_object() else {
        errors.push(ValidationError::new(
            "invalid_file_ref",
            path,
            "file_ref must be a string or { asset_id, file_name?, mime_type? } object",
        ));
        return;
    };
    match obj.get("asset_id").and_then(Value::as_str) {
        Some(id) if is_safe_file_ref(id) => {}
        _ => errors.push(ValidationError::new(
            "invalid_file_ref",
            format!("{path}.asset_id"),
            "file_ref.asset_id must be a safe non-empty string",
        )),
    }
    for opt_key in ["file_name", "mime_type"] {
        if let Some(v) = obj.get(opt_key)
            && !v.is_null()
            && !v.as_str().is_some_and(|s| !s.trim().is_empty() && s.len() <= MAX_REF_LEN)
        {
            errors.push(ValidationError::new(
                "invalid_file_ref",
                format!("{path}.{opt_key}"),
                format!("file_ref.{opt_key} must be a non-empty string"),
            ));
        }
    }
}

fn validate_checklist_value(value: &Value, path: &str, errors: &mut Vec<ValidationError>) {
    let Some(items) = value.as_array() else {
        errors.push(ValidationError::new(
            "invalid_field_type",
            path,
            "checklist must be an array of { label, checked } objects",
        ));
        return;
    };
    if items.len() > MAX_CHECKLIST_ITEMS {
        errors.push(ValidationError::new(
            "too_many_checklist_items",
            path,
            format!("checklist exceeds maximum of {MAX_CHECKLIST_ITEMS} items"),
        ));
    }
    for (idx, item) in items.iter().enumerate() {
        let ip = format!("{path}[{idx}]");
        let Some(obj) = item.as_object() else {
            errors.push(ValidationError::new(
                "invalid_checklist_item",
                ip,
                "checklist item must be a JSON object",
            ));
            continue;
        };
        match obj.get("label").and_then(Value::as_str) {
            Some(lbl)
                if !lbl.trim().is_empty() && lbl.chars().count() <= MAX_CHECKLIST_LABEL_LEN => {}
            _ => errors.push(ValidationError::new(
                "invalid_checklist_item",
                format!("{ip}.label"),
                format!("checklist label must be 1..={MAX_CHECKLIST_LABEL_LEN} chars"),
            )),
        }
        if !obj.get("checked").is_some_and(Value::is_boolean) {
            errors.push(ValidationError::new(
                "invalid_checklist_item",
                format!("{ip}.checked"),
                "checklist item 'checked' must be a boolean",
            ));
        }
        if let Some(id) = obj.get("id")
            && !id.is_null()
            && !id.as_str().is_some_and(is_safe_ref_token)
        {
            errors.push(ValidationError::new(
                "invalid_checklist_item",
                format!("{ip}.id"),
                "checklist item 'id' must be a safe non-empty string",
            ));
        }
    }
}

fn is_safe_ref_token(raw: &str) -> bool {
    !raw.is_empty()
        && raw.len() <= MAX_REF_LEN
        && !raw.bytes().any(|b| b.is_ascii_control() || b.is_ascii_whitespace())
}

fn is_safe_file_ref(raw: &str) -> bool {
    is_safe_ref_token(raw) && !raw.contains("..") && !raw.starts_with('/') && !raw.contains('\\')
}

fn is_valid_http_url(raw: &str) -> bool {
    if raw.is_empty() || raw.len() > MAX_URL_VALUE_LEN {
        return false;
    }
    if raw.bytes().any(|b| b.is_ascii_control() || b.is_ascii_whitespace()) {
        return false;
    }
    let rest = raw
        .strip_prefix("https://")
        .or_else(|| raw.strip_prefix("http://"));
    let Some(rest) = rest else {
        return false;
    };
    let host = rest.split('/').next().unwrap_or("");
    let host_only = host.split(':').next().unwrap_or("");
    !host_only.is_empty() && !host_only.starts_with('.') && !host_only.ends_with('.')
}

fn parse_digits(raw: &str) -> Option<u32> {
    if raw.is_empty() || !raw.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    raw.parse::<u32>().ok()
}

fn is_leap_year(year: u32) -> bool {
    (year.is_multiple_of(4) && !year.is_multiple_of(100)) || year.is_multiple_of(400)
}

fn days_in_month(year: u32, month: u32) -> u32 {
    match month {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        2 => {
            if is_leap_year(year) {
                29
            } else {
                28
            }
        }
        _ => 0,
    }
}

/// Validates a strict ISO-8601 calendar date (`YYYY-MM-DD`).
pub(crate) fn is_valid_iso_date(raw: &str) -> bool {
    if raw.len() != 10 {
        return false;
    }
    let bytes = raw.as_bytes();
    if bytes[4] != b'-' || bytes[7] != b'-' {
        return false;
    }
    let (Some(year), Some(month), Some(day)) = (
        parse_digits(&raw[0..4]),
        parse_digits(&raw[5..7]),
        parse_digits(&raw[8..10]),
    ) else {
        return false;
    };
    (1..=12).contains(&month) && day >= 1 && day <= days_in_month(year, month)
}

/// Validates a strict ISO-8601 timestamp (`YYYY-MM-DDTHH:MM:SS(.frac)?(Z|[+-]HH:MM)`).
pub(crate) fn is_valid_iso_datetime(raw: &str) -> bool {
    if raw.len() < 20 {
        return false;
    }
    if !is_valid_iso_date(&raw[0..10]) {
        return false;
    }
    let sep = raw.as_bytes()[10];
    if sep != b'T' && sep != b't' {
        return false;
    }
    let time_and_tz = &raw[11..];
    if time_and_tz.len() < 9 {
        return false;
    }
    let tb = time_and_tz.as_bytes();
    if tb[2] != b':' || tb[5] != b':' {
        return false;
    }
    let (Some(hour), Some(min), Some(sec)) = (
        parse_digits(&time_and_tz[0..2]),
        parse_digits(&time_and_tz[3..5]),
        parse_digits(&time_and_tz[6..8]),
    ) else {
        return false;
    };
    if hour > 23 || min > 59 || sec > 59 {
        return false;
    }

    let mut rest = &time_and_tz[8..];
    if let Some(after_dot) = rest.strip_prefix('.') {
        let frac_len = after_dot
            .bytes()
            .take_while(|b| b.is_ascii_digit())
            .count();
        if frac_len == 0 || frac_len > 9 {
            return false;
        }
        rest = &after_dot[frac_len..];
    }

    if rest == "Z" || rest == "z" {
        return true;
    }
    if rest.len() == 6 {
        let rb = rest.as_bytes();
        if (rb[0] == b'+' || rb[0] == b'-') && rb[3] == b':' {
            let (Some(oh), Some(om)) = (parse_digits(&rest[1..3]), parse_digits(&rest[4..6]))
            else {
                return false;
            };
            return oh <= 23 && om <= 59;
        }
    }
    false
}
