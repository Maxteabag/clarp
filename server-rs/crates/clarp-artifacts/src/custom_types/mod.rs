//! Declarative custom user-defined artifact types (`ArtifactTypeSpec`).
//!
//! Pure domain layer (zero Host, Axum, or Tokio dependencies) providing:
//! - Declarative type schemas (`ArtifactTypeSpec`, `ArtifactFieldDef`, `ArtifactFieldKind`,
//!   `ArtifactBlockSpec`, `CollectionViewSpec`).
//! - Deterministic spec validation (`validate_type_spec`), template token binding (`{{field}}`),
//!   and strict instance payload validation (`validate_instance_payload`).
//! - Automatic quick-create form projection (`project_create_form`) for native clients.
//! - Built-in starter templates (`invoice`, `pr_review`, `workout_log`, `incident_postmortem`).

pub mod form_projection;
pub mod payload;
pub mod schema;
pub mod templates;
pub mod validate;
mod validate_layout;

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests;

pub use form_projection::project_create_form;
pub use payload::validate_instance_payload;
pub use schema::{
    ArtifactBlockSpec, ArtifactFieldDef, ArtifactFieldKind, ArtifactTypeSpec, CollectionViewKind,
    CollectionViewSpec, KeyValueItem, MetricItem,
};
pub use templates::{STARTER_TEMPLATE_IDS, starter_template, starter_templates};
pub use validate::{
    TemplateError, ValidationError, ValidationErrors, extract_template_tokens, is_valid_field_key,
    is_valid_slug, validate_type_spec,
};

/// Maximum serialized size of a single `ArtifactTypeSpec` definition (128 KiB).
pub const MAX_SPEC_BYTES: usize = 128 * 1024;

/// Maximum length of a `type_id`, `view_id`, or `target_type` slug.
pub const MAX_SLUG_LEN: usize = 64;

/// Minimum length of a `type_id` slug.
pub const MIN_TYPE_ID_LEN: usize = 2;

/// Maximum number of fields per `ArtifactTypeSpec`.
pub const MAX_FIELDS: usize = 64;

/// Maximum number of enum options on a single `Enum` field.
pub const MAX_ENUM_OPTIONS: usize = 64;

/// Maximum length of an enum option string.
pub const MAX_ENUM_OPTION_LEN: usize = 64;

/// Maximum total layout blocks across a single layout (`card_layout` or `detail_layout`).
pub const MAX_LAYOUT_BLOCKS: usize = 48;

/// Maximum nesting depth for `ArtifactBlockSpec::Section`.
pub const MAX_LAYOUT_DEPTH: usize = 3;

/// Maximum number of collection views per `ArtifactTypeSpec`.
pub const MAX_COLLECTION_VIEWS: usize = 12;

/// Maximum characters in a display `name` or field `label`.
pub const MAX_LABEL_LEN: usize = 80;

/// Maximum characters in a `description` or `placeholder`.
pub const MAX_DESCRIPTION_LEN: usize = 500;

/// Maximum characters in an `icon` token.
pub const MAX_ICON_LEN: usize = 64;

/// Maximum characters in an `accent_token`.
pub const MAX_ACCENT_TOKEN_LEN: usize = 32;

/// Maximum characters in a layout template string.
pub const MAX_TEMPLATE_LEN: usize = 512;

/// Maximum characters in a `Text` field value.
pub const MAX_TEXT_VALUE_LEN: usize = 4_096;

/// Maximum characters in a `Markdown` field value.
pub const MAX_MARKDOWN_VALUE_LEN: usize = 65_536;

/// Maximum characters in a `Url` field value.
pub const MAX_URL_VALUE_LEN: usize = 2_048;

/// Maximum number of tags in a `Tags` field value.
pub const MAX_TAGS: usize = 32;

/// Maximum characters in a single tag.
pub const MAX_TAG_LEN: usize = 48;

/// Maximum number of items in a `Checklist` field value.
pub const MAX_CHECKLIST_ITEMS: usize = 100;

/// Maximum characters in a single checklist item label.
pub const MAX_CHECKLIST_LABEL_LEN: usize = 240;

/// Maximum characters in a `FileRef` path/asset_id or `Relation` target ID.
pub const MAX_REF_LEN: usize = 256;

/// Built-in core artifact kinds that cannot be shadowed by a custom `ArtifactTypeSpec::type_id`.
pub const RESERVED_BUILTIN_TYPE_IDS: [&str; 17] = [
    "decision",
    "html_form",
    "render_spec",
    "plan",
    "document",
    "research",
    "data",
    "code_change",
    "release",
    "directory",
    "workflow_run",
    "file",
    "report",
    "image",
    "image_gallery",
    "live_task",
    "event",
];

/// Canonical design-system accent tokens recommended for custom artifact types.
pub const ACCENT_TOKENS: [&str; 10] = [
    "amber",
    "emerald",
    "indigo",
    "neutral",
    "orange",
    "rose",
    "sky",
    "slate",
    "teal",
    "violet",
];
