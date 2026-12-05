//! Tracked user intentions unified with live Host Goals, Plans, and Processes.
//!
//! Tracked intentions persist under `<data_dir>/intentions/items.json` (and can
//! auto-seed from `<data_dir>/intentions/issue_register.json` or via
//! `POST /intentions/import`). Every read enriches tracked items with live Host
//! agent/helper state and projects active Goals, Plans, and native Codex goals
//! from `app.fleet.directory()` so the Intentions tab is always fed by real
//! Host state rather than a disconnected tracker.
//!
//! Routes:
//! - `GET /intentions` — list unified intentions (tracked + live Goals/Plans) + counts.
//! - `GET /intentions/{id}` — load a single intention by id.
//! - `PUT /intentions/{id}` — create or update a tracked intention.
//! - `DELETE /intentions/{id}` — remove a tracked intention.
//! - `POST /intentions/import` — merge tracked intentions (canonical or `issue_register.json`).

use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Path, PathBuf};

use axum::body::Bytes;
use axum::extract::{Path as AxumPath, State};
use axum::http::StatusCode;
use axum::routing::{get, post};
use axum::{Json, Router};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::edge::{ApiError, App};
use crate::fleet::Member;

const ITEMS_FILE: &str = "items.json";
const SEED_REGISTER_FILE: &str = "issue_register.json";

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct IntentionEvidence {
    #[serde(default = "default_evidence_kind")]
    pub kind: String,
    #[serde(default)]
    pub label: String,
    #[serde(default)]
    pub target: String,
}

fn default_evidence_kind() -> String {
    "note".to_string()
}

#[derive(Debug, Clone, Serialize, Deserialize, Default, PartialEq)]
pub struct TrackedIntentionRecord {
    pub id: String,
    pub title: String,
    #[serde(default)]
    pub summary: String,
    #[serde(default = "default_open_status")]
    pub status: String,
    #[serde(default)]
    pub source_prompts: Vec<String>,
    #[serde(default)]
    pub owner_session: String,
    #[serde(default)]
    pub owner_name: String,
    #[serde(default)]
    pub worker_sessions: Vec<String>,
    #[serde(default)]
    pub progress: Option<f64>,
    #[serde(default)]
    pub completed_steps: usize,
    #[serde(default)]
    pub total_steps: usize,
    #[serde(default)]
    pub checkpoint: String,
    #[serde(default)]
    pub evidence: Vec<IntentionEvidence>,
    #[serde(default)]
    pub linked_plan_id: String,
    #[serde(default)]
    pub updated_at: i64,
}

fn default_open_status() -> String {
    "open".to_string()
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct IntentionView {
    pub id: String,
    pub title: String,
    pub summary: String,
    pub status: String,
    pub source_prompts: Vec<String>,
    pub owner_session: String,
    pub owner_name: String,
    pub worker_sessions: Vec<String>,
    pub live_state: String,
    pub progress: f64,
    pub completed_steps: usize,
    pub total_steps: usize,
    pub checkpoint: String,
    pub evidence: Vec<IntentionEvidence>,
    pub linked_plan_id: String,
    pub source: String,
    pub updated_at: i64,
}

#[derive(Debug, Deserialize)]
struct RegisterSeedItem {
    id: String,
    title: String,
    #[serde(default)]
    status: String,
    #[serde(default)]
    prompts: Vec<String>,
    #[serde(default)]
    evidence_or_next_action: String,
    #[serde(default)]
    owner: String,
}

#[derive(Debug, Deserialize)]
struct UpsertIntentionRequest {
    #[serde(default)]
    title: Option<String>,
    #[serde(default)]
    summary: Option<String>,
    #[serde(default)]
    status: Option<String>,
    #[serde(default)]
    source_prompts: Option<Vec<String>>,
    #[serde(default)]
    owner_session: Option<String>,
    #[serde(default)]
    owner_name: Option<String>,
    #[serde(default)]
    worker_sessions: Option<Vec<String>>,
    #[serde(default)]
    progress: Option<f64>,
    #[serde(default)]
    completed_steps: Option<usize>,
    #[serde(default)]
    total_steps: Option<usize>,
    #[serde(default)]
    checkpoint: Option<String>,
    #[serde(default)]
    evidence: Option<Vec<IntentionEvidence>>,
    #[serde(default)]
    linked_plan_id: Option<String>,
}

fn intentions_root(app: &App) -> PathBuf {
    app.config.data_dir.join("intentions")
}

pub fn valid_id(raw: &str) -> bool {
    let bytes = raw.as_bytes();
    if bytes.is_empty() || bytes.len() > 96 {
        return false;
    }
    let first = bytes[0];
    if !(first.is_ascii_alphanumeric()) {
        return false;
    }
    bytes
        .iter()
        .all(|b| b.is_ascii_alphanumeric() || matches!(*b, b'-' | b'_' | b':' | b'.'))
}

pub fn normalize_status(raw: &str) -> &'static str {
    match raw.trim().to_ascii_lowercase().as_str() {
        "active" | "in_progress" | "in-progress" | "running" | "working" => "active",
        "partial" => "partial",
        "verify" | "verifying" | "review" | "in_review" => "verify",
        "blocked" | "paused" | "failed" | "limited" | "usage_limited" | "budget_limited" => {
            "blocked"
        }
        "done" | "completed" | "complete" | "answered" | "closed_with_evidence" => "done",
        "closed" | "closed_superseded" | "superseded" | "cancelled" => "closed",
        _ => "open",
    }
}

