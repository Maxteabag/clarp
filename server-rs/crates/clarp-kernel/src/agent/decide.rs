//! Pure command validation and decision logic for [`Agent`].

use crate::control::Control;
use crate::steering::Stage;
use crate::turn::{
    Activity, Admission, Outcome, Parked, Queued, RunOutcome, Turn, TurnEvent, TurnId, Wait,
};

use super::types::gives_back;
use super::{
    Agent, AgentEvent, Command, DRAINED, Decision, Effect, Refusal, TAKEN_FOR_NOTHING,
    TRANSIT_CHECKPOINT, TransitAttempt, preempted_by,
};

impl Agent {
    /// Says what a command does, without doing it.
    pub fn decide(&self, command: Command, now_ms: i64) -> Result<Decision, Refusal> {
        self.decide_with_transit_hold(command, now_ms, false)
    }

    /// A transient Host cutover can fence dispatch without changing the replayable state.
    pub(crate) fn decide_with_transit_hold(
        &self,
        command: Command,
        now_ms: i64,
        transit_held: bool,
    ) -> Result<Decision, Refusal> {
        // Work on a copy and move it only through `apply`, so that what is decided here is, by
        // construction, what a replay of the events will rebuild.
        let mut work = Work {
            agent: self.clone(),
            decision: Decision::default(),
            transit_held,
        };
        let start_waiting = matches!(&command, Command::StopAndStartWaiting { .. });
        match command {
            Command::SetMoved { to } => {
                match (&work.agent.moved, &to) {
                    (Some(mark), Some(to)) if &mark.to != to => {
                        return Err(Refusal::AlreadyMoved(mark.clone()));
                    }
                    (Some(_), Some(_)) | (None, None) => return Ok(work.decision),
                    _ => {}
                }
                work.record(AgentEvent::MoveMarked {
                    mark: to.map(|to| crate::agent_moves::Mark { to, at: now_ms }),
                });
            }
            Command::HoldUnsentForMove { turn } => {
                if work.agent.moved.is_none() || work.agent.unsent(turn).is_none() {
                    return Err(Refusal::UnsentNotProven(turn));
                }
                work.record(AgentEvent::HeldUnsentForMove { turn });
            }
            Command::InterruptMovedRetry { turn } => {
                work.parked(turn)?;
                work.record(AgentEvent::Turn {
                    turn,
                    change: TurnEvent::Settled {
                        outcome: Outcome::Interrupted {
                            reason: crate::agent_moves::MOVED.into(),
                        },
                        at_ms: now_ms,
                    },
                });
            }
            Command::Accept {
                message_seq,
                origin,
                admission,
                coordination,
                user_word,
            } => {
                work.agent.require_here()?;
                // The import hold defers execution without changing mailbox priority.
                let admission = if work.agent.import_held {
                    Admission::Background
                } else {
                    admission
                };
                let turn = TurnId(work.agent.next_turn);
                let (queued, mut accepted) =
                    Queued::accept(turn, message_seq, origin, admission, now_ms);
                let resumes_while_busy =
                    work.agent.live.is_some() && work.agent.continues_user_queue(&queued);
                if let TurnEvent::Accepted {
                    coordination: mark,
                    user_word: priority,
                    ..
                } = &mut accepted
                {
                    *mark = coordination;
                    if user_word {
                        *priority = Some(true);
                    }
                }
                work.record(AgentEvent::Turn {
                    turn,
                    change: accepted,
                });
                // A busy agent takes the fresh message in normal queue order. An idle
                // agent starts it past the hold before releasing the older items.
                if resumes_while_busy {
                    work.resume_user_queue(now_ms);
                }
                if admission == Admission::Direct {
                    // The live turn makes way. One that is already on its way out is left to it.
                    work.stop_live(Control::by(preempted_by(turn)), now_ms);
                }
            }
            Command::Join { turn, join } => {
                work.agent.require_here()?;
                // No newer follow-up can jump a waiting send released by Stop, nor an older
                // message of the user's that waits (issue 839). This is an admission rule, so
                // a log that already recorded a join can still replay.
                if !work.agent.can_join(turn, &join)
                    || work.agent.stop_released.range(..turn).next().is_some()
                    || (!join.together && !work.agent.older_words_waiting(turn).is_empty())
                {
                    return Err(Refusal::NotWaiting(turn));
                }
                work.record(AgentEvent::Joined { turn, join });
            }
            Command::JoinRead { turn } => {
                if !work
                    .agent
                    .joins
                    .get(&turn)
                    .is_some_and(|join| join.stage == Stage::Pending)
                {
                    return Err(Refusal::NotWaiting(turn));
                }
                let continues = work
                    .agent
                    .mailbox
                    .iter()
                    .find(|queued| queued.id == turn)
                    .is_some_and(|queued| work.agent.continues_user_queue(queued));
                work.record(AgentEvent::JoinRead {
                    turn,
                    at_ms: now_ms,
                });
                // A recovered read of a pre-Stop message can empty the queue.
                // The recovery itself must leave the Stop's pause in force.
                if continues {
                    work.resume_user_queue(now_ms);
                }
            }
            Command::JoinSettled { turn } => {
                if !work
                    .agent
                    .joins
                    .get(&turn)
                    .is_some_and(|join| join.stage.read_at().is_some())
                {
                    return Err(Refusal::NotLive(turn));
                }
                work.record(AgentEvent::JoinSettled { turn });
            }
            Command::Withdraw { turn, by } => {
                if work.agent.joins.contains_key(&turn)
                    || !work.agent.mailbox.iter().any(|queued| queued.id == turn)
                {
                    return Err(Refusal::NotWaiting(turn));
                }
                work.record(AgentEvent::Turn {
                    turn,
                    change: TurnEvent::Settled {
                        outcome: Outcome::Withdrawn { by: by.clone() },
                        at_ms: now_ms,
                    },
                });
                work.let_go_of_nothing(&by, now_ms);
            }
            Command::Reword { turn, message_seq } => {
                if work.agent.joins.contains_key(&turn)
                    || !work.agent.mailbox.iter().any(|queued| queued.id == turn)
                {
                    return Err(Refusal::NotWaiting(turn));
                }
                work.record(AgentEvent::Reworded {
                    turn,
                    message_seq,
                    at_ms: now_ms,
                });
            }
            Command::SendNow { turn, by } => {
                work.agent.require_here()?;
                if work.agent.import_held
                    || !work.agent.mailbox.iter().any(|queued| queued.id == turn)
                {
                    return Err(Refusal::NotWaiting(turn));
                }
                if work.agent.live.is_some() {
                    return Err(Refusal::AtWork);
                }
                work.record(AgentEvent::SentNow {
                    turn,
                    by,
                    at_ms: now_ms,
                });
            }
            Command::TakeOver { turn, by } => {
                work.agent.require_here()?;
                let agent = &work.agent;
                let Some(queued) = agent.mailbox.iter().find(|queued| queued.id == turn) else {
                    return Err(Refusal::NotWaiting(turn));
                };
                // One already offered to the live turn's input, or chosen to take its place by
                // the tool's own takeover, is on its way into that turn: it cannot cut it.
                let offered = agent.joins.contains_key(&turn)
                    || agent
                        .selected_takeover
                        .as_ref()
                        .is_some_and(|selected| selected.into == turn);
                if agent.import_held || offered {
                    return Err(Refusal::NotWaiting(turn));
                }
                if !queued.origin.is_user_send() {
                    return Err(Refusal::NotTheOwners(turn));
                }
                if agent.live.is_some() && !agent.live_cuttable() {
                    return Err(Refusal::Uncuttable);
                }
                if agent.live.is_none() {
                    return Err(Refusal::NoTurn);
                }
                // Recorded as a send by hand, which an older build replays the same way.
                work.record(AgentEvent::SentNow {
                    turn,
                    by,
                    at_ms: now_ms,
                });
                // The live turn makes way, as for a direct message of the owner's: stopped by
                // a newer message, so the queue is not held. One already on its way out is
                // left to it.
                work.stop_live(Control::by(preempted_by(turn)), now_ms);
            }
            Command::Stop { by } | Command::StopAndStartWaiting { by } => {
                let release_waiting = start_waiting && by.actor == crate::control::USER;
                work.stop_live(by.clone(), now_ms);
                // A stop holds everything that waits, also what an earlier hold let through.
                // Even an already held mailbox observes a newer Stop. Listen-first
                // openings admitted under the previous Stop must lose authority.
                work.record(AgentEvent::Paused {
                    by: by.actor,
                    verified: by.verified,
                    reason: by.reason,
                    at_ms: now_ms,
                });
                if release_waiting && !work.agent.import_held {
                    let turns: Vec<_> = work
                        .agent
                        .waiting()
                        .filter(|queued| {
                            // An offered follow-up remains on the mailbox until its
                            // read is proved. If unread when the turn ends, let it run.
                            queued.origin.is_user_send()
                                && work
                                    .agent
                                    .selected_takeover
                                    .as_ref()
                                    .is_none_or(|selected| selected.into != queued.id)
                        })
                        .map(|queued| queued.id)
                        .collect();
                    if !turns.is_empty() {
                        work.record(AgentEvent::StopReleasedWaiting { turns });
                    }
                }
            }
            Command::Repair { by } => {
                // Nothing here holds a turn that nothing runs: there is nothing to give back.
                work.record(AgentEvent::Repaired {
                    by: by.actor,
                    verified: by.verified,
                    reason: by.reason,
                    released: String::new(),
                    at_ms: now_ms,
                });
            }
            Command::Resume { by } => {
                work.agent.require_here()?;
                if !work.agent.paused || (work.agent.import_held && by != crate::control::USER) {
                    return Err(Refusal::NotPaused);
                }
                work.record(AgentEvent::Resumed { by, at_ms: now_ms });
            }
            Command::Label { text } => {
                work.record(AgentEvent::Labelled {
                    text,
                    at_ms: now_ms,
                });
            }
            Command::RetireLabel { set_at_ms } => {
                if !work.agent.label.is_empty() && work.agent.label_at == Some(set_at_ms) {
                    work.record(AgentEvent::Labelled {
                        text: String::new(),
                        at_ms: now_ms,
                    });
                }
            }
            Command::Adopt {
                from,
                backend_session,
            } => {
                if work.agent.next_turn != 1 {
                    return Err(Refusal::AlreadyAtWork);
                }
                work.record(AgentEvent::Adopted {
                    from,
                    backend_session,
                    at_ms: now_ms,
                });
            }
            Command::TakeUp { backend_session } => {
                if work.agent.next_turn != 1 {
                    return Err(Refusal::AlreadyAtWork);
                }
                work.record(AgentEvent::TookUp {
                    backend_session,
                    at_ms: now_ms,
                });
            }
            Command::StartAgain => {
                work.agent.require_here()?;
                if work.agent.live.is_some() {
                    return Err(Refusal::AtWork);
                }
                work.record(AgentEvent::StartedAgain { at_ms: now_ms });
            }
            Command::HoldUnsentForTransit { turn } => {
                if !work.transit_held
                    || !matches!(&work.agent.live, Some(Turn::Parked(waiting))
                        if waiting.id == turn && !waiting.ran && waiting.wait.is_for_an_account())
                {
                    return Err(Refusal::UnsentNotProven(turn));
                }
                work.record(AgentEvent::HeldUnsentForMove { turn });
            }
            Command::ExpectTransitCheckpoint {
                checkpoint,
                recorded_work,
            } => {
                work.agent.require_here()?;
                let identity = match work.agent.live.as_ref() {
                    Some(Turn::Starting(source)) => (source.id, source.attempt),
                    Some(Turn::Running(source)) => (source.id, source.attempt),
                    _ => return Err(Refusal::TakeoverStale),
                };
                if !work.transit_held
                    || work.agent.stopping.is_some()
                    || (work.agent.live_worked && !recorded_work)
                    || identity != (checkpoint.turn, checkpoint.attempt)
                {
                    return Err(Refusal::TakeoverStale);
                }
                work.record(AgentEvent::TransitCheckpointExpected { checkpoint });
            }
            Command::ParkTransitCheckpoint { checkpoint } => {
                let turn = checkpoint.turn;
                if work.agent.transit_checkpoint != Some(checkpoint)
                    || work.agent.stopping.is_some()
                {
                    return Err(Refusal::TakeoverStale);
                }
                work.must_have_process(turn)?;
                work.running(turn, now_ms);
                work.record(AgentEvent::Turn {
                    turn,
                    change: TurnEvent::Parked {
                        wait: Wait::Retry {
                            until_ms: now_ms,
                            resume: true,
                        },
                        kind: TRANSIT_CHECKPOINT.into(),
                        reason: "provider checkpoint for backend Transit".into(),
                        at_ms: now_ms,
                    },
                });
            }
            Command::RunWaiting => {
                work.agent.require_here()?;
            }
            Command::ChangeTool {
                from,
                backend,
                selection,
                backend_session,
                opening,
            } => {
                work.agent.require_here()?;
                let resume = if work.transit_held {
                    work.agent
                        .parked_for_transit()
                        .map(|waiting| TransitAttempt {
                            turn: waiting.id,
                            attempt: waiting.attempts.saturating_add(1),
                        })
                } else {
                    None
                };
                if work.agent.live.is_some() && resume.is_none() {
                    return Err(Refusal::AtWork);
                }
                if !work.transit_held && !work.agent.mailbox.is_empty() {
                    return Err(Refusal::Waiting);
                }
                work.record(AgentEvent::ChangedTool {
                    from,
                    backend,
                    selection,
                    resume,
                    backend_session,
                    opening,
                    at_ms: now_ms,
                });
            }
            Command::RecordCompaction { turn, said } => {
                if work.agent.compaction_owed.as_ref().map(|owed| owed.id) != Some(turn) {
                    return Err(Refusal::NoCompactionOwed(turn));
                }
                work.record(AgentEvent::Compacted { turn, said });
            }
            Command::TurnStarted { turn } => {
                work.must_have_process(turn)?;
                if matches!(work.agent.live, Some(Turn::Starting(_))) {
                    work.record(AgentEvent::Turn {
                        turn,
                        change: TurnEvent::Moved {
                            activity: Activity::Thinking,
                            at_ms: now_ms,
                        },
                    });
                }
            }
            Command::StartFailed { turn, reason } => {
                work.must_have_process(turn)?;
                let outcome = match work.agent.stopping.clone() {
                    Some(by) => Outcome::stopped(by),
                    None => Outcome::not_started(reason),
                };
                work.record(AgentEvent::Turn {
                    turn,
                    change: TurnEvent::Settled {
                        outcome,
                        at_ms: now_ms,
                    },
                });
            }
            Command::TurnBound {
                turn,
                backend_session,
            } => {
                work.must_have_process(turn)?;
                work.running(turn, now_ms);
                work.record(AgentEvent::Turn {
                    turn,
                    change: TurnEvent::Bound { backend_session },
                });
            }
            Command::TurnMoved { turn, activity } => {
                work.must_have_process(turn)?;
                work.running(turn, now_ms);
                work.record(AgentEvent::Turn {
                    turn,
                    change: TurnEvent::Moved {
                        activity,
                        at_ms: now_ms,
                    },
                });
            }
            Command::TurnEnded { turn, outcome } => {
                work.must_have_process(turn)?;
                let outcome = match (work.agent.stopping.clone(), outcome) {
                    // Whatever the process said on its way out, it went because it was told to.
                    (Some(by), _) => Outcome::stopped(by),
                    (None, RunOutcome::Completed) => {
                        // A tool that finished before it said it had started did still run.
                        work.running(turn, now_ms);
                        Outcome::Completed
                    }
                    (None, RunOutcome::Failed { reason }) => Outcome::failed(reason),
                    (None, RunOutcome::Stopped { by }) => Outcome::stopped(Control::by(by)),
                    (None, RunOutcome::Interrupted { reason }) => Outcome::Interrupted { reason },
                };
                work.record(AgentEvent::Turn {
                    turn,
                    change: TurnEvent::Settled {
                        outcome,
                        at_ms: now_ms,
                    },
                });
            }
            Command::OfferTakeover {
                from,
                into,
                attempt,
            } => {
                if work.agent.selected_takeover.is_some()
                    || !work.agent.can_take_over(from, into, attempt)
                {
                    return Err(Refusal::TakeoverStale);
                }
                work.record(AgentEvent::TakeoverOffered {
                    from,
                    into,
                    attempt,
                });
            }
            Command::SelectTakeover { selected } => {
                if work.agent.selected_takeover.is_some()
                    || !work.agent.can_take_over(
                        selected.start.from,
                        selected.into,
                        selected.attempt,
                    )
                {
                    return Err(Refusal::TakeoverStale);
                }
                work.record(AgentEvent::TakeoverSelected { selected });
            }
            Command::ClearTakeover { from } => {
                if work
                    .agent
                    .selected_takeover
                    .as_ref()
                    .is_some_and(|selected| selected.start.from == from)
                {
                    work.record(AgentEvent::TakeoverCleared { from });
                }
            }
            Command::FinishTakeover { from } => {
                let Some(selected) = work.agent.selected_takeover.clone().filter(|selected| {
                    selected.start.from == from
                        && work
                            .agent
                            .can_take_over(from, selected.into, selected.attempt)
                }) else {
                    return Err(Refusal::TakeoverStale);
                };
                work.record(AgentEvent::Turn {
                    turn: from,
                    change: TurnEvent::Settled {
                        outcome: Outcome::Replaced {
                            by: selected.into,
                            trace: selected.trace,
                        },
                        at_ms: now_ms,
                    },
                });
                work.start_next_with(now_ms, Some(selected.start));
            }
            Command::TurnParked {
                turn,
                wait,
                kind,
                reason,
            } => {
                work.must_have_process(turn)?;
                let change = match work.agent.stopping.clone() {
                    // It went because it was told to: nothing is tried again.
                    Some(by) => TurnEvent::Settled {
                        outcome: Outcome::stopped(by),
                        at_ms: now_ms,
                    },
                    None => {
                        // A tool that failed before it said it had started did still run.
                        work.running(turn, now_ms);
                        TurnEvent::Parked {
                            wait,
                            kind,
                            reason,
                            at_ms: now_ms,
                        }
                    }
                };
                work.record(AgentEvent::Turn { turn, change });
            }
            // The next attempt's spool begins at 0: the writer of this command puts a cursor of
            // that spool at offset 0 in the same batch, which marks in the log where the attempt
            // began (the actor's replay after a restart seeds the attempt from it).
            Command::TurnRetried { turn } | Command::NetworkBack { turn } => {
                work.agent.require_here()?;
                let network_back = matches!(command, Command::NetworkBack { .. });
                let parked = work.parked(turn)?;
                // Only a turn that waited for the network has it come back.
                if network_back && !parked.wait.is_for_the_network() {
                    return Err(Refusal::NotOffline(turn));
                }
                let (message_seq, attempt) = (parked.message_seq, parked.attempts + 1);
                work.record(AgentEvent::Turn {
                    turn,
                    change: TurnEvent::Retried {
                        at_ms: now_ms,
                        network_back,
                    },
                });
                work.decision.effects.push(Effect::RetryTurn {
                    turn,
                    message_seq,
                    attempt,
                });
            }
            Command::WaitOver { turn } | Command::NetworkGone { turn } => {
                let parked = work.parked(turn)?;
                if matches!(command, Command::NetworkGone { .. })
                    && !parked.wait.is_for_the_network()
                {
                    return Err(Refusal::NotOffline(turn));
                }
                let reason = match command {
                    Command::NetworkGone { .. } => crate::failures::network_gone(&parked.reason),
                    _ => parked.reason.clone(),
                };
                let outcome = Outcome::Failed {
                    reason,
                    kind: parked.kind.clone(),
                };
                work.record(AgentEvent::Turn {
                    turn,
                    change: TurnEvent::Settled {
                        outcome,
                        at_ms: now_ms,
                    },
                });
            }
        }
        work.start_next(now_ms);
        Ok(work.decision)
    }
}

