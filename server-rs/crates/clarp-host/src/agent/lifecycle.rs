//! The life of an agent's thread: its boot (from a kept view or its log), its loop, going
//! dormant when idle, and opening its actor again.

use super::*;

impl Worker {
    pub(super) fn try_boot_from_cached_view(self, rx: &mpsc::Receiver<Ask>) -> FastBoot {
        let can_fast_park = active_idle_retire().is_some()
            && self.setup.engine.name() == "sqlite"
            && self.setup.record.archived_at_ms.is_none()
            && self.setup.record.backend != clarp_backend::LEGACY_AGY
            && !crate::agent_transit::holds_mailbox(&self.setup.record.agent_id)
            && !self
                .setup
                .delegation_rejoin
                .has_principal(&self.setup.record.agent_id);
        if !can_fast_park {
            return FastBoot::Miss(Box::new(self));
        }
        let now_ms = self.now_ms();
        let Some(LoadedBootView {
            view,
            dormant_log,
            experience_quiet_since_ms,
        }) = load_boot_view(&self.setup, now_ms)
        else {
            return FastBoot::Miss(Box::new(self));
        };
        let route = self.route.clone();
        let mut open = route.blocking_lock();
        if !*open {
            if let Some(desk) = crate::accepted::shared()
                && !desk.waiting(&self.setup.record.agent_id).is_empty()
            {
                drop(open);
                return FastBoot::Miss(Box::new(self));
            }
            *open = true;
        }
        drop(open);
        count_requests_for(&self.setup.record, &self.setup.hub, &view.books, now_ms);
        let prior_broken = self.view.borrow().broken.is_some();
        self.view.send_replace(view);
        if prior_broken {
            self.setup
                .hub
                .availability_moved(&self.setup.record.agent_id);
        }
        let close = self.close.clone();
        let slot_arc = self.slot.clone();
        let close_state = close.lock();
        if *close_state != Closing::Open {
            drop(close_state);
            return FastBoot::Spawn(Box::new(self), None);
        }
        let mut slot = slot_arc.lock().unwrap_or_else(PoisonError::into_inner);
        match rx.try_recv() {
            Ok(ask) => {
                drop(slot);
                drop(close_state);
                return FastBoot::Spawn(Box::new(self), Some(Box::new(ask)));
            }
            Err(mpsc::TryRecvError::Disconnected) => {
                drop(slot);
                drop(close_state);
                return FastBoot::Parked;
            }
            Err(mpsc::TryRecvError::Empty) => {}
        }
        if !matches!(*slot, ChannelState::Running(_)) {
            drop(slot);
            drop(close_state);
            return FastBoot::Spawn(Box::new(self), None);
        }
        let Self { setup, view, .. } = self;
        *slot = ChannelState::Dormant(Box::new(Dormant {
            setup,
            view_tx: view,
            books: None,
            dormant_log,
            experience_quiet_since_ms,
        }));
        drop(slot);
        drop(close_state);
        FastBoot::Parked
    }

    pub(super) fn boot_open_uncached(mut self, rx: mpsc::Receiver<Ask>, warm_budget: &AtomicUsize) {
        // Direct writable open on the bounded boot pool avoids 3x SQLite opens per agent
        // (read-only glance -> RW open -> pending-FD reopen) and 257-way thread contention.
        self.glance_read = true;
        self.glance.set(None);
        let thread = self.thread_name();
        let opened = {
            let _held = crate::held::Held::new(&thread, "its opening");
            self.open()
        };
        if let Err(why) = opened {
            eprintln!(
                "clarp-host: agent {} cannot be opened: {why}",
                self.setup.record.session
            );
            self.show_broken(&why);
            self.spawn_worker(rx, Some(why), None);
            return;
        }
        self.idle_retire_at = idle_retire_for(&self.setup.record);
        let has_active_timers = self.check_active_timers();
        let should_park = self.can_retire_idle(has_active_timers)
            && (self.setup.record.is_janitor || !take_warm_slot(warm_budget));
        // Retain Arc-shared `BooksSnapshot` only for unpaused recently-active heavy
        // non-janitor agents (active within 12h and `last_seq >= 15,000`) so hot heavy agents
        // wake in <2ms while older or paused heavy agents release their RecorderState/JobBook.
        if should_park {
            let keep_books = self.keep_dormant_books();
            match self.try_retire_to_dormant(&rx, false, keep_books) {
                Ok(()) => return,
                Err(boxed) => {
                    let (stay, pending_ask) = *boxed;
                    stay.spawn_worker(rx, None, pending_ask);
                    return;
                }
            }
        }
        self.spawn_worker(rx, None, None);
    }

    pub(super) fn spawn_worker(
        self,
        rx: mpsc::Receiver<Ask>,
        initial_broken: Option<String>,
        initial_ask: Option<Ask>,
    ) {
        let name = format!("agent-{}", self.setup.record.session);
        let slot = self.slot.clone();
        let close = self.close.clone();
        let spawned = std::thread::Builder::new()
            .name(name)
            .spawn(move || self.run_loop(&rx, initial_broken, initial_ask));
        if let Err(error) = spawned {
            eprintln!("clarp-host: an agent's thread could not be started: {error}");
            let mut state = close.lock();
            *slot.lock().unwrap_or_else(PoisonError::into_inner) = ChannelState::Closed;
            *state = Closing::Closed;
            close.changed.notify_all();
        }
    }

