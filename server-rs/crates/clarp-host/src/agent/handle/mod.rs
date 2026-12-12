//! The handle of an agent: what the rest of the Host asks of an agent's thread, through its
//! mailbox, and what it reads of it without asking (its view, its glance).

use super::*;

mod log;
mod services;

pub(super) use log::CommittedLogSlot;

/// Cache stamp for settled/committed conversation rows of an agent.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct PairCacheStamp {
    pub(crate) conversation_id: String,
    pub(crate) head_revision: u64,
}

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
                    self.committed_log.clone(),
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
}

mod queue;
pub(crate) use queue::never_ran;
