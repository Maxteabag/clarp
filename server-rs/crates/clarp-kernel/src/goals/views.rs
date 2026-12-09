//! Read-only goal and plan projections and document reads.

use super::*;

impl GoalBook {
    /// The newest version of each of a plan's documents, without their content.
    pub(super) fn document_index(&self, plan_id: &str, added: &[Document]) -> Vec<Value> {
        let mut newest: BTreeMap<&str, &Document> = BTreeMap::new();
        let known = self
            .documents
            .iter()
            .map(Arc::as_ref)
            .filter(|d| d.plan_id == plan_id);
        for document in known.chain(added) {
            newest.insert(&document.name, document);
        }
        newest
            .values()
            .map(|d| {
                json!({ "name": d.name, "revision": d.revision, "format": d.format,
                        "reason": d.reason, "updated_at": d.updated_at })
            })
            .collect()
    }

    /// A plan as it is read: with its steps as a tree, what they add up to, and the moment.
    pub(super) fn view(&self, plan: &Plan, added: &[Document], now: i64) -> Value {
        let paused = plan.status == "paused";
        let shown = |item: &Item| {
            let mut row = item.row();
            let running = item.status == "in_progress";
            let since = item.started_at.filter(|_| running);
            let elapsed = item.active_ms + since.map_or(0, |started| (now - started).max(0));
            row["subtasks"] = json!([]);
            row["elapsed_ms"] = json!(elapsed);
            row["paused"] = json!(paused && running);
            row
        };
        let mut roots: Vec<&Item> = plan
            .items
            .iter()
            .filter(|i| i.parent_id.is_none())
            .collect();
        roots.sort_by_key(|item| item.position);
        let items: Vec<Value> = roots
            .iter()
            .map(|root| {
                let mut children: Vec<&Item> = plan
                    .items
                    .iter()
                    .filter(|item| item.parent_id.as_deref() == Some(&root.item_id))
                    .collect();
                children.sort_by_key(|item| item.position);
                let mut row = shown(root);
                row["subtasks"] = children.into_iter().map(&shown).collect();
                row
            })
            .collect();
        let counts: Map<String, Value> = ITEM_STATUSES
            .iter()
            .map(|status| {
                let n = plan.items.iter().filter(|i| i.status == *status).count();
                ((*status).to_string(), json!(n))
            })
            .collect();
        let done = plan
            .items
            .iter()
            .filter(|i| i.status == "completed")
            .count();
        let mut data = json!({
            "revision": plan.revision,
            "recovery_enabled": plan.recovery_enabled,
            "plan_id": plan.plan_id,
            "agent_id": plan.agent_id,
            "session": plan.session,
            "title": plan.title,
            "status": plan.status,
            "created_at": plan.created_at,
            "updated_at": plan.updated_at,
            "completed_at": plan.completed_at,
            "goal": null,
            "history": plan.history,
            "legacy": plan.goal.is_none(),
            "completion_verified": plan.goal.is_some() && plan.status == "completed",
            "counts": counts,
            "items": items,
            "completed_count": done,
            "total_count": plan.items.len(),
            "server_now": now,
        });
        if let Some(goal) = &plan.goal {
            let mut whole = goal.document();
            whole["documents"] = json!(self.document_index(&plan.plan_id, added));
            data["goal"] = whole;
            data["subgoals"] = json!(*plan.subgoals);
            data["ledger"] = json!({
                "event_count": plan.event_count, "last_event_at": plan.last_event_at,
                "delegation": null, "accounting": self.accounting_for(&plan.plan_id),
            });
            data["updater"] = json!({
                "enabled": false, "janitor_agent_id": null, "last_run_at": null,
                "last_error": null, "goal_error": null, "retry_at": null, "last_receipt": null,
            });
        }
        data
    }

    /// A plan as it is read, or nothing when there is no such plan.
    pub fn get(&self, plan_id: &str, now: i64) -> Option<Value> {
        self.plan(plan_id).map(|plan| self.view(plan, &[], now))
    }

    /// The plan a change leaves, as it is read.
    pub fn shown(&self, change: &Change, now: i64) -> Value {
        self.view(&change.plan, &change.documents, now)
    }

    /// The plans, the last changed first.
    pub(super) fn newest_first(&self) -> Vec<&Plan> {
        let mut plans: Vec<&Plan> = self.plans().collect();
        plans.sort_by_key(|plan| std::cmp::Reverse((plan.updated_at, plan.order)));
        plans
    }

    /// The agent's plans as they are read, the last changed first: at most a hundred.
    pub fn list(&self, now: i64) -> Value {
        self.newest_first()
            .iter()
            .take(100)
            .map(|plan| self.view(plan, &[], now))
            .collect()
    }

    /// The plan that is being worked: the last changed active one, or nothing.
    pub fn show(&self, now: i64) -> Value {
        self.newest_first()
            .iter()
            .find(|plan| plan.status == "active")
            .map_or_else(|| json!({}), |plan| self.view(plan, &[], now))
    }

    /// The plan shown in an app, including the paused plan when nothing is active.
    pub fn show_for_client(&self, now: i64) -> Value {
        let plans = self.newest_first();
        plans
            .iter()
            .find(|plan| plan.status == "active")
            .or_else(|| plans.iter().find(|plan| plan.status == "paused"))
            .map_or_else(|| json!({}), |plan| self.view(plan, &[], now))
    }

    /// One version of a document, with its content: the newest, or the one asked for.
    pub fn read(&self, plan_id: &str, name: &str, revision: Option<i64>) -> Result<Value, Refused> {
        let versions: Vec<&Document> = self
            .documents
            .iter()
            .map(Arc::as_ref)
            .filter(|d| d.plan_id == plan_id && d.name == name)
            .collect();
        let found = versions
            .iter()
            .rev()
            .find(|d| revision.is_none_or(|revision| d.revision == revision));
        let Some(document) = found else {
            return refuse("goal document not found");
        };
        let shown = if document.format == "markdown" {
            text(&document.content)
        } else {
            serde_json::to_string_pretty(&document.content).unwrap_or_default()
        };
        let history: Vec<Value> = versions
            .iter()
            .rev()
            .map(|d| json!({ "revision": d.revision, "reason": d.reason, "updated_at": d.updated_at }))
            .collect();
        Ok(json!({
            "plan_id": document.plan_id, "name": document.name, "revision": document.revision,
            "format": document.format, "reason": document.reason, "updated_at": document.updated_at,
            "content": document.content, "text": shown, "history": history,
        }))
    }
}
