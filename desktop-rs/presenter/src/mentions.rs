//! Pure headless presenter for Composer 2.0: `@agent` mentions, `/` skills
//! discovery/ranking/completion, inline Model & Effort popover projection,
//! mode prefix formatting, and quiet Organization Policy badge evaluation.

use std::collections::HashSet;
use std::path::{Path, PathBuf};

use clarp_core::json;
use clarp_core::mention::{self, Active, Candidate};
use clarp_core::settings::Settings;
use clarp_core::tr;
use serde_json::Value;

use crate::ports::MentionDataPort;

/// How many autocomplete rows the list shows.
pub const SHOWN: usize = 8;

/// Which autocomplete trigger is active in a composer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TriggerKind {
    Agent,
    Skill,
}

/// One autocomplete row (agent or skill) in an open popover.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Entry {
    pub id: String,
    pub name: String,
    pub detail: String,
    pub prefix: &'static str,
    pub badge: String,
}

/// An open autocomplete list: the `@` or `/` token, the matching rows, and
/// the highlighted row index.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Open {
    pub kind: TriggerKind,
    pub mention: Active,
    pub entries: Vec<Entry>,
    pub current: i32,
}

/// One discovered skill from org bundle, managed skills, or local directories.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SkillItem {
    pub name: String,
    pub description: String,
    pub badge: String,
    /// Priority for ordering ties (Org=0, Managed=1, Local=2).
    pub source_rank: u8,
}

/// Projected view-model for the inline Model & Effort popover.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ModelPopoverProjection {
    pub can_switch_backend: bool,
    pub backend_ids: Vec<String>,
    pub backend_labels: Vec<String>,
    pub backend_index: i32,
    pub model_ids: Vec<String>,
    pub model_labels: Vec<String>,
    pub model_index: i32,
    pub effort_ids: Vec<String>,
    pub effort_labels: Vec<String>,
    pub effort_index: i32,
    pub pill_label: String,
}

/// The agents a draft may name: the roster's, by name.
pub fn candidates(port: &dyn MentionDataPort) -> Vec<Candidate> {
    port.roster_agents()
        .iter()
        .filter(|a| !a.janitor)
        .map(|a| Candidate {
            session: a.session.clone(),
            name: clarp_core::protocol::display_name(a).to_owned(),
            activity: a.last_activity,
        })
        .filter(|c| !c.name.is_empty())
        .collect()
}

/// The agent `text` sends to from `session`'s composer, when it names
/// another one.
pub fn route(candidates: &[Candidate], session: &str, text: &str) -> Option<Candidate> {
    mention::target(text, candidates)
        .filter(|c| c.session != session)
        .cloned()
}

/// The sent row's note in `session`'s chat: "→ name" for a message whose
/// first mention names this chat's own agent.
pub fn sent_to(candidates: &[Candidate], session: &str, text: &str) -> String {
    mention::target(text, candidates)
        .filter(|c| c.session == session)
        .map(|c| format!("→ {}", c.name))
        .unwrap_or_default()
}

// ---- `/` Skills detection, discovery, ranking & completion -----------------

/// Detects an active `/skill` token at `cursor`: a `/` at the start of the
/// text or directly after whitespace, followed by non-whitespace characters
/// up to `cursor`. URLs (`https://...`) and relative paths (`src/main.rs`)
/// never trigger because `/` is not preceded by start-of-string or whitespace.
pub fn active_skill(text: &str, cursor: usize) -> Option<Active> {
    if cursor > text.len() || !text.is_char_boundary(cursor) {
        return None;
    }
    let before = &text[..cursor];
    let start = before.rfind(|c: char| c == '/' || c.is_whitespace())?;
    if !before[start..].starts_with('/') {
        return None;
    }
    if before[..start]
        .chars()
        .next_back()
        .is_some_and(|c| !c.is_whitespace())
    {
        return None;
    }
    let query = &before[start + 1..];
    // Another `/` inside the token means a filesystem path like `/var/tmp`.
    if query.contains('/') {
        return None;
    }
    let end = cursor + text[cursor..].find(char::is_whitespace).unwrap_or(text.len() - cursor);
    Some(Active {
        start,
        end,
        query: query.to_owned(),
    })
}

