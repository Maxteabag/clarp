//! Background job, artifact, attention, and spoken audio clip wire payloads.

use clarp_kernel::jobs::{Job, JobRecord};
use clarp_kernel::spoken::Line;
use serde_json::{Value, json};

use crate::fleet::AgentRecord;

/// A background job as the apps are given it: what is kept of it, and what is read off it
/// at this moment (how long ago it was heard from, whether that is still fresh).
pub fn job(record: &AgentRecord, job: &Job, now_ms: i64) -> Value {
    let agent_name = if record.persona.is_empty() {
        &record.session
    } else {
        &record.persona
    };
    owned_job(
        &record.agent_id,
        &record.session,
        agent_name,
        None,
        job,
        now_ms,
    )
}

pub fn computer_job(computer_id: &str, job: &Job, now_ms: i64) -> Value {
    owned_job("", "", "Computer", Some(computer_id), job, now_ms)
}

fn owned_job(
    agent_id: &str,
    session: &str,
    agent_name: &str,
    computer_id: Option<&str>,
    job: &Job,
    now_ms: i64,
) -> Value {
    let active = job.status.is_active();
    // Lost is not failed: nobody heard from it any more, which says nothing about its work.
    let lost = job.lost();
    let signs = [job.heartbeat_at_ms, job.progress_at_ms];
    let last_sign = signs.iter().flatten().max();
    let freshness = match last_sign {
        _ if job.provider_owned() => "unknown",
        _ if lost => "stale",
        None => "unknown",
        Some(at) if (now_ms - at).max(0) <= job.heartbeat_timeout_ms => "fresh",
        Some(_) => "stale",
    };
    let outcome = job.outcome_state();
    json!({
        "job_id": job.id,
        "agent_id": agent_id,
        "session": session,
        "kind": job.kind,
        "title": job.title,
        "detail": job.detail,
        "status": job.status.as_str(),
        "started_at": job.started_at_ms,
        "updated_at": job.updated_at_ms,
        "cancelled_at": job.cancelled_at_ms,
        "heartbeat_at": job.heartbeat_at_ms,
        "heartbeat_timeout_ms": job.heartbeat_timeout_ms,
        "heartbeat_source": job.heartbeat_source,
        "worker_pid": (job.worker.pid != 0).then_some(job.worker.pid),
        "worker_start_token": job.worker.start_token,
        "terminal_at": job.terminal_at_ms,
        "terminal_reason": job.terminal_reason,
        "revision": job.revision,
        "generation": job.generation,
        "owner_kind": if computer_id.is_some() { "computer" } else { "agent" },
        "computer_id": computer_id,
        "progress_text": job.progress_text,
        "progress_at": job.progress_at_ms,
        "log_path": job.log_path,
        "worker_cwd": job.worker_cwd,
        "started_trace_id": job.started_trace_id,
        "metadata": if job.metadata.is_object() { job.metadata.clone() } else { json!({}) },
        "agent_name": agent_name,
        "heartbeat_age_ms": job.heartbeat_at_ms.map(|at| (now_ms - at).max(0)),
        "worker_freshness": freshness,
        "is_terminal": !active,
        "can_cancel": active && !job.provider_owned(),
        "elapsed_ms": (job.terminal_at_ms.unwrap_or(now_ms) - job.started_at_ms).max(0),
        "outcome_state": outcome,
    })
}

/// An artifact changed: an app that shows it asks for it again.
pub fn artifact_updated(record: &AgentRecord, artifact_id: &str) -> Value {
    json!({
        "type": "artifact-updated",
        "session": record.session,
        "agent_id": record.agent_id,
        "artifact_id": artifact_id,
    })
}

/// A clip of what an agent says aloud is there to be played: where a player gets it, as a
/// file, as a stream while it is being made, and whole once it is. Told before the clip's
/// first byte is there.
pub fn audio(record: &AgentRecord, clip: u64, name: &str, trace_id: Option<&str>) -> Value {
    json!({
        "type": "audio",
        "url": format!("/audio/{name}"),
        "name": name,
        "session": record.session,
        "clip_id": clip,
        "agent_id": record.agent_id,
        "persona": record.persona,
        "trace_id": trace_id,
        "streamable": true,
        "stream_url": format!("/clips/{clip}/stream"),
        "complete_url": format!("/clips/{clip}/complete.mp3"),
    })
}

