//! The handle of an agent: what the rest of the Host asks of an agent's thread, through its
//! mailbox, and what it reads of it without asking (its view, its glance).

use super::*;

impl AgentHandle {
    /// Resolves once the agent's row is its own (issue 935): read from what its log committed,
    /// or open, or known not to open.
    pub async fn row_is_its_own(&self) {
        let mut view = self.view.clone();
        let _ = view
            .wait_for(|view| view.glanced || view.broken.as_deref() != Some(OPENING))
            .await;
    }

    /// Resolves once the agent is no longer in its initial `OPENING` state (opened or failed).
    pub async fn opened(&self) {
        let mut view = self.view.clone();
        let _ = view
            .wait_for(|view| view.broken.as_deref() != Some(OPENING))
            .await;
    }

    /// The running turn's last sign of life, where a turn runs.
    pub fn last_alive_ms(&self) -> Option<i64> {
        Some(self.alive.load(Ordering::Relaxed)).filter(|at| *at > 0)
    }

    /// Whether this agent is currently parked in dormant state (no OS worker thread running).
    pub fn is_dormant(&self) -> bool {
        matches!(
            *self.slot.lock().unwrap_or_else(PoisonError::into_inner),
            ChannelState::Dormant(_)
        )
    }

    /// Runs a bounded offline compaction pass on this agent's SQLite `log.db` only when the
    /// agent is parked in [`ChannelState::Dormant`] with no live or queued work. Never wakes a
    /// dormant agent and never races a waking worker thread.
    pub(crate) fn compact_if_dormant<T>(
        &self,
        compact: impl FnOnce(&std::path::Path, &clarp_ports::codec::CodecSet) -> T,
    ) -> Option<T> {
        let Ok(_maintenance) = self.log_maintenance.try_lock() else {
            return None;
        };
        let (dir, codecs) = {
            let view = self.view.borrow().clone();
            if view.broken.as_deref() == Some(OPENING)
                || view.status.live.is_some()
                || !view.status.waiting.is_empty()
                || view.status.queue_depth > 0
            {
                return None;
            }
            let slot = self.slot.lock().unwrap_or_else(PoisonError::into_inner);
            let ChannelState::Dormant(dormant) = &*slot else {
                return None;
            };
            if dormant.setup.engine.name() != "sqlite" {
                return None;
            }
            (
                dormant.setup.profile.dir.clone(),
                dormant.setup.codecs.clone(),
            )
        };
        Some(compact(&dir, &codecs))
    }

    /// Sends a fire-and-forget notification only if the agent currently has a running thread.
    /// Dormant archived agents are never woken by fleet-wide broadcasts.
    pub(super) fn send_if_running(&self, ask: Ask) {
        let slot = self.slot.lock().unwrap_or_else(PoisonError::into_inner);
        if let ChannelState::Running(tx) = &*slot {
            let _ = tx.send(ask);
        }
    }

    /// Sends `ask`, lazily spawning a worker thread first if this agent is currently dormant.
    /// Caller must hold `self.close` (or have checked it) according to lock order `close -> slot`.
    pub(super) fn send_or_wake(&self, ask: Ask) -> Result<(), Unavailable> {
        let mut slot = self.slot.lock().unwrap_or_else(PoisonError::into_inner);
        match &*slot {
            ChannelState::Running(tx) => tx
                .send(ask)
                .map_err(|_| Unavailable::new("the agent is closed".into())),
            ChannelState::Closed => Err(Unavailable::new("the agent is closed".into())),
            ChannelState::Dormant(_) => {
                let ChannelState::Dormant(dormant) =
                    std::mem::replace(&mut *slot, ChannelState::Closed)
                else {
                    unreachable!()
                };
                let Dormant {
                    setup,
                    view_tx,
                    books,
                    dormant_log: _,
                    experience_quiet_since_ms: _,
                } = *dormant;
                let (tx, rx) = mpsc::channel();
                let name = format!("agent-{}", setup.record.session);
                let retire_at = idle_retire_for(&setup.record);
                let mut worker = Worker::new(
                    setup,
                    tx.clone(),
                    view_tx,
                    self.slot.clone(),
                    self.close.clone(),
                    self.alive.clone(),
                    self.glance.clone(),
                    self.route.clone(),
                    self.log_maintenance.clone(),
                    true,
                    retire_at,
                );
                worker.glanced_books = books;
                match std::thread::Builder::new()
                    .name(name)
                    .spawn(move || worker.run(&rx))
                {
                    Ok(_) => {
                        *slot = ChannelState::Running(tx.clone());
                        tx.send(ask)
                            .map_err(|_| Unavailable::new("the agent is closed".into()))
                    }
                    Err(error) => {
                        eprintln!("clarp-host: an agent's thread could not be started: {error}");
                        Err(Unavailable::new(format!(
                            "the agent's thread could not be started: {error}"
                        )))
                    }
                }
            }
        }
    }

    pub(crate) fn refresh_telling(&self) {
        self.send_if_running(Ask::RefreshTelling);
    }

    pub(crate) fn expire_provider_links(&self, native: &str) {
        self.send_if_running(Ask::ExpireProviderLinks(native.to_owned()));
    }
    pub(crate) fn visit_provider(&self, native: &str) {
        self.send_if_running(Ask::VisitProvider(native.to_owned()));
    }