    /// Read-only check for any pending worker timer right after opening at boot.
    pub(super) fn check_active_timers(&self) -> bool {
        if self.transcript_due.is_some()
            || self.stall.due.is_some()
            || self.native.folder_look.is_some()
            || self.provider_requested
            || self.provider_retry_at.is_some()
        {
            return true;
        }
        let Some(actor) = self.actor.as_ref() else {
            return true;
        };
        let has_jobs = actor.jobs().active().next().is_some();
        let has_goals = actor.moved().is_none()
            && actor
                .goals()
                .next_due()
                .is_some_and(|due| due > self.goals_looked_at);
        let has_requests = actor.artifacts().next_expiry().is_some()
            || (actor.moved().is_none() && actor.artifacts().next_hold().is_some());
        let has_provider_final = self.setup.record.backend == "claude"
            && actor
                .provider_sessions()
                .any(|(_, session)| session.final_read.is_some());
        has_jobs
            || has_goals
            || has_requests
            || has_provider_final
            || actor.retry_at().is_some()
            || actor.linger_due_at().is_some()
            || actor.shown_due_ms().is_some()
    }

    pub(super) fn run(self, rx: &mpsc::Receiver<Ask>) {
        self.run_loop(rx, None, None);
    }

    pub(super) fn run_loop(
        mut self,
        rx: &mpsc::Receiver<Ask>,
        initial_broken: Option<String>,
        initial_ask: Option<Ask>,
    ) {
        let mut wait = REOPEN_FIRST;
        let mut mailbox = Mailbox::default();
        if let Some(ask) = initial_ask {
            mailbox.buffered.push_back(ask);
        }
        if let Some(why) = initial_broken {
            if !refuse_for(rx, wait, &why, &mut |record| self.amended(record)) {
                return;
            }
            wait = (wait * 2).min(REOPEN_MOST);
        }
        // How the journal names this thread when one request holds it long.
        let thread = self.thread_name();
        loop {
            if self.actor.is_none() {
                // Wait for any in-flight dormant hygiene compaction to finish before reading or
                // opening `log.db`. Because `slot` is already `Running`, no new compaction starts.
                drop(
                    self.log_maintenance
                        .lock()
                        .unwrap_or_else(PoisonError::into_inner),
                );
            }
            if self.actor.is_none() && !self.glance_read {
                self.glance_read = true;
                // Said as a slow hold of its thread is said, in the one line, with how long each
                // of its steps took, once it is decided (issue 935).
                let began = Instant::now();
                let steps = self.glance();
                let held = began.elapsed();
                if held >= crate::held::SLOW {
                    eprintln!(
                        "clarp-host: {thread} was held {} ms by its glance (steps, ms: {})",
                        held.as_millis(),
                        steps.said()
                    );
                }
            }
            if self.actor.is_none() {
                let opened = {
                    let _held = crate::held::Held::new(&thread, "its opening");
                    self.open()
                };
                match opened {
                    Ok(()) => wait = REOPEN_FIRST,
                    Err(why) => {
                        eprintln!(
                            "clarp-host: agent {} cannot be opened: {why}",
                            self.setup.record.session
                        );
                        self.show_broken(&why);
                        if !refuse_for(rx, wait, &why, &mut |record| self.amended(record)) {
                            return;
                        }
                        wait = (wait * 2).min(REOPEN_MOST);
                        continue;
                    }
                }
            }
            // An agent with running jobs wakes on its own now and then to look after them.
            let has_jobs = self
                .actor
                .as_ref()
                .is_some_and(|actor| actor.jobs().active().next().is_some());
            let jobs_due = has_jobs.then(|| self.jobs_checked + self.setup.jobs_checked_every);
            // And an agent with a goal that is due later wakes for that.
            let goals_due = self
                .actor
                .as_ref()
                .filter(|actor| actor.moved().is_none())
                .and_then(|actor| actor.goals().next_due())
                .filter(|due| *due > self.goals_looked_at)
                .map(|due| {
                    let wait = u64::try_from(due - self.now_ms()).unwrap_or(0);
                    Instant::now() + Duration::from_millis(wait)
                });
            // And an agent with a request that runs out wakes to close it, and one with a held
            // answer to tell it (not once it moved away: nothing is told there any more).
            let requests_due = self
                .actor
                .as_ref()
                .and_then(|actor| {
                    let held = actor
                        .moved()
                        .is_none()
                        .then(|| actor.artifacts().next_hold())
                        .flatten();
                    actor
                        .artifacts()
                        .next_expiry()
                        .into_iter()
                        .chain(held)
                        .min()
                })
                .map(|due| {
                    let wait = u64::try_from(due - self.now_ms()).unwrap_or(0);
                    Instant::now() + Duration::from_millis(wait)
                });
            // And an agent whose goal waits for its folder to be back looks at it again.
            let folder_due = self.native.folder_look;
            // And an agent whose turn waits for its next attempt wakes to start it.
            let retry_due = self.actor.as_ref().and_then(Actor::retry_at).map(|due| {
                let wait = u64::try_from(due - self.now_ms()).unwrap_or(0);
                Instant::now() + Duration::from_millis(wait)
            });
            // And an agent whose last turn's process runs on after the turn wakes to stop it,
            // or to go on without it.
            let linger_due = self
                .actor
                .as_ref()
                .and_then(Actor::linger_due_at)
                .map(|due| {
                    let wait = u64::try_from(due - self.now_ms()).unwrap_or(0);
                    Instant::now() + Duration::from_millis(wait)
                });
            // And an agent whose turn holds something back from those who watch it (a text
            // that grows, lines a tool prints) wakes to send it.
            let shown_due = self
                .actor
                .as_ref()
                .and_then(Actor::shown_due_ms)
                .map(|due| {
                    let wait = u64::try_from(due - self.now_ms()).unwrap_or(0);
                    Instant::now() + Duration::from_millis(wait)
                });
            let helper_due = self.helper_due();
            let stall_due = self.stall.due.and_then(|due| {
                let wait = u64::try_from(due.saturating_sub(self.now_ms())).unwrap_or(0);
                Instant::now().checked_add(Duration::from_millis(wait))
            });
            let has_active_timers = helper_due.is_some()
                || self.transcript_due.is_some()
                || jobs_due.is_some()
                || goals_due.is_some()
                || requests_due.is_some()
                || retry_due.is_some()
                || linger_due.is_some()
                || shown_due.is_some()
                || stall_due.is_some()
                || folder_due.is_some();
            let retire_due = self
                .can_retire_idle(has_active_timers)
                .then_some(self.idle_retire_at)
                .flatten();
            let due = [
                helper_due,
                self.transcript_due,
                jobs_due,
                goals_due,
                requests_due,
                retry_due,
                linger_due,
                shown_due,
                stall_due,
                folder_due,
                retire_due,
            ]
            .into_iter()
            .flatten()
            .min();
            let resolved = self
                .actor
                .as_ref()
                .is_some_and(|actor| actor.selected_takeover().is_none());
            let queued = if resolved {
                self.takeover_wait.pop_front()
            } else {
                None
            };
            let request = if queued.is_none()
                && mailbox.is_empty()
                && retire_due.is_some_and(|at| at <= Instant::now())
                && self.can_retire_idle(has_active_timers)
            {
                let keep_books = self.keep_dormant_books();
                match self.try_retire_to_dormant(rx, true, keep_books) {
                    Ok(()) => return,
                    Err(boxed) => match *boxed {
                        (stay, Some(pending)) => {
                            self = stay;
                            Ok(pending)
                        }
                        (stay, None) => {
                            self = stay;
                            mailbox.next(rx, due, Instant::now())
                        }
                    },
                }
            } else {
                queued.map_or_else(|| mailbox.next(rx, due, Instant::now()), Ok)
            };
            let ask = match request {
                Ok(ask) => ask,
                Err(RecvTimeoutError::Timeout) => {
                    let _held = crate::held::Held::new(&thread, "its timed work");
                    let now = Instant::now();
                    if self.transcript_due.is_some_and(|due| due <= now) {
                        self.tell_transcript();
                    }
                    let mut looked = Ok(());
                    if jobs_due.is_some_and(|due| due <= now) {
                        looked = self.check_jobs();
                    }
                    if looked.is_ok() && goals_due.is_some_and(|due| due <= now) {
                        looked = self.check_goals();
                    }
                    if looked.is_ok() && requests_due.is_some_and(|due| due <= now) {
                        looked = self.settle_requests();
                    }
                    if looked.is_ok() && retry_due.is_some_and(|due| due <= now) {
                        looked = self.retry_turn();
                    }
                    if looked.is_ok() && linger_due.is_some_and(|due| due <= now) {
                        looked = self.end_lingering();
                    }
                    if looked.is_ok() && stall_due.is_some_and(|due| due <= now) {
                        looked = self.check_stall();
                    }
                    if looked.is_ok() && folder_due.is_some_and(|due| due <= now) {
                        self.native.folder_look = None;
                        looked = self.advance_native_goal();
                    }
                    if let Err(error) = looked {
                        eprintln!(
                            "clarp-host: agent {} failed and is opened again: {error}",
                            self.setup.record.session
                        );
                        self.actor = None;
                    }
                    if shown_due.is_some_and(|due| due <= now) {
                        let now_ms = self.now_ms();
                        if let Some(actor) = self.actor.as_mut() {
                            actor.shown_due(now_ms);
                        }
                    }
                    self.tell_shown();
                    self.steer_when_can();
                    continue;
                }
                Err(RecvTimeoutError::Disconnected) => return,
            };
            let _held = crate::held::Held::new(&thread, ask.kind());
            if let Ask::Close(closed) = ask {
                // The agent is gone: the pool of its tool's accounts does not wait for its
                // turn, and does not take it up.
                if let (Some(pool), Some(_)) = (self.setup.pool(), self.pooled) {
                    pool.disowned(&self.setup.record.agent_id);
                }
                self.actor = None;
                *self.slot.lock().unwrap_or_else(PoisonError::into_inner) = ChannelState::Closed;
                drop(closed);
                return;
            }
            let resets_idle = ask.resets_idle_retire();
            if matches!(&ask, Ask::SpoolChanged) {
                mailbox.drain_matching(rx, |pending| matches!(pending, Ask::SpoolChanged));
            }
            // Whatever happened may have left a goal's owner resting, or ended what a goal
            // waits for.
            let speech_before = self
                .playback_to_mirror
                .as_ref()
                .map(|_| self.speech.clone());
            if let Err(error) = self.handle(ask).and_then(|()| {
                let _held = crate::held::Held::new(&thread, "its goals after a request");
                self.check_goals().and_then(|()| self.advance_native_goal())
            }) {
                eprintln!(
                    "clarp-host: agent {} failed and is opened again: {error}",
                    self.setup.record.session
                );
                self.actor = None;
            }
            if resets_idle {
                self.idle_retire_at = idle_retire_for(&self.setup.record);
            }
            self.tell_shown();
            self.steer_when_can();
            if self.playback_to_mirror.is_some()
                && speech_before.is_none_or(|before| !Arc::ptr_eq(&before, &self.speech))
            {
                self.keep_playback_mirror();
            }
        }
    }

