//! Layout block, `{{field}}` template binding, and collection view validation for
//! [`ArtifactTypeSpec`].

use std::collections::{HashMap, HashSet};

use super::schema::{
    ArtifactBlockSpec, ArtifactFieldDef, ArtifactFieldKind, CollectionViewKind, CollectionViewSpec,
};
use super::validate::{
    ValidationError, extract_template_tokens, is_valid_accent_token, is_valid_slug,
};
use super::{
    MAX_COLLECTION_VIEWS, MAX_LABEL_LEN, MAX_LAYOUT_BLOCKS, MAX_LAYOUT_DEPTH, MAX_TEMPLATE_LEN,
};

pub(super) fn validate_layout(
    layout_name: &str,
    blocks: &[ArtifactBlockSpec],
    require_non_empty: bool,
    fields: &HashMap<&str, &ArtifactFieldDef>,
    errors: &mut Vec<ValidationError>,
) {
    if require_non_empty && blocks.is_empty() {
        errors.push(ValidationError::new(
            "empty_layout",
            layout_name,
            format!("{layout_name} must contain at least one block"),
        ));
        return;
    }
    let mut total_blocks = 0usize;
    validate_blocks_rec(layout_name, blocks, 1, &mut total_blocks, fields, errors);
    if total_blocks > MAX_LAYOUT_BLOCKS {
        errors.push(ValidationError::new(
            "too_many_blocks",
            layout_name,
            format!("{layout_name} exceeds maximum of {MAX_LAYOUT_BLOCKS} blocks"),
        ));
    }
}