/// Completes a `/skill` token with `/name ` and returns `(updated_text, cursor)`.
pub fn complete_skill(text: &str, active: &Active, name: &str) -> (String, usize) {
    let rest = &text[active.end.min(text.len())..];
    let space = if rest.starts_with(char::is_whitespace) { "" } else { " " };
    let completed = format!("{}/{name}{space}{rest}", &text[..active.start]);
    let cursor = active.start + 1 + name.len() + 1;
    (completed, cursor)
}

/// Completes an open `@agent` or `/` skill entry in `draft`.
pub fn complete_open(draft: &str, open: &Open, chosen: &Entry) -> (String, usize) {
    match open.kind {
        TriggerKind::Agent => mention::complete(draft, &open.mention, &chosen.name),
        TriggerKind::Skill => complete_skill(draft, &open.mention, &chosen.name),
    }
}

/// Computes the next autocomplete state for a composer draft/cursor update,
/// preserving the previously selected entry ID when still present.
pub fn compute_open(
    previous: Option<&Open>,
    dismissed: Option<usize>,
    at_active: Option<Active>,
    skill_active: Option<Active>,
    all_agents: &[Candidate],
    all_skills: &[SkillItem],
) -> (Option<Open>, Option<usize>) {
    let prev_id = previous
        .and_then(|o| o.entries.get(o.current as usize))
        .map(|e| e.id.as_str());
    match (at_active, skill_active) {
        (Some(active), _) => {
            if dismissed == Some(active.start) {
                (None, dismissed)
            } else {
                let ranked: Vec<Entry> = mention::rank(all_agents, &active.query, SHOWN)
                    .into_iter()
                    .map(|c| Entry {
                        id: c.session.clone(),
                        name: c.name,
                        detail: c.session,
                        prefix: "@",
                        badge: String::new(),
                    })
                    .collect();
                let current = prev_id
                    .and_then(|id| ranked.iter().position(|e| e.id == id))
                    .unwrap_or(0) as i32;
                let open = (!ranked.is_empty()).then_some(Open {
                    kind: TriggerKind::Agent,
                    mention: active,
                    entries: ranked,
                    current,
                });
                (open, None)
            }
        }
        (None, Some(active)) => {
            if dismissed == Some(active.start) {
                (None, dismissed)
            } else {
                let ranked: Vec<Entry> = rank_skills(all_skills, &active.query, SHOWN)
                    .into_iter()
                    .map(|s| Entry {
                        id: s.name.clone(),
                        name: s.name,
                        detail: s.description,
                        prefix: "/",
                        badge: s.badge,
                    })
                    .collect();
                let current = prev_id
                    .and_then(|id| ranked.iter().position(|e| e.id == id))
                    .unwrap_or(0) as i32;
                let open = (!ranked.is_empty()).then_some(Open {
                    kind: TriggerKind::Skill,
                    mention: active,
                    entries: ranked,
                    current,
                });
                (open, None)
            }
        }
        (None, None) => (None, None),
    }
}

fn subsequence(haystack: &str, needle: &str) -> bool {
    let mut chars = haystack.chars();
    needle.chars().all(|n| chars.any(|h| h == n))
}

fn match_tier(field: &str, query: &str) -> Option<u8> {
    let field = field.to_lowercase();
    if field == query {
        return Some(0);
    }
    if field.starts_with(query) {
        return Some(1);
    }
    let words: Vec<&str> = field
        .split(|c: char| !c.is_alphanumeric())
        .filter(|w| !w.is_empty())
        .collect();
    let initials: String = words.iter().filter_map(|w| w.chars().next()).collect();
    if words.iter().skip(1).any(|w| w.starts_with(query)) || initials.starts_with(query) {
        return Some(2);
    }
    if field.contains(query) {
        return Some(3);
    }
    subsequence(&field, query).then_some(4)
}