    /// Whether this worker has no live work or pending timers, so its OS thread and
    /// SQLite log handle can be released back into [`ChannelState::Dormant`].
    pub(super) fn can_retire_idle(&self, has_active_timers: bool) -> bool {
        let is_archived = self.setup.record.archived_at_ms.is_some();
        if !is_archived
            && (active_idle_retire().is_none()
                || has_active_timers
                || !self.steer_pending.is_empty()
                || self.followups.is_some()
                || self.pooled.is_some())
        {
            return false;
        }
        if self.terminals > 0
            || self.held.is_some()
            || self.behind_terminal.is_some()
            || !self.takeover_wait.is_empty()
            || self.transcript_due.is_some()
            || self.native.is_busy()
            || self.muse.is_busy()
            || self.historical_reading
            || self.playback_to_mirror.is_some()
        {
            return false;
        }
        let Some(actor) = self.actor.as_ref() else {
            return false;
        };
        let status = actor.status();
        status.live.is_none()
            && (status.waiting.is_empty() || status.paused)
            && actor.jobs().active().next().is_none()
            && actor.retry_at().is_none()
            && actor.linger_due_at().is_none()
            && actor.selected_takeover().is_none()
            && !actor.fork_runs()
            && (is_archived || !actor.speech().has_active())
    }

