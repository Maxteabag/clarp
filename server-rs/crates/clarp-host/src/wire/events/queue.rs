use clarp_actor::{Status, Waiting};
use clarp_kernel::jobs::Job;
use clarp_kernel::turn::Origin;
use serde_json::{Map, Value, json};

use crate::fleet::{AgentRecord, Directory};
use super::super::messages::automated_prompt;
use super::super::iso;

/// That a user send's delivery may have changed (`delivery-updated`): its identity, and no
/// state; a client reads the state from `GET /log`.
pub fn delivery_updated(record: &AgentRecord, message_id: &str) -> Value {
    json!({
        "type": clarp_kernel::delivery::HINT,
        "session": record.session,
        "agent_id": record.agent_id,
        "message_id": message_id,
    })
}

/// A waiting item's sender name comes from the current roster, by agent id only.
pub(crate) fn queue_sender_name<'a>(
    sender_agent_id: Option<&str>,
    directory: Option<&'a Directory>,
) -> Option<&'a str> {
    let id = sender_agent_id?;
    let name = directory?.by_id(id)?.record.persona.as_str();
    (!name.is_empty()).then_some(name)
}

pub(in crate::wire) fn queue_provenance(
    origin: &Origin,
    sender_agent_id: Option<&str>,
    sender_name: Option<&str>,
) -> [(String, Value); 2] {
    let origin = origin.name();
    let origin = if origin.is_empty() { "user" } else { origin };
    let sender = sender_agent_id
        .filter(|id| !id.is_empty())
        .map(|id| json!({"agent_id": id, "name": sender_name}));
    [
        ("origin".into(), json!(origin)),
        ("sender".into(), json!(sender)),
    ]
}

/// Whether a waiting message is a goal's wake: the Host's own, a message of origin
/// `automation` under a wake's id, and never a person's message whatever id it was sent under.
pub fn is_goal_wake(message: &Waiting) -> bool {
    clarp_kernel::turn::message_automation_kind(message.origin.name(), &message.message_id)
        == clarp_kernel::turn::GOAL_WAKE
}

/// One item from `GET /turn-queue`, including the original fields for older clients.
pub fn queue_item(message: &Waiting, directory: &Directory) -> Value {
    let kind = if message.admission.left_for_later() {
        "later"
    } else {
        "waiting"
    };
    // A goal's wake waits as the Host's own business, not as the long prompt it is.
    let text = automated_prompt(clarp_kernel::turn::GOAL_WAKE)
        .filter(|_| is_goal_wake(message))
        .map_or_else(|| message.text.clone(), str::to_string);
    let mut item = Map::from_iter([
        ("client_msg_id".into(), json!(message.told_id)),
        ("text".into(), json!(text)),
        ("sent_at".into(), json!(iso(message.accepted_at_ms))),
        ("kind".into(), json!(kind)),
        ("status".into(), json!(message.status.name())),
    ]);
    item.insert("id".into(), json!(message.client_id));
    item.insert("enqueued_at".into(), json!(message.accepted_at_ms));
    item.insert("synthesize_audio".into(), json!(message.speak));
    item.insert("read_together".into(), json!(message.read_together));
    item.extend(queue_provenance(
        &message.origin,
        message.sender_agent_id.as_deref(),
        queue_sender_name(message.sender_agent_id.as_deref(), Some(directory)),
    ));
    Value::Object(item)
}

#[derive(Clone, Copy)]
pub struct QueueIdentity<'a> {
    pub client_id: &'a str,
    pub origin: &'a Origin,
    pub sender_agent_id: Option<&'a str>,
    pub sender_name: Option<&'a str>,
}

