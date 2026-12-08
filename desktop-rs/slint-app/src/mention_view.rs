//! Composer 2.0 intelligence:
//! - `@agent` mentions: fuzzy autocomplete + cross-chat routing chip (`→ Mike`).
//! - `/` Skills autocomplete: discovers Organization, Managed Clarp, and Local
//!   `SKILL.md` skills with `Org` / `Managed` / `Local` badges and inserts
//!   `/skill-name ` cleanly on Enter/Tab/click.
//! - Inline Model & Effort popover directly inside the floating pill composer.
//! - Universal `+` context menu actions (folder picker, paste/screenshot,
//!   `/skills` trigger, and `Plan` / `Canvas` / `Deep Research` mode chips).
//! - Quiet Organization Policy badge (`confidential_local`, `require_local_stt`,
//!   or external sharing restrictions) with hover tooltip.

use std::cell::RefCell;
use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::time::{Duration, Instant};

use clarp_core::json;
use clarp_core::mention::{self, Active, Candidate};
use clarp_core::settings::Settings;
use clarp_core::tr;
use clarp_engine::Engine;
use serde_json::Value;
use slint::{ComponentHandle, ModelRc, SharedString, VecModel};

use crate::panes::PaneState;
use crate::{App, AppWindow, LaunchHub, MentionBridge, MentionRow, PaneView, pump_now};

/// How many autocomplete rows the list shows.
const SHOWN: usize = 8;

/// How long discovered skills stay cached before rescanning directories.
const SKILL_CACHE_TTL: Duration = Duration::from_secs(30);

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
#[derive(Debug, Clone)]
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

#[derive(Default)]
struct PopoverState {
    pane_id: String,
    session: String,
    instant: bool,
    backend: String,
    backend_ids: Vec<String>,
    model_ids: Vec<String>,
    effort_ids: Vec<String>,
}

struct SkillCache {
    workspace: String,
    fetched: Instant,
    items: Vec<SkillItem>,
}

thread_local! {
    static POPOVER: RefCell<PopoverState> = RefCell::new(PopoverState::default());
    static SKILLS: RefCell<Option<SkillCache>> = const { RefCell::new(None) };
}

/// The agents a draft may name: the roster's, by name.
pub fn candidates(engine: &Engine) -> Vec<Candidate> {
    engine
        .roster()
        .agents()
        .iter()
        .filter(|a| !a.janitor)
        .map(|a| Candidate { session: a.session.clone(), name: clarp_core::protocol::display_name(a).to_owned(), activity: a.last_activity })
        .filter(|c| !c.name.is_empty())
        .collect()
}

/// The agent `text` sends to from `session`'s composer, when it names
/// another one.
pub fn route(candidates: &[Candidate], session: &str, text: &str) -> Option<Candidate> {
    mention::target(text, candidates).filter(|c| c.session != session).cloned()
}

/// The sent row's note in `session`'s chat: "→ name" for a message whose
/// first mention names this chat's own agent.
pub fn sent_to(candidates: &[Candidate], session: &str, text: &str) -> String {
    mention::target(text, candidates).filter(|c| c.session == session).map(|c| format!("→ {}", c.name)).unwrap_or_default()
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
    if before[..start].chars().next_back().is_some_and(|c| !c.is_whitespace()) {
        return None;
    }
    let query = &before[start + 1..];
    // Another `/` inside the token means a filesystem path like `/var/tmp`.
    if query.contains('/') {
        return None;
    }
    let end = cursor + text[cursor..].find(char::is_whitespace).unwrap_or(text.len() - cursor);
    Some(Active { start, end, query: query.to_owned() })
}