    pub(super) fn keep_dormant_books(&self) -> bool {
        let Some(actor) = self.actor.as_ref() else {
            return false;
        };
        should_keep_dormant_books(
            self.setup.record.is_janitor,
            self.setup.record.archived_at_ms.is_some(),
            actor.status().paused,
            actor.last_seq(),
            self.newest.as_ref().map(|row| row.ts_ms),
            self.now_ms(),
        )
    }

    /// Atomically parks an idle worker back into [`ChannelState::Dormant`], respecting
    /// the global `close -> slot` lock order and draining any concurrently enqueued request.
    /// - `Ok(())`: retired cleanly; caller must return and end the thread.
    /// - `Err((self, Some(ask)))`: a concurrent ask arrived in `rx`; caller keeps running and handles it.
    /// - `Err((self, None))`: retirement was skipped (closing in progress or slot already closed).
    pub(super) fn try_retire_to_dormant(
        mut self,
        rx: &mpsc::Receiver<Ask>,
        prune_cursors: bool,
        keep_books: bool,
    ) -> Result<(), Box<(Self, Option<Ask>)>> {
        // Prune obsolete historical spool & provider-job cursors before taking the retirement
        // locks (no disk I/O under locks) so `log.db` stays compact and `last_seq()` remains
        // unchanged. Skipped on boot-time parking so startup remains read-only for idle agents.
        if prune_cursors && let Some(actor) = self.actor.as_mut() {
            let _ = actor.prune_obsolete_cursors();
        }
        // Compute a sound lower bound for empty experience windows before locking `close -> slot`
        // so periodic `experience_watch` sweeps never wake long-idle dormant agents.
        let now_ms = self.now_ms();
        let experience_quiet_since_ms = self.actor.as_ref().map(|actor| {
            const QUIET_PROBE_MS: i64 = 24 * 60 * 60 * 1_000;
            let probe_since = now_ms.saturating_sub(QUIET_PROBE_MS);
            let view = self.view.borrow();
            let looks_quiet_24h = view.last_real_message_ms < probe_since
                && view.team_activity_ms < probe_since
                && view.latest_turn_start < probe_since
                && view
                    .status
                    .completed_at_ms
                    .is_none_or(|at| at < probe_since)
                && view
                    .status
                    .last
                    .as_ref()
                    .is_none_or(|last| last.ended_at_ms < probe_since);
            if looks_quiet_24h
                && let Ok(window) = actor.experience_window(probe_since, now_ms)
                && window.reads.is_empty()
                && window.failed == 0
            {
                probe_since
            } else {
                now_ms
            }
        });
        // For SQLite logs during idle/archive retirement (never boot-time parking), drop the
        // actor's sole writer connection off-locks and run superseded-key + consolidated-goal
        // compaction plus legacy auto_vacuum migration / incremental_vacuum reclamation. Keeping a
        // `BooksSnapshot` lets the rare concurrent-Ask abort reopen the actor in <2ms without
        // replaying `log.db`.
        let mut compacted_snapshot: Option<clarp_actor::BooksSnapshot> = None;
        let mut compacted_dormant_log: Option<clarp_actor::DormantLogMeta> = None;
        if prune_cursors
            && self.setup.engine.name() == "sqlite"
            && self
                .actor
                .as_ref()
                .is_some_and(|actor| actor.last_seq() > 0)
        {
            if let Some(actor) = self.actor.as_ref() {
                compacted_snapshot = Some(actor.snapshot_books());
                compacted_dormant_log = Some(actor.dormant_log_meta());
            }
            self.actor = None;
            if let Some(snapshot) = compacted_snapshot.as_ref() {
                let mut goal_snapshot: Option<clarp_kernel::goals::GoalBookSnapshot> = None;
                let _ = clarp_store_sqlite::compact_log(
                    &self.setup.profile.dir,
                    &self.setup.codecs,
                    clarp_store_sqlite::CompactLogSpec {
                        expected_last_seq: snapshot.last_seq(),
                        superseded_kinds: clarp_actor::log_compaction::SUPERSEDED_KEYED_KINDS,
                        consolidated_kind: Some(
                            clarp_actor::log_compaction::CONSOLIDATED_GOAL_KIND,
                        ),
                    },
                    |key, touches_max| {
                        let goals =
                            goal_snapshot.get_or_insert_with(|| snapshot.goals().to_snapshot());
                        clarp_actor::log_compaction::build_goal_compaction_bodies(
                            goals,
                            key,
                            touches_max,
                        )
                        .map(|opt| {
                            opt.map(|bodies| clarp_store_sqlite::ConsolidatedKeyPayload {
                                consolidated_body: bodies.consolidated,
                                noop_tail_body: bodies.noop_tail,
                            })
                        })
                        .map_err(|e| clarp_ports::log::LogError::Storage(e.to_string()))
                    },
                );
            }
        }
        let close = self.close.clone();
        let slot_arc = self.slot.clone();
        let close_state = close.lock();
        if *close_state != Closing::Open {
            drop(close_state);
            if let Some(snapshot) = compacted_snapshot {
                self.restore_actor_from_compaction(snapshot);
            }
            return Err(Box::new((self, None)));
        }
        let mut slot = slot_arc.lock().unwrap_or_else(PoisonError::into_inner);
        match rx.try_recv() {
            Ok(ask) => {
                drop(slot);
                drop(close_state);
                if let Some(snapshot) = compacted_snapshot {
                    self.restore_actor_from_compaction(snapshot);
                }
                return Err(Box::new((self, Some(ask))));
            }
            Err(mpsc::TryRecvError::Disconnected) => {
                drop(slot);
                drop(close_state);
                return Ok(());
            }
            Err(mpsc::TryRecvError::Empty) => {}
        }
        if !matches!(*slot, ChannelState::Running(_)) {
            drop(slot);
            drop(close_state);
            if let Some(snapshot) = compacted_snapshot {
                self.restore_actor_from_compaction(snapshot);
            }
            return Err(Box::new((self, None)));
        }
        if let (Some(pool), Some(_)) = (self.setup.pool(), self.pooled) {
            pool.disowned(&self.setup.record.agent_id);
        }
        // Keep a lightweight BooksSnapshot for recently-used active agents so waking them is
        // instantaneous (<2ms, zero log replay); boot-parked and archived agents release all memory.
        let books = if keep_books && self.setup.record.archived_at_ms.is_none() {
            compacted_snapshot.or_else(|| self.actor.as_ref().map(Actor::snapshot_books))
        } else {
            None
        };
        let dormant_log =
            compacted_dormant_log.or_else(|| self.actor.as_ref().map(Actor::dormant_log_meta));
        // Replace the published `View`'s `GoalBook` with its slimmed dormant projection so bulky
        // historical goal histories and working document bodies return to the OS while parked.
        let parked_view = {
            let current = self.view.borrow().clone();
            let slim_goals = current.books.goals.to_dormant_slim();
            if slim_goals != current.books.goals {
                let mut next = (*current).clone();
                next.books = Arc::new(Books {
                    artifacts: current.books.artifacts.clone(),
                    goals: slim_goals,
                    media: current.books.media.clone(),
                });
                let next = Arc::new(next);
                self.view.send_replace(next.clone());
                next
            } else {
                current
            }
        };
        let persist_meta = (self.setup.engine.name() == "sqlite"
            && self.setup.record.archived_at_ms.is_none()
            && self.setup.record.backend != clarp_backend::LEGACY_AGY
            && !crate::agent_transit::holds_mailbox(&self.setup.record.agent_id)
            && !self
                .setup
                .delegation_rejoin
                .has_principal(&self.setup.record.agent_id))
        .then(|| {
            (
                self.setup.profile.dir.clone(),
                self.setup.record.backend.clone(),
                self.setup.record.conversation_id.clone(),
                self.setup.record.cwd.clone(),
                self.setup.record.is_janitor,
                self.setup.profile.hides_coordination,
                parked_view,
                dormant_log.clone(),
            )
        });
        // Drop the actor (and its SQLite log handle) before releasing the slot lock so a
        // subsequent wake never contends with the closing connection.
        self.actor = None;
        self.setup.profile.told = None;
        let Self { setup, view, .. } = self;
        *slot = ChannelState::Dormant(Box::new(Dormant {
            setup,
            view_tx: view,
            books,
            dormant_log,
            experience_quiet_since_ms,
        }));
        drop(slot);
        drop(close_state);
        if let Some((
            dir,
            backend,
            conversation_id,
            cwd,
            is_janitor,
            hides_coordination,
            view,
            dormant_log,
        )) = persist_meta
        {
            persist_boot_view(
                &dir,
                &backend,
                &conversation_id,
                &cwd,
                is_janitor,
                hides_coordination,
                &view,
                dormant_log,
                experience_quiet_since_ms,
            );
        }
        Ok(())
    }

