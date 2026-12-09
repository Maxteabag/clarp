//! What the apps are shown of an agent: its glance, its view, and the events of its changes.

use super::*;

impl Worker {
    /// Reads the agent from what its log committed, before its thread opens it (issue 935): its
    /// view is published from that reading, still being opened, and what is asked of it meanwhile
    /// is answered from it. Read on a connection that writes nothing ([`LogEngine::read_committed`])
    /// by the actor's own opening, without its repairs ([`Actor::glance`]). Where it cannot be
    /// read so, nothing is published and the agent is read once it is open, as before.
    pub(super) fn glance(&mut self) -> clarp_actor::Phases {
        // Each step timed on the monotonic clock (issue 935): said only with the line of a slow
        // glance, where the whole was all that was known.
        let mut phases = clarp_actor::Phases::default();
        let now = self.now_ms();
        phases.begin("open");
        let glanced = self
            .setup
            .engine
            .read_committed(&self.setup.profile.dir, self.setup.codecs.clone())
            .map_err(|error| error.to_string())
            .and_then(|log| {
                Actor::glance_with_snapshot(
                    self.setup.profile.clone(),
                    self.setup.backend.clone(),
                    log,
                    now,
                    &mut phases,
                )
                .map_err(|error| error.to_string())
            });
        let (actor, snapshot) = match glanced {
            Ok(pair) => pair,
            Err(why) => {
                // What it took is what it took until its read answered: not the look below.
                phases.stop();
                // Quietly: a new agent has no log yet, and the memory engine reads only through
                // its writer. Said where the log is there and could not be read, with the step it
                // stopped in.
                if self.setup.profile.dir.join("log.db").is_file() {
                    eprintln!(
                        "clarp-host: agent {} is read once it is open: {why} (its glance stopped \
                         in {})",
                        self.setup.record.session,
                        phases.under_way().unwrap_or("open")
                    );
                }
                self.glance.set(None);
                self.glanced_at_ms = 0;
                self.glanced_books = None;
                return phases;
            }
        };
        self.glanced_books = Some(snapshot);
        self.actor = Some(actor);
        phases.begin("previews");
        self.update_previews();
        phases.begin("ends");
        self.ended = self.last_end();
        self.finished = self.last_finished();
        phases.begin("books");
        self.refresh_books(true);
        if let Some(actor) = &self.actor {
            self.speech = Arc::new(actor.speech().clone());
            self.glanced = Some(actor.status());
            self.glanced_at_ms = now;
        }
        phases.begin("view");
        let view = self.view_as(Some(OPENING));
        // Its opening reads its lines again, and counts them where they are new to it.
        self.speech = Arc::default();
        phases.begin("publish");
        // The glance is there before its view says so: whoever sees the view finds it.
        if let Some(actor) = self.actor.take() {
            self.glance.set(Some(Arc::new(Glance {
                actor: Mutex::new(actor),
                clock: self.setup.clock.clone(),
            })));
        }
        if let Some(view) = view {
            self.view.send_replace(view);
        }
        phases.end();
        phases
    }

    /// Takes every send kept for the agent while it was opened (`crate::accepted`), in order,
    /// through its ordinary send, and answers where each was kept, to be let go once its log has
    /// it and its own view is out ([`Worker::open`]). One its log has
    /// already (kept again after a crash between the two) is had, and let go. A send its agent
    /// refuses is let go too, and said in the journal: its sender had its receipt.
    pub(super) fn take_accepted(&mut self) -> Result<Vec<String>, ActorError> {
        let Some(desk) = crate::accepted::shared() else {
            return Ok(Vec::new());
        };
        let agent_id = self.setup.record.agent_id.clone();
        let mut taken = Vec::new();
        for (key, accepted) in desk.waiting(&agent_id) {
            let while_busy = accepted
                .while_busy
                .as_deref()
                .and_then(clarp_kernel::while_busy::WhileBusy::named)
                .map_or(Busy::Unasked, Busy::Asked);
            let (answer, mut reply) = oneshot::channel();
            let mark = crate::accepted::mark(&accepted.message.id);
            self.handle(Ask::Send {
                reservation: None,
                message: accepted.message,
                admission: accepted.admission,
                marks: clarp_actor::Marks {
                    trace_named: accepted.trace_named,
                    ..clarp_actor::Marks::default()
                },
                while_busy,
                answer,
            })?;
            let now = self.now_ms();
            // Let go only once the agent's log has it: taken now, or had already. Anything else
            // leaves it kept, and this opening fails: it is taken at the next one, in its order,
            // never lost and never passed by what was kept after it.
            let sent = match reply.try_recv() {
                Ok(Ok(Ok(sent))) => sent,
                refused => {
                    let why = match refused {
                        Ok(Ok(Err(_))) => "its trace is another message's".to_string(),
                        Ok(Err(why)) => why.0,
                        _ => "the agent did not answer".to_string(),
                    };
                    return Err(ActorError::Io(format!(
                        "send {mark} kept for it was not taken, and stays kept: {why}"
                    )));
                }
            };
            taken.push(key);
            eprintln!(
                "clarp-host: send {mark} kept for agent {} was taken {} ms after it was kept \
                 (queued {}, again {})",
                self.setup.record.session,
                now - accepted.at_ms,
                sent.queued,
                sent.duplicate
            );
        }
        Ok(taken)
    }

