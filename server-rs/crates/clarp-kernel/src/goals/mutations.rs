//! Plan creation, step updates, keeper updates, carry-over, and completion.

use super::*;

impl GoalBook {
    /// Makes a plan, with a goal when one is given.
    pub fn create(
        &self,
        owner: Owner<'_>,
        alias: &str,
        title: &str,
        items: &Value,
        goal: Option<&Value>,
        world: &mut World<'_>,
    ) -> Result<Change, Refused> {
        let title = title.trim();
        if title.is_empty() {
            return refuse("plan title required");
        }
        let raw_items: Vec<&Map<String, Value>> = match items.as_array() {
            Some(list) if list.iter().all(Value::is_object) => {
                list.iter().filter_map(Value::as_object).collect()
            }
            _ => return refuse("plan items must be objects in a list"),
        };
        let now = world.now_ms;
        let stable = match alias.trim() {
            "" => "work".to_string(),
            alias => bounded_key(alias),
        };
        let agent_id = owner.agent_id;
        let plan_id = format!("{agent_id}:{stable}:{}", (world.token_hex)(4));
        let mut made: Vec<Item> = Vec::new();
        let too_many = || Refused(format!("task plan exceeds {MAX_PLAN_ITEMS} items"));
        for (position, raw) in raw_items.iter().enumerate() {
            if made.len() + 1 > MAX_PLAN_ITEMS {
                return Err(too_many());
            }
            let given = match plain(raw.get("id")) {
                given if !given.is_empty() => given,
                _ => format!("task-{}", (world.token_hex)(6)),
            };
            let item_id = item_key(&plan_id, &given, world.token_hex);
            made.push(new_item(
                &plan_id,
                item_id.clone(),
                None,
                position,
                raw,
                starting_status(raw)?,
                now,
            )?);
            let subtasks = raw.get("subtasks").filter(|given| is_true(given));
            let Some(subtasks) = subtasks else { continue };
            let Some(subtasks) = subtasks.as_array() else {
                return refuse("subtasks must be objects with at most two plan levels");
            };
            for (child_position, child) in subtasks.iter().enumerate() {
                let Some(child) = child.as_object().filter(|c| !truthy(c.get("subtasks"))) else {
                    return refuse("subtasks must be objects with at most two plan levels");
                };
                if made.len() + 1 > MAX_PLAN_ITEMS {
                    return Err(too_many());
                }
                let given = match plain(child.get("id")) {
                    given if !given.is_empty() => given,
                    _ => format!("subtask-{}", (world.token_hex)(6)),
                };
                let child_id = item_key(&plan_id, &given, world.token_hex);
                let parent = Some(item_id.clone());
                made.push(new_item(
                    &plan_id,
                    child_id,
                    parent,
                    child_position,
                    child,
                    starting_status(child)?,
                    now,
                )?);
            }
        }
        let (goal, enrolled) = match goal {
            Some(raw) => {
                let (goal, enrolled) = new_goal(agent_id, title, raw, world.native_session, now)?;
                (Some(goal), enrolled)
            }
            None => (None, false),
        };
        let has_goal = goal.is_some();
        Ok(Change {
            plan: Plan {
                plan_id,
                agent_id: agent_id.to_string(),
                session: owner.session.to_string(),
                title: clip(title, 240),
                status: "active".to_string(),
                created_at: now,
                updated_at: now,
                completed_at: None,
                revision: 0,
                recovery_enabled: i64::from(enrolled),
                goal,
                history: Vec::new(),
                subgoals: Default::default(),
                items: made,
                event_count: i64::from(has_goal),
                last_event_at: has_goal.then_some(now),
                order: 0,
                dehydrated: false,
            },
            documents: Vec::new(),
        })
    }