/// Ranks discovered skills by fuzzy match on name and description, prioritizing
/// Org > Managed > Local among equal matches.
pub fn rank_skills(skills: &[SkillItem], query: &str, limit: usize) -> Vec<SkillItem> {
    let query = query.trim().to_lowercase();
    let mut matched: Vec<(u8, u8, &SkillItem)> = skills
        .iter()
        .filter_map(|skill| {
            if query.is_empty() {
                return Some((0, skill.source_rank, skill));
            }
            let tier = match_tier(&skill.name, &query)
                .into_iter()
                .chain(match_tier(&skill.description, &query).map(|t| t.saturating_add(2)))
                .min()?;
            Some((tier, skill.source_rank, skill))
        })
        .collect();
    matched.sort_by(|a, b| a.0.cmp(&b.0).then(a.1.cmp(&b.1)).then(a.2.name.cmp(&b.2.name)));
    matched.into_iter().take(limit).map(|(_, _, s)| s.clone()).collect()
}

/// Extracts `name` and `description` from a `SKILL.md` frontmatter header.
pub fn parse_skill_frontmatter(content: &str, fallback_name: &str) -> (String, String) {
    let mut name = fallback_name.to_owned();
    let mut description = String::new();
    let trimmed = content.trim_start();
    if let Some(rest) = trimmed.strip_prefix("---") {
        for line in rest.lines().skip(1) {
            let line = line.trim();
            if line == "---" {
                break;
            }
            if let Some(val) = line.strip_prefix("name:") {
                let cleaned = val.trim().trim_matches('"').trim_matches('\'').trim();
                if !cleaned.is_empty() {
                    name = cleaned.to_owned();
                }
            } else if let Some(val) = line.strip_prefix("description:") {
                let cleaned = val.trim().trim_matches('"').trim_matches('\'').trim();
                if !cleaned.is_empty() {
                    description = cleaned.to_owned();
                }
            }
        }
    }
    if description.is_empty() {
        description = content
            .lines()
            .map(str::trim)
            .find(|l| {
                !l.is_empty()
                    && *l != "---"
                    && !l.starts_with("name:")
                    && !l.starts_with("description:")
            })
            .unwrap_or_default()
            .trim_start_matches('#')
            .trim()
            .to_owned();
    }
    (name, description)
}

fn read_skills_dir(
    dir: &Path,
    badge: &str,
    source_rank: u8,
    out: &mut Vec<SkillItem>,
    seen: &mut HashSet<String>,
) {
    let Ok(entries) = std::fs::read_dir(dir) else { return };
    for entry in entries.flatten() {
        let path = entry.path();
        if !path.is_dir() {
            continue;
        }
        let skill_file = path.join("SKILL.md");
        if !skill_file.is_file() {
            continue;
        }
        let folder = path
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or_default();
        if folder.is_empty() || folder.starts_with('.') {
            continue;
        }
        let content = std::fs::read_to_string(&skill_file).unwrap_or_default();
        let (name, description) = parse_skill_frontmatter(&content, folder);
        let key = name.to_lowercase();
        if seen.insert(key) {
            out.push(SkillItem {
                name,
                description,
                badge: badge.to_owned(),
                source_rank,
            });
        }
    }
}

fn org_bundle_candidates() -> Vec<PathBuf> {
    let mut paths = Vec::new();
    if let Some(env_path) = std::env::var_os("POD_ORG_BUNDLE_PATH").filter(|p| !p.is_empty()) {
        paths.push(PathBuf::from(env_path));
    }
    if let Some(home) = std::env::var_os("HOME").map(PathBuf::from) {
        paths.push(home.join(".config/pod/org/bundle.json"));
        paths.push(home.join(".config/clarp/org/bundle.json"));
    }
    paths
}

pub fn load_org_bundle_json() -> Option<Value> {
    for path in org_bundle_candidates() {
        if let Ok(text) = std::fs::read_to_string(&path)
            && let Ok(val) = serde_json::from_str::<Value>(&text)
        {
            return Some(val);
        }
    }
    None
}

