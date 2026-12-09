use std::time::Duration;

use clarp_kernel::conversation::Message;
use clarp_kernel::janitors::runs::{Delivery, Ended, Handed, Run};
use clarp_kernel::turn::{Admission, Origin, Outcome};

use super::{FROM_A_JANITOR, KIND};
use crate::edge::App;
use crate::unkept::RecordFailure;

// ---- the runner ----------------------------------------------------------------------------

/// How the turn of a run stands in its janitor's conversation: when it started, if it has,
/// and how it ended, if it has.
fn turn_of(app: &App, run: &Run) -> (Option<i64>, Option<Ended>) {
    let directory = app.fleet.directory();
    let Some(member) = directory.janitor(&run.agent_id) else {
        return (None, None);
    };
    let view = member.agent.view();
    let trace = Some(run.trace_id.as_str());
    if let Some(live) = &view.status.live
        && live.trace_id.as_deref() == trace
    {
        return (Some(live.started_at_ms), None);
    }
    let end = view.ended.as_ref();
    let Some(end) = end.filter(|end| end.trace_id.as_deref() == trace && end.replaced_by.is_none())
    else {
        return (None, None);
    };
    let last = view.status.last.as_ref();
    let failed = |why: String| Ended { failed: true, why };
    let ended = match last
        .filter(|last| last.id.0 == end.turn)
        .map(|last| &last.outcome)
    {
        Some(Outcome::Completed) => Ended::default(),
        Some(Outcome::Failed { reason, .. } | Outcome::Interrupted { reason }) => {
            failed(reason.clone())
        }
        Some(Outcome::Stopped { by, .. }) => failed(format!("Stopped by {by}")),
        Some(Outcome::Replaced { .. }) => return (None, None),
        Some(Outcome::Withdrawn { .. }) => {
            failed("Its turn was taken back before it started".to_string())
        }
        // Its end is known and no more of it: what the end says of itself holds.
        None => Ended {
            failed: end.status != "completed",
            why: String::new(),
        },
    };
    (end.started_at_ms, Some(ended))
}

/// Hands the turn of a run to its janitor's own mailbox: a message the Host sends by
/// itself, under the run's id, that waits its turn behind a turn that runs. Nobody is
/// told of it and nothing is said aloud.
async fn deliver(app: &App, hand: &Handed) -> Delivery {
    let directory = app.fleet.directory();
    let Some(member) = directory.janitor(&hand.session) else {
        return Delivery::NotTaken;
    };
    let managed_model = app
        .janitors
        .read(app, |book, _, _| {
            let frozen = book
                .runs
                .get(&hand.run_id)?
                .configuration
                .get("effective_chain")?;
            let first = &frozen["chain"][0];
            (frozen["source"] == "global" && first["provider"] == member.record.backend)
                .then(|| first["model"].as_str().map(str::to_owned))
                .flatten()
        })
        .await
        .ok()
        .flatten();
    let (id, marked) = Message::filed(&hand.run_id);
    let message = Message {
        id,
        marked,
        unminted: true,
        text: hand.prompt.clone(),
        managed_model,
        origin: Origin::Trigger {
            name: FROM_A_JANITOR.to_string(),
        },
        trace_id: Some(hand.run_id.clone()),
        ..Message::default()
    };
    match member.agent.send(message, Admission::Background).await {
        Ok(_) => Delivery::Taken,
        Err(why) if why.1.is_some() => Delivery::Broke(why.0),
        Err(_) => Delivery::Broke("Unavailable".to_string()),
    }
}

/// Takes back the turn of a run that was cut off: a message that waits is withdrawn, a
/// turn that runs is stopped. The janitor's mailbox is not left held: its next run is not
/// this one's.
/// A change the janitors' book made that the fleet refused (the agent gone, its name
/// another's): the book has it and the agent has not. Nothing waits on it: it is said.
pub(super) fn not_amended<T>(app: &App, amended: Result<T, crate::fleet::NotAmended>) {
    let why = match amended {
        Ok(_) => return,
        Err(crate::fleet::NotAmended::Unknown) => "no such agent",
        Err(crate::fleet::NotAmended::Occupied { .. }) => "its name is another agent's",
        Err(crate::fleet::NotAmended::NoContact) => "no contact could be minted for it",
    };
    app.fleet.unkept("agent", why);
}