/// A copy of the agent being moved forward while a decision is made.
struct Work {
    agent: Agent,
    decision: Decision,
    transit_held: bool,
}

impl Work {
    fn record(&mut self, event: AgentEvent) {
        // Settle the carrier first, which returns its gathered messages on every reader.
        // Then remove exhausted messages with the existing queued settlement before deciding
        // what starts next. All these events are written in one journal append.
        let exhausted: Vec<_> = match &event {
            AgentEvent::Turn {
                turn,
                change: TurnEvent::Settled { outcome, at_ms },
            } if self.agent.live_id() == Some(*turn)
                && !self.agent.live_worked
                && gives_back(outcome) =>
            {
                self.agent
                    .gathered(*turn)
                    .iter()
                    .filter(|one| one.given_back >= TAKEN_FOR_NOTHING - 1)
                    .map(|one| AgentEvent::Turn {
                        turn: one.turn,
                        change: TurnEvent::Settled {
                            outcome: Outcome::Withdrawn { by: "host".into() },
                            at_ms: *at_ms,
                        },
                    })
                    .collect()
            }
            _ => Vec::new(),
        };
        // Decided events are legal in sequence. If one fails, do not apply its dependents.
        for event in std::iter::once(event).chain(exhausted) {
            if self.agent.apply(&event).is_err() {
                break;
            }
            self.decision.events.push(event);
        }
    }

