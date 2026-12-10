//! Fork spool pumping, reconciliation, deferred main launch, and halt/status helpers.

use super::*;

impl Actor {
    /// Reads on in the spool of the fork's turn that runs.
    pub(crate) fn pump_fork(&mut self, out: &mut Outputs, now_ms: i64) -> Result<(), ActorError> {
        loop {
            self.fork_show(now_ms);
            let Some(running) = self.fork.running.as_ref() else {
                return Ok(());
            };
            let turn = running.turn;
            let Some(mut record) = self.fork.record.clone() else {
                self.fork.running = None;
                return Ok(());
            };
            let Some(index) = record
                .asked
                .iter()
                .position(|asked| asked.turn == turn.0 && asked.stage == Stage::Running)
            else {
                self.fork.running = None;
                return Ok(());
            };
            let spool = self.profile.spool_path_of(turn, FORK_ATTEMPT);
            let read = SpoolReader::new(&spool)
                .read_window(record.asked[index].offset, u64::MAX, WINDOW)
                .map_err(|error| io_error(&spool, error))?;
            let empty = read.records.is_empty() && read.damaged.is_empty();
            if empty && !running.over {
                return Ok(());
            }
            out.damaged_lines += read.damaged.len();
            let session = record.session.clone();
            // Where the fork's tool is told to stop when its interpreter says it must not go on.
            let (halt_at, grace_ms) = (self.fork_socket(turn), self.profile.stop_grace_ms);
            let Some(running) = self.fork.running.as_mut() else {
                return Ok(());
            };
            let mut batch = self.recorder.batch();
            let mut signals = Vec::new();
            let mut aloud = Vec::new();
            let asked = &mut record.asked[index];
            for line in &read.records {
                let t = line.t;
                match &line.entry {
                    Line::Shim(ShimEvent::SpawnFailed { error }) => {
                        running.outcome.get_or_insert(RunOutcome::Failed {
                            reason: error.clone(),
                        });
                        running.over = true;
                    }
                    Line::Shim(ShimEvent::Exited { .. }) => running.over = true,
                    _ => {}
                }
                running.interpreter.on_record(line, &mut signals);
                for signal in signals.drain(..) {
                    let message = &running.message;
                    let piece = match signal {
                        Signal::Bound { backend_session } if !backend_session.is_empty() => {
                            if record.session != backend_session {
                                record.session = backend_session;
                            }
                            continue;
                        }
                        Signal::Halt => {
                            out.actions.push(Action::Stop {
                                turn,
                                socket: halt_at.clone(),
                                grace_ms,
                            });
                            continue;
                        }
                        Signal::Ended(outcome) => {
                            running.outcome = Some(outcome);
                            continue;
                        }
                        Signal::Reply(mut reply) => {
                            if !read_now(&mut batch, asked, (message, &session), out, t)? {
                                continue;
                            }
                            reply.turn = turn.0;
                            reply.trace_id.clone_from(&message.trace_id);
                            reply.origin = message.origin.clone();
                            reply.backend_session = Some(session.clone());
                            reply.text = kept(std::mem::take(&mut reply.text), &reply.origin);
                            // Those who watch are shown the fork's turn while it is the one shown.
                            let shown = self
                                .fork
                                .shown
                                .as_mut()
                                .filter(|shown| shown.turn == turn)
                                .map(|shown| said::Shown {
                                    hub: &mut shown.hub,
                                    now: t,
                                    events: &mut shown.events,
                                });
                            let words = !reply.text.trim().is_empty();
                            let followed =
                                asked
                                    .open
                                    .reply(&reply.id, words, !reply.tools.is_empty(), shown);
                            follow(&mut batch, followed, turn, t)?;
                            if words {
                                asked.replied = shortened(&reply.text);
                            }
                            if message.speak {
                                let trace = reply.trace_id.as_deref();
                                for said in lines_of(&reply.id, reply.turn, &reply.text, trace, t) {
                                    batch.item(record_item(kind::LINE, said.id.clone(), &said, t)?);
                                    aloud.push(said);
                                }
                            }
                            Entry::Reply(reply)
                        }
                        Signal::Tool(mut call) => {
                            if !read_now(&mut batch, asked, (message, &session), out, t)? {
                                continue;
                            }
                            call.turn = turn.0;
                            call.trace_id.clone_from(&message.trace_id);
                            call.origin = message.origin.clone();
                            let known = running.first_written.contains_key(&call.id)
                                || running.calls.iter().any(|open| open.id == call.id);
                            if call.reply.is_none()
                                && (call.status == ToolStatus::Running || !known)
                            {
                                follow(&mut batch, asked.open.work(), turn, t)?;
                            }
                            if call.status == ToolStatus::Running && !known {
                                let summary = summarize(&call.name, &call.input).summary;
                                asked
                                    .did
                                    .push(shortened(&format!("{}: {summary}", call.name)));
                            }
                            running.calls.retain(|open| open.id != call.id);
                            if call.status == ToolStatus::Running {
                                running.calls.push(call.clone());
                            }
                            Entry::Tool(call)
                        }
                        Signal::Notice(notice) if asked.read => Entry::Notice(notice),
                        // What the fork does as it runs is shown as the turn the user talks to.
                        Signal::Glimpse(glimpse) => {
                            // A plan that changes is work, as in the agent's own turn.
                            if let clarp_kernel::live::Glimpse::Plan { steps, .. } = &glimpse
                                && let Some(followed) = asked.open.plan(steps)
                            {
                                follow(&mut batch, followed, turn, t)?;
                            }
                            if let Some(shown) =
                                self.fork.shown.as_mut().filter(|shown| shown.turn == turn)
                            {
                                let events = shown.hub.show(&glimpse, Some(&shown.name), t);
                                shown.events.extend(events);
                            }
                            continue;
                        }
                        _ => continue,
                    };
                    if piece.part_of().is_none() {
                        asked.last_row = piece.id().to_string();
                    }
                    let at = match &piece {
                        Entry::Tool(call) if call.reply.is_none() => {
                            *running.first_written.entry(call.id.clone()).or_insert(t)
                        }
                        _ => t,
                    };
                    batch.item(written(&piece, at)?);
                }
            }
            asked.offset = read.next_offset;
            let over = running.over;
            if over {
                let outcome = match running.outcome.take() {
                    _ if running.stopped => RunOutcome::Stopped {
                        by: clarp_kernel::control::USER.to_owned(),
                    },
                    Some(outcome) => outcome,
                    None => RunOutcome::Interrupted {
                        reason: "the fork's tool ended and nothing said how".to_owned(),
                    },
                };
                // A message the user stopped before the fork began to answer is settled as
                // stopped, as a stopped turn's message is: it enters the conversation now, with
                // its end, and is not given back to run later.
                let answered = asked.read;
                if !answered && running.stopped {
                    read_now(&mut batch, asked, (&running.message, &session), out, now_ms)?;
                }
                if asked.read {
                    if answered {
                        record.begun = true;
                        if matches!(outcome, RunOutcome::Completed)
                            && let Some((persona, session)) = &running.primed_with
                        {
                            self.fork.primed =
                                Some((record.session.clone(), persona.clone(), session.clone()));
                        }
                    } else if !record.begun {
                        // Whether the copy was made is not known: the next turn makes a new one.
                        let fresh = format!("{}:{}", record.session, turn.0);
                        if let Some(session) = clarp_kernel::takeover::prompt_uuid(&fresh) {
                            record.session = session;
                        }
                    }
                    asked.stage = Stage::Answered;
                    asked.stopped = running.stopped;
                    let (status, failed) = match &outcome {
                        RunOutcome::Completed => ("completed", None),
                        RunOutcome::Stopped { .. } => ("stopped", None),
                        RunOutcome::Failed { reason } => ("failed", Some(reason.as_str())),
                        RunOutcome::Interrupted { reason } => {
                            ("interrupted", Some(reason.as_str()))
                        }
                    };
                    if let Some(reason) = failed {
                        asked.failed = Some(shortened(reason));
                        let name = attempt_of(turn_name(&running.message.id), FORK_ATTEMPT);
                        let notice = ending_notice(
                            turn,
                            &name,
                            "turn-interrupted",
                            reason,
                            running.message.trace_id.clone(),
                        );
                        asked.last_row = notice.id().to_string();
                        batch.item(written(&notice, now_ms)?);
                    }
                    if status != "completed" {
                        for mut call in running.calls.drain(..) {
                            call.status = ToolStatus::Interrupted;
                            call.ended_at_ms = Some(now_ms);
                            let at = match call.reply {
                                None => running
                                    .first_written
                                    .get(&call.id)
                                    .copied()
                                    .unwrap_or(now_ms),
                                Some(_) => now_ms,
                            };
                            batch.item(written(&Entry::Tool(call), at)?);
                        }
                    }
                    let end = TurnEnd {
                        id: format!("t-{}", turn.0),
                        turn: turn.0,
                        closes: asked.last_row.clone(),
                        status: status.to_owned(),
                        never_ran: None,
                        replaced_by: None,
                        started_at_ms: Some(running.started_at_ms),
                        ended_at_ms: now_ms,
                        tool_count: u32::try_from(asked.did.len()).unwrap_or(u32::MAX),
                        trace_id: running.message.trace_id.clone(),
                        model: None,
                        tokens_in: None,
                        tokens_out: None,
                        context_tokens: None,
                        cost_micros: None,
                        provider_usage: Vec::new(),
                        cost_so_far: None,
                        total: None,
                        limits: None,
                        note_count: 0,
                        reason: match &outcome {
                            RunOutcome::Completed => None,
                            RunOutcome::Stopped { by } => {
                                Some(clarp_kernel::conversation::stopped_sentence(by, ""))
                            }
                            RunOutcome::Failed { reason } | RunOutcome::Interrupted { reason } => {
                                Some(clarp_kernel::conversation::interrupted_sentence(reason))
                            }
                        },
                        kind: match &outcome {
                            RunOutcome::Failed { reason } => {
                                Some(failures::classify_error(reason).to_owned())
                            }
                            _ => None,
                        },
                    };
                    batch.item(written(&Entry::TurnEnd(end), now_ms)?);
                    self.fork.ended = Some((turn, status, failed.map(str::to_owned)));
                    // The agent's own turn may have settled it already, when it ended first.
                    let _ = batch.command(Command::JoinSettled { turn }, now_ms);
                } else if running.stopped {
                    // The agent's own turn took it back already: a Stop still means it does
                    // not run.
                    let by = clarp_kernel::control::USER.to_owned();
                    let _ = batch.command(Command::Withdraw { turn, by }, now_ms);
                    asked.stage = Stage::GivenBack;
                    self.fork.ended = Some((turn, "interrupted", None));
                } else {
                    self.fork.ended = Some((turn, "interrupted", None));
                    // Nothing of it reached the user: its message stays the agent's own, and
                    // runs when the agent's turn ends. The fork takes nothing more.
                    eprintln!(
                        "clarp-host: agent {}: its fork could not answer turn {}: {outcome:?}",
                        self.profile.session, turn.0
                    );
                    record.broken = true;
                    for asked in &mut record.asked {
                        if matches!(asked.stage, Stage::Waiting | Stage::Running) && !asked.read {
                            asked.stage = Stage::GivenBack;
                        }
                    }
                }
            }
            batch.item(lane_item(&record, now_ms)?);
            batch.commit()?;
            self.fork.record = Some(record);
            for said in &aloud {
                self.speech.apply(said);
                out.changed.speech = true;
            }
            self.unstored_changes = 0;
            out.changed.conversation = true;
            out.changed.queue = true;
            if over {
                self.fork.running = None;
                if !self.profile.keep_spools {
                    let _ = std::fs::remove_file(self.profile.spool_path_of(turn, FORK_ATTEMPT));
                    let _ = std::fs::remove_file(self.profile.stdin_path_of(turn, FORK_ATTEMPT));
                }
                self.fork_next(out, now_ms)?;
                return Ok(());
            }
        }
    }