/// Completes a `/skill` token with `/name ` and returns `(updated_text, cursor)`.
pub fn complete_skill(text: &str, active: &Active, name: &str) -> (String, usize) {
    let rest = &text[active.end.min(text.len())..];
    let space = if rest.starts_with(char::is_whitespace) { "" } else { " " };
    let completed = format!("{}/{name}{space}{rest}", &text[..active.start]);
    let cursor = active.start + 1 + name.len() + 1;
    (completed, cursor)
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
    let words: Vec<&str> = field.split(|c: char| !c.is_alphanumeric()).filter(|w| !w.is_empty()).collect();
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
        // Fall back to the first non-empty heading or prose line.
        description = content
            .lines()
            .map(str::trim)
            .find(|l| !l.is_empty() && *l != "---" && !l.starts_with("name:") && !l.starts_with("description:"))
            .unwrap_or_default()
            .trim_start_matches('#')
            .trim()
            .to_owned();
    }
    (name, description)
}

fn read_skills_dir(dir: &Path, badge: &str, source_rank: u8, out: &mut Vec<SkillItem>, seen: &mut HashSet<String>) {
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
        let folder = path.file_name().and_then(|n| n.to_str()).unwrap_or_default();
        if folder.is_empty() || folder.starts_with('.') {
            continue;
        }
        let content = std::fs::read_to_string(&skill_file).unwrap_or_default();
        let (name, description) = parse_skill_frontmatter(&content, folder);
        let key = name.to_lowercase();
        if seen.insert(key) {
            out.push(SkillItem { name, description, badge: badge.to_owned(), source_rank });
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

fn load_org_bundle_json() -> Option<Value> {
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
    let Some(skills) = bundle.get("skills").and_then(Value::as_array) else { return Vec::new() };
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
        out.push(SkillItem { name, description, badge: "Org".to_owned(), source_rank: 0 });
    }
    out
}

fn builtin_fallback_skills() -> Vec<SkillItem> {
    vec![
        SkillItem { name: "plan".into(), description: "Scope and outline a step-by-step plan before editing".into(), badge: "Local".into(), source_rank: 2 },
        SkillItem { name: "review".into(), description: "Review uncommitted changes for bugs and edge cases".into(), badge: "Local".into(), source_rank: 2 },
        SkillItem { name: "summarize".into(), description: "Produce a crisp summary with key takeaways and next steps".into(), badge: "Local".into(), source_rank: 2 },
        SkillItem { name: "debug".into(), description: "Investigate a failing build, test, or error log".into(), badge: "Local".into(), source_rank: 2 },
    ]
}

fn discover_skills(workspace: &str) -> Vec<SkillItem> {
    let mut out = Vec::new();
    let mut seen = HashSet::new();

    // 1. Organization skills (signed bundle + org-skills directories).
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

        // 2. Managed Clarp/Pod skills.
        read_skills_dir(&home.join(".gemini/config/skills"), "Managed", 1, &mut out, &mut seen);
        read_skills_dir(&home.join(".config/clarp/skills"), "Managed", 1, &mut out, &mut seen);

        // 3. Local user skills.
        read_skills_dir(&home.join(".agents/skills"), "Local", 2, &mut out, &mut seen);
        read_skills_dir(&home.join(".claude/skills"), "Local", 2, &mut out, &mut seen);
    }

    // 4. Workspace-local skills (if the active agent has a working directory).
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

fn cached_skills(workspace: &str) -> Vec<SkillItem> {
    SKILLS.with(|slot| {
        let mut guard = slot.borrow_mut();
        if let Some(cache) = guard.as_ref()
            && cache.workspace == workspace
            && cache.fetched.elapsed() < SKILL_CACHE_TTL
        {
            return cache.items.clone();
        }
        let items = discover_skills(workspace);
        *guard = Some(SkillCache { workspace: workspace.to_owned(), fetched: Instant::now(), items: items.clone() });
        items
    })
}

/// What a pane's composer shows of its active `@` mention or `/` skill list,
/// plus the `@` cross-chat route chip.
pub fn apply(app: &App, pane: &PaneState, view: &mut PaneView) {
    let rows: Vec<MentionRow> = pane
        .mention
        .iter()
        .flat_map(|open| open.entries.iter())
        .map(|entry| MentionRow {
            session: entry.id.clone().into(),
            name: entry.name.clone().into(),
            detail: entry.detail.clone().into(),
            prefix: entry.prefix.into(),
            badge: entry.badge.clone().into(),
        })
        .collect();
    // Sync the persistent VecModel in place so Slint keeps existing rows and
    // preserves ModelRc pointer identity on PaneView across App::refresh().
    crate::model_sync::sync_nested_model_rc(&mut view.mentions, rows);
    view.mention_current = pane.mention.as_ref().map_or(0, |o| o.current);
    // While the engine is busy elsewhere the route is the one shown.
    if !pane.draft.contains('@') {
        view.route = SharedString::new();
    } else if let Ok(engine) = app.engine.try_borrow() {
        view.route = route(&candidates(&engine), &pane.session, &pane.draft).map(|c| SharedString::from(c.name)).unwrap_or_default();
    }
}

/// The draft or its cursor moved: opens, narrows or closes `@` agent mentions
/// or `/` skills autocomplete (redraws only when the list or route changed).
pub fn scan(app: &App, pane: &str, text: &str, cursor: i32) {
    let at_active = usize::try_from(cursor).ok().and_then(|at| mention::active(text, at));
    let skill_active = if at_active.is_none() {
        usize::try_from(cursor).ok().and_then(|at| active_skill(text, at))
    } else {
        None
    };

    if at_active.is_none() && skill_active.is_none() {
        let mut fast_handled = false;
        app.change_pane(pane, |pane| {
            let no_trigger = !text.contains('@') && !pane.draft.contains('@') && !text.contains('/') && !pane.draft.contains('/');
            let unchanged_text = pane.draft == text;
            if pane.mention.is_none() && (no_trigger || unchanged_text) {
                if !unchanged_text {
                    pane.draft.clear();
                    pane.draft.push_str(text);
                }
                pane.mention_dismissed = None;
                fast_handled = true;
            }
            false
        });
        if fast_handled {
            return;
        }
    }

    let (all_agents, workspace) = {
        let engine = app.engine.borrow();
        let session = app.session_of(pane);
        let cwd = engine.roster().find(&session).map(|a| a.working_directory.clone()).unwrap_or_default();
        (candidates(&engine), cwd)
    };
    let all_skills = if skill_active.is_some() { cached_skills(&workspace) } else { Vec::new() };

    app.change_pane(pane, |pane| {
        let shown = |open: &Option<Open>| {
            open.as_ref().map(|o| (o.kind, o.entries.iter().map(|e| e.id.clone()).collect::<Vec<_>>(), o.current))
        };
        let before = (shown(&pane.mention), route(&all_agents, &pane.session, &pane.draft));
        if pane.draft != text {
            pane.draft.clear();
            pane.draft.push_str(text);
        }
        match (at_active, skill_active) {
            (Some(active), _) => {
                if pane.mention_dismissed == Some(active.start) {
                    pane.mention = None;
                } else {
                    pane.mention_dismissed = None;
                    let ranked: Vec<Entry> = mention::rank(&all_agents, &active.query, SHOWN)
                        .into_iter()
                        .map(|c| Entry { id: c.session.clone(), name: c.name, detail: c.session, prefix: "@", badge: String::new() })
                        .collect();
                    let chosen = pane.mention.as_ref().and_then(|o| o.entries.get(o.current as usize)).map(|e| e.id.clone());
                    let current = chosen.and_then(|id| ranked.iter().position(|e| e.id == id)).unwrap_or(0) as i32;
                    pane.mention = (!ranked.is_empty()).then_some(Open { kind: TriggerKind::Agent, mention: active, entries: ranked, current });
                }
            }
            (None, Some(active)) => {
                if pane.mention_dismissed == Some(active.start) {
                    pane.mention = None;
                } else {
                    pane.mention_dismissed = None;
                    let ranked: Vec<Entry> = rank_skills(&all_skills, &active.query, SHOWN)
                        .into_iter()
                        .map(|s| Entry { id: s.name.clone(), name: s.name, detail: s.description, prefix: "/", badge: s.badge })
                        .collect();
                    let chosen = pane.mention.as_ref().and_then(|o| o.entries.get(o.current as usize)).map(|e| e.id.clone());
                    let current = chosen.and_then(|id| ranked.iter().position(|e| e.id == id)).unwrap_or(0) as i32;
                    pane.mention = (!ranked.is_empty()).then_some(Open { kind: TriggerKind::Skill, mention: active, entries: ranked, current });
                }
            }
            (None, None) => {
                pane.mention = None;
                pane.mention_dismissed = None;
            }
        }
        before != (shown(&pane.mention), route(&all_agents, &pane.session, &pane.draft))
    });
}

pub fn moved(app: &App, pane: &str, index: i32) {
    app.change_pane(pane, |pane| {
        let Some(open) = pane.mention.as_mut() else { return false };
        open.current = index.clamp(0, open.entries.len() as i32 - 1);
        true
    });
}

/// Completes the `@` mention or `/` skill with row `index`'s name.
pub fn accept(app: &App, pane: &str, index: i32) {
    let Some((open, draft)) = app.with_pane(pane, |pane| (pane.mention.take(), pane.draft.clone())).and_then(|(o, d)| Some((o?, d))) else { return };
    let Some(chosen) = usize::try_from(index).ok().and_then(|i| open.entries.get(i)) else { return };
    let (text, cursor) = match open.kind {
        TriggerKind::Agent => mention::complete(&draft, &open.mention, &chosen.name),
        TriggerKind::Skill => complete_skill(&draft, &open.mention, &chosen.name),
    };
    app.set_draft_at(pane, &text, cursor);
}

pub fn dismiss(app: &App, pane: &str) {
    app.change_pane(pane, |pane| {
        pane.mention_dismissed = pane.mention.take().map(|o| o.mention.start);
        true
    });
}

/// The active pane's mention or skills list shows (Escape closes it first).
pub fn is_open(app: &App) -> bool {
    app.active_view().is_some_and(|v| slint::Model::row_count(&v.mentions) > 0)
}

pub fn dismiss_active(app: &App) {
    let id = app.active_id();
    dismiss(app, &id);
}

// ---- Inline Model & Effort Popover -----------------------------------------

fn model_choices(engine: &Engine, backend: &str) -> Vec<(String, String)> {
    engine
        .models_for_backend(backend)
        .iter()
        .filter_map(Value::as_object)
        .map(|o| (json::string(o, "id"), json::string(o, "label")))
        .filter(|(id, _)| !id.is_empty())
        .map(|(id, label)| (id.clone(), if label.is_empty() { id } else { label }))
        .collect()
}

fn effort_choices(engine: &Engine, backend: &str, model: &str) -> Vec<(String, String)> {
    engine
        .efforts_for_model(backend, model)
        .iter()
        .filter_map(Value::as_object)
        .map(|o| (json::string(o, "id"), json::string(o, "label")))
        .filter(|(id, _)| !id.is_empty())
        .map(|(id, label)| (id.clone(), if label.is_empty() { id } else { label }))
        .collect()
}

fn backend_choices(engine: &Engine) -> Vec<(String, String)> {
    engine
        .backend_options()
        .iter()
        .filter_map(Value::as_object)
        .map(|o| (json::string(o, "id"), json::string(o, "label")))
        .filter(|(id, _)| !id.is_empty())
        .map(|(id, label)| (id.clone(), if label.is_empty() { id } else { label }))
        .collect()
}

fn strings(rows: impl IntoIterator<Item = String>) -> ModelRc<SharedString> {
    ModelRc::new(VecModel::from(rows.into_iter().map(SharedString::from).collect::<Vec<_>>()))
}

fn short_model_label(engine: &Engine, backend: &str, model: &str, effort: &str) -> String {
    let models = model_choices(engine, backend);
    let efforts = effort_choices(engine, backend, model);
    let model_name = if model.is_empty() || model == "model not reported" {
        let backends = backend_choices(engine);
        backends
            .iter()
            .find(|(id, _)| id == backend)
            .map(|(_, l)| l.clone())
            .filter(|l| !l.is_empty())
            .unwrap_or_else(|| tr!("model" => "Default"))
    } else {
        models.iter().find(|(id, _)| id == model).map(|(_, l)| l.clone()).unwrap_or_else(|| model.to_owned())
    };
    if effort.is_empty() {
        model_name
    } else {
        let effort_name = efforts.iter().find(|(id, _)| id == effort).map(|(_, l)| l.clone()).unwrap_or_else(|| effort.to_owned());
        format!("{model_name} · {effort_name}")
    }
}

/// Syncs the inline composer model/effort pill label for the active pane or
/// Instant New Chat Canvas.
pub fn sync_model_pill(app: &App, window: &AppWindow) {
    let Ok(engine) = app.engine.try_borrow() else { return };
    let bridge = window.global::<MentionBridge>();
    if window.global::<LaunchHub>().get_instant_open() {
        let label = crate::launch_view::instant_model_pill(&engine);
        if bridge.get_model_pill_label() != label.as_str() {
            bridge.set_model_pill_label(label.into());
        }
        return;
    }
    let session = engine.selected_session();
    let label = match engine.roster().find(session) {
        Some(agent) => short_model_label(&engine, &agent.backend, &agent.model, &agent.effort),
        None => String::new(),
    };
    if bridge.get_model_pill_label() != label.as_str() {
        bridge.set_model_pill_label(label.into());
    }
}

/// Populates the inline Model & Effort popover for `pane_id` (or the Instant
/// New Chat Canvas when open).
pub fn open_model_popover(app: &Rc<App>, window: &AppWindow, pane_id: &str) {
    let instant = window.global::<LaunchHub>().get_instant_open();
    let engine = app.engine.borrow();
    let (session, backend, model, effort) = if instant {
        let (b, m, e) = crate::launch_view::instant_llm(&engine);
        (String::new(), b, m, e)
    } else {
        let session = app.session_of(pane_id);
        match engine.roster().find(&session) {
            Some(agent) => (session, agent.backend.clone(), agent.model.clone(), agent.effort.clone()),
            None => (session, engine.last_backend(), String::new(), String::new()),
        }
    };

    let backends = backend_choices(&engine);
    let models = model_choices(&engine, &backend);
    let efforts = effort_choices(&engine, &backend, &model);

    let default_label = tr!("model" => "Default");
    let model_ids: Vec<String> = std::iter::once(String::new()).chain(models.iter().map(|(id, _)| id.clone())).collect();
    let model_labels: Vec<String> = std::iter::once(default_label.clone()).chain(models.iter().map(|(_, l)| l.clone())).collect();
    let effort_ids: Vec<String> = std::iter::once(String::new()).chain(efforts.iter().map(|(id, _)| id.clone())).collect();
    let effort_labels: Vec<String> = std::iter::once(default_label).chain(efforts.iter().map(|(_, l)| l.clone())).collect();

    let backend_index = backends.iter().position(|(id, _)| *id == backend).map_or(-1, |i| i as i32);
    let model_index = model_ids.iter().position(|id| *id == model).map_or(0, |i| i as i32);
    let effort_index = effort_ids.iter().position(|id| *id == effort).map_or(0, |i| i as i32);

    let bridge = window.global::<MentionBridge>();
    bridge.set_can_switch_backend(instant);
    bridge.set_backend_labels(strings(backends.iter().map(|(_, l)| l.clone())));
    bridge.set_backend_index(backend_index);
    bridge.set_model_labels(strings(model_labels));
    bridge.set_model_index(model_index);
    bridge.set_effort_labels(strings(effort_labels));
    bridge.set_effort_index(effort_index);
    bridge.set_model_pill_label(short_model_label(&engine, &backend, &model, &effort).into());

    POPOVER.with(|p| {
        *p.borrow_mut() = PopoverState {
            pane_id: pane_id.to_owned(),
            session,
            instant,
            backend,
            backend_ids: backends.into_iter().map(|(id, _)| id).collect(),
            model_ids,
            effort_ids,
        };
    });
}

pub fn pick_backend(app: &Rc<App>, window: &AppWindow, pane_id: &str, index: i32) {
    let (instant, chosen) = POPOVER.with(|p| {
        let s = p.borrow();
        (s.instant, usize::try_from(index).ok().and_then(|i| s.backend_ids.get(i).cloned()))
    });
    let Some(backend) = chosen else { return };
    if instant {
        crate::launch_view::set_instant_backend(app, window, &backend);
        open_model_popover(app, window, pane_id);
    }
}

pub fn pick_model(app: &Rc<App>, window: &AppWindow, pane_id: &str, index: i32) {
    let (instant, session, backend, chosen) = POPOVER.with(|p| {
        let s = p.borrow();
        (s.instant, s.session.clone(), s.backend.clone(), usize::try_from(index).ok().and_then(|i| s.model_ids.get(i).cloned()))
    });
    let Some(model) = chosen else { return };
    if instant {
        crate::launch_view::set_instant_model(app, window, &model);
        open_model_popover(app, window, pane_id);
        return;
    }
    if session.is_empty() {
        return;
    }
    let effort = {
        let engine = app.engine.borrow();
        let current_effort = engine.roster().find(&session).map(|a| a.effort.clone()).unwrap_or_default();
        let valid = effort_choices(&engine, &backend, &model);
        if valid.iter().any(|(id, _)| *id == current_effort) { current_effort } else { String::new() }
    };
    app.engine.borrow_mut().set_agent_llm(&session, &model, &effort);
    pump_now(app);
    sync_model_pill(app, window);
}

pub fn pick_effort(app: &Rc<App>, window: &AppWindow, pane_id: &str, index: i32) {
    let (instant, session, chosen) = POPOVER.with(|p| {
        let s = p.borrow();
        (s.instant, s.session.clone(), usize::try_from(index).ok().and_then(|i| s.effort_ids.get(i).cloned()))
    });
    let Some(effort) = chosen else { return };
    if instant {
        crate::launch_view::set_instant_effort(app, window, &effort);
        open_model_popover(app, window, pane_id);
        return;
    }
    if session.is_empty() {
        return;
    }
    let model = app.engine.borrow().roster().find(&session).map(|a| a.model.clone()).unwrap_or_default();
    app.engine.borrow_mut().set_agent_llm(&session, &model, &effort);
    pump_now(app);
    open_model_popover(app, window, pane_id);
    sync_model_pill(app, window);
}

// ---- Universal `+` Context Menu actions & Mode Chips -----------------------

/// Opens a native folder picker off the UI thread and inserts the chosen
/// workspace/folder path into the composer draft (or updates Instant New Chat's
/// directory when the Instant canvas is open).
pub fn attach_folder(app: &Rc<App>, window: &AppWindow, pane_id: &str) {
    if window.global::<LaunchHub>().get_instant_open() {
        crate::launch_view::pick_instant_folder();
        return;
    }
    let pane = pane_id.to_owned();
    let _ = app;
    let spawned = std::thread::Builder::new().name("attach-folder-dialog".into()).spawn(move || {
        // i18n: composer "+" menu, title of the native folder chooser
        let title = tr!("Attach folder or workspace");
        let Some(folder) = rfd::FileDialog::new().set_title(title).pick_folder() else { return };
        let path_text = folder.to_string_lossy().into_owned();
        let _ = slint::invoke_from_event_loop(move || {
            if let Some(app) = crate::app() {
                let existing = app.with_pane(&pane, |p| p.draft.clone()).unwrap_or_default();
                let next = if existing.is_empty() {
                    format!("{path_text} ")
                } else if existing.ends_with(char::is_whitespace) {
                    format!("{existing}{path_text} ")
                } else {
                    format!("{existing} {path_text} ")
                };
                let cursor = next.len();
                app.set_draft_at(&pane, &next, cursor);
                app.focus_composer();
            }
        });
    });
    if let Err(error) = spawned {
        eprintln!("clarp-slint: cannot open folder chooser: {error}");
    }
}

/// Tries clipboard image paste first; if no image is on the clipboard, captures
/// a screenshot off the UI thread and attaches it cleanly.
pub fn capture_or_paste(app: &Rc<App>, pane_id: &str) {
    let session = app.session_of(pane_id);
    if session.is_empty() {
        return;
    }
    let pasted = crate::platform::clipboard::paste_image(&mut app.engine.borrow_mut(), &session);
    if pasted {
        pump_now(app);
        return;
    }
    // Fall back to capturing a screenshot via platform CLI into a temp PNG.
    let target_session = session;
    let spawned = std::thread::Builder::new().name("capture-screenshot".into()).spawn(move || {
        let stamp = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_millis());
        let out_path = std::env::temp_dir().join(format!("pod-capture-{stamp}.png"));
        let ok = capture_screen_to(&out_path);
        let _ = slint::invoke_from_event_loop(move || {
            if let Some(app) = crate::app() {
                if ok && out_path.is_file() {
                    app.engine.borrow_mut().attach_file(&target_session, &out_path);
                } else {
                    // i18n: composer "+" menu notice when clipboard holds no image and no screen capture tool succeeded
                    app.engine.borrow_mut().report_error(&tr!("No image on clipboard; copy an image or use Attach file."));
                }
                pump_now(&app);
            }
        });
    });
    if let Err(error) = spawned {
        eprintln!("clarp-slint: cannot start screenshot capture: {error}");
    }
}

