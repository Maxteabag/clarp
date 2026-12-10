//! Fork live display projection, deferred due-timers, and restore-from-log.

use super::*;

impl Actor {
    /// How the fork's turn `turn` ended, in the words of those who watch (`completed`,
    /// `failed` with what went wrong, or `interrupted`; one the user stopped is interrupted,
    /// as a stopped turn of the agent's own is).
    fn fork_ended_as(&self, turn: TurnId) -> (&'static str, Option<serde_json::Value>) {
        match self
            .fork
            .ended
            .as_ref()
            .filter(|(ended, _, _)| *ended == turn)
        {
            Some((_, "completed", _)) => ("completed", None),
            Some((_, "failed", Some(reason))) => {
                let kind = failures::classify_error(reason);
                let model = self.turn_model().unwrap_or_default();
                let told = failures::told(kind, reason, &model, failures::Known::default());
                let mut error = json!({
                    "reason": kind,
                    "message": clarp_kernel::python::first(&told.message, 300),
                    "detail": clarp_kernel::python::first(&told.provider_message, 500),
                });
                // A fork's turn answers no message of the user's: nothing to send again.
                crate::explain_into(
                    &mut error,
                    &clarp_kernel::turn_error::Failure {
                        kind,
                        said: reason,
                        backend: self.backend.id(),
                        model: &model,
                        ..clarp_kernel::turn_error::Failure::default()
                    },
                );
                ("failed", Some(error))
            }
            _ => ("interrupted", None),
        }
    }

    /// Brings what is shown in step with the fork: its turn is begun in a hub of its own when
    /// it starts to run, the agent's own turn is told beside it as it changes, and when the
    /// fork's turn is over it is ended there and the agent's own hub takes over again.
    pub(crate) fn fork_show(&mut self, now_ms: i64) {
        let held = self.fork_held();
        let shown_turn = self.fork.shown.as_ref().map(|shown| shown.turn);
        if shown_turn.is_some() && shown_turn != held.as_ref().map(|(turn, _, _)| *turn) {
            self.fork_unshow(now_ms);
        }
        if self.fork.shown.is_none()
            && let Some((turn, started_at_ms, name)) = held
        {
            let conversation = self.shown_conversation();
            let mut hub = clarp_kernel::live::Hub::new(
                &self.profile.epoch,
                &self.profile.agent_id,
                &self.profile.session,
            )
            .growing();
            // Its first events are numbered from one: nobody is sent them. The first event a
            // client is sent is numbered past the agent's own hub, and sends it to the snapshot.
            let _ = hub.begin_turn(
                &self.profile.session,
                &conversation,
                &name,
                Some(started_at_ms),
                clarp_kernel::coordination::USER,
                now_ms,
            );
            hub.continue_after(self.shown.lseq());
            // What the agent's own hub said before goes out first.
            self.fork.ready.append(&mut self.shown_events);
            self.fork.shown = Some(Shown {
                turn,
                name,
                hub,
                events: Vec::new(),
                told: None,
            });
        }
        let Some(main) = self
            .fork
            .shown
            .as_ref()
            .map(|_| self.main_turn_beside_fork())
        else {
            return;
        };
        let conversation = self.shown_conversation();
        if let Some(shown) = self.fork.shown.as_mut() {
            let now = main.unwrap_or(serde_json::Value::Null);
            if shown.told.as_ref() != Some(&now) {
                let op = json!({"op": MAIN_TURN_OP, "conv": conversation, MAIN_TURN_OP: now});
                let events = shown.hub.tell(op, now_ms);
                shown.events.extend(events);
                shown.told = Some(now);
            }
        }
    }

