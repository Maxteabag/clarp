//! Reverse log replay and streaming serde deserialization for GoalBook reconstruction.

use super::*;


#[path = "replay_seeds.rs"]
mod seeds;
use seeds::*;

/// Replays `kind::GOAL` records from newest to oldest, skipping superseded checkpoint fields
/// and history entries past [`GOAL_HISTORY_LIMIT`] without allocating intermediate JSON trees.
#[derive(Default)]
pub struct GoalReplay {
    plans: BTreeMap<String, PlanReplay>,
    documents_rev: Vec<Arc<Document>>,
}

impl GoalReplay {
    pub fn new() -> Self {
        Self::default()
    }

    /// Feeds one `kind::GOAL` item JSON body in strictly descending `seq` order.
    /// `hint_plan_id`, when known from the item key (`g-<plan_id>`), lets superseded fields
    /// be skipped in a single zero-allocation streaming pass.
    pub fn feed_newest_first(
        &mut self,
        seq: u64,
        hint_plan_id: Option<&str>,
        json: &[u8],
    ) -> Result<(), serde_json::Error> {
        if let Some(hint) = hint_plan_id
            && let Some(existing) = self.plans.get(hint)
        {
            let mut de = serde_json::Deserializer::from_slice(json);
            let parsed = OlderGoalSeed { plan: existing }.deserialize(&mut de)?;
            de.end()?;
            if parsed.plan_id == hint {
                self.apply_older(seq, hint, parsed);
                return Ok(());
            }
        }
        let record: GoalRecord = serde_json::from_slice(json)?;
        self.apply_record_newest_first(seq, record);
        Ok(())
    }

    fn apply_older(&mut self, seq: u64, plan_id: &str, parsed: OlderGoalParsed) {
        let Some(plan) = self.plans.get_mut(plan_id) else {
            return;
        };
        plan.first_seq = seq;
        if let Some(rows) = parsed.accounting {
            plan.has_accounting = true;
            for row in rows.into_iter().rev() {
                if plan.accounting_rev.len() < 500 {
                    plan.accounting_rev.push(row);
                }
            }
        }
        plan.oldest_import_events =
            (parsed.goal && parsed.event_count > 0).then_some(parsed.event_count);
        if !parsed.goal {
            plan.goal_wiped = true;
        } else if plan.goal_enabled && !plan.goal_wiped {
            for (k, v) in parsed.set {
                if !plan.decided_fields.contains(&k) {
                    plan.decided_fields.insert(k.clone());
                    plan.goal_fields.insert(k, v);
                }
            }
            for k in parsed.unset {
                plan.decided_fields.insert(k);
            }
            if plan.continuation.is_none()
                && let Some(cont) = parsed.continuation
            {
                plan.continuation = Some(cont);
            }
            Self::apply_history(plan, parsed.history);
        }
        if !plan.plan_history_done
            && let Some(ph) = parsed.plan_history
        {
            match ph {
                Grown::By(added) => {
                    if !added.is_empty() {
                        plan.plan_history_chunks_rev.push(added);
                    }
                }
                Grown::To(whole, _) => {
                    if !whole.is_empty() {
                        plan.plan_history_chunks_rev.push(whole);
                    }
                    plan.plan_history_done = true;
                }
            }
        }
        for (idx, item) in parsed.items.into_iter().enumerate().rev() {
            if let Some(slot) = plan.items.get_mut(&item.item_id) {
                slot.0 = (seq, idx);
            } else {
                plan.items.insert(item.item_id.clone(), ((seq, idx), item));
            }
        }
        for row in parsed.subgoals.into_iter().rev() {
            let id = row["subgoal_id"].as_str().unwrap_or_default();
            if !plan.subgoals.contains_key(id) {
                plan.subgoals.insert(id.to_owned(), row);
            }
        }
        for doc in parsed.documents.into_iter().rev() {
            self.documents_rev.push(Arc::new(doc));
        }
    }

