//! Manifest parsing, validation, requirement checks, and opt-in/opt-out enrollment rules.

use serde_json::{Value, json};

use crate::text::{falsy, py_str, strip};

/// An unavailable manifest or malformed skill item.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Malformed;

/// Parses and validates all skill entries from `manifest.json` bytes (`None` if unreadable).
pub fn manifest(bytes: Option<&[u8]>) -> Result<Vec<Value>, Malformed> {
    manifest_noting(bytes, |_, _| {})
}

/// Parses and validates the complete manifest, invoking `note(index, problem)` on the first bad item.
pub fn manifest_noting(
    bytes: Option<&[u8]>,
    mut note: impl FnMut(usize, &str),
) -> Result<Vec<Value>, Malformed> {
    let value: Value = bytes
        .and_then(|bytes| serde_json::from_slice(bytes).ok())
        .unwrap_or(Value::Null);
    let skills = match value.get("skills") {
        Some(Value::Array(skills)) => Ok(skills.clone()),
        _ => Err(Malformed),
    }?;
    for (index, item) in skills.iter().enumerate() {
        if let Some(problem) = item_problem(item) {
            note(index, problem);
            return Err(Malformed);
        }
    }
    Ok(skills)
}

fn item_problem(item: &Value) -> Option<&'static str> {
    let Some(fields) = item.as_object() else {
        return Some("is not an object");
    };
    match fields.get("id") {
        Some(Value::String(id)) if !strip(id).is_empty() => {}
        _ => return Some("has no text id"),
    }
    if fields
        .get("requires")
        .is_some_and(|requires| !requires.is_null() && !requires.is_array())
    {
        return Some("requires is not a list");
    }
    if fields
        .get("requires_bin")
        .is_some_and(|requires| !requires.is_null() && !requires.is_array())
    {
        return Some("requires_bin is not a list");
    }
    None
}

/// Extracts a manifest entry's skill ID string.
pub fn skill_id(item: &Value) -> Result<String, Malformed> {
    item.as_object()
        .and_then(|fields| fields.get("id"))
        .map(py_str)
        .ok_or(Malformed)
}

fn expressions(requires: Option<&Value>) -> Result<Vec<String>, Malformed> {
    let Some(requires) = requires.filter(|value| !falsy(value)) else {
        return Ok(Vec::new());
    };
    match requires {
        Value::Array(items) => Ok(items.iter().map(py_str).collect()),
        Value::String(text) => Ok(text.chars().map(String::from).collect()),
        Value::Object(fields) => Ok(fields.keys().cloned().collect()),
        _ => Err(Malformed),
    }
}

/// Evaluates a skill's `requires` and `requires_bin` expressions (`"wacli or himalaya"`) using
/// `found(bin)`. Returns `(all_met, missing_expressions)`.
pub fn requirements(
    item: &Value,
    found: &mut dyn FnMut(&str) -> bool,
) -> Result<(bool, Vec<String>), Malformed> {
    let mut missing = Vec::new();
    let mut all = expressions(item.get("requires"))?;
    for extra in expressions(item.get("requires_bin"))? {
        if !all.contains(&extra) {
            all.push(extra);
        }
    }
    for expression in all {
        let choices: Vec<&str> = expression
            .split(" or ")
            .map(strip)
            .filter(|choice| !choice.is_empty())
            .collect();
        if !choices.is_empty() && !choices.iter().any(|choice| found(choice)) {
            missing.push(expression);
        }
    }
    Ok((missing.is_empty(), missing))
}

/// Finds the manifest entry for `skill` (last matching ID wins, matching dict construction).
pub fn entry<'a>(items: &'a [Value], skill: &str) -> Result<Option<&'a Value>, Malformed> {
    let mut found = None;
    for item in items {
        if skill_id(item)? == skill {
            found = Some(item);
        }
    }
    Ok(found)
}

/// Returns the updated sorted, deduplicated list after toggling `skill`.
pub fn chosen_after(chosen: &[String], skill: &str, enabled: bool) -> Vec<String> {
    let mut after: Vec<String> = chosen.iter().filter(|id| *id != skill).cloned().collect();
    if enabled {
        after.push(skill.to_owned());
    }
    after.sort();
    after.dedup();
    after
}

/// Reads explicit `skills_off` opt-outs from a prior install record.
pub fn first_off(other: Option<&Value>) -> Vec<String> {
    let Some(Value::Array(listed)) = other.and_then(|state| state.get("skills_off")) else {
        return Vec::new();
    };
    let mut off: Vec<String> = listed.iter().map(py_str).collect();
    off.sort();
    off.dedup();
    off
}