    /// Nothing answers at the shim of the fork's turn any more, or it could not be started.
    pub(crate) fn fork_gone(
        &mut self,
        turn: TurnId,
        attempt: u32,
        reason: &str,
        now_ms: i64,
    ) -> Result<Outputs, ActorError> {
        let mut out = Outputs::default();
        self.pump_fork(&mut out, now_ms)?;
        if let Some(running) = self.fork.running.as_mut()
            && running.turn == turn
            && attempt == FORK_ATTEMPT
        {
            running.over = true;
            running.outcome.get_or_insert(RunOutcome::Interrupted {
                reason: reason.to_owned(),
            });
            self.pump_fork(&mut out, now_ms)?;
        }
        self.fork_reconcile(&mut out, now_ms)?;
        self.resume_deferred(&mut out, now_ms)?;
        Ok(out)
    }

    /// What the agent's own turn gave back is the fork's no more: a message the fork had not
    /// read when that turn ended runs as the agent's own, and the fork's tool that still had
    /// it is stopped, whatever it would say.
    pub(crate) fn fork_reconcile(
        &mut self,
        out: &mut Outputs,
        now_ms: i64,
    ) -> Result<(), ActorError> {
        let Some(mut record) = self
            .fork
            .record
            .clone()
            .filter(|record| record.state == State::Open)
        else {
            return Ok(());
        };
        let joins = self.recorder.agent().joins();
        let mut changed = false;
        for asked in &mut record.asked {
            if matches!(asked.stage, Stage::Waiting | Stage::Running)
                && !asked.read
                && !joins.contains_key(&TurnId(asked.turn))
            {
                asked.stage = Stage::GivenBack;
                changed = true;
                if self
                    .fork
                    .running
                    .as_ref()
                    .is_some_and(|running| running.turn.0 == asked.turn)
                {
                    self.fork.running = None;
                    out.actions.push(Action::Stop {
                        turn: TurnId(asked.turn),
                        socket: self
                            .profile
                            .socket_path_of(TurnId(asked.turn), FORK_ATTEMPT),
                        grace_ms: self.profile.stop_grace_ms,
                    });
                }
            }
        }
        if !changed {
            return Ok(());
        }
        let mut batch = self.recorder.batch();
        batch.item(lane_item(&record, now_ms)?);
        batch.commit()?;
        self.fork.record = Some(record);
        self.fork_next(out, now_ms)
    }

