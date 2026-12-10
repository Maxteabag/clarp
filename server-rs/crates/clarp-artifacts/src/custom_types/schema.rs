//! Declarative data structures for user-defined artifact types.

use serde::{Deserialize, Serialize};
use serde_json::Value;

/// Complete declarative specification for a custom user-defined artifact type.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ArtifactTypeSpec {
    /// Stable lowercase slug identifying this type (e.g. `"invoice"`, `"pr_review"`).
    pub type_id: String,
    /// Human-readable display name (e.g. `"Invoice"`).
    pub name: String,
    /// Optional concise description of what artifacts of this type represent.
    #[serde(default)]
    pub description: String,
    /// Icon identifier (e.g. SF Symbol or Lucide token such as `"doc.text.fill"`).
    pub icon: String,
    /// Semantic color token from the client theme palette (e.g. `"amber"`, `"indigo"`).
    pub accent_token: String,
    /// Monotonic schema version (`>= 1`).
    pub version: u32,
    /// Ordered typed field definitions belonging to this artifact type.
    pub fields: Vec<ArtifactFieldDef>,
    /// Compact layout rendered on library/collection cards.
    pub card_layout: Vec<ArtifactBlockSpec>,
    /// Rich layout rendered when inspecting a single artifact in full detail.
    pub detail_layout: Vec<ArtifactBlockSpec>,
    /// Collection views (table, board, grid, timeline) over instances of this type.
    #[serde(default)]
    pub collection_views: Vec<CollectionViewSpec>,
}

/// Typed field definition inside an [`ArtifactTypeSpec`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ArtifactFieldDef {
    /// Stable snake_case identifier used in payloads and `{{key}}` layout templates.
    pub key: String,
    /// Human-readable field label shown in forms, cards, and tables.
    pub label: String,
    /// Value type and kind-specific configuration.
    pub kind: ArtifactFieldKind,
    /// Whether instances must supply a non-null value for this field.
    #[serde(default)]
    pub required: bool,
    /// Optional helper text shown in auto-generated create/edit forms.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    /// Optional input placeholder shown in forms.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub placeholder: Option<String>,
    /// Optional default value pre-populated in quick-create forms.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub default_value: Option<Value>,
    /// Optional inclusive minimum for `Number` and `Currency` fields.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub min: Option<f64>,
    /// Optional inclusive maximum for `Number` and `Currency` fields.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max: Option<f64>,
    /// Optional ISO-4217 3-letter currency code constraint for `Currency` fields (e.g. `"USD"`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub currency_code: Option<String>,
}

/// Supported typed field kinds for custom artifact schemas.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ArtifactFieldKind {
    Text,
    Markdown,
    Number,
    Currency,
    Date,
    DateTime,
    Enum { options: Vec<String> },
    Tags,
    Boolean,
    Url,
    FileRef,
    Checklist,
    Relation { target_type: String },
}

impl ArtifactFieldKind {
    /// Stable snake_case discriminator name used in form projections and error diagnostics.
    pub const fn kind_name(&self) -> &'static str {
        match self {
            Self::Text => "text",
            Self::Markdown => "markdown",
            Self::Number => "number",
            Self::Currency => "currency",
            Self::Date => "date",
            Self::DateTime => "date_time",
            Self::Enum { .. } => "enum",
            Self::Tags => "tags",
            Self::Boolean => "boolean",
            Self::Url => "url",
            Self::FileRef => "file_ref",
            Self::Checklist => "checklist",
            Self::Relation { .. } => "relation",
        }
    }

    /// Whether this kind accepts numeric `min` / `max` bounds.
    pub const fn is_numeric(&self) -> bool {
        matches!(self, Self::Number | Self::Currency)
    }
}

/// Single metric cell inside [`ArtifactBlockSpec::MetricRow`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MetricItem {
    pub label: String,
    /// Display template supporting `{{field}}` tokens (e.g. `"{{duration_minutes}} min"`).
    pub value: String,
    /// Optional direct field key for typed formatting.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub field: Option<String>,
    /// Optional semantic accent token override.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub accent: Option<String>,
}

/// Label/value pair inside [`ArtifactBlockSpec::KeyValueList`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct KeyValueItem {
    pub label: String,
    /// Value template supporting `{{field}}` tokens.
    pub value: String,
}

/// Declarative visual block used inside `card_layout` and `detail_layout`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ArtifactBlockSpec {
    /// Title/subtitle header with optional status/enum badge field.
    Header {
        title: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        subtitle: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        badge_field: Option<String>,
    },
    /// Horizontal row of key metrics.
    MetricRow { items: Vec<MetricItem> },
    /// Pill/chip strip bound to a `Tags`, `Enum`, `Text`, or `Boolean` field.
    BadgeList {
        field: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        label: Option<String>,
    },
    /// Structured metadata rows with `{{field}}` value interpolation.
    KeyValueList { items: Vec<KeyValueItem> },
    /// Rich markdown or plain text body bound to a `Markdown` or `Text` field.
    MarkdownBody {
        field: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        heading: Option<String>,
    },
    /// Interactive checklist bound to a `Checklist` field.
    Checklist {
        field: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        heading: Option<String>,
    },
    /// Action link bound to a `Url`, `FileRef`, or `Relation` field.
    LinkButton { label: String, field: String },
    /// Interpolated text snippet using `{{field}}` tokens.
    TemplateText {
        template: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        tone: Option<String>,
    },
    /// Visual divider between layout sections.
    Divider,
    /// Collapsible/titled group of nested blocks (bounded depth).
    Section {
        heading: String,
        blocks: Vec<ArtifactBlockSpec>,
    },
}

/// Collection presentation mode for browsing multiple artifacts of the same custom type.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CollectionViewKind {
    Table,
    Board,
    Grid,
    Timeline,
}

/// Declarative collection view specification over instances of a custom artifact type.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CollectionViewSpec {
    /// Stable slug identifying this view within the type spec.
    pub view_id: String,
    /// Human-readable tab/view title.
    pub name: String,
    /// Presentation mode (`table`, `board`, `grid`, `timeline`).
    pub kind: CollectionViewKind,
    /// Ordered field keys displayed as table columns or card summaries.
    #[serde(default)]
    pub columns: Vec<String>,
    /// Grouping field key (required for `Board`, must reference an `Enum` or `Boolean` field).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub group_by: Option<String>,
    /// Date field key (required for `Timeline`, must reference a `Date` or `DateTime` field).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub date_field: Option<String>,
    /// Optional default sort field key.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sort_by: Option<String>,
    /// Whether default sorting is descending.
    #[serde(default)]
    pub sort_descending: bool,
}