/// Parses organization skills from a verified org policy bundle JSON value.
pub fn parse_org_bundle_skills(bundle: &Value) -> Vec<SkillItem> {
    let Some(skills) = bundle.get("skills").and_then(Value::as_array) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for item in skills {
        let Some(obj) = item.as_object() else { continue };
        let name = json::string(obj, "name");
        if name.is_empty() {
            continue;
        }
        let desc = json::string(obj, "description");
        let description = if desc.is_empty() {
            let content = json::string(obj, "content");
            parse_skill_frontmatter(&content, &name).1
        } else {
            desc
        };
        out.push(SkillItem {
            name,
            description,
            badge: "Org".to_owned(),
            source_rank: 0,
        });
    }
    out
}

pub fn builtin_fallback_skills() -> Vec<SkillItem> {
    vec![
        SkillItem {
            name: "plan".into(),
            description: "Scope and outline a step-by-step plan before editing".into(),
            badge: "Local".into(),
            source_rank: 2,
        },
        SkillItem {
            name: "review".into(),
            description: "Review uncommitted changes for bugs and edge cases".into(),
            badge: "Local".into(),
            source_rank: 2,
        },
        SkillItem {
            name: "summarize".into(),
            description: "Produce a crisp summary with key takeaways and next steps".into(),
            badge: "Local".into(),
            source_rank: 2,
        },
        SkillItem {
            name: "debug".into(),
            description: "Investigate a failing build, test, or error log".into(),
            badge: "Local".into(),
            source_rank: 2,
        },
    ]
}

pub fn discover_skills(workspace: &str) -> Vec<SkillItem> {
    let mut out = Vec::new();
    let mut seen = HashSet::new();

    if let Some(bundle) = load_org_bundle_json() {
        for item in parse_org_bundle_skills(&bundle) {
            if seen.insert(item.name.to_lowercase()) {
                out.push(item);
            }
        }
    }
    if let Some(home) = std::env::var_os("HOME").map(PathBuf::from) {
        read_skills_dir(&home.join(".config/pod/org-skills"), "Org", 0, &mut out, &mut seen);
        read_skills_dir(&home.join(".config/clarp/org-skills"), "Org", 0, &mut out, &mut seen);
        read_skills_dir(&home.join(".gemini/config/skills"), "Managed", 1, &mut out, &mut seen);
        read_skills_dir(&home.join(".config/clarp/skills"), "Managed", 1, &mut out, &mut seen);
        read_skills_dir(&home.join(".agents/skills"), "Local", 2, &mut out, &mut seen);
        read_skills_dir(&home.join(".claude/skills"), "Local", 2, &mut out, &mut seen);
    }

    let trimmed = workspace.trim();
    if !trimmed.is_empty() && trimmed != "~" {
        let base = Path::new(trimmed);
        read_skills_dir(&base.join(".agents/skills"), "Local", 2, &mut out, &mut seen);
        read_skills_dir(&base.join("skills"), "Local", 2, &mut out, &mut seen);
    }

    if out.is_empty() {
        out = builtin_fallback_skills();
    }
    out
}

// ---- Inline Model & Effort Popover projection ------------------------------

fn extract_id_label_pairs(values: &[Value]) -> Vec<(String, String)> {
    values
        .iter()
        .filter_map(Value::as_object)
        .map(|o| (json::string(o, "id"), json::string(o, "label")))
        .filter(|(id, _)| !id.is_empty())
        .map(|(id, label)| (id.clone(), if label.is_empty() { id } else { label }))
        .collect()
}

pub fn model_choices(port: &dyn MentionDataPort, backend: &str) -> Vec<(String, String)> {
    extract_id_label_pairs(&port.models_for_backend(backend))
}

pub fn effort_choices(
    port: &dyn MentionDataPort,
    backend: &str,
    model: &str,
) -> Vec<(String, String)> {
    extract_id_label_pairs(&port.efforts_for_model(backend, model))
}