/// Reads explicit `skills_on` opt-ins from a prior install record.
pub fn first_on(other: Option<&Value>) -> Vec<String> {
    let Some(Value::Array(listed)) = other.and_then(|state| state.get("skills_on")) else {
        return Vec::new();
    };
    let mut on: Vec<String> = listed.iter().map(py_str).collect();
    on.sort();
    on.dedup();
    on
}

/// Whether a skill is enabled by default on a clean install (core skills always default on;
/// optional skills default on unless `"default_enabled"` is falsy).
pub fn default_enabled(item: &Value) -> bool {
    item.get("pack") == Some(&json!("core"))
        || match item.get("default_enabled") {
            None | Some(Value::Null) => true,
            Some(value) => !falsy(value),
        }
}

/// Opt-out-only check: core skills are always on; other skills are on unless listed in `off`.
pub fn enabled(item: &Value, id: &str, off: &[String]) -> bool {
    item.get("pack") == Some(&json!("core")) || !off.iter().any(|turned_off| turned_off == id)
}

/// Whether a skill is enabled by pack, explicit `on`/`off` preferences, or `default_enabled`.
pub fn enabled_with(item: &Value, id: &str, on: &[String], off: &[String]) -> bool {
    if item.get("pack") == Some(&json!("core")) {
        return true;
    }
    if off.iter().any(|turned_off| turned_off == id) {
        return false;
    }
    if on.iter().any(|turned_on| turned_on == id) {
        return true;
    }
    default_enabled(item)
}

/// Whether a default-enabled non-core skill is skipped because a required binary is missing.
pub fn gated_by_requirements(
    item: &Value,
    id: &str,
    on: &[String],
    off: &[String],
    requirements_ok: bool,
) -> bool {
    if requirements_ok || item.get("pack") == Some(&json!("core")) {
        return false;
    }
    let forced = on.iter().any(|turned_on| turned_on == id);
    !forced && enabled_with(item, id, on, off)
}

/// Whether a skill should be actively symlinked into tool folders.
pub fn active_with(
    item: &Value,
    id: &str,
    on: &[String],
    off: &[String],
    requirements_ok: bool,
) -> bool {
    enabled_with(item, id, on, off) && !gated_by_requirements(item, id, on, off, requirements_ok)
}

/// Computes the sorted, deduplicated opt-out-only enrolled list.
pub fn enrolled(off: &[String], items: &[Value]) -> Result<Vec<String>, Malformed> {
    let mut after = Vec::new();
    for item in items {
        let id = skill_id(item)?;
        if enabled(item, &id, off) {
            after.push(id);
        }
    }
    after.sort();
    after.dedup();
    Ok(after)
}

/// Maps legacy `clarp-<name>` skill IDs in a saved opt-in/opt-out list to `pod-<name>` when
/// the manifest ships `pod-<name>` and does not ship `clarp-<name>`.
pub fn migrate_renamed_ids(chosen: &[String], items: &[Value]) -> Result<Vec<String>, Malformed> {
    let mut ids = Vec::with_capacity(items.len());
    for item in items {
        ids.push(skill_id(item)?);
    }
    let mut migrated = Vec::with_capacity(chosen.len());
    for id in chosen {
        if ids.iter().any(|known| known == id) {
            migrated.push(id.clone());
        } else if let Some(rest) = id.strip_prefix("clarp-") {
            let pod_id = format!("pod-{rest}");
            if ids.iter().any(|known| known == &pod_id) {
                migrated.push(pod_id);
            } else {
                migrated.push(id.clone());
            }
        } else {
            migrated.push(id.clone());
        }
    }
    migrated.sort();
    migrated.dedup();
    Ok(migrated)
}

/// Resolves a requested skill ID against `items`, accepting a legacy `clarp-<name>` alias
/// when `pod-<name>` is present in `items`.
pub fn resolve_skill_id(items: &[Value], skill: &str) -> Result<String, Malformed> {
    if entry(items, skill)?.is_some() {
        return Ok(skill.to_owned());
    }
    if let Some(rest) = skill.strip_prefix("clarp-") {
        let pod_id = format!("pod-{rest}");
        if entry(items, &pod_id)?.is_some() {
            return Ok(pod_id);
        }
    }
    Ok(skill.to_owned())
}

/// Computes the active enrolled skill IDs applying `default_enabled`, explicit `on`/`off`,
/// and binary-dependency gating.
pub fn enrolled_with(
    on: &[String],
    off: &[String],
    items: &[Value],
    found: &mut dyn FnMut(&str) -> bool,
) -> Result<Vec<String>, Malformed> {
    let mut after = Vec::new();
    for item in items {
        let id = skill_id(item)?;
        let (requirements_ok, _) = requirements(item, found)?;
        if active_with(item, &id, on, off, requirements_ok) {
            after.push(id);
        }
    }
    after.sort();
    after.dedup();
    Ok(after)
}
