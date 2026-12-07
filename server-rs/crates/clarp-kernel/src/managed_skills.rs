//! The skills a Host keeps installed for its agents' tools.
//!
//! A release of Clarp ships a tree of skills with a manifest. A Host that keeps a machine's
//! tools links each enabled skill into the folders the tools read skills from (Claude Code's,
//! Codex's, and Antigravity's where it is installed) and reports, skill by skill, how those
//! links stand. Only one Host keeps a machine's tools: the folders are the machine's, not a
//! Host's (the lead's ruling of 20 Nov 2026), so a Host started with `--accounts follow`, or
//! with no mode, reads none and changes none.
//!
//! The rules are the Python Host's (`server/lib/managed_skills.py` and the two routes of
//! `server/lib/routes/providers.py`), held to it by `tests/fixtures/managed-skills-vectors.json`,
//! which `server-rs/tools/managed-skills-vectors.py` writes. What is on a disk, where a link
//! leads and which programs are on the path are the Host's to find out; nothing here reads a
//! disk.

use serde_json::{Map, Value, json};

use crate::python;

/// The word a change is refused with by a Host that does not keep this machine's tools.
pub const KEPT_ELSEWHERE: &str = "skills_kept_elsewhere";
/// And why, in one sentence.
pub const KEPT_ELSEWHERE_WHY: &str = "This Host does not keep this machine's tools; \
the change to a skill is made on the Host that does.";
/// The word a change is refused with by a Host installed without a tree of skills.
pub const NOT_SHIPPED: &str = "skills_not_shipped";
/// And why.
pub const NOT_SHIPPED_WHY: &str = "This Host was installed without the skills it would keep.";

/// What the reference says when its manifest cannot be read.
pub const UNAVAILABLE: &str = "Clarp skill manifest is unavailable";
/// What a change that names no skill or no switch is refused with.
pub const REQUIRED: &str = "skill_id and boolean enabled are required";
/// What a body that is no JSON object is refused with.
pub const BAD_JSON: &str = "bad json";
/// Reason reported on a status row when binary-dependency gating skips symlinking a skill.
pub const SKIPPED_MISSING_BINARY: &str = "missing_binary";

/// A folder a tool reads skills from, in the order the reference writes them.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Root {
    Claude,
    Codex,
    /// Antigravity's: used only where Antigravity is installed. A skill of the user's own
    /// there is left alone and holds nothing else back.
    Agy,
}

impl Root {
    pub fn name(self) -> &'static str {
        match self {
            Self::Claude => "claude",
            Self::Codex => "codex",
            Self::Agy => "agy",
        }
    }

    /// A folder whose conflicts skip only its own link.
    pub fn optional(self) -> bool {
        self == Self::Agy
    }
}

/// How a skill's place in one folder stands.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Link {
    /// Nothing is there.
    Missing,
    /// Something that is not this Host's: a folder or file, or a link to elsewhere.
    Modified,
    /// A link to this release's copy of the skill.
    Healthy,
    /// A link to the same skill in another release of Clarp: this Host's own, or the Python
    /// Host's where it kept the machine's tools before.
    Outdated,
}

impl Link {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Missing => "missing",
            Self::Modified => "modified",
            Self::Healthy => "healthy",
            Self::Outdated => "outdated",
        }
    }
}

/// What is at a skill's place in a folder, as the Host found it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum At<'a> {
    Nothing,
    /// A folder or a file: not a link.
    Thing,
    /// A link, and the path it leads to, resolved as far as it goes.
    Link(&'a str),
}

/// How a place stands, given the resolved path of this release's copy of the skill (`source`)
/// and the resolved folders other releases of Clarp live in (`releases`, each holding
/// `<release>/skills/<name>`).
pub fn link_state(at: At, source: &str, releases: &[&str], name: &str) -> Link {
    let resolved = match at {
        At::Nothing => return Link::Missing,
        At::Thing => return Link::Modified,
        At::Link(resolved) => resolved,
    };
    if resolved == source {
        return Link::Healthy;
    }
    let of_a_release = releases.iter().any(|root| {
        let Some(below) = resolved
            .strip_prefix(root.trim_end_matches('/'))
            .and_then(|rest| rest.strip_prefix('/'))
        else {
            return false;
        };
        let parts: Vec<&str> = below.split('/').filter(|part| !part.is_empty()).collect();
        parts.len() == 3 && parts[1] == "skills" && parts[2] == name
    });
    if of_a_release {
        Link::Outdated
    } else {
        Link::Modified
    }
}