    /// What its glance showed and its opening found otherwise is told: its state, and that its
    /// conversation changed. Nothing else of the opening is news.
    pub(super) fn tell_glanced(&mut self) {
        let Some(glanced) = self.glanced.take() else {
            return;
        };
        let Some(status) = self.actor.as_ref().map(Actor::status) else {
            return;
        };
        if glanced.head_revision != status.head_revision
            || glanced.backend_session != status.backend_session
        {
            self.tell_transcript();
        }
        if let Some(actor) = &self.actor
            && told_state(&glanced) != told_state(&status)
        {
            tell_work(
                &self.setup.hub,
                actor,
                &self.setup.record,
                &status,
                actor.backend_id(),
                (self.ended.as_ref(), self.stall.since),
                self.now_ms(),
            );
        }
    }

    /// Publishes the agent's view, which says it can answer.
    pub(super) fn publish_view(&self) {
        let prior_broken = self.view.borrow().broken.is_some();
        if let Some(view) = self.view_as(None) {
            self.view.send_replace(view);
            // An agent that was being opened can answer now (`availability`).
            if prior_broken {
                self.setup
                    .hub
                    .availability_moved(&self.setup.record.agent_id);
            }
        }
    }

    /// The agent's view as its actor has it: `broken` says why it cannot answer, `None` where it
    /// can. `None` without an actor.
    pub(super) fn view_as(&self, broken: Option<&str>) -> Option<Arc<View>> {
        let Some(actor) = &self.actor else {
            return None;
        };
        let shown_since = self.now_ms() - JOB_SHOWN_FOR_MS;
        let status = actor.status();
        let working = status
            .live
            .as_ref()
            .map(|live| working_with(actor, live, &self.setup.hub));
        use clarp_kernel::teams::runtime::routine;
        let prior = self.view.borrow().clone();
        let origin = status
            .live
            .as_ref()
            .map(|live| live.origin.name())
            .or_else(|| status.last.as_ref().map(|last| last.origin.name()));
        let state = wire::state_kind(&status);
        let at = if !origin.is_some_and(routine)
            && !matches!(state, clarp_protocol::events::AgentStateKind::Tool)
        {
            let observed = wire::state_since(&self.setup.record, &status);
            if prior.broken.is_none() && state != wire::state_kind(&prior.status) {
                observed.max(self.now_ms())
            } else {
                observed
            }
        } else {
            0
        };
        let last_real_message_ms = self
            .newest
            .as_ref()
            .filter(|row| {
                matches!(
                    row.entry,
                    clarp_kernel::conversation::Entry::Message(_)
                        | clarp_kernel::conversation::Entry::Reply(_)
                        | clarp_kernel::conversation::Entry::Imported(_)
                ) && !routine(row.entry.origin_name())
            })
            .map_or(0, |row| row.ts_ms)
            .max(prior.last_real_message_ms);
        Some(Arc::new(View {
            team_activity_ms: prior.team_activity_ms.max(at).max(last_real_message_ms),
            last_real_message_ms,
            native_goal: self.native.goal(),
            latest_turn_start: actor.latest_turn_start(),
            latest_turn_activity: actor.latest_turn_activity(),
            stalled_since: self.stall.since,
            status,
            newest: self.listed_preview.clone(),
            visible_previews: self.visible_previews.clone(),
            working,
            can_leave_note: actor.profile().hides_coordination,
            ended: self.ended.clone(),
            finished: self.finished.clone(),
            backend: actor.backend_id(),
            provider_bindings: actor
                .provider_sessions()
                .map(|(id, s)| {
                    (
                        id.clone(),
                        s.ended_at,
                        s.links.values().filter_map(|link| link.exited_at).min(),
                    )
                })
                .collect(),
            provider_mirrors: actor
                .jobs()
                .jobs()
                .filter(|j| j.provider_owned())
                .map(|j| {
                    (
                        j.id.clone(),
                        actor.jobs().provider_replacement(j).map(str::to_owned),
                    )
                })
                .collect(),
            jobs: actor
                .jobs()
                .jobs()
                .filter(|job| job.status.is_active() || job.updated_at_ms >= shown_since)
                .cloned()
                .collect(),
            books: self.books.clone(),
            speech: self.speech.clone(),
            broken: broken.map(str::to_string),
            owner_waits: self.owner_waits(),
            glanced: broken.is_some(),
        }))
    }

