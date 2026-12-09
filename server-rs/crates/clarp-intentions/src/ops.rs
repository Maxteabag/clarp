//! Changes to the tracked list: upsert, merge, promote and delete, each with its history.

use std::collections::BTreeMap;

use crate::error::{Error, ErrorKind};
use crate::model::*;
use crate::record::*;
use crate::text::*;

pub fn apply_upsert_record(
    records: &mut Vec<TrackedIntentionRecord>,
    id: &str,
    req: UpsertIntentionRequest,
    now_ms: i64,
) -> Result<String, Error> {
    let actor = req
        .actor
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("api")
        .to_string();
    let note = req.note.as_deref().map(str::trim).unwrap_or("").to_string();
    let force_without_evidence = req.force_without_evidence.unwrap_or(false);

    if let Some(existing) = records
        .iter_mut()
        .find(|rec| rec.id.eq_ignore_ascii_case(id))
    {
        let old_status = normalize_status(&existing.status).to_string();
        let target_status = req
            .status
            .as_deref()
            .map(normalize_status)
            .unwrap_or(old_status.as_str())
            .to_string();

        // Merge incoming evidence with existing evidence before checking the evidence gate.
        let mut merged_evidence = existing.evidence.clone();
        if let Some(incoming) = req.evidence {
            merged_evidence = merge_evidence(&merged_evidence, incoming);
        }
        if let Some(incoming) = req.append_evidence {
            merged_evidence = merge_evidence(&merged_evidence, incoming);
        }

        if target_status == "done" && merged_evidence.is_empty() && !force_without_evidence {
            return Err(evidence_required_error());
        }

        if let Some(title) = req.title {
            let trimmed = title.trim();
            if !trimmed.is_empty() {
                existing.title = trimmed.to_string();
            }
        }
        if let Some(summary) = req.summary {
            existing.summary = summary.trim().to_string();
        }
        if let Some(owner_session) = req.owner_session {
            existing.owner_session = owner_session.trim().to_string();
        }
        if let Some(owner_name) = req.owner_name {
            existing.owner_name = owner_name.trim().to_string();
        }
        let default_session = existing.owner_session.clone();
        // Immutable prompt_entries: append-only, never overwrite or clear prior captured prompts.
        if let Some(entries) = req.prompt_entries {
            append_prompt_entries(
                &mut existing.prompt_entries,
                &mut existing.source_prompts,
                entries,
                &default_session,
                now_ms,
            );
        }
        if let Some(prompts) = req.source_prompts {
            append_source_prompts(
                &mut existing.prompt_entries,
                &mut existing.source_prompts,
                prompts,
                &default_session,
                now_ms,
            );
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
        existing.evidence = merged_evidence;
        if let Some(plan_id) = req.linked_plan_id {
            existing.linked_plan_id = plan_id.trim().to_string();
        }
        if target_status != old_status {
            let history_note = if !note.is_empty() {
                note
            } else if target_status == "done"
                && existing.evidence.is_empty()
                && force_without_evidence
            {
                "Marked done without evidence (explicit override)".to_string()
            } else {
                String::new()
            };
            existing.status = target_status.clone();
            existing.status_history.push(StatusHistoryEntry {
                status: target_status,
                at_ms: now_ms,
                actor,
                note: history_note,
            });
        }
        existing.updated_at = now_ms;
        Ok(existing.id.clone())
    } else {
        let title = req
            .title
            .as_deref()
            .map(str::trim)
            .filter(|t| !t.is_empty())
            .ok_or_else(|| Error::new(ErrorKind::BadRequest, "title is required"))?
            .to_string();
        let status = req
            .status
            .as_deref()
            .map(normalize_status)
            .unwrap_or("captured")
            .to_string();
        let mut evidence = clean_evidence(req.evidence.unwrap_or_default());
        if let Some(extra) = req.append_evidence {
            evidence = merge_evidence(&evidence, extra);
        }
        if status == "done" && evidence.is_empty() && !force_without_evidence {
            return Err(evidence_required_error());
        }
        let owner_session = req.owner_session.unwrap_or_default().trim().to_string();
        let mut prompt_entries = Vec::new();
        let mut source_prompts = Vec::new();
        if let Some(entries) = req.prompt_entries {
            append_prompt_entries(
                &mut prompt_entries,
                &mut source_prompts,
                entries,
                &owner_session,
                now_ms,
            );
        }
        if let Some(prompts) = req.source_prompts {
            append_source_prompts(
                &mut prompt_entries,
                &mut source_prompts,
                prompts,
                &owner_session,
                now_ms,
            );
        }
        let history_note = if !note.is_empty() {
            note
        } else if status == "done" && evidence.is_empty() && force_without_evidence {
            "Marked done without evidence (explicit override)".to_string()
        } else {
            String::new()
        };
        records.push(TrackedIntentionRecord {
            id: id.to_string(),
            title,
            summary: req.summary.unwrap_or_default().trim().to_string(),
            status: status.clone(),
            source_prompts,
            prompt_entries,
            status_history: vec![StatusHistoryEntry {
                status,
                at_ms: now_ms,
                actor,
                note: history_note,
            }],
            owner_session,
            owner_name: req.owner_name.unwrap_or_default().trim().to_string(),
            worker_sessions: req.worker_sessions.unwrap_or_default(),
            progress: req.progress.map(clamp_progress),
            completed_steps: req.completed_steps.unwrap_or(0),
            total_steps: req.total_steps.unwrap_or(0),
            checkpoint: req.checkpoint.unwrap_or_default().trim().to_string(),
            evidence,
            linked_plan_id: req.linked_plan_id.unwrap_or_default().trim().to_string(),
            superseded_by: None,
            created_at: now_ms,
            updated_at: now_ms,
        });
        Ok(id.to_string())
    }
}

pub fn apply_merge_records(
    records: &mut [TrackedIntentionRecord],
    req: &MergeIntentionsRequest,
    now_ms: i64,
) -> Result<String, Error> {
    let source_id = req.source_id.trim();
    let target_id = req.target_id.trim();
    if !valid_id(source_id) || !valid_id(target_id) {
        return Err(Error::new(
            ErrorKind::BadRequest,
            "valid source_id and target_id are required",
        ));
    }
    if source_id.eq_ignore_ascii_case(target_id) {
        return Err(Error::new(
            ErrorKind::BadRequest,
            "cannot merge an intention into itself",
        ));
    }
    let Some(source_idx) = records
        .iter()
        .position(|rec| rec.id.eq_ignore_ascii_case(source_id))
    else {
        return Err(Error::new(
            ErrorKind::NotFound,
            "source intention not found",
        ));
    };
    let Some(target_idx) = records
        .iter()
        .position(|rec| rec.id.eq_ignore_ascii_case(target_id))
    else {
        return Err(Error::new(
            ErrorKind::NotFound,
            "target intention not found",
        ));
    };

    let actor = req
        .actor
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("api")
        .to_string();
    let note = req.note.as_deref().map(str::trim).unwrap_or("").to_string();

    let source_snapshot = records[source_idx].clone();
    let target_actual_id = records[target_idx].id.clone();

    {
        let target = &mut records[target_idx];
        let default_session = if target.owner_session.is_empty() {
            source_snapshot.owner_session.clone()
        } else {
            target.owner_session.clone()
        };
        append_prompt_entries(
            &mut target.prompt_entries,
            &mut target.source_prompts,
            source_snapshot.prompt_entries.clone(),
            &default_session,
            now_ms,
        );
        append_source_prompts(
            &mut target.prompt_entries,
            &mut target.source_prompts,
            source_snapshot.source_prompts.clone(),
            &default_session,
            now_ms,
        );
        target.evidence = merge_evidence(&target.evidence, source_snapshot.evidence.clone());
        for worker in &source_snapshot.worker_sessions {
            let w = worker.trim();
            if !w.is_empty()
                && !target
                    .worker_sessions
                    .iter()
                    .any(|cur| cur.eq_ignore_ascii_case(w))
            {
                target.worker_sessions.push(w.to_string());
            }
        }
        if target.linked_plan_id.is_empty() && !source_snapshot.linked_plan_id.is_empty() {
            target.linked_plan_id = source_snapshot.linked_plan_id.clone();
        }
        if target.checkpoint.is_empty() && !source_snapshot.checkpoint.is_empty() {
            target.checkpoint = source_snapshot.checkpoint.clone();
        }
        if source_snapshot.created_at > 0
            && (target.created_at <= 0 || source_snapshot.created_at < target.created_at)
        {
            target.created_at = source_snapshot.created_at;
        }
        target.updated_at = now_ms;
        target.status_history.push(StatusHistoryEntry {
            status: normalize_status(&target.status).to_string(),
            at_ms: now_ms,
            actor: actor.clone(),
            note: if note.is_empty() {
                format!("Merged {} into {}", source_snapshot.id, target_actual_id)
            } else {
                note
            },
        });
    }

    {
        let source = &mut records[source_idx];
        source.status = "closed".to_string();
        source.superseded_by = Some(target_actual_id.clone());
        source.updated_at = now_ms;
        source.status_history.push(StatusHistoryEntry {
            status: "closed".to_string(),
            at_ms: now_ms,
            actor,
            note: format!("Merged into {target_actual_id}"),
        });
    }

    Ok(target_actual_id)
}

#[derive(Debug, Clone)]
pub struct LiveGoalInfo {
    pub plan_id: String,
    pub title: String,
    pub status: String,
    pub completed_steps: usize,
    pub total_steps: usize,
    pub checkpoint: String,
    pub created_at: i64,
    pub updated_at: i64,
    pub owner_session: String,
    pub owner_name: String,
    pub worker_sessions: Vec<String>,
    pub live_state: String,
}

pub fn apply_promote_record(
    records: &mut Vec<TrackedIntentionRecord>,
    req: &PromoteIntentionRequest,
    live_goal: Option<&LiveGoalInfo>,
    now_ms: i64,
) -> Result<String, Error> {
    let projected_raw = req.projected_id.trim();
    let stripped_projected = projected_raw.strip_prefix("goal:").unwrap_or(projected_raw);
    let linked_plan_id = req
        .linked_plan_id
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .or_else(|| live_goal.map(|g| g.plan_id.as_str()))
        .or_else(|| (!stripped_projected.is_empty()).then_some(stripped_projected))
        .unwrap_or("")
        .to_string();

    // Idempotent promote: if an active/non-closed tracked intention already links
    // this plan_id, return it instead of creating a duplicate.
    if !linked_plan_id.is_empty()
        && let Some(existing) = records.iter().find(|rec| {
            rec.status != "closed"
                && !rec.linked_plan_id.is_empty()
                && rec.linked_plan_id.eq_ignore_ascii_case(&linked_plan_id)
        })
    {
        return Ok(existing.id.clone());
    }

    let title = req
        .title
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .or_else(|| live_goal.map(|g| g.title.clone()))
        .ok_or_else(|| {
            Error::new(
                ErrorKind::BadRequest,
                "title or matching projected_id is required to promote",
            )
        })?;

    let status = if let Some(raw_status) = req.status.as_deref().filter(|s| !s.trim().is_empty()) {
        let normalized = normalize_status(raw_status);
        if normalized == "done" {
            return Err(evidence_required_error());
        }
        normalized.to_string()
    } else if live_goal.is_some_and(|g| g.status == "active") {
        "active".to_string()
    } else {
        "triaged".to_string()
    };

    let owner_session = req
        .owner_session
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .or_else(|| live_goal.map(|g| g.owner_session.clone()))
        .unwrap_or_default();
    let owner_name = req
        .owner_name
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .or_else(|| live_goal.map(|g| g.owner_name.clone()))
        .unwrap_or_default();
    let summary = req
        .summary
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .or_else(|| live_goal.map(|g| g.checkpoint.clone()))
        .unwrap_or_default();
    let actor = req
        .actor
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("promote")
        .to_string();

    let mut prompt_entries = Vec::new();
    let mut source_prompts = Vec::new();
    if let Some(prompt) = req
        .source_prompt
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        append_source_prompts(
            &mut prompt_entries,
            &mut source_prompts,
            vec![prompt.to_string()],
            &owner_session,
            now_ms,
        );
    }

    let id = format!("int-{}", crate::id::hex(6));
    let note = if linked_plan_id.is_empty() {
        "Promoted into tracked intention".to_string()
    } else {
        format!("Promoted from uncaptured activity {linked_plan_id}")
    };
    records.push(TrackedIntentionRecord {
        id: id.clone(),
        title,
        summary,
        status: status.clone(),
        source_prompts,
        prompt_entries,
        status_history: vec![StatusHistoryEntry {
            status,
            at_ms: now_ms,
            actor,
            note,
        }],
        owner_session,
        owner_name,
        worker_sessions: live_goal
            .map(|g| g.worker_sessions.clone())
            .unwrap_or_default(),
        progress: None,
        completed_steps: live_goal.map_or(0, |g| g.completed_steps),
        total_steps: live_goal.map_or(0, |g| g.total_steps),
        checkpoint: live_goal.map(|g| g.checkpoint.clone()).unwrap_or_default(),
        evidence: Vec::new(),
        linked_plan_id,
        superseded_by: None,
        created_at: now_ms,
        updated_at: now_ms,
    });
    Ok(id)
}

