//! Pure artifact, report, decision, and representation domain constants and field classifiers.

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::origins::connect_origins;

/// Maximum HTML page size in bytes (4 MiB).
pub const HTML_MAX_BYTES: usize = 4 * 1024 * 1024;

/// Artifact types retired from public library listings.
pub const RETIRED_ARTIFACT_TYPES: [&str; 4] = ["image", "image_gallery", "live_task", "event"];

/// Largest exact IEEE-754 integer accepted as a scalar cell value (`2^53 - 1`).
pub const SAFE_INTEGER: i64 = 9_007_199_254_740_991;

/// Payload keys promoted to top-level wire rows when they hold a JSON integer.
pub const INTEGER_FIELDS: [&str; 9] = [
    "duration_ms",
    "size_bytes",
    "row_count",
    "source_count",
    "files_changed",
    "additions",
    "deletions",
    "total_steps",
    "completed_steps",
];

/// Payload keys promoted verbatim to top-level public artifact wire rows when well-typed.
pub const PUBLIC_FIELDS: [&str; 51] = [
    "target_at",
    "url",
    "thumbnail_url",
    "mime_type",
    "file_name",
    "content",
    "source_url",
    "commit",
    "branch",
    "repository",
    "progress",
    "duration_ms",
    "size_bytes",
    "row_count",
    "source_count",
    "sources",
    "columns",
    "rows",
    "chart",
    "recipients",
    "subject",
    "starts_at",
    "ends_at",
    "time_zone",
    "location",
    "notes",
    "all_day",
    "version",
    "build",
    "environment",
    "files_changed",
    "additions",
    "deletions",
    "diff",
    "path_label",
    "artifact_ids",
    "asset_id",
    "asset_ids",
    "root",
    "relative_path",
    "provider",
    "run_id",
    "run_url",
    "workflow_name",
    "current_step",
    "conclusion",
    "total_steps",
    "completed_steps",
    "read_only",
    "connect_origins",
    "metadata",
];

/// Threshold above which list responses omit bulky HTML form pages (`content_omitted`)
/// and strip redundant `payload.content` / `payload.diff` duplicates.
pub const LIST_INLINE_CONTENT_LIMIT: usize = 4_096;

/// Threshold above which list responses cap non-`html_form` inline `content`/`diff` blobs.
pub const LIST_MAX_INLINE_TEXT_BYTES: usize = 16_384;

/// Plan history count above which default list responses omit history via `history_omitted`.
pub const LIST_PLAN_HISTORY_LIMIT: usize = 5;

/// Maximum step title characters kept in slimmed plan list rows.
pub const LIST_ITEM_TITLE_MAX_CHARS: usize = 120;

/// Maximum item detail characters kept in slimmed non-goal plan list rows.
pub const LIST_ITEM_DETAIL_MAX_CHARS: usize = 160;

/// Maximum goal outcome characters kept in slimmed plan list rows.
pub const LIST_GOAL_OUTCOME_MAX_CHARS: usize = 120;

/// Maximum continuation reason characters kept for attention/blocked/waiting goals in list rows.
pub const LIST_GOAL_REASON_MAX_CHARS: usize = 120;

/// Maximum unslimmed goal text length before a plan is treated as bulky on default lists.
pub const LIST_GOAL_BULKY_TEXT_BYTES: usize = 200;

/// Supported `?representation=` query formats for `/artifacts` and `/pinned-artifacts`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
pub enum Representation {
    #[default]
    Default,
    FlatV1,
    SummaryV1,
}

impl Representation {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Default => "",
            Self::FlatV1 => "flat-v1",
            Self::SummaryV1 => "summary-v1",
        }
    }
}

/// Validates and parses an artifact `?representation=` query value.
pub fn parse_representation(raw: Option<&str>) -> Result<Representation, &'static str> {
    match raw.unwrap_or("") {
        "" => Ok(Representation::Default),
        "flat-v1" => Ok(Representation::FlatV1),
        "summary-v1" => Ok(Representation::SummaryV1),
        _ => Err("unsupported artifact representation"),
    }
}

/// Returns whether an artifact `type` is retired from library listings.
pub fn is_retired_artifact_type(kind: &str) -> bool {
    RETIRED_ARTIFACT_TYPES.contains(&kind)
}

/// Whether `value` is a safe scalar JSON table cell (null, bool, string, or safe finite number).
pub fn scalar_value(value: &Value) -> bool {
    match value {
        Value::Null | Value::String(_) | Value::Bool(_) => true,
        Value::Number(number) => match number.as_i64() {
            Some(whole) => whole.abs() <= SAFE_INTEGER,
            None => number.as_f64().is_some_and(f64::is_finite) && !number.is_u64(),
        },
        _ => false,
    }
}

/// Whether a `chart` payload object conforms to the typed bar/line chart contract.
pub fn chart_is_typed(chart: &Value) -> bool {
    chart.is_object()
        && matches!(
            chart.get("kind").and_then(Value::as_str),
            Some("bar" | "line")
        )
        && ["category_column", "value_column"]
            .iter()
            .all(|field| chart.get(field).is_none_or(Value::is_string))
}

/// Whether a public payload field has the expected wire type to be promoted onto an artifact row.
pub fn shown_as_it_is(key: &str, value: &Value) -> bool {
    let strings = |value: &Value| {
        value
            .as_array()
            .is_some_and(|items| items.iter().all(Value::is_string))
    };
    match key {
        "progress" => value
            .as_f64()
            .is_some_and(|progress| value.is_number() && (0.0..=1.0).contains(&progress)),
        "all_day" | "read_only" => value.is_boolean(),
        "connect_origins" => connect_origins(value).is_ok(),
        "columns" | "recipients" | "artifact_ids" | "asset_ids" => strings(value),
        "rows" => value.as_array().is_some_and(|rows| {
            rows.iter().all(|row| {
                row.as_array()
                    .is_some_and(|cells| cells.iter().all(scalar_value))
            })
        }),
        "sources" => value.as_array().is_some_and(|sources| {
            sources.iter().all(|source| {
                source.is_object()
                    && source.get("title").is_some_and(Value::is_string)
                    && source.get("url").is_some_and(Value::is_string)
            })
        }),
        "chart" => chart_is_typed(value),
        "metadata" => value.is_object(),
        key if INTEGER_FIELDS.contains(&key) => value.is_i64() || value.is_u64(),
        _ => value.is_string(),
    }
}

/// Builds the two canonical notification option buttons for an approval decision card.
pub fn approval_options(yes: &str, no: &str) -> Vec<Value> {
    let or = |said: &str, otherwise: &str| match said.trim() {
        "" => otherwise.to_string(),
        said => said.to_string(),
    };
    vec![
        json!({ "id": "accepted", "label": or(yes, "Yes") }),
        json!({ "id": "rejected", "label": or(no, "No") }),
    ]
}