    /// Reopens the actor from its pre-compaction [`clarp_actor::BooksSnapshot`] when a concurrent
    /// request or close aborts dormant retirement after `compact_log` closed the SQLite handle.
    pub(super) fn restore_actor_from_compaction(&mut self, snapshot: clarp_actor::BooksSnapshot) {
        let Ok(log) = self
            .setup
            .engine
            .open(&self.setup.profile.dir, self.setup.codecs.clone())
        else {
            return;
        };
        let telling = self.setup.telling.clone();
        let teams = self
            .setup
            .teams
            .clone()
            .map(|teams| teams as Arc<dyn clarp_actor::teams::Runtime>);
        let launch_defaults: Option<clarp_actor::LaunchDefaults> = if !self.setup.record.bound() {
            Some(Box::new(move |backend| telling.launch_defaults(backend)))
        } else {
            None
        };
        let legacy_agy = self.setup.record.backend == clarp_backend::LEGACY_AGY;
        let doing_transit =
            legacy_agy || crate::agent_transit::holds_mailbox(&self.setup.record.agent_id);
        let now = self.now_ms();
        let opened = if log.last_seq().ok() == Some(snapshot.last_seq()) {
            Actor::open_from_snapshot(
                snapshot,
                self.setup.profile.clone(),
                self.setup.backend.clone(),
                log,
                now,
                teams,
                launch_defaults,
                doing_transit,
            )
        } else {
            Actor::open_with_teams(
                self.setup.profile.clone(),
                self.setup.backend.clone(),
                log,
                now,
                teams,
                launch_defaults,
                doing_transit,
            )
        };
        if let Ok((mut actor, _)) = opened {
            if let Some(pool) = self.setup.pool() {
                actor.pooled(pool.of(&self.setup.record.agent_id, None));
            }
            self.actor = Some(actor);
        }
    }

    /// How the journal names this thread when something holds it long.
    pub(super) fn thread_name(&self) -> String {
        format!("the thread of agent {}", self.setup.record.session)
    }

    /// Reads one window of the live turn's spool: what the turn's live view shows of it (its
    /// rows, the turn's end) is sent as soon as it is in the log, and what follows from it (the
    /// next turn it starts) is done after that. Answers what is left to do and to tell of the
    /// window, the agent's state with the rest, once that next turn is what the actor follows,
    /// and whether the spool may hold more (issue 831).
    pub(super) fn spool_step(&mut self) -> Result<(Outputs, bool), ActorError> {
        let mut out = Outputs::default();
        loop {
            let now = self.now_ms();
            let Some(actor) = self.actor.as_mut() else {
                return Ok((out, false));
            };
            let (step, stepped) = actor.spool_step(now)?;
            out.absorb(step);
            match stepped {
                clarp_actor::Stepped::Wrote => {
                    let thread = self.thread_name();
                    let _held = crate::held::Held::new(&thread, "a window's showing");
                    self.tell_shown();
                }
                clarp_actor::Stepped::More => return Ok((out, true)),
                clarp_actor::Stepped::Done => return Ok((out, false)),
            }
        }
    }

