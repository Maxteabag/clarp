//! Retry scheduling, network watches, and account-pool waiting.

use super::*;

impl Actor {
    /// When the turn that waits for its next attempt is to be tried again. `None`: no turn
    /// waits for that.
    pub fn retry_at(&self) -> Option<i64> {
        if self.moved().is_some()
            || self.recorder.agent().import_held()
            || (self.recorder.transit_held() && self.recorder.agent().checkpointed_for_transit())
        {
            return None;
        }
        match self.recorder.agent().live() {
            // A turn whose launch was refused, and whose count a Host that started since has
            // not: the Python Host's queue tries it at once when it starts (R121).
            Some(Turn::Parked(parked)) if self.refusal_uncounted(parked) => Some(parked.since_ms),
            // A turn that waits for the network: when it is checked next, or tried again.
            Some(Turn::Parked(parked)) if parked.wait.is_for_the_network() => {
                self.network_of(parked).map(|watch| watch.next.at())
            }
            Some(Turn::Parked(parked)) => Some(parked.wait.until_ms()),
            _ => None,
        }
    }

    /// Whether the turn waits on a refusal of its launch (R121) that this Host has not counted.
    pub(super) fn refusal_uncounted(&self, parked: &Parked) -> bool {
        self.r121_wait(parked)
            && self
                .refused
                .as_ref()
                .is_none_or(|(counted, _)| *counted != parked.id)
    }

    /// Only R121 waits can be restarted early. A queued handoff keeps its recorded deadline.
    pub(super) fn r121_wait(&self, parked: &Parked) -> bool {
        self.refused_launch(parked) && self.recorder.agent().handoff_launch_failures().is_none()
    }

    /// Whether the turn waits on a pre-spawn failure outside the call-opening policy.
    pub(super) fn refused_launch(&self, parked: &Parked) -> bool {
        parked.kind == failures::NOT_STARTED
            && matches!(parked.wait, Wait::Retry { .. })
            && self
                .live
                .as_ref()
                .is_some_and(|live| live.turn == parked.id && !live.opening)
    }

    /// Starts the next attempt of a turn whose wait is over. Nothing happens before then. A
    /// turn that waits for the network has it checked first ([`Action::CheckNetwork`]).
    pub fn retry_due(&mut self, now_ms: i64) -> Result<Outputs, ActorError> {
        if self.retry_at().is_none_or(|at| at > now_ms) {
            return Ok(Outputs::default());
        }
        let (watch, until_ms) = match self.recorder.agent().live() {
            Some(Turn::Parked(parked)) => (self.network_of(parked), parked.wait.until_ms()),
            _ => (None, 0),
        };
        // The latest a wait for the network lasts when no check of it answers: a check that
        // never came back (its thread hung or died) does not keep the turn waiting for ever.
        let unanswered_until = until_ms.saturating_add(recovery::NETWORK_ANSWER_MS);
        match watch {
            Some(
                watch @ NetworkWatch {
                    next: NetworkStep::Retry(_),
                    ..
                },
            ) => self.retry_as(now_ms, watch.gone),
            Some(
                watch @ NetworkWatch {
                    next: NetworkStep::Asked(_),
                    ..
                },
            ) if now_ms >= unanswered_until => {
                let turn = watch.turn;
                self.give_up_waiting(turn, Command::NetworkGone { turn }, now_ms)
            }
            Some(watch) => {
                // A check asked for after that (a Host that started again late) is given its
                // whole time to answer.
                let answer_by = now_ms + recovery::NETWORK_ANSWER_MS;
                let answer_by = if now_ms < unanswered_until {
                    answer_by.min(unanswered_until)
                } else {
                    answer_by
                };
                self.network = Some(NetworkWatch {
                    next: NetworkStep::Asked(answer_by),
                    ..watch
                });
                Ok(Outputs {
                    actions: vec![Action::CheckNetwork {
                        turn: watch.turn,
                        attempts: watch.attempts,
                    }],
                    ..Outputs::default()
                })
            }
            None => self.retry(now_ms),
        }
    }

    /// What this Host knows of the network for a turn that waits for it: `None` for a turn
    /// that waits for something else. A wait nothing is known of yet is checked at once.
    pub(super) fn network_of(&self, parked: &Parked) -> Option<NetworkWatch> {
        if !parked.wait.is_for_the_network() {
            return None;
        }
        let known = self
            .network
            .filter(|watch| watch.turn == parked.id && watch.attempts == parked.attempts);
        Some(known.unwrap_or(NetworkWatch {
            turn: parked.id,
            attempts: parked.attempts,
            gone: false,
            next: NetworkStep::Check(parked.since_ms),
        }))
    }