    /// Publishes the agent's view and tells the clients what changed since they were last told.
    pub(super) fn show(&mut self, changed: Changed, joined_reads: &[JoinedRead]) {
        let by_hand = std::mem::take(&mut self.let_go_by_hand);
        let queue_edit = self.queue_edit.take();
        let passed = std::mem::take(&mut self.passed);
        let stall_changed = self.refresh_stall();
        if let Some(actor) = &self.actor {
            let alive = actor.running_silence_since().unwrap_or(0);
            self.alive.store(alive, Ordering::Relaxed);
        }
        if !(changed.conversation
            || changed.status
            || changed.queue
            || changed.jobs
            || stall_changed)
        {
            return;
        }
        if stall_changed {
            self.publish_view();
        }
        // A turn that began with its message's row (a send that waited for it): the row and
        // the start committed together (issue 798).
        let began_with_row = changed.conversation
            && self.actor.as_ref().is_some_and(|actor| {
                let now = actor.status().live.map(|live| live.turn);
                let was = self
                    .told
                    .as_ref()
                    .and_then(|told| told.live.as_ref())
                    .map(|was| was.turn);
                now.is_some() && now != was
            });
        let tell_read = changed.conversation && (!joined_reads.is_empty() || began_with_row);
        if changed.conversation {
            self.update_previews();
        }
        if tell_read {
            // The read, or the start, and the row committed together. Tell clients to read the
            // row before telling them to remove its queue item, or that the turn works.
            self.tell_transcript();
        }
        let job_events = self
            .actor
            .as_mut()
            .map(Actor::take_job_events)
            .unwrap_or_default();
        let Some(actor) = &self.actor else {
            return;
        };
        let status = actor.status();
        let backend = actor.backend_id();
        let before = self.told.take();
        let was_live = before.as_ref().and_then(|told| told.live.as_ref());
        let was_waiting: &[TurnId] = before.as_ref().map_or(&[], |told| told.waiting.as_slice());
        // The messages that have joined the queue since the clients were last told.
        let joined: Vec<Waiting> = if status
            .waiting
            .iter()
            .any(|turn| !was_waiting.contains(turn))
        {
            actor
                .queue()
                .unwrap_or_default()
                .into_iter()
                .filter(|waiting| !was_waiting.contains(&waiting.turn))
                .collect()
        } else {
            Vec::new()
        };
        let turn_ended = status.last.as_ref().map(|last| last.id)
            != before
                .as_ref()
                .and_then(|told| told.last.as_ref())
                .map(|was| was.id);
        let now = self.now_ms();
        // A process that said its first word measures how long the next start takes.
        if let (Some(was), Some(live)) = (was_live, status.live.as_ref())
            && was.turn == live.turn
            && was.starting
            && !live.starting
        {
            crate::availability::started(backend, now - was.moved_at_ms);
        }
        // What the agent last finished for its user is another thing once a turn of the
        // user's or the Oracle's began or ended, and once something came to wait for the
        // agent or was taken back: whatever else it does between leaves that as it was.
        // (An agent that is started again is opened anew, and it is read then.)
        let began = status
            .live
            .as_ref()
            .filter(|live| Some(live.turn) != was_live.map(|was| was.turn));
        let ended = status.last.as_ref().filter(|_| turn_ended);
        if let Some(c) = &self.setup.hub.capture {
            if let Some(live) = began {
                c.turn(now, "started", &self.setup.record.agent_id, live.turn.0);
            }
            if let Some(last) = ended {
                c.turn(now, "settled", &self.setup.record.agent_id, last.id.0);
            }
        }
        // A turn of the owner's that ended starts his while again, so a long turn's lane stays
        // his after it.
        if ended.is_some_and(|last| last.origin.is_user_send()) {
            crate::lane::mark_owners_turn(&self.setup.profile.run_dir, &self.setup.record.agent_id);
        }
        if let Some(last) = ended
            && matches!(
                last.outcome,
                Outcome::Interrupted { .. } | Outcome::Failed { .. }
            )
            && let Ok(message) = actor.message_of(last)
            && message.unminted
            && message.client_id().starts_with("call-open:")
            && let Some(trace) = message
                .trace_id
                .as_deref()
                .filter(|s| s.starts_with(clarp_kernel::calls::OPENING_TRACE))
        {
            self.setup.opening_gate.failed(message.client_id(), trace);
        }

        let theirs = |origin: &Origin| attention::for_the_user(origin.name());
        if began.is_some_and(|live| theirs(&live.origin))
            || ended.is_some_and(|last| theirs(&last.origin))
            || status.waiting != was_waiting
        {
            self.finished = self.last_finished();
        }
        if turn_ended {
            self.ended = self.last_end();
            // How the turn ended, for whether its backend works (the experience watcher's
            // `backend_failures`): a done turn answered when it left a note or any row of it,
            // in any audience, is a reply with words; a coordination reply hidden from the user
            // still answered. A front desk's relay of the user's word is the user's turn: its
            // silence counts. What cannot be read is never counted against the backend.
            if let Some(last) = ended
                && !self.setup.record.is_test
                && let Some(end) = self.ended.as_ref().filter(|end| end.turn == last.id.0)
            {
                use crate::experience_watch::said;
                let answered = end.note_count > 0
                    || match actor.row(&end.closes) {
                        Ok(Some(closing)) if said([&closing.entry], end.turn) => true,
                        Ok(Some(_)) => match actor.before(&end.closes, 200) {
                            Ok(Some(page)) => {
                                said(page.entries.iter().map(|row| &row.entry), end.turn)
                            }
                            Ok(None) | Err(_) => true,
                        },
                        Ok(None) | Err(_) => true,
                    };
                if let Some(how) = crate::experience_watch::judged(
                    &last.outcome,
                    &last.origin,
                    answered,
                    actor.carried_user_word(last),
                ) {
                    self.setup.hub.turn_ended(crate::experience_watch::Ended {
                        agent_id: self.setup.record.agent_id.clone(),
                        session: self.setup.record.session.clone(),
                        backend: backend.to_owned(),
                        turn: last.id.0,
                        at: last.ended_at_ms,
                        how,
                    });
                }
            }
            // What the turn used is told to the Host's tally, under the turn's own name: a
            // Host that starts again tells an agent's last turn once more, and it is still
            // counted once. What is too old to be counted is not told again.
            let counted_since = now - clarp_kernel::usage::KEPT_FOR_MS;
            if let Some(end) = self
                .ended
                .as_ref()
                .filter(|end| end.ended_at_ms > counted_since)
                && let Some(mut used) = clarp_kernel::usage::Used::said(
                    backend,
                    end.ended_at_ms,
                    (end.tokens_in, end.tokens_out),
                    end.cost_micros.map(|micros| micros as f64 / 1_000_000.0),
                    end.cost_so_far.is_some(),
                )
            {
                let agent_id = &self.setup.record.agent_id;
                used.providers.clone_from(&end.provider_usage);
                used.agent_id = Some(agent_id.clone());
                used.turn_id = Some(end.trace_id.clone().unwrap_or_else(|| end.turn.to_string()));
                used.parent_agent_id = self.setup.record.parent_agent_id.clone();
                used.parent_turn_id = self.setup.record.parent_turn_id.clone();
                self.setup.tally.ended(agent_id, end.turn, used);
            }
            // And what the tool wrote of its account's limits meanwhile is read, whatever
            // became of the turn: Codex writes it into its conversation's own record.
            if backend == crate::quota::CODEX || backend == crate::quota::CLAUDE {
                let session = status.backend_session.as_deref().unwrap_or("");
                // How it ended: where it completed, by the turn's own end, which is the same
                // when a Host that starts again tells the turn once more.
                use crate::quota::Ending;
                let refused = clarp_kernel::failures::USAGE_LIMIT;
                let how = match status.last.as_ref().map(|last| (&last.outcome, last)) {
                    Some((Outcome::Completed, last)) => Ending::Completed(last.ended_at_ms),
                    Some((Outcome::Failed { kind, .. }, _)) if kind == refused => Ending::Refused,
                    _ => Ending::Otherwise,
                };
                // And what the tool itself said of its account in the turn, where it did.
                let said = self.ended.as_ref().and_then(|end| end.limits.clone());
                self.setup.tally.over(backend, session, how, said);
            }
        }
        let (hub, record) = (self.setup.hub.clone(), self.setup.record.clone());
        if record.is_oracle_internal {
            self.told = Some(status);
            self.publish_view();
            return;
        }
        // A helper that reported is shown working while a turn of its runs: when a turn
        // begins or ends, the apps are told to read the list again to see it, once the view
        // they read has the new status (below). A turn its parent's message began is told by
        // the fleet, which moves the helper back to work for that message, so it is not told
        // twice.
        let shown =
            |in_turn| clarp_kernel::helpers::shown_state(record.helper_state.as_deref(), in_turn);
        let for_its_parent = was_live.is_none()
            && status.live.as_ref().is_some_and(|live| {
                record.parent_agent_id.is_some()
                    && actor.live_sender_agent_id(live.turn) == record.parent_agent_id.as_deref()
            });
        // A helper that does not read `running` by its own state works for its makers while a
        // turn of its runs (issue 936): the turn's start and end move the rows above it though
        // its own state reads the same, and they are told the same way.
        let works_above = was_live.is_some() != status.live.is_some()
            && record.is_helper()
            && record.parent_agent_id.is_some()
            && shown(was_live.is_some()) != Some("running")
            && shown(status.live.is_some()) != Some("running");
        let helper_moved = (shown(was_live.is_some()) != shown(status.live.is_some())
            && !for_its_parent)
            || works_above;

        let began_from_the_queue = status
            .live
            .as_ref()
            .is_some_and(|live| live.from_queue && was_live.map(|was| was.turn) != Some(live.turn));
        let directory = if !joined.is_empty()
            || !joined_reads.is_empty()
            || began_from_the_queue
            || queue_edit.is_some()
        {
            hub.queue_directory()
        } else {
            None
        };
        let name = |sender| wire::queue_sender_name(sender, directory.as_deref());

        // The queue: a message joined it, one left it to run, it was held or let go.
        for waiting in &joined {
            let sender = waiting.sender_agent_id.as_deref();
            let item = wire::QueueIdentity {
                client_id: &waiting.told_id,
                origin: &waiting.origin,
                sender_agent_id: sender,
                sender_name: name(sender),
            };
            hub.publish(
                wire::queue_joined(&record, &status, item, waiting.read_together),
                now,
            );
        }
        for read in joined_reads {
            let sender = read.sender_agent_id.as_deref();
            let item = wire::QueueIdentity {
                client_id: &read.client_id,
                origin: &read.origin,
                sender_agent_id: sender,
                sender_name: name(sender),
            };
            let mut event = wire::queue_updated(&record, &status, wire::QueueUpdate::Started(item));
            event["queue_depth"] = json!(read.queue.listed);
            event["queue_paused"] = json!(read.queue.paused);
            event["queue_revision"] = json!(read.queue.revision);
            hub.publish(event, now);
        }
        // A turn began: the word a send is answered with, for every client that did not send it.
        if let Some(live) = &status.live
            && was_live.map(|was| was.turn) != Some(live.turn)
        {
            // It left the queue to run: it had waited there, or it was left for later and
            // nothing was in its way.
            if live.from_queue {
                let sender = actor.live_sender_agent_id(live.turn);
                hub.publish(
                    wire::queue_updated(
                        &record,
                        &status,
                        wire::QueueUpdate::Started(wire::QueueIdentity {
                            client_id: &live.client_id,
                            origin: &live.origin,
                            sender_agent_id: sender,
                            sender_name: name(sender),
                        }),
                    ),
                    now,
                );
            }
            hub.publish(
                wire::dispatched(
                    &record,
                    live,
                    status.queue_depth,
                    &working_with(actor, live, &hub),
                ),
                now,
            );
        }
        // A turn that waited for an account is taken up: the word is said once more, as the
        // Python Host says it when it gives the turn to its tool anew.
        if let (Some(live), Some(was)) = (&status.live, was_live)
            && was.turn == live.turn
            && waits_for_an_account(was)
            && !waits_for_an_account(live)
        {
            hub.publish(
                wire::dispatched(
                    &record,
                    live,
                    status.queue_depth,
                    &working_with(actor, live, &hub),
                ),
                now,
            );
        }
        // The mailbox was held or let go, or a waiting message was taken back: it left the
        // queue and no turn began for it. A hold that ended by itself, because the last
        // thing it held went to run, was told with that turn a moment ago.
        let held_or_let_go = before
            .as_ref()
            .is_some_and(|told| told.paused != status.paused);
        let told_with_its_turn = !status.paused && !by_hand && began_from_the_queue;
        let taken_back = was_waiting.iter().any(|turn| {
            !status.waiting.contains(turn)
                && !joined_reads.iter().any(|read| read.turn == *turn)
                && status.live.as_ref().map(|live| live.turn) != Some(*turn)
                && status.last.as_ref().map(|last| last.id) != Some(*turn)
        });
        let update = match &queue_edit {
            Some(QueueEdit::Edited { item, text }) => Some(wire::QueueUpdate::Edited {
                item,
                text,
                sender_name: name(item.sender_agent_id.as_deref()),
            }),
            Some(QueueEdit::Deleted(item)) => Some(wire::QueueUpdate::Deleted {
                item,
                sender_name: name(item.sender_agent_id.as_deref()),
            }),
            Some(QueueEdit::Changed) => Some(wire::QueueUpdate::Mailbox),
            None if (held_or_let_go && !told_with_its_turn)
                || taken_back
                || changed.stop_released_waiting =>
            {
                Some(wire::QueueUpdate::Mailbox)
            }
            None => None,
        };
        if let Some(update) = update {
            hub.publish(wire::queue_updated(&record, &status, update), now);
        }
        // What the agent passed through on the way: each state in its turn, as it stood. A
        // tool that prints a whole turn in one breath is told as one that took its time.
        let mut last_told = before.as_ref().map(told_state);
        let live_now = status.live.as_ref().map(|live| live.turn);
        for stood in &passed {
            // Of the turn that holds the agent, or of the one that ended with nothing begun
            // after it: what a turn passed through that another has followed in the same
            // breath is not told after that one began.
            let of = stood.live.as_ref().map(|live| live.turn);
            let in_order = of.is_some() && (live_now.is_none() || live_now == of);
            if in_order && last_told != Some(told_state(stood)) {
                tell_work(&hub, actor, &record, stood, backend, (None, None), now);
                last_told = Some(told_state(stood));
            }
        }
        // What the agent is doing changed: its state, and the line that describes it.
        if last_told != Some(told_state(&status)) || stall_changed {
            // How a turn ended is told once, a Stop's `interrupted` too: here when the next
            // turn began in the same breath, else by the state told below.
            if turn_ended && status.live.is_some() {
                // The agent as it stood when the turn had ended and the next had not begun,
                // told first: a client that waits for an agent to be done hears that it was.
                let rested = Status {
                    live: None,
                    ..status.clone()
                };
                hub.publish(
                    wire::state(&record, &rested, backend, self.ended.as_ref()),
                    now,
                );
                hub.publish(wire::activity(&record, &rested), now);
            }
            tell_work(
                &hub,
                actor,
                &record,
                &status,
                backend,
                (self.ended.as_ref(), self.stall.since),
                now,
            );
        }
        let mut alert_queued = false;
        // A turn ended with an answer: the user is told, once.
        let answered = status
            .last
            .as_ref()
            .filter(|last| turn_ended && last.outcome == Outcome::Completed);
        // The answer is the row that closed the turn. It need not be the newest row: a message
        // that was left for later enters the conversation in the same breath.
        let answer = answered.and_then(|ended| {
            let end = self.ended.as_ref().filter(|end| end.turn == ended.id.0)?;
            let closed = actor.row(&end.closes).ok()??;
            matches!(closed.entry, Entry::Reply(_)).then_some((ended, closed))
        });
        if let Some((ended, reply)) = &answer {
            // The message the turn answered, and the app it came from: a user who asked at
            // the desk is not paged.
            let (message_id, client) = actor.message_of(ended).map_or_else(
                |_| (String::new(), String::new()),
                |message| (message.id, message.client.unwrap_or_default()),
            );
            let asked = wire::Asked {
                message_id: &message_id,
                client: &client,
            };
            let id = clarp_kernel::notify::id(&record.agent_id, ended.ended_at_ms);
            // A reply with nothing for the user in it is not something to be told of, and
            // neither is what agents say to each other.
            if let Some(mut told) =
                wire::user_notification(&record, &id, &asked, reply, ended.ended_at_ms)
            {
                // A reply while a request waits for the user is something to answer: the
                // owner switches it as such (`needs_you`).
                let needs_response = actor.artifacts().has_pending_decision(now);
                let event = if needs_response {
                    clarp_kernel::notify_events::Event::NeedsYou
                } else {
                    clarp_kernel::notify_events::Event::Reply
                };
                let directory = hub.queue_directory();
                let alert = crate::notify_settings::alerts_in(directory.as_deref(), event, &record);
                told["event"] = json!(event.id());
                told["alert"] = json!(alert);
                told["message_id"] = told["source_message_id"].clone();
                let order = crate::pusher::Order::observe(self.setup.clock.as_ref());
                order.event(&mut told);
                let (body_loc, extra) = crate::pusher::preview_keys(&record, &told);
                // A phone that is not listening is pushed to, when the rule says so. With a
                // sound when the agent still waits for an answer from the user.
                if told["push"] == true && alert {
                    alert_queued = true;
                    self.setup.pusher.turn_done(TurnDone {
                        order,
                        badge: told["badge"] == true,
                        unread: told["unread"] == true,
                        session: record.session.clone(),
                        persona: record.persona.clone(),
                        notification_id: id.clone(),
                        preview: crate::pusher::preview_of(
                            &record,
                            told["preview"].as_str().unwrap_or(""),
                        ),
                        needs_response,
                        event,
                        agent_id: record.agent_id.clone(),
                        message_id: told["message_id"].as_str().unwrap_or("").to_string(),
                        category: crate::pusher::REPLY_CATEGORY.to_string(),
                        body_loc,
                        extra,
                        ..TurnDone::default()
                    });
                }
                hub.publish(told, now);
            }
        }
        // A turn that failed, once the Host stopped trying: the user is told, once.
        if let Some(ended) = status.last.as_ref().filter(|_| turn_ended)
            && (before.is_some() || ended.ended_at_ms >= self.born_ms)
            && let Some(told) = {
                // The user's own message the turn was for, which a retry sends again.
                let message = actor.message_of(ended).ok().filter(|message| {
                    message.origin == clarp_kernel::turn::Origin::User && message.sender.is_none()
                });
                let model = actor.turn_model().unwrap_or_default();
                let turn = wire::FailedTurn {
                    model: &model,
                    message_id: message.as_ref().map_or("", |message| message.id.as_str()),
                    trace_id: message
                        .as_ref()
                        .and_then(|message| message.trace_id.as_deref())
                        .unwrap_or(""),
                };
                wire::failed_notification(&record, ended, &turn)
            }
        {
            let event = clarp_kernel::notify_events::Event::Failed;
            let directory = hub.queue_directory();
            let alert = crate::notify_settings::alerts_in(directory.as_deref(), event, &record);
            let mut told = told;
            told["alert"] = json!(alert);
            if alert {
                alert_queued = true;
                let mut push = crate::pusher::failed(&record, &told);
                push.order = crate::pusher::Order::observe(self.setup.clock.as_ref());
                push.order.event(&mut told);
                self.setup.pusher.turn_done(push);
            } else {
                // Switched off, or a muted agent's: the chat is marked unread, and no popup.
                // Apps from before this event pop up any `user-notification` whatever its
                // `alert` says, and know no `chat-unread`, which they leave alone.
                told["type"] = json!(crate::notify_settings::CHAT_UNREAD);
            }
            hub.publish(told, now);
        }
        if !alert_queued
            && (turn_ended
                || was_live.is_some_and(working_for_badge)
                    != status.live.as_ref().is_some_and(working_for_badge))
            && hub.queue_directory().is_some_and(|directory| {
                badge_chat(&record, &directory)
                    && directory.push.active().any(|row| {
                        row.platform == "ios"
                            && row.provider != "fcm"
                            && directory.can_receive(&row.principal)
                    })
            })
        {
            self.setup.pusher.refresh_badge();
        }
        // A job changed: the clients are told the job as it now stands, once for each change.
        for event in job_events {
            if let Some(job) = actor.jobs().get(&event.id) {
                let replacement = actor.jobs().provider_replacement(job);
                let mut told = wire::job_updated(&record, job, event.at);
                told["job"] = clarp_kernel::provider_tasks::projected_event(
                    &told["job"],
                    replacement,
                    event.at,
                );
                told["status"] = told["job"]["status"].clone();
                told["change_revision"] = json!(event.revision);
                let status = told["status"].as_str().unwrap_or_default().to_owned();
                hub.publish(told, now);
                // A job of the agent's own that ended is told the owner, where they want it:
                // once for each run and how it ended.
                if event.at >= self.born_ms
                    && let Some(mut done) = wire::job_notification(&record, job, event.at)
                {
                    let key = done["notification_id"].as_str().unwrap_or("").to_owned();
                    let event = clarp_kernel::notify_events::Event::JobDone;
                    let directory = hub.queue_directory();
                    if self.jobs_alerted.insert(key)
                        && crate::notify_settings::alerts_in(directory.as_deref(), event, &record)
                    {
                        let mut push = crate::pusher::job_done(&record, &done);
                        push.order = crate::pusher::Order::observe(self.setup.clock.as_ref());
                        push.order.event(&mut done);
                        self.setup.pusher.turn_done(push);
                        hub.publish(done, now);
                    }
                }
                if job.provider_owned() || job.metadata.get("tool_use_id").is_some() {
                    let key = (job.generation, status);
                    if self.jobs_told.get(&job.id) != Some(&key) {
                        self.jobs_told.insert(job.id.clone(), key);
                        hub.publish(json!({"type":"agent-roster","kind":"background-job"}), now);
                    }
                }
            }
        }
        self.told = Some(status);
        self.publish_view();
        if changed.status || changed.queue || stall_changed {
            hub.availability_moved(&record.agent_id);
        }
        if helper_moved {
            hub.publish(wire::roster("helper-state", &record.session), now);
        }
        if changed.conversation && !tell_read {
            let now = Instant::now();
            match self.transcript_sent {
                Some(sent) if now.duration_since(sent) < TRANSCRIPT_EVERY => {
                    self.transcript_due = Some(sent + TRANSCRIPT_EVERY);
                }
                _ => self.tell_transcript(),
            }
        }
    }