pub fn backend_choices(port: &dyn MentionDataPort) -> Vec<(String, String)> {
    extract_id_label_pairs(&port.backend_options())
}

pub fn short_model_label(
    port: &dyn MentionDataPort,
    backend: &str,
    model: &str,
    effort: &str,
) -> String {
    let models = model_choices(port, backend);
    let efforts = effort_choices(port, backend, model);
    let model_name = if model.is_empty() || model == "model not reported" {
        let backends = backend_choices(port);
        backends
            .iter()
            .find(|(id, _)| id == backend)
            .map(|(_, l)| l.clone())
            .filter(|l| !l.is_empty())
            .unwrap_or_else(|| tr!("model" => "Default"))
    } else {
        models
            .iter()
            .find(|(id, _)| id == model)
            .map(|(_, l)| l.clone())
            .unwrap_or_else(|| model.to_owned())
    };
    if effort.is_empty() {
        model_name
    } else {
        let effort_name = efforts
            .iter()
            .find(|(id, _)| id == effort)
            .map(|(_, l)| l.clone())
            .unwrap_or_else(|| effort.to_owned());
        format!("{model_name} · {effort_name}")
    }
}

pub fn project_model_popover(
    port: &dyn MentionDataPort,
    instant: bool,
    backend: &str,
    model: &str,
    effort: &str,
) -> ModelPopoverProjection {
    let backends = backend_choices(port);
    let models = model_choices(port, backend);
    let efforts = effort_choices(port, backend, model);

    let default_label = tr!("model" => "Default");
    let model_ids: Vec<String> = std::iter::once(String::new())
        .chain(models.iter().map(|(id, _)| id.clone()))
        .collect();
    let model_labels: Vec<String> = std::iter::once(default_label.clone())
        .chain(models.iter().map(|(_, l)| l.clone()))
        .collect();
    let effort_ids: Vec<String> = std::iter::once(String::new())
        .chain(efforts.iter().map(|(id, _)| id.clone()))
        .collect();
    let effort_labels: Vec<String> = std::iter::once(default_label)
        .chain(efforts.iter().map(|(_, l)| l.clone()))
        .collect();

    let backend_index = backends
        .iter()
        .position(|(id, _)| *id == backend)
        .map_or(-1, |i| i as i32);
    let model_index = model_ids
        .iter()
        .position(|id| *id == model)
        .map_or(0, |i| i as i32);
    let effort_index = effort_ids
        .iter()
        .position(|id| *id == effort)
        .map_or(0, |i| i as i32);
    let pill_label = short_model_label(port, backend, model, effort);

    ModelPopoverProjection {
        can_switch_backend: instant,
        backend_labels: backends.iter().map(|(_, l)| l.clone()).collect(),
        backend_ids: backends.into_iter().map(|(id, _)| id).collect(),
        backend_index,
        model_ids,
        model_labels,
        model_index,
        effort_ids,
        effort_labels,
        effort_index,
        pill_label,
    }
}

/// Retains `current_effort` only if it remains valid for `(backend, next_model)`.
pub fn resolve_effort_for_model(
    port: &dyn MentionDataPort,
    backend: &str,
    next_model: &str,
    current_effort: &str,
) -> String {
    let valid = effort_choices(port, backend, next_model);
    if valid.iter().any(|(id, _)| id == current_effort) {
        current_effort.to_owned()
    } else {
        String::new()
    }
}

// ---- Draft helpers & Mode Prefix -------------------------------------------

pub fn append_folder_to_draft(existing: &str, path_text: &str) -> String {
    if existing.is_empty() {
        format!("{path_text} ")
    } else if existing.ends_with(char::is_whitespace) {
        format!("{existing}{path_text} ")
    } else {
        format!("{existing} {path_text} ")
    }
}

pub fn append_slash_trigger(existing: &str) -> String {
    if existing.is_empty() || existing.ends_with(char::is_whitespace) {
        format!("{existing}/")
    } else {
        format!("{existing} /")
    }
}

