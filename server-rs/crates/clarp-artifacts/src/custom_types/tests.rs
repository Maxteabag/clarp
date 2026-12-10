use serde_json::{Value, json};

use super::{
    ArtifactBlockSpec, ArtifactFieldDef, ArtifactFieldKind, ArtifactTypeSpec, CollectionViewKind,
    CollectionViewSpec, MAX_FIELDS, RESERVED_BUILTIN_TYPE_IDS, STARTER_TEMPLATE_IDS, TemplateError,
    extract_template_tokens, is_valid_slug, project_create_form, starter_template,
    starter_templates, validate_instance_payload, validate_type_spec,
};

fn minimal_valid_spec() -> ArtifactTypeSpec {
    ArtifactTypeSpec {
        type_id: "book_note".into(),
        name: "Book Note".into(),
        description: "Reading highlights".into(),
        icon: "book.fill".into(),
        accent_token: "teal".into(),
        version: 1,
        fields: vec![
            ArtifactFieldDef {
                key: "title".into(),
                label: "Title".into(),
                kind: ArtifactFieldKind::Text,
                required: true,
                description: None,
                placeholder: Some("Enter book title".into()),
                default_value: None,
                min: None,
                max: None,
                currency_code: None,
            },
            ArtifactFieldDef {
                key: "rating".into(),
                label: "Rating".into(),
                kind: ArtifactFieldKind::Number,
                required: false,
                description: None,
                placeholder: None,
                default_value: Some(json!(5)),
                min: Some(1.0),
                max: Some(5.0),
                currency_code: None,
            },
        ],
        card_layout: vec![ArtifactBlockSpec::Header {
            title: "{{title}}".into(),
            subtitle: Some("Rated {{rating}}/5".into()),
            badge_field: None,
        }],
        detail_layout: vec![ArtifactBlockSpec::MarkdownBody {
            field: "title".into(),
            heading: Some("Title".into()),
        }],
        collection_views: vec![CollectionViewSpec {
            view_id: "all-books".into(),
            name: "All Books".into(),
            kind: CollectionViewKind::Table,
            columns: vec!["title".into(), "rating".into()],
            group_by: None,
            date_field: None,
            sort_by: Some("rating".into()),
            sort_descending: true,
        }],
    }
}

#[test]
fn starter_templates_all_validate_and_round_trip_json() {
    let templates = starter_templates();
    assert_eq!(templates.len(), STARTER_TEMPLATE_IDS.len());
    for expected_id in STARTER_TEMPLATE_IDS {
        let looked_up = starter_template(expected_id).expect("starter template must exist");
        assert_eq!(looked_up.type_id, expected_id);
        validate_type_spec(&looked_up).unwrap_or_else(|err| {
            panic!("starter template '{expected_id}' failed validation: {err}");
        });
        let encoded = serde_json::to_string(&looked_up).unwrap();
        let decoded: ArtifactTypeSpec = serde_json::from_str(&encoded).unwrap();
        assert_eq!(decoded, looked_up);
    }
    assert!(starter_template("does_not_exist").is_none());
}

#[test]
fn type_id_slug_and_reserved_builtin_guards_are_enforced() {
    assert!(is_valid_slug("invoice"));
    assert!(is_valid_slug("pr_review-2"));
    assert!(!is_valid_slug("a"));
    assert!(!is_valid_slug("UpperCase"));
    assert!(!is_valid_slug("1starts_with_digit"));
    assert!(!is_valid_slug("trailing_"));
    assert!(!is_valid_slug("../escape"));

    let mut bad_slug = minimal_valid_spec();
    bad_slug.type_id = "Bad ID!".into();
    let err = validate_type_spec(&bad_slug).unwrap_err();
    assert!(err.has_code("invalid_type_id"));

    for reserved in RESERVED_BUILTIN_TYPE_IDS {
        let mut spec = minimal_valid_spec();
        spec.type_id = reserved.into();
        let err = validate_type_spec(&spec).unwrap_err();
        assert!(
            err.has_code("reserved_type_id"),
            "expected reserved_type_id for '{reserved}'"
        );
    }
}

#[test]
fn spec_metadata_version_icon_and_accent_validation() {
    let mut spec = minimal_valid_spec();
    spec.name = "   ".into();
    spec.icon = "bad icon / with spaces".into();
    spec.accent_token = "red; background:url(x)".into();
    spec.version = 0;

    let err = validate_type_spec(&spec).unwrap_err();
    assert!(err.has_code("invalid_name"));
    assert!(err.has_code("invalid_icon"));
    assert!(err.has_code("invalid_accent_token"));
    assert!(err.has_code("invalid_version"));
}

