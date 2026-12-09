//! `clarp-admin intention ...`: the Intentions feature's command for agents and operators.

use clarp_intentions::model::{
    IntentionEvidence, MergeIntentionsRequest, PromoteIntentionRequest, UpsertIntentionRequest,
};
use clarp_intentions::ops::{
    apply_merge_records, apply_promote_record, apply_upsert_record, delete_record,
};
use clarp_intentions::payload::summarize_payload;
use clarp_intentions::store::{load_tracked_records, lock_store, save_tracked_records};
use clarp_intentions::text::{normalize_status, valid_id};
use serde_json::{Value, json};

use super::live::{build_intentions_payload, collect_fleet_live_state, find_intention_view};
use crate::artifact_tool::parse;
use crate::edge::App;
use crate::tools::{ToolAnswer, ToolCall};

pub(super) async fn run(app: &App, call: &ToolCall, args: &[String]) -> ToolAnswer {
    let Some((cmd, rest)) = args.split_first() else {
        return ToolAnswer::said(
            2,
            "usage: clarp-admin intention {list,get,triage,checkpoint,complete,merge,promote,delete,dismiss} ...",
        );
    };

    let token = call
        .env
        .get(crate::turn_identity::TURN_ENV)
        .map_or("", String::as_str);
    let actor = match crate::turn_identity::caller(app, token).await {
        Ok(Some(member)) => format!("agent:{}", member.record.session),
        Ok(None) => "administrator".to_string(),
        Err(_) => return ToolAnswer::said(1, crate::turn_identity::UNAVAILABLE),
    };

    let now_ms = app.clock.now_ms();
    let root = super::root(app);

    let print_json = |value: &Value| {
        ToolAnswer::printed(0, serde_json::to_string_pretty(value).unwrap_or_default())
    };

    match cmd.as_str() {
        "list" => {
            let parsed = match parse(rest, &["--status", "--owner"], &[], &[]) {
                Ok(p) => p,
                Err(why) => {
                    return ToolAnswer::said(2, format!("clarp-admin intention list: {why}"));
                }
            };
            let mut payload = build_intentions_payload(app);
            if let Some(status_filter) = parsed.option("--status") {
                let want = normalize_status(status_filter);
                payload.items.retain(|item| item.status == want);
            }
            if let Some(owner_filter) = parsed.option("--owner") {
                let want = owner_filter.trim();
                payload.items.retain(|item| {
                    item.owner_session.eq_ignore_ascii_case(want)
                        || item.owner_name.eq_ignore_ascii_case(want)
                });
            }
            payload.summary = summarize_payload(&payload.items, payload.uncaptured_activity.len());
            print_json(&json!(payload))
        }
        "get" => {
            let parsed = match parse(rest, &[], &[], &["id"]) {
                Ok(p) => p,
                Err(why) => {
                    return ToolAnswer::said(2, format!("clarp-admin intention get: {why}"));
                }
            };
            let id = parsed.positional.first().map_or("", String::as_str).trim();
            if !valid_id(id) {
                return ToolAnswer::said(2, "clarp-admin intention get: invalid intention id");
            }
            match find_intention_view(app, id) {
                Some(view) => print_json(&json!(view)),
                None => ToolAnswer::said(1, format!("clarp-admin intention get: {id} not found")),
            }
        }
        "triage" => {
            let parsed = match parse(
                rest,
                &[
                    "--owner",
                    "--plan",
                    "--title",
                    "--summary",
                    "--status",
                    "--note",
                ],
                &[],
                &["id"],
            ) {
                Ok(p) => p,
                Err(why) => {
                    return ToolAnswer::said(2, format!("clarp-admin intention triage: {why}"));
                }
            };
            let id = parsed.positional.first().map_or("", String::as_str).trim();
            if !valid_id(id) {
                return ToolAnswer::said(2, "clarp-admin intention triage: invalid intention id");
            }
            let req = UpsertIntentionRequest {
                title: parsed.option("--title").map(str::to_string),
                summary: parsed.option("--summary").map(str::to_string),
                status: Some(parsed.option("--status").unwrap_or("triaged").to_string()),
                owner_session: parsed.option("--owner").map(str::to_string),
                linked_plan_id: parsed.option("--plan").map(str::to_string),
                actor: Some(actor),
                note: parsed.option("--note").map(str::to_string),
                ..UpsertIntentionRequest::default()
            };
            let saved = {
                let _guard = lock_store();
                let mut records = load_tracked_records(&root, now_ms);
                apply_upsert_record(&mut records, id, req, now_ms)
                    .and_then(|saved_id| save_tracked_records(&root, &records).map(|()| saved_id))
            };
            match saved {
                Ok(saved_id) => match find_intention_view(app, &saved_id) {
                    Some(view) => print_json(&json!(view)),
                    None => ToolAnswer::said(1, "intention saved but could not be reloaded"),
                },
                Err(why) => ToolAnswer::said(
                    1,
                    format!("clarp-admin intention triage: {}", why.message()),
                ),
            }
        }
        "checkpoint" => {
            let parsed = match parse(
                rest,
                &[
                    "--text",
                    "--status",
                    "--completed",
                    "--total",
                    "--progress",
                    "--worker",
                    "--evidence-kind",
                    "--evidence-label",
                    "--evidence-target",
                    "--note",
                ],
                &[],
                &["id"],
            ) {
                Ok(p) => p,
                Err(why) => {
                    return ToolAnswer::said(2, format!("clarp-admin intention checkpoint: {why}"));
                }
            };
            let id = parsed.positional.first().map_or("", String::as_str).trim();
            if !valid_id(id) {
                return ToolAnswer::said(
                    2,
                    "clarp-admin intention checkpoint: invalid intention id",
                );
            }
            let Some(text) = parsed.option("--text").filter(|s| !s.trim().is_empty()) else {
                return ToolAnswer::said(2, "clarp-admin intention checkpoint: --text is required");
            };
            let completed_steps = match parsed.option("--completed") {
                Some(raw) => match raw.trim().parse::<usize>() {
                    Ok(n) => Some(n),
                    Err(_) => {
                        return ToolAnswer::said(
                            2,
                            "clarp-admin intention checkpoint: --completed must be a non-negative integer",
                        );
                    }
                },
                None => None,
            };
            let total_steps = match parsed.option("--total") {
                Some(raw) => match raw.trim().parse::<usize>() {
                    Ok(n) => Some(n),
                    Err(_) => {
                        return ToolAnswer::said(
                            2,
                            "clarp-admin intention checkpoint: --total must be a non-negative integer",
                        );
                    }
                },
                None => None,
            };
            let progress = match parsed.option("--progress") {
                Some(raw) => match raw.trim().parse::<f64>() {
                    Ok(n) => Some(n),
                    Err(_) => {
                        return ToolAnswer::said(
                            2,
                            "clarp-admin intention checkpoint: --progress must be a number",
                        );
                    }
                },
                None => None,
            };
            let append_evidence = match (
                parsed.option("--evidence-label"),
                parsed.option("--evidence-target"),
            ) {
                (None, None) => None,
                (label, target) => Some(vec![IntentionEvidence {
                    kind: parsed
                        .option("--evidence-kind")
                        .unwrap_or("note")
                        .to_string(),
                    label: label.unwrap_or("").to_string(),
                    target: target.unwrap_or("").to_string(),
                }]),
            };
            let worker_to_add = parsed
                .option("--worker")
                .map(str::trim)
                .filter(|s| !s.is_empty());

            let saved = {
                let _guard = lock_store();
                let mut records = load_tracked_records(&root, now_ms);
                let worker_sessions = worker_to_add.map(|worker| {
                    let mut list = records
                        .iter()
                        .find(|rec| rec.id.eq_ignore_ascii_case(id))
                        .map(|rec| rec.worker_sessions.clone())
                        .unwrap_or_default();
                    if !list.iter().any(|cur| cur.eq_ignore_ascii_case(worker)) {
                        list.push(worker.to_string());
                    }
                    list
                });
                let req = UpsertIntentionRequest {
                    checkpoint: Some(text.to_string()),
                    status: parsed.option("--status").map(str::to_string),
                    completed_steps,
                    total_steps,
                    progress,
                    worker_sessions,
                    append_evidence,
                    actor: Some(actor),
                    note: parsed.option("--note").map(str::to_string),
                    ..UpsertIntentionRequest::default()
                };
                apply_upsert_record(&mut records, id, req, now_ms)
                    .and_then(|saved_id| save_tracked_records(&root, &records).map(|()| saved_id))
            };
            match saved {
                Ok(saved_id) => match find_intention_view(app, &saved_id) {
                    Some(view) => print_json(&json!(view)),
                    None => ToolAnswer::said(1, "intention saved but could not be reloaded"),
                },
                Err(why) => ToolAnswer::said(
                    1,
                    format!("clarp-admin intention checkpoint: {}", why.message()),
                ),
            }
        }
        "complete" => {
            let parsed = match parse(
                rest,
                &[
                    "--evidence-kind",
                    "--evidence-label",
                    "--evidence-target",
                    "--checkpoint",
                    "--note",
                ],
                &["--force-without-evidence"],
                &["id"],
            ) {
                Ok(p) => p,
                Err(why) => {
                    return ToolAnswer::said(2, format!("clarp-admin intention complete: {why}"));
                }
            };
            let id = parsed.positional.first().map_or("", String::as_str).trim();
            if !valid_id(id) {
                return ToolAnswer::said(2, "clarp-admin intention complete: invalid intention id");
            }
            let append_evidence = match (
                parsed.option("--evidence-label"),
                parsed.option("--evidence-target"),
            ) {
                (None, None) => None,
                (label, target) => Some(vec![IntentionEvidence {
                    kind: parsed
                        .option("--evidence-kind")
                        .unwrap_or("note")
                        .to_string(),
                    label: label.unwrap_or("").to_string(),
                    target: target.unwrap_or("").to_string(),
                }]),
            };
            let req = UpsertIntentionRequest {
                status: Some("done".to_string()),
                checkpoint: parsed.option("--checkpoint").map(str::to_string),
                append_evidence,
                actor: Some(actor),
                note: parsed.option("--note").map(str::to_string),
                force_without_evidence: Some(parsed.flags.contains("--force-without-evidence")),
                ..UpsertIntentionRequest::default()
            };
            let saved = {
                let _guard = lock_store();
                let mut records = load_tracked_records(&root, now_ms);
                apply_upsert_record(&mut records, id, req, now_ms)
                    .and_then(|saved_id| save_tracked_records(&root, &records).map(|()| saved_id))
            };
            match saved {
                Ok(saved_id) => match find_intention_view(app, &saved_id) {
                    Some(view) => print_json(&json!(view)),
                    None => ToolAnswer::said(1, "intention saved but could not be reloaded"),
                },
                Err(why) => ToolAnswer::said(
                    1,
                    format!("clarp-admin intention complete: {}", why.message()),
                ),
            }
        }
        "merge" => {
            let parsed = match parse(rest, &["--source", "--target", "--note"], &[], &[]) {
                Ok(p) => p,
                Err(why) => {
                    return ToolAnswer::said(2, format!("clarp-admin intention merge: {why}"));
                }
            };
            let Some(source_id) = parsed.option("--source") else {
                return ToolAnswer::said(2, "clarp-admin intention merge: --source is required");
            };
            let Some(target_id) = parsed.option("--target") else {
                return ToolAnswer::said(2, "clarp-admin intention merge: --target is required");
            };
            let req = MergeIntentionsRequest {
                source_id: source_id.to_string(),
                target_id: target_id.to_string(),
                actor: Some(actor),
                note: parsed.option("--note").map(str::to_string),
            };
            let merged = {
                let _guard = lock_store();
                let mut records = load_tracked_records(&root, now_ms);
                apply_merge_records(&mut records, &req, now_ms)
                    .and_then(|target| save_tracked_records(&root, &records).map(|()| target))
            };
            match merged {
                Ok(target) => match find_intention_view(app, &target) {
                    Some(view) => print_json(&json!(view)),
                    None => ToolAnswer::said(1, "merged intention could not be reloaded"),
                },
                Err(why) => {
                    ToolAnswer::said(1, format!("clarp-admin intention merge: {}", why.message()))
                }
            }
        }
        "promote" => {
            let parsed = match parse(
                rest,
                &["--title", "--owner", "--plan", "--prompt", "--status"],
                &[],
                &["projected_id"],
            ) {
                Ok(p) => p,
                Err(why) => {
                    return ToolAnswer::said(2, format!("clarp-admin intention promote: {why}"));
                }
            };
            let projected_id = parsed.positional.first().map_or("", String::as_str).trim();
            let req = PromoteIntentionRequest {
                projected_id: projected_id.to_string(),
                title: parsed.option("--title").map(str::to_string),
                owner_session: parsed.option("--owner").map(str::to_string),
                linked_plan_id: parsed.option("--plan").map(str::to_string),
                source_prompt: parsed.option("--prompt").map(str::to_string),
                status: parsed.option("--status").map(str::to_string),
                actor: Some(actor),
                ..PromoteIntentionRequest::default()
            };
            let (_, _, live_goals) = collect_fleet_live_state(app, now_ms);
            let stripped = projected_id.strip_prefix("goal:").unwrap_or(projected_id);
            let matched_goal = req
                .linked_plan_id
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .and_then(|plan_id| live_goals.get(plan_id))
                .or_else(|| {
                    (!stripped.is_empty())
                        .then(|| live_goals.get(stripped))
                        .flatten()
                })
                .or_else(|| {
                    (!projected_id.is_empty())
                        .then(|| live_goals.get(projected_id))
                        .flatten()
                });
            let promoted = {
                let _guard = lock_store();
                let mut records = load_tracked_records(&root, now_ms);
                apply_promote_record(&mut records, &req, matched_goal, now_ms).and_then(
                    |promoted_id| save_tracked_records(&root, &records).map(|()| promoted_id),
                )
            };
            match promoted {
                Ok(promoted_id) => match find_intention_view(app, &promoted_id) {
                    Some(view) => print_json(&json!(view)),
                    None => ToolAnswer::said(1, "promoted intention could not be reloaded"),
                },
                Err(why) => ToolAnswer::said(
                    1,
                    format!("clarp-admin intention promote: {}", why.message()),
                ),
            }
        }
        "delete" | "dismiss" => {
            let parsed = match parse(rest, &[], &[], &["id"]) {
                Ok(p) => p,
                Err(why) => {
                    return ToolAnswer::said(2, format!("clarp-admin intention {cmd}: {why}"));
                }
            };
            let id = parsed.positional.first().map_or("", String::as_str).trim();
            if !valid_id(id) {
                return ToolAnswer::said(
                    2,
                    format!("clarp-admin intention {cmd}: invalid intention id"),
                );
            }
            let deleted = {
                let _guard = lock_store();
                let mut records = load_tracked_records(&root, now_ms);
                delete_record(&mut records, id).and_then(|removed_id| {
                    save_tracked_records(&root, &records).map(|()| removed_id)
                })
            };
            match deleted {
                Ok(removed_id) => print_json(&json!({ "ok": true, "id": removed_id })),
                Err(why) => {
                    ToolAnswer::said(1, format!("clarp-admin intention {cmd}: {}", why.message()))
                }
            }
        }
        other => ToolAnswer::said(
            2,
            format!(
                "clarp-admin intention: unknown command '{other}' (choose from list, get, triage, checkpoint, complete, merge, promote, delete, dismiss)"
            ),
        ),
    }
}