    /// The fork's turn is over: it is ended in its hub, the agent's own turn is told to be no
    /// longer beside it, and the agent's own hub takes over, numbered past the fork's.
    fn fork_unshow(&mut self, now_ms: i64) {
        let Some(mut shown) = self.fork.shown.take() else {
            return;
        };
        let (status, error) = self.fork_ended_as(shown.turn);
        let ended = shown.hub.end_turn(status, error.as_ref(), now_ms);
        shown.events.extend(ended);
        if shown.told.as_ref() != Some(&serde_json::Value::Null) {
            let conversation = self.shown_conversation();
            let op = json!({"op": MAIN_TURN_OP, "conv": conversation, MAIN_TURN_OP: null});
            shown.events.extend(shown.hub.tell(op, now_ms));
        }
        self.fork.ready.append(&mut shown.events);
        // What the agent's own hub said meanwhile was not sent: its snapshot has it.
        self.shown_events.clear();
        self.shown.continue_after(shown.hub.lseq());
    }

    /// The events to send now, in order: those of a hand-over, and then the hub that is shown.
    pub(crate) fn shown_taken(&mut self) -> Vec<serde_json::Value> {
        let mut out = std::mem::take(&mut self.fork.ready);
        match self.fork.shown.as_mut() {
            Some(shown) => {
                out.append(&mut shown.events);
                // The agent's own turn is told beside the fork's, as `main_turn`.
                self.shown_events.clear();
            }
            None => out.append(&mut self.shown_events),
        }
        out
    }

    /// `GET /live` while the fork's turn is shown: that turn, and the agent's own beside it.
    pub(crate) fn fork_whole(&mut self, now_ms: i64) -> Option<serde_json::Value> {
        let main = self.main_turn_beside_fork();
        let shown = self.fork.shown.as_mut()?;
        let (mut snapshot, events) = shown.hub.snapshot(now_ms)?;
        shown.events.extend(events);
        snapshot[MAIN_TURN_OP] = main.unwrap_or(serde_json::Value::Null);
        Some(snapshot)
    }

    pub(crate) fn fork_due_ms(&self) -> Option<i64> {
        self.fork
            .shown
            .as_ref()
            .and_then(|shown| shown.hub.due_ms())
    }

    pub(crate) fn fork_due(&mut self, now_ms: i64) {
        if let Some(shown) = self.fork.shown.as_mut() {
            let events = shown.hub.fire(now_ms);
            shown.events.extend(events);
        }
    }

    /// Puts fields on an item of the fork's turn, when the item is the fork's.
    pub(crate) fn fork_patch(
        &mut self,
        item: &str,
        fields: &serde_json::Value,
        now_ms: i64,
    ) -> bool {
        let Some(shown) = self
            .fork
            .shown
            .as_mut()
            .filter(|shown| shown.hub.has_item(item))
        else {
            return false;
        };
        let events = shown.hub.patch(item, fields, None, now_ms);
        shown.events.extend(events);
        true
    }

    /// The agent's own turn, while its fork's is the one shown (`main_turn` of `GET /live`):
    /// what it is, how far, and what it does, without a headline.
    pub(crate) fn main_turn_beside_fork(&self) -> Option<serde_json::Value> {
        let (forked, _, _) = self.fork_held()?;
        let agent = self.recorder.agent();
        let (turn, started_at_ms) = match agent.live()? {
            Turn::Starting(turn) => (turn.id, turn.started_at_ms),
            Turn::Running(turn) => (turn.id, turn.started_at_ms),
            Turn::Parked(turn) => (turn.id, turn.started_at_ms),
            _ => return None,
        };
        let live = self
            .live
            .as_ref()
            .filter(|live| live.turn == turn && turn != forked && !self.launch_deferred(turn))?;
        let name = crate::shown_name(live.trace_id.as_deref(), &live.message_id);
        let audience = self
            .audience_of(turn)
            .unwrap_or(clarp_kernel::coordination::USER);
        let activity = match crate::told_activity(agent) {
            Some(Activity::Tool { name }) => json!({"state": "tool", "tool": {"name": name}}),
            Some(Activity::Responding) => json!({"state": "responding"}),
            Some(Activity::Waiting) => json!({"state": "waiting"}),
            Some(Activity::Compacting) => json!({"state": "compacting"}),
            Some(Activity::Thinking | Activity::Retrying(_)) | None => {
                json!({"state": "thinking"})
            }
        };
        Some(json!({
            "turn_id": name,
            "audience": audience,
            "status": "running",
            "started_at_ms": started_at_ms,
            "tool_count": live.tool_count,
            "activity": activity,
        }))
    }

