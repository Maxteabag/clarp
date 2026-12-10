//! Deterministic validation for [`ArtifactTypeSpec`] definitions and `{{field}}` templates.

use std::collections::{HashMap, HashSet};
use std::fmt;

use serde::Serialize;

use super::payload::validate_field_value;
use super::schema::{ArtifactFieldDef, ArtifactFieldKind, ArtifactTypeSpec};
use super::validate_layout::{validate_collection_views, validate_layout};
use super::{
    MAX_ACCENT_TOKEN_LEN, MAX_DESCRIPTION_LEN, MAX_ENUM_OPTION_LEN, MAX_ENUM_OPTIONS, MAX_FIELDS,
    MAX_ICON_LEN, MAX_LABEL_LEN, MAX_SLUG_LEN, MIN_TYPE_ID_LEN, RESERVED_BUILTIN_TYPE_IDS,
};

/// Single deterministic validation violation with a stable machine-readable code and JSON path.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ValidationError {
    pub code: &'static str,
    pub path: String,
    pub message: String,
}

impl ValidationError {
    pub fn new(code: &'static str, path: impl Into<String>, message: impl Into<String>) -> Self {
        Self {
            code,
            path: path.into(),
            message: message.into(),
        }
    }
}

impl fmt::Display for ValidationError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "[{}] {}: {}", self.code, self.path, self.message)
    }
}

/// Collection of one or more validation violations returned by spec or payload validation.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ValidationErrors {
    pub violations: Vec<ValidationError>,
}

impl ValidationErrors {
    pub fn is_empty(&self) -> bool {
        self.violations.is_empty()
    }

    pub fn len(&self) -> usize {
        self.violations.len()
    }

    pub fn has_code(&self, code: &str) -> bool {
        self.violations.iter().any(|v| v.code == code)
    }
}

impl fmt::Display for ValidationErrors {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        for (i, err) in self.violations.iter().enumerate() {
            if i > 0 {
                write!(f, "; ")?;
            }
            write!(f, "{err}")?;
        }
        Ok(())
    }
}

impl std::error::Error for ValidationErrors {}

/// Syntax error encountered while parsing `{{field}}` placeholders in a template string.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TemplateError {
    UnclosedToken,
    UnexpectedClose,
    EmptyToken,
    InvalidFieldKey(String),
}

impl fmt::Display for TemplateError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::UnclosedToken => write!(f, "unclosed '{{{{' template token"),
            Self::UnexpectedClose => write!(f, "stray '}}}}' outside template token"),
            Self::EmptyToken => write!(f, "empty '{{{{}}}}' template token"),
            Self::InvalidFieldKey(key) => {
                write!(f, "invalid template field key '{key}'")
            }
        }
    }
}

/// Returns whether `raw` is a safe slug (`[a-z][a-z0-9_-]{min-1..max-1}`, no trailing separator).
pub fn is_valid_slug(raw: &str) -> bool {
    let bytes = raw.as_bytes();
    if bytes.len() < MIN_TYPE_ID_LEN || bytes.len() > MAX_SLUG_LEN {
        return false;
    }
    if !bytes[0].is_ascii_lowercase() {
        return false;
    }
    if matches!(bytes[bytes.len() - 1], b'_' | b'-') {
        return false;
    }
    bytes
        .iter()
        .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || *b == b'_' || *b == b'-')
}

/// Returns whether `raw` is a valid snake_case field key (`[a-z][a-z0-9_]{0..63}`).
pub fn is_valid_field_key(raw: &str) -> bool {
    let bytes = raw.as_bytes();
    if bytes.is_empty() || bytes.len() > MAX_SLUG_LEN {
        return false;
    }
    if !bytes[0].is_ascii_lowercase() {
        return false;
    }
    if bytes[bytes.len() - 1] == b'_' {
        return false;
    }
    bytes
        .iter()
        .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || *b == b'_')
}

fn is_valid_icon(raw: &str) -> bool {
    let len = raw.len();
    (1..=MAX_ICON_LEN).contains(&len)
        && raw
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
}

pub(super) fn is_valid_accent_token(raw: &str) -> bool {
    let bytes = raw.as_bytes();
    !bytes.is_empty()
        && bytes.len() <= MAX_ACCENT_TOKEN_LEN
        && bytes[0].is_ascii_lowercase()
        && bytes
            .iter()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || *b == b'_' || *b == b'-')
}

pub(crate) fn is_valid_currency_code(raw: &str) -> bool {
    raw.len() == 3 && raw.bytes().all(|b| b.is_ascii_uppercase())
}

