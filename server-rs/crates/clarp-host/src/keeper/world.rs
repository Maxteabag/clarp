//! Gathering a goal's world (conversations, ledger events, and activity window).

use super::*;

// ---- a goal's world --------------------------------------------------------------------------

/// A row of a conversation as the keeper's rules read it. `since_ms`: the time the reading
/// began after, so that the row was written after it, whenever it was begun.
fn row_of(agent_id: &str, version: &Versioned, since_ms: i64, now: i64) -> rules::Row {
    let shown = wire::row(version);
    let said = |key: &str| {
        let said = shown[key].as_str().filter(|said| !said.is_empty());
        said.map(str::to_string)
    };
    let closed = version.turn.as_ref();
    // A turn ends with the row that closed it. What an agent said last so far in a turn
    // that still runs is no end: tool work may follow it.
    let brought = matches!(version.entry, Entry::Imported(_));
    let phase = said("phase").filter(|phase| phase != "final" || closed.is_some() || brought);
    let written = closed.map_or(version.ts_ms, |end| end.ended_at_ms.max(version.ts_ms));
    rules::Row {
        message_id: version.entry.id().to_string(),
        agent_id: agent_id.to_string(),
        seq: i64::try_from(version.revision >> 20).unwrap_or(i64::MAX),
        role: said("role"),
        timestamp: said("timestamp"),
        text: None,
        tools: Vec::new(),
        updated_at: if version.live {
            now
        } else {
            written.max(since_ms + 1)
        },
        origin: said("origin"),
        sender_agent_id: said("sender_agent_id"),
        phase,
    }
}

/// Reads on in an agent's conversation from where it was read to. The first time, from the
/// revision the conversation had at `since_ms`.
async fn read_on(
    member: &Member,
    seen: &mut Seen,
    now: i64,
) -> Result<Vec<rules::Row>, Unavailable> {
    let agent_id = &member.record.agent_id;
    if !seen.agents.contains_key(agent_id) {
        let revision = if member.agent.view().status.head_revision == 0 {
            0
        } else {
            member.agent.revision_at(seen.since_ms).await?
        };
        let begun = Read {
            revision,
            rows: Vec::new(),
        };
        seen.agents.insert(agent_id.clone(), begun);
    }
    let since_ms = seen.since_ms;
    let Some(read) = seen.agents.get_mut(agent_id) else {
        return Ok(Vec::new());
    };
    while member.agent.view().status.head_revision > read.revision {
        let page = member.agent.after(read.revision, PAGE, Which::All).await?;
        for version in &page.entries {
            let row = row_of(agent_id, version, since_ms, now);
            read.rows.retain(|held| held.message_id != row.message_id);
            read.rows.push(row);
        }
        let moved = page.latest_revision > read.revision;
        read.revision = read.revision.max(page.latest_revision);
        if !page.has_more || !moved {
            break;
        }
    }
    read.rows.drain(..read.rows.len().saturating_sub(PAGE));
    Ok(read.rows.clone())
}

/// What the keeper's rules read of a goal: its checkpoints and how its work goes on, without
/// its history.
pub(super) fn light(goal: &Goal) -> Value {
    let mut read = Map::new();
    for key in ["updater", "checkpoint"] {
        if let Some(held) = goal.fields.get(key) {
            read.insert(key.to_string(), held.clone());
        }
    }
    read.insert("continuation".to_string(), json!(goal.continuation));
    Value::Object(read)
}

/// The keeper's citation is an event of this plan in the owner's ledger,
/// including when a different plan used the intervening IDs.
pub(super) fn keeper_event(event: clarp_kernel::goals::ledger::Event) -> rules::Event {
    rules::Event {
        event_id: event.event_id,
        at: event.at,
        kind: event.kind,
        delegation_id: event.delegation_id,
    }
}

/// When an agent last wrote anything: its newest row, or the end of its last turn.
fn last_written(member: &Member) -> Option<i64> {
    let view = member.agent.view();
    let row = view.newest.as_ref().map(|newest| {
        let closed = newest.turn.as_ref();
        closed.map_or(newest.ts_ms, |end| end.ended_at_ms.max(newest.ts_ms))
    });
    let turn = view.status.last.as_ref().map(|last| last.ended_at_ms);
    row.max(turn)
}

/// A goal's world as it was read, for the rules to look at.
pub(super) struct Gathered {
    /// The plan as it is read, where it was read for an update.
    pub(super) plan: Value,
    pub(super) title: String,
    pub(super) status: String,
    pub(super) created_at: i64,
    pub(super) revision: i64,
    pub(super) goal: Value,
    pub(super) owner: String,
    pub(super) owner_name: String,
    pub(super) helpers: Vec<rules::Helper>,
    pub(super) rows: Vec<rules::Row>,
    pub(super) jobs: Vec<rules::Job>,
    pub(super) events: Vec<rules::Event>,
    pub(super) ended: Option<rules::Ended>,
    pub(super) last_written: Option<i64>,
    /// Where the update reads from: the time, and the number of what was done to the goal.
    pub(super) since: (i64, i64),
}

impl Gathered {
    pub(super) fn world(&self) -> rules::World<'_> {
        rules::World {
            status: &self.status,
            created_at: self.created_at,
            goal: &self.goal,
            owner: &self.owner,
            owner_name: &self.owner_name,
            helpers: &self.helpers,
            rows: &self.rows,
            jobs: &self.jobs,
            events: &self.events,
            ended: self.ended.as_ref(),
            last_written: self.last_written,
        }
    }

    /// What happened since where the update reads from.
    pub(super) fn activity(&self) -> rules::Activity {
        rules::activity(&self.world(), self.since.0, self.since.1)
    }
}

