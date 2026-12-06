//! The tools of the fleet, as this Host does them for the Oracle's router.
//!
//! What a tool means and what it answers are the kernel's rules
//! ([`clarp_kernel::oracle::tools`]). Here they are done with this Host's fleet: an agent's
//! state and what it said are read from the agent itself, work is handed on through the
//! Oracle's book of delegations as any delegation is, and a stop is the book's stop of an
//! agent, with other work handed on in the place of what was stopped where that is asked.

use std::sync::Arc;

use clarp_actor::conversation::Which;
use clarp_kernel::oracle::INTERNAL_PRIMARY_SESSION;
use clarp_kernel::oracle::tools::{self as rules, Agent, Message, Plan, State as Doing};
use clarp_kernel::python;
use serde_json::{Value, json};

use super::delegations;
use crate::edge::App;
use crate::fleet::{AgentRecord, Directory, Member};
use crate::wire;

/// How many active top-level user agents are included in the voice prompt roster.
const VOICE_ROSTER_MOST: usize = 40;
/// How many active top-level user agents are included in the enriched router roster.
const ROUTER_ROSTER_MOST: usize = 25;
/// Compact character cap for personality and each recent message snippet in the router roster.
const ROUTER_SNIPPET_SIGNS: usize = 240;
/// Number of newest user/assistant messages to include per agent in the router roster.
const ROUTER_RECENT_MESSAGES: usize = 2;
/// How many raw non-automated rows to tail to find up to [`ROUTER_RECENT_MESSAGES`] talk rows.
const ROUTER_TAIL_ROWS: usize = 6;

/// What came of a tool.
pub(super) struct Done {
    /// What it answered; nothing where it refused, or could not do it.
    pub receipt: Option<Value>,
    /// The agent that was told to leave what it was handed: none of that is told as a
    /// result of the call.
    pub left: Option<String>,
}

/// An agent of this Host, as the tools of the fleet know one.
fn known(member: &Member) -> Agent<'_> {
    let record = &member.record;
    Agent {
        agent_id: &record.agent_id,
        persona: &record.persona,
        session: &record.session,
        backend: &record.backend,
        personality: &record.personality,
        archived: record.archived_at_ms.is_some(),
        janitor: record.is_janitor,
    }
}

/// The agents of this Host, as the tools of the fleet know them. Its janitors and internal
/// Oracle agent are apart from its roster, and no user-facing tool resolves or lists them.
pub(super) fn agents(directory: &Directory) -> Vec<Agent<'_>> {
    let roster = directory.members.iter();
    roster.map(|member| known(member)).collect()
}

/// Whether a record is a live, top-level user agent eligible for the recency-sorted voice and
/// router rosters (excludes archived agents, janitors, helpers, child agents, and the internal
/// Oracle primary agent).
fn is_top_level_user_agent(record: &AgentRecord) -> bool {
    record.archived_at_ms.is_none()
        && !record.is_janitor
        && !record.is_oracle_internal
        && !record.is_helper()
        && record.parent_agent_id.as_deref().is_none_or(str::is_empty)
}

/// Most recent activity timestamp (epoch ms) observed for a member.
fn activity_ms(member: &Member) -> i64 {
    let view = member.agent.view();
    let mut best = member.record.created_at_ms;
    best = best.max(view.last_real_message_ms);
    best = best.max(view.latest_turn_start);
    if let Some(at) = view.latest_turn_activity {
        best = best.max(at);
    }
    if let Some(at) = view.status.completed_at_ms {
        best = best.max(at);
    }
    if let Some(live) = view.status.live.as_ref() {
        best = best.max(live.started_at_ms);
    }
    if let Some(last) = view.status.last.as_ref() {
        best = best.max(last.ended_at_ms);
    }
    if let Some(newest) = view.newest.as_ref() {
        best = best.max(newest.ts_ms);
    }
    best
}

/// Live top-level user agents ordered by most recent activity descending, then focus, then session.
fn active_top_level(directory: &Directory, limit: usize) -> Vec<(Arc<Member>, i64, bool)> {
    let focus = directory.focus.as_deref();
    let mut ranked: Vec<(Arc<Member>, i64, bool)> = directory
        .members
        .iter()
        .filter(|member| is_top_level_user_agent(&member.record))
        .map(|member| {
            let focused = focus == Some(member.record.agent_id.as_str());
            (member.clone(), activity_ms(member), focused)
        })
        .collect();
    ranked.sort_by(|a, b| {
        b.1.cmp(&a.1)
            .then_with(|| b.2.cmp(&a.2))
            .then_with(|| a.0.record.session.cmp(&b.0.record.session))
    });
    ranked.truncate(limit);
    ranked
}

