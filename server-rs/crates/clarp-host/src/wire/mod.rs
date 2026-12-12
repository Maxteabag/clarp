//! From what the Host knows to what the contract says: the actor's types in the apps' words.
//!
//! The shapes here are the Python Host's, field for field, as the conformance run recorded them
//! (`server-rs/conformance/golden`). Where the Python Host sends a field with an empty value, so
//! does this Host: an app's decoder may count on the field being there. A field this Host has
//! nothing to say about is sent as the Python Host sends it when it has nothing to say.


mod events;
mod media_jobs;
mod messages;
mod notifications;
mod snapshot;
mod snapshot_types;

use clarp_actor::Status;
use clarp_kernel::agent::Rest;
use clarp_kernel::turn::{Activity, Outcome};
use clarp_protocol::events::AgentStateKind;
use serde_json::{Value, json};

use crate::fleet::AgentRecord;

pub(crate) use events::{mark_stall, queue_sender_name, waits_for};
pub use events::{
    QueueIdentity, QueueUpdate, RESPONDING, WorkingWith, activity, delivery_updated, dispatched,
    focus, is_goal_wake, queue_item, queue_joined, queue_updated, removed, roster,
    roster_archived, roster_contact_assigned, roster_created, roster_forked,
    roster_persona_updated, roster_personas, roster_renamed, roster_snoozed,
    roster_started_again, server_version, state, transcript_updated, mirrored_helper,
};
pub use media_jobs::{
    announcement, artifact_updated, attention_updated, audio, audio_across, audio_kept, audio_of,
    computer_job, herald, job, job_timeline, job_updated, tts_error,
};
pub(crate) use messages::previewed_entry;
pub use messages::{
    LOG_PAGE_BUDGET_BYTES, LOG_ROW_PREVIEW_FIELD_LIMIT_BYTES, LOG_ROW_PREVIEW_THRESHOLD_BYTES,
    apply_log_budget, log_response, no_conversation, previewed, roster_names, row, turn_error_of,
    without_tool_details,
};
pub use notifications::{
    Asked, FailedTurn, failed_notification, finished, job_notification, note_notification,
    notification_preview, user_notification, visible_part, visible_preview,
};
#[cfg(test)]
pub(crate) use snapshot::preview_parts;
pub(crate) use snapshot::{
    WireAgentRow, WireBackgroundJobs, WireInteractionCapabilities, WireWorkingWith, activity_typed,
    effective_context_window, live_activity_typed, preview, preview_and_parts, veil_activity_typed,
    veil_live_typed,
};
pub use snapshot::summary;

/// A time as the contract writes it: `2026-09-02T05:41:00.123Z`.
pub fn iso(ms: i64) -> String {
    let days = ms.div_euclid(86_400_000);
    let in_day = ms.rem_euclid(86_400_000);
    // Days since 1970 to a date of the civil calendar (Howard Hinnant's algorithm).
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let day_of_era = z.rem_euclid(146_097);
    let year_of_era =
        (day_of_era - day_of_era / 1_460 + day_of_era / 36_524 - day_of_era / 146_096) / 365;
    let day_of_year = day_of_era - (365 * year_of_era + year_of_era / 4 - year_of_era / 100);
    let month_index = (5 * day_of_year + 2) / 153;
    let day = day_of_year - (153 * month_index + 2) / 5 + 1;
    let month = if month_index < 10 {
        month_index + 3
    } else {
        month_index - 9
    };
    let year = year_of_era + era * 400 + i64::from(month <= 2);
    format!(
        "{year:04}-{month:02}-{day:02}T{:02}:{:02}:{:02}.{:03}Z",
        in_day / 3_600_000,
        in_day / 60_000 % 60,
        in_day / 1_000 % 60,
        in_day % 1_000
    )
}

