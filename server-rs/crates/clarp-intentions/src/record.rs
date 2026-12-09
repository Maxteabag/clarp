//! Evidence, prompt entries, migration of old records and imports of seed files.

use std::collections::HashSet;

use serde_json::{Value, json};

use crate::error::{Error, ErrorKind};
use crate::model::*;
use crate::text::*;

pub fn clean_evidence(items: Vec<IntentionEvidence>) -> Vec<IntentionEvidence> {
    items
        .into_iter()
        .filter_map(|ev| {
            let kind = ev.kind.trim();
            let label = ev.label.trim();
            let target = ev.target.trim();
            if label.is_empty() && target.is_empty() {
                return None;
            }
            Some(IntentionEvidence {
                kind: if kind.is_empty() {
                    default_evidence_kind()
                } else {
                    kind.to_string()
                },
                label: label.to_string(),
                target: target.to_string(),
            })
        })
        .collect()
}

pub fn merge_evidence(
    existing: &[IntentionEvidence],
    incoming: Vec<IntentionEvidence>,
) -> Vec<IntentionEvidence> {
    let mut out = existing.to_vec();
    for ev in clean_evidence(incoming) {
        let dup = out.iter().any(|cur| {
            cur.kind.eq_ignore_ascii_case(&ev.kind)
                && cur.label == ev.label
                && cur.target == ev.target
        });
        if !dup {
            out.push(ev);
        }
    }
    out
}

pub fn append_prompt_entries(
    existing_entries: &mut Vec<PromptEntry>,
    existing_prompts: &mut Vec<String>,
    incoming: Vec<PromptEntry>,
    default_session: &str,
    now_ms: i64,
) {
    for mut entry in incoming {
        let trimmed = entry.text.trim().to_string();
        if trimmed.is_empty() {
            continue;
        }
        entry.text = trimmed;
        if entry.id.trim().is_empty() {
            entry.id = format!("pe-{}", crate::id::hex(6));
        } else {
            entry.id = entry.id.trim().to_string();
        }
        if entry.session.trim().is_empty() {
            entry.session = default_session.to_string();
        }
        if entry.timestamp_ms <= 0 {
            entry.timestamp_ms = now_ms;
        }
        let dup_id = existing_entries.iter().any(|e| e.id == entry.id);
        let dup_msg = !entry.message_id.is_empty()
            && existing_entries
                .iter()
                .any(|e| !e.message_id.is_empty() && e.message_id == entry.message_id);
        if dup_id || dup_msg {
            continue;
        }
        if !existing_prompts.iter().any(|p| p == &entry.text) {
            existing_prompts.push(entry.text.clone());
        }
        existing_entries.push(entry);
    }
}

pub fn append_source_prompts(
    existing_entries: &mut Vec<PromptEntry>,
    existing_prompts: &mut Vec<String>,
    incoming: Vec<String>,
    default_session: &str,
    now_ms: i64,
) {
    for raw in incoming {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            continue;
        }
        if !existing_prompts.iter().any(|p| p == trimmed) {
            existing_prompts.push(trimmed.to_string());
        }
        if !existing_entries.iter().any(|e| e.text == trimmed) {
            existing_entries.push(PromptEntry {
                id: format!("pe-{}", crate::id::hex(6)),
                text: trimmed.to_string(),
                session: default_session.to_string(),
                timestamp_ms: now_ms,
                message_id: String::new(),
            });
        }
    }
}

pub fn evidence_required_error() -> Error {
    Error::with_body(
        ErrorKind::BadRequest,
        EVIDENCE_REQUIRED_MSG,
        json!({
            "error": "evidence_required",
            "message": EVIDENCE_REQUIRED_MSG,
        }),
    )
}

