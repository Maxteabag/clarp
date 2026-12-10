//! Built-in starter [`ArtifactTypeSpec`] templates ready for immediate use or customization.
//!
//! Includes `invoice`, `pr_review`, `workout_log`, and `incident_postmortem`, collectively
//! exercising all 13 [`ArtifactFieldKind`] variants and all 4 [`CollectionViewKind`] modes.

use serde_json::json;

use super::schema::{
    ArtifactBlockSpec, ArtifactFieldDef, ArtifactFieldKind, ArtifactTypeSpec, CollectionViewKind,
    CollectionViewSpec, KeyValueItem, MetricItem,
};

/// Canonical IDs of all built-in starter templates in deterministic display order.
pub const STARTER_TEMPLATE_IDS: [&str; 4] = [
    "invoice",
    "pr_review",
    "workout_log",
    "incident_postmortem",
];

/// Returns all built-in starter templates in deterministic order.
pub fn starter_templates() -> Vec<ArtifactTypeSpec> {
    vec![
        invoice_template(),
        pr_review_template(),
        workout_log_template(),
        incident_postmortem_template(),
    ]
}

/// Looks up a built-in starter template by `type_id`.
pub fn starter_template(type_id: &str) -> Option<ArtifactTypeSpec> {
    match type_id {
        "invoice" => Some(invoice_template()),
        "pr_review" => Some(pr_review_template()),
        "workout_log" => Some(workout_log_template()),
        "incident_postmortem" => Some(incident_postmortem_template()),
        _ => None,
    }
}

fn field(key: &str, label: &str, kind: ArtifactFieldKind, required: bool) -> ArtifactFieldDef {
    ArtifactFieldDef {
        key: key.to_string(),
        label: label.to_string(),
        kind,
        required,
        description: None,
        placeholder: None,
        default_value: None,
        min: None,
        max: None,
        currency_code: None,
    }
}

