//! GoalBook snapshots, dormant slimming, record serialization, and log application.

use super::*;

impl GoalBook {
    pub fn new() -> Self {
        Self::default()
    }

    /// Releases unused document vector capacity after log replay.
    pub fn shrink_to_fit(&mut self) {
        self.documents.shrink_to_fit();
    }

    /// Captures a serializable snapshot of this book's current state.
    pub fn to_snapshot(&self) -> GoalBookSnapshot {
        GoalBookSnapshot {
            accounting: self
                .accounting
                .iter()
                .map(|(k, v)| (k.clone(), v.iter().cloned().collect()))
                .collect(),
            plans: self
                .plans
                .iter()
                .map(|(k, p)| {
                    (
                        k.clone(),
                        PlanSnapshot {
                            plan_id: p.plan_id.clone(),
                            agent_id: p.agent_id.clone(),
                            session: p.session.clone(),
                            title: p.title.clone(),
                            status: p.status.clone(),
                            created_at: p.created_at,
                            updated_at: p.updated_at,
                            completed_at: p.completed_at,
                            revision: p.revision,
                            recovery_enabled: p.recovery_enabled,
                            goal: p.goal.clone(),
                            subgoals: (*p.subgoals).clone(),
                            history: p.history.clone(),
                            items: p.items.clone(),
                            event_count: p.event_count,
                            last_event_at: p.last_event_at,
                            order: p.order,
                            dehydrated: p.dehydrated,
                        },
                    )
                })
                .collect(),
            documents: self.documents.iter().map(|d| (**d).clone()).collect(),
            made: self.made,
            documents_dehydrated: self.documents_dehydrated,
        }
    }

    /// Reconstructs a `GoalBook` from a previously persisted [`GoalBookSnapshot`].
    pub fn from_snapshot(snapshot: GoalBookSnapshot) -> Self {
        let mut book = Self {
            accounting: snapshot
                .accounting
                .into_iter()
                .map(|(k, v)| (k, Arc::new(std::collections::VecDeque::from(v))))
                .collect(),
            plans: snapshot
                .plans
                .into_iter()
                .map(|(k, p)| {
                    (
                        k,
                        Arc::new(Plan {
                            plan_id: p.plan_id,
                            agent_id: p.agent_id,
                            session: p.session,
                            title: p.title,
                            status: p.status,
                            created_at: p.created_at,
                            updated_at: p.updated_at,
                            completed_at: p.completed_at,
                            revision: p.revision,
                            recovery_enabled: p.recovery_enabled,
                            goal: p.goal,
                            subgoals: Arc::new(p.subgoals),
                            history: p.history,
                            items: p.items,
                            event_count: p.event_count,
                            last_event_at: p.last_event_at,
                            order: p.order,
                            dehydrated: p.dehydrated,
                        }),
                    )
                })
                .collect(),
            documents: snapshot.documents.into_iter().map(Arc::new).collect(),
            made: snapshot.made,
            documents_dehydrated: snapshot.documents_dehydrated,
        };
        book.shrink_to_fit();
        book
    }

    pub(super) fn plan_is_bulky_for_dormant(&self, plan: &Plan) -> bool {
        if plan.dehydrated {
            return true;
        }
        let has_docs = self.documents.iter().any(|d| d.plan_id == plan.plan_id);
        let goal_bulky = plan.goal.as_ref().is_some_and(|g| {
            g.history_summary.is_some()
                || g.history.len() > SLIM_PLAN_HISTORY_LIMIT
                || g.fields.get("checkpoint").is_some_and(Value::is_object)
                || g.fields.get("updater").is_some_and(Value::is_object)
                || has_docs
                || g.fields
                    .get("outcome")
                    .and_then(Value::as_str)
                    .is_some_and(|s| s.len() > SLIM_GOAL_BULKY_TEXT_BYTES)
                || g.fields
                    .get("limits")
                    .and_then(Value::as_str)
                    .is_some_and(|s| s.len() > SLIM_GOAL_BULKY_TEXT_BYTES)
                || g.fields
                    .get("criteria")
                    .and_then(Value::as_array)
                    .is_some_and(|criteria| {
                        criteria.iter().any(|c| {
                            c.get("evidence")
                                .and_then(Value::as_str)
                                .is_some_and(|e| !e.is_empty())
                                || c.get("text")
                                    .and_then(Value::as_str)
                                    .is_some_and(|t| t.len() > SLIM_ITEM_DETAIL_MAX_CHARS)
                        })
                    })
        });
        let plan_history_big = plan.history.len() > SLIM_PLAN_HISTORY_LIMIT;
        let has_accounting = self
            .accounting
            .get(&plan.plan_id)
            .is_some_and(|a| !a.is_empty());
        let has_subgoals = !plan.subgoals.is_empty();
        let has_items = !plan.items.is_empty();
        goal_bulky || plan_history_big || has_accounting || has_subgoals || has_items
    }

