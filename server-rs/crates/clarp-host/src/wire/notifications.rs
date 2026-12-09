//! User notification previews, failed-turn/job/note notifications, and finished-turn summaries.

use clarp_actor::Status;
use clarp_actor::conversation::Versioned;
use clarp_kernel::conversation::Entry;
use clarp_kernel::coordination;
use clarp_kernel::failures;
use clarp_kernel::jobs::Job;
use clarp_kernel::notify;
use clarp_kernel::notify_events;
use clarp_kernel::turn::{Outcome, Settled};
use clarp_speech::list_line::{self, Part};
use clarp_speech::markup;
use serde_json::{Value, json};

use crate::fleet::AgentRecord;

use super::{row, session_name};

/// A text cut to `max` characters, the last of them an ellipsis when something was left out.
fn cut(text: String, max: usize, trim_before_mark: bool) -> String {
    if text.chars().count() <= max {
        return text;
    }
    let kept: String = text.chars().take(max.saturating_sub(1)).collect();
    let kept = if trim_before_mark {
        kept.trim_end()
    } else {
        kept.as_str()
    };
    format!("{kept}…")
}

/// The longest preview a notification carries.
const NOTIFICATION_PREVIEW_MAX: usize = 180;

/// What an automated check says when it found nothing to do. Nobody is told of those.
const NOTHING_TO_DO: [&str; 3] = [
    "heartbeat check: no action needed.",
    "leader check: no action needed.",
    "automated check: no action needed.",
];

/// What a notification says of a reply, and why the user is told: what the agent said aloud,
/// when it said something aloud (`speak`), otherwise what it wrote (`text-reply`). `None` for
/// a reply that has nothing for the user in it.
pub fn notification_preview(reply: &str) -> Option<(String, &'static str)> {
    // Clean the extracted text inside speak markers so only spoken emotion tags are
    // removed, as in the Python Host's notification preview (R10).
    let spoken = markup::speak_blocks(&markup::strip_team_blocks(reply), true).join(" ");
    let spoken = markup::clean_for_display(&format!("<speak>{spoken}</speak>"), true);
    if !spoken.is_empty() {
        return Some((cut(spoken, NOTIFICATION_PREVIEW_MAX, false), "speak"));
    }
    let written = visible_preview(reply);
    if written.is_empty() {
        return None;
    }
    Some((written, "text-reply"))
}

/// What a notification shows of a written text, as the chat list shows it (an app puts it on
/// the chat's line): what it holds ([`visible_part`]) in English, cut. Empty when nothing is
/// left for the user in it (the Python Host's `_visible_text_preview`).
pub fn visible_preview(text: &str) -> String {
    visible_part(text).map_or_else(String::new, |part| {
        part.cut(NOTIFICATION_PREVIEW_MAX).english()
    })
}

/// What a written text holds as the chat list says it ([`list_line::read`]), or `None` when
/// nothing is left for the user in it: a heartbeat's marker, an automated check that found
/// nothing to do.
pub fn visible_part(text: &str) -> Option<Part> {
    let mut written = text.to_string();
    for marker in ["HEARTBEAT_OK", "LEADER_NOOP"] {
        written = written.replace(marker, "");
    }
    let cleaned = markup::clean_for_display(&written, true);
    if cleaned.is_empty() || NOTHING_TO_DO.contains(&cleaned.to_lowercase().as_str()) {
        return None;
    }
    list_line::read(&markup::clean_for_display(&written, false))
}

/// The kind and values of a notification's `preview` (`preview_parts`, feature
/// `chat_preview_parts`), as an app words it on the chat's line: what was said aloud is its
/// words; what was written, what it holds.
fn notification_parts(reply: &str, kind: Option<&str>, preview: &str) -> Value {
    if kind == Some("speak") {
        return Part::Text(preview.to_string()).json();
    }
    visible_part(reply).map_or(Value::Null, |part| {
        part.cut(NOTIFICATION_PREVIEW_MAX).json()
    })
}

/// What of an agent decides whether the user is told of what it says. A helper reports to the
/// agent that made it: what it says is marked unread and pages nobody, as if it were muted. A
/// quiet agent (a janitor) tells nobody, whatever began its turn. No setting treats automation
/// specially on this Host yet.
fn capabilities(record: &AgentRecord) -> notify::Capabilities {
    notify::Capabilities {
        muted: record.muted || record.is_helper(),
        quiet: record.is_quiet(),
        ..notify::Capabilities::default()
    }
}