fn status_rank(status: &str) -> u8 {
    match status {
        "blocked" => 0,
        "active" => 1,
        "verify" => 2,
        "partial" => 3,
        "open" => 4,
        "done" => 5,
        "closed" => 6,
        _ => 7,
    }
}

fn default_progress_for_status(status: &str) -> f64 {
    match status {
        "done" | "closed" => 1.0,
        "verify" => 0.85,
        "partial" => 0.5,
        "active" => 0.35,
        "blocked" => 0.25,
        _ => 0.0,
    }
}

fn clamp_progress(val: f64) -> f64 {
    if val.is_nan() {
        0.0
    } else {
        val.clamp(0.0, 1.0)
    }
}

fn slugify_session_hint(owner: &str) -> String {
    let head = owner.split('(').next().unwrap_or(owner).trim();
    let mut out = String::new();
    let mut last_dash = false;
    for ch in head.chars() {
        if ch.is_ascii_alphanumeric() {
            out.push(ch.to_ascii_lowercase());
            last_dash = false;
        } else if !last_dash && !out.is_empty() {
            out.push('-');
            last_dash = true;
        }
    }
    out.trim_matches('-').to_string()
}

fn extract_evidence_from_text(text: &str, prompts: &[String]) -> Vec<IntentionEvidence> {
    let mut out: Vec<IntentionEvidence> = Vec::new();
    let mut seen: HashSet<(String, String)> = HashSet::new();

    for prompt in prompts {
        let trimmed = prompt.trim();
        if !trimmed.is_empty() && seen.insert(("prompt".to_string(), trimmed.to_string())) {
            out.push(IntentionEvidence {
                kind: "prompt".to_string(),
                label: trimmed.to_string(),
                target: trimmed.to_string(),
            });
        }
    }

    for token in text.split_whitespace() {
        let clean = token.trim_matches(|c: char| {
            matches!(
                c,
                ',' | '.' | ';' | ':' | '(' | ')' | '[' | ']' | '"' | '\''
            )
        });
        if clean.starts_with("https://") || clean.starts_with("http://") {
            if seen.insert(("url".to_string(), clean.to_string())) {
                out.push(IntentionEvidence {
                    kind: "url".to_string(),
                    label: clean.to_string(),
                    target: clean.to_string(),
                });
            }
        } else if let Some(rest) = clean.strip_prefix('#') {
            if !rest.is_empty()
                && rest.chars().all(|c| c.is_ascii_digit())
                && seen.insert(("pr".to_string(), clean.to_string()))
            {
                out.push(IntentionEvidence {
                    kind: "pr".to_string(),
                    label: format!("PR {clean}"),
                    target: clean.to_string(),
                });
            }
        } else if clean.contains('#') && clean.contains('/') {
            let parts: Vec<&str> = clean.split('#').collect();
            if parts.len() == 2
                && !parts[1].is_empty()
                && parts[1].chars().all(|c| c.is_ascii_digit())
                && seen.insert(("pr".to_string(), clean.to_string()))
            {
                out.push(IntentionEvidence {
                    kind: "pr".to_string(),
                    label: clean.to_string(),
                    target: format!("https://github.com/{}/pull/{}", parts[0], parts[1]),
                });
            }
        } else if clean.starts_with("wt-")
            || clean.starts_with("feat/")
            || clean.starts_with("fix/")
        {
            if seen.insert(("branch".to_string(), clean.to_string())) {
                out.push(IntentionEvidence {
                    kind: "branch".to_string(),
                    label: clean.to_string(),
                    target: clean.to_string(),
                });
            }
        }
    }

    if !text.trim().is_empty() {
        out.push(IntentionEvidence {
            kind: "note".to_string(),
            label: "Audit / checkpoint".to_string(),
            target: text.trim().to_string(),
        });
    }

    out
}

