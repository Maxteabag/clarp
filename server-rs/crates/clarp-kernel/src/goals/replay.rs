//! Reverse log replay and streaming serde deserialization for GoalBook reconstruction.

use super::*;

/// Zero-copy JSON object key wrapper so skipped fields avoid allocating a `String`.
struct BorrowedKey<'de>(Cow<'de, str>);

impl<'de> serde::Deserialize<'de> for BorrowedKey<'de> {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct KeyVisitor;
        impl<'de> serde::de::Visitor<'de> for KeyVisitor {
            type Value = BorrowedKey<'de>;
            fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.write_str("a string key")
            }
            fn visit_borrowed_str<E: serde::de::Error>(
                self,
                v: &'de str,
            ) -> Result<Self::Value, E> {
                Ok(BorrowedKey(Cow::Borrowed(v)))
            }
            fn visit_str<E: serde::de::Error>(self, v: &str) -> Result<Self::Value, E> {
                Ok(BorrowedKey(Cow::Owned(v.to_owned())))
            }
            fn visit_string<E: serde::de::Error>(self, v: String) -> Result<Self::Value, E> {
                Ok(BorrowedKey(Cow::Owned(v)))
            }
        }
        deserializer.deserialize_str(KeyVisitor)
    }
}

struct PlanHeader {
    plan_id: String,
    agent_id: String,
    session: String,
    title: String,
    status: String,
    created_at: i64,
    updated_at: i64,
    completed_at: Option<i64>,
    revision: i64,
    recovery_enabled: i64,
    event_count: i64,
    last_event_at: Option<i64>,
}

struct PlanReplay {
    first_seq: u64,
    header: PlanHeader,
    goal_enabled: bool,
    goal_wiped: bool,
    decided_fields: HashSet<String>,
    goal_fields: Map<String, Value>,
    continuation: Option<Map<String, Value>>,
    rev_history: Vec<Value>,
    history_dropped: u64,
    history_base_offset: Option<u64>,
    plan_history_chunks_rev: Vec<Vec<Value>>,
    plan_history_done: bool,
    items: HashMap<String, ((u64, usize), Item)>,
    subgoals: HashMap<String, Value>,
    accounting_rev: Vec<Value>,
    has_accounting: bool,
    oldest_import_events: Option<i64>,
}

enum ParsedHistory {
    Skipped,
    ByCount(u64),
    ToCount(u64, u64),
    By {
        tail: Vec<Value>,
        dropped: u64,
    },
    To {
        tail: Vec<Value>,
        dropped: u64,
        offset: u64,
    },
}

struct CountSeqSeed;

impl<'de> serde::de::DeserializeSeed<'de> for CountSeqSeed {
    type Value = u64;
    fn deserialize<D: serde::Deserializer<'de>>(self, deserializer: D) -> Result<u64, D::Error> {
        struct CountVisitor;
        impl<'de> serde::de::Visitor<'de> for CountVisitor {
            type Value = u64;
            fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.write_str("a sequence")
            }
            fn visit_seq<A: serde::de::SeqAccess<'de>>(self, mut seq: A) -> Result<u64, A::Error> {
                let mut count = 0u64;
                while seq.next_element::<serde::de::IgnoredAny>()?.is_some() {
                    count += 1;
                }
                Ok(count)
            }
        }
        deserializer.deserialize_seq(CountVisitor)
    }
}

struct TailSeqSeed(usize);