#[derive(Clone, Copy)]
pub enum QueueUpdate<'a> {
    Mailbox,
    Joined(QueueIdentity<'a>),
    Started(QueueIdentity<'a>),
    Edited {
        item: &'a Waiting,
        text: &'a str,
        sender_name: Option<&'a str>,
    },
    Deleted {
        item: &'a Waiting,
        sender_name: Option<&'a str>,
    },
}

/// The queue changed, with the item that changed when there is one.
pub fn queue_updated(record: &AgentRecord, status: &Status, update: QueueUpdate<'_>) -> Value {
    let mut event = json!({
        "type": "queue-updated",
        "agent_id": record.agent_id,
        "session": record.session,
        "queue_depth": status.listed_queue_depth,
        "queue_paused": status.paused,
        "queue_started": matches!(update, QueueUpdate::Started(_)),
        "queue_revision": status.queue_revision,
    });
    match update {
        QueueUpdate::Joined(item) | QueueUpdate::Started(item) => {
            event["client_msg_id"] = json!(item.client_id);
            for (key, value) in
                queue_provenance(item.origin, item.sender_agent_id, item.sender_name)
            {
                event[key] = value;
            }
        }
        QueueUpdate::Edited {
            item,
            text,
            sender_name,
        } => {
            event["queue_change"] = json!("edited");
            event["text"] = json!(text);
            tell_queue_item(&mut event, item, sender_name);
        }
        QueueUpdate::Deleted { item, sender_name } => {
            event["queue_change"] = json!("deleted");
            tell_queue_item(&mut event, item, sender_name);
        }
        QueueUpdate::Mailbox => {}
    }
    event
}

/// A message joined the queue: as [`queue_updated`] tells it, and whether it is read together
/// with the user's other waiting messages once the turn that runs is over (contract 169).
pub fn queue_joined(
    record: &AgentRecord,
    status: &Status,
    item: QueueIdentity<'_>,
    read_together: bool,
) -> Value {
    let mut event = queue_updated(record, status, QueueUpdate::Joined(item));
    event["read_together"] = json!(read_together);
    event
}

fn tell_queue_item(event: &mut Value, item: &Waiting, sender_name: Option<&str>) {
    if !item.told_id.is_empty() {
        event["client_msg_id"] = json!(item.told_id);
    }
    for (key, value) in queue_provenance(&item.origin, item.sender_agent_id.as_deref(), sender_name)
    {
        event[key] = value;
    }
}


pub fn roster(kind: &str, session: &str) -> Value {
    json!({ "type": "agent-roster", "kind": kind, "session": session })
}

/// An agent was put away or taken back (`archive-changed`): whether it is away now, and who
/// put it away while it is (`archived_by`, absent once it is taken back).
pub fn roster_archived(record: &AgentRecord) -> Value {
    let mut told = roster("archive-changed", &record.session);
    told["archived"] = json!(record.archived_at_ms.is_some());
    if let Some(by) = &record.archived_by {
        told["archived_by"] = json!(by);
    }
    told
}

/// A chat's snooze deadline was set or cleared (`snooze-changed`, feature `chat_snooze`).
pub fn roster_snoozed(record: &AgentRecord) -> Value {
    let mut told = roster("snooze-changed", &record.session);
    told["agent_id"] = json!(record.agent_id);
    told["snoozed_until"] = json!(record.snoozed_until);
    told["fields"] = json!({ "snoozed_until": record.snoozed_until });
    told
}

/// The helper a job only mirrors, when it does. `clarp-sub-agent --clarp-agent` registers a
/// job of kind `sub-agent` that names the helper's session: the helper itself is the
/// sub-agent, and the job that watches it is not a second one. `helper_sessions` are the
/// sessions of the helpers the job's owner made.
pub fn mirrored_helper<'a>(job: &Job, helper_sessions: &[&'a str]) -> Option<&'a str> {
    if job.kind != "sub-agent" {
        return None;
    }
    let named = [
        job.metadata["helper_session"].as_str().unwrap_or(""),
        job.detail.as_str(),
    ];
    named
        .iter()
        .map(|name| name.trim())
        .filter(|name| !name.is_empty())
        .find_map(|name| {
            helper_sessions
                .iter()
                .copied()
                .find(|session| *session == name)
        })
}

/// An agent was made: the apps read the list again.
pub fn roster_created(record: &AgentRecord) -> Value {
    json!({
        "type": "agent-roster",
        "kind": "created",
        "session": record.session,
        "persona": record.persona,
        "voice_id": record.voice_id,
        "backend": record.backend,
    })
}

/// An agent was made from a copy of a session its tool kept.
pub fn roster_forked(record: &AgentRecord) -> Value {
    let mut made = roster_created(record);
    made["kind"] = json!("forked");
    made
}

/// An agent was started again in place: the apps read the list again, and drop what they
/// kept of its conversation.
pub fn roster_started_again(record: &AgentRecord) -> Value {
    json!({
        "type": "agent-roster",
        "kind": "relaunched",
        "session": record.session,
        "persona": record.persona,
        "voice_id": record.voice_id,
        "backend": record.backend,
    })
}

/// An agent has another name: the apps read the list again.
pub fn roster_renamed(session: &str, name: &str) -> Value {
    json!({ "type": "agent-roster", "kind": "agent-renamed", "session": session, "name": name })
}

/// An agent was given a contact (`POST /agent-assign`): its name as a person reads it, its
/// voice and its way of speaking are the contact's now.
pub fn roster_contact_assigned(session: &str, name: &str) -> Value {
    json!({ "type": "agent-roster", "kind": "contact-assigned", "session": session, "name": name })
}

/// A contact was given its picture, or the making of it ended either way: the apps read the
/// list again, and the contact's name says which (`background_job_watcher`).
pub fn roster_persona_updated(persona: &str) -> Value {
    json!({ "type": "agent-roster", "kind": "persona-updated", "persona": persona })
}

/// The personas changed (`persona-created`, `persona-updated`, `persona-deleted`): the apps
/// read the list again.
pub fn roster_personas(kind: &str) -> Value {
    json!({ "type": "agent-roster", "kind": kind })
}

pub fn focus(record: &AgentRecord) -> Value {
    json!({ "type": "agent-focus", "session": record.session, "agent_id": record.agent_id })
}