    /// Produces a slimmed projection suitable for dormant `View.books.goals` and `boot-view.json`.
    ///
    /// Strips bulky document bodies, goal histories (replaced with exact `HistorySummary` digests),
    /// subgoals, accounting, non-active goal checkpoints/updaters/criteria/limits, terminal
    /// continuation payloads, and durable-goal step details while keeping every field required by
    /// hot fleet-wide endpoints (`/artifacts` summary/default, `/intentions`, `keeper`, `heartbeat`,
    /// `request_tool`, `next_due`, `watched`). Full details and documents hydrate lazily from
    /// `log.db` when explicitly requested.
    pub fn to_dormant_slim(&self) -> Self {
        let mut plans = BTreeMap::new();
        let mut accounting = BTreeMap::new();
        let empty_subgoals: Arc<Vec<Value>> = Arc::new(Vec::new());

        for (id, arc_plan) in &self.plans {
            if !self.plan_is_bulky_for_dormant(arc_plan) {
                plans.insert(id.clone(), Arc::clone(arc_plan));
                if let Some(acc) = self.accounting.get(id) {
                    accounting.insert(id.clone(), Arc::clone(acc));
                }
                continue;
            }
            if arc_plan.dehydrated {
                plans.insert(id.clone(), Arc::clone(arc_plan));
                continue;
            }
            let has_goal = arc_plan.goal.is_some();
            let is_active = arc_plan.status == "active";
            let is_live = matches!(arc_plan.status.as_str(), "active" | "paused" | "blocked");

            let mut items: Vec<Item> = arc_plan
                .items
                .iter()
                .map(|item| {
                    let mut slim = item.clone();
                    if has_goal {
                        slim.detail = String::new();
                    } else if let Some(clipped) =
                        clip_with_ellipsis(&slim.detail, SLIM_ITEM_DETAIL_MAX_CHARS)
                    {
                        slim.detail = clipped;
                    }
                    slim
                })
                .collect();
            items.shrink_to_fit();

            let goal = arc_plan.goal.as_ref().map(|g| {
                let fields = if is_active {
                    g.fields.clone()
                } else {
                    let mut slim_fields = Map::new();
                    for (k, v) in &g.fields {
                        match k.as_str() {
                            "checkpoint" | "updater" | "native_session_id" | "owner_agent_id"
                            | "recovery_limit" | "documents" => {}
                            "outcome" => {
                                let slim_v = match v.as_str() {
                                    Some(s) => clip_with_ellipsis(s, SLIM_GOAL_OUTCOME_MAX_CHARS)
                                        .map(Value::String)
                                        .unwrap_or_else(|| v.clone()),
                                    None => v.clone(),
                                };
                                slim_fields.insert(k.clone(), slim_v);
                            }
                            "limits" => {
                                slim_fields.insert(k.clone(), Value::String(String::new()));
                            }
                            "criteria" => {
                                slim_fields.insert(k.clone(), Value::Array(Vec::new()));
                            }
                            _ => {
                                slim_fields.insert(k.clone(), v.clone());
                            }
                        }
                    }
                    slim_fields
                };
                let continuation = if is_live {
                    g.continuation.clone()
                } else {
                    let state = g
                        .continuation
                        .get("state")
                        .and_then(Value::as_str)
                        .unwrap_or("idle")
                        .to_owned();
                    let reason = if matches!(
                        state.as_str(),
                        "blocked" | "attention" | "waiting" | "retry"
                    ) {
                        let raw = g
                            .continuation
                            .get("reason")
                            .and_then(Value::as_str)
                            .unwrap_or("");
                        clip_with_ellipsis(raw, SLIM_GOAL_REASON_MAX_CHARS)
                            .unwrap_or_else(|| raw.to_owned())
                    } else {
                        String::new()
                    };
                    let mut slim_cont = Map::with_capacity(3);
                    slim_cont.insert("state".to_owned(), Value::String(state));
                    slim_cont.insert("reason".to_owned(), Value::String(reason));
                    if let Some(due_at) = g.continuation.get("due_at").filter(|v| !v.is_null()) {
                        slim_cont.insert("due_at".to_owned(), due_at.clone());
                    }
                    slim_cont
                };
                Goal {
                    fields,
                    continuation,
                    history: Vec::new(),
                    history_offset: g.history_offset,
                    history_summary: Some(g.history_summary()),
                }
            });

            plans.insert(
                id.clone(),
                Arc::new(Plan {
                    plan_id: arc_plan.plan_id.clone(),
                    agent_id: arc_plan.agent_id.clone(),
                    session: arc_plan.session.clone(),
                    title: arc_plan.title.clone(),
                    status: arc_plan.status.clone(),
                    created_at: arc_plan.created_at,
                    updated_at: arc_plan.updated_at,
                    completed_at: arc_plan.completed_at,
                    revision: arc_plan.revision,
                    recovery_enabled: arc_plan.recovery_enabled,
                    goal,
                    subgoals: Arc::clone(&empty_subgoals),
                    history: Vec::new(),
                    items,
                    event_count: arc_plan.event_count,
                    last_event_at: arc_plan.last_event_at,
                    order: arc_plan.order,
                    dehydrated: true,
                }),
            );
        }

        Self {
            accounting,
            plans,
            documents: Vec::new(),
            made: self.made,
            documents_dehydrated: self.documents_dehydrated || !self.documents.is_empty(),
        }
    }