/// Whether an entry is a Clarp-managed release symlink (including stale, renamed, or dangling
/// `clarp-*` symlinks into any configured release root `<root>/<rev>/skills/<skill>` or any
/// `.../clarp-host/releases/<rev>/skills/<skill>` path).
///
/// Directories, regular files, non-`clarp-*` names, and symlinks pointing outside Clarp release
/// trees always return `false` so user-owned skills are preserved.
pub fn is_clarp_release_link(name: &str, at: At, releases: &[&str]) -> bool {
    if !name.starts_with("clarp-") {
        return false;
    }
    let At::Link(resolved) = at else {
        return false;
    };
    let in_known_release = releases.iter().any(|root| {
        let Some(below) = resolved
            .strip_prefix(root.trim_end_matches('/'))
            .and_then(|rest| rest.strip_prefix('/'))
        else {
            return false;
        };
        let parts: Vec<&str> = below.split('/').filter(|part| !part.is_empty()).collect();
        parts.len() == 3 && parts[1] == "skills"
    });
    if in_known_release {
        return true;
    }
    let parts: Vec<&str> = resolved
        .split('/')
        .filter(|part| !part.is_empty())
        .collect();
    parts.len() >= 5
        && parts[parts.len() - 5] == "clarp-host"
        && parts[parts.len() - 4] == "releases"
        && parts[parts.len() - 2] == "skills"
}

/// Whether Antigravity's folder is used: its configuration folder is there, and the skills
/// folder is no link that leads nowhere.
pub fn agy_usable(parent_is_dir: bool, is_link: bool, is_dir: bool) -> bool {
    parent_is_dir && (!is_link || is_dir)
}

/// The folders a change writes, given each offered folder with its resolved path: folders that
/// are one folder (a skills folder linked to another) are written once, by the first.
pub fn distinct<'a>(offered: &'a [(Root, String)]) -> Vec<Root> {
    let mut seen: Vec<&'a str> = Vec::new();
    let mut kept = Vec::new();
    for (root, resolved) in offered {
        if !seen.contains(&resolved.as_str()) {
            seen.push(resolved);
            kept.push(*root);
        }
    }
    kept
}

/// A value as Python's `str()` writes it: a text as itself, anything else as it is shown.
pub fn py_str(value: &Value) -> String {
    match value {
        Value::String(text) => text.clone(),
        other => python::repr(other),
    }
}

/// Whether Python reads a value as false.
fn falsy(value: &Value) -> bool {
    match value {
        Value::Null => true,
        Value::Bool(on) => !on,
        Value::Number(number) => number.as_f64() == Some(0.0),
        Value::String(text) => text.is_empty(),
        Value::Array(items) => items.is_empty(),
        Value::Object(fields) => fields.is_empty(),
    }
}

/// An unavailable manifest or malformed skill item.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Malformed;

/// The skills of a manifest, from its file's bytes (none: no file).
pub fn manifest(bytes: Option<&[u8]>) -> Result<Vec<Value>, Malformed> {
    manifest_noting(bytes, |_, _| {})
}

/// Read the complete manifest before any status lookup or change and report the first bad item.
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
        Some(Value::String(id)) if !python::strip(id).is_empty() => {}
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

/// A skill's id as the reference takes it (`str(item["id"])`).
pub fn skill_id(item: &Value) -> Result<String, Malformed> {
    item.as_object()
        .and_then(|fields| fields.get("id"))
        .map(py_str)
        .ok_or(Malformed)
}

/// The requirements a skill names, each as the reference writes it (`str(expression)` over
/// what iterating `item.get("requires") or []` gives).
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

/// Whether a skill's requirements are met, and those that are not. A requirement is one or
/// more programs (`"wacli or himalaya"`) listed in `requires` or `requires_bin`; it is met
/// when one of them is found on the path.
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
            .map(python::strip)
            .filter(|choice| !choice.is_empty())
            .collect();
        if !choices.is_empty() && !choices.iter().any(|choice| found(choice)) {
            missing.push(expression);
        }
    }
    Ok((missing.is_empty(), missing))
}