/// The moment a time of the contract's form names, in milliseconds. `None` for anything else.
pub fn from_iso(text: &str) -> Option<i64> {
    let (date, time) = text.trim().split_once(['T', ' '])?;
    let mut date = date.splitn(3, '-').map(|part| part.parse::<i64>().ok());
    let (year, month, day) = (date.next()??, date.next()??, date.next()??);
    let time = time.trim_end_matches('Z');
    let time = time.split(['+']).next().unwrap_or(time);
    let (clock, fraction) = time.split_once('.').unwrap_or((time, "0"));
    let mut clock = clock.splitn(3, ':').map(|part| part.parse::<i64>().ok());
    let (hour, minute, second) = (
        clock.next()??,
        clock.next()??,
        clock.next().flatten().unwrap_or(0),
    );
    let millis: i64 = format!("{fraction:0<3}").get(..3)?.parse().ok()?;
    if !(1..=12).contains(&month) || !(1..=31).contains(&day) {
        return None;
    }
    // A date of the civil calendar to days since 1970 (Howard Hinnant's algorithm).
    let year = if month <= 2 { year - 1 } else { year };
    let era = year.div_euclid(400);
    let year_of_era = year.rem_euclid(400);
    let month_index = (month + 9) % 12;
    let day_of_year = (153 * month_index + 2) / 5 + day - 1;
    let day_of_era = year_of_era * 365 + year_of_era / 4 - year_of_era / 100 + day_of_year;
    let days = era * 146_097 + day_of_era - 719_468;
    Some(days * 86_400_000 + hour * 3_600_000 + minute * 60_000 + second * 1_000 + millis)
}

/// A moment written to the second (`2027-01-15T08:00:00Z`), as the Python Host writes one
/// where it tells when something was found.
pub fn to_the_second(ms: i64) -> String {
    iso(ms.div_euclid(1_000) * 1_000).replace(".000Z", "Z")
}

/// The state an app shows for an agent.
pub fn state_kind(status: &Status) -> AgentStateKind {
    match (&status.live, &status.last) {
        (Some(live), _) => match &live.activity {
            Activity::Thinking | Activity::Responding | Activity::Retrying(_) => {
                AgentStateKind::Thinking
            }
            Activity::Tool { .. } => AgentStateKind::Tool,
            Activity::Waiting => AgentStateKind::Waiting,
            Activity::Compacting => AgentStateKind::Compacting,
        },
        // It said so itself: work it left running goes on, or no longer does.
        (None, _) if status.resting == Some(Rest::Background) => AgentStateKind::Background,
        (None, _) if status.resting == Some(Rest::Idle) => AgentStateKind::Idle,
        // An agent that came from another Host, where it had worked, and has not run here yet.
        (None, None) if status.arrived => AgentStateKind::Idle,
        // An agent that has never run a turn, also where it begins with a session its tool
        // kept. The Python Host calls it `spawned`.
        (None, None) => AgentStateKind::Spawned,
        (None, Some(last)) => match &last.outcome {
            Outcome::Completed => AgentStateKind::Done,
            // A turn that was stopped, cut off or failed did not finish: the contract's word
            // for all three is "interrupted".
            Outcome::Stopped { .. } | Outcome::Interrupted { .. } | Outcome::Failed { .. } => {
                AgentStateKind::Interrupted
            }
            Outcome::Withdrawn { .. } | Outcome::Replaced { .. } => AgentStateKind::Idle,
        },
    }
}

/// A state's name on the wire without allocating.
pub(crate) fn state_name_str(kind: &AgentStateKind) -> &str {
    match kind {
        AgentStateKind::Thinking => "thinking",
        AgentStateKind::Tool => "tool",
        AgentStateKind::Idle => "idle",
        AgentStateKind::Spawned => "spawned",
        AgentStateKind::Stopped => "stopped",
        AgentStateKind::Done => "done",
        AgentStateKind::Compacting => "compacting",
        AgentStateKind::Waiting => "waiting",
        AgentStateKind::Interrupted => "interrupted",
        AgentStateKind::Background => "background",
        AgentStateKind::Other(other) => other.as_str(),
    }
}