    /// Moves a step: taken up, done, set aside. `item_id` is the step's whole id.
    pub fn step(
        &self,
        item_id: &str,
        revision: Option<i64>,
        status: &str,
        detail: Option<&str>,
        now: i64,
    ) -> Result<Change, Refused> {
        if !ITEM_STATUSES.contains(&status) {
            return refuse("invalid task status");
        }
        if matches!(status, "skipped" | "deferred" | "removed")
            && detail.unwrap_or("").trim().is_empty()
        {
            return refuse("omitted work requires a reason");
        }
        let has = |plan: &&Plan| plan.items.iter().any(|item| item.item_id == item_id);
        let Some(plan) = self.plans().find(has) else {
            return refuse("task item not found");
        };
        let active = plan.status == "active";
        if !active && !(plan.status == "paused" && plan.goal.is_some()) {
            return refuse("task plan is no longer active");
        }
        check_revision(plan, revision, || {
            let step = step_name(&plan.plan_id, item_id);
            format!("step {} {} {step} {status}", plan.plan_id, plan.revision)
        })?;
        let mut plan = plan.clone();
        let before = plan
            .items
            .iter()
            .find(|item| item.item_id == item_id)
            .map(|item| item.status.clone())
            .unwrap_or_default();
        let reason = detail.unwrap_or("");
        note(
            &mut plan,
            "step",
            json!({ "item_id": item_id, "from": before, "status": status, "reason": reason }),
            now,
        );
        if let Some(item) = plan.items.iter_mut().find(|item| item.item_id == item_id) {
            if item.status == "in_progress"
                && let Some(started) = item.started_at
            {
                item.active_ms += (now - started).max(0);
            }
            // A paused goal's work is not running: its clock stays stopped.
            item.started_at = (status == "in_progress" && active).then_some(now);
            item.completed_at = TERMINAL_ITEM_STATUSES.contains(&status).then_some(now);
            item.status = status.to_string();
            if let Some(detail) = detail {
                item.detail = clip(detail, 2_000);
            }
        }
        plan.updated_at = now;
        plan.revision += 1;
        // A plan that is only a list of steps is done when its steps are.
        if plan.goal.is_none()
            && active
            && !plan.items.is_empty()
            && plan.items.iter().all(|item| item.status == "completed")
        {
            plan.status = "completed".to_string();
            plan.completed_at = Some(now);
        }
        Ok(Change {
            plan,
            documents: Vec::new(),
        })
    }

    /// What the Goal keeper writes beside the owner's own record: the statuses of steps, and
    /// its own checkpoint (`updater` in the goal). Never the goal's state, what it waits for,
    /// its criteria or their evidence, and never the owner's checkpoint. The plan's revision
    /// stays what it was, so that the owner's next command is not refused because of the
    /// keeper; the keeper's write is refused instead where the owner changed the plan since
    /// the keeper read it. A step the owner closed stays closed. Answers the plan as it now
    /// stands and the steps that changed, each with what it was. The rule is the Python
    /// Host's (`task_plans.updater_apply`), held by the goal tool's vectors.
    pub fn updater(
        &self,
        plan_id: &str,
        update: &Update<'_>,
        now: i64,
    ) -> Result<(Change, Vec<Value>), NotUpdated> {
        let progress = clip(crate::python::strip(update.progress), 2_000);
        let next_work = clip(crate::python::strip(update.next_work), 1_000);
        if progress.is_empty() {
            return Err(NotUpdated::Invalid("updater checkpoint requires progress"));
        }
        let open = |plan: &&Plan| matches!(plan.status.as_str(), "active" | "paused");
        let Some(plan) = self.plan(plan_id).filter(open) else {
            return Err(NotUpdated::Closed);
        };
        if plan.revision != update.seen_revision {
            return Err(NotUpdated::OwnerAhead);
        }
        let mut plan = plan.clone();
        let Some(mut goal) = plan.goal.take() else {
            return Err(NotUpdated::Invalid("not a durable goal"));
        };
        let running = plan.status == "active";
        let mut changed = Vec::new();
        for (item_id, status, said) in update.steps {
            let known = KEEPER_STEP_STATUSES.contains(&status.as_str());
            let Some(item) = plan.items.iter_mut().find(|item| item.item_id == *item_id) else {
                continue;
            };
            if !known || KEPT_CLOSED.contains(&item.status.as_str()) || item.status == *status {
                continue;
            }
            if item.status == "in_progress"
                && let Some(started) = item.started_at
            {
                item.active_ms += (now - started).max(0);
            }
            changed.push(json!({
                "item_id": item_id, "from": item.status, "status": status, "note": clip(said, 500),
            }));
            // A paused goal's work is not running: its clock stays stopped.
            item.started_at = (status == "in_progress" && running).then_some(now);
            item.completed_at = (status == "completed").then_some(now);
            item.status.clone_from(status);
        }
        let sources: Vec<&String> = update.source_refs.iter().take(40).collect();
        let ids: Vec<&Value> = changed.iter().map(|step| &step["item_id"]).collect();
        let through = if update.through_ms == 0 {
            now
        } else {
            update.through_ms
        };
        goal.fields.insert(
            "updater".to_string(),
            json!({
                "at": now, "progress": progress, "next_work": next_work, "model": update.model,
                "source_refs": sources, "changed_steps": ids, "through_ms": through,
                "through_event": update.through_event, "by": "goal-keeper",
                "janitor_agent_id": update.janitor_agent_id,
            }),
        );
        let detail = json!({
            "reason": format!("Goal keeper: {}", clip(&progress, 200)), "by": "goal-keeper",
            "model": update.model, "steps": changed, "source_refs": sources,
        });
        let revision = plan.revision;
        remember(&mut plan, &mut goal, "updater", revision, detail, now);
        plan.goal = Some(goal);
        plan.updated_at = now;
        Ok((
            Change {
                plan,
                documents: Vec::new(),
            },
            changed,
        ))
    }