    /// The note that opens the agent's own turn `turn`, where its fork has done what it was
    /// asked: the fork is then over. The same note opens another attempt of that turn. A
    /// turn of the Host's own (`skip`: a compaction, an opening) is not given it.
    pub(crate) fn fork_note(
        &mut self,
        turn: TurnId,
        skip: bool,
        out: &mut Outputs,
        now_ms: i64,
    ) -> Result<Option<String>, ActorError> {
        if skip {
            return Ok(None);
        }
        self.fork_reconcile(out, now_ms)?;
        let Some(record) = self.fork.record.as_ref() else {
            return Ok(None);
        };
        match record.state {
            // Another attempt of the turn that has it is told it again.
            State::Merged { into } | State::Offered { into } if into == turn.0 => {
                return Ok(note(record));
            }
            // The turn it was offered to never ran its tool: this one is given it.
            State::Offered { .. } | State::Open => {}
            State::Merged { .. } | State::Closed => return Ok(None),
        }
        let busy = self.fork.running.is_some()
            || record
                .asked
                .iter()
                .any(|asked| matches!(asked.stage, Stage::Waiting | Stage::Running));
        if busy {
            return Ok(None);
        }
        let told = note(record);
        let mut record = record.clone();
        record.state = match told {
            Some(_) => State::Offered { into: turn.0 },
            None => State::Closed,
        };
        let mut batch = self.recorder.batch();
        batch.item(lane_item(&record, now_ms)?);
        batch.commit()?;
        self.fork.record = Some(record);
        Ok(told)
    }