pub fn format_mode_prefix(text: &str, plan: bool, canvas: bool, research: bool) -> String {
    if !plan && !canvas && !research {
        return text.to_owned();
    }
    let mut tags = Vec::new();
    if plan {
        tags.push("[Mode: Plan: outline a clear step-by-step plan before making edits]");
    }
    if canvas {
        tags.push("[Mode: Canvas: publish the deliverable as a structured side-panel artifact]");
    }
    if research {
        tags.push("[Mode: Deep Research: investigate thoroughly across sources and cite findings]");
    }
    format!("{}\n\n{text}", tags.join("\n"))
}

// ---- Quiet Organization Policy Badge ---------------------------------------

/// Evaluates whether an organization policy restricts external sharing or
/// requires local speech-to-text (`confidential_local`), returning `(label, tooltip)`
/// or two empty strings when no restrictive policy applies.
pub fn evaluate_policy_badge(
    bundle: Option<&Value>,
    settings: &Settings,
    env_classification: Option<&str>,
) -> (String, String) {
    let mut classification = settings.string("org/effectiveClassification", "");
    let mut require_local_stt = settings.boolean("org/requireLocalStt", false);
    let mut restrict_sharing = settings.boolean("org/restrictExternalSharing", false);

    if let Some(b) = bundle {
        if let Some(c) = b.get("effective_classification").and_then(Value::as_str)
            && !c.is_empty()
        {
            classification = c.to_owned();
        }
        if b.get("require_local_stt").and_then(Value::as_bool) == Some(true) {
            require_local_stt = true;
        }
        if b.get("restrict_external_sharing").and_then(Value::as_bool) == Some(true)
            || b.get("deny_external_sharing").and_then(Value::as_bool) == Some(true)
            || b.get("allow_external_sharing").and_then(Value::as_bool) == Some(false)
        {
            restrict_sharing = true;
        }
    }

    if let Some(env_c) = env_classification.filter(|c| !c.trim().is_empty()) {
        classification = env_c.trim().to_owned();
    }

    let confidential = classification.eq_ignore_ascii_case("confidential_local");
    if confidential {
        return (
            // i18n: quiet org policy badge in composer/header when confidential_local policy is active
            tr!("Confidential · Local"),
            // i18n: hover tooltip for the confidential_local org policy badge
            tr!("Organization policy: Confidential Local. Requires local STT and restricts external sharing."),
        );
    }
    if require_local_stt && restrict_sharing {
        return (
            // i18n: quiet org policy badge when local STT and external sharing restrictions apply
            tr!("Local STT · Internal"),
            // i18n: hover tooltip when both local STT and external sharing restrictions apply
            tr!("Organization policy: Local speech-to-text is required and external sharing is restricted."),
        );
    }
    if require_local_stt {
        return (
            // i18n: quiet org policy badge when local STT is required
            tr!("Local STT"),
            // i18n: hover tooltip when local STT is required
            tr!("Organization policy: Speech-to-text is restricted to local processing."),
        );
    }
    if restrict_sharing {
        return (
            // i18n: quiet org policy badge when external sharing is restricted
            tr!("Org Internal"),
            // i18n: hover tooltip when external sharing is restricted
            tr!("Organization policy: External sharing is restricted by your organization."),
        );
    }
    (String::new(), String::new())
}

#[cfg(test)]
mod tests {
    use super::*;
    use clarp_core::protocol::Agent;
    use serde_json::json;

    #[derive(Default)]
    struct FakeMentionPort {
        agents: Vec<Agent>,
        selected: String,
        last_backend: String,
        backends: Vec<Value>,
        models: Vec<Value>,
        efforts: Vec<Value>,
    }

    impl MentionDataPort for FakeMentionPort {
        fn roster_agents(&self) -> &[Agent] {
            &self.agents
        }
        fn selected_session(&self) -> &str {
            &self.selected
        }
        fn last_backend(&self) -> String {
            self.last_backend.clone()
        }
        fn backend_options(&self) -> Vec<Value> {
            self.backends.clone()
        }
        fn models_for_backend(&self, _backend: &str) -> Vec<Value> {
            self.models.clone()
        }
        fn efforts_for_model(&self, _backend: &str, _model: &str) -> Vec<Value> {
            self.efforts.clone()
        }
    }