    /// Sends those who watch the agent what its turn has to show since they were last sent
    /// something: after everything that was asked of the agent, and after every time it
    /// woke on its own.
    pub(super) fn tell_shown(&mut self) {
        let now = self.now_ms();
        let view = self.view.borrow().clone();
        // Whether the running turn can take a message of the owner's now (issue 867), on the
        // same terms as a send offers one to it: a tool that steers on its input always, a
        // lane's tool while the owner's setting runs its chat turns there.
        let offered = match self.setup.backend.steers() {
            clarp_backend::Steers::Stdin => true,
            clarp_backend::Steers::No => false,
            clarp_backend::Steers::Words => {
                let live = view.status.live.as_ref().map(|live| live.turn);
                let asks = self
                    .actor
                    .as_ref()
                    .is_some_and(Actor::steering_needs_the_lane_setting);
                match (live, self.lane_word) {
                    (Some(turn), Some((read_for, on))) if read_for == turn => on,
                    (Some(turn), _) if asks => {
                        let on = self.chat_lane();
                        self.lane_word = Some((turn, on));
                        on
                    }
                    _ => false,
                }
            }
        };
        let Some(actor) = self.actor.as_mut() else {
            return;
        };
        actor.tell_steerable(offered, now);
        let trace = view
            .status
            .live
            .as_ref()
            .and_then(|live| live.trace_id.as_deref());
        for event in actor.take_shown(now) {
            self.setup
                .hub
                .show(event, now, trace.zip(view.working.as_ref()));
        }
        // Whether the owner's word would wait follows whether the turn takes it now, which
        // moves without the status (issue 918): the row and its event are told of it.
        if view.broken.is_none() && self.owner_waits() != view.owner_waits {
            self.publish_view();
            self.setup
                .hub
                .availability_moved(&self.setup.record.agent_id);
        }
    }

    pub(super) fn helper_due(&mut self) -> Option<Instant> {
        if self.setup.record.backend != "claude" {
            return None;
        }
        let now_ms = self.now_ms();
        let actor = self.actor.as_mut()?;
        let (live, session) = actor.helper_context();
        let now = Instant::now();
        let helper_due = self.helper_clock.due(live, now);
        if let Some(retry) = self.provider_retry_at.take()
            && retry > now
        {
            self.provider_retry_at = Some(retry);
            return Some(retry);
        }
        self.helper_source.as_ref()?;
        let session = session
            .or_else(|| {
                actor
                    .provider_session(&self.setup.profile.conversation_id)
                    .map(|_| self.setup.profile.conversation_id.as_str())
            })?
            .to_owned();
        let attempt = actor.provider_attempt();
        let newest = actor
            .provider_session(&session)
            .and_then(|s| s.newest_owner());
        if newest.is_some() && newest != attempt {
            let root = crate::past::projects(&crate::config::home());
            if crate::helper_source::boundary(&root, &self.setup.record.cwd, &session)
                .ok()
                .is_none_or(|identity| {
                    actor
                        .provider_boundary(&session, None, identity, now_ms)
                        .is_err()
                })
            {
                let retry = now + Duration::from_secs(1);
                self.provider_retry_at = Some(retry);
                return Some(retry);
            }
        }
        let saved = actor.provider_session(&session);
        let due = if saved.is_some_and(|s| s.final_read.is_some()) || self.provider_requested {
            now
        } else {
            helper_due?
        };
        if due > now {
            return Some(due);
        }
        let mut visit = saved.map_or_else(
            || clarp_kernel::provider_tasks::Session::default().visit(session.clone()),
            |s| s.visit(session.clone()),
        );
        if visit.bound_at == 0 {
            visit.bound_at = match actor.first_provider_binding(&session) {
                Ok(Some(time)) => time,
                Ok(None) => now_ms,
                Err(_) => return Some(now + Duration::from_secs(1)),
            };
        }
        let helpers = helper_due.is_some_and(|t| t <= now)
            && actor.track_helpers(&mut self.helper_rows).unwrap_or(false);
        if helper_due.is_some_and(|t| t <= now) {
            self.helper_clock.started(now);
        }
        self.provider_requested = false;
        let session = session.to_owned();
        let cwd = self.setup.record.cwd.clone();
        let owner = (cwd.clone(), session.clone());
        if self.helper_owner.as_ref() != Some(&owner) {
            self.helper_source = Some(Default::default());
            self.helper_owner = Some(owner);
        }
        let mut source = self.helper_source.take()?;
        let missed = if !live && self.helper_rows.needs_receipt() {
            actor.status().last.as_ref().map(|last| last.id.0)
        } else {
            None
        };
        let at = now_ms;
        let mut request = crate::helper_source::ProviderRead {
            helpers,
            parent: helpers && (self.helper_rows.has_imported || missed.is_some()),
            visit,
        };
        let generation = self.helper_generation;
        let tx = self.tx.clone();
        self.setup.runtime.spawn_blocking(move || {
            let root = crate::past::projects(&crate::config::home());
            let result = source.read_visit(&root, &cwd, &mut request, at);
            let complete = result.is_ok() && request.visit.eof;
            let more_helpers = result.is_ok() && request.parent && !complete;
            let provider = result.is_ok().then_some(request.visit);
            let changed = result.unwrap_or(false);
            if missed.is_some() && complete {
                source.recovered_through = missed;
            }
            let _ = tx.send(Ask::HelperRead {
                source,
                provider,
                more_helpers,
                cwd,
                session,
                generation,
                changed: changed || missed.is_some(),
            });
        });
        None
    }