#[test]
fn template_token_extraction_parses_valid_and_rejects_malformed_syntax() {
    assert_eq!(
        extract_template_tokens("Invoice {{invoice_number}} for {{ vendor }}").unwrap(),
        vec!["invoice_number", "vendor"]
    );
    assert_eq!(extract_template_tokens("Static text only").unwrap(), Vec::<String>::new());
    assert_eq!(
        extract_template_tokens("Unclosed {{vendor").unwrap_err(),
        TemplateError::UnclosedToken
    );
    assert_eq!(
        extract_template_tokens("Stray close }}").unwrap_err(),
        TemplateError::UnexpectedClose
    );
    assert_eq!(
        extract_template_tokens("Empty {{   }}").unwrap_err(),
        TemplateError::EmptyToken
    );
    assert_eq!(
        extract_template_tokens("Nested {{a{{b}}}}").unwrap_err(),
        TemplateError::UnclosedToken
    );
    assert!(matches!(
        extract_template_tokens("Invalid {{Bad-Key}}"),
        Err(TemplateError::InvalidFieldKey(_))
    ));
}

#[test]
fn layout_template_tokens_and_block_field_bindings_are_checked() {
    let mut spec = minimal_valid_spec();
    spec.card_layout = vec![
        ArtifactBlockSpec::Header {
            title: "{{missing_field}}".into(),
            subtitle: Some("Broken {{unclosed".into()),
            badge_field: Some("ghost_badge".into()),
        },
        ArtifactBlockSpec::Checklist {
            field: "rating".into(),
            heading: None,
        },
        ArtifactBlockSpec::LinkButton {
            label: "Open".into(),
            field: "title".into(),
        },
    ];

    let err = validate_type_spec(&spec).unwrap_err();
    assert!(err.has_code("unknown_template_token"));
    assert!(err.has_code("invalid_template_syntax"));
    assert!(err.has_code("unknown_field_ref"));
    assert!(err.has_code("incompatible_block_field"));
}

#[test]
fn layout_section_nesting_depth_and_field_count_limits_are_enforced() {
    let mut deep = minimal_valid_spec();
    deep.detail_layout = vec![ArtifactBlockSpec::Section {
        heading: "L1".into(),
        blocks: vec![ArtifactBlockSpec::Section {
            heading: "L2".into(),
            blocks: vec![ArtifactBlockSpec::Section {
                heading: "L3".into(),
                blocks: vec![ArtifactBlockSpec::Divider],
            }],
        }],
    }];
    let err = validate_type_spec(&deep).unwrap_err();
    assert!(err.has_code("layout_depth_exceeded"));

    let mut too_many = minimal_valid_spec();
    too_many.fields = (0..=MAX_FIELDS)
        .map(|i| ArtifactFieldDef {
            key: format!("f_{i}"),
            label: format!("Field {i}"),
            kind: ArtifactFieldKind::Text,
            required: false,
            description: None,
            placeholder: None,
            default_value: None,
            min: None,
            max: None,
            currency_code: None,
        })
        .collect();
    too_many.card_layout = vec![ArtifactBlockSpec::TemplateText {
        template: "{{f_0}}".into(),
        tone: None,
    }];
    too_many.detail_layout = vec![];
    too_many.collection_views = vec![];
    let err = validate_type_spec(&too_many).unwrap_err();
    assert!(err.has_code("too_many_fields"));
}

#[test]
fn duplicate_field_keys_inverted_bounds_and_invalid_defaults_fail_spec_validation() {
    let mut spec = minimal_valid_spec();
    spec.fields.push(spec.fields[0].clone());
    spec.fields[1].min = Some(10.0);
    spec.fields[1].max = Some(2.0);
    spec.fields[1].default_value = Some(json!("not-a-number"));

    let err = validate_type_spec(&spec).unwrap_err();
    assert!(err.has_code("duplicate_field_key"));
    assert!(err.has_code("inverted_bounds"));
    assert!(err.has_code("invalid_field_type"));
}

