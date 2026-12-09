//! `items.json`: loading, saving atomically, and capturing committed messages into it.

use std::path::Path;
use std::sync::{Mutex, MutexGuard, OnceLock};

use serde_json::json;

use crate::error::{Error, ErrorKind};
use crate::model::*;
use crate::record::*;
use crate::text::*;

static STORE_LOCK: OnceLock<Mutex<()>> = OnceLock::new();

pub fn lock_store() -> MutexGuard<'static, ()> {
    STORE_LOCK
        .get_or_init(|| Mutex::new(()))
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// Loads saved tracked intentions from `<root>/items.json` ONLY.
/// Never auto-seeds phantom records from `issue_register.json` on a fresh Host.
pub fn load_tracked_records(root: &Path, now_ms: i64) -> Vec<TrackedIntentionRecord> {
    let items_path = root.join(ITEMS_FILE);
    if let Ok(bytes) = std::fs::read(&items_path)
        && let Ok(records) = parse_import_payload(&bytes, now_ms)
    {
        return records;
    }
    Vec::new()
}

pub fn save_tracked_records(root: &Path, records: &[TrackedIntentionRecord]) -> Result<(), Error> {
    std::fs::create_dir_all(root).map_err(|e| {
        Error::new(
            ErrorKind::Internal,
            format!("failed creating intentions directory: {e}"),
        )
    })?;
    let bytes = serde_json::to_vec_pretty(&json!({ "items": records })).map_err(|e| {
        Error::new(
            ErrorKind::Internal,
            format!("failed serializing intentions: {e}"),
        )
    })?;
    let tmp_path = root.join(format!("{ITEMS_FILE}.tmp.{}", crate::id::hex(6)));
    std::fs::write(&tmp_path, bytes).map_err(|e| {
        Error::new(
            ErrorKind::Internal,
            format!("failed writing intentions temp file: {e}"),
        )
    })?;
    std::fs::rename(&tmp_path, root.join(ITEMS_FILE)).map_err(|e| {
        let _ = std::fs::remove_file(&tmp_path);
        Error::new(
            ErrorKind::Internal,
            format!("failed committing intentions file: {e}"),
        )
    })?;
    Ok(())
}