    /// What is read of an agent that is still being opened, read from its glance (issue 935):
    /// `None` once it is open (or failed to open), or where it has no glance, and the agent's
    /// own thread answers. A read that comes before the glance is decided waits for it, not for
    /// the opening behind it. A glance is only ever read: nothing it answers is written.
    pub(super) async fn read_glance<T: Send + 'static>(
        &self,
        read: impl FnOnce(&mut Actor, i64) -> Result<T, ActorError> + Send + 'static,
    ) -> Option<Result<T, Unavailable>> {
        if self.view.borrow().broken.as_deref() != Some(OPENING) {
            return None;
        }
        let glance = self.glance.decided().await?;
        // Opened meanwhile: the agent answers for itself.
        if self.view.borrow().broken.as_deref() != Some(OPENING) {
            return None;
        }
        let read = tokio::task::spawn_blocking(move || {
            let now = glance.clock.now_ms();
            let mut actor = glance.actor.lock().unwrap_or_else(PoisonError::into_inner);
            read(&mut actor, now).map_err(|error| unavailable(&error))
        })
        .await;
        Some(read.unwrap_or_else(|error| Err(Unavailable::new(error.to_string()))))
    }

    /// Keeps a plain send of the owner's for this agent while it is being opened (issue 935): on
    /// disk before this answers, taken by the agent's thread, in order, through its ordinary
    /// send once it is open (`crate::accepted`). It is checked first against what the agent's
    /// log committed, as the agent's send checks it: a message the log has already is had (and
    /// kept nowhere), a trace its caller named that another message has is refused. `None`
    /// where it goes to the mailbox instead: the agent is open (or could not be opened), it has
    /// no glance to check against, or this process keeps no sends.
    pub async fn keep_while_opening(
        &self,
        accepted: crate::accepted::Accepted,
    ) -> Option<Result<Early, Unavailable>> {
        let desk = crate::accepted::shared()?;
        if self.view.borrow().broken.as_deref() != Some(OPENING) {
            return None;
        }
        let glance = self.glance.decided().await?;
        let route = self.route.clone().lock_owned().await;
        if *route || self.view.borrow().broken.as_deref() != Some(OPENING) {
            return None;
        }
        if let Err(why) = self.accepting_work() {
            return Some(Err(why));
        }
        let (desk_again, agent_id) = (desk.clone(), accepted.agent_id.clone());
        let kept = tokio::task::spawn_blocking(move || {
            // Held until it is on disk, and handed on with it: the agent takes nothing kept
            // until what is told of it is told.
            let checked = {
                let actor = glance.actor.lock().unwrap_or_else(PoisonError::into_inner);
                let had = actor.has_message(&accepted.message.id);
                let taken = accepted.trace_named && !matches!(had, Ok(true));
                let taken = if taken {
                    actor.named_trace_taken(&accepted.message)
                } else {
                    Ok(false)
                };
                had.and_then(|had| taken.map(|taken| (had, taken, actor.status())))
            };
            match checked {
                Err(error) => Err(unavailable(&error)),
                Ok((true, _, _)) => Ok(Early::Had),
                Ok((false, true, _)) => Ok(Early::TraceTaken),
                Ok((false, false, status)) => match desk.keep(accepted) {
                    Ok(kept) => {
                        let queued = !crate::accepted::takes_at_once(&status) || kept.ahead > 0;
                        Ok(Early::Kept(Box::new(KeptEarly {
                            kept,
                            status,
                            queued,
                            route,
                        })))
                    }
                    Err(crate::accepted::Refused::TraceTaken) => Ok(Early::TraceTaken),
                    Err(crate::accepted::Refused::Store(why)) => Ok(Early::Unkept(why)),
                },
            }
        })
        .await;
        let kept = kept.unwrap_or_else(|error| Err(Unavailable::new(error.to_string())));
        // An agent whose removal began while its send was kept takes nothing more: what was
        // kept for it now is let go, and the send refused as a send to it is.
        if let (Ok(Early::Kept(early)), Err(why)) = (&kept, self.accepting_work())
            && !early.kept.again
        {
            let (desk, agent_id, key) = (desk_again, agent_id, early.kept.key.clone());
            let _ = tokio::task::spawn_blocking(move || desk.taken(&agent_id, &key)).await;
            return Some(Err(why));
        }
        Some(kept)
    }

    /// The sends kept for this agent while it is being opened, in its order: what its `/log`
    /// and its queue show of them meanwhile. None once it is open. Never waits for the store.
    pub fn kept_while_opening(&self, agent_id: &str) -> Vec<crate::accepted::Accepted> {
        let Some(desk) = crate::accepted::shared() else {
            return Vec::new();
        };
        if self.view.borrow().broken.as_deref() != Some(OPENING) {
            return Vec::new();
        }
        desk.waiting_now(agent_id)
    }

    /// The agent's queue while it is being opened, from its glance (issue 935). `None` once it
    /// is open, or where it has no glance.
    /// Its queue as its sends will make it, read from one glance: the glance's own, then every
    /// send kept for it (`kept`, all of them, in order) that will wait when it takes them: all but
    /// the first where the glance's agent takes a send at once, and none its log has already
    /// (taken before a crash and kept still). Placed against the same glance that answers the
    /// queue, never against a view read before it was decided.
    pub async fn queue_while_opening(
        &self,
        kept: Vec<crate::accepted::Accepted>,
    ) -> Option<Result<(Vec<Waiting>, QueueState), Unavailable>> {
        self.read_glance(move |actor, _| {
            let mut waiting = actor.queue()?;
            let at_once = crate::accepted::takes_at_once(&actor.status());
            for accepted in kept.iter().skip(usize::from(at_once)) {
                let item = accepted.waiting();
                let listed = waiting.iter().any(|had| had.client_id == item.client_id);
                if !listed && !actor.has_message(&item.message_id)? {
                    waiting.push(item);
                }
            }
            Ok((waiting, actor.queue_state()))
        })
        .await
    }

    /// Whether the agent's glance takes a send at once (`accepted::takes_at_once`): what places
    /// the first send kept for it in its log rather than its queue. `None` once it is open.
    pub async fn glance_takes_at_once(&self) -> Option<bool> {
        self.read_glance(|actor, _| Ok(crate::accepted::takes_at_once(&actor.status())))
            .await?
            .ok()
    }

    /// The sends kept for this agent while it is being opened, once what was kept is read: what
    /// its queue lists, which never says a kept send is gone. None once it is open.
    pub async fn kept_while_opening_read(&self, agent_id: &str) -> Vec<crate::accepted::Accepted> {
        let Some(desk) = crate::accepted::shared() else {
            return Vec::new();
        };
        if self.view.borrow().broken.as_deref() != Some(OPENING) {
            return Vec::new();
        }
        let agent_id = agent_id.to_string();
        tokio::task::spawn_blocking(move || desk.waiting(&agent_id))
            .await
            .unwrap_or_default()
            .into_iter()
            .map(|(_, accepted)| accepted)
            .collect()
    }

    pub(super) async fn ask<T>(
        &self,
        make: impl FnOnce(Answer<T>) -> Ask,
    ) -> Result<T, Unavailable> {
        let (answer, reply) = oneshot::channel();
        self.enqueue(make(answer))?;
        reply
            .await
            .map_err(|_| Unavailable::new("the agent did not answer".to_string()))?
    }

    pub(crate) fn accepting_work(&self) -> Result<(), Unavailable> {
        Self::check_open(*self.close.lock())
    }

    pub(super) fn check_open(state: Closing) -> Result<(), Unavailable> {
        if state != Closing::Open {
            return Err(Unavailable::new(REMOVING.into()));
        }
        Ok(())
    }

    pub(super) fn enqueue(&self, ask: Ask) -> Result<(), Unavailable> {
        // An ask either enters before Close or is refused, even through an old handle.
        let _state = self.close.lock();
        Self::check_open(*_state)?;
        self.send_or_wake(ask)
    }

    /// Fence admission before committing the tombstone. The fleet is the only caller.
    pub(crate) fn keep_removal(
        &self,
        keep: impl FnOnce() -> Result<(), Unavailable>,
    ) -> Result<(), Unavailable> {
        *self.close.lock() = Closing::Preparing;
        let kept = keep();
        if kept.is_err() {
            *self.close.lock() = Closing::Open;
        }
        kept
    }

    pub async fn set_move(
        &self,
        to: Option<clarp_kernel::agent_moves::Target>,
    ) -> Result<clarp_kernel::agent_moves::Receipt, Unavailable> {
        self.ask(|answer| Ask::SetMove { to, answer }).await
    }

    pub fn require_here(&self) -> Result<(), Unavailable> {
        if let Some(mark) = &self.view().status.moved {
            return Err(Unavailable::move_refusal(
                clarp_kernel::agent::Refusal::Moved(mark.clone()),
            ));
        }
        Ok(())
    }

    pub async fn send(&self, message: Message, admission: Admission) -> Result<Sent, Unavailable> {
        self.send_reserved(message, admission, None).await
    }

    pub async fn send_reserved(
        &self,
        message: Message,
        admission: Admission,
        reservation: Option<Value>,
    ) -> Result<Sent, Unavailable> {
        let marks = clarp_actor::Marks::default();
        match self
            .send_marked(message, admission, reservation, marks)
            .await?
        {
            Ok(sent) => Ok(sent),
            // A send whose caller named no trace is never refused for it.
            Err(clarp_actor::TraceTaken) => {
                Err(Unavailable::new(clarp_actor::TRACE_TAKEN.to_string()))
            }
        }
    }

    /// Sends as the Host decided it at the send ([`clarp_actor::Actor::send_marked`]): refused
    /// when the caller named a trace another message of the agent has.
    pub async fn send_marked(
        &self,
        message: Message,
        admission: Admission,
        reservation: Option<Value>,
        marks: clarp_actor::Marks,
    ) -> Result<Result<Sent, clarp_actor::TraceTaken>, Unavailable> {
        self.send_while_busy(message, admission, reservation, marks, Busy::Unasked)
            .await
    }

    /// Sends as [`AgentHandle::send_marked`] does, with what the owner's send does while the
    /// agent works (feature `send_while_busy`): what was done is on the answer's `while_busy`.
    pub async fn send_while_busy(
        &self,
        message: Message,
        admission: Admission,
        reservation: Option<Value>,
        marks: clarp_actor::Marks,
        while_busy: Busy,
    ) -> Result<Result<Sent, clarp_actor::TraceTaken>, Unavailable> {
        self.ask(|answer| Ask::Send {
            reservation,
            message,
            admission,
            marks,
            while_busy,
            answer,
        })
        .await
    }

    /// Leaves a note for the user from the agent's turn `turn` under the row id `id`
    /// ([`clarp_actor::Actor::leave_note`]), and tells the user of it.
    pub async fn leave_note(
        &self,
        turn: u64,
        id: String,
        text: String,
    ) -> Result<(clarp_actor::Noted, Option<Result<Value, String>>), Unavailable> {
        self.ask(|answer| Ask::LeaveNote {
            turn,
            id,
            text,
            answer,
        })
        .await
    }

    pub(crate) async fn native_goal(
        &self,
        action: clarp_shim::codex_lane::GoalAction,
        objective: String,
    ) -> Result<Result<Option<clarp_kernel::agent_goal::Goal>, String>, Unavailable> {
        self.ask(|answer| Ask::NativeGoal {
            action,
            objective,
            answer,
        })
        .await
    }

    pub async fn stop(&self, by: String) -> Result<Stopped, Unavailable> {
        self.ask(|answer| Ask::Stop {
            by: Control::by(by),
            start_waiting: false,
            fork_first: false,
            answer,
        })
        .await
    }

    /// The non-deferred Stop requested through the API or admin tool. `fork_first`: while the
    /// agent's conversation fork runs a turn, that turn is what is stopped, alone, in the same
    /// step (clarp-ios#139); `false` stops the agent's own turn.
    pub async fn stop_as(&self, by: Control, fork_first: bool) -> Result<Stopped, Unavailable> {
        self.ask(|answer| Ask::Stop {
            by,
            start_waiting: true,
            fork_first,
            answer,
        })
        .await
    }

    /// Gives back a turn of the agent that nothing runs, and keeps a note of who and why.
    pub async fn repair(&self, by: Control) -> Result<(), Unavailable> {
        self.ask(|answer| Ask::Repair { by, answer }).await
    }

    pub async fn resume(&self, by: String) -> Result<(bool, QueueState), Unavailable> {
        self.ask(|answer| Ask::Resume { by, answer }).await
    }

    /// Starts the agent again: a new conversation with its tool, and an empty one for those
    /// who read it. Answers whether it was: `false` while a turn of it runs, which whoever
    /// starts an agent again stops first.
    pub async fn start_again(&self) -> Result<bool, Unavailable> {
        self.ask(|answer| Ask::StartAgain { answer }).await
    }

    /// Rotates the contact's live session (`log.db`, spools, kept lanes) to `conversation_id`
    /// with `seed`, refusing with [`RotateRefused::Busy`] if the agent has a live or waiting turn.
    pub async fn rotate_session(
        &self,
        conversation_id: String,
        seed: SessionSeed,
    ) -> Result<Result<RotatedSession, RotateRefused>, Unavailable> {
        self.ask(|answer| Ask::RotateSession {
            conversation_id,
            seed,
            answer,
        })
        .await
    }

    pub(crate) async fn experience(
        &self,
        since: i64,
        now: i64,
    ) -> Result<crate::experience_watch::AgentFacts, Unavailable> {
        let dormant_facts = {
            let view = self.view.borrow().clone();
            if view.broken.is_none()
                && !view.glanced
                && view.status.live.is_none()
                && view.status.waiting.is_empty()
                && view.status.queue_depth == 0
            {
                let slot = self.slot.lock().unwrap_or_else(PoisonError::into_inner);
                match &*slot {
                    ChannelState::Dormant(dormant)
                        if dormant
                            .experience_quiet_since_ms
                            .is_some_and(|quiet| since > quiet) =>
                    {
                        Some(crate::experience_watch::AgentFacts {
                            queue: Vec::new(),
                            parked: None,
                            paused: view.status.paused,
                            window: clarp_kernel::experience::Window::default(),
                        })
                    }
                    _ => None,
                }
            } else {
                None
            }
        };
        if let Some(facts) = dormant_facts {
            return Ok(facts);
        }
        self.ask(|answer| Ask::Experience { since, now, answer })
            .await
    }

    pub async fn queue(&self) -> Result<(Vec<Waiting>, QueueState), Unavailable> {
        let dormant_queue = {
            let view = self.view.borrow().clone();
            if view.broken.is_none()
                && !view.glanced
                && view.status.live.is_none()
                && view.status.waiting.is_empty()
                && view.status.queue_depth == 0
            {
                let slot = self.slot.lock().unwrap_or_else(PoisonError::into_inner);
                matches!(&*slot, ChannelState::Dormant(_)).then(|| {
                    (
                        Vec::new(),
                        QueueState {
                            waiting: 0,
                            listed: view.status.listed_queue_depth,
                            paused: view.status.paused,
                            revision: view.status.queue_revision,
                            steerable: false,
                        },
                    )
                })
            } else {
                None
            }
        };
        if let Some(queue) = dormant_queue {
            return Ok(queue);
        }
        self.ask(|answer| Ask::Queue { answer }).await
    }

    /// What became of the turn that answers the message with this id: asked by whoever
    /// handed the agent that message and follows what comes of it.
    pub async fn opening_row(&self, id: &str) -> Result<Value, Unavailable> {
        self.ask(|answer| Ask::OpeningRow {
            id: id.into(),
            answer,
        })
        .await
    }

    pub async fn fate(&self, message_id: String) -> Result<TurnFate, Unavailable> {
        self.ask(|answer| Ask::Fate { message_id, answer }).await
    }

    pub async fn unrun_request(
        &self,
        message_id: &str,
        requester: &str,
    ) -> Result<Option<String>, Unavailable> {
        self.ask(|answer| Ask::UnrunRequest {
            message_id: message_id.to_owned(),
            requester: requester.to_owned(),
            answer,
        })
        .await
    }

    /// Where one of the agent's turns stands, by its number: whether it runs, or when it ended,
    /// as its log says.
    pub async fn standing(&self, turn: u64) -> Result<Standing, Unavailable> {
        self.ask(|answer| Ask::Standing { turn, answer }).await
    }

    /// The trace of this turn when it is the agent's running turn now (`Actor::running_trace`).
    pub async fn running_trace(&self, turn: u64) -> Result<Option<String>, Unavailable> {
        let dormant_idle = {
            let view = self.view.borrow().clone();
            view.broken.is_none()
                && !view.glanced
                && view.status.live.is_none()
                && self.is_dormant()
        };
        if dormant_idle {
            return Ok(None);
        }
        self.ask(|answer| Ask::RunningTrace { turn, answer }).await
    }

    /// Everything that is shown of the agent's turn as it runs.
    pub async fn shown(&self) -> Result<Value, Unavailable> {
        if let Some(read) = self
            .read_glance(|actor, now| Ok(actor.shown_whole(now)))
            .await
        {
            return read;
        }
        self.ask(|answer| Ask::Shown { answer }).await
    }

    /// What was said in the agent's conversation, the newest `most` signs of it and one more
    /// thing, with the tools each answer used.
    pub async fn said_so_far(
        &self,
        most: usize,
    ) -> Result<Vec<clarp_backend::transit::Said>, Unavailable> {
        self.ask(|answer| Ask::SaidSoFar { most, answer }).await
    }

    pub async fn hold_for_transit(&self, held: bool) -> Result<(), Unavailable> {
        self.ask(|answer| Ask::TransitHold { held, answer }).await
    }

    /// The hold fences the next launch while an existing turn finishes.
    pub async fn await_transit_boundary(&self) -> Result<(), Unavailable> {
        let mut watch = self.view.clone();
        let view = watch
            .wait_for(|view| {
                view.broken.is_some()
                    || view.status.live.as_ref().is_none_or(|live| {
                        live.parked.as_ref().is_some_and(|parked| {
                            (parked.wait.is_for_an_account()
                                || parked.kind == clarp_kernel::agent::TRANSIT_CHECKPOINT)
                                && parked.origin != clarp_kernel::turn::Origin::NativeGoal
                        })
                    })
            })
            .await
            .map_err(|_| Unavailable::new("the agent is no longer open".to_string()))?;
        if let Some(why) = &view.broken {
            return Err(Unavailable::new(why.clone()));
        }
        Ok(())
    }

    /// Goes on with another tool at the boundary, leaving held messages in the mailbox.
    pub async fn change_tool(
        &self,
        change: crate::agent_transit::Change,
    ) -> Result<Result<crate::agent_transit::Changed, crate::agent_transit::Refused>, Unavailable>
    {
        self.ask(|answer| Ask::ChangeTool { change, answer }).await
    }

    /// Takes over the conversation the agent had on another Host.
    pub async fn import(
        &self,
        from: String,
        backend_session: Option<String>,
        rows: Vec<ImportedRow>,
    ) -> Result<Result<usize, String>, Unavailable> {
        self.ask(|answer| Ask::Import {
            from,
            backend_session,
            rows,
            answer,
        })
        .await
    }

    /// Begins with a session the agent's tool kept on this machine: what was said in it,
    /// and the session to continue.
    pub async fn take_up(
        &self,
        session: String,
        rows: Vec<ImportedRow>,
        helpers: Option<Box<crate::helper_source::HelperSource>>,
    ) -> Result<Result<usize, String>, Unavailable> {
        self.ask(|answer| Ask::TakeUp {
            helpers,
            session,
            rows,
            answer,
        })
        .await
    }

    /// Takes a waiting message back. Answers whether it waited, and how the queue stands.
    pub async fn withdraw(
        &self,
        turn: TurnId,
        by: String,
    ) -> Result<(bool, QueueState), Unavailable> {
        self.ask(|answer| Ask::Withdraw { turn, by, answer }).await
    }

    /// Sends one waiting message now, past whatever holds the mailbox.
    /// `speak`, where it is given, replaces whether the message is answered aloud.
    pub async fn send_now(
        &self,
        turn: TurnId,
        by: String,
        speak: Option<bool>,
    ) -> Result<ByHand, Unavailable> {
        self.ask(|answer| Ask::SendNow {
            turn,
            by,
            speak,
            answer,
        })
        .await
    }

    /// The owner's waiting message is read into the running turn now, after the user's older
    /// waiting words, where the turn's tool takes it now (issue 867).
    pub async fn steer(&self, turn: TurnId) -> Result<Steered, Unavailable> {
        self.ask(|answer| Ask::Steer { turn, answer }).await
    }

    /// The owner's waiting message takes over the running turn: that turn ends as stopped for
    /// it, and it runs next. The queue is not held (issue 867).
    pub async fn take_over(&self, turn: TurnId, by: String) -> Result<TakenOver, Unavailable> {
        self.ask(|answer| Ask::TakeOver { turn, by, answer }).await
    }

    /// Changes the words of a message that waits outside the conversation, and with `speak`
    /// whether it is answered aloud.
    pub async fn reword(
        &self,
        turn: TurnId,
        text: String,
        speak: Option<bool>,
    ) -> Result<Reworded, Unavailable> {
        self.ask(|answer| Ask::Reword {
            turn,
            text,
            speak,
            answer,
        })
        .await
    }

    /// Writes a quiet word of the Host's into the conversation, once under its id: that the
    /// agent was asked into a call, put on hold, that the call ended. Answers whether it was
    /// written now.
    pub async fn note(&self, id: String, text: String) -> Result<bool, Unavailable> {
        self.ask(|answer| Ask::Note { id, text, answer }).await
    }

    /// Reads conversation pages from a committed read-only snapshot of an idle dormant agent
    /// without waking its OS thread, creating a `-wal` file, or replaying its journal and books.
    /// Returns `None` if the agent is awake, opening, missing metadata, needs a first-time helper
    /// chat mark, or wakes concurrently while reading (falling back cleanly to the live actor).
    pub(super) async fn read_dormant_log<T: Send + 'static>(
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

    /// Takes the agent's next line to be said and says whether it answers the owner.
    pub(crate) async fn claim_line(&self) -> Result<Option<ClaimedLine>, Unavailable> {
        self.ask(|answer| Ask::ClaimLine { answer }).await
    }

    /// Writes that a line that was taken has a clip. Answers whether it was still the
    /// taker's line.
    pub fn line_begun(
        &self,
        id: String,
        clip: (u64, String),
        asked: (String, String),
        event_id: Option<u64>,
    ) -> impl Future<Output = Result<bool, Unavailable>> + use<> {
        // Enqueue before the Herald can release this clip. Waiting for the write
        // must not hold the Herald lock.
        let (answer, reply) = oneshot::channel();
        let queued = self.enqueue(Ask::LineBegun {
            id,
            clip,
            asked,
            event_id,
            answer,
        });
        async move {
            queued?;
            reply
                .await
                .map_err(|_| Unavailable::new("the agent did not answer".into()))?
        }
    }

    /// Writes how a line that was taken ended. Answers whether it was still the taker's.
    pub async fn line_ended(
        &self,
        id: String,
        clip: Option<u64>,
        outcome: Result<Spoke, String>,
    ) -> Result<bool, Unavailable> {
        self.ask(|answer| Ask::LineEnded {
            id,
            clip,
            outcome,
            answer,
        })
        .await
    }

    /// Records the announcement through its agent's writer after publishing it.
    pub fn line_announced(&self, clip: u64, event_id: u64, across: bool) {
        let (answer, _) = oneshot::channel();
        let _ = self.enqueue(Ask::LineAnnounced {
            clip,
            event_id,
            across,
            answer,
        });
    }

    pub(crate) fn mirror_playback(&self, book: Arc<Receipts>) {
        self.send_if_running(Ask::MirrorPlayback(book));
    }

    /// What the agent is doing, as it last said.
    /// Asks something of the agent's artifacts. The inner error is what the rules refuse.
    pub async fn artifact(&self, want: Want) -> Result<Result<Done, Refused>, Unavailable> {
        let want = Box::new(want);
        self.ask(|answer| Ask::Artifact { want, answer }).await
    }

    /// Gives the agent the library it had where it comes from. The inner error is an
    /// artifact that cannot be taken.
    pub async fn take_library(
        &self,
        artifacts: Vec<(Value, Vec<Value>)>,
    ) -> Result<Result<usize, String>, Unavailable> {
        self.ask(|answer| Ask::TakeLibrary { artifacts, answer })
            .await
    }

    /// Holds the agent's mailbox: nothing starts by itself until it is resumed.
    pub async fn hold(&self, by: Control) -> Result<(), Unavailable> {
        self.ask(|answer| Ask::Hold { by, answer }).await
    }

    /// Gives the agent the plans it had where it comes from. The inner error is a plan
    /// that cannot be taken.
    pub(crate) async fn take_plans(
        &self,
        source: String,
        plans: Vec<crate::edge::MovedPlan>,
    ) -> Result<Result<usize, String>, Unavailable> {
        self.ask(|answer| Ask::TakePlans {
            source,
            plans,
            answer,
        })
        .await
    }

    /// Writes a file the agent published into its log. Its bytes are kept already.
    pub async fn publish(&self, asset: Asset) -> Result<(), Unavailable> {
        self.ask(|answer| Ask::Publish {
            assets: vec![asset],
            answer,
        })
        .await
    }

    pub(crate) async fn publish_portraits(&self, assets: [Asset; 2]) -> Result<(), Unavailable> {
        self.ask(|answer| Ask::Publish {
            assets: Vec::from(assets),
            answer,
        })
        .await
    }

    /// Answers the goal tool from this agent's goals.
    pub(crate) async fn bookkeeping(
        &self,
        cmd: crate::bookkeeping::Command,
    ) -> Result<ToolAnswer, Unavailable> {
        self.ask(|answer| Ask::Bookkeeping { cmd, answer }).await
    }

    pub async fn goal(&self, ask: goaltool::Ask) -> Result<ToolAnswer, Unavailable> {
        self.goal_as(ask, GoalCaller::Default).await
    }
    pub async fn goal_as(
        &self,
        ask: goaltool::Ask,
        caller: GoalCaller,
    ) -> Result<ToolAnswer, Unavailable> {
        self.ask(|answer| Ask::Goal {
            ask,
            caller,
            answer,
        })
        .await
    }

    /// Reads the agent's full plan list, lazily waking a dormant agent only when its cached
    /// `GoalBook` is dehydrated or uninitialized (`glanced`).
    pub async fn goal_list(&self, now_ms: i64) -> Result<Value, Unavailable> {
        let view = self.view();
        if view.broken.is_some()
            || (!view.glanced && (view.books.goals.is_empty() || !view.books.goals.is_dehydrated()))
        {
            return Ok(view.books.goals.list(now_ms));
        }
        self.ask(|answer| Ask::GoalList { now_ms, answer }).await
    }

    /// Reads the agent's active or paused plan for client display, lazily waking a dormant agent
    /// only when it has an active/paused plan whose cached `GoalBook` is dehydrated (or `glanced`).
    pub async fn goal_show_for_client(&self, now_ms: i64) -> Result<Value, Unavailable> {
        let view = self.view();
        if view.broken.is_some()
            || (!view.glanced
                && (!view.books.goals.has_active_or_paused()
                    || !view.books.goals.active_or_paused_needs_hydration()))
        {
            return Ok(view.books.goals.show_for_client(now_ms));
        }
        self.ask(|answer| Ask::GoalShowForClient { now_ms, answer })
            .await
    }

    /// Reads one full plan by id, lazily waking a dormant agent only when it owns that plan and
    /// its cached `GoalBook` is dehydrated (or `glanced`).
    pub async fn goal_get(
        &self,
        plan_id: String,
        now_ms: i64,
    ) -> Result<Option<Value>, Unavailable> {
        let view = self.view();
        if view.broken.is_some()
            || (!view.glanced
                && (view.books.goals.plan(&plan_id).is_none()
                    || !view.books.goals.plan_needs_hydration(&plan_id)))
        {
            return Ok(view.books.goals.get(&plan_id, now_ms));
        }
        self.ask(|answer| Ask::GoalGet {
            plan_id,
            now_ms,
            answer,
        })
        .await
    }

    /// Reads one version of a goal's document, lazily waking a dormant agent only when it owns
    /// that plan and its cached documents are dehydrated (or `glanced`).
    pub async fn goal_read_document(
        &self,
        plan_id: String,
        name: String,
        revision: Option<i64>,
    ) -> Result<Result<Value, String>, Unavailable> {
        let view = self.view();
        if view.broken.is_some()
            || (!view.glanced
                && (view.books.goals.plan(&plan_id).is_none()
                    || !view.books.goals.documents_are_dehydrated()))
        {
            return Ok(view
                .books
                .goals
                .read(&plan_id, &name, revision)
                .map_err(|why| why.to_string()));
        }
        self.ask(|answer| Ask::GoalReadDocument {
            plan_id,
            name,
            revision,
            answer,
        })
        .await
    }

    pub fn view(&self) -> Arc<View> {
        self.view.borrow().clone()
    }

    /// Reads the cached `View` and current dormancy state without ever waking a dormant worker.
    pub fn peek_dormant_or_running<T>(&self, read: impl FnOnce(&View, bool) -> T) -> T {
        let view = self.view.borrow().clone();
        let dormant = self.is_dormant();
        read(&view, dormant)
    }

    /// Returns the agent's cached `Books` when its authoritative `View` is already loaded
    /// (whether running or parked in `Dormant`), without waking a dormant worker thread.
    pub fn books_if_loaded(&self) -> Option<Arc<Books>> {
        let view = self.view.borrow().clone();
        (view.broken.is_none() && !view.glanced).then(|| view.books.clone())
    }

    /// Tells the agent's thread what the agent now is: its name, whether it is muted or put
    /// away, its model. Does not wait; `taken` is done when the thread has it.
    pub fn amended(&self, record: AgentRecord, taken: oneshot::Sender<()>) {
        // Restore (unarchive) wakes a dormant agent; edits to an already-dormant archived agent
        // update its stored setup in place without spawning an OS thread.
        if record.archived_at_ms.is_none() {
            let _ = self.send_or_wake(Ask::Amended {
                record: Box::new(record),
                taken,
            });
            return;
        }
        let mut slot = self.slot.lock().unwrap_or_else(PoisonError::into_inner);
        match &mut *slot {
            ChannelState::Running(tx) => {
                let _ = tx.send(Ask::Amended {
                    record: Box::new(record),
                    taken,
                });
            }
            ChannelState::Dormant(dormant) => {
                let (reopen, _, _, _) = apply_record_to_setup(&mut dormant.setup, record);
                if reopen {
                    dormant.books = None;
                }
                let _ = taken.send(());
            }
            ChannelState::Closed => {}
        }
    }

    /// Tells the agent's thread that the login of its tool has changed. Does not wait.
    pub fn login_changed(&self) {
        self.send_if_running(Ask::LoginChanged);
    }

    /// What a terminal on the agent's own tool is started with.
    pub async fn terminal_facts(&self) -> Result<TerminalFacts, Unavailable> {
        self.ask(|answer| Ask::TerminalFacts { answer }).await
    }

    /// Tells the agent's thread that a terminal on its tool was opened, or closed. Does
    /// not wait.
    pub async fn open_terminal(&self) -> Result<TerminalLease, Unavailable> {
        self.ask(|answer| Ask::OpenTerminal { answer }).await
    }

    /// Tells the agent's thread that nothing of its tool may run for a while: the account
    /// is out, and another is about to be put in place. Does not wait.
    pub fn stop_for_an_account(&self) {
        self.send_if_running(Ask::AccountStop);
    }

    /// Tells the agent's thread that its turn, which waited for an account, is taken up.
    /// Does not wait.
    pub fn account_back(&self) {
        self.send_if_running(Ask::AccountBack);
    }

    /// Tells the agent's thread that its turn waits for an account that serves its model,
    /// while the account now active serves the other turns of the tool. Does not wait.
    pub fn account_held(&self) {
        self.send_if_running(Ask::AccountHeld);
    }

    /// Tells the agent's thread that its turn, which waited for an account whose plan
    /// offers its model, ends: there is none. Does not wait.
    pub fn account_end(&self) {
        self.send_if_running(Ask::AccountEnd);
    }

    /// Has fields put on an item of what is shown of the agent's turn: the explanation of
    /// a tool's use on its row. Does not wait.
    pub fn explained(&self, item: String, fields: Value) {
        self.send_if_running(Ask::Explained { item, fields });
    }

    /// The fleet is a serial worker. Wait for the principal's mailbox reply before
    /// releasing any reservation. The actor never asks the fleet to handle this command.
    pub(crate) fn delegation(
        &self,
        command: DelegationCommand,
    ) -> Result<DelegationState, Unavailable> {
        self.delegation_reply(command)?
    }
    /// A mailbox timeout is distinct from a refusal returned by the actor.
    /// Do not undo a START that might still be executing.
    pub(crate) fn delegation_reply(
        &self,
        command: DelegationCommand,
    ) -> Result<Result<DelegationState, Unavailable>, Unavailable> {
        // Three seconds allows a durable append while bounding how long this
        // single fleet worker can delay unrelated requests per mailbox ask.
        self.enqueue_delegation(command)?
            .recv_timeout(Duration::from_secs(3))
            .map_err(|e| Unavailable::new(format!("delegation mailbox unavailable: {e}")))
    }
    pub(crate) fn enqueue_delegation(
        &self,
        command: DelegationCommand,
    ) -> Result<mpsc::Receiver<Result<DelegationState, Unavailable>>, Unavailable> {
        let (answer, reply) = mpsc::channel();
        self.enqueue(Ask::Delegation { command, answer })?;
        Ok(reply)
    }

    /// Ends the agent's thread, waiting for it no longer than `within`. Its turn, if one runs,
    /// is not touched. Every attempt waits on the same reply, including after a timeout.
    pub fn close(&self, within: Duration) -> bool {
        let mut state = self.close.lock();
        if matches!(*state, Closing::Open | Closing::Preparing) {
            let running = {
                let mut slot = self.slot.lock().unwrap_or_else(PoisonError::into_inner);
                match &*slot {
                    ChannelState::Running(tx) => Some(tx.clone()),
                    ChannelState::Dormant(_) | ChannelState::Closed => {
                        *slot = ChannelState::Closed;
                        None
                    }
                }
            };
            let Some(tx) = running else {
                *state = Closing::Closed;
                self.close.changed.notify_all();
                return true;
            };
            *state = Closing::Requested;
            // A failed send drops the reply and takes the lock to mark the thread closed.
            drop(state);
            let _ = tx.send(Ask::Close(CloseReply(self.close.clone())));
            state = self.close.lock();
        }
        let (state, _) = self
            .close
            .changed
            .wait_timeout_while(state, within, |state| *state == Closing::Requested)
            .unwrap_or_else(PoisonError::into_inner);
        *state == Closing::Closed
    }
}

/// What an agent that has never run a turn is doing: nothing, and nothing waits.
pub(crate) fn never_ran() -> Status {
    Status {
        moved: None,
        live: None,
        last: None,
        interrupted_since_ms: None,
        waiting: Vec::new(),
        queue_depth: 0,
        listed_queue_depth: 0,
        paused: false,
        queue_revision: 0,
        stop_generation: 0,
        head_revision: 0,
        backend_session: None,
        label: String::new(),
        label_at_ms: None,
        resting: None,
        context_tokens: None,
        last_compaction: None,
        completed_at_ms: None,
        answered_by: None,
        arrived: false,
        note: None,
    }
}
