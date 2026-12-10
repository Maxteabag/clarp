//! Automatic quick-create form projection for any [`ArtifactTypeSpec`].
//!
//! Projects a declarative artifact schema into a platform-neutral native create/edit sheet
//! descriptor consumable by iOS, Android, and Desktop clients without hand-authored form code.

use serde_json::{Map, Value, json};

use super::schema::{ArtifactFieldDef, ArtifactFieldKind, ArtifactTypeSpec};

/// Returns the native UI control identifier recommended for a given [`ArtifactFieldKind`].
pub const fn control_for_kind(kind: &ArtifactFieldKind) -> &'static str {
    match kind {
        ArtifactFieldKind::Text => "text_input",
        ArtifactFieldKind::Markdown => "markdown_editor",
        ArtifactFieldKind::Number => "number_input",
        ArtifactFieldKind::Currency => "currency_input",
        ArtifactFieldKind::Date => "date_picker",
        ArtifactFieldKind::DateTime => "datetime_picker",
        ArtifactFieldKind::Enum { .. } => "select",
        ArtifactFieldKind::Tags => "tag_input",
        ArtifactFieldKind::Boolean => "toggle",
        ArtifactFieldKind::Url => "url_input",
        ArtifactFieldKind::FileRef => "file_picker",
        ArtifactFieldKind::Checklist => "checklist_editor",
        ArtifactFieldKind::Relation { .. } => "relation_picker",
    }
}

/// Projects an [`ArtifactTypeSpec`] into a self-describing quick-create form JSON descriptor.
///
/// The returned JSON object contains form chrome (`title`, `icon`, `accent_token`,
/// `submit_label`), ordered typed `fields` with native control hints and constraints,
/// `sections` splitting required fields from optional details, and `initial_values`
/// pre-populated from field defaults.
pub fn project_create_form(spec: &ArtifactTypeSpec) -> Value {
    let mut fields = Vec::with_capacity(spec.fields.len());
    let mut required_keys = Vec::new();
    let mut optional_keys = Vec::new();
    let mut initial_values = Map::new();

    for field in &spec.fields {
        fields.push(project_field(field));
        if field.required {
            required_keys.push(Value::String(field.key.clone()));
        } else {
            optional_keys.push(Value::String(field.key.clone()));
        }
        if let Some(default_val) = &field.default_value {
            initial_values.insert(field.key.clone(), default_val.clone());
        }
    }

    let mut sections = Vec::new();
    if !required_keys.is_empty() {
        sections.push(json!({
            "id": "primary",
            "title": "Details",
            "field_keys": required_keys,
        }));
    }
    if !optional_keys.is_empty() {
        sections.push(json!({
            "id": "optional",
            "title": "Additional Fields",
            "field_keys": optional_keys,
        }));
    }

    json!({
        "schema_version": 1,
        "type_id": spec.type_id,
        "type_version": spec.version,
        "title": format!("New {}", spec.name),
        "description": spec.description,
        "icon": spec.icon,
        "accent_token": spec.accent_token,
        "submit_label": format!("Create {}", spec.name),
        "fields": fields,
        "sections": sections,
        "initial_values": Value::Object(initial_values),
    })
}

fn project_field(field: &ArtifactFieldDef) -> Value {
    let mut map = Map::new();
    map.insert("key".into(), Value::String(field.key.clone()));
    map.insert("label".into(), Value::String(field.label.clone()));
    map.insert("required".into(), Value::Bool(field.required));
    map.insert(
        "field_kind".into(),
        Value::String(field.kind.kind_name().to_string()),
    );
    map.insert(
        "control".into(),
        Value::String(control_for_kind(&field.kind).to_string()),
    );

    if let Some(description) = &field.description {
        map.insert("description".into(), Value::String(description.clone()));
    }
    if let Some(placeholder) = &field.placeholder {
        map.insert("placeholder".into(), Value::String(placeholder.clone()));
    }
    if let Some(default_value) = &field.default_value {
        map.insert("default_value".into(), default_value.clone());
    }

    let mut constraints = Map::new();
    if let Some(min) = field.min {
        constraints.insert("min".into(), json!(min));
    }
    if let Some(max) = field.max {
        constraints.insert("max".into(), json!(max));
    }
    if let Some(code) = &field.currency_code {
        constraints.insert("currency_code".into(), Value::String(code.clone()));
    }
    match &field.kind {
        ArtifactFieldKind::Enum { options } => {
            constraints.insert(
                "options".into(),
                Value::Array(options.iter().cloned().map(Value::String).collect()),
            );
        }
        ArtifactFieldKind::Relation { target_type } => {
            constraints.insert("target_type".into(), Value::String(target_type.clone()));
        }
        _ => {}
    }
    if !constraints.is_empty() {
        map.insert("constraints".into(), Value::Object(constraints));
    }

    Value::Object(map)
}