    fn sample_agent(session: &str, name: &str, janitor: bool, activity: i64) -> Agent {
        Agent {
            session: session.to_owned(),
            persona: name.to_owned(),
            janitor,
            last_activity: activity,
            ..Agent::default()
        }
    }

    #[test]
    fn slash_skills_trigger_at_start_or_whitespace_and_ignore_urls_and_paths() {
        assert_eq!(active_skill("/", 1), Some(Active { start: 0, end: 1, query: String::new() }));
        assert_eq!(active_skill("/sec", 4), Some(Active { start: 0, end: 4, query: "sec".into() }));
        assert_eq!(active_skill("please /rev now", 11), Some(Active { start: 7, end: 11, query: "rev".into() }));
        assert_eq!(active_skill("https://example.com", 19), None);
        assert_eq!(active_skill("src/main.rs", 11), None);
        assert_eq!(active_skill("/var/tmp", 8), None);
    }

    #[test]
    fn slash_skill_completion_inserts_trailing_space_and_places_cursor() {
        let active = active_skill("run /sec", 8).unwrap();
        let (text, cursor) = complete_skill("run /sec", &active, "security-audit");
        assert_eq!(text, "run /security-audit ");
        assert_eq!(cursor, text.len());
    }

    #[test]
    fn org_skills_rank_above_local_and_parse_from_bundle() {
        let bundle = json!({
            "effective_classification": "confidential_local",
            "require_local_stt": true,
            "skills": [
                {"name": "sales-rfp", "description": "Org RFP review", "content": "# Sales RFP"}
            ]
        });
        let mut skills = parse_org_bundle_skills(&bundle);
        assert_eq!(skills.len(), 1);
        assert_eq!(skills[0].badge, "Org");
        skills.push(SkillItem {
            name: "sales-local".into(),
            description: "Local".into(),
            badge: "Local".into(),
            source_rank: 2,
        });
        let ranked = rank_skills(&skills, "sales", 8);
        assert_eq!(ranked[0].name, "sales-rfp");
        assert_eq!(ranked[0].badge, "Org");
    }

    #[test]
    fn parse_skill_frontmatter_reads_yaml_and_falls_back_to_heading() {
        let yaml = "---\nname: 'deploy-check'\ndescription: \"Run pre-release checks\"\n---\n# Ignored";
        assert_eq!(
            parse_skill_frontmatter(yaml, "folder"),
            ("deploy-check".into(), "Run pre-release checks".into())
        );
        let plain = "# Quick Triage\nBody text";
        assert_eq!(
            parse_skill_frontmatter(plain, "triage"),
            ("triage".into(), "Quick Triage".into())
        );
    }

    #[test]
    fn quiet_policy_badge_covers_all_restriction_combinations() {
        let empty = Settings::in_memory();
        assert_eq!(evaluate_policy_badge(None, &empty, None), (String::new(), String::new()));

        let bundle = json!({"effective_classification": "confidential_local", "require_local_stt": true});
        let (label, tip) = evaluate_policy_badge(Some(&bundle), &empty, None);
        assert!(label.contains("Confidential"), "{label}");
        assert!(tip.contains("local STT"), "{tip}");

        let mut both = Settings::in_memory();
        both.set("org/requireLocalStt", true);
        both.set("org/restrictExternalSharing", true);
        assert_eq!(evaluate_policy_badge(None, &both, None).0, "Local STT · Internal");

        let mut local_only = Settings::in_memory();
        local_only.set("org/requireLocalStt", true);
        assert_eq!(evaluate_policy_badge(None, &local_only, None).0, "Local STT");

        let deny_bundle = json!({"allow_external_sharing": false});
        assert_eq!(evaluate_policy_badge(Some(&deny_bundle), &empty, None).0, "Org Internal");
    }