impl<'de> serde::de::DeserializeSeed<'de> for TailSeqSeed {
    type Value = (Vec<Value>, u64);
    fn deserialize<D: serde::Deserializer<'de>>(
        self,
        deserializer: D,
    ) -> Result<(Vec<Value>, u64), D::Error> {
        struct TailVisitor(usize);
        impl<'de> serde::de::Visitor<'de> for TailVisitor {
            type Value = (Vec<Value>, u64);
            fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.write_str("a sequence of values")
            }
            fn visit_seq<A: serde::de::SeqAccess<'de>>(
                self,
                mut seq: A,
            ) -> Result<(Vec<Value>, u64), A::Error> {
                if self.0 == 0 {
                    let mut dropped = 0u64;
                    while seq.next_element::<serde::de::IgnoredAny>()?.is_some() {
                        dropped += 1;
                    }
                    return Ok((Vec::new(), dropped));
                }
                let mut ring: VecDeque<Value> = VecDeque::with_capacity(self.0.min(16));
                let mut dropped = 0u64;
                while let Some(val) = seq.next_element::<Value>()? {
                    if ring.len() == self.0 {
                        ring.pop_front();
                        dropped += 1;
                    }
                    ring.push_back(val);
                }
                Ok((ring.into_iter().collect(), dropped))
            }
        }
        deserializer.deserialize_seq(TailVisitor(self.0))
    }
}

struct ToTupleSeed(usize);

impl<'de> serde::de::DeserializeSeed<'de> for ToTupleSeed {
    type Value = ParsedHistory;
    fn deserialize<D: serde::Deserializer<'de>>(
        self,
        deserializer: D,
    ) -> Result<ParsedHistory, D::Error> {
        struct TupleVisitor(usize);
        impl<'de> serde::de::Visitor<'de> for TupleVisitor {
            type Value = ParsedHistory;
            fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.write_str("a 2-element [entries, offset] tuple")
            }
            fn visit_seq<A: serde::de::SeqAccess<'de>>(
                self,
                mut seq: A,
            ) -> Result<ParsedHistory, A::Error> {
                if self.0 == 0 {
                    let count = seq
                        .next_element_seed(CountSeqSeed)?
                        .ok_or_else(|| serde::de::Error::invalid_length(0, &self))?;
                    let offset = seq
                        .next_element::<u64>()?
                        .ok_or_else(|| serde::de::Error::invalid_length(1, &self))?;
                    Ok(ParsedHistory::ToCount(count, offset))
                } else {
                    let (tail, dropped) = seq
                        .next_element_seed(TailSeqSeed(self.0))?
                        .ok_or_else(|| serde::de::Error::invalid_length(0, &self))?;
                    let offset = seq
                        .next_element::<u64>()?
                        .ok_or_else(|| serde::de::Error::invalid_length(1, &self))?;
                    Ok(ParsedHistory::To {
                        tail,
                        dropped,
                        offset,
                    })
                }
            }
        }
        deserializer.deserialize_tuple(2, TupleVisitor(self.0))
    }
}

struct HistorySeed {
    need: usize,
    skip_all: bool,
}

impl<'de> serde::de::DeserializeSeed<'de> for HistorySeed {
    type Value = ParsedHistory;
    fn deserialize<D: serde::Deserializer<'de>>(
        self,
        deserializer: D,
    ) -> Result<ParsedHistory, D::Error> {
        if self.skip_all {
            let _: serde::de::IgnoredAny = serde::Deserialize::deserialize(deserializer)?;
            return Ok(ParsedHistory::Skipped);
        }
        struct MapVisitor(usize);
        impl<'de> serde::de::Visitor<'de> for MapVisitor {
            type Value = ParsedHistory;
            fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.write_str("a Grown history enum")
            }
            fn visit_map<A: serde::de::MapAccess<'de>>(
                self,
                mut map: A,
            ) -> Result<ParsedHistory, A::Error> {
                let Some(key) = map.next_key::<BorrowedKey<'de>>()? else {
                    return Err(serde::de::Error::custom("empty Grown history enum"));
                };
                let parsed = match key.0.as_ref() {
                    "by" => {
                        if self.0 == 0 {
                            ParsedHistory::ByCount(map.next_value_seed(CountSeqSeed)?)
                        } else {
                            let (tail, dropped) = map.next_value_seed(TailSeqSeed(self.0))?;
                            ParsedHistory::By { tail, dropped }
                        }
                    }
                    "to" => map.next_value_seed(ToTupleSeed(self.0))?,
                    other => {
                        return Err(serde::de::Error::unknown_variant(other, &["by", "to"]));
                    }
                };
                while map
                    .next_entry::<serde::de::IgnoredAny, serde::de::IgnoredAny>()?
                    .is_some()
                {}
                Ok(parsed)
            }
        }
        deserializer.deserialize_map(MapVisitor(self.need))
    }
}