/// Starter template: `invoice` (accounts payable / client billing tracker).
pub fn invoice_template() -> ArtifactTypeSpec {
    let mut amount = field("amount", "Amount", ArtifactFieldKind::Currency, true);
    amount.min = Some(0.0);
    amount.currency_code = Some("USD".into());

    let mut status = field(
        "status",
        "Status",
        ArtifactFieldKind::Enum {
            options: vec![
                "draft".into(),
                "sent".into(),
                "paid".into(),
                "overdue".into(),
            ],
        },
        true,
    );
    status.default_value = Some(json!("draft"));

    let mut billable = field("billable", "Billable", ArtifactFieldKind::Boolean, false);
    billable.default_value = Some(json!(true));

    ArtifactTypeSpec {
        type_id: "invoice".into(),
        name: "Invoice".into(),
        description: "Track vendor or client invoices, due dates, payment status, and receipts."
            .into(),
        icon: "doc.text.fill".into(),
        accent_token: "amber".into(),
        version: 1,
        fields: vec![
            field("invoice_number", "Invoice #", ArtifactFieldKind::Text, true),
            field("vendor", "Vendor / Client", ArtifactFieldKind::Text, true),
            amount,
            status,
            field("due_date", "Due Date", ArtifactFieldKind::Date, true),
            field("paid_at", "Paid At", ArtifactFieldKind::DateTime, false),
            billable,
            field("invoice_url", "Portal URL", ArtifactFieldKind::Url, false),
            field("receipt_file", "Receipt PDF", ArtifactFieldKind::FileRef, false),
            field("tags", "Tags", ArtifactFieldKind::Tags, false),
            field("notes", "Notes", ArtifactFieldKind::Markdown, false),
        ],
        card_layout: vec![
            ArtifactBlockSpec::Header {
                title: "{{vendor}} — {{invoice_number}}".into(),
                subtitle: Some("Due {{due_date}}".into()),
                badge_field: Some("status".into()),
            },
            ArtifactBlockSpec::MetricRow {
                items: vec![
                    MetricItem {
                        label: "Amount".into(),
                        value: "{{amount}}".into(),
                        field: Some("amount".into()),
                        accent: Some("amber".into()),
                    },
                    MetricItem {
                        label: "Status".into(),
                        value: "{{status}}".into(),
                        field: Some("status".into()),
                        accent: None,
                    },
                ],
            },
            ArtifactBlockSpec::BadgeList {
                field: "tags".into(),
                label: None,
            },
        ],
        detail_layout: vec![
            ArtifactBlockSpec::Header {
                title: "Invoice {{invoice_number}}".into(),
                subtitle: Some("{{vendor}}".into()),
                badge_field: Some("status".into()),
            },
            ArtifactBlockSpec::KeyValueList {
                items: vec![
                    KeyValueItem {
                        label: "Amount".into(),
                        value: "{{amount}}".into(),
                    },
                    KeyValueItem {
                        label: "Due Date".into(),
                        value: "{{due_date}}".into(),
                    },
                    KeyValueItem {
                        label: "Paid At".into(),
                        value: "{{paid_at}}".into(),
                    },
                    KeyValueItem {
                        label: "Billable".into(),
                        value: "{{billable}}".into(),
                    },
                ],
            },
            ArtifactBlockSpec::LinkButton {
                label: "Open Invoice Portal".into(),
                field: "invoice_url".into(),
            },
            ArtifactBlockSpec::LinkButton {
                label: "View Receipt".into(),
                field: "receipt_file".into(),
            },
            ArtifactBlockSpec::Divider,
            ArtifactBlockSpec::MarkdownBody {
                field: "notes".into(),
                heading: Some("Notes".into()),
            },
        ],
        collection_views: vec![
            CollectionViewSpec {
                view_id: "all-invoices".into(),
                name: "All Invoices".into(),
                kind: CollectionViewKind::Table,
                columns: vec![
                    "invoice_number".into(),
                    "vendor".into(),
                    "amount".into(),
                    "status".into(),
                    "due_date".into(),
                ],
                group_by: None,
                date_field: None,
                sort_by: Some("due_date".into()),
                sort_descending: false,
            },
            CollectionViewSpec {
                view_id: "by-status".into(),
                name: "Payment Board".into(),
                kind: CollectionViewKind::Board,
                columns: vec!["vendor".into(), "amount".into(), "due_date".into()],
                group_by: Some("status".into()),
                date_field: None,
                sort_by: Some("due_date".into()),
                sort_descending: false,
            },
            CollectionViewSpec {
                view_id: "due-timeline".into(),
                name: "Due Timeline".into(),
                kind: CollectionViewKind::Timeline,
                columns: vec!["vendor".into(), "amount".into(), "status".into()],
                group_by: None,
                date_field: Some("due_date".into()),
                sort_by: Some("due_date".into()),
                sort_descending: false,
            },
        ],
    }
}