fn capture_screen_to(path: &Path) -> bool {
    let path_str = path.to_string_lossy().into_owned();
    #[cfg(target_os = "macos")]
    {
        return std::process::Command::new("screencapture")
            .args(["-i", "-x", &path_str])
            .status()
            .is_ok_and(|s| s.success());
    }
    #[cfg(target_os = "linux")]
    {
        // Try Wayland `grim`, then `gnome-screenshot`, then `scrot`, then `import`.
        for (cmd, args) in [
            ("grim", vec![path_str.as_str()]),
            ("gnome-screenshot", vec!["-f", path_str.as_str()]),
            ("scrot", vec![path_str.as_str()]),
        ] {
            if std::process::Command::new(cmd).args(args).status().is_ok_and(|s| s.success()) {
                return true;
            }
        }
        return false;
    }
    #[cfg(not(any(target_os = "macos", target_os = "linux")))]
    {
        let _ = path_str;
        false
    }
}

/// Inserts `/` at the end of the draft and triggers the Skills autocomplete popover.
pub fn trigger_skills(app: &Rc<App>, pane_id: &str) {
    let existing = app.with_pane(pane_id, |p| p.draft.clone()).unwrap_or_default();
    let next = if existing.is_empty() || existing.ends_with(char::is_whitespace) {
        format!("{existing}/")
    } else {
        format!("{existing} /")
    };
    let cursor = next.len();
    app.set_draft_at(pane_id, &next, cursor);
    scan(app, pane_id, &next, cursor as i32);
}