/// A skill's health, from whether its source is there, how its Claude and Codex links stand
/// (Antigravity's never decides), whether it is chosen, and whether its requirements are met.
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

/// What the Host found of one skill.
pub struct Facts {
    /// Claude's and Codex's links, then Antigravity's where it is used.
    pub links: Vec<(Root, Link)>,
    pub enabled: bool,
    /// Whether the release has the skill's `SKILL.md`.
    pub source: bool,
    pub requirements: (bool, Vec<String>),
}

/// A skill's row in `GET /managed-skills`: its manifest entry with what was found.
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

/// A skill's row in `GET /managed-skills`, also reflecting binary-dependency gating when a
/// default-enabled skill was skipped because a required CLI binary is absent from `PATH`.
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

/// What `POST /managed-skills` asks: the skill and whether it is to be on. `None` for the
/// body: it is no JSON object.
pub fn asked(body: Option<&Value>) -> Result<(String, bool), &'static str> {
    let Some(fields) = body.and_then(Value::as_object) else {
        return Err(BAD_JSON);
    };
    let skill = fields
        .get("skill_id")
        .filter(|value| !falsy(value))
        .map(py_str)
        .unwrap_or_default();
    let skill = python::strip(&skill);
    match fields.get("enabled") {
        Some(Value::Bool(enabled)) if !skill.is_empty() => Ok((skill.to_owned(), *enabled)),
        _ => Err(REQUIRED),
    }
}

/// Why a change is refused, in the reference's order.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Refusal {
    Unknown(String),
    CoreStays,
    SourceMissing(String),
    /// Something that is not Clarp's is at this folder's place: it is preserved.
    Preserving(Root),
}

impl Refusal {
    /// In the reference's words; `place` gives the path of a skill's place in a folder.
    pub fn words(&self, place: &dyn Fn(Root) -> String) -> String {
        match self {
            Self::Unknown(skill) => format!("unknown Clarp skill: {skill}"),
            Self::CoreStays => "core Clarp skills cannot be disabled".to_owned(),
            Self::SourceMissing(skill) => format!("skill source is missing: {skill}"),
            Self::Preserving(root) => format!("preserving non-Clarp skill at {}", place(*root)),
        }
    }
}

/// What is done at a skill's place in one folder.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Act {
    /// It is made (or made again) a link to this release's copy.
    Link,
    /// The link is taken away.
    Unlink,
    Leave,
}

/// The manifest entry a change names: the last of that id, as the reference's table keeps it.
pub fn entry<'a>(items: &'a [Value], skill: &str) -> Result<Option<&'a Value>, Malformed> {
    let mut found = None;
    for item in items {
        if skill_id(item)? == skill {
            found = Some(item);
        }
    }
    Ok(found)
}

/// What a change does in each folder it writes (`roots`: the distinct folders with how the
/// skill's place stands in each), or why it is refused.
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

/// The chosen list after a change: without doubles, sorted.
pub fn chosen_after(chosen: &[String], skill: &str, enabled: bool) -> Vec<String> {
    let mut after: Vec<String> = chosen.iter().filter(|id| *id != skill).cloned().collect();
    if enabled {
        after.push(skill.to_owned());
    }
    after.sort();
    after.dedup();
    after
}

/// What a change answers: the manifest entry, switched as asked.
pub fn changed(item: &Value, enabled: bool) -> Value {
    let mut told = item.as_object().cloned().unwrap_or_default();
    told.shift_remove("default_enabled");
    told.insert("enabled".into(), json!(enabled));
    Value::Object(told)
}

/// Explicit opt-outs from a previous Host's install record. A pre-674 positive list
/// cannot distinguish a decision from an old default, so its omissions are not opt-outs.
pub fn first_off(other: Option<&Value>) -> Vec<String> {
    let Some(Value::Array(listed)) = other.and_then(|state| state.get("skills_off")) else {
        return Vec::new();
    };
    let mut off: Vec<String> = listed.iter().map(py_str).collect();
    off.sort();
    off.dedup();
    off
}

/// Explicit opt-ins from a previous Host's install record.
pub fn first_on(other: Option<&Value>) -> Vec<String> {
    let Some(Value::Array(listed)) = other.and_then(|state| state.get("skills_on")) else {
        return Vec::new();
    };
    let mut on: Vec<String> = listed.iter().map(py_str).collect();
    on.sort();
    on.dedup();
    on
}