/// The user told of an agent's note (`POST /agent-notes`), as the apps are told it (the Python
/// Host's `classify_note` and `event_payload`): a notification of its own, keyed by the note's
/// row, at the note's millisecond. `Err` with the reason when the rule tells nobody (a quiet
/// agent). The turn the note was left in does not silence it: the note is the agent's explicit
/// act addressed to the user. Mute and the helper rule take only the push, as for a reply.
pub fn note_notification(
    record: &AgentRecord,
    message_id: &str,
    text: &str,
    done_ms: i64,
) -> Result<Value, String> {
    match coordination::note_decision(&capabilities(record)) {
        notify::Decision::Notify {
            reason,
            push,
            muted,
            ..
        } => Ok(json!({
            "type": "user-notification",
            "notification_id": coordination::note_notification_id(message_id),
            "agent_id": record.agent_id,
            "session": record.session,
            "persona": record.persona,
            "done_ts": done_ms,
            "source_message_id": message_id,
            "cause_message_id": "",
            "origin": coordination::NOTE_ORIGIN,
            "push": push,
            "badge": true,
            "unread": true,
            "muted": muted,
            "preview": visible_preview(text),
            "preview_parts": notification_parts(text, None, ""),
            "reason": reason,
        })),
        notify::Decision::Suppress { reason } => Err(reason),
    }
}

/// The keys of the texts the Host made for a notification, as the apps are told them beside
/// its English (`title_loc_key`, `title_loc_args`, `body_loc_key`, `body_loc_args`).
fn put_locs(told: &mut Value, title: Option<&notify_events::Loc>, body: &notify_events::Loc) {
    if let Some(title) = title {
        told["title_loc_key"] = json!(title.key);
        told["title_loc_args"] = json!(title.args);
    }
    told["body_loc_key"] = json!(body.key);
    told["body_loc_args"] = json!(body.args);
}

/// What the Host knows of a failed turn beyond how it ended: what [`failed_notification`]
/// explains it from, as the agent's state explains it (`turn_error::explained`).
#[derive(Debug, Clone, Copy, Default)]
pub struct FailedTurn<'a> {
    pub model: &'a str,
    /// The user's own message the turn was for: what a retry sends again. Empty: none.
    pub message_id: &'a str,
    pub trace_id: &'a str,
}

/// The user told that a turn failed (event `failed`): once the Host has stopped trying, of a
/// kind the user is told of ([`failures::NOTIFY`]). Not a Stop, which is someone's own act;
/// not of a helper, which reports to its maker; not of a quiet agent; not of a turn that was
/// talk between agents or routine. The chat is marked unread: what was asked was not done.
/// Its words are the failure as every app draws it (`docs/turn-errors.md`): the key of the
/// sentence and its arguments (a time as epoch milliseconds), the English as the fallback,
/// and the first of its actions. `None` where nobody is told.
pub fn failed_notification(
    record: &AgentRecord,
    ended: &Settled,
    turn: &FailedTurn<'_>,
) -> Option<Value> {
    let (kind, said) = match &ended.outcome {
        Outcome::Failed { kind, reason } => (kind.as_str(), reason.as_str()),
        Outcome::Interrupted { reason } => (failures::INTERRUPTED, reason.as_str()),
        _ => return None,
    };
    let origin = ended.origin.name();
    if !failures::NOTIFY.contains(&kind)
        || record.is_helper()
        || record.is_quiet()
        || !notify::tells_failure(origin)
    {
        return None;
    }
    let error = clarp_kernel::turn_error::explained(&clarp_kernel::turn_error::Failure {
        kind,
        said,
        backend: &record.backend,
        model: turn.model,
        message_id: turn.message_id,
        trace_id: turn.trace_id,
        at_ms: ended.ended_at_ms,
        ..clarp_kernel::turn_error::Failure::default()
    });
    let key = error["key"].as_str().unwrap_or("error.unknown");
    let params = &error["params"];
    let args: Vec<Value> = clarp_kernel::turn_error::placeholders(key)
        .iter()
        .map(|name| match *name {
            "time" => params["time_ms"].clone(),
            name => params[name].clone(),
        })
        .collect();
    let name = crate::pusher::display_name(record);
    let title = notify_events::Loc::new("notify.body.failed_title", &[name]);
    let body = notify_events::Loc {
        key: key.to_string(),
        args,
    };
    let mut told = json!({
        "type": "user-notification",
        "event": notify_events::Event::Failed.id(),
        "notification_id": notify_events::failed_id(&record.agent_id, ended.id.0),
        "agent_id": record.agent_id,
        "session": record.session,
        "persona": record.persona,
        "origin": origin,
        "reason": format!("failed:{kind}"),
        "error_kind": kind,
        "error_code": error["code"],
        "turn_id": ended.id.0,
        "cause_message_id": turn.message_id,
        "source_message_id": "",
        "title": title.english(),
        "preview": error["text"]["en"],
        "done_ts": ended.ended_at_ms,
        "badge": true,
        "unread": true,
        "push": !record.muted,
        "muted": record.muted,
    });
    if !params["time_ms"].is_null() {
        told["time_ms"] = params["time_ms"].clone();
    }
    // The first action is the one a notification offers; never the text to copy.
    if let Some(first) = error["actions"].get(0) {
        let mut primary = json!({ "id": first["id"] });
        if !first["at_ms"].is_null() {
            primary["at_ms"] = first["at_ms"].clone();
        }
        told["primary_action"] = primary;
    }
    put_locs(&mut told, Some(&title), &body);
    Some(told)
}

