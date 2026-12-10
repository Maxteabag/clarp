use super::*;

/// A cursor is always scoped to its agent's native session. The offset is at
/// a record boundary unless the rest of an oversized record is being skipped.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Cursor {
    pub device: u64,
    pub inode: u64,
    pub offset: u64,
    pub action_offset: usize,
    pub discarding: bool,
}
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct Attempt {
    pub turn: u64,
    pub attempt: u32,
}
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct TurnLink {
    pub attempt: Attempt,
    pub exited_at: Option<i64>,
}
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct FinalRead {
    pub attempt: Option<Attempt>,
    pub successor: Option<Attempt>,
    pub device: u64,
    pub inode: u64,
    pub end: u64,
    pub exited_at: i64,
}
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Session {
    pub revision: u64,
    pub cursor: Cursor,
    pub bound_at: i64,
    #[serde(default)]
    pub cwd: String,
    #[serde(default)]
    pub ended_at: Option<i64>,
    pub owner: Option<Attempt>,
    pub final_read: Option<FinalRead>,
    #[serde(default)]
    pub following: std::collections::VecDeque<FinalRead>,
    pub links: std::collections::BTreeMap<String, TurnLink>,
}
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct JournalEntry {
    pub native: String,
    pub session: Session,
    pub records: Vec<crate::jobs::JobRecord>,
}
#[derive(Clone, Debug)]
pub struct Visit {
    pub native: String,
    pub expected: u64,
    pub cursor: Cursor,
    pub bound_at: i64,
    pub owner: Option<Attempt>,
    pub final_read: Option<FinalRead>,
    pub actions: Vec<Evidence>,
    pub eof: bool,
}

impl Session {
    pub fn visit(&self, native: String) -> Visit {
        Visit {
            native,
            expected: self.revision,
            cursor: self.cursor.clone(),
            bound_at: self.bound_at,
            owner: self.owner,
            final_read: self.final_read.clone(),
            actions: vec![],
            eof: false,
        }
    }
    pub fn newest_owner(&self) -> Option<Attempt> {
        self.following
            .back()
            .or(self.final_read.as_ref())
            .map_or(self.owner, |boundary| boundary.successor)
    }
}

/// The runner visits at most two bindings in the same order as the provider
/// observer. It wraps on the next visit, even if only one row remained.
pub fn rotate_idle(
    mut bindings: Vec<(String, String)>,
    after: &(String, String),
) -> Vec<(String, String)> {
    bindings.sort_unstable();
    bindings.dedup();
    let start = bindings.partition_point(|id| id <= after);
    let start = if start == bindings.len() { 0 } else { start };
    bindings.into_iter().skip(start).take(2).collect()
}
pub fn visit_binding(ended: Option<i64>, unfinished: bool, now: i64) -> bool {
    unfinished || ended.is_none_or(|end| end > now.saturating_sub(DAY))
}

/// Replays one `kind::PROVIDER_JOBS` JSON entry in newest-first order.
/// When `sessions` already holds a newer snapshot for `native`, skips deserializing the
/// superseded `session` payload via `IgnoredAny` (zero heap allocations) while still returning
/// any `JobRecord`s embedded in the entry.
pub fn replay_entry_newest_first(
    json: &[u8],
    sessions: &mut std::collections::BTreeMap<String, Session>,
) -> Result<Vec<crate::jobs::JobRecord>, serde_json::Error> {
    use serde::de::{self, DeserializeSeed, IgnoredAny, MapAccess, Visitor};
    use std::borrow::Cow;

    struct Key<'de>(Cow<'de, str>);
    impl<'de> Deserialize<'de> for Key<'de> {
        fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
            struct V;
            impl<'de> Visitor<'de> for V {
                type Value = Key<'de>;
                fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                    f.write_str("a field name")
                }
                fn visit_borrowed_str<E: de::Error>(self, v: &'de str) -> Result<Self::Value, E> {
                    Ok(Key(Cow::Borrowed(v)))
                }
                fn visit_str<E: de::Error>(self, v: &str) -> Result<Self::Value, E> {
                    Ok(Key(Cow::Owned(v.to_owned())))
                }
                fn visit_string<E: de::Error>(self, v: String) -> Result<Self::Value, E> {
                    Ok(Key(Cow::Owned(v)))
                }
            }
            d.deserialize_str(V)
        }
    }

    struct Seed<'a> {
        sessions: &'a mut std::collections::BTreeMap<String, Session>,
    }

    impl<'de> DeserializeSeed<'de> for Seed<'_> {
        type Value = Vec<crate::jobs::JobRecord>;
        fn deserialize<D: serde::Deserializer<'de>>(
            self,
            deserializer: D,
        ) -> Result<Self::Value, D::Error> {
            struct EntryVisitor<'a>(&'a mut std::collections::BTreeMap<String, Session>);
            impl<'de> Visitor<'de> for EntryVisitor<'_> {
                type Value = Vec<crate::jobs::JobRecord>;
                fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                    f.write_str("a provider_tasks::JournalEntry object")
                }
                fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
                    let mut native: Option<String> = None;
                    let mut session: Option<Session> = None;
                    let mut saw_session = false;
                    let mut records: Option<Vec<crate::jobs::JobRecord>> = None;
                    while let Some(key) = map.next_key::<Key<'de>>()? {
                        match key.0.as_ref() {
                            "native" => {
                                native = Some(map.next_value()?);
                            }
                            "session" => {
                                saw_session = true;
                                if let Some(nat) = native.as_deref()
                                    && self.0.contains_key(nat)
                                {
                                    let _: IgnoredAny = map.next_value()?;
                                } else {
                                    session = Some(map.next_value()?);
                                }
                            }
                            "records" => {
                                records = Some(map.next_value()?);
                            }
                            _ => {
                                let _: IgnoredAny = map.next_value()?;
                            }
                        }
                    }
                    let native = native.ok_or_else(|| de::Error::missing_field("native"))?;
                    if !saw_session {
                        return Err(de::Error::missing_field("session"));
                    }
                    let records = records.ok_or_else(|| de::Error::missing_field("records"))?;
                    if let Some(session) = session {
                        self.0.entry(native).or_insert(session);
                    }
                    Ok(records)
                }
            }
            deserializer.deserialize_map(EntryVisitor(self.sessions))
        }
    }

    let mut de = serde_json::Deserializer::from_slice(json);
    let records = Seed { sessions }.deserialize(&mut de)?;
    de.end()?;
    Ok(records)
}