/// Starter template: `pr_review` (structured pull request engineering review).
pub fn pr_review_template() -> ArtifactTypeSpec {
    let mut verdict = field(
        "verdict",
        "Verdict",
        ArtifactFieldKind::Enum {
            options: vec![
                "pending".into(),
                "comment".into(),
                "request_changes".into(),
                "approve".into(),
            ],
        },
        true,
    );
    verdict.default_value = Some(json!("pending"));

    let mut risk_score = field("risk_score", "Risk Score (1-10)", ArtifactFieldKind::Number, false);
    risk_score.min = Some(1.0);
    risk_score.max = Some(10.0);

    ArtifactTypeSpec {
        type_id: "pr_review".into(),
        name: "PR Review".into(),
        description: "Capture pull request review verdicts, risk scores, checklists, and links."
            .into(),
        icon: "arrow.triangle.pull".into(),
        accent_token: "indigo".into(),
        version: 1,
        fields: vec![
            field("pr_title", "PR Title", ArtifactFieldKind::Text, true),
            field("repository", "Repository", ArtifactFieldKind::Text, true),
            field("pr_url", "Pull Request URL", ArtifactFieldKind::Url, true),
            verdict,
            risk_score,
            field("checklist", "Review Checklist", ArtifactFieldKind::Checklist, false),
            field("labels", "Labels", ArtifactFieldKind::Tags, false),
            field(
                "related_incident",
                "Related Incident",
                ArtifactFieldKind::Relation {
                    target_type: "incident_postmortem".into(),
                },
                false,
            ),
            field("summary", "Review Summary", ArtifactFieldKind::Markdown, true),
        ],
        card_layout: vec![
            ArtifactBlockSpec::Header {
                title: "{{pr_title}}".into(),
                subtitle: Some("{{repository}}".into()),
                badge_field: Some("verdict".into()),
            },
            ArtifactBlockSpec::MetricRow {
                items: vec![
                    MetricItem {
                        label: "Verdict".into(),
                        value: "{{verdict}}".into(),
                        field: Some("verdict".into()),
                        accent: Some("indigo".into()),
                    },
                    MetricItem {
                        label: "Risk".into(),
                        value: "{{risk_score}}/10".into(),
                        field: Some("risk_score".into()),
                        accent: None,
                    },
                ],
            },
            ArtifactBlockSpec::BadgeList {
                field: "labels".into(),
                label: None,
            },
        ],
        detail_layout: vec![
            ArtifactBlockSpec::Header {
                title: "{{pr_title}}".into(),
                subtitle: Some("{{repository}}".into()),
                badge_field: Some("verdict".into()),
            },
            ArtifactBlockSpec::LinkButton {
                label: "Open Pull Request".into(),
                field: "pr_url".into(),
            },
            ArtifactBlockSpec::LinkButton {
                label: "Linked Incident".into(),
                field: "related_incident".into(),
            },
            ArtifactBlockSpec::Checklist {
                field: "checklist".into(),
                heading: Some("Verification Checks".into()),
            },
            ArtifactBlockSpec::MarkdownBody {
                field: "summary".into(),
                heading: Some("Summary".into()),
            },
        ],
        collection_views: vec![
            CollectionViewSpec {
                view_id: "reviews-table".into(),
                name: "Reviews".into(),
                kind: CollectionViewKind::Table,
                columns: vec![
                    "pr_title".into(),
                    "repository".into(),
                    "verdict".into(),
                    "risk_score".into(),
                ],
                group_by: None,
                date_field: None,
                sort_by: Some("risk_score".into()),
                sort_descending: true,
            },
            CollectionViewSpec {
                view_id: "verdict-board".into(),
                name: "By Verdict".into(),
                kind: CollectionViewKind::Board,
                columns: vec!["pr_title".into(), "repository".into(), "risk_score".into()],
                group_by: Some("verdict".into()),
                date_field: None,
                sort_by: None,
                sort_descending: false,
            },
            CollectionViewSpec {
                view_id: "review-grid".into(),
                name: "Card Grid".into(),
                kind: CollectionViewKind::Grid,
                columns: vec!["pr_title".into(), "verdict".into(), "labels".into()],
                group_by: None,
                date_field: None,
                sort_by: None,
                sort_descending: false,
            },
        ],
    }
}

