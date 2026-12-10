use super::*;

/// Zero-copy JSON object key wrapper so skipped fields avoid allocating a `String`.
pub(super) struct BorrowedKey<'de>(Cow<'de, str>);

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

pub(super) struct PlanHeader {
    pub(super) plan_id: String,
    pub(super) agent_id: String,
    pub(super) session: String,
    pub(super) title: String,
    pub(super) status: String,
    pub(super) created_at: i64,
    pub(super) updated_at: i64,
    pub(super) completed_at: Option<i64>,
    pub(super) revision: i64,
    pub(super) recovery_enabled: i64,
    pub(super) event_count: i64,
    pub(super) last_event_at: Option<i64>,
}

pub(super) struct PlanReplay {
    pub(super) first_seq: u64,
    pub(super) header: PlanHeader,
    pub(super) goal_enabled: bool,
    pub(super) goal_wiped: bool,
    pub(super) decided_fields: HashSet<String>,
    pub(super) goal_fields: Map<String, Value>,
    pub(super) continuation: Option<Map<String, Value>>,
    pub(super) rev_history: Vec<Value>,
    pub(super) history_dropped: u64,
    pub(super) history_base_offset: Option<u64>,
    pub(super) plan_history_chunks_rev: Vec<Vec<Value>>,
    pub(super) plan_history_done: bool,
    pub(super) items: HashMap<String, ((u64, usize), Item)>,
    pub(super) subgoals: HashMap<String, Value>,
    pub(super) accounting_rev: Vec<Value>,
    pub(super) has_accounting: bool,
    pub(super) oldest_import_events: Option<i64>,
}

pub(super) enum ParsedHistory {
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

pub(super) struct CountSeqSeed;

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

pub(super) struct TailSeqSeed(usize);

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

pub(super) struct ToTupleSeed(usize);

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

pub(super) struct HistorySeed {
    pub(super) need: usize,
    pub(super) skip_all: bool,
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

pub(super) struct PartialSetSeed<'a> {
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

pub(super) struct OptionAccountingSeed {
    pub(super) need: usize,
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

pub(super) struct OlderGoalParsed {
    pub(super) plan_id: String,
    pub(super) goal: bool,
    pub(super) event_count: i64,
    pub(super) accounting: Option<Vec<Value>>,
    pub(super) subgoals: Vec<Value>,
    pub(super) set: Vec<(String, Value)>,
    pub(super) unset: Vec<String>,
    pub(super) continuation: Option<Map<String, Value>>,
    pub(super) history: ParsedHistory,
    pub(super) plan_history: Option<Grown>,
    pub(super) items: Vec<Item>,
    pub(super) documents: Vec<Document>,
}

pub(super) struct OlderGoalSeed<'a> {
    pub(super) plan: &'a PlanReplay,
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