#[test]
fn collection_views_validate_board_timeline_table_and_unique_ids() {
    let mut spec = minimal_valid_spec();
    spec.collection_views = vec![
        CollectionViewSpec {
            view_id: "board-bad".into(),
            name: "Board".into(),
            kind: CollectionViewKind::Board,
            columns: vec!["title".into()],
            group_by: Some("rating".into()), // Number cannot group a board
            date_field: None,
            sort_by: None,
            sort_descending: false,
        },
        CollectionViewSpec {
            view_id: "timeline-missing".into(),
            name: "Timeline".into(),
            kind: CollectionViewKind::Timeline,
            columns: vec![],
            group_by: None,
            date_field: None,
            sort_by: None,
            sort_descending: false,
        },
        CollectionViewSpec {
            view_id: "board-bad".into(), // Duplicate view_id + empty table columns
            name: "Empty Table".into(),
            kind: CollectionViewKind::Table,
            columns: vec![],
            group_by: None,
            date_field: None,
            sort_by: Some("unknown_col".into()),
            sort_descending: false,
        },
    ];

    let err = validate_type_spec(&spec).unwrap_err();
    assert!(err.has_code("invalid_board_group_by"));
    assert!(err.has_code("missing_timeline_date_field"));
    assert!(err.has_code("duplicate_view_id"));
    assert!(err.has_code("empty_table_columns"));
    assert!(err.has_code("unknown_field_ref"));
}

#[test]
fn invoice_instance_payload_accepts_valid_values_and_enforces_currency_and_dates() {
    let spec = starter_template("invoice").unwrap();

    let valid = json!({
        "invoice_number": "INV-2026-0042",
        "vendor": "Nordic Cloud AS",
        "amount": { "amount": 1499.50, "currency": "USD" },
        "status": "paid",
        "due_date": "2026-02-28",
        "paid_at": "2026-02-20T14:35:00+01:00",
        "billable": true,
        "invoice_url": "https://billing.example.com/inv/42",
        "receipt_file": { "asset_id": "asset-pdf-42", "file_name": "inv42.pdf" },
        "tags": ["cloud", "q1"],
        "notes": "## Paid via wire transfer"
    });
    validate_instance_payload(&spec, &valid).unwrap();

    // Leap year valid date vs invalid Feb 29 on non-leap year.
    let mut leap_ok = valid.clone();
    leap_ok["due_date"] = json!("2024-02-29");
    validate_instance_payload(&spec, &leap_ok).unwrap();

    let mut invalid = valid;
    invalid["due_date"] = json!("2026-02-29");
    invalid["paid_at"] = json!("2026-02-20 14:35:00");
    invalid["amount"] = json!({ "amount": -5.0, "currency": "EUR" });
    invalid["status"] = json!("cancelled");
    invalid["extra_unregistered"] = json!(true);

    let err = validate_instance_payload(&spec, &invalid).unwrap_err();
    assert!(err.has_code("invalid_date"));
    assert!(err.has_code("invalid_datetime"));
    assert!(err.has_code("number_below_min"));
    assert!(err.has_code("currency_code_mismatch"));
    assert!(err.has_code("invalid_enum_value"));
    assert!(err.has_code("unknown_field"));
}

#[test]
fn pr_review_and_incident_payloads_validate_checklists_relations_urls_and_file_refs() {
    let pr_spec = starter_template("pr_review").unwrap();
    let valid_pr = json!({
        "pr_title": "Add custom artifact types",
        "repository": "clarp",
        "pr_url": "https://github.com/Maxteabag/clarp/pull/999",
        "verdict": "approve",
        "risk_score": 3,
        "checklist": [
            { "id": "c1", "label": "Clippy clean", "checked": true },
            { "label": "Contract tests pass", "checked": true }
        ],
        "labels": ["architecture", "artifacts"],
        "related_incident": "art-inc-001",
        "summary": "Clean modular implementation."
    });
    validate_instance_payload(&pr_spec, &valid_pr).unwrap();

    let bad_pr = json!({
        "pr_title": "   ",
        "repository": "clarp",
        "pr_url": "javascript:alert(1)",
        "verdict": "approve",
        "risk_score": 99,
        "checklist": [{ "label": "", "checked": "yes" }],
        "labels": ["dup", "dup"],
        "related_incident": "bad id with space",
        "summary": "ok"
    });
    let err = validate_instance_payload(&pr_spec, &bad_pr).unwrap_err();
    assert!(err.has_code("empty_required_string"));
    assert!(err.has_code("invalid_url"));
    assert!(err.has_code("number_above_max"));
    assert!(err.has_code("invalid_checklist_item"));
    assert!(err.has_code("duplicate_tag"));
    assert!(err.has_code("invalid_relation_value"));

    // FileRef rejects path traversal.
    let inc_spec = starter_template("incident_postmortem").unwrap();
    let bad_file = json!({
        "incident_title": "Outage",
        "severity": "sev1",
        "status": "mitigated",
        "occurred_at": "2026-12-10T04:00:00Z",
        "customer_impact": true,
        "evidence_file": "../../etc/passwd",
        "root_cause": "Config drift"
    });
    let err = validate_instance_payload(&inc_spec, &bad_file).unwrap_err();
    assert!(err.has_code("invalid_file_ref"));
}