    fn apply_record_newest_first(&mut self, seq: u64, record: GoalRecord) {
        if self.plans.contains_key(&record.plan_id) {
            let history = match record.history {
                Grown::By(added) => {
                    if added.is_empty() {
                        ParsedHistory::Skipped
                    } else {
                        ParsedHistory::By {
                            tail: added,
                            dropped: 0,
                        }
                    }
                }
                Grown::To(whole, offset) => ParsedHistory::To {
                    tail: whole,
                    dropped: 0,
                    offset,
                },
            };
            let plan_id = record.plan_id.clone();
            let parsed = OlderGoalParsed {
                plan_id: record.plan_id,
                goal: record.goal,
                event_count: record.event_count,
                accounting: record.accounting,
                subgoals: record.subgoals,
                set: record.set.into_iter().collect(),
                unset: record.unset,
                continuation: record.continuation,
                history,
                plan_history: Some(record.plan_history),
                items: record.items,
                documents: record.documents,
            };
            self.apply_older(seq, &plan_id, parsed);
            return;
        }
        let mut plan = PlanReplay {
            first_seq: seq,
            header: PlanHeader {
                plan_id: record.plan_id.clone(),
                agent_id: record.agent_id,
                session: record.session,
                title: record.title,
                status: record.status,
                created_at: record.created_at,
                updated_at: record.updated_at,
                completed_at: record.completed_at,
                revision: record.revision,
                recovery_enabled: record.recovery_enabled,
                event_count: record.event_count,
                last_event_at: record.last_event_at,
            },
            goal_enabled: record.goal,
            goal_wiped: false,
            decided_fields: HashSet::new(),
            goal_fields: Map::new(),
            continuation: None,
            rev_history: Vec::new(),
            history_dropped: 0,
            history_base_offset: None,
            plan_history_chunks_rev: Vec::new(),
            plan_history_done: false,
            items: HashMap::new(),
            subgoals: HashMap::new(),
            accounting_rev: Vec::new(),
            has_accounting: false,
            oldest_import_events: None,
        };
        if let Some(rows) = record.accounting {
            plan.has_accounting = true;
            for row in rows.into_iter().rev() {
                if plan.accounting_rev.len() < 500 {
                    plan.accounting_rev.push(row);
                }
            }
        }
        plan.oldest_import_events =
            (record.goal && record.event_count > 0).then_some(record.event_count);
        if record.goal {
            for (k, v) in record.set {
                if plan.decided_fields.insert(k.clone()) {
                    plan.goal_fields.insert(k, v);
                }
            }
            for k in record.unset {
                plan.decided_fields.insert(k);
            }
            plan.continuation = record.continuation;
            match record.history {
                Grown::By(added) => {
                    for entry in added.into_iter().rev() {
                        if plan.rev_history.len() < GOAL_HISTORY_LIMIT {
                            plan.rev_history.push(entry);
                        } else {
                            plan.history_dropped += 1;
                        }
                    }
                }
                Grown::To(whole, offset) => {
                    for entry in whole.into_iter().rev() {
                        if plan.rev_history.len() < GOAL_HISTORY_LIMIT {
                            plan.rev_history.push(entry);
                        } else {
                            plan.history_dropped += 1;
                        }
                    }
                    plan.history_base_offset = Some(offset);
                }
            }
        }
        match record.plan_history {
            Grown::By(added) => {
                if !added.is_empty() {
                    plan.plan_history_chunks_rev.push(added);
                }
            }
            Grown::To(whole, _) => {
                if !whole.is_empty() {
                    plan.plan_history_chunks_rev.push(whole);
                }
                plan.plan_history_done = true;
            }
        }
        for (idx, item) in record.items.into_iter().enumerate().rev() {
            if let Some(slot) = plan.items.get_mut(&item.item_id) {
                slot.0 = (seq, idx);
            } else {
                plan.items.insert(item.item_id.clone(), ((seq, idx), item));
            }
        }
        for row in record.subgoals.into_iter().rev() {
            let id = row["subgoal_id"].as_str().unwrap_or_default();
            if !plan.subgoals.contains_key(id) {
                plan.subgoals.insert(id.to_owned(), row);
            }
        }
        for doc in record.documents.into_iter().rev() {
            self.documents_rev.push(Arc::new(doc));
        }
        self.plans.insert(record.plan_id, plan);
    }