/// Applies active composer mode toggle chips (`Plan`, `Canvas`, `Deep Research`)
/// as clean prompt prefixes when sending; returns `text` untouched when no mode
/// chips are enabled.
pub fn apply_mode_prefix(window: &AppWindow, text: &str) -> String {
    let bridge = window.global::<MentionBridge>();
    let plan = bridge.get_mode_plan();
    let canvas = bridge.get_mode_canvas();
    let research = bridge.get_mode_research();
    format_mode_prefix(text, plan, canvas, research)
}

pub fn format_mode_prefix(text: &str, plan: bool, canvas: bool, research: bool) -> String {
    if !plan && !canvas && !research {
        return text.to_owned();
    }
    let mut tags = Vec::new();
    if plan {
        tags.push("[Mode: Plan — outline a clear step-by-step plan before making edits]");
    }
    if canvas {
        tags.push("[Mode: Canvas — publish the deliverable as a structured side-panel artifact]");
    }
    if research {
        tags.push("[Mode: Deep Research — investigate thoroughly across sources and cite findings]");
    }
    format!("{}\n\n{text}", tags.join("\n"))
}

// ---- Quiet Organization Policy Badge (Blueprint #10) -----------------------

/// Evaluates whether an organization policy restricts external sharing or
/// requires local speech-to-text (`confidential_local`), returning `(label, tooltip)`
/// or two empty strings when no restrictive policy applies.
pub fn evaluate_policy_badge(bundle: Option<&Value>, settings: &Settings, env_classification: Option<&str>) -> (String, String) {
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
            tr!("Organization policy: Confidential Local — local STT required and external sharing restricted."),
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

/// Refreshes the quiet org policy badge on `MentionBridge`.
pub fn sync_policy_badge(app: &App, window: &AppWindow) {
    let Ok(engine) = app.engine.try_borrow() else { return };
    let bundle = load_org_bundle_json();
    let env_class = std::env::var("POD_ORG_CLASSIFICATION")
        .ok()
        .filter(|s| !s.is_empty())
        .or_else(|| std::env::var("CLARP_ORG_CLASSIFICATION").ok().filter(|s| !s.is_empty()));
    let (label, tip) = evaluate_policy_badge(bundle.as_ref(), engine.settings(), env_class.as_deref());
    let bridge = window.global::<MentionBridge>();
    if bridge.get_policy_label() != label.as_str() {
        bridge.set_policy_label(label.into());
    }
    if bridge.get_policy_tooltip() != tip.as_str() {
        bridge.set_policy_tooltip(tip.into());
    }
}

/// Wires all Composer 2.0 `MentionBridge` callbacks.
pub fn wire(window: &AppWindow) {
    use crate::with_window;
    let bridge = window.global::<MentionBridge>();
    bridge.on_scan(|pane, text, cursor| with_window(|app, _| scan(app, &pane, &text, cursor)));
    bridge.on_select(|pane, index| with_window(|app, _| moved(app, &pane, index)));
    bridge.on_accept(|pane, index| with_window(|app, _| accept(app, &pane, index)));
    bridge.on_dismiss(|pane| with_window(|app, _| dismiss(app, &pane)));
    bridge.on_open_model_popover(|pane| with_window(|app, window| open_model_popover(app, window, &pane)));
    bridge.on_pick_backend(|pane, index| with_window(|app, window| pick_backend(app, window, &pane, index)));
    bridge.on_pick_model(|pane, index| with_window(|app, window| pick_model(app, window, &pane, index)));
    bridge.on_pick_effort(|pane, index| with_window(|app, window| pick_effort(app, window, &pane, index)));
    bridge.on_open_agent_profile(|pane| {
        with_window(|app, window| {
            let session = app.session_of(&pane);
            if !session.is_empty() {
                crate::profile_view::open(app, window, &session);
            }
        })
    });
    bridge.on_attach_folder(|pane| with_window(|app, window| attach_folder(app, window, &pane)));
    bridge.on_capture_or_paste(|pane| with_window(|app, _| capture_or_paste(app, &pane)));
    bridge.on_trigger_skills(|pane| with_window(|app, _| trigger_skills(app, &pane)));
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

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
        skills.push(SkillItem { name: "sales-local".into(), description: "Local".into(), badge: "Local".into(), source_rank: 2 });
        let ranked = rank_skills(&skills, "sales", 8);
        assert_eq!(ranked[0].name, "sales-rfp");
        assert_eq!(ranked[0].badge, "Org");
    }

    #[test]
    fn quiet_policy_badge_detects_confidential_local_and_hides_when_unrestricted() {
        let empty = Settings::in_memory();
        assert_eq!(evaluate_policy_badge(None, &empty, None), (String::new(), String::new()));

        let bundle = json!({"effective_classification": "confidential_local", "require_local_stt": true});
        let (label, tip) = evaluate_policy_badge(Some(&bundle), &empty, None);
        assert!(label.contains("Confidential"), "{label}");
        assert!(tip.contains("local STT"), "{tip}");

        let mut local_only = Settings::in_memory();
        local_only.set("org/requireLocalStt", true);
        let (label, _) = evaluate_policy_badge(None, &local_only, None);
        assert_eq!(label, "Local STT");
    }

    #[test]
    fn mode_prefix_leaves_plain_text_untouched_and_tags_active_modes() {
        assert_eq!(format_mode_prefix("hello", false, false, false), "hello");
        let tagged = format_mode_prefix("build it", true, true, false);
        assert!(tagged.contains("Mode: Plan") && tagged.contains("Mode: Canvas") && tagged.ends_with("build it"));
    }
}