    pub fn is_empty(&self) -> bool {
        self.plans.is_empty()
    }

    pub fn is_dehydrated(&self) -> bool {
        self.documents_dehydrated || self.plans.values().any(|p| p.dehydrated)
    }

    pub fn documents_are_dehydrated(&self) -> bool {
        self.documents_dehydrated
    }

    pub fn plan_needs_hydration(&self, plan_id: &str) -> bool {
        self.plan(plan_id)
            .is_some_and(|p| p.dehydrated || self.documents_dehydrated)
    }

    pub fn has_active_or_paused(&self) -> bool {
        self.plans()
            .any(|p| matches!(p.status.as_str(), "active" | "paused"))
    }

    pub fn active_or_paused_needs_hydration(&self) -> bool {
        let plans = self.newest_first();
        plans
            .iter()
            .find(|p| p.status == "active")
            .or_else(|| plans.iter().find(|p| p.status == "paused"))
            .is_some_and(|p| p.dehydrated || self.documents_dehydrated)
    }

    pub fn plan(&self, plan_id: &str) -> Option<&Plan> {
        self.plans.get(plan_id).map(Arc::as_ref)
    }

    pub fn plans(&self) -> impl Iterator<Item = &Plan> {
        self.plans.values().map(Arc::as_ref)
    }