    /// Whether the turn waits for the network, and a check found it gone.
    pub fn network_gone(&self) -> bool {
        match self.recorder.agent().live() {
            Some(Turn::Parked(parked)) => self.network_of(parked).is_some_and(|watch| watch.gone),
            _ => false,
        }
    }

    /// What the Host found when it checked the network for this turn, which waits for it
    /// after this many attempts ([`Action::CheckNetwork`]): `up`, the machine reaches the
    /// provider of the agent's tool. Where it does, the turn is tried again
    /// (`recovery::after_network_check`); where it does not, it waits on and says that it
    /// waits for the network, until the wait is over and the turn ends. An answer that comes
    /// late, that is of another wait of the turn, or that nobody asked for, changes nothing.
    pub fn network_checked(
        &mut self,
        turn: TurnId,
        attempts: u32,
        up: bool,
        now_ms: i64,
    ) -> Result<Outputs, ActorError> {
        let mut out = Outputs::default();
        let Some(Turn::Parked(parked)) = self.recorder.agent().live() else {
            return Ok(out);
        };
        let Wait::Network { until_ms, resume } = parked.wait else {
            return Ok(out);
        };
        let failed_at = parked.since_ms;
        let Some(watch) = self.network_of(parked).filter(|watch| {
            watch.turn == turn
                && watch.attempts == attempts
                && matches!(watch.next, NetworkStep::Asked(_))
        }) else {
            return Ok(out);
        };
        let next = recovery::after_network_check(recovery::Checked {
            up,
            timed_out: parked.kind == failures::TIMEOUT,
            was_gone: watch.gone,
            attempt: parked.attempts,
            account_waits: parked.account.count,
            offline: parked.offline,
            until_ms,
            resume,
            now_ms,
        });
        match next {
            recovery::Next::Retry { after_ms, .. } if after_ms <= 0 => {
                self.retry_as(now_ms, watch.gone)
            }
            // Counted from the failure, as any wait between two attempts is.
            recovery::Next::Retry { after_ms, .. } => {
                self.network = Some(NetworkWatch {
                    next: NetworkStep::Retry((failed_at + after_ms).max(now_ms)),
                    ..watch
                });
                out.changed.status = true;
                Ok(out)
            }
            recovery::Next::Offline { check_at_ms } => {
                self.network = Some(NetworkWatch {
                    gone: true,
                    next: NetworkStep::Check(check_at_ms),
                    ..watch
                });
                // What it waits for is shown as soon as it is known.
                if !watch.gone {
                    self.show_turn(now_ms);
                    out.changed.status = true;
                }
                Ok(out)
            }
            recovery::Next::NetworkGone => {
                self.give_up_waiting(turn, Command::NetworkGone { turn }, now_ms)
            }
            _ => self.give_up_waiting(turn, Command::WaitOver { turn }, now_ms),
        }
    }

    /// The turn that waits ends on the failure it waited on, the way `command` says.
    pub(super) fn give_up_waiting(
        &mut self,
        turn: TurnId,
        command: Command,
        now_ms: i64,
    ) -> Result<Outputs, ActorError> {
        let Some(Turn::Parked(parked)) = self.recorder.agent().live() else {
            return Ok(Outputs::default());
        };
        let kind = parked.kind.clone();
        let reason = match command {
            Command::NetworkGone { .. } => failures::network_gone(&parked.reason),
            _ => parked.reason.clone(),
        };
        let model = self.turn_model().unwrap_or_default();
        let Some(live) = self.live.as_ref().filter(|live| live.turn == turn) else {
            return Ok(Outputs::default());
        };
        let told = failure_marker(Failure {
            turn,
            message_id: &live.message_id,
            origin: &live.origin,
            kind: &kind,
            reason: &reason,
            model: &model,
            trace_id: live.trace_id.clone(),
            resets: None,
        });
        self.finish_waiting_as(turn, told, command, now_ms)
    }

    /// Gives the actor the pool of its tool's accounts.
    pub fn pooled(&mut self, pool: Arc<dyn Pooled>) {
        self.pool = Some(pool);
    }