/// Extracts all `{{field_key}}` placeholders from a template string in encounter order.
pub fn extract_template_tokens(template: &str) -> Result<Vec<String>, TemplateError> {
    let mut tokens = Vec::new();
    let bytes = template.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if i + 1 < bytes.len() && bytes[i] == b'{' && bytes[i + 1] == b'{' {
            let start = i + 2;
            let mut end = start;
            let mut found = false;
            while end + 1 < bytes.len() {
                if bytes[end] == b'{' && bytes[end + 1] == b'{' {
                    return Err(TemplateError::UnclosedToken);
                }
                if bytes[end] == b'}' && bytes[end + 1] == b'}' {
                    found = true;
                    break;
                }
                end += 1;
            }
            if !found {
                return Err(TemplateError::UnclosedToken);
            }
            let inner = template[start..end].trim();
            if inner.is_empty() {
                return Err(TemplateError::EmptyToken);
            }
            if !is_valid_field_key(inner) {
                return Err(TemplateError::InvalidFieldKey(inner.to_string()));
            }
            tokens.push(inner.to_string());
            i = end + 2;
        } else if i + 1 < bytes.len() && bytes[i] == b'}' && bytes[i + 1] == b'}' {
            return Err(TemplateError::UnexpectedClose);
        } else {
            i += 1;
        }
    }
    Ok(tokens)
}

/// Deterministically validates an [`ArtifactTypeSpec`] definition.
pub fn validate_type_spec(spec: &ArtifactTypeSpec) -> Result<(), ValidationErrors> {
    let mut errors = Vec::new();

    validate_metadata(spec, &mut errors);
    let field_map = validate_fields(&spec.fields, &mut errors);
    validate_layout(
        "card_layout",
        &spec.card_layout,
        true,
        &field_map,
        &mut errors,
    );
    validate_layout(
        "detail_layout",
        &spec.detail_layout,
        false,
        &field_map,
        &mut errors,
    );
    validate_collection_views(&spec.collection_views, &field_map, &mut errors);

    if errors.is_empty() {
        Ok(())
    } else {
        Err(ValidationErrors { violations: errors })
    }
}

fn validate_metadata(spec: &ArtifactTypeSpec, errors: &mut Vec<ValidationError>) {
    if !is_valid_slug(&spec.type_id) {
        errors.push(ValidationError::new(
            "invalid_type_id",
            "type_id",
            "type_id must be a 2-64 char lowercase slug starting with a letter",
        ));
    } else if RESERVED_BUILTIN_TYPE_IDS.contains(&spec.type_id.as_str()) {
        errors.push(ValidationError::new(
            "reserved_type_id",
            "type_id",
            format!(
                "type_id '{}' conflicts with a built-in artifact kind",
                spec.type_id
            ),
        ));
    }

    let name_trimmed = spec.name.trim();
    if name_trimmed.is_empty() || name_trimmed.chars().count() > MAX_LABEL_LEN {
        errors.push(ValidationError::new(
            "invalid_name",
            "name",
            format!("name must be 1..={MAX_LABEL_LEN} non-whitespace characters"),
        ));
    }

    if spec.description.chars().count() > MAX_DESCRIPTION_LEN {
        errors.push(ValidationError::new(
            "description_too_long",
            "description",
            format!("description must be at most {MAX_DESCRIPTION_LEN} characters"),
        ));
    }

    if !is_valid_icon(&spec.icon) {
        errors.push(ValidationError::new(
            "invalid_icon",
            "icon",
            format!("icon must be 1..={MAX_ICON_LEN} safe ASCII identifier characters"),
        ));
    }

    if !is_valid_accent_token(&spec.accent_token) {
        errors.push(ValidationError::new(
            "invalid_accent_token",
            "accent_token",
            format!(
                "accent_token must be a 1..={MAX_ACCENT_TOKEN_LEN} char lowercase semantic token"
            ),
        ));
    }

    if spec.version == 0 {
        errors.push(ValidationError::new(
            "invalid_version",
            "version",
            "version must be >= 1",
        ));
    }
}