    pub(super) fn tell_transcript(&mut self) {
        if self.setup.record.is_oracle_internal {
            return;
        }
        self.transcript_due = None;
        self.transcript_sent = Some(Instant::now());
        let now = self.now_ms();
        // The view the apps read: what its row in the snapshot says now.
        let view = self.view.borrow().clone();
        let mut event = wire::transcript_updated(&self.setup.record, &view.status);
        // What changed since the last word of it: the rows above the revision that one told,
        // in the same conversation. A connection that asked for rows is sent them in it.
        let conversation = event["conversation_id"].as_str().unwrap_or("").to_string();
        let head = view.status.head_revision;
        if let Some((told_in, told)) = &self.transcript_told
            && *told_in == conversation
            && *told > 0
            && head >= *told
        {
            event["rows_from"] = json!(told);
        }
        self.transcript_told = Some((conversation, head));
        if let Some(session) = self.helper_change_session.take() {
            event["backend_session_id"] = Value::String(session);
        }
        self.setup.hub.publish(event, now);
    }

    pub(super) fn show_broken(&self, why: &str) {
        let mut view = (**self.view.borrow()).clone();
        view.broken = Some(why.to_string());
        view.stalled_since = None;
        // An agent that could not be opened is no longer read from its glance.
        view.glanced = false;
        self.glance.set(None);
        self.view.send_replace(Arc::new(view));
        self.setup
            .hub
            .availability_moved(&self.setup.record.agent_id);
    }
}