pub fn delete_record(records: &mut Vec<TrackedIntentionRecord>, id: &str) -> Result<String, Error> {
    let trimmed = id.trim();
    if !valid_id(trimmed) {
        return Err(Error::new(ErrorKind::BadRequest, "invalid intention id"));
    }
    let Some(pos) = records
        .iter()
        .position(|rec| rec.id.eq_ignore_ascii_case(trimmed))
    else {
        return Err(Error::new(ErrorKind::NotFound, "intention not found"));
    };
    let removed = records.remove(pos);
    Ok(removed.id)
}

/// Merges imported records into the existing ones by id (case-insensitive): prompts and
/// evidence are appended, non-empty fields replace, a status change is recorded as `import`.
pub fn merge_imported(
    mut existing: Vec<TrackedIntentionRecord>,
    incoming: Vec<TrackedIntentionRecord>,
    now_ms: i64,
) -> Vec<TrackedIntentionRecord> {
    let mut by_key: BTreeMap<String, TrackedIntentionRecord> = BTreeMap::new();
    for rec in existing.drain(..) {
        by_key.insert(rec.id.to_ascii_lowercase(), rec);
    }
    for rec in incoming {
        let key = rec.id.to_ascii_lowercase();
        if let Some(prev) = by_key.get_mut(&key) {
            let default_session = if prev.owner_session.is_empty() {
                rec.owner_session.clone()
            } else {
                prev.owner_session.clone()
            };
            append_prompt_entries(
                &mut prev.prompt_entries,
                &mut prev.source_prompts,
                rec.prompt_entries,
                &default_session,
                now_ms,
            );
            append_source_prompts(
                &mut prev.prompt_entries,
                &mut prev.source_prompts,
                rec.source_prompts,
                &default_session,
                now_ms,
            );
            prev.evidence = merge_evidence(&prev.evidence, rec.evidence);
            if !rec.title.is_empty() {
                prev.title = rec.title;
            }
            if !rec.summary.is_empty() {
                prev.summary = rec.summary;
            }
            if !rec.checkpoint.is_empty() {
                prev.checkpoint = rec.checkpoint;
            }
            if !rec.owner_session.is_empty() {
                prev.owner_session = rec.owner_session;
            }
            if !rec.owner_name.is_empty() {
                prev.owner_name = rec.owner_name;
            }
            if !rec.linked_plan_id.is_empty() {
                prev.linked_plan_id = rec.linked_plan_id;
            }
            let next_status = normalize_status(&rec.status).to_string();
            if next_status != prev.status {
                prev.status = next_status.clone();
                prev.status_history.push(StatusHistoryEntry {
                    status: next_status,
                    at_ms: now_ms,
                    actor: "import".to_string(),
                    note: "Updated via import".to_string(),
                });
            }
            prev.updated_at = now_ms;
        } else {
            by_key.insert(key, rec);
        }
    }
    by_key.into_values().collect()
}