/// Whether a skill is enabled by default on a clean install (no explicit user preference).
/// Core skills are always enabled by default; optional skills default to enabled unless the
/// manifest marks `"default_enabled": false` (or another falsy value).
pub fn default_enabled(item: &Value) -> bool {
    item.get("pack") == Some(&json!("core"))
        || match item.get("default_enabled") {
            None | Some(Value::Null) => true,
            Some(value) => !falsy(value),
        }
}

/// Legacy opt-out-only check retained for parity vectors: core skills are always on, and every
/// other skill is on unless listed in `off`.
pub fn enabled(item: &Value, id: &str, off: &[String]) -> bool {
    item.get("pack") == Some(&json!("core")) || !off.iter().any(|turned_off| turned_off == id)
}

/// Whether a skill is enabled by pack, explicit user preference (`on` / `off`), or manifest
/// `default_enabled`.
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

/// Whether a skill is skipped by binary-dependency gating: it would be enabled by default
/// (not core, not turned off, and not explicitly forced on), yet a required binary is missing.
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

/// Whether a skill should be active (symlinked into tool folders): enabled by pack, explicit
/// preference, or default, and not skipped by binary-dependency gating.
pub fn active_with(
    item: &Value,
    id: &str,
    on: &[String],
    off: &[String],
    requirements_ok: bool,
) -> bool {
    enabled_with(item, id, on, off) && !gated_by_requirements(item, id, on, off, requirements_ok)
}

/// Legacy opt-out-only release on-list, sorted, without duplicates or retired skills.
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

/// The release's active on-list, applying `default_enabled`, explicit `on`/`off` preferences,
/// and binary-dependency gating. Sorted, without duplicates or retired skills.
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

/// A start repairs enabled links, removes disabled or retired links, and preserves foreign entries.
pub fn at_start(link: Link, enabled: bool) -> Act {
    match (enabled, link) {
        (true, Link::Missing | Link::Outdated) => Act::Link,
        (false, Link::Healthy | Link::Outdated) => Act::Unlink,
        _ => Act::Leave,
    }
}