    /// What the log keeps of a change.
    pub fn record(&self, change: &Change, at_ms: i64) -> GoalRecord {
        let new = &change.plan;
        let old = self.plan(&new.plan_id);
        let none = Goal::default();
        let was = old.and_then(|plan| plan.goal.as_ref()).unwrap_or(&none);
        let is = new.goal.as_ref().unwrap_or(&none);
        let set: Map<String, Value> = is
            .fields
            .iter()
            .filter(|(key, value)| was.fields.get(*key) != Some(value))
            .map(|(key, value)| (key.clone(), value.clone()))
            .collect();
        let unset: Vec<String> = was
            .fields
            .keys()
            .filter(|key| !is.fields.contains_key(*key))
            .cloned()
            .collect();
        let old_items = old.map_or(&[][..], |plan| plan.items.as_slice());
        let old_history = old.map_or(&[][..], |plan| plan.history.as_slice());
        GoalRecord {
            accounting: old.is_none().then(Vec::new),
            at_ms,
            plan_id: new.plan_id.clone(),
            agent_id: new.agent_id.clone(),
            session: new.session.clone(),
            title: new.title.clone(),
            status: new.status.clone(),
            created_at: new.created_at,
            updated_at: new.updated_at,
            completed_at: new.completed_at,
            revision: new.revision,
            recovery_enabled: new.recovery_enabled,
            event_count: new.event_count,
            last_event_at: new.last_event_at,
            subgoals: match old {
                Some(p) if std::sync::Arc::ptr_eq(&p.subgoals, &new.subgoals) => vec![],
                Some(p) => {
                    // Subgoal revisions advance on every edit. Do not compare evidence
                    // bodies against every other row in the plan to find the delta.
                    let revisions: BTreeMap<_, _> = p
                        .subgoals
                        .iter()
                        .map(|r| (r["subgoal_id"].as_str(), r["revision"].as_i64()))
                        .collect();
                    new.subgoals
                        .iter()
                        .filter(|r| {
                            revisions.get(&r["subgoal_id"].as_str())
                                != Some(&r["revision"].as_i64())
                        })
                        .cloned()
                        .collect()
                }
                None => (*new.subgoals).clone(),
            },
            goal: new.goal.is_some(),
            set,
            unset,
            continuation: (was.continuation != is.continuation).then(|| is.continuation.clone()),
            history: Grown::between(
                (was.history.as_slice(), was.history_offset),
                (is.history.as_slice(), is.history_offset),
                GOAL_HISTORY_LIMIT,
            ),
            plan_history: Grown::between((old_history, 0), (new.history.as_slice(), 0), usize::MAX),
            items: new
                .items
                .iter()
                .filter(|item| !old_items.contains(item))
                .cloned()
                .collect(),
            documents: change.documents.clone(),
        }
    }

    /// A plan that comes with an agent that moves here, as the Host it was on showed it
    /// (`GET /task-plans`), with the documents of its goal that came with it. Answers the
    /// change that puts it into the agent's books as it stood there: under its id, at its
    /// revision, with its steps, its history and how its work goes on. Nothing of it is
    /// judged anew: it was a plan there, and it is the same plan here.
    pub fn taken_over(
        &self,
        owner: Owner<'_>,
        shown: &Value,
        documents: &[Value],
    ) -> Result<Change, Refused> {
        let text = |name: &str| {
            let said = shown.get(name).and_then(Value::as_str);
            said.unwrap_or("").to_string()
        };
        let whole = |name: &str| shown.get(name).and_then(Value::as_i64);
        let plan_id = text("plan_id");
        if plan_id.is_empty() || text("agent_id") != owner.agent_id {
            return refuse("the plan is not this agent's");
        }
        if self.plans.contains_key(&plan_id) {
            return refuse("the agent has this plan already");
        }
        if text("status").is_empty() {
            return refuse("the plan does not say how it stands");
        }
        let unreadable = |what: &str, error: &serde_json::Error| {
            Refused(format!("{what} of the plan cannot be read: {error}"))
        };
        // The steps as they are kept: one after another, each naming the step it is under.
        let mut items: Vec<Item> = Vec::new();
        let roots = shown.get("items").and_then(Value::as_array);
        for root in roots.into_iter().flatten() {
            let under = root.get("subtasks").and_then(Value::as_array);
            for row in std::iter::once(root).chain(under.into_iter().flatten()) {
                let item = Item::deserialize(row).map_err(|error| unreadable("a step", &error))?;
                items.push(item);
            }
        }
        let goal = shown.get("goal").and_then(Value::as_object).map(|given| {
            let mut fields = given.clone();
            let listed = |value: Option<Value>| match value {
                Some(Value::Array(entries)) => entries,
                _ => Vec::new(),
            };
            let history = listed(fields.remove("history"));
            let continuation = match fields.remove("continuation") {
                Some(Value::Object(continuation)) => continuation,
                _ => Map::new(),
            };
            let history_offset = fields
                .remove("history_offset")
                .and_then(|offset| offset.as_u64());
            // The list of its documents is made from the documents themselves.
            fields.remove("documents");
            Goal {
                fields,
                continuation,
                history,
                history_offset: history_offset.unwrap_or(0),
                history_summary: None,
            }
        });
        let mut came = Vec::new();
        for row in documents {
            let document =
                Document::deserialize(row).map_err(|error| unreadable("a document", &error))?;
            if document.plan_id != plan_id {
                return refuse("a document of another plan came with the plan");
            }
            came.push(document);
        }
        let ledger = |name: &str| shown.get("ledger").and_then(|ledger| ledger.get(name));
        let plan = Plan {
            agent_id: owner.agent_id.to_string(),
            session: owner.session.to_string(),
            title: text("title"),
            status: text("status"),
            created_at: whole("created_at").unwrap_or(0),
            updated_at: whole("updated_at").unwrap_or(0),
            completed_at: whole("completed_at"),
            revision: whole("revision").unwrap_or(1),
            recovery_enabled: whole("recovery_enabled").unwrap_or(0),
            goal,
            subgoals: subgoals::imported(&shown["subgoals"])?,
            history: shown
                .get("history")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default(),
            items,
            event_count: ledger("event_count").and_then(Value::as_i64).unwrap_or(0),
            last_event_at: ledger("last_event_at").and_then(Value::as_i64),
            order: 0,
            plan_id,
            dehydrated: false,
        };
        Ok(Change {
            plan,
            documents: came,
        })
    }