pub fn normalize_loaded_record(
    mut rec: TrackedIntentionRecord,
    now_ms: i64,
) -> TrackedIntentionRecord {
    rec.id = rec.id.trim().to_string();
    rec.status = normalize_status(&rec.status).to_string();
    if rec.created_at <= 0 {
        rec.created_at = if rec.updated_at > 0 {
            rec.updated_at
        } else {
            now_ms
        };
    }
    if rec.updated_at <= 0 {
        rec.updated_at = rec.created_at;
    }
    if rec.prompt_entries.is_empty() && !rec.source_prompts.is_empty() {
        for (idx, text) in rec.source_prompts.iter().enumerate() {
            let trimmed = text.trim();
            if !trimmed.is_empty() {
                rec.prompt_entries.push(PromptEntry {
                    id: format!("pe-legacy-{}-{idx}", rec.id),
                    text: trimmed.to_string(),
                    session: rec.owner_session.clone(),
                    timestamp_ms: rec.created_at,
                    message_id: String::new(),
                });
            }
        }
    }
    if rec.source_prompts.is_empty() && !rec.prompt_entries.is_empty() {
        for entry in &rec.prompt_entries {
            let trimmed = entry.text.trim();
            if !trimmed.is_empty() && !rec.source_prompts.iter().any(|p| p == trimmed) {
                rec.source_prompts.push(trimmed.to_string());
            }
        }
    }
    if rec.status_history.is_empty() {
        rec.status_history.push(StatusHistoryEntry {
            status: rec.status.clone(),
            at_ms: rec.created_at,
            actor: "migrated".to_string(),
            note: String::new(),
        });
    }
    rec.evidence = clean_evidence(rec.evidence);
    rec
}

pub fn extract_evidence_from_text(text: &str, prompts: &[String]) -> Vec<IntentionEvidence> {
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
        } else if (clean.starts_with("wt-")
            || clean.starts_with("feat/")
            || clean.starts_with("fix/"))
            && seen.insert(("branch".to_string(), clean.to_string()))
        {
            out.push(IntentionEvidence {
                kind: "branch".to_string(),
                label: clean.to_string(),
                target: clean.to_string(),
            });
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

pub fn record_from_register_seed(seed: RegisterSeedItem, now_ms: i64) -> TrackedIntentionRecord {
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
    let id = seed.id.trim().to_string();
    let prompt_entries: Vec<PromptEntry> = seed
        .prompts
        .iter()
        .enumerate()
        .filter_map(|(idx, text)| {
            let trimmed = text.trim();
            (!trimmed.is_empty()).then(|| PromptEntry {
                id: format!("pe-import-{id}-{idx}"),
                text: trimmed.to_string(),
                session: owner_session.clone(),
                timestamp_ms: now_ms,
                message_id: String::new(),
            })
        })
        .collect();
    TrackedIntentionRecord {
        id,
        title: seed.title.trim().to_string(),
        summary: seed.evidence_or_next_action.trim().to_string(),
        status: status.clone(),
        source_prompts: seed.prompts,
        prompt_entries,
        status_history: vec![StatusHistoryEntry {
            status,
            at_ms: now_ms,
            actor: "import".to_string(),
            note: "Imported via register payload".to_string(),
        }],
        owner_session,
        owner_name,
        worker_sessions: Vec::new(),
        progress: None,
        completed_steps: 0,
        total_steps: 0,
        checkpoint: seed.evidence_or_next_action.trim().to_string(),
        evidence,
        linked_plan_id: String::new(),
        superseded_by: None,
        created_at: now_ms,
        updated_at: now_ms,
    }
}

pub fn parse_import_payload(
    bytes: &[u8],
    now_ms: i64,
) -> Result<Vec<TrackedIntentionRecord>, String> {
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
            let rec: TrackedIntentionRecord = serde_json::from_value(entry)
                .map_err(|e| format!("invalid intention item: {e}"))?;
            let rec = normalize_loaded_record(rec, now_ms);
            if !valid_id(&rec.id) {
                continue;
            }
            parsed.push(rec);
        }
    }
    Ok(parsed)
}