/// Starter template: `workout_log` (personal training session log).
pub fn workout_log_template() -> ArtifactTypeSpec {
    let mut duration = field(
        "duration_minutes",
        "Duration (min)",
        ArtifactFieldKind::Number,
        true,
    );
    duration.min = Some(1.0);
    duration.max = Some(600.0);

    let mut rpe = field("rpe", "RPE (1-10)", ArtifactFieldKind::Number, false);
    rpe.min = Some(1.0);
    rpe.max = Some(10.0);

    let mut completed = field("completed", "Completed", ArtifactFieldKind::Boolean, false);
    completed.default_value = Some(json!(true));

    ArtifactTypeSpec {
        type_id: "workout_log".into(),
        name: "Workout Log".into(),
        description: "Log strength, cardio, and recovery workouts with exercises and intensity."
            .into(),
        icon: "figure.run".into(),
        accent_token: "emerald".into(),
        version: 1,
        fields: vec![
            field("workout_name", "Workout", ArtifactFieldKind::Text, true),
            field("session_date", "Date", ArtifactFieldKind::Date, true),
            field(
                "category",
                "Category",
                ArtifactFieldKind::Enum {
                    options: vec![
                        "strength".into(),
                        "cardio".into(),
                        "mobility".into(),
                        "recovery".into(),
                    ],
                },
                true,
            ),
            duration,
            rpe,
            completed,
            field("exercises", "Exercises", ArtifactFieldKind::Checklist, false),
            field("tags", "Tags", ArtifactFieldKind::Tags, false),
            field("notes", "Session Notes", ArtifactFieldKind::Markdown, false),
        ],
        card_layout: vec![
            ArtifactBlockSpec::Header {
                title: "{{workout_name}}".into(),
                subtitle: Some("{{session_date}}".into()),
                badge_field: Some("category".into()),
            },
            ArtifactBlockSpec::MetricRow {
                items: vec![
                    MetricItem {
                        label: "Duration".into(),
                        value: "{{duration_minutes}} min".into(),
                        field: Some("duration_minutes".into()),
                        accent: Some("emerald".into()),
                    },
                    MetricItem {
                        label: "RPE".into(),
                        value: "{{rpe}}/10".into(),
                        field: Some("rpe".into()),
                        accent: None,
                    },
                ],
            },
        ],
        detail_layout: vec![
            ArtifactBlockSpec::Header {
                title: "{{workout_name}}".into(),
                subtitle: Some("{{session_date}} — {{category}}".into()),
                badge_field: Some("category".into()),
            },
            ArtifactBlockSpec::Checklist {
                field: "exercises".into(),
                heading: Some("Exercises".into()),
            },
            ArtifactBlockSpec::BadgeList {
                field: "tags".into(),
                label: Some("Focus Areas".into()),
            },
            ArtifactBlockSpec::MarkdownBody {
                field: "notes".into(),
                heading: Some("Notes".into()),
            },
        ],
        collection_views: vec![
            CollectionViewSpec {
                view_id: "sessions-table".into(),
                name: "Sessions".into(),
                kind: CollectionViewKind::Table,
                columns: vec![
                    "session_date".into(),
                    "workout_name".into(),
                    "category".into(),
                    "duration_minutes".into(),
                    "rpe".into(),
                ],
                group_by: None,
                date_field: None,
                sort_by: Some("session_date".into()),
                sort_descending: true,
            },
            CollectionViewSpec {
                view_id: "calendar-timeline".into(),
                name: "Timeline".into(),
                kind: CollectionViewKind::Timeline,
                columns: vec!["workout_name".into(), "category".into(), "duration_minutes".into()],
                group_by: None,
                date_field: Some("session_date".into()),
                sort_by: Some("session_date".into()),
                sort_descending: true,
            },
            CollectionViewSpec {
                view_id: "workout-grid".into(),
                name: "Grid".into(),
                kind: CollectionViewKind::Grid,
                columns: vec!["workout_name".into(), "category".into(), "tags".into()],
                group_by: None,
                date_field: None,
                sort_by: Some("session_date".into()),
                sort_descending: true,
            },
        ],
    }
}

