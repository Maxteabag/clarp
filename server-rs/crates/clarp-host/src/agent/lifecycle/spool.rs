//! Worker spool stepping, helper polling, idle provider visits, record amendment, and opening.

use super::super::*;

impl Worker {
    /// How the journal names this thread when something holds it long.
    pub(in crate::agent) fn thread_name(&self) -> String {
        format!("the thread of agent {}", self.setup.record.session)
    }

    /// Reads one window of the live turn's spool: what the turn's live view shows of it (its
    /// rows, the turn's end) is sent as soon as it is in the log, and what follows from it (the
    /// next turn it starts) is done after that. Answers what is left to do and to tell of the
    /// window, the agent's state with the rest, once that next turn is what the actor follows,
    /// and whether the spool may hold more (issue 831).
    pub(in crate::agent) fn spool_step(&mut self) -> Result<(Outputs, bool), ActorError> {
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
    pub(in crate::agent) fn tell_shown(&mut self) {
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

    pub(in crate::agent) fn helper_due(&mut self) -> Option<Instant> {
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
    pub(in crate::agent) fn visit_idle_provider(&mut self, native: String) {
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

    pub(in crate::agent) fn now_ms(&self) -> i64 {
        self.setup.clock.now_ms()
    }

    /// Takes the agent as the fleet now has it. Its next turn runs with the model and the
    /// effort it now has, and its tool is told who the agent now is; a turn that runs keeps
    /// what it was started with.
    pub(in crate::agent) fn amended(&mut self, record: AgentRecord) {
        let was_archived = self.setup.record.archived_at_ms.is_some();
        let now_archived = record.archived_at_ms.is_some();
        let (reopen, model, effort, told) = apply_record_to_setup(&mut self.setup, record);
        if let Some(actor) = self.actor.as_mut() {
            actor.retune(model, effort);
            actor.retell(told);
        }
        if reopen {
            self.clear_committed_log();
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

    pub(in crate::agent) fn open(&mut self) -> Result<(), String> {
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
        self.sync_committed_log();
        Ok(())
    }
}
