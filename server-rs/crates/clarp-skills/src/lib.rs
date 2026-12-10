//! Managed skills domain: manifest validation, link state classification, reconciliation
//! planning, and HTTP status/toggle contracts without any filesystem, HTTP, or Tokio dependency.

pub mod links;
pub mod manifest;
pub mod status;
pub mod text;

#[cfg(test)]
mod tests;

/// Refusal code when this Host defers machine-wide tool skills to another Host.
pub const KEPT_ELSEWHERE: &str = "skills_kept_elsewhere";
/// Human-readable reason paired with [`KEPT_ELSEWHERE`].
pub const KEPT_ELSEWHERE_WHY: &str = "This Host does not keep this machine's tools; \
the change to a skill is made on the Host that does.";
/// Refusal code when this Host was installed without a shipped skills tree.
pub const NOT_SHIPPED: &str = "skills_not_shipped";
/// Human-readable reason paired with [`NOT_SHIPPED`].
pub const NOT_SHIPPED_WHY: &str = "This Host was installed without the skills it would keep.";

/// Error message when `manifest.json` cannot be read or fails validation.
pub const UNAVAILABLE: &str = "Clarp skill manifest is unavailable";
/// Validation error when `POST /managed-skills` omits `skill_id` or boolean `enabled`.
pub const REQUIRED: &str = "skill_id and boolean enabled are required";
/// Validation error when a request body is not a JSON object.
pub const BAD_JSON: &str = "bad json";
/// Reason reported on a status row when binary-dependency gating skips symlinking a skill.
pub const SKIPPED_MISSING_BINARY: &str = "missing_binary";

pub use links::{
    Act, At, Link, Root, agy_usable, at_start, at_start_for, distinct, is_clarp_release_link,
    link_state, settled_releases,
};
pub use manifest::{
    Malformed, active_with, chosen_after, default_enabled, enabled, enabled_with, enrolled,
    enrolled_with, entry, first_off, first_on, gated_by_requirements, manifest, manifest_noting,
    migrate_renamed_ids, requirements, resolve_skill_id, skill_id,
};
pub use status::{Facts, Refusal, asked, change, changed, health, row, row_with};
pub use text::py_str;