fn record_from_register_seed(seed: RegisterSeedItem, now_ms: i64) -> TrackedIntentionRecord {
    let status = normalize_status(&seed.status).to_string();
    let owner_name = seed
        .owner
        .split('(')
        .next()
        .unwrap_or(&seed.owner)
        .trim()
        .to_string();
    let owner_session = slugify_session_hint(&seed.owner);
    let evidence = extract_evidence_from_text(&seed.evidence_or_next_action, &seed.prompts);
    let completed_steps = usize::from(matches!(status.as_str(), "done" | "closed"));
    TrackedIntentionRecord {
        id: seed.id.trim().to_string(),
        title: seed.title.trim().to_string(),
        summary: seed.evidence_or_next_action.trim().to_string(),
        status: status.clone(),
        source_prompts: seed.prompts,
        owner_session,
        owner_name,
        worker_sessions: Vec::new(),
        progress: Some(default_progress_for_status(&status)),
        completed_steps,
        total_steps: 1,
        checkpoint: seed.evidence_or_next_action.trim().to_string(),
        evidence,
        linked_plan_id: String::new(),
        updated_at: now_ms,
    }
}

fn parse_import_payload(bytes: &[u8], now_ms: i64) -> Result<Vec<TrackedIntentionRecord>, String> {
    let val: Value = serde_json::from_slice(bytes).map_err(|e| format!("invalid JSON: {e}"))?;
    let arr = if let Some(items) = val.as_array() {
        items.clone()
    } else if let Some(items) = val.get("items").and_then(Value::as_array) {
        items.clone()
    } else if let Some(items) = val.get("intentions").and_then(Value::as_array) {
        items.clone()
    } else {
        return Err("expected a JSON array or object with 'items'/'intentions' array".to_string());
    };

    let mut parsed = Vec::with_capacity(arr.len());
    for entry in arr {
        let is_register_seed = entry.get("evidence_or_next_action").is_some()
            || (entry.get("prompts").is_some() && entry.get("source_prompts").is_none());
        if is_register_seed {
            let seed: RegisterSeedItem =
                serde_json::from_value(entry).map_err(|e| format!("invalid register item: {e}"))?;
            if valid_id(seed.id.trim()) {
                parsed.push(record_from_register_seed(seed, now_ms));
            }
        } else {
            let mut rec: TrackedIntentionRecord = serde_json::from_value(entry)
                .map_err(|e| format!("invalid intention item: {e}"))?;
            rec.id = rec.id.trim().to_string();
            if !valid_id(&rec.id) {
                continue;
            }
            rec.status = normalize_status(&rec.status).to_string();
            if rec.updated_at <= 0 {
                rec.updated_at = now_ms;
            }
            parsed.push(rec);
        }
    }
    Ok(parsed)
}

fn load_tracked_records(root: &Path, now_ms: i64) -> Vec<TrackedIntentionRecord> {
    let items_path = root.join(ITEMS_FILE);
    if let Ok(bytes) = std::fs::read(&items_path)
        && let Ok(records) = parse_import_payload(&bytes, now_ms)
    {
        return records;
    }
    let seed_path = root.join(SEED_REGISTER_FILE);
    if let Ok(bytes) = std::fs::read(&seed_path)
        && let Ok(records) = parse_import_payload(&bytes, now_ms)
    {
        return records;
    }
    Vec::new()
}

fn save_tracked_records(root: &Path, records: &[TrackedIntentionRecord]) -> Result<(), ApiError> {
    std::fs::create_dir_all(root).map_err(|e| {
        ApiError::new(
            StatusCode::INTERNAL_SERVER_ERROR,
            format!("failed creating intentions directory: {e}"),
        )
    })?;
    let bytes = serde_json::to_vec_pretty(&json!({ "items": records })).map_err(|e| {
        ApiError::new(
            StatusCode::INTERNAL_SERVER_ERROR,
            format!("failed serializing intentions: {e}"),
        )
    })?;
    std::fs::write(root.join(ITEMS_FILE), bytes).map_err(|e| {
        ApiError::new(
            StatusCode::INTERNAL_SERVER_ERROR,
            format!("failed writing intentions: {e}"),
        )
    })?;
    Ok(())
}