fn validate_blocks_rec(
    prefix: &str,
    blocks: &[ArtifactBlockSpec],
    depth: usize,
    total_blocks: &mut usize,
    fields: &HashMap<&str, &ArtifactFieldDef>,
    errors: &mut Vec<ValidationError>,
) {
    if depth > MAX_LAYOUT_DEPTH {
        errors.push(ValidationError::new(
            "layout_depth_exceeded",
            prefix,
            format!("layout section nesting exceeds maximum depth of {MAX_LAYOUT_DEPTH}"),
        ));
        return;
    }

    for (idx, block) in blocks.iter().enumerate() {
        *total_blocks += 1;
        let path = format!("{prefix}[{idx}]");
        match block {
            ArtifactBlockSpec::Header {
                title,
                subtitle,
                badge_field,
            } => {
                validate_template_binding(title, &format!("{path}.title"), true, fields, errors);
                if let Some(sub) = subtitle {
                    validate_template_binding(
                        sub,
                        &format!("{path}.subtitle"),
                        false,
                        fields,
                        errors,
                    );
                }
                if let Some(bf) = badge_field {
                    require_field_ref(bf, &format!("{path}.badge_field"), fields, errors);
                }
            }
            ArtifactBlockSpec::MetricRow { items } => {
                if items.is_empty() || items.len() > 6 {
                    errors.push(ValidationError::new(
                        "invalid_metric_row",
                        format!("{path}.items"),
                        "metric_row must contain 1..=6 items",
                    ));
                }
                for (m_idx, item) in items.iter().enumerate() {
                    let mp = format!("{path}.items[{m_idx}]");
                    if item.label.trim().is_empty() || item.label.chars().count() > MAX_LABEL_LEN {
                        errors.push(ValidationError::new(
                            "invalid_block_label",
                            format!("{mp}.label"),
                            format!("metric label must be 1..={MAX_LABEL_LEN} characters"),
                        ));
                    }
                    validate_template_binding(
                        &item.value,
                        &format!("{mp}.value"),
                        true,
                        fields,
                        errors,
                    );
                    if let Some(f) = &item.field {
                        require_field_ref(f, &format!("{mp}.field"), fields, errors);
                    }
                    if let Some(accent) = &item.accent
                        && !is_valid_accent_token(accent)
                    {
                        errors.push(ValidationError::new(
                            "invalid_accent_token",
                            format!("{mp}.accent"),
                            "metric accent must be a valid semantic color token",
                        ));
                    }
                }
            }
            ArtifactBlockSpec::BadgeList { field, .. } => {
                if let Some(def) = require_field_ref(field, &format!("{path}.field"), fields, errors)
                    && !matches!(
                        def.kind,
                        ArtifactFieldKind::Tags
                            | ArtifactFieldKind::Enum { .. }
                            | ArtifactFieldKind::Text
                            | ArtifactFieldKind::Boolean
                    )
                {
                    errors.push(ValidationError::new(
                        "incompatible_block_field",
                        format!("{path}.field"),
                        format!(
                            "badge_list cannot bind to {} field '{}'",
                            def.kind.kind_name(),
                            field
                        ),
                    ));
                }
            }
            ArtifactBlockSpec::KeyValueList { items } => {
                if items.is_empty() || items.len() > 24 {
                    errors.push(ValidationError::new(
                        "invalid_key_value_list",
                        format!("{path}.items"),
                        "key_value_list must contain 1..=24 items",
                    ));
                }
                for (kv_idx, item) in items.iter().enumerate() {
                    let kvp = format!("{path}.items[{kv_idx}]");
                    if item.label.trim().is_empty() || item.label.chars().count() > MAX_LABEL_LEN {
                        errors.push(ValidationError::new(
                            "invalid_block_label",
                            format!("{kvp}.label"),
                            format!("key_value label must be 1..={MAX_LABEL_LEN} characters"),
                        ));
                    }
                    validate_template_binding(
                        &item.value,
                        &format!("{kvp}.value"),
                        true,
                        fields,
                        errors,
                    );
                }
            }
            ArtifactBlockSpec::MarkdownBody { field, .. } => {
                if let Some(def) = require_field_ref(field, &format!("{path}.field"), fields, errors)
                    && !matches!(def.kind, ArtifactFieldKind::Markdown | ArtifactFieldKind::Text)
                {
                    errors.push(ValidationError::new(
                        "incompatible_block_field",
                        format!("{path}.field"),
                        format!(
                            "markdown_body requires a markdown or text field, got {}",
                            def.kind.kind_name()
                        ),
                    ));
                }
            }
            ArtifactBlockSpec::Checklist { field, .. } => {
                if let Some(def) = require_field_ref(field, &format!("{path}.field"), fields, errors)
                    && !matches!(def.kind, ArtifactFieldKind::Checklist)
                {
                    errors.push(ValidationError::new(
                        "incompatible_block_field",
                        format!("{path}.field"),
                        format!(
                            "checklist block requires a checklist field, got {}",
                            def.kind.kind_name()
                        ),
                    ));
                }
            }
            ArtifactBlockSpec::LinkButton { label, field } => {
                if label.trim().is_empty() || label.chars().count() > MAX_LABEL_LEN {
                    errors.push(ValidationError::new(
                        "invalid_block_label",
                        format!("{path}.label"),
                        format!("link_button label must be 1..={MAX_LABEL_LEN} characters"),
                    ));
                }
                if let Some(def) = require_field_ref(field, &format!("{path}.field"), fields, errors)
                    && !matches!(
                        def.kind,
                        ArtifactFieldKind::Url
                            | ArtifactFieldKind::FileRef
                            | ArtifactFieldKind::Relation { .. }
                    )
                {
                    errors.push(ValidationError::new(
                        "incompatible_block_field",
                        format!("{path}.field"),
                        format!(
                            "link_button requires url, file_ref, or relation field, got {}",
                            def.kind.kind_name()
                        ),
                    ));
                }
            }
            ArtifactBlockSpec::TemplateText { template, .. } => {
                validate_template_binding(
                    template,
                    &format!("{path}.template"),
                    true,
                    fields,
                    errors,
                );
            }
            ArtifactBlockSpec::Divider => {}
            ArtifactBlockSpec::Section { heading, blocks } => {
                if heading.trim().is_empty() || heading.chars().count() > MAX_LABEL_LEN {
                    errors.push(ValidationError::new(
                        "invalid_block_label",
                        format!("{path}.heading"),
                        format!("section heading must be 1..={MAX_LABEL_LEN} characters"),
                    ));
                }
                if blocks.is_empty() {
                    errors.push(ValidationError::new(
                        "empty_section",
                        format!("{path}.blocks"),
                        "section must contain at least one child block",
                    ));
                } else {
                    validate_blocks_rec(
                        &format!("{path}.blocks"),
                        blocks,
                        depth + 1,
                        total_blocks,
                        fields,
                        errors,
                    );
                }
            }
        }
    }
}

fn require_field_ref<'a>(
    field_key: &str,
    path: &str,
    fields: &HashMap<&'a str, &'a ArtifactFieldDef>,
    errors: &mut Vec<ValidationError>,
) -> Option<&'a ArtifactFieldDef> {
    match fields.get(field_key) {
        Some(def) => Some(*def),
        None => {
            errors.push(ValidationError::new(
                "unknown_field_ref",
                path,
                format!("references unknown field '{field_key}'"),
            ));
            None
        }
    }
}

