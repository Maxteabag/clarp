use super::*;

impl Work {
    pub(super) fn record(&mut self, event: AgentEvent) {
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
    pub(super) fn must_have_process(&self, turn: TurnId) -> Result<(), Refusal> {
        match &self.agent.live {
            Some(live) if live.id() == turn && live.has_process() => Ok(()),
            _ => Err(Refusal::NotLive(turn)),
        }
    }

    /// The live turn, when it is this one and waits between two attempts.
    pub(super) fn parked(&self, turn: TurnId) -> Result<&Parked, Refusal> {
        match &self.agent.live {
            Some(Turn::Parked(parked)) if parked.id == turn => Ok(parked),
            _ => Err(Refusal::NotParked(turn)),
        }
    }

    /// Ends the live turn for someone: a turn with a tool process is asked to stop and ends
    /// when the process is gone; a turn that waits between two attempts has none, and ends
    /// here. One that is already on its way out is left to it.
    pub(super) fn stop_live(&mut self, by: Control, now_ms: i64) {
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
    pub(super) fn running(&mut self, turn: TurnId, now_ms: i64) {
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
    pub(super) fn start_next(&mut self, now_ms: i64) {
        self.start_next_with(now_ms, None);
    }

    pub(super) fn start_next_with(&mut self, now_ms: i64, takeover: Option<crate::takeover::Start>) {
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

    pub(super) fn resume_user_queue(&mut self, now_ms: i64) {
        self.record(AgentEvent::Resumed {
            by: crate::control::USER.to_string(),
            at_ms: now_ms,
        });
    }

    /// A hold holds what waits. When the last of it has left the queue, taken back or gone
    /// to run, the hold is over: the next thing that is left for the agent is not held by
    /// a stop that held something else. So the Python Host ends a pause (`turn_queue`).
    pub(super) fn let_go_of_nothing(&mut self, by: &str, now_ms: i64) {
        if self.agent.paused && !self.agent.import_held && self.agent.mailbox.is_empty() {
            self.record(AgentEvent::Resumed {
                by: by.to_string(),
                at_ms: now_ms,
            });
        }
    }
}