struct LiveGoalInfo {
    plan_id: String,
    title: String,
    status: String,
    completed_steps: usize,
    total_steps: usize,
    checkpoint: String,
    updated_at: i64,
    owner_session: String,
    owner_name: String,
    worker_sessions: Vec<String>,
    live_state: String,
    source: &'static str,
}

fn member_live_state(member: &Member, has_active_helper: bool) -> String {
    let view = member.agent.view();
    if view.status.live.is_some() {
        return "working".to_string();
    }
    if view.jobs.iter().any(|job| job.status.is_active()) {
        return "job_running".to_string();
    }
    if has_active_helper {
        return "helper_working".to_string();
    }
    if let Some(state) = member.shown_helper_state() {
        return state.to_string();
    }
    "idle".to_string()
}

fn extract_goal_checkpoint(plan: &Value) -> (usize, usize, String) {
    let mut completed = 0usize;
    let mut total = 0usize;
    let mut active_title: Option<String> = None;
    let mut pending_title: Option<String> = None;
    let mut last_done_title: Option<String> = None;

    if let Some(items) = plan.get("items").and_then(Value::as_array) {
        for item in items {
            let status = item.get("status").and_then(Value::as_str).unwrap_or("");
            let title = item
                .get("title")
                .and_then(Value::as_str)
                .unwrap_or("")
                .trim();
            total += 1;
            match status {
                "completed" | "done" => {
                    completed += 1;
                    if !title.is_empty() {
                        last_done_title = Some(title.to_string());
                    }
                }
                "in_progress" | "active" => {
                    if active_title.is_none() && !title.is_empty() {
                        active_title = Some(title.to_string());
                    }
                }
                _ => {
                    if pending_title.is_none() && !title.is_empty() {
                        pending_title = Some(title.to_string());
                    }
                }
            }
            if let Some(subs) = item.get("subtasks").and_then(Value::as_array) {
                for sub in subs {
                    let sub_status = sub.get("status").and_then(Value::as_str).unwrap_or("");
                    total += 1;
                    if matches!(sub_status, "completed" | "done") {
                        completed += 1;
                    }
                }
            }
        }
    }

    let checkpoint = active_title
        .map(|t| format!("In progress: {t}"))
        .or_else(|| pending_title.map(|t| format!("Next: {t}")))
        .or_else(|| last_done_title.map(|t| format!("Completed: {t}")))
        .unwrap_or_default();
    (completed, total, checkpoint)
}