    pub(crate) fn defer_launch(&mut self, turn: TurnId, message_seq: u64, attempt: u32) {
        self.fork.deferred = Some((turn, message_seq, attempt));
    }

    pub(crate) fn launch_deferred(&self, turn: TurnId) -> bool {
        self.fork
            .deferred
            .is_some_and(|(deferred, _, _)| deferred == turn)
    }

    pub(crate) fn undefer_launch(&mut self) {
        self.fork.deferred = None;
    }

    /// Nothing holds the launch any more (the fork's turn and the turn before's process are
    /// over): the agent's own turn that waited starts, opening with the fork's note where
    /// there is one, if it still holds the agent.
    pub(crate) fn resume_deferred(
        &mut self,
        out: &mut Outputs,
        now_ms: i64,
    ) -> Result<(), ActorError> {
        if self.fork_runs() || self.lingers() {
            return Ok(());
        }
        let Some((turn, message_seq, attempt)) = self.fork.deferred.take() else {
            return Ok(());
        };
        let still = matches!(
            self.recorder.agent().live(),
            Some(Turn::Starting(starting)) if starting.id == turn && starting.attempt == attempt
        );
        if still {
            self.start(turn, message_seq, attempt, out, now_ms)?;
        }
        Ok(())
    }

    /// Whether a turn of the agent's conversation fork runs now.
    pub fn fork_runs(&self) -> bool {
        self.fork.running.is_some()
    }

    /// `POST /stop` while the fork answers stops the fork's turn, and only that: it is the
    /// turn the user talks to. Answers whether one ran.
    pub fn fork_halt(&mut self) -> (bool, Outputs) {
        let mut out = Outputs::default();
        let Some(running) = self.fork.running.as_mut() else {
            return (false, out);
        };
        running.stopped = true;
        let turn = running.turn;
        out.actions.push(Action::Stop {
            turn,
            socket: self.fork_socket(turn),
            grace_ms: self.profile.stop_grace_ms,
        });
        (true, out)
    }

    /// The fork's turn that runs, as it is shown: its number, when it began, and its name.
    pub(crate) fn fork_held(&self) -> Option<(TurnId, i64, String)> {
        let running = self.fork.running.as_ref()?;
        let message = &running.message;
        let name = crate::shown_name(message.trace_id.as_deref(), &message.id);
        Some((running.turn, running.started_at_ms, name))
    }
}