    /// A runner hint never interrupts an active read of the same transcript.
    pub(super) fn visit_idle_provider(&mut self, native: String) {
        let Some(actor) = self.actor.as_ref() else {
            return;
        };
        let (live, current) = actor.helper_context();
        if self.setup.record.backend == "claude" && current == Some(&native) {
            if !live {
                self.provider_requested = true;
            }
            return;
        }
        let Some(binding) = actor.provider_session(&native) else {
            return;
        };
        if self.historical_reading {
            return;
        }
        self.historical_reading = true;
        let mut source = self.historical_sources.remove(&native).unwrap_or_default();
        let mut request = crate::helper_source::ProviderRead {
            helpers: false,
            parent: false,
            visit: binding.visit(native),
        };
        let cwd = if binding.cwd.is_empty() {
            self.setup.record.cwd.clone()
        } else {
            binding.cwd.clone()
        };
        let generation = self.helper_generation;
        let tx = self.tx.clone();
        let now = self.now_ms();
        self.setup.runtime.spawn_blocking(move || {
            let root = crate::past::projects(&crate::config::home());
            let visit = source
                .read_visit(&root, &cwd, &mut request, now)
                .ok()
                .map(|_| request.visit);
            let _ = tx.send(Ask::HistoricalRead {
                source,
                visit,
                generation,
            });
        });
    }

    pub(super) fn now_ms(&self) -> i64 {
        self.setup.clock.now_ms()
    }

    /// Takes the agent as the fleet now has it. Its next turn runs with the model and the
    /// effort it now has, and its tool is told who the agent now is; a turn that runs keeps
    /// what it was started with.
    pub(super) fn amended(&mut self, record: AgentRecord) {
        let was_archived = self.setup.record.archived_at_ms.is_some();
        let now_archived = record.archived_at_ms.is_some();
        let (reopen, model, effort, told) = apply_record_to_setup(&mut self.setup, record);
        if let Some(actor) = self.actor.as_mut() {
            actor.retune(model, effort);
            actor.retell(told);
        }
        if reopen {
            self.actor = None;
            self.glanced_books = None;
        }
        if now_archived && !was_archived {
            // Freshly archived: retire the worker thread as soon as no active work remains.
            self.idle_retire_at = Some(Instant::now());
        } else if !now_archived {
            self.idle_retire_at = idle_retire_for(&self.setup.record);
        }
    }