    /// A signal of a tool process is about the live turn, and the live turn has one. News
    /// of an attempt that is over is late news.
    fn must_have_process(&self, turn: TurnId) -> Result<(), Refusal> {
        match &self.agent.live {
            Some(live) if live.id() == turn && live.has_process() => Ok(()),
            _ => Err(Refusal::NotLive(turn)),
        }
    }

    /// The live turn, when it is this one and waits between two attempts.
    fn parked(&self, turn: TurnId) -> Result<&Parked, Refusal> {
        match &self.agent.live {
            Some(Turn::Parked(parked)) if parked.id == turn => Ok(parked),
            _ => Err(Refusal::NotParked(turn)),
        }
    }

    /// Ends the live turn for someone: a turn with a tool process is asked to stop and ends
    /// when the process is gone; a turn that waits between two attempts has none, and ends
    /// here. One that is already on its way out is left to it.
    fn stop_live(&mut self, by: Control, now_ms: i64) {
        match (&self.agent.live, &self.agent.stopping) {
            (Some(Turn::Parked(parked)), _) => {
                let turn = parked.id;
                self.record(AgentEvent::Turn {
                    turn,
                    change: TurnEvent::Settled {
                        outcome: Outcome::stopped(by),
                        at_ms: now_ms,
                    },
                });
            }
            (Some(live), None) => {
                let turn = live.id();
                self.record(AgentEvent::StopRequested {
                    turn,
                    by: by.actor,
                    verified: by.verified,
                    reason: by.reason,
                    at_ms: now_ms,
                });
                self.decision.effects.push(Effect::StopTurn { turn });
            }
            _ => {}
        }
    }

