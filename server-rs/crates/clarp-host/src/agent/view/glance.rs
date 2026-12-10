//! Read-only glance, view snapshots, transcript/broken notifications, and status helpers.

use super::super::*;

impl Worker {
    /// Reads the agent from what its log committed, before its thread opens it (issue 935): its
    /// view is published from that reading, still being opened, and what is asked of it meanwhile
    /// is answered from it. Read on a connection that writes nothing ([`LogEngine::read_committed`])
    /// by the actor's own opening, without its repairs ([`Actor::glance`]). Where it cannot be
    /// read so, nothing is published and the agent is read once it is open, as before.
    pub(in crate::agent) fn glance(&mut self) -> clarp_actor::Phases {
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
    pub(in crate::agent) fn take_accepted(&mut self) -> Result<Vec<String>, ActorError> {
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
    pub(in crate::agent) fn tell_glanced(&mut self) {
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
    pub(in crate::agent) fn publish_view(&self) {
        let prior_broken = self.view.borrow().broken.is_some();
        if let Some(view) = self.view_as(None) {
            self.publish_committed_log();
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
    pub(in crate::agent) fn view_as(&self, broken: Option<&str>) -> Option<Arc<View>> {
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


    pub(in crate::agent) fn tell_transcript(&mut self) {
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

    pub(in crate::agent) fn show_broken(&self, why: &str) {
        let mut view = (**self.view.borrow()).clone();
        view.broken = Some(why.to_string());
        view.stalled_since = None;
        // An agent that could not be opened is no longer read from its glance.
        view.glanced = false;
        self.clear_committed_log();
        self.glance.set(None);
        self.view.send_replace(Arc::new(view));
        self.setup
            .hub
            .availability_moved(&self.setup.record.agent_id);
    }
}


/// What a client is shown as an agent's state: which turn runs and what it does, or which
/// turn ended last, and a repair's note while it stands. A change in any of it is told.
pub(in crate::agent) fn told_state(status: &Status) -> ToldState {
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
pub(in crate::agent) type ToldState = (
    Option<TurnId>,
    String,
    String,
    Option<TurnId>,
    String,
    u32,
    Option<i64>,
);

/// Whether a live turn waits for an account: between two attempts, or before its first.
pub(in crate::agent) fn waits_for_an_account(live: &clarp_actor::LiveStatus) -> bool {
    let parked = live.parked.as_ref();
    live.held_for_an_account || parked.is_some_and(|parked| parked.wait.is_for_an_account())
}

/// Account waits, network waits and questions to the user leave an otherwise live chat
/// eligible.
pub(in crate::agent) fn working_for_badge(live: &clarp_actor::LiveStatus) -> bool {
    live.activity != Activity::Waiting && !waits_for_an_account(live) && !live.waits_for_the_network
}

/// Helpers belong to their root chat, so an archived ancestor rules out the helper too.
pub(in crate::agent) fn badge_chat(record: &AgentRecord, directory: &crate::fleet::Directory) -> bool {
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
