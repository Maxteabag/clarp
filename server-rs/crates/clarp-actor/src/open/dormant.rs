use super::super::*;

/// read-only `/log` requests can read committed SQLite rows directly without waking the
/// agent's OS thread or replaying its journal and books.
#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct DormantLogMeta {
    pub floor: Seq,
    pub has_fork: bool,
    pub helper_chat_marked: bool,
    pub turn_sessions: std::collections::BTreeMap<u64, Option<String>>,
}

impl DormantLogMeta {
    pub fn turn_session(&self, turn: u64) -> Option<&str> {
        self.turn_sessions
            .range(..=turn)
            .next_back()
            .and_then(|(_, session)| session.as_deref())
    }
}

fn dormant_with_sessions(
    log: &dyn AgentLog,
    meta: &DormantLogMeta,
    mut page: Page,
) -> Result<Page, ActorError> {
    let mut forked: HashMap<u64, Option<String>> = HashMap::new();
    for row in &mut page.entries {
        if let Entry::Reply(reply) = &row.entry
            && let Some(session) = &reply.backend_session
        {
            row.session = Some(session.clone());
            continue;
        }
        let Some(turn) = row.turn_number else {
            continue;
        };
        if let std::collections::hash_map::Entry::Vacant(slot) = forked.entry(turn) {
            let session = if meta.has_fork {
                log.find(&fork::turn_key(turn))?
            } else {
                None
            };
            let session =
                session.and_then(|item| serde_json::from_slice::<String>(&item.body).ok());
            slot.insert(session);
        }
        row.session = match &forked[&turn] {
            Some(session) => Some(session.clone()),
            None => meta.turn_session(turn).map(str::to_owned),
        };
    }
    Ok(page)
}

/// Reads the newest `limit` conversation items directly from a committed read-only log of a
/// dormant idle agent without instantiating an [`Actor`] or replaying books.
pub fn dormant_tail(
    log: &dyn AgentLog,
    meta: &DormantLogMeta,
    head_revision: u64,
    limit: usize,
    which: Which,
) -> Result<Page, ActorError> {
    let imported = conversation::ImportedAnchors::default();
    let anchors = conversation::AnchorCache::default();
    let span = conversation::Span {
        floor: meta.floor,
        head_revision,
        imported_anchors: Some(&imported),
        anchor_cache: Some(&anchors),
    };
    let page = conversation::tail(log, &[], span, limit, which)?;
    dormant_with_sessions(log, meta, page)
}

/// Reads up to `limit` conversation items newer than `revision` directly from a committed
/// read-only log of a dormant idle agent without waking the actor.
pub fn dormant_after(
    log: &dyn AgentLog,
    meta: &DormantLogMeta,
    head_revision: u64,
    revision: u64,
    limit: usize,
    which: Which,
) -> Result<Page, ActorError> {
    let imported = conversation::ImportedAnchors::default();
    let anchors = conversation::AnchorCache::default();
    let span = conversation::Span {
        floor: meta.floor,
        head_revision,
        imported_anchors: Some(&imported),
        anchor_cache: Some(&anchors),
    };
    let page = conversation::after(log, revision, &[], span, limit, which)?;
    dormant_with_sessions(log, meta, page)
}

/// Reads up to `limit` conversation items older than `id` directly from a committed read-only
/// log of a dormant idle agent without waking the actor.
pub fn dormant_before(
    log: &dyn AgentLog,
    meta: &DormantLogMeta,
    head_revision: u64,
    id: &str,
    limit: usize,
    which: Which,
) -> Result<Option<Page>, ActorError> {
    let Some(item) = log.find(id)? else {
        return Ok(None);
    };
    let imported = conversation::ImportedAnchors::default();
    let anchors = conversation::AnchorCache::default();
    let span = conversation::Span {
        floor: meta.floor,
        head_revision,
        imported_anchors: Some(&imported),
        anchor_cache: Some(&anchors),
    };
    let page = conversation::older(log, item.seq, &[], span, limit, which)?;
    dormant_with_sessions(log, meta, page).map(Some)
}

/// Computes `GET /log` delivery fields for a dormant idle agent with no live or queued turns
/// (whose delivery table is empty at the agent's `stop_generation`) without waking the actor.
pub fn dormant_delivery(
    agent_id: &str,
    stop_generation: u64,
    turns: &mut [serde_json::Value],
    query: &clarp_kernel::delivery::Query,
    scope: &clarp_kernel::delivery::Scope,
) -> serde_json::Map<String, serde_json::Value> {
    let empty = deliveries::Deliveries::default();
    let feed = empty.feed(agent_id, stop_generation);
    clarp_kernel::delivery::answer(&feed, scope, turns, query, |_| None)
}