fn build_unified_intentions(app: &App) -> Vec<IntentionView> {
    let now_ms = app.clock.now_ms();
    let root = intentions_root(app);
    let tracked = load_tracked_records(&root, now_ms);
    let directory = app.fleet.directory();

    let mut helpers_by_parent: HashMap<&str, Vec<&Member>> = HashMap::new();
    let mut member_by_session: HashMap<String, &Member> = HashMap::new();
    let mut member_by_persona: HashMap<String, &Member> = HashMap::new();

    for member in &directory.members {
        if member.record.deleted_at_ms.is_some() {
            continue;
        }
        member_by_session.insert(member.record.session.to_ascii_lowercase(), member.as_ref());
        member_by_persona.insert(member.record.persona.to_ascii_lowercase(), member.as_ref());
        if let Some(parent_id) = member.record.parent_agent_id.as_deref()
            && member.record.archived_at_ms.is_none()
        {
            helpers_by_parent
                .entry(parent_id)
                .or_default()
                .push(member.as_ref());
        }
    }

    let mut live_goals_by_id: BTreeMap<String, LiveGoalInfo> = BTreeMap::new();
    for member in &directory.members {
        if member.record.deleted_at_ms.is_some()
            || member.record.archived_at_ms.is_some()
            || member.record.is_janitor
        {
            continue;
        }
        let children = helpers_by_parent
            .get(member.record.agent_id.as_str())
            .cloned()
            .unwrap_or_default();
        let has_active_helper = children.iter().any(|child| {
            child.agent.view().status.live.is_some()
                || matches!(child.shown_helper_state(), Some("running" | "working"))
        });
        let worker_sessions: Vec<String> = children
            .iter()
            .map(|child| child.record.session.clone())
            .collect();
        let live_state = member_live_state(member.as_ref(), has_active_helper);
        let owner_name = if member.record.persona.is_empty() {
            member.record.session.clone()
        } else {
            member.record.persona.clone()
        };

        let view = member.agent.view();
        if let Some(plans) = view.books.goals.list(now_ms).as_array() {
            for plan in plans {
                let plan_id = plan
                    .get("plan_id")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .trim();
                let title = plan
                    .get("title")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .trim();
                if plan_id.is_empty() || title.is_empty() {
                    continue;
                }
                let raw_status = plan
                    .get("status")
                    .and_then(Value::as_str)
                    .unwrap_or("active");
                let status = normalize_status(raw_status).to_string();
                let (completed, total, checkpoint) = extract_goal_checkpoint(plan);
                let updated_at = plan
                    .get("updated_at")
                    .and_then(Value::as_i64)
                    .or_else(|| plan.get("created_at").and_then(Value::as_i64))
                    .unwrap_or(now_ms);
                live_goals_by_id.insert(
                    plan_id.to_string(),
                    LiveGoalInfo {
                        plan_id: plan_id.to_string(),
                        title: title.to_string(),
                        status,
                        completed_steps: completed,
                        total_steps: total,
                        checkpoint,
                        updated_at,
                        owner_session: member.record.session.clone(),
                        owner_name: owner_name.clone(),
                        worker_sessions: worker_sessions.clone(),
                        live_state: live_state.clone(),
                        source: "goal",
                    },
                );
            }
        }

        if let Some(native_goal) = &view.native_goal {
            let public = native_goal.public();
            let objective = public
                .get("objective")
                .and_then(Value::as_str)
                .unwrap_or("")
                .trim();
            if !objective.is_empty() {
                let raw_status = public
                    .get("status")
                    .and_then(Value::as_str)
                    .unwrap_or("active");
                let status = normalize_status(raw_status).to_string();
                let updated_at = public
                    .get("updated_at")
                    .and_then(Value::as_i64)
                    .unwrap_or(now_ms);
                let key = format!("native-goal:{}", member.record.agent_id);
                let completed_steps = usize::from(matches!(status.as_str(), "done" | "closed"));
                live_goals_by_id.insert(
                    key.clone(),
                    LiveGoalInfo {
                        plan_id: key,
                        title: objective.to_string(),
                        status,
                        completed_steps,
                        total_steps: 1,
                        checkpoint: String::new(),
                        updated_at,
                        owner_session: member.record.session.clone(),
                        owner_name: owner_name.clone(),
                        worker_sessions: worker_sessions.clone(),
                        live_state: live_state.clone(),
                        source: "native_goal",
                    },
                );
            }
        }
    }

    let mut covered_plan_ids: HashSet<String> = HashSet::new();
    let mut results: Vec<IntentionView> = Vec::new();

    for rec in tracked {
        let status = normalize_status(&rec.status).to_string();
        let matched_member = (!rec.owner_session.is_empty())
            .then(|| {
                member_by_session
                    .get(&rec.owner_session.to_ascii_lowercase())
                    .copied()
            })
            .flatten()
            .or_else(|| {
                (!rec.owner_name.is_empty())
                    .then(|| {
                        member_by_persona
                            .get(&rec.owner_name.to_ascii_lowercase())
                            .copied()
                    })
                    .flatten()
            });

        let mut owner_session = rec.owner_session.clone();
        let mut owner_name = rec.owner_name.clone();
        let mut worker_sessions = rec.worker_sessions.clone();
        let mut live_state = "idle".to_string();

        if let Some(member) = matched_member {
            owner_session = member.record.session.clone();
            if owner_name.is_empty() {
                owner_name = if member.record.persona.is_empty() {
                    member.record.session.clone()
                } else {
                    member.record.persona.clone()
                };
            }
            let children = helpers_by_parent
                .get(member.record.agent_id.as_str())
                .cloned()
                .unwrap_or_default();
            let has_active_helper = children.iter().any(|child| {
                child.agent.view().status.live.is_some()
                    || matches!(child.shown_helper_state(), Some("running" | "working"))
            });
            live_state = member_live_state(member, has_active_helper);
            if worker_sessions.is_empty() && !matches!(status.as_str(), "done" | "closed") {
                for child in children {
                    if !worker_sessions.contains(&child.record.session) {
                        worker_sessions.push(child.record.session.clone());
                    }
                }
            }
        }

        let mut completed_steps = rec.completed_steps;
        let mut total_steps = rec.total_steps;
        let mut checkpoint = rec.checkpoint.clone();
        let mut updated_at = rec.updated_at;

        if !rec.linked_plan_id.is_empty()
            && let Some(live_goal) = live_goals_by_id.get(&rec.linked_plan_id)
        {
            covered_plan_ids.insert(rec.linked_plan_id.clone());
            if live_goal.total_steps > 0 {
                completed_steps = live_goal.completed_steps;
                total_steps = live_goal.total_steps;
            }
            if !live_goal.checkpoint.is_empty() {
                checkpoint = live_goal.checkpoint.clone();
            }
            updated_at = updated_at.max(live_goal.updated_at);
            if live_state == "idle" {
                live_state = live_goal.live_state.clone();
            }
        }

        let progress = if total_steps > 0 && completed_steps > 0 {
            clamp_progress(completed_steps as f64 / total_steps as f64)
        } else if let Some(explicit) = rec.progress {
            clamp_progress(explicit)
        } else {
            default_progress_for_status(&status)
        };

        results.push(IntentionView {
            id: rec.id,
            title: rec.title,
            summary: rec.summary,
            status,
            source_prompts: rec.source_prompts,
            owner_session,
            owner_name,
            worker_sessions,
            live_state,
            progress,
            completed_steps,
            total_steps,
            checkpoint,
            evidence: rec.evidence,
            linked_plan_id: rec.linked_plan_id,
            source: "tracked".to_string(),
            updated_at,
        });
    }

    for goal in live_goals_by_id.into_values() {
        if covered_plan_ids.contains(&goal.plan_id) {
            continue;
        }
        let progress = if goal.total_steps > 0 {
            clamp_progress(goal.completed_steps as f64 / goal.total_steps as f64)
        } else {
            default_progress_for_status(&goal.status)
        };
        let evidence = vec![IntentionEvidence {
            kind: "plan".to_string(),
            label: format!("Host goal ({})", goal.owner_name),
            target: goal.plan_id.clone(),
        }];
        results.push(IntentionView {
            id: format!("goal:{}", goal.plan_id),
            title: goal.title,
            summary: goal.checkpoint.clone(),
            status: goal.status,
            source_prompts: Vec::new(),
            owner_session: goal.owner_session,
            owner_name: goal.owner_name,
            worker_sessions: goal.worker_sessions,
            live_state: goal.live_state,
            progress,
            completed_steps: goal.completed_steps,
            total_steps: goal.total_steps,
            checkpoint: goal.checkpoint,
            evidence,
            linked_plan_id: goal.plan_id,
            source: goal.source.to_string(),
            updated_at: goal.updated_at,
        });
    }

    results.sort_by(|a, b| {
        status_rank(&a.status)
            .cmp(&status_rank(&b.status))
            .then_with(|| b.updated_at.cmp(&a.updated_at))
            .then_with(|| a.id.cmp(&b.id))
    });
    results
}