/// What a client is shown as an agent's state: which turn runs and what it does, or which
/// turn ended last, and a repair's note while it stands. A change in any of it is told.
pub(super) fn told_state(status: &Status) -> ToldState {
    let live = status.live.as_ref();
    // What it does within its state: the tool it runs, or that it writes its answer now.
    // An agent that goes from thinking to answering is thinking still by its state, and
    // the apps are told all the same, as the Python Host tells them.
    let doing = match live.map(|live| &live.activity) {
        // It waits for an account: when it is taken up the apps are told that it works again.
        // And when what it waits for is said in other words: one that serves its model.
        _ if live.is_some_and(|live| live.waits_for_its_model.is_some()) => {
            "an account for its model".to_string()
        }
        _ if live.is_some_and(waits_for_an_account) => "an account".to_string(),
        // It waits for the network, or the network was found there and the turn reconnects:
        // the apps are told each as the check finds it.
        _ if live.is_some_and(|live| live.waits_for_the_network) => "the network".to_string(),
        _ if live.is_some_and(|live| live.network_retry_at_ms.is_some()) => {
            "a reconnect".to_string()
        }
        Some(Activity::Tool { name }) => name.clone(),
        Some(Activity::Responding) => wire::RESPONDING.to_string(),
        // Each try of a provider that would not answer changes the line the apps show.
        Some(Activity::Retrying(retry)) => retry.headline(),
        _ => String::new(),
    };
    (
        live.map(|live| live.turn),
        wire::state_name(&wire::state_kind(status)),
        doing,
        status.last.as_ref().map(|last| last.id),
        status.label.clone(),
        // An attempt of the live turn failed and the turn is tried again: the apps are told
        // that it reconnects. They are not told when the next attempt begins.
        live.map_or(0, |live| live.failed_attempts),
        // A repair: the same state, told again with who repaired it and why.
        status.note.as_ref().map(|note| note.at_ms),
    )
}

