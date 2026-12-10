//! Idle-retirement to dormant state and restoration from compaction snapshots.

use super::super::*;

impl Worker {
    /// Whether this worker has no live work or pending timers, so its OS thread and
    /// SQLite log handle can be released back into [`ChannelState::Dormant`].
    pub(in crate::agent) fn can_retire_idle(&self, has_active_timers: bool) -> bool {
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

    pub(in crate::agent) fn keep_dormant_books(&self) -> bool {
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
    pub(in crate::agent) fn try_retire_to_dormant(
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
            self.clear_committed_log();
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
        self.clear_committed_log();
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
    pub(in crate::agent) fn restore_actor_from_compaction(&mut self, snapshot: clarp_actor::BooksSnapshot) {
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
            self.publish_committed_log();
        }
    }

}