/// The user told that a job of an agent's own ended (event `job_done`), succeeded or failed.
/// A job that mirrors a helper (`sub-agent`) is the helper's, which reports by itself; a
/// cancelled job was ended on purpose. Not of a helper, a quiet agent, or an agent whose words
/// go to no push service (the job's title is its words). A job's end is no message: no badge,
/// nothing unread.
pub fn job_notification(record: &AgentRecord, job: &Job, at_ms: i64) -> Option<Value> {
    use clarp_kernel::jobs::JobStatus;
    let key = match job.status {
        JobStatus::Succeeded => "notify.body.job_succeeded",
        JobStatus::Failed => "notify.body.job_failed",
        _ => return None,
    };
    if job.kind == "sub-agent" || record.is_helper() || record.is_quiet() || record.bound() {
        return None;
    }
    let named = if job.title.trim().is_empty() {
        job.kind.trim()
    } else {
        job.title.trim()
    };
    let body = notify_events::Loc::new(key, &[named]);
    let status = job.status.as_str();
    let mut told = json!({
        "type": "user-notification",
        "event": notify_events::Event::JobDone.id(),
        "notification_id": notify_events::job_id(&job.id, job.generation, status),
        "agent_id": record.agent_id,
        "session": record.session,
        "persona": record.persona,
        "origin": "job",
        "reason": format!("job:{status}"),
        "job_id": job.id,
        "job_status": status,
        "cause_message_id": "",
        "source_message_id": "",
        "preview": body.english(),
        "done_ts": at_ms,
        "badge": false,
        "unread": false,
        "push": true,
        "alert": true,
        "muted": record.muted,
    });
    put_locs(&mut told, None, &body);
    Some(told)
}

/// The message a finished turn answered, as far as telling the user of the turn looks at it.
#[derive(Debug, Clone, Copy, Default)]
pub struct Asked<'a> {
    /// The message's id.
    pub message_id: &'a str,
    /// The app that sent it, when it said.
    pub client: &'a str,
}

/// A finished turn the user should know about: what an app badges and marks unread from.
/// `None` when the rule says nobody is told ([`clarp_kernel::notify`]): the reply it ended on
/// has nothing for the user in it, or the turn was talk between agents.
pub fn user_notification(
    record: &AgentRecord,
    notification_id: &str,
    asked: &Asked<'_>,
    reply: &Versioned,
    done_ms: i64,
) -> Option<Value> {
    let Entry::Reply(said) = &reply.entry else {
        return None;
    };
    let (preview, kind) = notification_preview(&said.text).unzip();
    let parts = notification_parts(&said.text, kind, preview.as_deref().unwrap_or(""));
    let turn = notify::Completed {
        agent_id: &record.agent_id,
        has_cause: !asked.message_id.is_empty(),
        content: kind.unwrap_or(""),
        interrupted: false,
        client: asked.client,
    };
    let agent = capabilities(record);
    let notify::Decision::Notify {
        reason,
        push,
        muted,
        ..
    } = notify::decide(said.origin.name(), &turn, &agent, false)
    else {
        return None;
    };
    Some(json!({
        "type": "user-notification",
        "notification_id": notification_id,
        "agent_id": record.agent_id,
        "session": record.session,
        "persona": record.persona,
        "origin": said.origin.name(),
        "reason": reason,
        "cause_message_id": asked.message_id,
        "source_message_id": reply.entry.id(),
        "preview": preview.unwrap_or_default(),
        "preview_parts": parts,
        "done_ts": done_ms,
        "badge": true,
        "unread": true,
        "push": push,
        "muted": muted,
    }))
}

/// What this Host has of a turn an agent finished for its user, as the rule that shows such
/// turns to the Oracle's voice takes it ([`clarp_kernel::oracle::attention::finished`]):
/// what the user was told of its end, and the answer and the message that began it as the
/// agent's conversation has them. `None` where nobody was told of its end.
///
/// `asked` and `answer` are that message and the row that closed the turn. Nothing the
/// user or the Oracle wrote has entered the conversation since: or this would not be the
/// last turn they began.
pub fn finished(
    record: &AgentRecord,
    status: &Status,
    asked: &Versioned,
    answer: &Versioned,
) -> Option<Value> {
    let (Entry::Message(message), Some(end)) = (&asked.entry, &answer.turn) else {
        return None;
    };
    let from = Asked {
        message_id: &message.id,
        client: message.client.as_deref().unwrap_or(""),
    };
    let id = notify::id(&record.agent_id, end.ended_at_ms);
    let mut told = user_notification(record, &id, &from, answer, end.ended_at_ms)?;
    let conversation = session_name(record, status);
    let as_it_has = |row: &Versioned| {
        let row = self::row(row);
        json!({
            "role": row["role"], "agent_id": record.agent_id,
            "backend_session_id": conversation, "origin": row["origin"], "text": row["text"],
        })
    };
    told["notify"] = json!(true);
    told["backend_session_id"] = json!(conversation);
    told["answer"] = as_it_has(answer);
    told["asked"] = as_it_has(asked);
    told["written_to_since"] = json!(false);
    Some(told)
}