/// Cursor over one log kind's ascending `seq` stream for indexed multi-kind book replay.
pub(super) struct BookKindCursor {
    kind: u16,
    after: Seq,
    page: std::vec::IntoIter<Item>,
    head: Option<Item>,
    done: bool,
}

impl BookKindCursor {
    pub(crate) fn open(log: &dyn AgentLog, kind: u16) -> Result<Self, ActorError> {
        let mut cursor = Self {
            kind,
            after: 0,
            page: Vec::new().into_iter(),
            head: None,
            done: false,
        };
        cursor.advance(log)?;
        Ok(cursor)
    }

    pub(crate) fn advance(&mut self, log: &dyn AgentLog) -> Result<(), ActorError> {
        if let Some(item) = self.page.next() {
            self.head = Some(item);
            return Ok(());
        }
        if self.done {
            self.head = None;
            return Ok(());
        }
        let fetched = log.read_after(self.after, Kinds::only(self.kind), BOOK_REPLAY_WINDOW)?;
        if let Some(last) = fetched.last() {
            self.after = last.seq;
            self.done = fetched.len() < BOOK_REPLAY_WINDOW;
            self.page = fetched.into_iter();
            self.head = self.page.next();
        } else {
            self.done = true;
            self.head = None;
        }
        Ok(())
    }

    pub(crate) fn peek_seq(&self) -> Option<Seq> {
        self.head.as_ref().map(|item| item.seq)
    }

    pub(crate) fn take(&mut self, log: &dyn AgentLog) -> Result<Option<Item>, ActorError> {
        let item = self.head.take();
        if item.is_some() {
            self.advance(log)?;
        }
        Ok(item)
    }
}

/// Hands over every record of one kind that the log has, oldest first. Items of the same
/// range that a newer build wrote in a kind of its own are passed over.
pub(crate) fn records<R: serde::de::DeserializeOwned>(
    log: &dyn AgentLog,
    kinds: Kinds,
    kind: u16,
    mut take: impl FnMut(R),
) -> Result<(), ActorError> {
    let mut after = 0;
    loop {
        let page = log.read_after(after, kinds, BOOK_REPLAY_WINDOW)?;
        let Some(last) = page.last() else {
            return Ok(());
        };
        let done = page.len() < BOOK_REPLAY_WINDOW;
        after = last.seq;
        for item in page.iter().filter(|item| item.kind == kind) {
            let record = serde_json::from_slice(&item.body).map_err(|error| {
                ActorError::Corrupt(format!(
                    "log item {} is not the record its kind {kind} says: {error}",
                    item.seq
                ))
            })?;
            take(record);
        }
        if done {
            return Ok(());
        }
    }
}

/// A record of one of the agent's books, as an item of its log.
pub(crate) fn record_item<R: serde::Serialize>(
    kind: u16,
    key: String,
    record: &R,
    now_ms: i64,
) -> Result<NewItem, ActorError> {
    let body = serde_json::to_vec(record).map_err(|error| {
        ActorError::Corrupt(format!(
            "a record of kind {kind} could not be written: {error}"
        ))
    })?;
    Ok(NewItem::new(kind, now_ms, body).keyed(key))
}

/// The process can write while it is being retired. Keep the shim's lifecycle records
/// so its exit settles the turn, along with output recorded before the Stop. A lane's
/// confirmed reading is the one other record that still counts ([`steering::State::confirmed_read`]).
pub(crate) fn after_stop(record: &Record, stopped_at: Option<i64>) -> bool {
    !matches!(record.entry, Line::Shim(_)) && stopped_at.is_some_and(|at| record.t >= at)
}

pub(crate) fn io_error(what: &Path, error: std::io::Error) -> ActorError {
    ActorError::Io(format!("{}: {error}", what.display()))
}

/// Writes a file so that it is there whole or not at all.
/// Used for ephemeral turn stdin files whose prompt is already durably committed in `log.db`,
/// so atomic rename publishes the complete file without an extra synchronous disk fsync per send.
pub(crate) fn write_whole(path: &Path, bytes: &[u8]) -> Result<(), ActorError> {
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir).map_err(|error| io_error(dir, error))?;
    }
    let partial = path.with_extension("partial");
    let mut file = std::fs::File::create(&partial).map_err(|error| io_error(&partial, error))?;
    file.write_all(bytes)
        .map_err(|error| io_error(&partial, error))?;
    drop(file);
    std::fs::rename(&partial, path).map_err(|error| io_error(path, error))
}