/// Pure core logic for Host prompt-ingress intention capture and fragment grouping.
pub fn capture_into_records(
    records: &mut Vec<TrackedIntentionRecord>,
    input: &IngressCapture,
) -> CaptureOutcome {
    if !input.is_human_user {
        return CaptureOutcome::SkippedNonHuman;
    }
    let trimmed = input.text.trim();
    let cleaned = strip_attachment_paths(trimmed);
    if is_trivial_prompt(&cleaned) {
        return CaptureOutcome::SkippedTrivial;
    }
    if !input.message_id.is_empty()
        && let Some(existing) = records.iter().find(|rec| {
            rec.prompt_entries
                .iter()
                .any(|e| !e.message_id.is_empty() && e.message_id == input.message_id)
        })
    {
        return CaptureOutcome::Duplicate(existing.id.clone());
    }
    // Precision-first qualification gate runs BEFORE fragment grouping as well,
    // so Q&A, discussion, status checks, or short answers to agent questions NEVER
    // create new intentions or pollute an existing captured intention's prompt_entries.
    if !qualifies_as_intention(&cleaned, input.last_agent_message_was_question) {
        return CaptureOutcome::SkippedNonActionable;
    }

    // Group quick actionable follow-up fragments sent to the same agent while its latest
    // captured intention is still awaiting triage (`status == "captured"`).
    let candidate_idx = records
        .iter()
        .enumerate()
        .filter(|(_, rec)| {
            rec.owner_session.eq_ignore_ascii_case(&input.session) && rec.status == "captured"
        })
        .filter_map(|(idx, rec)| {
            let last_ts = rec
                .prompt_entries
                .last()
                .map(|e| e.timestamp_ms)
                .unwrap_or(rec.updated_at)
                .max(rec.updated_at);
            let within_window = input.timestamp_ms >= last_ts
                && input.timestamp_ms.saturating_sub(last_ts) <= FRAGMENT_GROUP_WINDOW_MS;
            within_window.then_some((idx, last_ts))
        })
        .max_by_key(|(_, last_ts)| *last_ts)
        .map(|(idx, _)| idx);

    if let Some(idx) = candidate_idx {
        let rec = &mut records[idx];
        if rec
            .prompt_entries
            .last()
            .is_some_and(|last| last.text == trimmed)
        {
            return CaptureOutcome::Duplicate(rec.id.clone());
        }
        rec.prompt_entries.push(PromptEntry {
            id: format!("pe-{}", crate::id::hex(6)),
            text: trimmed.to_string(),
            session: input.session.clone(),
            timestamp_ms: input.timestamp_ms,
            message_id: input.message_id.clone(),
        });
        if !rec.source_prompts.iter().any(|p| p == trimmed) {
            rec.source_prompts.push(trimmed.to_string());
        }
        rec.updated_at = input.timestamp_ms;
        if rec.owner_name.is_empty() && !input.owner_name.is_empty() {
            rec.owner_name = input.owner_name.clone();
        }
        return CaptureOutcome::Appended(rec.id.clone());
    }

    let id = format!("int-{}", crate::id::hex(6));
    let entry = PromptEntry {
        id: format!("pe-{}", crate::id::hex(6)),
        text: trimmed.to_string(),
        session: input.session.clone(),
        timestamp_ms: input.timestamp_ms,
        message_id: input.message_id.clone(),
    };
    let history = StatusHistoryEntry {
        status: "captured".to_string(),
        at_ms: input.timestamp_ms,
        actor: "intentions-observer".to_string(),
        note: format!("Captured from user message in {}", input.session),
    };
    records.push(TrackedIntentionRecord {
        id: id.clone(),
        title: derive_title_from_prompt(trimmed),
        summary: String::new(),
        status: "captured".to_string(),
        source_prompts: vec![trimmed.to_string()],
        prompt_entries: vec![entry],
        status_history: vec![history],
        owner_session: input.session.clone(),
        owner_name: input.owner_name.clone(),
        worker_sessions: Vec::new(),
        progress: None,
        completed_steps: 0,
        total_steps: 0,
        checkpoint: String::new(),
        evidence: Vec::new(),
        linked_plan_id: String::new(),
        superseded_by: None,
        created_at: input.timestamp_ms,
        updated_at: input.timestamp_ms,
    });
    CaptureOutcome::Created(id)
}

#[cfg(test)]
pub fn capture_from_ingress_at(
    root: &Path,
    input: &IngressCapture,
) -> Result<CaptureOutcome, Error> {
    let _guard = lock_store();
    let mut records = load_tracked_records(root, input.timestamp_ms);
    let outcome = capture_into_records(&mut records, input);
    if matches!(
        outcome,
        CaptureOutcome::Created(_) | CaptureOutcome::Appended(_)
    ) {
        save_tracked_records(root, &records)?;
    }
    Ok(outcome)
}

/// Classifies a batch of committed human messages off the async runtime and updates
/// `<root>/items.json` only when at least one message qualifies as an actionable intention.
/// Pre-filtering before acquiring `STORE_LOCK` keeps non-actionable traffic completely
/// lock-free and disk-I/O-free.
pub fn capture_batch_at(root: &Path, inputs: &[IngressCapture]) {
    let candidates: Vec<&IngressCapture> = inputs
        .iter()
        .filter(|input| {
            if !input.is_human_user {
                return false;
            }
            let cleaned = strip_attachment_paths(input.text.trim());
            !is_trivial_prompt(&cleaned)
                && qualifies_as_intention(&cleaned, input.last_agent_message_was_question)
        })
        .collect();
    if candidates.is_empty() {
        return;
    }
    let now_ms = candidates.last().map_or(0, |input| input.timestamp_ms);
    let _guard = lock_store();
    let mut records = load_tracked_records(root, now_ms);
    let mut changed = false;
    for input in candidates {
        let outcome = capture_into_records(&mut records, input);
        if matches!(
            outcome,
            CaptureOutcome::Created(_) | CaptureOutcome::Appended(_)
        ) {
            changed = true;
        }
    }
    if changed && let Err(why) = save_tracked_records(root, &records) {
        eprintln!(
            "clarp-host: intention observer save failed: {}",
            why.message()
        );
    }
}
