//! Goal action dispatch (checkpoint, pause, resume, replan, waive, cancel, etc.).

use super::*;

impl GoalBook {
    /// Everything else a goal's owner does to it: a checkpoint, a pause, a new plan, a note.
    pub fn act(
        &self,
        plan_id: &str,
        revision: i64,
        action: &str,
        data: &Value,
        world: &mut World<'_>,
    ) -> Result<Change, Refused> {
        self.act_by(false, plan_id, revision, action, data, world)
    }

    /// What the user does to a goal, through an app. The user may do what the owner may, and
    /// one thing the owner may not: set a criterion aside, or take that back.
    pub fn act_for_user(
        &self,
        plan_id: &str,
        revision: i64,
        action: &str,
        data: &Value,
        world: &mut World<'_>,
    ) -> Result<Change, Refused> {
        self.act_by(true, plan_id, revision, action, data, world)
    }

    pub(super) fn act_by(
        &self,
        by_user: bool,
        plan_id: &str,
        revision: i64,
        action: &str,
        data: &Value,
        world: &mut World<'_>,
    ) -> Result<Change, Refused> {
        let now = world.now_ms;
        let Some(known) = self.plan(plan_id) else {
            return refuse("task plan not found");
        };
        check_revision(known, Some(revision), || format!("get {plan_id}"))?;
        let mut plan = known.clone();
        let mut data = if is_true(data) && data.is_object() {
            data.clone()
        } else {
            json!({})
        };
        let mut documents: Vec<Document> = Vec::new();
        let was_legacy = plan.goal.is_none();
        if action == "enroll" && was_legacy {
            if plan.status != "active" {
                return refuse("only active legacy work can enroll");
            }
            let (goal, enrolled) = new_goal(
                &plan.agent_id,
                &plan.title,
                &data,
                world.native_session,
                now,
            )?;
            plan.goal = Some(goal);
            plan.recovery_enabled = i64::from(enrolled);
            plan.event_count += 1;
            plan.last_event_at = Some(now);
        }
        let Some(mut goal) = plan.goal.take() else {
            return refuse("legacy plan must be explicitly enrolled as a goal");
        };
        if matches!(
            plan.status.as_str(),
            "completed" | "cancelled" | "superseded"
        ) {
            return refuse("goal is closed");
        }
        let reason = stripped(data.get("reason"));
        match action {
            "enroll" if !was_legacy => {
                if data.get("enroll") != Some(&Value::Bool(true)) || reason.is_empty() {
                    return refuse("explicit enrollment requires enroll:true and a reason");
                }
                let native = world.native_session;
                let bound = goal.text("native_session_id");
                if native.is_empty() || !(bound.is_empty() || bound == native) {
                    return refuse("verify and rebind the owner conversation before enrollment");
                }
                goal.fields
                    .insert("native_session_id".to_string(), json!(native));
                plan.recovery_enabled = 1;
                let wake = &mut goal.continuation;
                let next = generation(wake) + 1;
                set(
                    wake,
                    json!({ "generation": next, "request_id": "", "lease_until": null }),
                );
                if plan.status == "active" {
                    set(
                        wake,
                        json!({
                            "state": "ready", "due_at": now + 15_000, "reason": reason,
                            "observed_state": "ready", "observed_reason": reason,
                            "observed_at": now,
                        }),
                    );
                }
            }
            "enroll" => {}
            "pause" | "cancel" | "supersede" | "block" | "resume" => {
                if reason.is_empty() {
                    return refuse("goal control requires a reason");
                }
                if action == "supersede" {
                    let other = plain(data.get("replacement_id"));
                    let same_owner = self
                        .plan(&other)
                        .is_some_and(|replacement| replacement.agent_id == plan.agent_id);
                    if !same_owner || other == plan_id {
                        return refuse("replacement must be another plan owned by the same agent");
                    }
                    goal.fields
                        .insert("superseded_by".to_string(), json!(other));
                }
                let status = match action {
                    "pause" => "paused",
                    "cancel" => "cancelled",
                    "supersede" => "superseded",
                    "block" => "blocked",
                    _ => "active",
                };
                let waiting = goal.state() == "waiting";
                let wake = &mut goal.continuation;
                if action == "resume" {
                    wake.insert(
                        "resume_queue_revision".to_string(),
                        json!(world.queue_revision),
                    );
                }
                // What the goal waited for when it was paused or blocked, it waits for again
                // when it is resumed, with the deadline it had.
                if matches!(action, "pause" | "block") && waiting {
                    let due = wake.get("due_at").cloned().unwrap_or(Value::Null);
                    wake.insert("paused_dependency_due_at".to_string(), due);
                }
                let held_through = wake.contains_key("paused_dependency_due_at");
                let has_result = truthy(wake.get("dependency_result"));
                let awaited = action == "resume"
                    && truthy(wake.get("dependency_key"))
                    && held_through
                    && !has_result;
                let paused_due = if matches!(action, "resume" | "cancel" | "supersede") {
                    wake.remove("paused_dependency_due_at")
                } else {
                    None
                };
                // A result that was held through the pause is delivered now.
                let held_result = action == "resume"
                    && has_result
                    && paused_due.as_ref().is_some_and(|due| !due.is_null());
                let next_state = match action {
                    "resume" if awaited => "waiting",
                    "resume" => "ready",
                    _ => status,
                };
                let due_at = if action != "resume" {
                    Value::Null
                } else if awaited {
                    let due = paused_due.as_ref().and_then(Value::as_i64).unwrap_or(0);
                    json!(due.max(now + 15_000))
                } else if held_result {
                    json!(now)
                } else {
                    json!(now + 15_000)
                };
                let next = generation(wake) + 1;
                set(
                    wake,
                    json!({
                        "generation": next, "state": next_state, "reason": reason,
                        "observed_state": next_state, "observed_reason": reason,
                        "observed_at": now, "due_at": due_at, "lease_until": null,
                        "request_id": "", "attempts": 0,
                    }),
                );
                plan.status = status.to_string();
                plan.completed_at = matches!(action, "cancel" | "supersede").then_some(now);
                match action {
                    "pause" => freeze_running(&mut plan, now),
                    "resume" => thaw_running(&mut plan, now),
                    "block" => close_running(&mut plan, "blocked", now),
                    _ => close_running(&mut plan, "cancelled", now),
                }
            }
            "rebind" => {
                let native = world.native_session;
                if plan.status != "paused"
                    || reason.is_empty()
                    || native.is_empty()
                    || data.get("native_session_id").and_then(Value::as_str) != Some(native)
                {
                    return refuse(
                        "pause first, then explicitly name the verified current native \
                         conversation and reason",
                    );
                }
                goal.fields
                    .insert("native_session_id".to_string(), json!(native));
                let wake = &mut goal.continuation;
                let next = generation(wake) + 1;
                set(
                    wake,
                    json!({
                        "generation": next, "request_id": "", "lease_until": null,
                        "reason": "Owner conversation rebound; explicitly resume when authorized",
                    }),
                );
            }
            "document" => documents = self.written(plan_id, &json!([data]), now)?,
            "checkpoint" => {
                let paused = plan.status == "paused";
                if !matches!(plan.status.as_str(), "active" | "paused") {
                    return Err(Refused(if plan.status == "blocked" {
                        format!(
                            "resume goal before checkpointing: it is blocked; \
                             `clarp-goal resume {plan_id} {} '{{\"reason\":\"...\"}}'`",
                            plan.revision
                        )
                    } else {
                        format!("the goal is {} and takes no checkpoint", plan.status)
                    }));
                }
                if paused && truthy(data.get("continuation")) {
                    return refuse(
                        "Nothing was saved: the goal is paused, so a checkpoint records progress \
                         and evidence only. Send it again without continuation, or resume the \
                         goal first",
                    );
                }
                let progress = stripped(data.get("progress"));
                let next_work = stripped(data.get("next_work"));
                if progress.is_empty() || next_work.is_empty() {
                    return refuse("checkpoint requires progress and next work");
                }
                let evidence = data.get("evidence").filter(|e| is_true(e)).cloned();
                if let Some(Value::Object(evidence)) = &evidence {
                    let criteria = goal
                        .fields
                        .get_mut("criteria")
                        .and_then(Value::as_array_mut);
                    let mut none = Vec::new();
                    let criteria = criteria.unwrap_or(&mut none);
                    for (id, proof) in evidence {
                        let criterion = criteria
                            .iter_mut()
                            .find(|criterion| criterion["id"].as_str() == Some(id.as_str()));
                        match criterion.and_then(Value::as_object_mut) {
                            Some(criterion) if !text(proof).trim().is_empty() => {
                                criterion.insert("evidence".to_string(), json!(text(proof)));
                            }
                            _ => return refuse("unknown criterion or empty evidence"),
                        }
                    }
                }
                let changes = data.get("documents").filter(|d| is_true(d)).cloned();
                documents = self.written(plan_id, &changes.unwrap_or_else(|| json!([])), now)?;
                // While the goal is paused, how it goes on is the pause's to say.
                let given = data.get("continuation").filter(|c| is_true(c) && !paused);
                let wake_in = given.cloned().unwrap_or_else(|| json!({}));
                let kind = wake_in
                    .get("kind")
                    .map_or_else(|| "timer".to_string(), text);
                let kind = kind.as_str();
                if !matches!(kind, "timer" | "dependency" | "blocked") {
                    return refuse("invalid continuation kind");
                }
                let due = wake_in.get("due_at").and_then(Value::as_i64);
                let due = due.filter(|due| *due != 0).unwrap_or(now + 120_000);
                let wake_reason = stripped(wake_in.get("reason"));
                let wake_key = stripped(wake_in.get("key"));
                if kind == "dependency"
                    && (wake_key.is_empty() || wake_reason.is_empty() || due <= now)
                {
                    return refuse("dependency requires key, wait reason and future timeout");
                }
                if kind == "blocked" && wake_reason.is_empty() {
                    return refuse("blocker requires a reason");
                }
                let job_handle = plain(wake_in.get("job_handle"));
                if !job_handle.is_empty() {
                    let (job_id, job_generation) = parse_handle(&job_handle);
                    if kind != "dependency" || !(world.has_job)(&job_id, job_generation) {
                        return refuse(
                            "background dependency must match this owner and job generation",
                        );
                    }
                }
                let proof = evidence.unwrap_or_else(|| json!({}));
                goal.fields.insert(
                    "checkpoint".to_string(),
                    json!({ "at": now, "progress": progress, "next_work": next_work, "evidence": proof }),
                );
                let now_state = goal.state().to_string();
                let wake = &mut goal.continuation;
                // What the goal still waits for is never dropped as a side effect.
                let pending = truthy(wake.get("dependency_key"))
                    && (now_state == "waiting"
                        || (now_state == "blocked"
                            && wake.contains_key("paused_dependency_due_at")));
                let awaited_key = plain(wake.get("dependency_key"));
                let awaited_job = plain(wake.get("job_handle"));
                let awaited = json!({ "key": awaited_key, "job_handle": awaited_job });
                let replaces = kind == "dependency"
                    || wake_in.get("replace_dependency") == Some(&Value::Bool(true));
                let next = generation(wake) + 1;
                let mut replaced: Option<Value> = None;
                if paused {
                    // The pause has the continuation; the resume decides the next wake.
                } else if pending && given.is_none() {
                    set(
                        wake,
                        json!({ "generation": next, "request_id": "", "lease_until": null, "attempts": 0 }),
                    );
                    let mut kept = awaited;
                    kept["due_at"] = wake.get("due_at").cloned().unwrap_or(Value::Null);
                    data["dependency_kept"] = kept;
                } else if pending && kind == "timer" && !replaces {
                    let named = if awaited_job.is_empty() {
                        awaited_key
                    } else {
                        format!("{awaited_key} (job {awaited_job})")
                    };
                    return Err(Refused(format!(
                        "Nothing was saved: goal is waiting on dependency {named}, and a timer \
                         would replace that wake. Send the checkpoint again: omit continuation \
                         to keep waiting for it; to be woken earlier, send the dependency \
                         continuation again with an earlier due_at; to stop waiting for it \
                         (also when it has already ended), add \"replace_dependency\": true"
                    )));
                } else if pending && kind == "blocked" {
                    // Held as a pause holds it: the resume waits for it again.
                    if !wake.contains_key("paused_dependency_due_at") {
                        let due = wake.get("due_at").cloned().unwrap_or(Value::Null);
                        wake.insert("paused_dependency_due_at".to_string(), due);
                    }
                    set(
                        wake,
                        json!({
                            "generation": next, "state": "blocked", "reason": wake_reason,
                            "due_at": null, "request_id": "", "lease_until": null, "attempts": 0,
                        }),
                    );
                } else {
                    if pending && wake_key != awaited_key {
                        let by = if kind == "dependency" {
                            format!("dependency {wake_key}")
                        } else {
                            kind.to_string()
                        };
                        let mut detail = awaited;
                        detail["by"] = json!(by);
                        detail["reason"] = json!(format!(
                            "Checkpoint replaced the pending dependency on {awaited_key}"
                        ));
                        replaced = Some(detail);
                    }
                    wake.remove("paused_dependency_due_at");
                    let next_state = match kind {
                        "dependency" => "waiting",
                        "blocked" => "blocked",
                        _ => "ready",
                    };
                    let reason = if wake_reason.is_empty() {
                        "Scheduled continuation"
                    } else {
                        wake_reason.as_str()
                    };
                    let due_at = if kind == "blocked" {
                        Value::Null
                    } else {
                        json!(now.max(due))
                    };
                    set(
                        wake,
                        json!({
                            "generation": next, "state": next_state, "reason": reason,
                            "due_at": due_at, "job_handle": job_handle,
                            "dependency_key": wake_key, "dependency_result": null,
                            "request_id": "", "lease_until": null, "attempts": 0,
                        }),
                    );
                }
                if let Some(detail) = replaced {
                    remember(
                        &mut plan,
                        &mut goal,
                        "dependency_replaced",
                        revision + 1,
                        detail,
                        now,
                    );
                }
            }
            "dependency" => {
                let now_state = goal.state().to_string();
                let wake = &mut goal.continuation;
                // A result that comes while the goal is paused or blocked is kept for the
                // resume.
                let held = matches!(now_state.as_str(), "paused" | "blocked")
                    && wake.contains_key("paused_dependency_due_at")
                    && !truthy(wake.get("dependency_result"));
                let awaited = wake.get("dependency_key").unwrap_or(&Value::Null);
                if (now_state != "waiting" && !held)
                    || data.get("key").unwrap_or(&Value::Null) != awaited
                {
                    return refuse("dependency is stale or does not belong to this goal");
                }
                let outcome = data.get("outcome").and_then(Value::as_str).unwrap_or("");
                if !matches!(outcome, "succeeded" | "failed") || !truthy(data.get("evidence")) {
                    return refuse("external result requires outcome and evidence");
                }
                if held {
                    wake.insert("dependency_result".to_string(), data.clone());
                } else {
                    set(
                        wake,
                        json!({
                            "state": "ready", "due_at": now,
                            "reason": format!("External work {outcome}"),
                            "dependency_result": data.clone(), "request_id": "",
                        }),
                    );
                }
            }
            "replan" => {
                if reason.is_empty() {
                    return refuse("replanning requires a discovery or reason");
                }
                let proposed = data.get("steps").and_then(Value::as_array);
                let Some(proposed) = proposed.filter(|steps| steps.len() <= MAX_PLAN_ITEMS) else {
                    return refuse("replan requires a list of at most 500 steps");
                };
                let old: Vec<String> = plan.items.iter().map(|i| i.item_id.clone()).collect();
                let before: Vec<Value> = plan.items.iter().map(Item::row).collect();
                let detail = json!({ "items": before });
                remember(
                    &mut plan,
                    &mut goal,
                    "prior_steps",
                    revision + 1,
                    detail,
                    now,
                );
                let mut keys: Vec<String> = Vec::new();
                let empty = Map::new();
                for (position, raw) in proposed.iter().enumerate() {
                    let raw = raw.as_object().unwrap_or(&empty);
                    let key = item_key(plan_id, &plain(raw.get("id")), world.token_hex);
                    if keys.contains(&key) {
                        return refuse("duplicate step id");
                    }
                    keys.push(key.clone());
                    let Some(existing) = plan.items.iter_mut().find(|item| item.item_id == key)
                    else {
                        plan.items
                            .push(new_item(plan_id, key, None, position, raw, "pending", now)?);
                        continue;
                    };
                    let title = clip(&stripped(raw.get("title")), 500);
                    if existing.status == "completed" && title != existing.title {
                        return refuse(
                            "completed step meaning is immutable; use a new step id for \
                             different work",
                        );
                    }
                    if title.is_empty() {
                        return refuse("step title required");
                    }
                    existing.title = title;
                    existing.position = position as i64;
                    existing.parent_id = None;
                    if existing.status == "removed" {
                        // A retired step that is proposed again is back in the plan.
                        existing.status = "pending".to_string();
                        existing.detail = clip(&plain(raw.get("detail")), 2_000);
                        existing.started_at = None;
                        existing.completed_at = None;
                    }
                }
                for item in &mut plan.items {
                    if old.contains(&item.item_id)
                        && !keys.contains(&item.item_id)
                        && !matches!(item.status.as_str(), "completed" | "removed")
                    {
                        if let Some(started) = item.started_at.take() {
                            item.active_ms += (now - started).max(0);
                        }
                        item.status = "removed".to_string();
                        item.detail.clone_from(&reason);
                        item.completed_at = Some(now);
                    }
                }
                let now_state = goal.state().to_string();
                let wake = &mut goal.continuation;
                let next = generation(wake) + 1;
                set(
                    wake,
                    json!({ "generation": next, "request_id": "", "lease_until": null }),
                );
                if !matches!(now_state.as_str(), "blocked" | "waiting") {
                    set(
                        wake,
                        json!({
                            "state": "ready", "due_at": now + 120_000,
                            "reason": "Plan revised; reassess current results",
                        }),
                    );
                }
            }
            // A criterion that will not be met as it was written can be set aside, with a
            // reason, so that the goal can end honestly instead of being cancelled. The
            // waiver is shown, never hidden. Only the user sets one: an agent that could
            // waive its own criteria could complete any goal without evidence.
            "waive" | "unwaive" => {
                if !by_user {
                    return refuse("only the user can waive or restore a criterion");
                }
                let wanted = plain(data.get("criterion_id"));
                let criterion = goal
                    .fields
                    .get_mut("criteria")
                    .and_then(Value::as_array_mut)
                    .and_then(|criteria| {
                        criteria
                            .iter_mut()
                            .find(|criterion| criterion["id"].as_str() == Some(wanted.as_str()))
                    })
                    .and_then(Value::as_object_mut);
                let Some(criterion) = criterion else {
                    return refuse("unknown criterion");
                };
                if action == "waive" {
                    if reason.is_empty() {
                        return refuse("waiving a criterion requires a reason");
                    }
                    criterion.insert(
                        "waived".to_string(),
                        json!({ "at": now, "reason": clip(&reason, 2000), "by": "user" }),
                    );
                } else {
                    if !truthy(criterion.get("waived")) {
                        return refuse("criterion is not waived");
                    }
                    criterion.shift_remove("waived");
                }
            }
            "add_step" => {
                if reason.is_empty() {
                    return refuse("plan adaptation requires a reason");
                }
                let given = match plain(data.get("id")) {
                    given if !given.is_empty() => given,
                    _ => (world.token_hex)(4),
                };
                let key = item_key(plan_id, &given, world.token_hex);
                let position = plan.items.len();
                if position >= MAX_PLAN_ITEMS {
                    return refuse("too many steps");
                }
                let empty = Map::new();
                let raw = data.as_object().unwrap_or(&empty);
                plan.items
                    .push(new_item(plan_id, key, None, position, raw, "pending", now)?);
            }
            _ => {
                return Err(Refused(format!(
                    "unknown goal action {}: use one of {} \
                 (and `clarp-goal complete PLAN REVISION` to finish a goal)",
                    crate::python::text(action),
                    GOAL_ACTIONS.join(", ")
                )));
            }
        }
        if plan.recovery_enabled == 0 {
            let now_state = goal.state().to_string();
            let wake = &mut goal.continuation;
            wake.insert("due_at".to_string(), Value::Null);
            if matches!(
                now_state.as_str(),
                "ready" | "dispatching" | "admitted" | "queued" | "retry"
            ) {
                set(
                    wake,
                    json!({
                        "state": "not_enrolled",
                        "reason": "Automatic continuation is not enrolled",
                        "observed_state": "not_enrolled",
                        "observed_reason": "Automatic continuation is not enrolled",
                    }),
                );
            }
        }
        // What a document says is in the document, not in the history a second time.
        if let Some(fields) = data.as_object_mut() {
            fields.remove("content");
            let named = fields.remove("documents").filter(is_true);
            if let Some(Value::Array(changes)) = named {
                let names: Vec<Value> = changes.iter().map(|d| d["name"].clone()).collect();
                fields.insert("documents".to_string(), json!(names));
            }
        }
        // A checkpoint's texts are the goal's once, in `checkpoint`; its entry keeps excerpts.
        // The size and digest beside them are the Host's to write: what a request says of them
        // is dropped, so a text is never kept whole under a digest that is not its own.
        if let Some(fields) = data.as_object_mut() {
            for name in ["progress", "next_work"] {
                fields.remove(&format!("{name}_bytes"));
                fields.remove(&format!("{name}_sha256"));
            }
        }
        excerpted(&mut data);
        remember(&mut plan, &mut goal, action, revision + 1, data, now);
        plan.goal = Some(goal);
        plan.revision += 1;
        plan.updated_at = now;
        Ok(Change { plan, documents })
    }
}