pub(super) async fn take_back(app: &App, agent: &str, run_id: &str) {
    let directory = app.fleet.directory();
    let Some(member) = directory.janitor(agent).or_else(|| directory.anyone(agent)) else {
        return;
    };
    if let Ok((waiting, _)) = member.agent.queue().await {
        for one in waiting.iter().filter(|one| one.client_id == run_id) {
            let _ = member
                .agent
                .withdraw(one.turn, FROM_A_JANITOR.to_string())
                .await;
        }
    }
    let view = member.agent.view();
    let live = view.status.live.as_ref();
    if live.is_some_and(|live| live.trace_id.as_deref() == Some(run_id)) {
        let _ = member.agent.stop(FROM_A_JANITOR.to_string()).await;
        let _ = member.agent.resume(FROM_A_JANITOR.to_string()).await;
    }
}

/// One look of the runner at every trigger of a scheduled task that may act. The apps are
/// told nothing by it, as on the Python Host: what a run's turn does is told like any turn.
async fn look(app: &App) -> Result<(), RecordFailure> {
    let desk = &app.janitors;
    let ids = desk
        .read(app, |book, world, _| book.scheduled(world))
        .await
        .map_err(RecordFailure::Read)?;
    for id in ids {
        let out = desk
            .read(app, |book, _, _| book.out_for(&id).cloned())
            .await
            .map_err(RecordFailure::Read)?;
        let (started, ended) = out.as_ref().map_or((None, None), |run| turn_of(app, run));
        let (hand, _) = desk
            .update(app, |book, world, now_ms| {
                // Its turn has started: said once, with the time it did.
                let unstarted = out.as_ref().filter(|run| {
                    let kept = book.runs.get(&run.run_id);
                    kept.is_some_and(|kept| kept.started_at.is_none())
                });
                if let (Some(run), Some(started_at)) = (unstarted, started) {
                    let _ = book.started(&run.run_id, world, started_at);
                }
                book.look(&id, ended.as_ref(), world, now_ms)
            })
            .await
            .map_err(RecordFailure::Write)?;
        let Some(hand) = hand else {
            continue;
        };
        let how = deliver(app, &hand).await;
        let handed = desk.update(app, |book, world, now_ms| {
            book.handed(&id, &how, world, now_ms)
        });
        let (taken, _) = handed.await.map_err(RecordFailure::Write)?;
        if how == Delivery::Taken && !taken {
            // The run was cut off between the look and the hand-over.
            take_back(app, &hand.session, &hand.run_id).await;
        }
    }
    Ok(())
}

/// Each keeper gets its look even when another could not read its records.
pub(super) async fn tick(app: &App) {
    if let Err(why) = look(app).await {
        why.report(&app.fleet, KIND);
    }
    // After every look, what was seen of clips is written down: the bookkeeper asks no
    // model and has no turn of its own.
    crate::audio::keep(app).await;
    // And the Quota keeper looks where its look is due, beside the runner.
    crate::quota_keeper::look(app);
    crate::label_checker::look(app);
}

/// Only bound runtimes enter the rotation. A live turn shares its own
/// incremental read with helper cells. Idle hints are delivered by mailbox.
fn visit_idle_bindings(app: &App, after: &mut (String, String)) {
    use clarp_kernel::provider_tasks::{rotate_idle, visit_binding};
    let directory = app.fleet.directory();
    let now = app.clock.now_ms();
    let mut bindings = Vec::new();
    let mut agents = std::collections::BTreeMap::new();
    for member in directory.members.iter().chain(&directory.janitors) {
        let view = member.agent.view();
        if view.broken.is_some() {
            continue;
        }
        let current = view.status.backend_session.as_deref();
        let unfinished = view
            .jobs
            .iter()
            .any(|job| job.provider_owned() && job.status.is_active());
        for (native, ended, first_exit) in &view.provider_bindings {
            if first_exit.is_some_and(|at| clarp_kernel::provider_tasks::turn_link_expired(at, now))
            {
                member.agent.expire_provider_links(native);
            }
            if (view.status.live.is_none() || current != Some(native.as_str()))
                && visit_binding(*ended, unfinished, now)
            {
                bindings.push((member.record.agent_id.clone(), native.clone()));
            }
        }
        // Existing bindings that predate the observer have no cursor yet.
        if member.record.backend == "claude"
            && view.status.live.is_none()
            && let Some(native) = current
            && !view.provider_bindings.iter().any(|(id, _, _)| id == native)
            && visit_binding(
                view.status.last.as_ref().map(|turn| turn.ended_at_ms),
                unfinished,
                now,
            )
        {
            bindings.push((member.record.agent_id.clone(), native.to_owned()));
        }
        agents.insert(member.record.agent_id.as_str(), &member.agent);
    }
    for binding in rotate_idle(bindings, after) {
        if let Some(agent) = agents.get(binding.0.as_str()) {
            agent.visit_provider(&binding.1);
        }
        *after = binding;
    }
}

