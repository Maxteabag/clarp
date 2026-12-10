//! The life of an agent's thread: its boot (from a kept view or its log), its loop, going
//! dormant when idle, and opening its actor again.

use super::*;
mod dormant;
mod spool;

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
                        self.clear_committed_log();
                        self.actor = None;
                    }
                    if shown_due.is_some_and(|due| due <= now) {
                        let now_ms = self.now_ms();
                        if let Some(actor) = self.actor.as_mut() {
                            actor.shown_due(now_ms);
                        }
                    }
                    self.sync_committed_log();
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
                self.clear_committed_log();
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
                self.clear_committed_log();
                self.actor = None;
            }
            self.sync_committed_log();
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

}