fn validate_fields<'a>(
    fields: &'a [ArtifactFieldDef],
    errors: &mut Vec<ValidationError>,
) -> HashMap<&'a str, &'a ArtifactFieldDef> {
    let mut map = HashMap::with_capacity(fields.len());
    if fields.is_empty() {
        errors.push(ValidationError::new(
            "empty_fields",
            "fields",
            "an artifact type must declare at least one field",
        ));
        return map;
    }
    if fields.len() > MAX_FIELDS {
        errors.push(ValidationError::new(
            "too_many_fields",
            "fields",
            format!("at most {MAX_FIELDS} fields are allowed"),
        ));
    }

    for (idx, field) in fields.iter().enumerate() {
        let base = format!("fields[{idx}]");
        if !is_valid_field_key(&field.key) {
            errors.push(ValidationError::new(
                "invalid_field_key",
                format!("{base}.key"),
                "field key must be a 1-64 char snake_case identifier starting with a letter",
            ));
        } else if map.insert(field.key.as_str(), field).is_some() {
            errors.push(ValidationError::new(
                "duplicate_field_key",
                format!("{base}.key"),
                format!("duplicate field key '{}'", field.key),
            ));
        }

        let label = field.label.trim();
        if label.is_empty() || label.chars().count() > MAX_LABEL_LEN {
            errors.push(ValidationError::new(
                "invalid_field_label",
                format!("{base}.label"),
                format!("label must be 1..={MAX_LABEL_LEN} characters"),
            ));
        }
        if let Some(desc) = &field.description
            && desc.chars().count() > MAX_DESCRIPTION_LEN
        {
            errors.push(ValidationError::new(
                "description_too_long",
                format!("{base}.description"),
                format!("description must be at most {MAX_DESCRIPTION_LEN} characters"),
            ));
        }
        if let Some(ph) = &field.placeholder
            && ph.chars().count() > MAX_DESCRIPTION_LEN
        {
            errors.push(ValidationError::new(
                "placeholder_too_long",
                format!("{base}.placeholder"),
                format!("placeholder must be at most {MAX_DESCRIPTION_LEN} characters"),
            ));
        }

        validate_field_kind(field, &base, errors);
        validate_field_bounds(field, &base, errors);

        if let Some(default_val) = &field.default_value
            && !default_val.is_null()
        {
            validate_field_value(field, default_val, &format!("{base}.default_value"), errors);
        }
    }
    map
}

fn validate_field_kind(field: &ArtifactFieldDef, base: &str, errors: &mut Vec<ValidationError>) {
    match &field.kind {
        ArtifactFieldKind::Enum { options } => {
            if options.is_empty() || options.len() > MAX_ENUM_OPTIONS {
                errors.push(ValidationError::new(
                    "invalid_enum_options",
                    format!("{base}.kind.options"),
                    format!("enum must declare 1..={MAX_ENUM_OPTIONS} options"),
                ));
                return;
            }
            let mut seen = HashSet::with_capacity(options.len());
            for (o_idx, opt) in options.iter().enumerate() {
                let trimmed = opt.trim();
                if trimmed.is_empty()
                    || trimmed != opt
                    || trimmed.chars().count() > MAX_ENUM_OPTION_LEN
                {
                    errors.push(ValidationError::new(
                        "invalid_enum_option",
                        format!("{base}.kind.options[{o_idx}]"),
                        format!(
                            "enum option must be trimmed and 1..={MAX_ENUM_OPTION_LEN} characters"
                        ),
                    ));
                } else if !seen.insert(trimmed) {
                    errors.push(ValidationError::new(
                        "duplicate_enum_option",
                        format!("{base}.kind.options[{o_idx}]"),
                        format!("duplicate enum option '{trimmed}'"),
                    ));
                }
            }
        }
        ArtifactFieldKind::Relation { target_type } if !is_valid_slug(target_type) => {
            errors.push(ValidationError::new(
                "invalid_relation_target",
                format!("{base}.kind.target_type"),
                "relation target_type must be a valid 2-64 char slug",
            ));
        }
        _ => {}
    }
}

fn validate_field_bounds(field: &ArtifactFieldDef, base: &str, errors: &mut Vec<ValidationError>) {
    if (field.min.is_some() || field.max.is_some()) && !field.kind.is_numeric() {
        errors.push(ValidationError::new(
            "bounds_not_numeric",
            base,
            "min/max bounds are only valid on number and currency fields",
        ));
    }
    if let Some(min) = field.min
        && !min.is_finite()
    {
        errors.push(ValidationError::new(
            "invalid_bound",
            format!("{base}.min"),
            "min must be a finite number",
        ));
    }
    if let Some(max) = field.max
        && !max.is_finite()
    {
        errors.push(ValidationError::new(
            "invalid_bound",
            format!("{base}.max"),
            "max must be a finite number",
        ));
    }
    if let (Some(min), Some(max)) = (field.min, field.max)
        && min.is_finite()
        && max.is_finite()
        && min > max
    {
        errors.push(ValidationError::new(
            "inverted_bounds",
            base,
            "min must be <= max",
        ));
    }

    if let Some(code) = &field.currency_code {
        if !matches!(field.kind, ArtifactFieldKind::Currency) {
            errors.push(ValidationError::new(
                "currency_code_wrong_kind",
                format!("{base}.currency_code"),
                "currency_code is only valid on currency fields",
            ));
        } else if !is_valid_currency_code(code) {
            errors.push(ValidationError::new(
                "invalid_currency_code",
                format!("{base}.currency_code"),
                "currency_code must be a 3-letter uppercase ISO-4217 code (e.g. USD, NOK)",
            ));
        }
    }
}