    /// Moves a turn that is still starting to running: the shim's later signals imply it.
    fn running(&mut self, turn: TurnId, now_ms: i64) {
        if matches!(self.agent.live, Some(Turn::Starting(_))) {
            self.record(AgentEvent::Turn {
                turn,
                change: TurnEvent::Moved {
                    activity: Activity::Thinking,
                    at_ms: now_ms,
                },
            });
        }
    }

    /// Starts the next waiting turn when the agent is free: the first one no hold holds.
    fn start_next(&mut self, now_ms: i64) {
        self.start_next_with(now_ms, None);
    }

    fn start_next_with(&mut self, now_ms: i64, takeover: Option<crate::takeover::Start>) {
        // Keep the replay's ordering check compatible with historical turns that started under
        // an import pause. New decisions must never start one before the handoff.
        if self.agent.live.is_some() || self.agent.import_held || self.transit_held {
            return;
        }
        // The message that took over the turn that just ended runs next: sent by hand once
        // more, ahead of what that turn gave back, unless it was in this same step.
        if let Some((turn, by)) = self.agent.taking_over.clone()
            && self.agent.mailbox.iter().any(|queued| queued.id == turn)
            && !self.decision.events.iter().any(
                |event| matches!(event, AgentEvent::SentNow { turn: sent, .. } if *sent == turn),
            )
        {
            self.record(AgentEvent::SentNow {
                turn,
                by,
                at_ms: now_ms,
            });
        }
        let Some(head) = self.agent.next_to_run() else {
            return;
        };
        let sent_by_hand = self
            .decision
            .events
            .iter()
            .any(|event| matches!(event, AgentEvent::SentNow { turn, .. } if *turn == head.id));
        let next = if sent_by_hand || takeover.is_some() || self.agent.has_owner_priority(head) {
            head
        } else {
            // A replayed or restored queue can still contain an agent ahead of the owner.
            self.agent
                .mailbox
                .iter()
                .find(|waiting| {
                    self.agent.has_owner_priority(waiting) && self.agent.runnable(waiting)
                })
                .unwrap_or(head)
        };
        let continues = self.agent.continues_user_queue(next);
        // A message the user's Stop let through runs as part of that Stop, and one the user
        // sent by hand (Send Now) runs past the hold: neither ends it, the last one included.
        // The hold stays for what comes after them, until the user's next fresh message or a
        // resume. Were it to end when the last of the Stop's own starts, the queue a Stop
        // leaves would depend on how soon the stopped turn's process exits, and agree with what
        // the Stop answered only when it was read before that.
        let released = self.agent.stop_released.contains(&next.id) || sent_by_hand;
        let (turn, message_seq) = (next.id, next.message_seq);
        if turn != head.id {
            // Record the selection before Started, so historical and older readers replay the
            // same head. The selected message was already runnable under any existing Stop.
            self.record(AgentEvent::SentNow {
                turn,
                by: "host".to_string(),
                at_ms: now_ms,
            });
        }
        self.record(AgentEvent::Turn {
            turn,
            change: TurnEvent::Started {
                at_ms: now_ms,
                takeover,
            },
        });
        self.decision
            .effects
            .push(Effect::StartTurn { turn, message_seq });
        if continues {
            self.resume_user_queue(now_ms);
        } else if self.agent.live_from_queue() && !released {
            self.let_go_of_nothing(DRAINED, now_ms);
        }
    }

    fn resume_user_queue(&mut self, now_ms: i64) {
        self.record(AgentEvent::Resumed {
            by: crate::control::USER.to_string(),
            at_ms: now_ms,
        });
    }

    /// A hold holds what waits. When the last of it has left the queue, taken back or gone
    /// to run, the hold is over: the next thing that is left for the agent is not held by
    /// a stop that held something else. So the Python Host ends a pause (`turn_queue`).
    fn let_go_of_nothing(&mut self, by: &str, now_ms: i64) {
        if self.agent.paused && !self.agent.import_held && self.agent.mailbox.is_empty() {
            self.record(AgentEvent::Resumed {
                by: by.to_string(),
                at_ms: now_ms,
            });
        }
    }
}