fn counts_json(items: &[IntentionView]) -> Value {
    let mut active = 0usize;
    let mut open = 0usize;
    let mut partial = 0usize;
    let mut verify = 0usize;
    let mut blocked = 0usize;
    let mut done = 0usize;
    let mut closed = 0usize;
    for item in items {
        match item.status.as_str() {
            "active" => active += 1,
            "open" => open += 1,
            "partial" => partial += 1,
            "verify" => verify += 1,
            "blocked" => blocked += 1,
            "done" => done += 1,
            "closed" => closed += 1,
            _ => open += 1,
        }
    }
    json!({
        "total": items.len(),
        "active": active,
        "open": open,
        "partial": partial,
        "verify": verify,
        "blocked": blocked,
        "done": done + closed,
    })
}

/// `GET /intentions` — list unified intentions (tracked + live Goals/Plans/Processes).
async fn list_intentions(State(app): State<App>) -> Result<Json<Value>, ApiError> {
    let items = build_unified_intentions(&app);
    let counts = counts_json(&items);
    let root = intentions_root(&app);
    Ok(Json(json!({
        "intentions": items,
        "counts": counts,
        "dir": root.to_string_lossy(),
        "updated_at": app.clock.now_ms(),
    })))
}

/// `GET /intentions/{id}` — load a single intention by id.
async fn get_intention(
    State(app): State<App>,
    AxumPath(id): AxumPath<String>,
) -> Result<Json<Value>, ApiError> {
    let trimmed = id.trim();
    if !valid_id(trimmed) {
        return Err(ApiError::new(
            StatusCode::BAD_REQUEST,
            "invalid intention id",
        ));
    }
    let items = build_unified_intentions(&app);
    let Some(found) = items
        .into_iter()
        .find(|item| item.id.eq_ignore_ascii_case(trimmed))
    else {
        return Err(ApiError::new(StatusCode::NOT_FOUND, "intention not found"));
    };
    Ok(Json(json!(found)))
}