    /// Takes a change that is in the log.
    pub fn apply(&mut self, record: &GoalRecord) {
        self.apply_owned(record.clone());
    }

    /// Takes an owned change from log replay, moving payloads in place without cloning.
    pub fn apply_owned(&mut self, record: GoalRecord) {
        if let Some(rows) = record.accounting.filter(|rows| !rows.is_empty()) {
            let kept = Arc::make_mut(self.accounting.entry(record.plan_id.clone()).or_default());
            kept.extend(rows);
            kept.drain(..kept.len().saturating_sub(500));
        }
        let known = self
            .plans
            .remove(&record.plan_id)
            .map(|plan| Arc::try_unwrap(plan).unwrap_or_else(|arc| (*arc).clone()));
        let order = known.as_ref().map_or(self.made + 1, |plan| plan.order);
        self.made = self.made.max(order);
        let (old_goal, mut history, mut items, mut subgoals) = match known {
            Some(plan) => (plan.goal, plan.history, plan.items, plan.subgoals),
            None => (None, Vec::new(), Vec::new(), Default::default()),
        };
        let goal = record.goal.then(|| {
            let mut goal = old_goal.unwrap_or_default();
            goal.history_summary = None;
            for key in &record.unset {
                goal.fields.remove(key);
            }
            for (key, value) in record.set {
                goal.fields.insert(key, value);
            }
            if let Some(continuation) = record.continuation {
                goal.continuation = continuation;
            }
            record.history.onto_owned(
                &mut goal.history,
                &mut goal.history_offset,
                GOAL_HISTORY_LIMIT,
            );
            goal
        });
        record
            .plan_history
            .onto_owned(&mut history, &mut 0, usize::MAX);
        for item in record.items {
            match items.iter_mut().find(|known| known.item_id == item.item_id) {
                Some(known) => *known = item,
                None => items.push(item),
            }
        }
        if !record.subgoals.is_empty() {
            let rows = Arc::make_mut(&mut subgoals);
            for row in record.subgoals {
                if let Some(prior) = rows
                    .iter_mut()
                    .find(|r| r["subgoal_id"] == row["subgoal_id"])
                {
                    *prior = row;
                } else {
                    rows.push(row);
                }
            }
            subgoals::sort_rows(rows);
        }
        let plan_id = record.plan_id;
        let plan = Plan {
            subgoals,
            plan_id: plan_id.clone(),
            agent_id: record.agent_id,
            session: record.session,
            title: record.title,
            status: record.status,
            created_at: record.created_at,
            updated_at: record.updated_at,
            completed_at: record.completed_at,
            revision: record.revision,
            recovery_enabled: record.recovery_enabled,
            goal,
            history,
            items,
            event_count: record.event_count,
            last_event_at: record.last_event_at,
            order,
            dehydrated: false,
        };
        self.plans.insert(plan_id, Arc::new(plan));
        self.documents
            .extend(record.documents.into_iter().map(Arc::new));
    }
}