/// Starter template: `incident_postmortem` (operational incident review & follow-ups).
pub fn incident_postmortem_template() -> ArtifactTypeSpec {
    let mut status = field(
        "status",
        "Status",
        ArtifactFieldKind::Enum {
            options: vec![
                "investigating".into(),
                "mitigated".into(),
                "resolved".into(),
                "closed".into(),
            ],
        },
        true,
    );
    status.default_value = Some(json!("investigating"));

    let mut customer_impact = field(
        "customer_impact",
        "Customer Impact",
        ArtifactFieldKind::Boolean,
        true,
    );
    customer_impact.default_value = Some(json!(false));

    ArtifactTypeSpec {
        type_id: "incident_postmortem".into(),
        name: "Incident Postmortem".into(),
        description: "Document incident severity, timeline, root cause, and remediation items."
            .into(),
        icon: "exclamationmark.triangle.fill".into(),
        accent_token: "rose".into(),
        version: 1,
        fields: vec![
            field("incident_title", "Incident Title", ArtifactFieldKind::Text, true),
            field(
                "severity",
                "Severity",
                ArtifactFieldKind::Enum {
                    options: vec!["sev1".into(), "sev2".into(), "sev3".into(), "sev4".into()],
                },
                true,
            ),
            status,
            field("occurred_at", "Occurred At", ArtifactFieldKind::DateTime, true),
            customer_impact,
            field("runbook_url", "Runbook URL", ArtifactFieldKind::Url, false),
            field("evidence_file", "Evidence Bundle", ArtifactFieldKind::FileRef, false),
            field("action_items", "Action Items", ArtifactFieldKind::Checklist, false),
            field("tags", "Affected Services", ArtifactFieldKind::Tags, false),
            field("root_cause", "Root Cause Analysis", ArtifactFieldKind::Markdown, true),
        ],
        card_layout: vec![
            ArtifactBlockSpec::Header {
                title: "{{incident_title}}".into(),
                subtitle: Some("Occurred {{occurred_at}}".into()),
                badge_field: Some("severity".into()),
            },
            ArtifactBlockSpec::TemplateText {
                template: "Status: {{status}}".into(),
                tone: Some("muted".into()),
            },
            ArtifactBlockSpec::BadgeList {
                field: "tags".into(),
                label: None,
            },
        ],
        detail_layout: vec![
            ArtifactBlockSpec::Header {
                title: "{{incident_title}}".into(),
                subtitle: Some("{{severity}} — {{status}}".into()),
                badge_field: Some("severity".into()),
            },
            ArtifactBlockSpec::Section {
                heading: "Incident Metadata".into(),
                blocks: vec![
                    ArtifactBlockSpec::KeyValueList {
                        items: vec![
                            KeyValueItem {
                                label: "Occurred At".into(),
                                value: "{{occurred_at}}".into(),
                            },
                            KeyValueItem {
                                label: "Customer Impact".into(),
                                value: "{{customer_impact}}".into(),
                            },
                        ],
                    },
                    ArtifactBlockSpec::LinkButton {
                        label: "Open Runbook".into(),
                        field: "runbook_url".into(),
                    },
                    ArtifactBlockSpec::LinkButton {
                        label: "Download Evidence".into(),
                        field: "evidence_file".into(),
                    },
                ],
            },
            ArtifactBlockSpec::Checklist {
                field: "action_items".into(),
                heading: Some("Remediation Action Items".into()),
            },
            ArtifactBlockSpec::MarkdownBody {
                field: "root_cause".into(),
                heading: Some("Root Cause Analysis".into()),
            },
        ],
        collection_views: vec![
            CollectionViewSpec {
                view_id: "incidents-table".into(),
                name: "All Incidents".into(),
                kind: CollectionViewKind::Table,
                columns: vec![
                    "incident_title".into(),
                    "severity".into(),
                    "status".into(),
                    "occurred_at".into(),
                ],
                group_by: None,
                date_field: None,
                sort_by: Some("occurred_at".into()),
                sort_descending: true,
            },
            CollectionViewSpec {
                view_id: "incident-board".into(),
                name: "Response Board".into(),
                kind: CollectionViewKind::Board,
                columns: vec!["incident_title".into(), "severity".into(), "occurred_at".into()],
                group_by: Some("status".into()),
                date_field: None,
                sort_by: Some("occurred_at".into()),
                sort_descending: true,
            },
            CollectionViewSpec {
                view_id: "incident-timeline".into(),
                name: "Incident Timeline".into(),
                kind: CollectionViewKind::Timeline,
                columns: vec!["incident_title".into(), "severity".into(), "status".into()],
                group_by: None,
                date_field: Some("occurred_at".into()),
                sort_by: Some("occurred_at".into()),
                sort_descending: true,
            },
        ],
    }
}