/// `PUT /intentions/{id}` — create or update a tracked intention.
async fn put_intention(
    State(app): State<App>,
    AxumPath(id): AxumPath<String>,
    body: Bytes,
) -> Result<Json<Value>, ApiError> {
    let id = id.trim().to_string();
    if !valid_id(&id) {
        return Err(ApiError::new(
            StatusCode::BAD_REQUEST,
            "invalid intention id",
        ));
    }
    let req: UpsertIntentionRequest = serde_json::from_slice(&body)
        .map_err(|e| ApiError::new(StatusCode::BAD_REQUEST, format!("invalid JSON: {e}")))?;

    let now_ms = app.clock.now_ms();
    let root = intentions_root(&app);
    let mut records = load_tracked_records(&root, now_ms);

    if let Some(existing) = records
        .iter_mut()
        .find(|rec| rec.id.eq_ignore_ascii_case(&id))
    {
        if let Some(title) = req.title {
            existing.title = title.trim().to_string();
        }
        if let Some(summary) = req.summary {
            existing.summary = summary.trim().to_string();
        }
        if let Some(status) = req.status {
            existing.status = normalize_status(&status).to_string();
        }
        if let Some(prompts) = req.source_prompts {
            existing.source_prompts = prompts;
        }
        if let Some(owner_session) = req.owner_session {
            existing.owner_session = owner_session.trim().to_string();
        }
        if let Some(owner_name) = req.owner_name {
            existing.owner_name = owner_name.trim().to_string();
        }
        if let Some(workers) = req.worker_sessions {
            existing.worker_sessions = workers;
        }
        if let Some(progress) = req.progress {
            existing.progress = Some(clamp_progress(progress));
        }
        if let Some(done) = req.completed_steps {
            existing.completed_steps = done;
        }
        if let Some(total) = req.total_steps {
            existing.total_steps = total;
        }
        if let Some(checkpoint) = req.checkpoint {
            existing.checkpoint = checkpoint.trim().to_string();
        }
        if let Some(evidence) = req.evidence {
            existing.evidence = evidence;
        }
        if let Some(plan_id) = req.linked_plan_id {
            existing.linked_plan_id = plan_id.trim().to_string();
        }
        existing.updated_at = now_ms;
    } else {
        let title = req
            .title
            .as_deref()
            .map(str::trim)
            .filter(|t| !t.is_empty())
            .ok_or_else(|| ApiError::new(StatusCode::BAD_REQUEST, "title is required"))?
            .to_string();
        let status = req
            .status
            .as_deref()
            .map(normalize_status)
            .unwrap_or("open")
            .to_string();
        records.push(TrackedIntentionRecord {
            id: id.clone(),
            title,
            summary: req.summary.unwrap_or_default().trim().to_string(),
            status: status.clone(),
            source_prompts: req.source_prompts.unwrap_or_default(),
            owner_session: req.owner_session.unwrap_or_default().trim().to_string(),
            owner_name: req.owner_name.unwrap_or_default().trim().to_string(),
            worker_sessions: req.worker_sessions.unwrap_or_default(),
            progress: req
                .progress
                .map(clamp_progress)
                .or_else(|| Some(default_progress_for_status(&status))),
            completed_steps: req.completed_steps.unwrap_or(0),
            total_steps: req.total_steps.unwrap_or(0),
            checkpoint: req.checkpoint.unwrap_or_default().trim().to_string(),
            evidence: req.evidence.unwrap_or_default(),
            linked_plan_id: req.linked_plan_id.unwrap_or_default().trim().to_string(),
            updated_at: now_ms,
        });
    }

    save_tracked_records(&root, &records)?;
    get_intention(State(app), AxumPath(id)).await
}

/// `DELETE /intentions/{id}` — delete a tracked intention.
async fn delete_intention(
    State(app): State<App>,
    AxumPath(id): AxumPath<String>,
) -> Result<Json<Value>, ApiError> {
    let trimmed = id.trim();
    if !valid_id(trimmed) {
        return Err(ApiError::new(
            StatusCode::BAD_REQUEST,
            "invalid intention id",
        ));
    }
    let now_ms = app.clock.now_ms();
    let root = intentions_root(&app);
    let mut records = load_tracked_records(&root, now_ms);
    let before = records.len();
    records.retain(|rec| !rec.id.eq_ignore_ascii_case(trimmed));
    if records.len() == before {
        return Err(ApiError::new(StatusCode::NOT_FOUND, "intention not found"));
    }
    save_tracked_records(&root, &records)?;
    Ok(Json(json!({ "ok": true, "id": trimmed })))
}