    fn apply_history(plan: &mut PlanReplay, parsed: ParsedHistory) {
        if plan.history_base_offset.is_some() {
            return;
        }
        match parsed {
            ParsedHistory::Skipped => {}
            ParsedHistory::ByCount(n) => {
                plan.history_dropped += n;
            }
            ParsedHistory::ToCount(n, offset) => {
                plan.history_dropped += n;
                plan.history_base_offset = Some(offset);
            }
            ParsedHistory::By { tail, dropped } => {
                plan.history_dropped += dropped;
                for entry in tail.into_iter().rev() {
                    if plan.rev_history.len() < GOAL_HISTORY_LIMIT {
                        plan.rev_history.push(entry);
                    } else {
                        plan.history_dropped += 1;
                    }
                }
            }
            ParsedHistory::To {
                tail,
                dropped,
                offset,
            } => {
                plan.history_dropped += dropped;
                for entry in tail.into_iter().rev() {
                    if plan.rev_history.len() < GOAL_HISTORY_LIMIT {
                        plan.rev_history.push(entry);
                    } else {
                        plan.history_dropped += 1;
                    }
                }
                plan.history_base_offset = Some(offset);
            }
        }
    }

    /// Finalizes the replayed [`GoalBook`] and legacy `older_imports` counts.
    pub fn finish(mut self) -> (GoalBook, BTreeMap<String, i64>) {
        let mut ordered: Vec<(u64, PlanReplay)> =
            self.plans.into_values().map(|p| (p.first_seq, p)).collect();
        ordered.sort_unstable_by_key(|(first_seq, _)| *first_seq);

        let mut accounting: BTreeMap<String, Arc<VecDeque<Value>>> = BTreeMap::new();
        let mut plans: BTreeMap<String, Arc<Plan>> = BTreeMap::new();
        let mut older_imports: BTreeMap<String, i64> = BTreeMap::new();
        let mut made = 0u64;

        for (_, mut replay) in ordered {
            made += 1;
            let plan_id = replay.header.plan_id;
            if !replay.has_accounting
                && let Some(count) = replay.oldest_import_events
            {
                older_imports.insert(plan_id.clone(), count);
            }
            if !replay.accounting_rev.is_empty() {
                replay.accounting_rev.reverse();
                let mut rows = VecDeque::from(replay.accounting_rev);
                rows.shrink_to_fit();
                accounting.insert(plan_id.clone(), Arc::new(rows));
            }
            let goal = replay.goal_enabled.then(|| {
                replay.rev_history.reverse();
                replay.rev_history.shrink_to_fit();
                Goal {
                    fields: replay.goal_fields,
                    continuation: replay.continuation.unwrap_or_default(),
                    history: replay.rev_history,
                    history_offset: replay.history_base_offset.unwrap_or(0)
                        + replay.history_dropped,
                    history_summary: None,
                }
            });
            let plan_history: Vec<Value> = if replay.plan_history_chunks_rev.len() == 1 {
                replay
                    .plan_history_chunks_rev
                    .into_iter()
                    .next()
                    .unwrap_or_default()
            } else {
                let total_history: usize =
                    replay.plan_history_chunks_rev.iter().map(Vec::len).sum();
                let mut combined = Vec::with_capacity(total_history);
                for chunk in replay.plan_history_chunks_rev.into_iter().rev() {
                    combined.extend(chunk);
                }
                combined
            };
            let mut items_with_pos: Vec<((u64, usize), Item)> =
                replay.items.into_values().collect();
            items_with_pos.sort_unstable_by_key(|(pos, _)| *pos);
            let items: Vec<Item> = items_with_pos.into_iter().map(|(_, item)| item).collect();
            let mut subgoal_rows: Vec<Value> = replay.subgoals.into_values().collect();
            if !subgoal_rows.is_empty() {
                subgoals::sort_rows(&mut subgoal_rows);
            }
            let plan = Plan {
                plan_id: plan_id.clone(),
                agent_id: replay.header.agent_id,
                session: replay.header.session,
                title: replay.header.title,
                status: replay.header.status,
                created_at: replay.header.created_at,
                updated_at: replay.header.updated_at,
                completed_at: replay.header.completed_at,
                revision: replay.header.revision,
                recovery_enabled: replay.header.recovery_enabled,
                goal,
                subgoals: Arc::new(subgoal_rows),
                history: plan_history,
                items,
                event_count: replay.header.event_count,
                last_event_at: replay.header.last_event_at,
                order: made,
                dehydrated: false,
            };
            plans.insert(plan_id, Arc::new(plan));
        }

        self.documents_rev.reverse();
        self.documents_rev.shrink_to_fit();
        let book = GoalBook {
            accounting,
            plans,
            documents: self.documents_rev,
            made,
            documents_dehydrated: false,
        };
        (book, older_imports)
    }
}