/// A state's name on the wire.
pub fn state_name(kind: &AgentStateKind) -> String {
    state_name_str(kind).to_string()
}

/// When what the agent does last changed: a live turn's last change (a move, a wait begun, an
/// attempt begun), else the state's own time. The time of an activity, as the Python Host
/// stamps a phase change; a turn that runs tools without one that runs now has not been quiet
/// since it started.
fn activity_since(record: &AgentRecord, status: &Status) -> i64 {
    status.live.as_ref().map_or_else(
        || state_since(record, status),
        |live| live.moved_at_ms.max(live.started_at_ms),
    )
}

/// The one time an agent's state and its activity are stamped with, as the Python Host stamps
/// both with the time of the same change. The apps keep the newest of the two and drop what is
/// older, so they must never disagree, and a note on the state never makes it go back.
pub(crate) fn state_stamp(record: &AgentRecord, status: &Status) -> i64 {
    // A tool that started with no move of its own (a second one of the same name) is a change
    // too: the state is as new as the newest tool, as the Python Host stamps a tool's row.
    let newest_tool = status
        .live
        .as_ref()
        .and_then(|live| live.tools.last())
        .map_or(i64::MIN, |tool| tool.started_at_ms);
    let at = activity_since(record, status).max(newest_tool);
    status.note.as_ref().map_or(at, |note| note.at_ms.max(at))
}

/// When the state an app shows began. An agent that never ran has been as it is since it was made.
pub(crate) fn state_since(record: &AgentRecord, status: &Status) -> i64 {
    match (&status.live, &status.last) {
        (Some(live), _) => live.started_at_ms,
        (None, Some(last)) => last.ended_at_ms,
        (None, None) => record.created_at_ms,
    }
}

/// The name of the tool's session: what the tool said, or, before it has said anything, the
/// name the Host gave it.
pub(crate) fn session_name(record: &AgentRecord, status: &Status) -> String {
    match &status.backend_session {
        Some(session) => session.clone(),
        None => conversation_id(record, status),
    }
}

/// The name of an agent's conversation. It is the Host's own: chosen when the agent was made,
/// or brought along when the agent moved here, and the same from the first message on. A tool
/// that can be told its session's name is told this one (Claude); one that names its session
/// itself (Codex) is resumed by its own name, which no client sees. An agent that has not been
/// written to has no conversation yet.
pub fn conversation_id(record: &AgentRecord, status: &Status) -> String {
    if status.head_revision > 0 || status.backend_session.is_some() {
        record.conversation_id.clone()
    } else {
        String::new()
    }
}

/// An agent's own state on its row, before the work it left running is counted
/// (`edge::busy_with`): its `latest_state` and its `status_text`.
pub(crate) fn own_state(status: &Status) -> (String, Option<&String>) {
    let said = (!status.label.is_empty()).then_some(&status.label);
    (state_name(&state_kind(status)), said)
}

/// What an agent's row says of a provider of its own and of cloud speech: only where it has
/// either, so that the row of every other agent is the Python Host's, field for field.
pub(crate) fn own_provider_fields(row: &mut Value, record: &AgentRecord) {
    let bound = record.bound();
    if record.codex_bound() {
        row["codex_home"] = json!(record.codex_home);
        row["codex_provider"] = json!(record.codex_provider);
    }
    if record.agy_bound() {
        row["agy_home"] = json!(record.agy_home);
        row["agy_provider"] = json!(record.agy_provider);
    }
    if bound || record.cloud_speech.is_some() {
        row["cloud_speech"] = json!(record.speaks_to_cloud());
    }
    // The agents (by id) its owner lets read it while it is bound (`bound_privacy`).
    if bound || !record.readers.is_empty() {
        row["readers"] = json!(record.readers);
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests;