/// Reads a goal's world. `full`: from the goal's own start, where it was never updated.
/// `whole`: with the plan that the model reads. Returns no world for a non-active goal.
pub(super) async fn gather(
    app: &App,
    directory: &Directory,
    owner: &Arc<Member>,
    plan_id: &str,
    now: i64,
    (full, whole): (bool, bool),
) -> Option<Gathered> {
    let view = owner.agent.view();
    let book = &view.books.goals;
    let plan = book.plan(plan_id).filter(|plan| plan.status == "active")?;
    let kept = plan.goal.as_ref()?;
    let goal = light(kept);
    let full = full && !python::truthy(&goal["updater"]);
    let (since_ms, requested) = rules::cursor(&goal, plan.created_at, now, full);
    let mut seen = app.keeper.take(plan_id, since_ms);
    let ledger_key = LedgerKey {
        plan_revision: plan.revision,
        event_count: plan.event_count,
        last_event_at: plan.last_event_at,
        requested,
        head_revision: view.status.head_revision,
    };
    let (start, events) = match seen
        .ledger
        .as_ref()
        .filter(|c| !whole && c.key == ledger_key)
    {
        Some(cached) => (cached.start, cached.events.clone()),
        None => {
            let Ok((start, mut page, mut more)) =
                owner.agent.keeper_events(plan_id.into(), requested).await
            else {
                app.keeper.put(plan_id, seen);
                return None;
            };
            let mut events = Vec::new();
            while more {
                let Some(last) = page.last() else {
                    app.keeper.put(plan_id, seen);
                    return None;
                };
                let after = last.event_id;
                events.extend(page.into_iter().map(keeper_event));
                let Ok((next_page, next_more)) =
                    owner.agent.goal_events(plan_id.into(), after, 500).await
                else {
                    app.keeper.put(plan_id, seen);
                    return None;
                };
                page = next_page;
                more = next_more;
            }
            events.extend(page.into_iter().map(keeper_event));
            seen.ledger = Some(CachedLedger {
                key: ledger_key,
                start,
                events: events.clone(),
            });
            (start, events)
        }
    };
    let since = (since_ms, start);

    let owner_id = owner.record.agent_id.as_str();
    let mut helping: Vec<&Arc<Member>> = directory
        .members
        .iter()
        .filter(|member| {
            let record = &member.record;
            // A helper bound to a model provider of its own is read by no model of the Host's,
            // whoever it helps.
            record.parent_agent_id.as_deref() == Some(owner_id)
                && !record.bound()
                && rules::is_helper(record.created_at_ms, false, plan.created_at)
        })
        .collect();
    helping.sort_by_key(|member| member.record.created_at_ms);
    helping.truncate(rules::HELPERS_MOST);

    // What each of them said since, read on from where it was read to.
    let mut rows = Vec::new();
    let mut everyone = vec![owner];
    everyone.extend(helping.iter().copied());
    for member in &everyone {
        if let Ok(said) = read_on(member, &mut seen, now).await {
            rows.extend(said);
        }
    }
    seen.agents.retain(|agent_id, _| {
        let mut ids = everyone.iter().map(|member| &member.record.agent_id);
        ids.any(|id| id == agent_id)
    });
    app.keeper.put(plan_id, seen);

    let helpers = helping
        .iter()
        .map(|member| {
            let record = &member.record;
            rules::Helper {
                agent_id: record.agent_id.clone(),
                session: record.session.clone(),
                backend: record.backend.clone(),
                helper_state: member.shown_helper_state().map(str::to_owned),
                archived: record.archived_at_ms.is_some(),
                last_report: None,
                last_final: None,
            }
        })
        .collect();

    let mut jobs = Vec::new();
    for member in &everyone {
        for job in &member.agent.view().jobs {
            jobs.push(rules::Job {
                job_id: job.id.clone(),
                agent_id: member.record.agent_id.clone(),
                kind: if job.kind == "sub-agent" {
                    "sub-agent"
                } else {
                    "job"
                }
                .into(),
                title: None,
                status: job.status.as_str().to_string(),
                started_at: job.started_at_ms,
                terminal_at: job.terminal_at_ms,
                terminal_reason: None,
            });
        }
    }
    // How the owner's last turn ended, as the Host tells its state to an app.
    let state = wire::state(
        &owner.record,
        &view.status,
        view.backend,
        view.ended.as_ref(),
    );
    let ended = rules::Ended {
        at: state["ts"].as_i64().unwrap_or(0),
        kind: state["kind"].as_str().unwrap_or_default().to_string(),
        reason: state["detail"]["reason"]
            .as_str()
            .unwrap_or_default()
            .to_string(),
    };
    let name = match owner.record.persona.as_str() {
        "" => &owner.record.session,
        persona => persona,
    };
    Some(Gathered {
        // The plan as it is read is what a model is shown: a look has no use for it.
        plan: if whole {
            book.get(plan_id, now)?
        } else {
            Value::Null
        },
        title: plan.title.clone(),
        status: plan.status.clone(),
        created_at: plan.created_at,
        revision: plan.revision,
        goal,
        owner: owner_id.to_string(),
        owner_name: name.to_string(),
        helpers,
        rows,
        jobs,
        events,
        ended: Some(ended),
        last_written: everyone
            .iter()
            .filter_map(|member| last_written(member))
            .max(),
        since,
    })
}