    /// The Host continued the owner's conversation with its tool in a new one: the tool let
    /// go of the old, and the new one opens with the Host's own record of it. A goal is
    /// bound to its owner's conversation and stops when that changes, since a silent change
    /// means the agent lost what it knew; here the Host carried the conversation over, so
    /// every goal that is bound to the old one and is not over follows it, one revision on,
    /// and a wake that is out for the plan as it stood is the plan's still. Answers the
    /// plans that moved, each as it now stands, in the order they were made. The rule is
    /// the Python Host's (`task_plans.carry_native_session`), held by the goal tool's
    /// vectors.
    pub fn carried(&self, from: &str, to: &str, reason: &str, now: i64) -> Vec<Change> {
        if from.is_empty() || to.is_empty() {
            return Vec::new();
        }
        let mut open: Vec<&Plan> = self.plans().collect();
        open.sort_by_key(|plan| plan.order);
        let mut moved = Vec::new();
        for plan in open {
            let over = matches!(
                plan.status.as_str(),
                "completed" | "cancelled" | "superseded"
            );
            let bound = |goal: &&Goal| goal.fields.get("native_session_id") == Some(&json!(from));
            let Some(goal) = plan.goal.as_ref().filter(|_| !over).filter(bound) else {
                continue;
            };
            let (mut plan, mut goal) = (plan.clone(), goal.clone());
            goal.fields
                .insert("native_session_id".to_string(), json!(to));
            let next = plan.revision + 1;
            let waited_for = goal.continuation.get("plan_revision");
            if waited_for.and_then(Value::as_i64) == Some(plan.revision) {
                goal.continuation
                    .insert("plan_revision".to_string(), json!(next));
            }
            let detail = json!({
                "reason": reason, "from_native_session_id": from, "native_session_id": to,
            });
            remember(&mut plan, &mut goal, "rebind", next, detail, now);
            plan.revision = next;
            plan.updated_at = now;
            plan.goal = Some(goal);
            moved.push(Change {
                plan,
                documents: Vec::new(),
            });
        }
        moved
    }

    /// Ends a plan: completed, blocked or cancelled.
    pub fn finish(
        &self,
        plan_id: &str,
        status: &str,
        reason: &str,
        revision: Option<i64>,
        now: i64,
    ) -> Result<Change, Refused> {
        if !matches!(status, "completed" | "blocked" | "cancelled") {
            return refuse("invalid plan status");
        }
        let Some(plan) = self.plan(plan_id).filter(|plan| plan.status == "active") else {
            return refuse("task plan is no longer active");
        };
        check_revision(plan, revision, || {
            let Plan {
                plan_id, revision, ..
            } = plan;
            match status {
                "blocked" => format!("block {plan_id} {revision} '{{\"reason\":\"...\"}}'"),
                "cancelled" => format!("cancel {plan_id} {revision} '{{\"reason\":\"...\"}}'"),
                _ => format!("complete {plan_id} {revision}"),
            }
        })?;
        if status == "completed" {
            require_completion(plan)?;
        }
        let mut plan = plan.clone();
        note(&mut plan, status, json!({ "reason": reason }), now);
        close_running(&mut plan, status, now);
        plan.status = status.to_string();
        plan.updated_at = now;
        plan.completed_at = Some(now);
        plan.revision += 1;
        Ok(Change {
            plan,
            documents: Vec::new(),
        })
    }

    /// The versions a list of document changes makes, each on top of the newest there is.
    pub(super) fn written(
        &self,
        plan_id: &str,
        documents: &Value,
        now: i64,
    ) -> Result<Vec<Document>, Refused> {
        let Some(list) = documents.as_array().filter(|list| list.len() <= 32) else {
            return refuse("checkpoint supports at most 32 document changes");
        };
        let mut made: Vec<Document> = Vec::new();
        for document in list {
            let name = stripped(document.get("name"));
            if name.is_empty()
                || name.chars().count() > 160
                || made.iter().any(|known| known.name == name)
            {
                return refuse("unique document name required, at most 160 characters");
            }
            let format = document.get("format").and_then(Value::as_str).unwrap_or("");
            let content = document.get("content").cloned().unwrap_or(Value::Null);
            let reason = stripped(document.get("reason"));
            if !matches!(format, "markdown" | "json")
                || (format == "markdown" && !content.is_string())
                || reason.is_empty()
            {
                return refuse(
                    "document requires markdown/json format, valid content and change reason",
                );
            }
            if content.to_string().len() > 65_536 {
                return refuse(
                    "document exceeds 64 KiB; reference a managed evidence file instead",
                );
            }
            let current = self
                .documents
                .iter()
                .filter(|d| d.plan_id == plan_id && d.name == name)
                .map(|d| d.revision)
                .max()
                .unwrap_or(0);
            if document.get("document_revision").and_then(Value::as_i64) != Some(current) {
                return refuse("document changed; reload its current revision");
            }
            made.push(Document {
                plan_id: plan_id.to_string(),
                name,
                revision: current + 1,
                format: format.to_string(),
                content,
                reason,
                updated_at: now,
            });
        }
        Ok(made)
    }
}
