//! Skill health projection, status rows, and `POST /managed-skills` request/action rules.

use serde_json::{Map, Value, json};

use crate::links::{Act, Link, Root};
use crate::text::{falsy, py_str, strip};
use crate::{BAD_JSON, REQUIRED, SKIPPED_MISSING_BINARY};

/// Computes a skill's health string from source presence, required root links, enabled state,
/// and binary requirement status.
pub fn health(
    source: bool,
    required: &[Link],
    enabled: bool,
    requirements_ok: bool,
) -> &'static str {
    let any = |state: Link| required.contains(&state);
    if !source {
        "missing"
    } else if any(Link::Modified) {
        "modified"
    } else if any(Link::Outdated) {
        "outdated"
    } else if !enabled && any(Link::Healthy) {
        "modified"
    } else if !enabled {
        "inactive"
    } else if any(Link::Missing) {
        "missing"
    } else if !requirements_ok {
        "dependency-missing"
    } else {
        "healthy"
    }
}

/// Observed filesystem and requirement facts for a single skill.
pub struct Facts {
    /// Claude and Codex links, plus Antigravity when usable.
    pub links: Vec<(Root, Link)>,
    pub enabled: bool,
    /// Whether the shipped release contains the skill's `SKILL.md`.
    pub source: bool,
    pub requirements: (bool, Vec<String>),
}

/// Builds a skill status row for `GET /managed-skills`.
pub fn row(item: &Value, facts: &Facts) -> Value {
    let mut row = item.as_object().cloned().unwrap_or_default();
    row.shift_remove("default_enabled");
    let required: Vec<Link> = facts
        .links
        .iter()
        .filter(|(root, _)| !root.optional())
        .map(|(_, link)| *link)
        .collect();
    let (requirements_ok, missing) = &facts.requirements;
    let links: Map<String, Value> = facts
        .links
        .iter()
        .map(|(root, link)| (root.name().to_owned(), json!(link.as_str())))
        .collect();
    row.insert("enabled".into(), json!(facts.enabled));
    row.insert(
        "optional".into(),
        json!(item.get("pack") != Some(&json!("core"))),
    );
    row.insert(
        "health".into(),
        json!(health(
            facts.source,
            &required,
            facts.enabled,
            *requirements_ok
        )),
    );
    row.insert("links".into(), Value::Object(links));
    row.insert("requirements_ok".into(), json!(requirements_ok));
    row.insert("missing_requirements".into(), json!(missing));
    Value::Object(row)
}

/// Builds a skill status row, annotating `skipped_reason` when binary-dependency gating applies.
pub fn row_with(item: &Value, facts: &Facts, gated: bool) -> Value {
    let mut built = row(item, facts);
    if gated && let Some(fields) = built.as_object_mut() {
        if fields.get("health") == Some(&json!("inactive")) {
            fields.insert("health".into(), json!("dependency-missing"));
        }
        fields.insert("skipped_reason".into(), json!(SKIPPED_MISSING_BINARY));
    }
    built
}

/// Parses and validates the JSON body of `POST /managed-skills`.
pub fn asked(body: Option<&Value>) -> Result<(String, bool), &'static str> {
    let Some(fields) = body.and_then(Value::as_object) else {
        return Err(BAD_JSON);
    };
    let skill = fields
        .get("skill_id")
        .filter(|value| !falsy(value))
        .map(py_str)
        .unwrap_or_default();
    let skill = strip(&skill);
    match fields.get("enabled") {
        Some(Value::Bool(enabled)) if !skill.is_empty() => Ok((skill.to_owned(), *enabled)),
        _ => Err(REQUIRED),
    }
}

/// Why a skill toggle request is refused.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Refusal {
    Unknown(String),
    CoreStays,
    SourceMissing(String),
    /// A non-Clarp file/directory/link occupies the target root path and must be preserved.
    Preserving(Root),
}

impl Refusal {
    /// Formats the refusal message, calling `place(root)` for conflict paths.
    pub fn words(&self, place: &dyn Fn(Root) -> String) -> String {
        match self {
            Self::Unknown(skill) => format!("unknown Clarp skill: {skill}"),
            Self::CoreStays => "core Clarp skills cannot be disabled".to_owned(),
            Self::SourceMissing(skill) => format!("skill source is missing: {skill}"),
            Self::Preserving(root) => format!("preserving non-Clarp skill at {}", place(*root)),
        }
    }
}

/// Plans per-root filesystem actions for toggling a skill, or returns the refusal reason.
pub fn change(
    item: Option<&Value>,
    skill: &str,
    enabled: bool,
    source: bool,
    roots: &[(Root, Link)],
) -> Result<Vec<(Root, Act)>, Refusal> {
    let Some(item) = item else {
        return Err(Refusal::Unknown(skill.to_owned()));
    };
    if !enabled && item.get("pack") == Some(&json!("core")) {
        return Err(Refusal::CoreStays);
    }
    if !source {
        return Err(Refusal::SourceMissing(skill.to_owned()));
    }
    let skipped = |root: Root, link: Link| root.optional() && link == Link::Modified;
    let conflict = roots
        .iter()
        .find(|(root, link)| *link == Link::Modified && !skipped(*root, *link));
    if let (true, Some((root, _))) = (enabled, conflict) {
        return Err(Refusal::Preserving(*root));
    }
    Ok(roots
        .iter()
        .map(|(root, link)| {
            let act = if skipped(*root, *link) {
                Act::Leave
            } else if enabled {
                Act::Link
            } else if matches!(link, Link::Healthy | Link::Outdated) {
                Act::Unlink
            } else {
                Act::Leave
            };
            (*root, act)
        })
        .collect())
}

/// Projects the updated skill entry returned by `POST /managed-skills`.
pub fn changed(item: &Value, enabled: bool) -> Value {
    let mut told = item.as_object().cloned().unwrap_or_default();
    told.shift_remove("default_enabled");
    told.insert("enabled".into(), json!(enabled));
    Value::Object(told)
}