/// Compact recency-sorted roster for the voice prompt (top 40 top-level user agents).
/// Never exposes `oracle-internal` in `agents` or `oracle_contact`.
pub(super) fn voice_roster(directory: &Directory, contact: &str) -> Value {
    let ranked = active_top_level(directory, VOICE_ROSTER_MOST);
    let shown: Vec<Agent<'_>> = ranked.iter().map(|(member, _, _)| known(member)).collect();
    let is_internal = contact.is_empty() || contact == INTERNAL_PRIMARY_SESSION;
    let shown_contact = if is_internal { "" } else { contact };
    let mut roster = rules::list_agents(&shown, shown_contact);
    if is_internal {
        roster["has_internal_primary"] = json!(true);
    }
    roster
}

/// Enriched recency-sorted roster for the router (top 25 top-level user agents) with cwd, focus,
/// recency age, truncated personality, and up to 2 tightly-truncated recent user/assistant
/// messages (strictly gated on `speaks_to_cloud() && !bound()`). Never exposes `oracle-internal`.
pub(super) async fn router_roster(app: &App, contact: &str) -> Value {
    let now_ms = app.clock.now_ms();
    let ranked = {
        let directory = app.fleet.directory();
        active_top_level(&directory, ROUTER_ROSTER_MOST)
    };
    let mut shown = Vec::with_capacity(ranked.len());
    for (member, last_ms, focused) in ranked {
        let record = &member.record;
        let last_activity_age = rules::age_text((last_ms > 0).then_some(last_ms), now_ms);
        let recent_messages = if record.speaks_to_cloud() && !record.bound() {
            let rows = said(&member, ROUTER_TAIL_ROWS).await.unwrap_or_default();
            let talk: Vec<Value> = rows
                .into_iter()
                .filter(|row| {
                    (row.role == "user" || row.role == "assistant")
                        && !python::strip(&row.text).is_empty()
                })
                .map(|row| {
                    let clean = python::strip(&row.text);
                    json!({
                        "role": row.role,
                        "text": python::first(clean, ROUTER_SNIPPET_SIGNS),
                    })
                })
                .collect();
            let start = talk.len().saturating_sub(ROUTER_RECENT_MESSAGES);
            talk[start..].to_vec()
        } else {
            Vec::new()
        };
        shown.push(json!({
            "name": record.persona,
            "session": record.session,
            "backend": record.backend,
            "cwd": record.cwd,
            "focused": focused,
            "last_activity_age": last_activity_age,
            "personality": python::first(&record.personality, ROUTER_SNIPPET_SIGNS),
            "recent_messages": recent_messages,
        }));
    }
    let shown_contact =
        Some(contact).filter(|contact| !contact.is_empty() && *contact != INTERNAL_PRIMARY_SESSION);
    json!({
        "agents": shown,
        "oracle_contact": shown_contact,
        "has_internal_primary": true,
        "note": "Top active user agents by recency. Route named agents or clear topic/repo owners via delegate_to_agent; route general requests, new work, or multi-agent coordination via investigate_with_oracle (handled automatically by Oracle's anonymous internal primary assistant).",
    })
}

/// A message of an agent's conversation, as it was read.
struct Said {
    id: String,
    role: String,
    text: String,
    timestamp: String,
    at_ms: i64,
}

/// The newest messages of an agent's own talk, the oldest first: without what a watcher or
/// the Host's routine began.
///
/// The Oracle's voice is a provider's in the cloud: an agent whose words stay off the cloud
/// (`cloud_speech` off) is told of with none of them.
async fn said(member: &Member, most: usize) -> Option<Vec<Said>> {
    if !member.record.speaks_to_cloud() || member.record.bound() {
        return Some(Vec::new());
    }
    let page = member
        .agent
        .tail(most, Which::WithoutAutomated)
        .await
        .ok()?;
    let rows = page.entries.iter().map(|entry| {
        let row = wire::row(entry);
        let of = |name: &str| row[name].as_str().unwrap_or("").to_string();
        Said {
            id: of("id"),
            role: of("role"),
            text: of("text"),
            timestamp: of("timestamp"),
            at_ms: entry.ts_ms,
        }
    });
    Some(rows.collect())
}

fn messages(rows: &[Said]) -> Vec<Message<'_>> {
    let rows = rows.iter().map(|row| Message {
        id: &row.id,
        role: &row.role,
        text: &row.text,
        timestamp: &row.timestamp,
        at_ms: row.at_ms,
    });
    rows.collect()
}

/// What a tool is to do, without the agents it was found among: so that it can be done
/// while the fleet goes on.
enum Todo {
    Answer(Value),
    Status(Arc<Member>),
    Messages(Arc<Member>),
    Transcript(Arc<Member>, usize),
    Stop(Arc<Member>, Option<(String, String)>),
    Hand(Arc<Member>, String, String),
}

/// Does what a router wants done with a tool, for the one whose call it is.
pub(super) async fn execute(
    app: &App,
    (principal, contact): (&str, &str),
    wanted: (&str, &Value, &str),
) -> Done {
    let mut left = None;
    let receipt = answered(app, (principal, contact), wanted, &mut left).await;
    Done { receipt, left }
}

