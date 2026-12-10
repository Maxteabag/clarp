use super::*;

impl AgentHandle {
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