/// `POST /intentions/import` — merge tracked intentions from canonical JSON or `issue_register.json`.
async fn import_intentions(State(app): State<App>, body: Bytes) -> Result<Json<Value>, ApiError> {
    let now_ms = app.clock.now_ms();
    let incoming = parse_import_payload(&body, now_ms)
        .map_err(|why| ApiError::new(StatusCode::BAD_REQUEST, why))?;
    let root = intentions_root(&app);
    let mut existing = load_tracked_records(&root, now_ms);
    let mut by_key: BTreeMap<String, TrackedIntentionRecord> = BTreeMap::new();
    for rec in existing.drain(..) {
        by_key.insert(rec.id.to_ascii_lowercase(), rec);
    }
    for rec in incoming {
        by_key.insert(rec.id.to_ascii_lowercase(), rec);
    }
    let merged: Vec<TrackedIntentionRecord> = by_key.into_values().collect();
    save_tracked_records(&root, &merged)?;
    list_intentions(State(app)).await
}

pub fn routes() -> Router<App> {
    Router::new()
        .route("/intentions", get(list_intentions))
        .route("/intentions/import", post(import_intentions))
        .route(
            "/intentions/{id}",
            get(get_intention)
                .put(put_intention)
                .delete(delete_intention),
        )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn validates_ids_and_normalizes_statuses() {
        assert!(valid_id("NF-66"));
        assert!(valid_id("goal:plan-123"));
        assert!(valid_id("item_2.0"));
        assert!(!valid_id(""));
        assert!(!valid_id("../escape"));
        assert!(!valid_id("has/slash"));

        assert_eq!(normalize_status("OPEN"), "open");
        assert_eq!(normalize_status("ACTIVE"), "active");
        assert_eq!(normalize_status("PARTIAL"), "partial");
        assert_eq!(normalize_status("VERIFY"), "verify");
        assert_eq!(normalize_status("BLOCKED"), "blocked");
        assert_eq!(normalize_status("DONE"), "done");
        assert_eq!(normalize_status("ANSWERED"), "done");
        assert_eq!(normalize_status("CLOSED_SUPERSEDED"), "closed");
    }

    #[test]
    fn imports_issue_register_seed_format_with_evidence() {
        let raw = br#"[
            {
                "id": "NF-65",
                "title": "Custom dashboards as a menu item",
                "status": "OPEN",
                "prompts": ["P142"],
                "evidence_or_next_action": "Shipped Host Maxteabag/clarp#1028 and iOS branch feat/intentions-tab.",
                "owner": "Neon Fixer (lead; delegate to Neon-high helper)"
            },
            {
                "id": "NF-66",
                "title": "Intentions menu item",
                "status": "ACTIVE",
                "prompts": ["P143"],
                "evidence_or_next_action": "Build unified Intentions tab fed by Host goals.",
                "owner": "Neon Fixer"
            }
        ]"#;
        let Ok(parsed) = parse_import_payload(raw, 1_760_000_000_000) else {
            panic!("seed import should parse");
        };
        assert_eq!(parsed.len(), 2);
        assert_eq!(parsed[0].id, "NF-65");
        assert_eq!(parsed[0].status, "open");
        assert_eq!(parsed[0].owner_session, "neon-fixer");
        assert_eq!(parsed[0].owner_name, "Neon Fixer");
        assert_eq!(parsed[0].source_prompts, vec!["P142"]);
        assert!(
            parsed[0]
                .evidence
                .iter()
                .any(|e| e.kind == "pr" && e.target.contains("Maxteabag/clarp/pull/1028"))
        );
        assert!(
            parsed[0]
                .evidence
                .iter()
                .any(|e| e.kind == "branch" && e.label == "feat/intentions-tab")
        );
        assert_eq!(parsed[1].status, "active");
    }

    #[test]
    fn extracts_goal_checkpoint_and_step_counts() {
        let plan = json!({
            "items": [
                { "title": "Audit menu", "status": "completed", "subtasks": [] },
                { "title": "Build Intentions API", "status": "in_progress", "subtasks": [
                    { "title": "Host route", "status": "completed" },
                    { "title": "iOS view", "status": "pending" }
                ]}
            ]
        });
        let (done, total, checkpoint) = extract_goal_checkpoint(&plan);
        assert_eq!(done, 2);
        assert_eq!(total, 4);
        assert_eq!(checkpoint, "In progress: Build Intentions API");
    }
}