/// What a tool answers; `None`: it refused, or could not do it. `left`: the agent a stop
/// reached, also where the work that was to take the place of what it left was refused.
async fn answered(
    app: &App,
    (principal, contact): (&str, &str),
    wanted: (&str, &Value, &str),
    left: &mut Option<String>,
) -> Option<Value> {
    let todo = if wanted.0 == "list_agents" {
        let directory = app.fleet.directory();
        let agents = agents(&directory);
        let shown_contact = if contact == INTERNAL_PRIMARY_SESSION {
            ""
        } else {
            contact
        };
        let mut answer = rules::list_agents(&agents, shown_contact);
        answer["has_internal_primary"] = json!(true);
        Todo::Answer(answer)
    } else if wanted.0 == "investigate_with_oracle"
        && (contact.is_empty() || contact == INTERNAL_PRIMARY_SESSION)
    {
        let internal = super::ensure_internal_primary(app).await.ok()?;
        let planned = {
            let target = [known(&internal)];
            match rules::plan(wanted, principal, &target, INTERNAL_PRIMARY_SESSION).ok()? {
                Plan::Answer(answer) => Ok(answer),
                Plan::Hand {
                    operation_id,
                    request,
                    ..
                } => Err((operation_id, request)),
                _ => return None,
            }
        };
        match planned {
            Ok(answer) => Todo::Answer(answer),
            Err((operation_id, request)) => Todo::Hand(internal, operation_id, request),
        }
    } else {
        let directory = app.fleet.directory();
        let agents = agents(&directory);
        let member = |agent: &Agent| directory.named(agent.agent_id).cloned();
        match rules::plan(wanted, principal, &agents, contact).ok()? {
            Plan::Answer(answer) => Todo::Answer(answer),
            Plan::Status(agent) => Todo::Status(member(agent)?),
            Plan::Messages(agent) => Todo::Messages(member(agent)?),
            Plan::Transcript(agent, limit) => Todo::Transcript(member(agent)?, limit),
            Plan::Stop { agent, follow } => Todo::Stop(member(agent)?, follow),
            Plan::Hand {
                agent,
                operation_id,
                request,
            } => Todo::Hand(member(agent)?, operation_id, request),
        }
    };
    let now_ms = app.clock.now_ms();
    match todo {
        Todo::Answer(answer) => Some(answer),
        Todo::Status(member) => {
            let rows = said(&member, rules::STATUS_MESSAGES).await?;
            let view = member.agent.view();
            let focused = false;
            let (newest, ended) = (view.newest.as_ref(), view.ended.as_ref());
            let row = wire::summary(
                &member.record,
                &view.status,
                view.backend,
                newest,
                ended,
                focused,
            );
            // What an agent bound to a provider of its own is doing (its tools, its commands)
            // is not told to the Oracle's model either: only that it works.
            let nothing = Value::Null;
            let latest = Doing {
                kind: row["latest_state"].as_str().unwrap_or(""),
                detail: if member.record.bound() {
                    &nothing
                } else {
                    &row["activity"]
                },
                at_ms: row["latest_state_ts"].as_i64().filter(|at| *at > 0),
            };
            let rows = messages(&rows);
            Some(rules::status(&known(&member), Some(latest), &rows, now_ms))
        }
        Todo::Messages(member) => {
            let rows = said(&member, 2 * rules::MESSAGES_READ).await?;
            Some(rules::messages(&known(&member), &messages(&rows), now_ms))
        }
        Todo::Transcript(member, limit) => {
            let rows = said(&member, 2 * limit).await?;
            let rows = messages(&rows);
            Some(rules::transcript(&known(&member), &rows, limit, now_ms))
        }
        Todo::Stop(member, follow) => {
            let session = member.record.session.as_str();
            delegations::called_off(app, principal, session)
                .await
                .ok()?;
            *left = Some(session.to_string());
            let Some((operation_id, request)) = follow else {
                return Some(rules::stopped());
            };
            // What is handed on in the place of what was stopped is not held by the stop.
            member.agent.resume("oracle".to_string()).await.ok()?;
            handed(app, principal, (&operation_id, session, &request)).await
        }
        Todo::Hand(member, operation_id, request) => {
            let session = member.record.session.as_str();
            handed(app, principal, (&operation_id, session, &request)).await
        }
    }
}

/// Hands an agent work under a name, as a request for a delegation does: taken once
/// however often it is asked. Says what a router is answered; `None`: it was not taken.
async fn handed(
    app: &App,
    owner: &str,
    (operation_id, session, request): (&str, &str, &str),
) -> Option<Value> {
    let work = (operation_id, session, request);
    let taken = delegations::handed_internal(app, owner, work).await.ok()?;
    let status = taken["status"].as_str()?;
    let shown_session = if session == INTERNAL_PRIMARY_SESSION {
        "Oracle"
    } else {
        session
    };
    Some(rules::handed(status, operation_id, shown_session))
}