struct PartialSetSeed<'a> {
    decided: &'a HashSet<String>,
    skip_all: bool,
}

impl<'de> serde::de::DeserializeSeed<'de> for PartialSetSeed<'_> {
    type Value = Vec<(String, Value)>;
    fn deserialize<D: serde::Deserializer<'de>>(
        self,
        deserializer: D,
    ) -> Result<Vec<(String, Value)>, D::Error> {
        if self.skip_all {
            let _: serde::de::IgnoredAny = serde::Deserialize::deserialize(deserializer)?;
            return Ok(Vec::new());
        }
        struct SetVisitor<'a>(&'a HashSet<String>);
        impl<'de> serde::de::Visitor<'de> for SetVisitor<'_> {
            type Value = Vec<(String, Value)>;
            fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.write_str("a map of goal fields")
            }
            fn visit_map<A: serde::de::MapAccess<'de>>(
                self,
                mut map: A,
            ) -> Result<Vec<(String, Value)>, A::Error> {
                let mut kept = Vec::new();
                while let Some(key) = map.next_key::<BorrowedKey<'de>>()? {
                    if self.0.contains(key.0.as_ref()) {
                        let _: serde::de::IgnoredAny = map.next_value()?;
                    } else {
                        let val: Value = map.next_value()?;
                        kept.push((key.0.into_owned(), val));
                    }
                }
                Ok(kept)
            }
        }
        deserializer.deserialize_map(SetVisitor(self.decided))
    }
}

struct OptionAccountingSeed {
    need: usize,
}

impl<'de> serde::de::DeserializeSeed<'de> for OptionAccountingSeed {
    type Value = Option<Vec<Value>>;
    fn deserialize<D: serde::Deserializer<'de>>(
        self,
        deserializer: D,
    ) -> Result<Option<Vec<Value>>, D::Error> {
        struct OptVisitor(usize);
        impl<'de> serde::de::Visitor<'de> for OptVisitor {
            type Value = Option<Vec<Value>>;
            fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.write_str("optional accounting array")
            }
            fn visit_none<E: serde::de::Error>(self) -> Result<Option<Vec<Value>>, E> {
                Ok(None)
            }
            fn visit_unit<E: serde::de::Error>(self) -> Result<Option<Vec<Value>>, E> {
                Ok(None)
            }
            fn visit_some<D: serde::Deserializer<'de>>(
                self,
                deserializer: D,
            ) -> Result<Option<Vec<Value>>, D::Error> {
                if self.0 == 0 {
                    let _: serde::de::IgnoredAny = serde::Deserialize::deserialize(deserializer)?;
                    Ok(Some(Vec::new()))
                } else {
                    let (tail, _) = TailSeqSeed(self.0).deserialize(deserializer)?;
                    Ok(Some(tail))
                }
            }
        }
        deserializer.deserialize_option(OptVisitor(self.need))
    }
}

struct OlderGoalParsed {
    plan_id: String,
    goal: bool,
    event_count: i64,
    accounting: Option<Vec<Value>>,
    subgoals: Vec<Value>,
    set: Vec<(String, Value)>,
    unset: Vec<String>,
    continuation: Option<Map<String, Value>>,
    history: ParsedHistory,
    plan_history: Option<Grown>,
    items: Vec<Item>,
    documents: Vec<Document>,
}

struct OlderGoalSeed<'a> {
    plan: &'a PlanReplay,
}