    #[test]
    fn mode_prefix_leaves_plain_text_untouched_and_tags_active_modes() {
        assert_eq!(format_mode_prefix("hello", false, false, false), "hello");
        let tagged = format_mode_prefix("build it", true, true, true);
        assert!(tagged.contains("Mode: Plan"));
        assert!(tagged.contains("Mode: Canvas"));
        assert!(tagged.contains("Mode: Deep Research"));
        assert!(tagged.ends_with("build it"));
    }

    #[test]
    fn candidates_exclude_janitors_and_route_skips_self_session() {
        let port = FakeMentionPort {
            agents: vec![
                sample_agent("s1", "Alice", false, 100),
                sample_agent("s2", "Bob", false, 200),
                sample_agent("j1", "Janitor", true, 300),
            ],
            ..Default::default()
        };
        let list = candidates(&port);
        assert_eq!(list.len(), 2);
        assert!(route(&list, "s1", "@Alice hi").is_none());
        assert_eq!(route(&list, "s1", "@Bob hi").unwrap().session, "s2");
        assert_eq!(sent_to(&list, "s1", "@Alice hi"), "→ Alice");
        assert_eq!(sent_to(&list, "s1", "@Bob hi"), "");
    }

    #[test]
    fn model_popover_projects_indices_default_row_and_effort_retention() {
        let port = FakeMentionPort {
            backends: vec![json!({"id": "claude", "label": "Claude"}), json!({"id": "codex", "label": "Codex"})],
            models: vec![json!({"id": "opus", "label": "Opus 4.6"}), json!({"id": "sonnet", "label": "Sonnet"})],
            efforts: vec![json!({"id": "high", "label": "High"}), json!({"id": "low", "label": "Low"})],
            ..Default::default()
        };
        let vm = project_model_popover(&port, true, "claude", "opus", "high");
        assert!(vm.can_switch_backend);
        assert_eq!(vm.backend_index, 0);
        assert_eq!(vm.model_index, 1);
        assert_eq!(vm.effort_index, 1);
        assert_eq!(vm.model_labels[0], "Default");
        assert_eq!(vm.pill_label, "Opus 4.6 · High");
        assert_eq!(resolve_effort_for_model(&port, "claude", "opus", "high"), "high");
        assert_eq!(resolve_effort_for_model(&port, "claude", "opus", "nonexistent"), "");
    }

    #[test]
    fn compute_open_preserves_selection_and_respects_dismissed_offset() {
        let agents = vec![
            Candidate { session: "s1".into(), name: "Alpha".into(), activity: 10 },
            Candidate { session: "s2".into(), name: "Almanac".into(), activity: 20 },
        ];
        let active = Active { start: 0, end: 3, query: "al".into() };
        let (open, dismissed) = compute_open(None, None, Some(active.clone()), None, &agents, &[]);
        let mut open = open.expect("popover opens");
        assert_eq!(dismissed, None);
        assert_eq!(open.entries.len(), 2);
        open.current = 1;
        let selected_id = open.entries[1].id.clone();

        // Narrowing keeps the same selected entry ID if still present.
        let (open2, _) = compute_open(Some(&open), None, Some(active.clone()), None, &agents, &[]);
        let open2 = open2.expect("popover stays open");
        assert_eq!(open2.entries[open2.current as usize].id, selected_id);

        // Dismissed at the same start offset stays closed.
        let (closed, kept_dismiss) = compute_open(None, Some(0), Some(active), None, &agents, &[]);
        assert!(closed.is_none());
        assert_eq!(kept_dismiss, Some(0));
    }

    #[test]
    fn draft_append_helpers_insert_clean_spacing() {
        assert_eq!(append_folder_to_draft("", "/tmp/a"), "/tmp/a ");
        assert_eq!(append_folder_to_draft("check ", "/tmp/a"), "check /tmp/a ");
        assert_eq!(append_folder_to_draft("check", "/tmp/a"), "check /tmp/a ");
        assert_eq!(append_slash_trigger(""), "/");
        assert_eq!(append_slash_trigger("run "), "run /");
        assert_eq!(append_slash_trigger("run"), "run /");
    }
}