fn validate_template_binding(
    template: &str,
    path: &str,
    require_non_empty: bool,
    fields: &HashMap<&str, &ArtifactFieldDef>,
    errors: &mut Vec<ValidationError>,
) {
    if require_non_empty && template.trim().is_empty() {
        errors.push(ValidationError::new(
            "empty_template",
            path,
            "template string cannot be empty",
        ));
        return;
    }
    if template.chars().count() > MAX_TEMPLATE_LEN {
        errors.push(ValidationError::new(
            "template_too_long",
            path,
            format!("template exceeds maximum length of {MAX_TEMPLATE_LEN} characters"),
        ));
        return;
    }
    match extract_template_tokens(template) {
        Ok(tokens) => {
            for token in tokens {
                if !fields.contains_key(token.as_str()) {
                    errors.push(ValidationError::new(
                        "unknown_template_token",
                        path,
                        format!("template token '{{{{{token}}}}}' does not match any declared field"),
                    ));
                }
            }
        }
        Err(err) => {
            errors.push(ValidationError::new(
                "invalid_template_syntax",
                path,
                err.to_string(),
            ));
        }
    }
}

pub(super) fn validate_collection_views(
    views: &[CollectionViewSpec],
    fields: &HashMap<&str, &ArtifactFieldDef>,
    errors: &mut Vec<ValidationError>,
) {
    if views.len() > MAX_COLLECTION_VIEWS {
        errors.push(ValidationError::new(
            "too_many_views",
            "collection_views",
            format!("at most {MAX_COLLECTION_VIEWS} collection views are allowed"),
        ));
    }

    let mut seen_ids = HashSet::with_capacity(views.len());
    for (idx, view) in views.iter().enumerate() {
        let base = format!("collection_views[{idx}]");
        if !is_valid_slug(&view.view_id) {
            errors.push(ValidationError::new(
                "invalid_view_id",
                format!("{base}.view_id"),
                "view_id must be a valid 2-64 char slug",
            ));
        } else if !seen_ids.insert(view.view_id.as_str()) {
            errors.push(ValidationError::new(
                "duplicate_view_id",
                format!("{base}.view_id"),
                format!("duplicate view_id '{}'", view.view_id),
            ));
        }

        let name = view.name.trim();
        if name.is_empty() || name.chars().count() > MAX_LABEL_LEN {
            errors.push(ValidationError::new(
                "invalid_view_name",
                format!("{base}.name"),
                format!("view name must be 1..={MAX_LABEL_LEN} characters"),
            ));
        }

        if view.kind == CollectionViewKind::Table && view.columns.is_empty() {
            errors.push(ValidationError::new(
                "empty_table_columns",
                format!("{base}.columns"),
                "table view must declare at least one column",
            ));
        }
        for (c_idx, col) in view.columns.iter().enumerate() {
            require_field_ref(col, &format!("{base}.columns[{c_idx}]"), fields, errors);
        }

        if let Some(sort) = &view.sort_by {
            require_field_ref(sort, &format!("{base}.sort_by"), fields, errors);
        }

        match view.kind {
            CollectionViewKind::Board => match &view.group_by {
                Some(gb) => {
                    if let Some(def) =
                        require_field_ref(gb, &format!("{base}.group_by"), fields, errors)
                        && !matches!(
                            def.kind,
                            ArtifactFieldKind::Enum { .. } | ArtifactFieldKind::Boolean
                        )
                    {
                        errors.push(ValidationError::new(
                            "invalid_board_group_by",
                            format!("{base}.group_by"),
                            format!(
                                "board group_by must reference an enum or boolean field, got {}",
                                def.kind.kind_name()
                            ),
                        ));
                    }
                }
                None => errors.push(ValidationError::new(
                    "missing_board_group_by",
                    format!("{base}.group_by"),
                    "board view requires a group_by field",
                )),
            },
            CollectionViewKind::Timeline => match &view.date_field {
                Some(df) => {
                    if let Some(def) =
                        require_field_ref(df, &format!("{base}.date_field"), fields, errors)
                        && !matches!(
                            def.kind,
                            ArtifactFieldKind::Date | ArtifactFieldKind::DateTime
                        )
                    {
                        errors.push(ValidationError::new(
                            "invalid_timeline_date_field",
                            format!("{base}.date_field"),
                            format!(
                                "timeline date_field must reference a date or date_time field, got {}",
                                def.kind.kind_name()
                            ),
                        ));
                    }
                }
                None => errors.push(ValidationError::new(
                    "missing_timeline_date_field",
                    format!("{base}.date_field"),
                    "timeline view requires a date_field",
                )),
            },
            CollectionViewKind::Table | CollectionViewKind::Grid => {
                if let Some(gb) = &view.group_by {
                    require_field_ref(gb, &format!("{base}.group_by"), fields, errors);
                }
                if let Some(df) = &view.date_field {
                    require_field_ref(df, &format!("{base}.date_field"), fields, errors);
                }
            }
        }
    }
}