/// The same for a clip that is played whichever agent is open, and before what waits
/// there: one that was held until its agent's turn came.
pub fn audio_across(record: &AgentRecord, clip: u64, name: &str, trace_id: Option<&str>) -> Value {
    let mut event = audio(record, clip, name, trace_id);
    if let Some(fields) = event.as_object_mut() {
        fields.insert("herald".to_string(), json!(true));
    }
    event
}

/// A clip of something said outside every turn: a question the router of spoken messages
/// asks as an agent, or a word of its own (`session`: none). No line of any agent's, and
/// played whichever agent is open.
pub fn announcement(session: Option<&str>, name: &str) -> Value {
    json!({
        "type": "audio",
        "url": format!("/audio/{name}"),
        "name": name,
        "session": session,
        "herald": true,
    })
}

/// The clip that says an agent has something for its user: no line of the agent's, and
/// played whichever agent is open.
pub fn herald(session: &str, name: &str) -> Value {
    json!({
        "type": "audio",
        "url": format!("/audio/{name}"),
        "name": name,
        "session": session,
        "herald": true,
    })
}

/// The clip a line became, as it was announced, for an app that asks what it missed.
/// `None`: the line has no clip.
pub fn audio_of(record: &AgentRecord, line: &Line) -> Option<Value> {
    let mut event = audio(
        record,
        line.clip_id?,
        line.clip.as_deref()?,
        line.trace_id.as_deref(),
    );
    if let Some(fields) = event.as_object_mut() {
        if line.across {
            fields.insert("herald".to_string(), json!(true));
        }
        if let Some(event_id) = line.event_id {
            fields.insert("event_id".to_string(), json!(event_id));
        }
    }
    Some(event)
}

/// The clip a line became, for an app that plays a reply again: where its file is, and
/// when it was made (`message_audio.py`, `retained_events`).
pub fn audio_kept(record: &AgentRecord, line: &Line) -> Option<Value> {
    Some(json!({
        "type": "audio",
        "clip_id": line.clip_id?,
        "session": record.session,
        "agent_id": record.agent_id,
        "persona": record.persona,
        "trace_id": line.trace_id,
        "ts": line.claimed_at_ms.unwrap_or(line.queued_at_ms),
        "url": format!("/audio/{}", line.clip.as_deref()?),
    }))
}

/// A reply that was not spoken (feature `speech_outcome`): words for the user made from the
/// reason and the provider's name, the reason (also as `error`), the provider that was to
/// speak and the turn whose reply it is, each left out when there is none.
pub fn tts_error(
    record: &AgentRecord,
    message: &str,
    reason: &str,
    provider: &str,
    trace: &str,
) -> Value {
    let mut told = json!({
        "type": "tts-error",
        "session": record.session,
        "agent_id": record.agent_id,
        "persona": record.persona,
        "message": message,
        "error": reason,
        "reason": reason,
    });
    if !provider.is_empty() {
        told["provider"] = json!(provider);
    }
    if !trace.is_empty() {
        told["trace_id"] = json!(trace);
    }
    told
}

/// How many requests wait for the user changed, or may have.
pub fn attention_updated(count: usize) -> Value {
    json!({ "type": "attention-updated", "attention_count": count })
}

/// A background job changed: the job as it now stands, under the number of the change.
pub fn job_updated(record: &AgentRecord, changed: &Job, now_ms: i64) -> Value {
    json!({
        "type": "background-job-updated",
        "change_revision": changed.revision,
        "observed_at": now_ms,
        "job_id": changed.id,
        "session": record.session,
        "agent_id": record.agent_id,
        "status": changed.status.as_str(),
        "job": job(record, changed, now_ms),
    })
}

/// A job's timeline as `GET /background-jobs/<id>` gives it: each change with what kind of
/// change it was, read off the entry before it.
pub fn job_timeline(entries: &[JobRecord]) -> Vec<Value> {
    let mut before: Option<&str> = None;
    entries
        .iter()
        .map(|entry| {
            let status = entry.job.status.as_str();
            let change = if before != Some(status) {
                "status"
            } else if !entry.note.is_empty() {
                "progress"
            } else {
                "update"
            };
            before = Some(status);
            json!({
                "event_id": entry.job.revision,
                "observed_at": entry.at_ms,
                "status": status,
                "note": entry.note,
                "change": change,
            })
        })
        .collect()
}