    /// The turn waits for an account that serves its model, while the account now active
    /// serves the other turns of the tool: said so until its next attempt begins.
    pub fn held_for_its_model(&mut self) {
        self.for_its_model = true;
    }

    pub(super) fn model_waited_for(&self) -> Option<String> {
        (self.for_its_model || self.parked_for_its_plan())
            .then(|| self.turn_model().unwrap_or_default())
    }

    /// The turn waits for an account because the provider said the active one's plan does not
    /// offer its model: it waits for that model, not for usage.
    pub fn parked_for_its_plan(&self) -> bool {
        matches!(
            self.recorder.agent().live(),
            Some(Turn::Parked(parked))
                if parked.wait.is_for_an_account() && parked.kind == failures::ACCOUNT_PLAN
        )
    }

    /// The turn that waits for an account, and since when it has, where one does.
    pub fn waits_for_an_account(&self) -> Option<(TurnId, i64)> {
        let live = self.recorder.agent().live()?;
        match live {
            Turn::Parked(parked) if parked.wait.is_for_an_account() => {
                Some((parked.id, live.account_waits().since_ms?))
            }
            _ => None,
        }
    }

    /// When the account the turn that waits for one ran out on has usage again, where its
    /// tool said so.
    pub fn waits_until_reset(&self) -> Option<i64> {
        match self.recorder.agent().live() {
            Some(Turn::Parked(parked)) => parked.wait.resets_at_ms(),
            _ => None,
        }
    }

    /// The launch of the turn's attempt is held until an account serves it, or is no
    /// longer: those who watch the turn are shown that it waits for an account.
    pub fn held_for_an_account(&mut self, held: bool, now_ms: i64) {
        self.held_for_an_account = held;
        if !held {
            // Whatever it waited for, it begins now.
            self.for_its_model = false;
        }
        self.show_turn(now_ms);
    }

    /// The account the agent's tool runs on is out, and the owner's selector is about to
    /// put another in place: nothing of the tool may run while it does. A turn that runs is
    /// stopped, and waits for an account like a turn that failed on its own; the pool is
    /// told when nothing of it runs any more. A turn that waits already, or no turn at all,
    /// has nothing to stop: the pool is told so at once.
    pub fn stop_for_an_account(&mut self, now_ms: i64) -> Result<Outputs, ActorError> {
        let mut out = Outputs::default();
        let runs = match self.recorder.agent().live() {
            Some(Turn::Starting(turn)) => Some(turn.id),
            Some(Turn::Running(turn)) => Some(turn.id),
            _ => None,
        };
        let live = self.live.as_mut().filter(|live| !live.over);
        match (runs, live) {
            (Some(turn), Some(live)) if live.turn == turn => {
                live.for_account = true;
                out.actions.push(Action::Stop {
                    turn,
                    socket: self.profile.socket_path_of(turn, live.attempt),
                    grace_ms: self.profile.stop_grace_ms,
                });
            }
            _ => {
                if let Some(pool) = &self.pool {
                    pool.stopped(now_ms);
                }
            }
        }
        Ok(out)
    }

    /// The turn that waits for an account ends on the failure it waits on, with what the
    /// provider said: its plan does not offer the turn's model, and the owner's selector
    /// found no account whose plan does. A turn that waits for anything else waits on.
    pub fn end_waiting(&mut self, now_ms: i64) -> Result<Outputs, ActorError> {
        let waits = match self.recorder.agent().live() {
            Some(Turn::Parked(parked)) if parked.wait.is_for_an_account() => Some((
                parked.id,
                parked.kind.clone(),
                parked.reason.clone(),
                resets_of(parked),
            )),
            _ => None,
        };
        let Some((turn, kind, reason, resets)) = waits else {
            return Ok(Outputs::default());
        };
        let model = self.turn_model().unwrap_or_default();
        let Some(live) = self.live.as_ref().filter(|live| live.turn == turn) else {
            return Ok(Outputs::default());
        };
        // What is said of the end, as of an attempt that failed and is not tried again.
        let told = failure_marker(Failure {
            turn,
            message_id: &live.message_id,
            origin: &live.origin,
            kind: &kind,
            reason: &reason,
            model: &model,
            trace_id: live.trace_id.clone(),
            resets,
        });
        self.finish_waiting(turn, told, now_ms)
    }

