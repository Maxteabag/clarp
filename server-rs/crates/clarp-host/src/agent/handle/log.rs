use std::collections::HashMap;
use std::sync::RwLock;

use super::super::*;

/// Cache stamp for settled/committed conversation rows of an agent.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct PairCacheStamp {
    pub(crate) conversation_id: String,
    pub(crate) head_revision: u64,
}

/// Snapshot of committed delivery receipts so awake `GET /log` requests can annotate user rows
/// and serve delivery bootstrap feeds without queuing behind an in-flight agent commit (issue 848).
#[derive(Clone, Default)]
pub(in crate::agent) struct DeliverySnapshot {
    stop_generation: u64,
    head: u64,
    complete: bool,
    by_seq: BTreeMap<u64, (String, Value)>,
    by_trace: HashMap<String, Value>,
}

impl DeliverySnapshot {
    fn from_actor(actor: &Actor, agent_id: &str) -> Self {
        let query = clarp_kernel::delivery::Query {
            since: Some(0),
            bootstrap: true,
            ..Default::default()
        };
        let scope = clarp_kernel::delivery::Scope {
            server_id: String::new(),
            agent_id: agent_id.to_owned(),
            release: clarp_kernel::delivery::IN_PROCESS_RELEASE.to_owned(),
            instance: String::new(),
        };
        let top = actor.delivery(&mut [], &query, &scope);
        let stop_generation = top
            .get("delivery_stop_generation")
            .and_then(Value::as_u64)
            .unwrap_or(0);
        let head = top
            .get("delivery_until")
            .or_else(|| top.get("delivery_cursor"))
            .and_then(Value::as_u64)
            .unwrap_or(0);
        let complete = !top
            .get("delivery_more")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let mut by_seq = BTreeMap::new();
        let mut by_trace = HashMap::new();
        if complete
            && let Some(updates) = top.get("delivery_updates").and_then(Value::as_array)
        {
            for item in updates {
                let Some(delivery) = item.get("delivery").and_then(Value::as_object) else {
                    continue;
                };
                let Some(for_obj) = delivery.get("for").and_then(Value::as_object) else {
                    continue;
                };
                let (Some(client_msg_id), Some(trace_id)) = (
                    for_obj.get("client_msg_id").and_then(Value::as_str),
                    for_obj.get("trace_id").and_then(Value::as_str),
                ) else {
                    continue;
                };
                let (Some(rev), Some(seq)) = (
                    delivery.get("rev").and_then(Value::as_u64),
                    delivery.get("seq").and_then(Value::as_u64),
                ) else {
                    continue;
                };
                let state = match delivery.get("state").and_then(Value::as_str) {
                    Some(clarp_kernel::delivery::HANDED_OVER) => "attempted",
                    Some(clarp_kernel::delivery::STOPPED) => "fenced",
                    Some(clarp_kernel::delivery::PENDING_LAUNCH) => "pending",
                    _ => continue,
                };
                let receipt = json!({
                    "state": state,
                    "agent_id": agent_id,
                    "trace_id": trace_id,
                    "client_msg_id": client_msg_id,
                    "origin": "user",
                    "sender_agent_id": "",
                    "user_stop_gen": stop_generation,
                    "rev": rev,
                    "seq": seq,
                });
                by_seq.insert(seq, (trace_id.to_owned(), receipt.clone()));
                by_trace.insert(trace_id.to_owned(), receipt);
            }
        }
        Self {
            stop_generation,
            head,
            complete,
            by_seq,
            by_trace,
        }
    }
}

struct SnapshotFeed<'a> {
    snapshot: &'a DeliverySnapshot,
}