#[test]
fn missing_required_fields_and_non_object_payloads_are_rejected() {
    let spec = starter_template("workout_log").unwrap();

    let non_obj_err = validate_instance_payload(&spec, &json!(["not", "an", "object"])).unwrap_err();
    assert!(non_obj_err.has_code("payload_not_object"));

    let empty_err = validate_instance_payload(&spec, &json!({})).unwrap_err();
    assert!(empty_err.has_code("missing_required_field"));
    assert_eq!(empty_err.len(), 4); // workout_name, session_date, category, duration_minutes
}

#[test]
fn project_create_form_emits_controls_sections_constraints_and_defaults() {
    let spec = starter_template("invoice").unwrap();
    let form = project_create_form(&spec);

    assert_eq!(form["schema_version"], 1);
    assert_eq!(form["type_id"], "invoice");
    assert_eq!(form["type_version"], 1);
    assert_eq!(form["title"], "New Invoice");
    assert_eq!(form["submit_label"], "Create Invoice");
    assert_eq!(form["accent_token"], "amber");

    let fields = form["fields"].as_array().unwrap();
    assert_eq!(fields.len(), spec.fields.len());

    let find_field = |k: &str| -> &Value {
        fields.iter().find(|f| f["key"] == k).expect("field present")
    };
    assert_eq!(find_field("amount")["control"], "currency_input");
    assert_eq!(find_field("amount")["constraints"]["currency_code"], "USD");
    assert_eq!(find_field("status")["control"], "select");
    assert_eq!(
        find_field("status")["constraints"]["options"],
        json!(["draft", "sent", "paid", "overdue"])
    );
    assert_eq!(find_field("due_date")["control"], "date_picker");
    assert_eq!(find_field("paid_at")["control"], "datetime_picker");
    assert_eq!(find_field("receipt_file")["control"], "file_picker");
    assert_eq!(find_field("notes")["control"], "markdown_editor");

    assert_eq!(form["initial_values"]["status"], "draft");
    assert_eq!(form["initial_values"]["billable"], true);

    let sections = form["sections"].as_array().unwrap();
    assert_eq!(sections.len(), 2);
    assert_eq!(sections[0]["id"], "primary");
    assert_eq!(sections[1]["id"], "optional");
}

#[test]
fn enum_and_relation_spec_validation_rejects_empty_duplicate_or_invalid_targets() {
    let mut spec = minimal_valid_spec();
    spec.fields.push(ArtifactFieldDef {
        key: "bad_enum".into(),
        label: "Bad Enum".into(),
        kind: ArtifactFieldKind::Enum {
            options: vec!["open".into(), "open".into(), " ".into()],
        },
        required: false,
        description: None,
        placeholder: None,
        default_value: None,
        min: None,
        max: None,
        currency_code: None,
    });
    spec.fields.push(ArtifactFieldDef {
        key: "bad_rel".into(),
        label: "Bad Relation".into(),
        kind: ArtifactFieldKind::Relation {
            target_type: "NOT A SLUG".into(),
        },
        required: false,
        description: None,
        placeholder: None,
        default_value: None,
        min: None,
        max: None,
        currency_code: None,
    });

    let err = validate_type_spec(&spec).unwrap_err();
    assert!(err.has_code("duplicate_enum_option"));
    assert!(err.has_code("invalid_enum_option"));
    assert!(err.has_code("invalid_relation_target"));
}

#[test]
fn project_create_form_maps_every_field_kind_across_all_starter_templates() {
    let mut seen_controls = std::collections::HashSet::new();
    for spec in starter_templates() {
        let form = project_create_form(&spec);
        assert_eq!(form["type_id"], spec.type_id);
        let fields = form["fields"].as_array().unwrap();
        assert_eq!(fields.len(), spec.fields.len());
        for f in fields {
            let ctrl = f["control"].as_str().unwrap();
            seen_controls.insert(ctrl.to_string());
        }
    }
    for expected in [
        "text_input",
        "markdown_editor",
        "number_input",
        "currency_input",
        "date_picker",
        "datetime_picker",
        "select",
        "tag_input",
        "toggle",
        "url_input",
        "file_picker",
        "checklist_editor",
        "relation_picker",
    ] {
        assert!(
            seen_controls.contains(expected),
            "expected starter templates to exercise form control '{expected}'"
        );
    }
}
