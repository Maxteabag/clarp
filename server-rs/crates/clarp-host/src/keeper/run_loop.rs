//! Goal keeper update execution and background scheduling loop.

use super::world::{Gathered, gather, light};
use super::*;

// ---- one goal ----------------------------------------------------------------------------------

/// The run goals are updated in, and whom its janitor asks.
struct Run {
    run_id: String,
    janitor: String,
    tool: String,
    model: String,
    effort: String,
}

/// How one goal's update ended.
enum Ended {
    /// Written: how many steps changed.
    Updated(usize),
    Skipped(&'static str),
    /// The janitor was paused or set anew while the run was out.
    Cancelled,
    /// The owner changed the plan since it was read.
    Conflict,
    /// By a short code, never by what a model or a tool said.
    Failed(Cow<'static, str>),
}

/// What the run is told of one goal.
struct Done {
    plan_id: String,
    outcome: &'static str,
    error: Cow<'static, str>,
    changed: usize,
}

async fn current(app: &App, run_id: &str) -> bool {
    let asked = app.janitors.read(app, |book, world, now_ms| {
        book.is_current(run_id, world, now_ms)
    });
    asked.await.unwrap_or(false)
}

/// Hands the keeper's write to the goal's owner, and fills the receipt with what was
/// written. `given`: the outcome and the reason of a write the rule made by itself.
async fn write(
    owner: &Member,
    plan_id: &str,
    written: Written,
    (held, given, previous): (&[String], Option<(&str, &str)>, &str),
    receipt: &mut Value,
) -> Ended {
    let progress = clip(python::strip(&written.progress), 2_000);
    let next_work = clip(python::strip(&written.next_work), 1_000);
    let ask = Ask::Keeper {
        plan_id: plan_id.to_string(),
        written: Box::new(written),
    };
    let said = match owner.agent.goal(ask).await {
        Ok(said) => said,
        Err(_) => return Ended::Failed(Cow::Borrowed("owner_unavailable")),
    };
    match said.exit {
        0 => {}
        goaltool::OWNER_AHEAD => return Ended::Conflict,
        goaltool::CLOSED => return Ended::Failed(Cow::Borrowed("goal_closed")),
        _ => return Ended::Failed(Cow::Borrowed("invalid_update")),
    }
    let result: Value = serde_json::from_str(said.stdout.trim()).unwrap_or_default();
    let changed = result["changed_steps"]
        .as_array()
        .cloned()
        .unwrap_or_default();
    let mut steps: Vec<Value> = changed
        .iter()
        .map(|step| {
            let note = clip(step["note"].as_str().unwrap_or_default(), 300);
            json!({ "item_id": step["item_id"], "from": step["from"], "to": step["status"], "note": note })
        })
        .collect();
    let moved = |item_id: &String| {
        changed
            .iter()
            .any(|step| step["item_id"] == item_id.as_str())
    };
    let held: Vec<&String> = held.iter().filter(|item_id| !moved(item_id)).collect();
    for item_id in &held {
        steps.push(json!({ "item_id": item_id, "from": null, "to": "held", "note": HELD }));
    }
    let outcome = match given {
        Some((outcome, _)) => outcome,
        None if !changed.is_empty() => "updated",
        None if !held.is_empty() => "held_by_evidence_rule",
        None if progress != previous => "updated",
        None => "unchanged",
    };
    receipt["steps"] = json!(steps);
    receipt["progress"] = json!(clip(&progress, 500));
    receipt["next_work"] = json!(clip(&next_work, 300));
    receipt["outcome"] = json!(outcome);
    if let Some((_, reason)) = given {
        receipt["reason"] = json!(clip(reason, 200));
    }
    Ended::Updated(changed.len())
}

/// Reads, asks and writes one goal, as the Python Host's `update` does. The receipt is
/// filled as it goes, so that an update that fails part-way still says what was known.
async fn keep(
    app: &App,
    run: &Run,
    plan_id: &str,
    (now, full): (i64, bool),
    receipt: &mut Value,
) -> Ended {
    let directory = app.fleet.directory();
    let owner_id = goaltool::owner_of(plan_id);
    let mut owners = directory.members.iter();
    let Some(owner) = owners.find(|member| member.record.agent_id == owner_id) else {
        return Ended::Skipped("owner unavailable");
    };
    // What a goal of an agent bound to a model provider of its own did is read by no model
    // of the Host's.
    if owner.record.bound() {
        return Ended::Skipped("bound to a model provider of its own");
    }
    let Some(read) = gather(app, &directory, owner, plan_id, now, (full, true)).await else {
        return Ended::Skipped("closed");
    };
    receipt["title"] = json!(clip(&read.title, 200));
    let world = read.world();
    let (mut sheet, mut refs) = rules::fact_sheet(&world, now);
    let seen = read.activity();
    let until = now.max(seen.newest_ms);
    // The timestamps and kinds explain what woke the keeper without quoting the work.
    let newest_triggers = seen.triggers.len().saturating_sub(20);
    sheet["recent_activity"] = json!(&seen.triggers[newest_triggers..]);
    if seen.newest_event != 0 {
        refs.push(format!("goal_event:{}", seen.newest_event));
    }
    receipt["source_refs"] = json!(refs.iter().take(40).collect::<Vec<_>>());
    let stalled = rules::stall(&world, now);
    let line = stalled
        .as_ref()
        .map(|found| rules::stall_line(found.since, found.cause));
    let line = line.unwrap_or_default();
    let previous = read.goal["updater"]["progress"]
        .as_str()
        .unwrap_or_default();
    let written = |steps, progress: String, next_work: &str, model: &str| Written {
        seen_revision: read.revision,
        steps,
        progress,
        next_work: next_work.to_string(),
        model: model.to_string(),
        source_refs: refs.clone(),
        through_ms: until,
        through_event: seen.newest_event,
        janitor_agent_id: run.janitor.clone(),
    };
    if seen.triggers.is_empty() {
        let Some(stalled) = stalled else {
            return Ended::Skipped("nothing new");
        };
        if previous.starts_with(&line) {
            return Ended::Skipped("already marked stalled");
        }
        // Nothing new to read: the rule says the goal has stalled. No model, no step.
        if !current(app, &run.run_id).await {
            return Ended::Cancelled;
        }
        receipt["model"] = json!("rule");
        let by_rule = written(Vec::new(), line, STALLED_NEXT, "rule");
        let given = (&[][..], Some(("stalled", stalled.code)), previous);
        return write(owner, plan_id, by_rule, given, receipt).await;
    }
    let prompt = rules::prompt(&read.plan, &sheet, "");
    let asked = prompt.strip_prefix(rules::SYSTEM).map(str::trim_start);
    let word = |word: &str| (!word.is_empty()).then(|| word.to_string());
    let reading = Reading {
        instructions: rules::SYSTEM.to_string(),
        asked: asked.unwrap_or(&prompt).to_string(),
        schema: rules::schema(&read.plan).to_string(),
        model: word(&run.model),
        effort: word(&run.effort),
    };
    let primary = clarp_kernel::janitors::fallbacks::Pick {
        backend: run.tool.clone(),
        model: run.model.clone(),
        effort: run.effort.clone(),
    };
    let plan = &read.plan;
    let answer = execute(app, &run.run_id, plan_id, primary, |pick| {
        let mut reading = reading.clone();
        async move {
            reading.model = (!pick.model.is_empty()).then_some(pick.model);
            reading.effort = (!pick.effort.is_empty()).then_some(pick.effort);
            let answer = once::read_on(app, &pick.backend, &reading, WITHIN)
                .await
                .map_err(Failure::runner)?;
            let raw = clarp_kernel::router::extract_json(&answer)
                .map_err(|e| Failure::model("parse_error", e))?;
            let result = rules::decide(plan, &Value::Object(raw));
            if result.1.is_empty() {
                return Err(Failure::model("parse_error", "invalid keeper response"));
            }
            Ok(result)
        }
    })
    .await;
    let ((steps, progress, next_work), actual) = match answer {
        Ok(value) => value,
        Err(error) if error.code == "cancelled" => return Ended::Cancelled,
        // The facts name a failed tool's exit (`<backend>_exit_<N>`), never its words.
        Err(error) => {
            let named = error
                .facts
                .as_deref()
                .and_then(clarp_kernel::failures::keeper_code);
            return Ended::Failed(named.map_or(Cow::Borrowed(error.code), Cow::Owned));
        }
    };
    receipt["model"] = json!(actual.model);
    let progress = if line.is_empty() || progress.starts_with(&line) {
        progress
    } else {
        format!("{line} {progress}")
    };
    if !current(app, &run.run_id).await {
        return Ended::Cancelled;
    }
    let held: Vec<String> = steps
        .iter()
        .filter(|(_, _, note)| note.starts_with(rules::HELD_NOTE))
        .map(|(item_id, _, _)| item_id.clone())
        .collect();
    let by_model = written(steps, progress, &next_work, &actual.model);
    write(owner, plan_id, by_model, (&held, None, previous), receipt).await
}

/// One goal of a run: updated, and its receipt kept whatever became of it.
async fn update(app: &App, run: &Run, plan_id: &str, at: (i64, bool)) -> Done {
    let started = Instant::now();
    let mut receipt = json!({
        "receipt_id": format!("{}:{plan_id}", run.run_id), "run_id": run.run_id,
        "plan_id": plan_id, "title": "", "outcome": "", "reason": "", "steps": [],
        "progress": "", "next_work": "", "source_refs": [], "model": run.model,
        "input_tokens": null, "output_tokens": null, "duration_ms": null, "error": "",
        "created_at": 0,
    });
    let ended = keep(app, run, plan_id, at, &mut receipt).await;
    let (outcome, error, changed) = match ended {
        Ended::Updated(changed) => ("updated", Cow::Borrowed(""), changed),
        Ended::Skipped(why) => {
            receipt["outcome"] = json!("skipped");
            receipt["reason"] = json!(why);
            ("skipped", Cow::Borrowed(""), 0)
        }
        Ended::Cancelled => {
            receipt["outcome"] = json!("cancelled");
            receipt["reason"] = json!("configuration changed");
            ("cancelled", Cow::Borrowed(""), 0)
        }
        Ended::Conflict => {
            receipt["outcome"] = json!("refused_owner_changed");
            receipt["error"] = json!("owner_changed_plan");
            ("conflict", Cow::Borrowed("owner_changed_plan"), 0)
        }
        Ended::Failed(code) => {
            receipt["outcome"] = json!("failed");
            receipt["error"] = json!(code.as_ref());
            ("failed", code, 0)
        }
    };
    let took = i64::try_from(started.elapsed().as_millis()).unwrap_or(i64::MAX);
    receipt["duration_ms"] = json!(took);
    receipt["created_at"] = json!(app.clock.now_ms());
    app.keeper.keep_receipt(app, receipt).await;
    Done {
        plan_id: plan_id.to_string(),
        outcome,
        error,
        changed,
    }
}

// ---- the loop ----------------------------------------------------------------------------------

/// An open goal of an agent in a keeper's scope.
struct Open {
    owner: Arc<Member>,
    plan_id: String,
    needs_catch_up: bool,
}

/// The open goals of the agents a keeper with this scope keeps for: durable goals that are
/// active, of agents that are no janitors and were not put away.
fn open_goals(directory: &Directory, scope: &Map<String, Value>, now: i64) -> Vec<Open> {
    let mut open = Vec::new();
    for member in &directory.members {
        let record = &member.record;
        let target = Agent {
            agent_id: record.agent_id.clone(),
            is_janitor: record.is_janitor,
            archived: record.archived_at_ms.is_some(),
            bound: record.bound(),
            ..Agent::default()
        };
        if !in_scope(scope, &target) {
            continue;
        }
        let view = member.agent.view();
        for plan in view.books.goals.plans() {
            let open_now = plan.status == "active";
            let Some(goal) = plan.goal.as_ref().filter(|_| open_now) else {
                continue;
            };
            let read = light(goal);
            open.push(Open {
                owner: member.clone(),
                plan_id: plan.plan_id.clone(),
                needs_catch_up: rules::needs_catch_up(&read, &plan.status, plan.created_at, now),
            });
        }
    }
    open
}

/// One keeper's turn at its goals: which are due, and a run for those that are. Answers
/// `(ran, has_open_goals)`.
async fn keep_goals(
    app: &App,
    janitor: &str,
    config: &Value,
    scope: &Map<String, Value>,
) -> (bool, bool) {
    let watch = rules::watch(config);
    if watch.progress_attachment.is_empty() {
        return (false, false);
    }
    let attachment = watch.progress_attachment.as_str();
    let now = app.clock.now_ms();
    // A keeper that was set anew begins its own state anew.
    let generation = config["generation"].clone();
    let fresh = || json!({ "generation": generation });
    let mut progress = app.keeper.progress(app, attachment).await;
    if progress["generation"] != generation {
        progress = fresh();
    }
    let directory = app.fleet.directory();
    let open = open_goals(&directory, scope, now);
    let has_open = !open.is_empty();
    let ids: Vec<String> = open.iter().map(|goal| goal.plan_id.clone()).collect();
    app.keeper.forget_all_but(&ids);
    // Each goal's world is read before the rule looks: the rule does not wait. A goal that
    // waits to be tried again is not looked at.
    let mut worlds: HashMap<&str, Gathered> = HashMap::new();
    let mut listed = Vec::new();
    for goal in &open {
        let plan_id = goal.plan_id.as_str();
        let state = &progress["goals"][plan_id];
        let waits = python::truthy(&state["retry_at"])
            && state["retry_at"].as_i64().is_some_and(|at| now < at);
        let full = goal.needs_catch_up && progress["caught_up"].get(plan_id).is_none();
        if !waits {
            let read = gather(app, &directory, &goal.owner, plan_id, now, (full, false)).await;
            let Some(read) = read else {
                continue;
            };
            worlds.insert(plan_id, read);
        }
        listed.push(rules::Open {
            plan_id,
            needs_catch_up: goal.needs_catch_up,
        });
    }
    let mut ready = {
        let mut look = |plan_id: &str, _: bool| match worlds.get(plan_id) {
            Some(read) => rules::watched(read.activity(), &watch),
            None => rules::Activity::default(),
        };
        let mut stalled = |plan_id: &str| {
            let read = worlds.get(plan_id);
            read.is_some_and(|read| rules::needs_stall_flag(&read.world(), now))
        };
        rules::due(&watch, &mut progress, now, &listed, &mut look, &mut stalled)
    };
    let from_their_start: Vec<String> = ready
        .iter()
        .filter(|plan_id| python::truthy(&progress["goals"][plan_id.as_str()]["catch_up"]))
        .cloned()
        .collect();
    app.keeper.keep_progress(app, attachment, progress).await;
    if ready.is_empty() {
        return (false, has_open);
    }
    let at_once = config["options"]["max_goals_per_run"].as_i64();
    let at_once = at_once.unwrap_or(GOALS_AT_ONCE).clamp(1, GOALS_AT_ONCE);
    ready.truncate(usize::try_from(at_once).unwrap_or(1));

    // One run of the janitor for all of them: the same goals at the same moment are the
    // same run.
    let request = rules::request_id(janitor, generation.as_i64().unwrap_or(0), &ready, now);
    let named = serde_json::to_string(&ready).unwrap_or_default();
    let digest: String = Sha256::digest(named.as_bytes())
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect();
    let context = json!({ "input_hash": digest, "target_count": ready.len() });
    let begun = app.janitors.with(app, |book, world, now_ms| {
        // The goals were picked from this generation's scope.
        let configured = book.configs.get(janitor)?;
        if Some(configured.generation) != generation.as_u64() {
            return None;
        }
        let mut on = book.eligible(ROLE, world).into_iter();
        let keeper = Some(on.find(|agent_id| agent_id == janitor)?);
        let (request, said) = (json!(request), Some(&context));
        let run = book.begin_run_of(keeper, ROLE, &request, said, None, world, now_ms);
        let run = run.ok().flatten()?;
        let run_id = run["run_id"].as_str()?.to_string();
        book.claim_run(&run_id, world, now_ms).then_some(run)
    });
    let Some(begun) = begun.await.ok().flatten() else {
        return (false, has_open);
    };
    let frozen = |key: &str| {
        let word = begun["configuration"][key].as_str();
        word.unwrap_or_default().to_string()
    };
    let run = Run {
        run_id: begun["run_id"].as_str().unwrap_or_default().to_string(),
        janitor: begun["agent_id"].as_str().unwrap_or(janitor).to_string(),
        tool: frozen("backend"),
        model: frozen("model"),
        effort: frozen("effort"),
    };
    let updates = ready.iter().map(|plan_id| {
        let full = from_their_start.contains(plan_id);
        update(app, &run, plan_id, (now, full))
    });
    let done = futures_util::future::join_all(updates).await;

    // How each ended is written into the keeper's own state, as it is now.
    let mut progress = app.keeper.progress(app, attachment).await;
    if progress["generation"] != generation {
        progress = fresh();
    }
    let settled = app.clock.now_ms();
    for goal in &done {
        rules::settle(
            &mut progress,
            &goal.plan_id,
            goal.outcome,
            settled,
            &goal.error,
        );
    }
    app.keeper.keep_progress(app, attachment, progress).await;

    let count = |outcome: &str| done.iter().filter(|goal| goal.outcome == outcome).count();
    let (updated, failed) = (count("updated"), count("failed"));
    let changed: usize = done.iter().map(|goal| goal.changed).sum();
    let mut summary = format!(
        "Updated {updated} of {} goals; {changed} step changes",
        ready.len()
    );
    if failed > 0 {
        summary.push_str(&format!("; {failed} failed"));
    }
    let activity = match (failed == ready.len(), changed > 0 || updated > 0) {
        (true, _) => "failed",
        (false, true) => "worked",
        (false, false) => "idle",
    };
    let result = json!({ "summary": summary, "item_count": updated, "target_count": ready.len() });
    let told = app.janitors.with(app, |book, world, now_ms| {
        let (outcome, error) = match activity {
            "failed" => ("failed", summary.as_str()),
            _ => ("completed", ""),
        };
        let said = Some((activity, summary.as_str()));
        book.complete_run(
            &run.run_id,
            outcome,
            Some(&result),
            error,
            said,
            world,
            now_ms,
        )
    });
    let _ = told.await;
    (true, true)
}

/// One pass over the keepers that are on. One run is made at most, as on the Python Host.
/// Returns `true` when at least one enabled keeper is watching active durable goals.
async fn pass(app: &App) -> bool {
    let Ok(_one) = app.keeper.passing.try_lock() else {
        return true;
    };
    let keepers = app.janitors.read(app, |book, world, now_ms| {
        let on = book.eligible(ROLE, world).into_iter();
        let read = on.filter_map(|agent_id| {
            let shown = book.shown(&agent_id, world, now_ms).ok()?;
            let scope = book.configs.get(&agent_id)?.scope.clone();
            Some((agent_id, shown, scope))
        });
        read.collect::<Vec<_>>()
    });
    let mut has_active_work = false;
    for (janitor, config, scope) in keepers.await.unwrap_or_default() {
        let (ran, has_open) = keep_goals(app, &janitor, &config, &scope).await;
        if ran {
            return true;
        }
        has_active_work |= has_open;
    }
    has_active_work
}

pub(super) fn next_sleep(has_active_work: bool, every: Duration, idle_cap: Duration) -> Duration {
    if every < FAST_TEST_THRESHOLD || has_active_work {
        every
    } else {
        idle_cap.max(every)
    }
}

fn is_relevant_event(json: &str) -> bool {
    json.contains("\"janitor-changed\"")
        || json.contains("\"plan-updated\"")
        || json.contains("\"agent-state\"")
        || json.contains("\"transcript-updated\"")
}

async fn wait_relevant_event(
    events: &mut tokio::sync::broadcast::Receiver<Arc<crate::hub::Published>>,
    app: &App,
    last_changes: u64,
) {
    loop {
        match events.recv().await {
            Ok(event) => {
                if app.janitors.changes() != last_changes || is_relevant_event(&event.json) {
                    return;
                }
            }
            Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => return,
            Err(tokio::sync::broadcast::error::RecvError::Closed) => {
                std::future::pending::<()>().await;
            }
        }
    }
}

/// Starts the keeper's loop. Sleeps up to [`IDLE_CAP`] when no enabled keeper has active
/// durable goals to watch, waking immediately on janitor or goal/agent activity.
pub fn run(app: &App) {
    let app = app.clone();
    let every = Duration::from_millis(app.config.goals_kept_every_ms.max(50));
    tokio::spawn(async move {
        let mut events = app.hub.resume(None).live;
        let mut wait = every;
        loop {
            while matches!(
                events.try_recv(),
                Ok(_) | Err(tokio::sync::broadcast::error::TryRecvError::Lagged(_))
            ) {}
            let changes = app.janitors.changes();
            if wait > every {
                tokio::select! {
                    () = tokio::time::sleep(wait) => {}
                    () = wait_relevant_event(&mut events, &app, changes) => {}
                }
            } else {
                tokio::time::sleep(wait).await;
            }
            let has_active_work = pass(&app).await;
            wait = next_sleep(has_active_work, every, IDLE_CAP);
        }
    });
}