impl clarp_kernel::delivery::Feed for SnapshotFeed<'_> {
    fn current(&self) -> u64 {
        self.snapshot.head
    }

    fn watermark(&self) -> u64 {
        0
    }

    fn generation(&self) -> i64 {
        i64::try_from(self.snapshot.stop_generation).unwrap_or(i64::MAX)
    }

    fn pointers(&self, after: u64, through: u64, cap: usize) -> Vec<(u64, String, Option<Value>)> {
        if after >= through {
            return Vec::new();
        }
        self.snapshot
            .by_seq
            .range(after + 1..=through)
            .take(cap)
            .map(|(seq, (trace, receipt))| (*seq, trace.clone(), Some(receipt.clone())))
            .collect()
    }
}

/// Read-only metadata published by an awake worker after opening or committing so concurrent
/// `/log` requests read directly from SQLite WAL without blocking behind `fsync` (issue 848).
pub(in crate::agent) struct CommittedLogSnapshot {
    engine: Arc<dyn LogEngine>,
    dir: PathBuf,
    codecs: CodecSet,
    meta: clarp_actor::DormantLogMeta,
    last_seq: clarp_ports::log::Seq,
    head_revision: u64,
    status_stop_generation: u64,
    has_drafts: bool,
    held_deliveries: usize,
    delivery: DeliverySnapshot,
}

/// Lock-free-read slot shared between an awake `Worker` and its `AgentHandle` clones.
#[derive(Default)]
pub(in crate::agent) struct CommittedLogSlot {
    snapshot: RwLock<Option<Arc<CommittedLogSnapshot>>>,
    invalidation: AtomicU64,
}

impl CommittedLogSlot {
    fn load(&self) -> (u64, Option<Arc<CommittedLogSnapshot>>) {
        let invalidation = self.invalidation.load(Ordering::Acquire);
        let snapshot = self
            .snapshot
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .clone();
        (invalidation, snapshot)
    }

    fn store(&self, snapshot: Arc<CommittedLogSnapshot>) {
        *self
            .snapshot
            .write()
            .unwrap_or_else(PoisonError::into_inner) = Some(snapshot);
    }

    fn clear(&self) {
        *self
            .snapshot
            .write()
            .unwrap_or_else(PoisonError::into_inner) = None;
        self.invalidation.fetch_add(1, Ordering::Release);
    }
}

impl Worker {
    /// Publishes committed log metadata and delivery receipts for non-blocking awake WAL reads.
    pub(in crate::agent) fn publish_committed_log(&self) {
        let Some(actor) = self.actor.as_ref() else {
            self.clear_committed_log();
            return;
        };
        let status = actor.status();
        let last_seq = actor.last_seq();
        let head_revision = status.head_revision;
        let held_deliveries = actor.held_deliveries();
        let has_drafts = if status.live.is_none() {
            false
        } else if head_revision % clarp_actor::conversation::REVISION_STEP != 0 {
            true
        } else {
            actor
                .tail_of_any(1, Which::All)
                .ok()
                .and_then(|page| page.entries.into_iter().last())
                .is_some_and(|row| row.live)
        };
        let meta = actor.dormant_log_meta();
        let prev = self
            .committed_log
            .snapshot
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .clone();
        if let Some(prev) = prev.as_ref()
            && prev.last_seq == last_seq
            && prev.head_revision == head_revision
            && prev.status_stop_generation == status.stop_generation
            && prev.has_drafts == has_drafts
            && prev.held_deliveries == held_deliveries
            && prev.meta == meta
        {
            return;
        }
        let delivery = match prev.as_ref() {
            Some(prev)
                if prev.last_seq == last_seq
                    && prev.held_deliveries == held_deliveries
                    && prev.status_stop_generation == status.stop_generation =>
            {
                prev.delivery.clone()
            }
            _ => DeliverySnapshot::from_actor(actor, &self.setup.record.agent_id),
        };
        self.committed_log.store(Arc::new(CommittedLogSnapshot {
            engine: self.setup.engine.clone(),
            dir: self.setup.profile.dir.clone(),
            codecs: self.setup.codecs.clone(),
            meta,
            last_seq,
            head_revision,
            status_stop_generation: status.stop_generation,
            has_drafts,
            held_deliveries,
            delivery,
        }));
    }