/// Maximum sleep duration of the janitor runner when no scheduled run, active keeper,
/// or visitable idle binding is due sooner.
const IDLE_CAP: Duration = Duration::from_secs(120);
/// Sleep cap when the label-auditor janitor is enabled (matches its retry interval).
const LABEL_AUDITOR_CAP: Duration = Duration::from_secs(15);

/// Whether any agent currently has an idle provider binding that `visit_idle_bindings`
/// needs to poll.
fn has_visitable_bindings(app: &App) -> bool {
    use clarp_kernel::provider_tasks::visit_binding;
    let directory = app.fleet.directory();
    let now = app.clock.now_ms();
    for member in directory.members.iter().chain(&directory.janitors) {
        let view = member.agent.view();
        if view.broken.is_some() {
            continue;
        }
        let current = view.status.backend_session.as_deref();
        let unfinished = view
            .jobs
            .iter()
            .any(|job| job.provider_owned() && job.status.is_active());
        for (native, ended, first_exit) in &view.provider_bindings {
            if first_exit.is_some_and(|at| clarp_kernel::provider_tasks::turn_link_expired(at, now))
            {
                return true;
            }
            if (view.status.live.is_none() || current != Some(native.as_str()))
                && visit_binding(*ended, unfinished, now)
            {
                return true;
            }
        }
        if member.record.backend == "claude"
            && view.status.live.is_none()
            && let Some(native) = current
            && !view.provider_bindings.iter().any(|(id, _, _)| id == native)
            && visit_binding(
                view.status.last.as_ref().map(|turn| turn.ended_at_ms),
                unfinished,
                now,
            )
        {
            return true;
        }
    }
    false
}

/// Computes the next sleep duration for the janitor runner from armed deadlines so an idle
/// Host sleeps up to [`IDLE_CAP`] instead of waking every 2 seconds, while waking immediately
/// via [`Desk::wake`] when configuration or triggers change.
async fn next_wait(app: &App, every: Duration) -> Duration {
    // Explicit sub-default test intervals keep their fast cadence.
    if app.config.janitors_checked_every_ms < 2_000 {
        return every;
    }
    if has_visitable_bindings(app) {
        return every;
    }
    let min_sleep = Duration::from_millis(50);
    let mut wait = IDLE_CAP;
    let book_wait = app
        .janitors
        .read(app, |book, world, now_ms| {
            let mut due = IDLE_CAP;
            for id in book.scheduled(world) {
                if book.out_for(&id).is_some() {
                    return every;
                }
                let next_at = book.triggers.get(&id).and_then(|trigger| {
                    let generation = book.configs.get(&trigger.agent_id).map(|c| c.generation);
                    book.progress
                        .get(&id)
                        .filter(|p| Some(p.generation) == generation)
                        .and_then(|p| p.next_run_at)
                        .or(trigger.next_run_at)
                });
                match next_at {
                    Some(at) => {
                        let rem_ms = u64::try_from((at - now_ms).max(0)).unwrap_or(0);
                        due = due.min(Duration::from_millis(rem_ms).max(min_sleep));
                    }
                    None => {
                        due = due.min(every);
                    }
                }
            }
            if !book.eligible("audio-bookkeeper", world).is_empty() {
                due = due.min(every);
            }
            if book
                .resolve("label-auditor", None, world)
                .ok()
                .flatten()
                .is_some()
            {
                due = due.min(LABEL_AUDITOR_CAP);
            }
            due
        })
        .await;
    if let Ok(due) = book_wait {
        wait = wait.min(due);
    }
    if let Some(at) = app.quota_keeper.next_due_ms(app.janitors.changes()) {
        let now_ms = app.clock.now_ms();
        let rem_ms = u64::try_from((at - now_ms).max(0)).unwrap_or(0);
        wait = wait.min(Duration::from_millis(rem_ms).max(every));
    }
    wait.max(min_sleep)
}

/// Starts the runner: sleeps until the earliest armed janitor/keeper deadline (capped at
/// [`IDLE_CAP`]) and wakes immediately on [`Desk::wake`] when configuration or triggers change.
/// The Janitors feature (`features::janitors`) calls it only when it is registered.
pub fn run(app: &App) {
    let app = app.clone();
    let every = Duration::from_millis(app.config.janitors_checked_every_ms.max(50));
    tokio::spawn(async move {
        let mut after = Default::default();
        let mut wait = every;
        loop {
            tokio::select! {
                () = tokio::time::sleep(wait) => {}
                () = app.janitors.wake.notified() => {}
            }
            visit_idle_bindings(&app, &mut after);
            tick(&app).await;
            wait = next_wait(&app, every).await;
        }
    });
}

