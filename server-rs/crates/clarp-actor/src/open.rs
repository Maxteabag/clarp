//! Actor startup, log replay, snapshots, and dormant log readers.

use super::*;

/// Replayed journal and book state captured during [`Actor::glance_with_snapshot`] so
/// [`Actor::open_from_snapshot`] can skip a second full replay when the log tail has not moved.
#[derive(Clone)]
pub struct BooksSnapshot {
    recorder: RecorderState,
    jobs: JobBook,
    provider_sessions: std::collections::BTreeMap<String, clarp_kernel::provider_tasks::Session>,
    goals: GoalBook,
    older_imports: std::collections::BTreeMap<String, i64>,
    artifacts: ArtifactBook,
    media: MediaBook,
    speech: SpeechBook,
    delegation: Option<delegation::Binding>,
    primed: Option<PrimedSession>,
}

impl BooksSnapshot {
    /// The log tail position this snapshot was built from.
    pub fn last_seq(&self) -> Seq {
        self.recorder.last_seq()
    }

    /// The captured goal book state for off-lock compaction during dormant retirement.
    pub fn goals(&self) -> &GoalBook {
        &self.goals
    }
}

/// Lightweight conversation metadata persisted alongside an idle agent's boot view so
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
struct BookKindCursor {
    kind: u16,
    after: Seq,
    page: std::vec::IntoIter<Item>,
    head: Option<Item>,
    done: bool,
}