    /// Refreshes the committed-log snapshot when a non-view write (e.g. helper-chat mark,
    /// spool cursor, job, or artifact append) advanced `last_seq` or `head_revision`.
    pub(in crate::agent) fn sync_committed_log(&self) {
        let Some(actor) = self.actor.as_ref() else {
            return;
        };
        let needs_refresh = {
            let guard = self
                .committed_log
                .snapshot
                .read()
                .unwrap_or_else(PoisonError::into_inner);
            match guard.as_ref() {
                Some(snap) => {
                    snap.last_seq != actor.last_seq()
                        || snap.head_revision != actor.head_revision()
                        || snap.held_deliveries != actor.held_deliveries()
                }
                None => true,
            }
        };
        if needs_refresh {
            self.publish_committed_log();
        }
    }

    /// Clears the committed-log snapshot and invalidates any in-flight awake WAL readers before
    /// closing, rotating, compacting, or marking the agent broken.
    pub(in crate::agent) fn clear_committed_log(&self) {
        self.committed_log.clear();
    }
}

impl AgentHandle {
    /// Reads conversation pages for an awake agent directly from a committed read-only WAL
    /// snapshot (`LogEngine::read_committed`) without queuing behind the agent's writer thread
    /// while a slow `Send` or `SpoolChanged` commit is in flight (issue 848).
    /// Returns `None` when uncommitted in-memory drafts are needed, a first-time helper-chat
    /// mark must be written, or the log has advanced/rotated (falling back cleanly to the actor).
    pub(in crate::agent) async fn read_awake_log<T: Send + 'static>(
        &self,
        which: Which,
        needs_drafts: bool,
        read: impl FnOnce(
            &dyn clarp_ports::log::AgentLog,
            &clarp_actor::DormantLogMeta,
            u64,
            Which,
        ) -> Result<T, ActorError>
        + Send
        + 'static,
    ) -> Option<T> {
        if self.accepting_work().is_err() {
            return None;
        }
        let view = self.view.borrow().clone();
        if view.broken.is_some() || view.glanced {
            return None;
        }
        let (invalidation_before, snapshot) = self.committed_log.load();
        let snapshot = snapshot?;
        if needs_drafts && snapshot.has_drafts {
            return None;
        }
        if which.is_helper_chat() && !snapshot.meta.helper_chat_marked {
            return None;
        }
        let effective_which = if matches!(which, Which::Chat { .. }) {
            which.of_helper(which.is_helper_chat() || snapshot.meta.helper_chat_marked)
        } else {
            which
        };
        let result = crate::packed::run_heavy(move || {
            let log = snapshot
                .engine
                .read_committed(&snapshot.dir, snapshot.codecs.clone())
                .ok()?;
            if log.last_seq().ok()? != snapshot.last_seq {
                return None;
            }
            read(&*log, &snapshot.meta, snapshot.head_revision, effective_which).ok()
        })
        .await
        .flatten()?;
        if self.accepting_work().is_ok()
            && self.committed_log.invalidation.load(Ordering::Acquire) == invalidation_before
            && self.view.borrow().broken.is_none()
        {
            Some(result)
        } else {
            None
        }
    }
    /// Reads conversation pages from a committed read-only snapshot of an idle dormant agent
    /// without waking its OS thread, creating a `-wal` file, or replaying its journal and books.
    /// Returns `None` if the agent is awake, opening, missing metadata, needs a first-time helper
    /// chat mark, or wakes concurrently while reading (falling back cleanly to the live actor).
    pub(in crate::agent) async fn read_dormant_log<T: Send + 'static>(
        &self,
        which: Which,
        read: impl FnOnce(
            &dyn clarp_ports::log::AgentLog,
            &clarp_actor::DormantLogMeta,
            u64,
            Which,
        ) -> Result<T, ActorError>
        + Send
        + 'static,
    ) -> Option<T> {
        let (view, engine, dir, codecs, meta) = {
            let view = self.view.borrow().clone();
            if view.broken.is_some()
                || view.glanced
                || view.status.live.is_some()
                || !view.status.waiting.is_empty()
            {
                return None;
            }
            let slot = self.slot.lock().unwrap_or_else(PoisonError::into_inner);
            let ChannelState::Dormant(dormant) = &*slot else {
                return None;
            };
            let meta = dormant.dormant_log.as_ref()?;
            if which.is_helper_chat() && !meta.helper_chat_marked {
                return None;
            }
            (
                view,
                dormant.setup.engine.clone(),
                dormant.setup.profile.dir.clone(),
                dormant.setup.codecs.clone(),
                meta.clone(),
            )
        };
        let head_revision = view.status.head_revision;
        let effective_which = if matches!(which, Which::Chat { .. }) {
            which.of_helper(which.is_helper_chat() || meta.helper_chat_marked)
        } else {
            which
        };
        let result = crate::packed::run_heavy(move || {
            let log = engine.read_committed(&dir, codecs).ok()?;
            read(&*log, &meta, head_revision, effective_which).ok()
        })
        .await
        .flatten()?;
        if self.is_dormant() && Arc::ptr_eq(&self.view(), &view) {
            Some(result)
        } else {
            None
        }
    }

    /// Returns a cache stamp when this agent's committed conversation tail is uniquely determined
    /// by `(conversation_id, head_revision)` with no live in-memory drafts, so fleet-wide scans
    /// like `GET /agent-conversations` can skip reopening unchanged `log.db` files.
    pub(crate) fn pair_cache_stamp(&self, conversation_id: &str) -> Option<PairCacheStamp> {
        let view = self.view.borrow().clone();
        if view.broken.is_some() || view.glanced {
            return None;
        }
        if self.is_dormant() {
            if view.status.live.is_some() {
                return None;
            }
            return Some(PairCacheStamp {
                conversation_id: conversation_id.to_owned(),
                head_revision: view.status.head_revision,
            });
        }
        let (_, snapshot) = self.committed_log.load();
        let snapshot = snapshot?;
        if snapshot.has_drafts || snapshot.head_revision != view.status.head_revision {
            return None;
        }
        Some(PairCacheStamp {
            conversation_id: conversation_id.to_owned(),
            head_revision: snapshot.head_revision,
        })
    }

    pub async fn tail(&self, limit: usize, which: Which) -> Result<Page, Unavailable> {
        if let Some(read) = self
            .read_glance(move |actor, _| actor.tail_of(limit, actor.chat_read(which)))
            .await
        {
            return read;
        }
        if let Some(page) = self
            .read_dormant_log(which, move |log, meta, head, eff| {
                clarp_actor::dormant_tail(log, meta, head, limit, eff)
            })
            .await
        {
            return Ok(page);
        }
        if let Some(page) = self
            .read_awake_log(which, true, move |log, meta, head, eff| {
                clarp_actor::dormant_tail(log, meta, head, limit, eff)
            })
            .await
        {
            return Ok(page);
        }
        self.ask(|answer| Ask::Tail {
            limit,
            which,
            answer,
        })
        .await
    }

    /// Reads the tail of a chat only if it is already awake or has read-only dormant metadata.
    /// Never spawns an agent worker thread (used by fleet-wide scans like `GET /agent-conversations`).
    pub async fn tail_without_waking(&self, limit: usize, which: Which) -> Option<Page> {
        if let Some(read) = self
            .read_glance(move |actor, _| actor.tail_of(limit, actor.chat_read(which)))
            .await
        {
            return read.ok();
        }
        if let Some(page) = self
            .read_dormant_log(which, move |log, meta, head, eff| {
                clarp_actor::dormant_tail(log, meta, head, limit, eff)
            })
            .await
        {
            return Some(page);
        }
        if let Some(page) = self
            .read_awake_log(which, true, move |log, meta, head, eff| {
                clarp_actor::dormant_tail(log, meta, head, limit, eff)
            })
            .await
        {
            return Some(page);
        }
        if self.is_dormant() {
            return None;
        }
        self.ask(|answer| Ask::Tail {
            limit,
            which,
            answer,
        })
        .await
        .ok()
    }

    pub async fn after(
        &self,
        revision: u64,
        limit: usize,
        which: Which,
    ) -> Result<Page, Unavailable> {
        if let Some(read) = self
            .read_glance(move |actor, _| actor.after_of(revision, limit, actor.chat_read(which)))
            .await
        {
            return read;
        }
        if let Some(page) = self
            .read_dormant_log(which, move |log, meta, head, eff| {
                clarp_actor::dormant_after(log, meta, head, revision, limit, eff)
            })
            .await
        {
            return Ok(page);
        }
        if let Some(page) = self
            .read_awake_log(which, true, move |log, meta, head, eff| {
                clarp_actor::dormant_after(log, meta, head, revision, limit, eff)
            })
            .await
        {
            return Ok(page);
        }
        self.ask(|answer| Ask::After {
            revision,
            limit,
            which,
            answer,
        })
        .await
    }

    pub async fn before(
        &self,
        id: String,
        limit: usize,
        which: Which,
    ) -> Result<Option<Page>, Unavailable> {
        let asked = id.clone();
        if let Some(read) = self
            .read_glance(move |actor, _| actor.before_of(&asked, limit, actor.chat_read(which)))
            .await
        {
            return read;
        }
        let dormant_id = id.clone();
        if let Some(page) = self
            .read_dormant_log(which, move |log, meta, head, eff| {
                clarp_actor::dormant_before(log, meta, head, &dormant_id, limit, eff)
            })
            .await
        {
            return Ok(page);
        }
        let awake_id = id.clone();
        if let Some(page) = self
            .read_awake_log(which, false, move |log, meta, head, eff| {
                clarp_actor::dormant_before(log, meta, head, &awake_id, limit, eff)
            })
            .await
        {
            return Ok(page);
        }
        self.ask(|answer| Ask::Before {
            id,
            limit,
            which,
            answer,
        })
        .await
    }

    /// Sets the agent's own label for what it is busy with beyond its turns.
    pub async fn label(&self, text: String) -> Result<(), Unavailable> {
        self.ask(|answer| Ask::Label { text, answer }).await
    }

    /// Takes back the agent's label that outlived its time, if it is still the one set at
    /// `set_at_ms`. Answers whether it was taken back.
    pub async fn retire_label(&self, set_at_ms: i64) -> Result<bool, Unavailable> {
        self.ask(|answer| Ask::RetireLabel { set_at_ms, answer })
            .await
    }

    /// Asks something of one of the agent's background jobs.
    pub async fn job(
        &self,
        command: JobCommand,
    ) -> Result<Result<JobChange, JobRefusal>, Unavailable> {
        self.job_with_origin(command, None).await
    }

    pub async fn job_with_origin(
        &self,
        command: JobCommand,
        origin: Option<clarp_kernel::provider_tasks::RegistrationOrigin>,
    ) -> Result<Result<JobChange, JobRefusal>, Unavailable> {
        self.ask(|answer| Ask::Job {
            command,
            origin,
            answer,
        })
        .await
    }

    pub async fn job_record(&self, id: String) -> Result<Option<Job>, Unavailable> {
        let dormant_hit = {
            let view = self.view.borrow().clone();
            if view.broken.is_none() && !view.glanced && self.is_dormant() {
                view.jobs.iter().find(|job| job.id == id).cloned()
            } else {
                None
            }
        };
        if let Some(job) = dormant_hit {
            return Ok(Some(job));
        }
        self.ask(|answer| Ask::JobRecord { id, answer }).await
    }
    pub async fn job_timeline(
        &self,
        id: String,
        limit: usize,
    ) -> Result<Vec<JobRecord>, Unavailable> {
        self.ask(|answer| Ask::JobTimeline { id, limit, answer })
            .await
    }

    /// One thing of the agent's conversation, by its id. `None`: there is no such thing.
    pub async fn goal_events(
        &self,
        plan: String,
        after: i64,
        limit: usize,
    ) -> Result<(Vec<clarp_kernel::goals::ledger::Event>, bool), Unavailable> {
        self.ask(|answer| Ask::GoalEvents {
            plan,
            after,
            limit,
            answer,
        })
        .await
    }

    /// The keeper's first page and bounded starting cursor come from one actor ask.
    pub async fn keeper_events(
        &self,
        plan: String,
        after: i64,
    ) -> Result<(i64, Vec<clarp_kernel::goals::ledger::Event>, bool), Unavailable> {
        self.ask(|answer| Ask::KeeperEvents {
            plan,
            after,
            answer,
        })
        .await
    }

    pub async fn row(&self, id: String) -> Result<Option<Versioned>, Unavailable> {
        let asked = id.clone();
        if let Some(read) = self.read_glance(move |actor, _| actor.row(&asked)).await {
            return read;
        }
        self.ask(|answer| Ask::Row { id, answer }).await
    }

    /// The delivery of the user sends of a page (send_delivery_state): the page's rows with
    /// theirs, and the fields of the answer, as the query asks.
    pub async fn delivery(
        &self,
        mut turns: Vec<Value>,
        query: clarp_kernel::delivery::Query,
        scope: clarp_kernel::delivery::Scope,
    ) -> Result<(Vec<Value>, serde_json::Map<String, Value>), Unavailable> {
        if self.view.borrow().broken.as_deref() == Some(OPENING) {
            let (glanced, asked, scoped) = (turns.clone(), query.clone(), scope.clone());
            if let Some(read) = self
                .read_glance(move |actor, _| {
                    let mut turns = glanced;
                    let top = actor.delivery(&mut turns, &asked, &scoped);
                    Ok((turns, top))
                })
                .await
            {
                return read;
            }
        }
        let dormant_delivery = {
            let view = self.view.borrow().clone();
            if view.broken.is_none()
                && !view.glanced
                && view.status.live.is_none()
                && view.status.waiting.is_empty()
            {
                let slot = self.slot.lock().unwrap_or_else(PoisonError::into_inner);
                match &*slot {
                    ChannelState::Dormant(dormant) => Some((
                        dormant.setup.record.agent_id.clone(),
                        view.status.stop_generation,
                    )),
                    _ => None,
                }
            } else {
                None
            }
        };
        if let Some((agent_id, stop_generation)) = dormant_delivery {
            let top = clarp_actor::dormant_delivery(
                &agent_id,
                stop_generation,
                &mut turns,
                &query,
                &scope,
            );
            return Ok((turns, top));
        }
        if self.accepting_work().is_ok() {
            let view = self.view.borrow().clone();
            if view.broken.is_none()
                && !view.glanced
                && let (_, Some(snapshot)) = self.committed_log.load()
                && snapshot.delivery.complete
                && (query.since.is_none()
                    || query.since == Some(0)
                    || query.bootstrap
                    || snapshot.delivery.head == 0)
            {
                let feed = SnapshotFeed {
                    snapshot: &snapshot.delivery,
                };
                let top = clarp_kernel::delivery::answer(&feed, &scope, &mut turns, &query, |trace| {
                    snapshot.delivery.by_trace.get(trace).cloned()
                });
                return Ok((turns, top));
            }
        }
        self.ask(|answer| Ask::Delivery {
            turns,
            query,
            scope,
            answer,
        })
        .await
    }

    /// The revision the agent's conversation had at a time: what is newer than it
    /// ([`Self::after`]) is what was written after that time.
    pub async fn revision_at(&self, ts_ms: i64) -> Result<u64, Unavailable> {
        self.ask(|answer| Ask::RevisionAt { ts_ms, answer }).await
    }

}