impl<'de> serde::de::DeserializeSeed<'de> for OlderGoalSeed<'_> {
    type Value = OlderGoalParsed;
    fn deserialize<D: serde::Deserializer<'de>>(
        self,
        deserializer: D,
    ) -> Result<OlderGoalParsed, D::Error> {
        struct RecordVisitor<'a>(&'a PlanReplay);
        impl<'de> serde::de::Visitor<'de> for RecordVisitor<'_> {
            type Value = OlderGoalParsed;
            fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.write_str("a GoalRecord object")
            }
            fn visit_map<A: serde::de::MapAccess<'de>>(
                self,
                mut map: A,
            ) -> Result<OlderGoalParsed, A::Error> {
                let mut plan_id: Option<String> = None;
                let mut goal: Option<bool> = None;
                let mut event_count: Option<i64> = None;
                let mut accounting: Option<Vec<Value>> = None;
                let mut subgoals: Vec<Value> = Vec::new();
                let mut set: Vec<(String, Value)> = Vec::new();
                let mut unset: Vec<String> = Vec::new();
                let mut continuation: Option<Map<String, Value>> = None;
                let mut history = ParsedHistory::Skipped;
                let mut plan_history: Option<Grown> = None;
                let mut items: Vec<Item> = Vec::new();
                let mut documents: Vec<Document> = Vec::new();

                let base_skip_goal = !self.0.goal_enabled || self.0.goal_wiped;
                let need_accounting = 500usize.saturating_sub(self.0.accounting_rev.len());
                let need_history = GOAL_HISTORY_LIMIT.saturating_sub(self.0.rev_history.len());
                let history_done = self.0.history_base_offset.is_some();

                while let Some(key) = map.next_key::<BorrowedKey<'de>>()? {
                    let skip_goal = base_skip_goal || goal == Some(false);
                    match key.0.as_ref() {
                        "plan_id" => {
                            plan_id = Some(map.next_value()?);
                        }
                        "goal" => {
                            goal = Some(map.next_value()?);
                        }
                        "event_count" => {
                            event_count = Some(map.next_value()?);
                        }
                        "accounting" => {
                            accounting = map.next_value_seed(OptionAccountingSeed {
                                need: need_accounting,
                            })?;
                        }
                        "subgoals" => {
                            subgoals = map.next_value()?;
                        }
                        "set" => {
                            set = map.next_value_seed(PartialSetSeed {
                                decided: &self.0.decided_fields,
                                skip_all: skip_goal,
                            })?;
                        }
                        "unset" => {
                            if skip_goal {
                                let _: serde::de::IgnoredAny = map.next_value()?;
                            } else {
                                unset = map.next_value()?;
                            }
                        }
                        "continuation" => {
                            if skip_goal || self.0.continuation.is_some() {
                                let _: serde::de::IgnoredAny = map.next_value()?;
                            } else {
                                continuation = map.next_value()?;
                            }
                        }
                        "history" => {
                            history = map.next_value_seed(HistorySeed {
                                need: need_history,
                                skip_all: skip_goal || history_done,
                            })?;
                        }
                        "plan_history" => {
                            if self.0.plan_history_done {
                                let _: serde::de::IgnoredAny = map.next_value()?;
                            } else {
                                plan_history = Some(map.next_value()?);
                            }
                        }
                        "items" => {
                            items = map.next_value()?;
                        }
                        "documents" => {
                            documents = map.next_value()?;
                        }
                        _ => {
                            let _: serde::de::IgnoredAny = map.next_value()?;
                        }
                    }
                }
                Ok(OlderGoalParsed {
                    plan_id: plan_id.ok_or_else(|| serde::de::Error::missing_field("plan_id"))?,
                    goal: goal.ok_or_else(|| serde::de::Error::missing_field("goal"))?,
                    event_count: event_count
                        .ok_or_else(|| serde::de::Error::missing_field("event_count"))?,
                    accounting,
                    subgoals,
                    set,
                    unset,
                    continuation,
                    history,
                    plan_history,
                    items,
                    documents,
                })
            }
        }
        deserializer.deserialize_map(RecordVisitor(self.plan))
    }
}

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