/// What [`told_state`] compares: a change in any of it is told.
pub(super) type ToldState = (
    Option<TurnId>,
    String,
    String,
    Option<TurnId>,
    String,
    u32,
    Option<i64>,
);

/// Whether a live turn waits for an account: between two attempts, or before its first.
pub(super) fn waits_for_an_account(live: &clarp_actor::LiveStatus) -> bool {
    let parked = live.parked.as_ref();
    live.held_for_an_account || parked.is_some_and(|parked| parked.wait.is_for_an_account())
}

/// Account waits, network waits and questions to the user leave an otherwise live chat
/// eligible.
pub(super) fn working_for_badge(live: &clarp_actor::LiveStatus) -> bool {
    live.activity != Activity::Waiting && !waits_for_an_account(live) && !live.waits_for_the_network
}

/// Helpers belong to their root chat, so an archived ancestor rules out the helper too.
pub(super) fn badge_chat(record: &AgentRecord, directory: &crate::fleet::Directory) -> bool {
    let mut current = record;
    for _ in 0..=directory.members.len() {
        if current.is_janitor || current.archived_at_ms.is_some() {
            return false;
        }
        let Some(parent) = current
            .parent_agent_id
            .as_deref()
            .and_then(|id| directory.by_id(id))
        else {
            return true;
        };
        current = &parent.record;
    }
    false
}
