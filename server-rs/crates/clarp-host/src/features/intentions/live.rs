//! The live side of `GET /intentions`: the fleet's members and their goals, joined with the
//! tracked records of `clarp-intentions`.

use std::collections::{BTreeMap, HashMap};

use clarp_intentions::model::{IntentionView, IntentionsPayload};
use clarp_intentions::ops::LiveGoalInfo;
use clarp_intentions::payload::{LiveMemberMeta, assemble_payload};
use clarp_intentions::store::{load_tracked_records, lock_store};
use clarp_intentions::text::normalize_status;
use serde_json::Value;

use crate::edge::App;
use crate::fleet::Member;

fn member_live_state(member: &Member, has_active_helper: bool) -> String {
    if member.agent.is_dormant() {
        if has_active_helper {
            return "helper_working".to_string();
        }
        if let Some(state) =
            clarp_kernel::helpers::shown_state(member.record.helper_state.as_deref(), false)
        {
            return state.to_string();
        }
        return "idle".to_string();
    }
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

/// Extracts step counts and checkpoint directly from a typed `Plan` without allocating a
/// full JSON plan DOM (skipping 200-entry goal histories, ledgers, and subgoals).
fn extract_plan_checkpoint(plan: &clarp_kernel::goals::Plan) -> (usize, usize, String) {
    let mut completed = 0usize;
    let mut total = 0usize;
    let mut active_title: Option<String> = None;
    let mut pending_title: Option<String> = None;
    let mut last_done_title: Option<String> = None;

    let mut roots: Vec<&clarp_kernel::goals::Item> = plan
        .items
        .iter()
        .filter(|item| item.parent_id.is_none())
        .collect();
    roots.sort_by_key(|item| item.position);

    for root in roots {
        let title = root.title.trim();
        total += 1;
        match root.status.as_str() {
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
        for sub in plan
            .items
            .iter()
            .filter(|item| item.parent_id.as_deref() == Some(root.item_id.as_str()))
        {
            total += 1;
            if matches!(sub.status.as_str(), "completed" | "done") {
                completed += 1;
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

pub(super) fn collect_fleet_live_state(
    app: &App,
    now_ms: i64,
) -> (
    HashMap<String, LiveMemberMeta>,
    HashMap<String, LiveMemberMeta>,
    BTreeMap<String, LiveGoalInfo>,
) {
    let directory = app.fleet.directory();
    let mut helpers_by_parent: HashMap<&str, Vec<&Member>> = HashMap::new();
    for member in &directory.members {
        if member.record.deleted_at_ms.is_some() {
            continue;
        }
        if let Some(parent_id) = member.record.parent_agent_id.as_deref()
            && member.record.archived_at_ms.is_none()
        {
            helpers_by_parent
                .entry(parent_id)
                .or_default()
                .push(member.as_ref());
        }
    }

    let mut meta_by_session: HashMap<String, LiveMemberMeta> = HashMap::new();
    let mut meta_by_persona: HashMap<String, LiveMemberMeta> = HashMap::new();
    let mut live_goals_by_id: BTreeMap<String, LiveGoalInfo> = BTreeMap::new();

    for member in &directory.members {
        if member.record.deleted_at_ms.is_some() {
            continue;
        }
        let children = helpers_by_parent
            .get(member.record.agent_id.as_str())
            .cloned()
            .unwrap_or_default();
        let has_active_helper = children.iter().any(|child| {
            if child.agent.is_dormant() {
                matches!(
                    clarp_kernel::helpers::shown_state(child.record.helper_state.as_deref(), false),
                    Some("running" | "working")
                )
            } else {
                child.agent.view().status.live.is_some()
                    || matches!(child.shown_helper_state(), Some("running" | "working"))
            }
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
        let meta = LiveMemberMeta {
            session: member.record.session.clone(),
            owner_name: owner_name.clone(),
            worker_sessions: worker_sessions.clone(),
            live_state: live_state.clone(),
        };
        meta_by_session.insert(member.record.session.to_ascii_lowercase(), meta.clone());
        if !member.record.persona.is_empty() {
            meta_by_persona.insert(member.record.persona.to_ascii_lowercase(), meta);
        }

        if member.record.archived_at_ms.is_some() || member.record.is_janitor {
            continue;
        }

        let view = member.agent.view();
        let mut plans: Vec<&clarp_kernel::goals::Plan> = view.books.goals.plans().collect();
        plans.sort_by_key(|plan| std::cmp::Reverse((plan.updated_at, plan.order)));
        for plan in plans.into_iter().take(100) {
            let plan_id = plan.plan_id.trim();
            let title = plan.title.trim();
            if plan_id.is_empty() || title.is_empty() {
                continue;
            }
            let status = normalize_status(&plan.status).to_string();
            let (completed, total, checkpoint) = extract_plan_checkpoint(plan);
            live_goals_by_id.insert(
                plan_id.to_string(),
                LiveGoalInfo {
                    plan_id: plan_id.to_string(),
                    title: title.to_string(),
                    status,
                    completed_steps: completed,
                    total_steps: total,
                    checkpoint,
                    created_at: plan.created_at,
                    updated_at: plan.updated_at,
                    owner_session: member.record.session.clone(),
                    owner_name: owner_name.clone(),
                    worker_sessions: worker_sessions.clone(),
                    live_state: live_state.clone(),
                },
            );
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
                let created_at = public
                    .get("created_at")
                    .and_then(Value::as_i64)
                    .unwrap_or(now_ms);
                let updated_at = public
                    .get("updated_at")
                    .and_then(Value::as_i64)
                    .unwrap_or(created_at);
                let key = format!("native-goal:{}", member.record.agent_id);
                live_goals_by_id.insert(
                    key.clone(),
                    LiveGoalInfo {
                        plan_id: key,
                        title: objective.to_string(),
                        status,
                        completed_steps: 0,
                        total_steps: 0,
                        checkpoint: String::new(),
                        created_at,
                        updated_at,
                        owner_session: member.record.session.clone(),
                        owner_name: owner_name.clone(),
                        worker_sessions: worker_sessions.clone(),
                        live_state: live_state.clone(),
                    },
                );
            }
        }
    }

    (meta_by_session, meta_by_persona, live_goals_by_id)
}

pub(super) fn build_intentions_payload(app: &App) -> IntentionsPayload {
    let now_ms = app.clock.now_ms();
    let root = super::root(app);
    let tracked = {
        let _guard = lock_store();
        load_tracked_records(&root, now_ms)
    };
    let (meta_by_session, meta_by_persona, live_goals_by_id) =
        collect_fleet_live_state(app, now_ms);
    assemble_payload(
        tracked,
        &meta_by_session,
        &meta_by_persona,
        live_goals_by_id,
        now_ms,
    )
}

pub(super) fn find_intention_view(app: &App, id: &str) -> Option<IntentionView> {
    let payload = build_intentions_payload(app);
    payload
        .items
        .into_iter()
        .chain(payload.uncaptured_activity)
        .find(|item| item.id.eq_ignore_ascii_case(id))
}