    /// Takes the fork up as the log has it, when the actor is opened: a turn of it that ran
    /// on is read up to where the log is and followed again.
    pub(crate) fn fork_take_up(
        &mut self,
        out: &mut Outputs,
        now_ms: i64,
    ) -> Result<(), ActorError> {
        let Some(item) = self.recorder.log().find(kind::FORK_LANE)? else {
            return Ok(());
        };
        let record: Record = serde_json::from_slice(&item.body).map_err(|error| {
            ActorError::Corrupt(format!("log item {} is not a fork: {error}", item.seq))
        })?;
        let running = record
            .asked
            .iter()
            .find(|asked| asked.stage == Stage::Running)
            .map(|asked| (TurnId(asked.turn), asked.message_seq, asked.offset));
        self.fork.record = Some(record);
        if let Some((turn, message_seq, offset)) = running {
            let message = self.message_at(message_seq)?;
            let name = attempt_of(turn_name(&message.id), FORK_ATTEMPT);
            let mut interpreter = self.backend.interpreter(turn.0, &name);
            // Where the old Host was: what it read is read again, and nothing of it written,
            // but what the turn holds as it runs: when it began, its calls that have not
            // returned, and when each call that is a row was first written. As `rejoin` does
            // for the agent's own turn.
            let spool = self.profile.spool_path_of(turn, FORK_ATTEMPT);
            let mut at = 0;
            let mut signals = Vec::new();
            let mut started_at_ms = None;
            let mut calls: Vec<ToolCall> = Vec::new();
            let mut first_written = HashMap::new();
            while at < offset {
                let read = SpoolReader::new(&spool)
                    .read_window(at, offset, WINDOW)
                    .map_err(|error| io_error(&spool, error))?;
                if read.records.is_empty() {
                    break;
                }
                for line in &read.records {
                    started_at_ms.get_or_insert(line.t);
                    interpreter.on_record(line, &mut signals);
                    for signal in signals.drain(..) {
                        let Signal::Tool(call) = signal else {
                            continue;
                        };
                        if call.reply.is_none() {
                            first_written.entry(call.id.clone()).or_insert(line.t);
                        }
                        calls.retain(|open| open.id != call.id);
                        if call.status == ToolStatus::Running {
                            let mut call = call;
                            call.turn = turn.0;
                            call.trace_id.clone_from(&message.trace_id);
                            call.origin = message.origin.clone();
                            calls.push(call);
                        }
                    }
                }
                at = read.next_offset;
            }
            self.fork.running = Some(Running {
                turn,
                interpreter,
                message,
                calls,
                first_written,
                started_at_ms: started_at_ms.unwrap_or(now_ms),
                outcome: None,
                over: false,
                stopped: false,
                primed_with: None,
            });
            out.actions.push(Action::ForkFollow {
                turn,
                attempt: FORK_ATTEMPT,
                socket: self.fork_socket(turn),
            });
        }
        Ok(())
    }

    /// Once the agent's own turn is where it was: what the agent's turn gave back while the
    /// Host was away is the fork's no more, and the fork's next message, or the turn of the
    /// user's that waited for it, goes on.
    pub(crate) fn fork_restore(
        &mut self,
        out: &mut Outputs,
        now_ms: i64,
    ) -> Result<(), ActorError> {
        self.fork_reconcile(out, now_ms)?;
        self.fork_next(out, now_ms)?;
        self.resume_deferred(out, now_ms)
    }
}