impl BookKindCursor {
    pub(super) fn open(log: &dyn AgentLog, kind: u16) -> Result<Self, ActorError> {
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

    pub(super) fn advance(&mut self, log: &dyn AgentLog) -> Result<(), ActorError> {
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

    pub(super) fn peek_seq(&self) -> Option<Seq> {
        self.head.as_ref().map(|item| item.seq)
    }

    pub(super) fn take(&mut self, log: &dyn AgentLog) -> Result<Option<Item>, ActorError> {
        let item = self.head.take();
        if item.is_some() {
            self.advance(log)?;
        }
        Ok(item)
    }
}

/// Hands over every record of one kind that the log has, oldest first. Items of the same
/// range that a newer build wrote in a kind of its own are passed over.
pub(super) fn records<R: serde::de::DeserializeOwned>(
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
pub(super) fn record_item<R: serde::Serialize>(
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
pub(super) fn after_stop(record: &Record, stopped_at: Option<i64>) -> bool {
    !matches!(record.entry, Line::Shim(_)) && stopped_at.is_some_and(|at| record.t >= at)
}

pub(super) fn io_error(what: &Path, error: std::io::Error) -> ActorError {
    ActorError::Io(format!("{}: {error}", what.display()))
}

/// Writes a file so that it is there whole or not at all.
/// Used for ephemeral turn stdin files whose prompt is already durably committed in `log.db`,
/// so atomic rename publishes the complete file without an extra synchronous disk fsync per send.
pub(super) fn write_whole(path: &Path, bytes: &[u8]) -> Result<(), ActorError> {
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


impl Actor {
    /// Opens an agent from its log. A turn that was live is rejoined, or started if no shim ever
    /// took it; the actions say which.
    pub fn open(
        profile: Profile,
        backend: Arc<dyn Backend>,
        log: Box<dyn AgentLog>,
        now_ms: i64,
    ) -> Result<(Self, Outputs), ActorError> {
        Self::open_with_teams(profile, backend, log, now_ms, None, None, false)
    }

    pub fn open_with_teams(
        profile: Profile,
        backend: Arc<dyn Backend>,
        log: Box<dyn AgentLog>,
        now_ms: i64,
        teams: Option<Arc<dyn teams::Runtime>>,
        launch_defaults: Option<LaunchDefaults>,
        transit_held: bool,
    ) -> Result<(Self, Outputs), ActorError> {
        let (actor, older_imports) = Self::read_books(
            profile,
            backend,
            log,
            now_ms,
            teams,
            launch_defaults,
            &mut Phases::off(),
        )?;
        actor.finish_open(older_imports, now_ms, transit_held)
    }

    /// Opens an agent reusing a [`BooksSnapshot`] captured by [`Actor::glance_with_snapshot`]
    /// when the caller has verified that `log.last_seq()` still equals `snapshot.last_seq()`.
    #[allow(clippy::too_many_arguments)]
    pub fn open_from_snapshot(
        mut snapshot: BooksSnapshot,
        profile: Profile,
        backend: Arc<dyn Backend>,
        log: Box<dyn AgentLog>,
        now_ms: i64,
        teams: Option<Arc<dyn teams::Runtime>>,
        launch_defaults: Option<LaunchDefaults>,
        transit_held: bool,
    ) -> Result<(Self, Outputs), ActorError> {
        snapshot.jobs.heard_at(now_ms);
        snapshot.speech.forget_before(now_ms - KEPT_FOR_MS);
        let recorder = Recorder::from_state(log, snapshot.recorder);
        let mut actor = Self::from_books(
            profile,
            backend,
            recorder,
            teams,
            launch_defaults,
            snapshot.jobs,
            snapshot.provider_sessions,
            snapshot.goals,
            snapshot.artifacts,
            snapshot.media,
            snapshot.speech,
            snapshot.delegation,
        );
        actor.primed = snapshot.primed;
        actor.finish_open(snapshot.older_imports, now_ms, transit_held)
    }

    /// Snapshots the actor's live journal and book state so a retiring idle worker can wake
    /// via [`Actor::open_from_snapshot`] without replaying its log when `last_seq()` matches.
    pub fn snapshot_books(&self) -> BooksSnapshot {
        BooksSnapshot {
            recorder: self.recorder.snapshot_state(),
            jobs: self.jobs.clone(),
            provider_sessions: self.provider_sessions.clone(),
            goals: self.goals.clone(),
            older_imports: std::collections::BTreeMap::new(),
            artifacts: self.artifacts.clone(),
            media: self.media.clone(),
            speech: self.speech.clone(),
            delegation: self.delegation.clone(),
            primed: self.primed.clone(),
        }
    }

    /// Captures the minimal read-only metadata needed to serve `/log` directly from a committed
    /// SQLite snapshot while this agent is parked in dormant state.
    pub fn dormant_log_meta(&self) -> DormantLogMeta {
        DormantLogMeta {
            floor: self.recorder.floor(),
            has_fork: self.fork.has_record(),
            helper_chat_marked: self.helper_chat_marked(),
            turn_sessions: self.recorder.turn_session_runs().clone(),
        }
    }

    /// Reclaims any deferred read-only file descriptors held in SQLite's pending-close queue
    /// after an overlapping glance connection closed.
    pub fn reclaim_pending_fds(&mut self) -> Result<(), ActorError> {
        self.recorder.log_mut().reclaim_pending_fds()?;
        Ok(())
    }

    /// Removes obsolete historical `SPOOL_CURSOR` rows and superseded empty-records
    /// `PROVIDER_JOBS` cursor checkpoints when no turn is live, preserving the newest 8 spool
    /// cursors, every provider job row with records, the newest provider cursor per native
    /// session, and leaving `last_seq()` unchanged. Bounded per call so even a large backlog
    /// drains smoothly across idle retirements without stalling I/O.
    pub fn prune_obsolete_cursors(&mut self) -> Result<usize, ActorError> {
        const MAX_PROVIDER_PRUNE_PER_PASS: usize = 50_000;
        if self.recorder.agent().live().is_some() {
            return Ok(0);
        }
        let mut removed = self.recorder.log_mut().prune_kind(kind::SPOOL_CURSOR, 8)?;
        let probe = self
            .recorder
            .log()
            .read_after(0, Kinds::only(kind::PROVIDER_JOBS), 65)?;
        if probe.len() > 64 {
            #[derive(serde::Deserialize)]
            struct ProviderCursorHeader {
                native: String,
                #[serde(default)]
                records: Vec<serde::de::IgnoredAny>,
            }
            let mut latest_empty: std::collections::HashMap<String, Seq> =
                std::collections::HashMap::new();
            let mut obsolete: Vec<Seq> = Vec::new();
            let mut after = 0;
            loop {
                let page = self.recorder.log().read_after(
                    after,
                    Kinds::only(kind::PROVIDER_JOBS),
                    BOOK_REPLAY_WINDOW,
                )?;
                let Some(last) = page.last() else { break };
                let done = page.len() < BOOK_REPLAY_WINDOW;
                after = last.seq;
                for item in page {
                    let Ok(header) = serde_json::from_slice::<ProviderCursorHeader>(&item.body)
                    else {
                        continue;
                    };
                    if header.records.is_empty() {
                        if let Some(prev) = latest_empty.insert(header.native, item.seq) {
                            obsolete.push(prev);
                        }
                    } else if let Some(prev) = latest_empty.remove(&header.native) {
                        obsolete.push(prev);
                    }
                    if obsolete.len() >= MAX_PROVIDER_PRUNE_PER_PASS {
                        break;
                    }
                }
                if done || obsolete.len() >= MAX_PROVIDER_PRUNE_PER_PASS {
                    break;
                }
            }
            if !obsolete.is_empty() {
                removed += self.recorder.log_mut().prune_seqs(&obsolete)?;
            }
        }
        Ok(removed)
    }

    pub(super) fn finish_open(
        mut self,
        older_imports: std::collections::BTreeMap<String, i64>,
        now_ms: i64,
        transit_held: bool,
    ) -> Result<(Self, Outputs), ActorError> {
        let actor = &mut self;
        // A recovered spool can finish a turn while opening. Fence its next
        // launch before reading that spool, not after the agent is open.
        actor.recorder.hold_for_transit(transit_held);
        actor.open_team_effects()?;
        actor.open_goal_ledger(now_ms)?;
        actor.recover_imported_accounts(older_imports, now_ms)?;
        // The goals' check-ins that the apps were shown as the user's words are sent again,
        // once, so that the apps show them as the Host's own (`conversation::resend`).
        let resent =
            conversation::resend::goal_wakes(actor.recorder.log(), actor.recorder.floor(), now_ms)?;
        if !resent.is_empty() {
            let mut batch = actor.recorder.batch();
            for item in resent {
                batch.item(item);
            }
            batch.commit()?;
        }
        actor.read_held()?;
        // A line an engine was speaking when the Host went: begun a moment ago, it waits
        // again; begun long ago, it is over. And one that waited for a Host that was away
        // too long is not spoken any more.
        let cut_off = actor.speech.after_a_restart(now_ms);
        actor.write_lines(&cut_off, now_ms)?;
        let mut out = Outputs::default();
        out.changed.speech = actor.speech.next().is_some();
        actor.read_turn_notes()?;
        // The process of the turn that ended last may still run: no turn is launched before
        // it is gone, the fork's held turn and the live turn included.
        actor.take_up_lingering(&mut out, now_ms);
        // The fork is taken up before the agent's own turn is rejoined: a turn of the user's
        // that was held for the fork's turn (never launched) is held again, not started
        // beside it.
        actor.fork_take_up(&mut out, now_ms)?;
        if let Some(mut recovered) = actor.recover_takeover(now_ms)? {
            recovered.changed.speech |= out.changed.speech;
            recovered.actions.splice(0..0, out.actions);
            actor.fork_restore(&mut recovered, now_ms)?;
            return Ok((self, recovered));
        }
        let live = match actor.recorder.agent().live() {
            Some(Turn::Starting(turn)) => Some((turn.id, turn.message_seq, turn.attempt, true)),
            Some(Turn::Running(turn)) => Some((turn.id, turn.message_seq, turn.attempt, false)),
            _ => None,
        };
        if let Some((turn, message_seq, attempt, starting)) = live {
            actor.rejoin(turn, message_seq, attempt, starting, &mut out, now_ms)?;
        }
        // A turn that waited for its next attempt still waits: no tool ran for it meanwhile.
        actor.hold_parked()?;
        // A compaction whose turn ended and whose outcome an actor before this one did not
        // write: it is said now, from how the turn ended.
        actor.say_owed_compaction()?;
        if let Some(settled) = actor.settle_moved_wait(now_ms)? {
            out.actions.extend(settled.actions);
            out.changed.status |= settled.changed.status;
            out.changed.queue |= settled.changed.queue;
            out.changed.conversation |= settled.changed.conversation;
        }
        // What the fork had waiting goes on, now that the agent's own turn is where it was.
        actor.fork_restore(&mut out, now_ms)?;
        Ok((self, out))
    }

    /// The agent as its log says it is at this moment, read and never written (issue 935): what
    /// a Host shows of an agent while its own thread still opens it. The same reads as
    /// [`Actor::open`]: its books, what its sends' delivery holds, and its live turn taken up
    /// from its spool as far as the log says it was read. None of the opening's repairs is made
    /// (a goal ledger installed, a resend, a line cut off, a turn rejoined or ended, a takeover
    /// recovered), no action is asked for, and no reply that was shown and not stored is
    /// answered: what it reads is what was committed. A log that cannot be written refuses any
    /// write that would slip through, and the glance is then not had. Each of its steps is
    /// timed in `phases`; one that fails is left under way there, as the step it stopped in.
    pub fn glance(
        profile: Profile,
        backend: Arc<dyn Backend>,
        log: Box<dyn AgentLog>,
        now_ms: i64,
        phases: &mut Phases,
    ) -> Result<Self, ActorError> {
        Self::glance_with_snapshot(profile, backend, log, now_ms, phases).map(|(actor, _)| actor)
    }

    /// Like [`Actor::glance`], also returning a [`BooksSnapshot`] of the replayed journal and
    /// books so a subsequent [`Actor::open_from_snapshot`] can avoid a redundant second replay.
    pub fn glance_with_snapshot(
        profile: Profile,
        backend: Arc<dyn Backend>,
        log: Box<dyn AgentLog>,
        now_ms: i64,
        phases: &mut Phases,
    ) -> Result<(Self, BooksSnapshot), ActorError> {
        let (mut actor, older_imports) =
            Self::read_books(profile, backend, log, now_ms, None, None, phases)?;
        let snapshot = BooksSnapshot {
            recorder: actor.recorder.snapshot_state(),
            jobs: actor.jobs.clone(),
            provider_sessions: actor.provider_sessions.clone(),
            goals: actor.goals.clone(),
            older_imports,
            artifacts: actor.artifacts.clone(),
            media: actor.media.clone(),
            speech: actor.speech.clone(),
            delegation: actor.delegation.clone(),
            primed: None,
        };
        phases.begin("held");
        actor.read_held()?;
        phases.begin("notes");
        actor.read_turn_notes()?;
        let live = match actor.recorder.agent().live() {
            Some(Turn::Starting(turn)) => Some((turn.id, turn.message_seq, turn.attempt)),
            Some(Turn::Running(turn)) => Some((turn.id, turn.message_seq, turn.attempt)),
            _ => None,
        };
        phases.begin("spool");
        if let Some((turn, message_seq, attempt)) = live
            && SpoolReader::new(actor.profile.spool_path_of(turn, attempt)).exists()
        {
            actor.take_up_spool(turn, message_seq, attempt, now_ms, true)?;
        }
        phases.begin("parked");
        actor.hold_parked()?;
        phases.end();
        Ok((actor, snapshot))
    }

    /// What the agent's log holds of it, read: its journal and its books. Nothing is written.
    /// Also the goals imported before bookkeeping whose accounts are still to be cached.
    pub(super) fn read_books(
        profile: Profile,
        backend: Arc<dyn Backend>,
        log: Box<dyn AgentLog>,
        now_ms: i64,
        teams: Option<Arc<dyn teams::Runtime>>,
        launch_defaults: Option<LaunchDefaults>,
        phases: &mut Phases,
    ) -> Result<(Self, std::collections::BTreeMap<String, i64>), ActorError> {
        phases.begin("recorder");
        let recorder = Recorder::open(log)?;
        if recorder.last_seq() == 0 {
            phases.end();
            let actor = Self::from_books(
                profile,
                backend,
                recorder,
                teams,
                launch_defaults,
                JobBook::new(),
                std::collections::BTreeMap::new(),
                GoalBook::new(),
                ArtifactBook::new(),
                MediaBook::new(),
                SpeechBook::new(),
                None,
            );
            return Ok((actor, std::collections::BTreeMap::new()));
        }
        phases.begin("jobs");
        let mut jobs = JobBook::new();
        let mut provider_sessions = std::collections::BTreeMap::new();
        // Scan PROVIDER_JOBS newest-first so superseded session cursor snapshots are skipped
        // without allocating, collecting only the sparse entries that carry JobRecords.
        let mut provider_batches: Vec<(Seq, Vec<JobRecord>)> = Vec::new();
        let mut pjob_before = Seq::MAX;
        loop {
            let page = recorder.log().read_before(
                pjob_before,
                Kinds::only(kind::PROVIDER_JOBS),
                BOOK_REPLAY_WINDOW,
            )?;
            let Some(oldest) = page.first() else {
                break;
            };
            let done = page.len() < BOOK_REPLAY_WINDOW;
            pjob_before = oldest.seq;
            for item in page.into_iter().rev() {
                let records = clarp_kernel::provider_tasks::replay_entry_newest_first(
                    &item.body,
                    &mut provider_sessions,
                )
                .map_err(|e| {
                    ActorError::Corrupt(format!("invalid job record at {}: {e}", item.seq))
                })?;
                if !records.is_empty() {
                    provider_batches.push((item.seq, records));
                }
            }
            if done {
                break;
            }
        }
        provider_batches.reverse();
        let mut provider_iter = provider_batches.into_iter().peekable();
        // Merge chronological kind::JOB items with the non-empty provider job record batches.
        let mut job_cursor = BookKindCursor::open(recorder.log(), kind::JOB)?;
        loop {
            match (
                job_cursor.peek_seq(),
                provider_iter.peek().map(|(seq, _)| *seq),
            ) {
                (Some(j_seq), Some(p_seq)) if p_seq < j_seq => {
                    if let Some((_, records)) = provider_iter.next() {
                        for record in records {
                            jobs.apply_owned(record);
                        }
                    }
                }
                (Some(_), _) => {
                    let Some(item) = job_cursor.take(recorder.log())? else {
                        break;
                    };
                    let record: JobRecord = serde_json::from_slice(&item.body).map_err(|e| {
                        ActorError::Corrupt(format!("invalid job record at {}: {e}", item.seq))
                    })?;
                    jobs.apply_owned(record);
                }
                (None, Some(_)) => {
                    if let Some((_, records)) = provider_iter.next() {
                        for record in records {
                            jobs.apply_owned(record);
                        }
                    }
                }
                (None, None) => break,
            }
        }
        // What the Host did not hear while it was away says nothing about the workers.
        jobs.heard_at(now_ms);
        phases.begin("goals");
        let mut goal_replay = GoalReplay::new();
        let mut goal_before = Seq::MAX;
        loop {
            let page = recorder.log().read_before(
                goal_before,
                Kinds::only(kind::GOAL),
                GOAL_REPLAY_WINDOW,
            )?;
            let Some(oldest) = page.first() else {
                break;
            };
            let done = page.len() < GOAL_REPLAY_WINDOW;
            goal_before = oldest.seq;
            for item in page.into_iter().rev() {
                let hint = item.key.as_deref().and_then(|k| k.strip_prefix("g-"));
                goal_replay
                    .feed_newest_first(item.seq, hint, &item.body)
                    .map_err(|error| {
                        ActorError::Corrupt(format!(
                            "log item {} is not the record its kind {} says: {error}",
                            item.seq,
                            kind::GOAL
                        ))
                    })?;
            }
            if done {
                break;
            }
        }
        let (mut goals, older_imports) = goal_replay.finish();
        goals.shrink_to_fit();
        phases.begin("artifacts");
        // ArtifactBook::apply_owned is pure last-write-wins per artifact_id: scan newest-first
        // and skip superseded revisions by key inside the store before blob decompression or JSON
        // parsing.
        let mut artifacts = ArtifactBook::new();
        let mut seen_artifact_keys: HashSet<String> = HashSet::new();
        let mut art_before = Seq::MAX;
        loop {
            let (page, scanned, oldest) = recorder.log().read_before_filtered(
                art_before,
                kind::ARTIFACT,
                ARTIFACT_REPLAY_WINDOW,
                &mut |key| match key {
                    Some(k) => {
                        if seen_artifact_keys.contains(k) {
                            false
                        } else {
                            seen_artifact_keys.insert(k.to_owned());
                            true
                        }
                    }
                    None => true,
                },
            )?;
            let Some(oldest_seq) = oldest else {
                break;
            };
            let done = scanned < ARTIFACT_REPLAY_WINDOW;
            art_before = oldest_seq;
            for item in page {
                let record: ArtifactRecord =
                    serde_json::from_slice(&item.body).map_err(|error| {
                        ActorError::Corrupt(format!(
                            "log item {} is not the record its kind {} says: {error}",
                            item.seq,
                            kind::ARTIFACT
                        ))
                    })?;
                if artifacts.any(&record.artifact.artifact_id).is_none() {
                    artifacts.apply_owned(record);
                }
            }
            if done {
                break;
            }
        }
        phases.begin("media");
        let mut media = MediaBook::new();
        records(
            recorder.log(),
            Kinds::only(kind::MEDIA),
            kind::MEDIA,
            |asset: Asset| {
                media.apply_owned(asset);
            },
        )?;
        media.shrink_to_fit();
        phases.begin("speech");
        let mut speech = SpeechBook::new();
        let mut speech_index = std::collections::HashMap::new();
        records(
            recorder.log(),
            Kinds::only(kind::LINE),
            kind::LINE,
            |line: Spoken| {
                speech.apply_replay(&mut speech_index, line);
            },
        )?;
        drop(speech_index);
        // What was over long ago is in the log and nowhere else.
        speech.forget_before(now_ms - KEPT_FOR_MS);
        phases.begin("delegation");
        let delegation = delegation::active(recorder.log())?;
        phases.end();
        let actor = Self::from_books(
            profile,
            backend,
            recorder,
            teams,
            launch_defaults,
            jobs,
            provider_sessions,
            goals,
            artifacts,
            media,
            speech,
            delegation,
        );
        Ok((actor, older_imports))
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) fn from_books(
        profile: Profile,
        backend: Arc<dyn Backend>,
        recorder: Recorder,
        teams: Option<Arc<dyn teams::Runtime>>,
        launch_defaults: Option<LaunchDefaults>,
        jobs: JobBook,
        provider_sessions: std::collections::BTreeMap<
            String,
            clarp_kernel::provider_tasks::Session,
        >,
        goals: GoalBook,
        artifacts: ArtifactBook,
        media: MediaBook,
        speech: SpeechBook,
        delegation: Option<delegation::Binding>,
    ) -> Self {
        // Those who watch a turn are shown its answers only once they are decided: what was
        // shown as an answer never turns into narration (issue 771).
        let shown = Hub::new(&profile.epoch, &profile.agent_id, &profile.session).growing();
        Self {
            launch_defaults,
            teams,
            team_effect_through: 0,
            delegation,
            listener_heartbeat: None,
            pool: None,
            stopped_for_pool: false,
            step_owes: None,
            held_for_an_account: false,
            for_its_model: false,
            network: None,
            refused: None,
            never_run: None,
            shown,
            shown_turn: None,
            shown_events: Vec::new(),
            steerable: false,
            profile,
            backend,
            recorder,
            imported_anchors: conversation::ImportedAnchors::default(),
            anchor_cache: conversation::AnchorCache::default(),
            jobs,
            provider_sessions,
            job_events: Vec::new(),
            goals,
            artifacts,
            media,
            speech,
            deliveries: deliveries::Deliveries::default(),
            live: None,
            unstored_changes: 0,
            shown_revision: 0,
            remembered: Remembered::default(),
            turn_notes: (0, 0),
            fork: fork::Lane::default(),
            lingering: None,
            primed: None,
        }
    }

    /// What the agent's state holds that its log says only in other words: what its last
    /// turns' ends say for its row, and the sends whose turn is not over, each one's names read
    /// from its message, once (a queue's length of reads).
    pub(super) fn read_held(&mut self) -> Result<(), ActorError> {
        self.remembered = self.remembered_in_log()?;
        let held: Vec<_> = self
            .recorder
            .agent()
            .deliveries()
            .sends()
            .cloned()
            .collect();
        for send in held {
            let names = self.send_names(send.message_seq)?;
            self.deliveries.changed(send, names);
        }
        Ok(())
    }

    /// The notes the live turn has left so far, for its end: read from its own items, never
    /// from the conversation before it.
    pub(super) fn read_turn_notes(&mut self) -> Result<(), ActorError> {
        let noting = match self.recorder.agent().live() {
            Some(Turn::Starting(turn)) => Some((turn.id, turn.message_seq)),
            Some(Turn::Running(turn)) => Some((turn.id, turn.message_seq)),
            Some(Turn::Parked(turn)) => Some((turn.id, turn.message_seq)),
            _ => None,
        };
        if let Some((turn, message_seq)) = noting {
            self.turn_notes = (turn.0, self.notes_since(turn, message_seq)?);
        }
        Ok(())
    }

    /// A turn that waited for its next attempt still waits: no tool ran for it meanwhile. It is
    /// held as live, from its message; nothing is written.
    pub(super) fn hold_parked(&mut self) -> Result<(), ActorError> {
        let actor = self;
        if let Some(Turn::Parked(parked)) = actor.recorder.agent().live() {
            let (turn, message_seq, attempt) = (parked.id, parked.message_seq, parked.attempts);
            let message = actor.message_at(message_seq)?;
            let in_call = opening_message(&message) || message.in_call();
            let latest = actor
                .recorder
                .agent()
                .gathered(turn)
                .last()
                .map(|one| actor.message_at(one.message_seq))
                .transpose()?;
            actor.live = Some(LiveTurn {
                steering: steering::State::default(),
                opening: opening_message(&message),
                launch_model: actor.launch_preferences(&message).model,
                turn,
                last_row: message.id.clone(),
                // The attempt that comes reads from the log what the turn has said.
                said: Unfollowed::default(),
                speak: message.speak,
                told_speech: message.speak,
                interpreter: actor
                    .backend
                    .interpreter(turn.0, &attempt_of(turn_name(&message.id), attempt)),
                client_id: message.told_id().to_string(),
                trace_id: together::reply_trace(&message, latest.as_ref()),
                message_id: message.id,
                origin: message.origin,
                sender_agent_id: message.sender.map(|sender| sender.agent_id),
                model: None,
                tokens: None,
                total: None,
                base: actor.total_before(turn)?,
                context: None,
                limits: None,
                compacted: None,
                gauge: actor.remembered.context_tokens,
                backend: actor.backend.id(),
                concluded: false,
                per_turn_cost: None,
                provider_usage: Vec::new(),
                cost: None,
                cost_before: actor.cost_before(turn)?,
                offset: 0,
                last_output_ms: None,
                drafts: Vec::new(),
                tools: Vec::new(),
                calls: Vec::new(),
                first_written: HashMap::new(),
                over: true,
                attempt,
                for_account: false,
                outside: None,
                stopped_by_shim: false,
                exit_signal: None,
                tool_count: 0,
                counted: HashSet::new(),
                came_done: 0,
                in_call,
                out_until_ms: None,
                answered: false,
                ended_at: None,
                primed_with: None,
            });
        }
        Ok(())
    }
}