/// Like [`at_start`], also replacing or removing stale/dangling `clarp-*` release links that
/// point into another Clarp release path not covered by the current release's own tree.
pub fn at_start_for(link: Link, enabled: bool, stale_clarp_link: bool) -> Act {
    if stale_clarp_link && link == Link::Modified {
        return if enabled { Act::Link } else { Act::Unlink };
    }
    at_start(link, enabled)
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;

    #[test]
    fn opt_in_defaults_and_explicit_preferences() {
        let core = json!({"id": "clarp-sessions", "pack": "core"});
        let opt_off = json!({"id": "clarp-stories", "pack": "optional", "default_enabled": false});
        let opt_zero = json!({"id": "clarp-opt-zero", "pack": "optional", "default_enabled": 0});
        let opt_on = json!({"id": "clarp-plain", "pack": "optional"});

        assert!(default_enabled(&core));
        assert!(!default_enabled(&opt_off));
        assert!(!default_enabled(&opt_zero));
        assert!(default_enabled(&opt_on));

        // Clean install: only core and default-enabled skills are enabled.
        let items = vec![
            core.clone(),
            opt_off.clone(),
            opt_zero.clone(),
            opt_on.clone(),
        ];
        assert_eq!(
            enrolled_with(&[], &[], &items, &mut |_| true).unwrap(),
            ["clarp-plain", "clarp-sessions"]
        );

        // Explicit opt-in enables a default_enabled=false skill.
        let on = vec!["clarp-stories".to_owned()];
        assert!(enabled_with(&opt_off, "clarp-stories", &on, &[]));
        assert_eq!(
            enrolled_with(&on, &[], &items, &mut |_| true).unwrap(),
            ["clarp-plain", "clarp-sessions", "clarp-stories"]
        );

        // Explicit opt-out disables an optional skill even if default_enabled is true.
        let off = vec!["clarp-plain".to_owned(), "clarp-sessions".to_owned()];
        assert!(!enabled_with(&opt_on, "clarp-plain", &[], &off));
        assert!(enabled_with(&core, "clarp-sessions", &[], &off));
        assert_eq!(
            enrolled_with(&on, &off, &items, &mut |_| true).unwrap(),
            ["clarp-sessions", "clarp-stories"]
        );

        // Seed record reads skills_on cleanly.
        let seed = json!({"skills_on": ["clarp-stories", "clarp-goal", "clarp-stories"]});
        assert_eq!(first_on(Some(&seed)), ["clarp-goal", "clarp-stories"]);
        assert!(first_on(None).is_empty());
    }

    #[test]
    fn binary_dependency_gating_and_requires_bin() {
        let gh = json!({
            "id": "clarp-github-actions",
            "pack": "artifacts",
            "requires": ["gh"],
        });
        let mw = json!({
            "id": "clarp-message-watch",
            "pack": "messaging",
            "requires_bin": ["wacli"],
        });
        let opt_in_email = json!({
            "id": "clarp-email",
            "pack": "messaging",
            "default_enabled": false,
            "requires": ["himalaya"],
        });

        // Malformed requires_bin is refused by manifest validation.
        let bad = br#"{"skills": [{"id": "x", "requires_bin": "wacli"}]}"#;
        let mut noted = None;
        assert_eq!(
            manifest_noting(Some(bad), |index, problem| {
                noted = Some((index, problem.to_owned()));
            }),
            Err(Malformed)
        );
        assert_eq!(noted, Some((0, "requires_bin is not a list".to_owned())));

        // Absent binaries gate default-enabled skills but allow explicit force via skills_on.
        let items = vec![gh.clone(), mw.clone(), opt_in_email.clone()];
        assert_eq!(
            enrolled_with(&[], &[], &items, &mut |_| false).unwrap(),
            Vec::<String>::new()
        );
        assert!(gated_by_requirements(
            &gh,
            "clarp-github-actions",
            &[],
            &[],
            false
        ));
        assert!(gated_by_requirements(
            &mw,
            "clarp-message-watch",
            &[],
            &[],
            false
        ));
        assert!(!gated_by_requirements(
            &opt_in_email,
            "clarp-email",
            &[],
            &[],
            false
        ));

        // When gh is on PATH, clarp-github-actions activates automatically.
        assert_eq!(
            enrolled_with(&[], &[], &items, &mut |bin| bin == "gh").unwrap(),
            ["clarp-github-actions"]
        );

        // Explicit force via skills_on overrides binary gating.
        let forced = vec!["clarp-message-watch".to_owned(), "clarp-email".to_owned()];
        assert!(!gated_by_requirements(
            &mw,
            "clarp-message-watch",
            &forced,
            &[],
            false
        ));
        assert_eq!(
            enrolled_with(&forced, &[], &items, &mut |_| false).unwrap(),
            ["clarp-email", "clarp-message-watch"]
        );

        // row_with marks gated rows cleanly without breaking normal rows.
        let facts = Facts {
            links: vec![(Root::Claude, Link::Missing), (Root::Codex, Link::Missing)],
            enabled: false,
            source: true,
            requirements: (false, vec!["gh".to_owned()]),
        };
        let gated_row = row_with(&gh, &facts, true);
        assert_eq!(gated_row["enabled"], false);
        assert_eq!(gated_row["health"], "dependency-missing");
        assert_eq!(gated_row["skipped_reason"], SKIPPED_MISSING_BINARY);
        let plain_row = row_with(&opt_in_email, &facts, false);
        assert_eq!(plain_row["health"], "inactive");
        assert!(plain_row.get("skipped_reason").is_none());
    }

    #[test]
    fn stale_clarp_release_symlink_detection_preserves_user_skills() {
        let releases = ["/home/u/.local/share/clarp-host/releases"];
        // Dangling or old clarp-host release symlink (even from a different home/tree).
        assert!(is_clarp_release_link(
            "clarp-old",
            At::Link("/other/share/clarp-host/releases/deadbeef/skills/clarp-old"),
            &releases,
        ));
        // Renamed skill link inside a known release root.
        assert!(is_clarp_release_link(
            "clarp-renamed",
            At::Link("/home/u/.local/share/clarp-host/releases/r1/skills/clarp-other"),
            &releases,
        ));
        // User-owned directory starting with clarp- (e.g. clarp-car-mode-investigation).
        assert!(!is_clarp_release_link(
            "clarp-car-mode-investigation",
            At::Thing,
            &releases,
        ));
        // User-owned symlink outside Clarp release trees.
        assert!(!is_clarp_release_link(
            "clarp-custom",
            At::Link("/home/u/dotfiles/my-skills/clarp-custom"),
            &releases,
        ));
        // Retired Clarp release symlink is cleaned up on upgrade.
        assert!(is_clarp_release_link(
            "clarp-whatsapp",
            At::Link("/home/u/.local/share/clarp-host/releases/r1/skills/clarp-whatsapp"),
            &releases,
        ));
        // Personal standalone whatsapp skill (directory or user symlink) is never treated as Clarp's.
        assert!(!is_clarp_release_link("whatsapp", At::Thing, &releases));
        assert!(!is_clarp_release_link(
            "whatsapp",
            At::Link("/home/u/.agents/skills/whatsapp"),
            &releases,
        ));
        // Non-clarp symlink outside configured releases.
        assert!(!is_clarp_release_link(
            "my-skill",
            At::Link("/other/share/clarp-host/releases/r1/skills/my-skill"),
            &releases,
        ));

        // at_start_for removes stale Clarp links when disabled and repairs them when enabled.
        assert_eq!(at_start_for(Link::Modified, false, true), Act::Unlink);
        assert_eq!(at_start_for(Link::Modified, true, true), Act::Link);
        assert_eq!(at_start_for(Link::Modified, false, false), Act::Leave);
        assert_eq!(at_start_for(Link::Modified, true, false), Act::Leave);
    }

    #[test]
    fn repo_manifest_slims_core_to_eight_and_unlocks_former_core_skills() {
        let path =
            std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../../skills/manifest.json");
        let Ok(bytes) = std::fs::read(&path) else {
            return;
        };
        let items = manifest(Some(&bytes)).unwrap();
        assert_eq!(items.len(), 40);

        for removed in [
            "clarp-countdown",
            "clarp-podcast-history",
            "clarp-goal-bookkeeping",
            "clarp-notifications",
            "clarp-tasks",
            "clarp-whatsapp",
        ] {
            assert!(
                entry(&items, removed).unwrap().is_none(),
                "{removed} should be removed from skills/manifest.json"
            );
        }
        let calendar = entry(&items, "clarp-calendar")
            .unwrap()
            .expect("clarp-calendar must remain in skills/manifest.json");
        assert!(!default_enabled(calendar));

        let mut core_ids: Vec<String> = items
            .iter()
            .filter(|item| item.get("pack") == Some(&json!("core")))
            .map(|item| skill_id(item).unwrap())
            .collect();
        core_ids.sort();
        let expected_core = [
            "clarp-agent-communication",
            "clarp-background-jobs",
            "clarp-decisions",
            "clarp-files",
            "clarp-media",
            "clarp-self-prompt",
            "clarp-sessions",
            "clarp-sub-agents",
        ];
        assert_eq!(core_ids, expected_core);

        // Clean install enrolls only the 8 baseline core skills.
        let clean = enrolled_with(&[], &[], &items, &mut |_| true).unwrap();
        assert_eq!(clean, expected_core);

        // Former locked core skills are now unlockable (can be disabled without CoreStays).
        let roots = [(Root::Claude, Link::Healthy), (Root::Codex, Link::Healthy)];
        for id in [
            "clarp-voice-adapters",
            "clarp-stories",
            "clarp-dashboards",
            "clarp-janitors",
            "clarp-calls",
            "clarp-oracle-contact",
            "clarp-issue-reporting",
            "clarp-switch-agent-host",
            "clarp-transcription",
            "clarp-transcription-model-installation",
            "clarp-avatar-generation",
            "clarp-goal",
        ] {
            let item = entry(&items, id).unwrap().expect(id);
            assert_ne!(item.get("pack"), Some(&json!("core")), "{id}");
            assert!(!default_enabled(item), "{id} should be opt-in");
            let acts = change(Some(item), id, false, true, &roots).unwrap();
            assert_eq!(
                acts,
                vec![(Root::Claude, Act::Unlink), (Root::Codex, Act::Unlink)]
            );
        }

        // Core skills remain protected from disabling.
        let sessions = entry(&items, "clarp-sessions").unwrap();
        assert_eq!(
            change(sessions, "clarp-sessions", false, true, &roots),
            Err(Refusal::CoreStays)
        );
    }
}