    pub(super) fn finish_waiting(
        &mut self,
        turn: TurnId,
        told: Option<Entry>,
        now_ms: i64,
    ) -> Result<Outputs, ActorError> {
        self.finish_waiting_as(turn, told, Command::WaitOver { turn }, now_ms)
    }

    /// The turn that waits ends the way `command` says, with `told` under it.
    pub(super) fn finish_waiting_as(
        &mut self,
        turn: TurnId,
        told: Option<Entry>,
        command: Command,
        now_ms: i64,
    ) -> Result<Outputs, ActorError> {
        let mut out = Outputs::default();
        let Some(live) = self.live.as_mut().filter(|live| live.turn == turn) else {
            return Ok(out);
        };
        let mut batch = self.recorder.batch();
        if batch.command(command, now_ms).is_err() {
            return Ok(out);
        }
        self.network = None;
        if let Some(notice) = told {
            if closed_by_marker(&live.last_row, &live.message_id) {
                live.last_row = notice.id().to_string();
            }
            batch.item(written(&notice, now_ms)?);
        }
        if let Some(end) = closing(
            &mut batch,
            turn,
            &live.last_row,
            Facts {
                notes: notes_of(self.turn_notes, turn),
                ..live.facts()
            },
        ) {
            cut_off(
                &mut batch,
                &mut live.calls,
                &live.first_written,
                &end,
                now_ms,
            )?;
            batch.item(written(&end, now_ms)?);
        }
        let effects = batch.commit()?.effects;
        self.unstored_changes = 0;
        out.changed.conversation = true;
        out.changed.status = true;
        out.changed.queue = true;
        self.forget_live();
        self.carry_out(effects, &mut out, now_ms)?;
        Ok(out)
    }

    /// The login of the agent's tool has changed: a turn that waits for an account is tried
    /// on the one that is there now. A turn that waits for anything else goes on waiting.
    pub fn login_changed(&mut self, now_ms: i64) -> Result<Outputs, ActorError> {
        match self.recorder.agent().live() {
            Some(Turn::Parked(parked)) if parked.wait.is_for_an_account() => self.retry(now_ms),
            _ => Ok(Outputs::default()),
        }
    }

    /// Starts the next attempt of the turn that waits for one.
    pub(super) fn retry(&mut self, now_ms: i64) -> Result<Outputs, ActorError> {
        self.retry_as(now_ms, false)
    }

    /// Starts the next attempt of the turn that waits for one. `network_back`: it waited for
    /// the network, which was gone and is back.
    pub(super) fn retry_as(&mut self, now_ms: i64, network_back: bool) -> Result<Outputs, ActorError> {
        if let Some(out) = self.settle_moved_wait(now_ms)? {
            return Ok(out);
        }
        let mut out = Outputs::default();
        if self.recorder.agent().import_held()
            || (self.recorder.transit_held() && self.recorder.agent().checkpointed_for_transit())
        {
            return Ok(out);
        }
        let Some(Turn::Parked(parked)) = self.recorder.agent().live() else {
            return Ok(out);
        };
        let turn = parked.id;
        // An older Host could already have parked this handoff ten or more times under
        // R121's alternating-refusal limit. Finish it on recovery without another launch.
        if let Some(failures) = self.recorder.agent().handoff_launch_failures()
            && failures >= launch_refused::HANDOFF_GIVE_UP
            && self.refused_launch(parked)
            && let Some(live) = self.live.as_ref()
        {
            let text = handoff_notice(failures, &parked.reason, failures::NOT_STARTED);
            let told = never_run(turn, &live.message_id, text, live.trace_id.clone());
            return self.finish_waiting(turn, Some(told), now_ms);
        }
        let mut batch = self.recorder.batch();
        let command = if network_back {
            Command::NetworkBack { turn }
        } else {
            Command::TurnRetried { turn }
        };
        if batch.command(command, now_ms).is_err() {
            return Ok(out);
        }
        self.network = None;
        // The next attempt has a spool of its own, read from its beginning. The cursor goes in
        // the same batch as the retry, always: it marks in the log where the attempt began, and
        // the replay after a restart seeds the attempt from what the log held before it
        // (`said::unfollowed_at_start`, which asserts it).
        batch.cursor(turn, 0, now_ms);
        let effects = batch.commit()?.effects;
        out.changed.status = true;
        self.carry_out(effects, &mut out, now_ms)?;
        Ok(out)
    }
}