    pub(super) fn open(&mut self) -> Result<(), String> {
        self.helper_rows = Default::default();
        self.helper_source = Some(Default::default());
        self.helper_clock = Default::default();
        self.provider_requested = false;
        self.historical_reading = false;
        self.historical_sources.clear();
        self.helper_owner = None;
        self.helper_generation += 1;
        self.helper_change_session = None;
        // Compute fresh telling clauses lazily on open rather than eagerly for every dormant
        // agent at fleet load time.
        self.setup.profile.told = Some(self.setup.telling.of(&self.setup.record));
        let log = self
            .setup
            .engine
            .open(&self.setup.profile.dir, self.setup.codecs.clone())
            .map_err(|error| error.to_string())?;
        let telling = self.setup.telling.clone();
        let legacy_agy = self.setup.record.backend == clarp_backend::LEGACY_AGY;
        let teams = self
            .setup
            .teams
            .clone()
            .map(|teams| teams as Arc<dyn clarp_actor::teams::Runtime>);
        // An agent bound to a provider of its own takes no default of the Host's: the
        // machine's models are not its provider's, and Codex takes its home's own.
        let launch_defaults: Option<clarp_actor::LaunchDefaults> = if !self.setup.record.bound() {
            Some(Box::new(move |backend| telling.launch_defaults(backend)))
        } else {
            None
        };
        let snapshot = self
            .glanced_books
            .take()
            .filter(|snap| log.last_seq().ok() == Some(snap.last_seq()));
        let used_snapshot = snapshot.is_some();
        let (mut actor, mut out) = match snapshot {
            Some(snapshot) => Actor::open_from_snapshot(
                snapshot,
                self.setup.profile.clone(),
                self.setup.backend.clone(),
                log,
                self.now_ms(),
                teams,
                launch_defaults,
                legacy_agy,
            ),
            None => Actor::open_with_teams(
                self.setup.profile.clone(),
                self.setup.backend.clone(),
                log,
                self.now_ms(),
                teams,
                launch_defaults,
                legacy_agy,
            ),
        }
        .map_err(|error| error.to_string())?;
        // The agent's log changed its tool, and its record still says the tool it changed
        // from: the Host stopped between the two writes. The log is what the agent runs on.
        if let Some((from, to)) = actor.changed_tool()
            && from == self.setup.record.backend
            && to != from
            && let Some(backend) = clarp_backend::by_id(&to)
        {
            eprintln!(
                "clarp-host: agent {} runs on {to}, as its log says (its record said {from})",
                self.setup.record.session
            );
            let selection = actor.changed_tool_selection().cloned();
            drop(actor);
            let (model, effort) = selection.map_or_else(
                || {
                    let effort = Some(self.setup.record.effort.clone())
                        .filter(|effort| clarp_backend::efforts(&to).contains(&effort.as_str()))
                        .unwrap_or_default();
                    (String::new(), effort)
                },
                |selection| (selection.model, selection.effort),
            );
            self.adopt_tool(backend, &to, &model, &effort);
            return self.open();
        }
        // A re-open in this process must keep an active Transit fenced. Otherwise the
        // journal's waiting messages can safely go on using the recorded backend.
        let doing_transit =
            legacy_agy || crate::agent_transit::holds_mailbox(&self.setup.record.agent_id);
        out.absorb(
            actor
                .hold_for_transit(doing_transit, self.now_ms())
                .map_err(|error| error.to_string())?,
        );
        self.setup
            .delegation_rejoin
            .reconcile(&mut actor, self.now_ms());
        if self.setup.record.backend == "claude" {
            // No jobs view escapes this rejoin until every ended attempt's
            // final byte boundary has been consumed and its tasks reconciled.
            let current = actor.provider_attempt();
            let recovering: Vec<_> = actor
                .provider_sessions()
                .filter(|(_, s)| {
                    s.final_read.is_some()
                        || s.newest_owner().is_some() && s.newest_owner() != current
                })
                .map(|(id, _)| id.clone())
                .collect();
            let root = crate::past::projects(&crate::config::home());
            for session in recovering {
                let mut source = crate::helper_source::HelperSource::default();
                if actor
                    .provider_session(&session)
                    .and_then(|s| s.newest_owner())
                    .is_some_and(|t| Some(t) != current)
                {
                    let boundary =
                        crate::helper_source::boundary(&root, &self.setup.record.cwd, &session)
                            .map_err(|e| e.to_string())?;
                    actor
                        .provider_boundary(&session, None, boundary, self.now_ms())
                        .map_err(|e| e.to_string())?;
                }
                while let Some(saved) = actor
                    .provider_session(&session)
                    .filter(|s| s.final_read.is_some())
                {
                    let now = self.now_ms();
                    let mut read = crate::helper_source::ProviderRead {
                        helpers: false,
                        parent: false,
                        visit: clarp_kernel::provider_tasks::Visit {
                            native: session.clone(),
                            expected: saved.revision,
                            cursor: saved.cursor.clone(),
                            bound_at: saved.bound_at,
                            owner: saved.owner,
                            final_read: saved.final_read.clone(),
                            actions: Vec::new(),
                            eof: false,
                        },
                    };
                    source
                        .read_visit(&root, &self.setup.record.cwd, &mut read, now)
                        .map_err(|e| e.to_string())?;

                    let changes = actor
                        .apply_provider_visit(read.visit, now, || self.setup.revisions.next(now))
                        .map_err(|e| e.to_string())?;
                    out.changed.jobs |= changes.changed.jobs;
                }
            }
        }
        self.native.record = actor.native_goal().map_err(|error| error.to_string())?;
        self.actor = Some(actor);
        self.stall = Stall::default();
        if let (Some(pool), Some(actor)) = (self.setup.pool(), self.actor.as_mut()) {
            actor.pooled(pool.of(&self.setup.record.agent_id, None));
            // A turn that waited for an account when the Host last stopped waits on, in
            // the recovery it waited in: the pool asks the selector for it and takes it up.
            if !actor.transit_resume_pending()
                && let Some((turn, since)) = actor.waits_for_an_account()
            {
                let agent = self.setup.record.agent_id.clone();
                let model = actor.turn_model().unwrap_or_default();
                let resets = actor.waits_until_reset();
                pool.carried_turn(
                    since,
                    &agent,
                    turn,
                    &model,
                    actor.parked_for_its_plan(),
                    resets,
                );
                self.pooled = Some(turn);
            }
        }
        // What the agent is doing when it is opened is not news: a client that connects is
        // told to look at everything anyway. What follows from opening it is.
        self.told = self.actor.as_ref().map(Actor::status);

        // Nor are the jobs it has: only what changes from here on is told.
        self.jobs_told.clear();
        if let Some(actor) = self.actor.as_mut() {
            actor.take_job_events();
        }
        let reuse_glance = used_snapshot
            && !out.changed.conversation
            && !out.changed.status
            && self.glanced.is_some()
            && self.glanced == self.told
            && self.now_ms().saturating_sub(self.glanced_at_ms) < 10_000;
        if !reuse_glance {
            self.update_previews();
            self.ended = self.last_end();
            self.finished = self.last_finished();
        }
        // Nor are its artifacts: only what changes from here on is told. How many of its
        // requests wait for the user is counted from the start.
        self.refresh_books(true);
        self.artifacts_told = self
            .books
            .artifacts
            .artifacts()
            .map(|artifact| (artifact.artifact_id.clone(), told_artifact(artifact)))
            .collect();
        self.count_requests(self.now_ms());
        self.read_speech();
        // What was kept for it while it was opened is taken first, in the order it was kept,
        // before anything of its mailbox (issue 935).
        let route = self.route.clone();
        let mut open = route.blocking_lock();
        let taken = if *open {
            Vec::new()
        } else {
            match self.take_accepted() {
                Ok(taken) => {
                    *open = true;
                    taken
                }
                // Not open: the agent is opened again, as after any failed opening, and takes
                // what stays kept again first, in its order (what it took already is had once),
                // before anything of its mailbox.
                Err(error) => {
                    self.actor = None;
                    return Err(error.to_string());
                }
            }
        };
        drop(open);
        self.publish_view();
        // Its own view is out: what is asked of it is answered by it from now on.
        // Closing the overlapping read-only glance connection leaves its FD parked in SQLite's
        // POSIX pending-close queue until the writer releases its inode lock once.
        let closed_glance = self.glance.set(None);
        if closed_glance && let Some(actor) = self.actor.as_mut() {
            let _ = actor.reclaim_pending_fds();
        }
        // Only now is what was kept let go: until its own view was out, a reader was answered
        // from its glance and what was kept, and a send it took is in its log, its queue or both
        // only from here. Kept a moment longer is had once at a next opening; let go sooner, a
        // reader would have found it in neither (an app takes that for a send deleted).
        // Not waited for: the store's writer may be held by a keep that waits for the disk, and
        // this agent answers from now on. Until it is let go, a next opening has it once.
        if let Some(desk) = crate::accepted::shared()
            && !taken.is_empty()
        {
            desk.let_go(&self.setup.record.agent_id, taken);
        }
        self.after(out);
        self.tell_glanced();
        self.watch_native();
        self.reconcile_native();
        self.advance_native_goal()
            .map_err(|error| error.to_string())?;
        // An answer that was given and not yet told when the Host went away is told now.
        self.settle_requests().map_err(|error| error.to_string())?;
        Ok(())
    }
}
