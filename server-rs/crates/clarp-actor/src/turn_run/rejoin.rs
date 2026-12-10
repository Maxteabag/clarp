//! Live-turn rejoin, spool attachment, prompt priming, and teardown.

use super::super::*;

impl Actor {
    /// Takes up a turn that was live when the actor was last closed.
    pub(crate) fn rejoin(
        &mut self,
        turn: TurnId,
        message_seq: Seq,
        attempt: u32,
        starting: bool,
        out: &mut Outputs,
        now_ms: i64,
    ) -> Result<(), ActorError> {
        let spool = self.profile.spool_path_of(turn, attempt);
        let reader = SpoolReader::new(&spool);
        if !reader.exists() {
            if !steering::inactive_owner(self.recorder.agent())? {
                return Err(ActorError::Io(
                    "streaming shim still owns input but its spool is missing".into(),
                ));
            }
            if self.moved().is_some()
                && starting
                && matches!(self.recorder.agent().live(), Some(Turn::Starting(state)) if !state.ran_before)
            {
                let held = self.hold_unsent_for_move(turn, now_ms)?;
                out.changed.status |= held.changed.status;
                out.changed.queue |= held.changed.queue;
                return Ok(());
            }
            if starting && self.moved().is_none() && !self.recorder.agent().import_held() {
                // The attempt was decided and no shim ever took it. Nothing ran: start it now.
                return self.start(turn, message_seq, attempt, out, now_ms);
            }
            let command = Command::TurnEnded {
                turn,
                outcome: RunOutcome::Interrupted {
                    reason: if self.moved().is_some() {
                        clarp_kernel::agent_moves::MOVED.to_string()
                    } else {
                        "the record of the turn's tool is gone".to_string()
                    },
                },
            };
            let message = self.message_at(message_seq)?;
            let facts = Facts {
                trace_id: message.trace_id,
                gauge: self.remembered.context_tokens,
                backend: self.backend.id(),
                notes: notes_of(self.turn_notes, turn),
                ..Facts::default()
            };
            let mut batch = self.recorder.batch();
            steering::recover_reads(
                &mut batch,
                self.backend.as_ref(),
                &self.profile.cwd,
                conversation::OpenRows::default(),
                now_ms,
                out,
            )?;
            steering::State::default().finish_read(&mut batch, now_ms)?;
            if batch.command(command, now_ms).is_ok()
                && let Some(end) = closing(&mut batch, turn, &message.id, facts)
            {
                batch.item(written(&end, now_ms)?);
            }
            let effects = batch.commit()?.effects;
            out.changed.status = true;
            out.changed.conversation = true;
            return self.carry_out(effects, out, now_ms);
        }
        let input_skipped = self.take_up_spool(turn, message_seq, attempt, now_ms, false)?;
        out.changed.conversation = true;
        out.actions.push(Action::Follow {
            turn,
            attempt,
            socket: self.profile.socket_path_of(turn, attempt),
        });
        if input_skipped || self.recorder.agent().stopping().is_some() {
            // The stop was decided; whether the shim ever heard it is not known. Telling it
            // twice does no harm.
            out.actions.push(Action::Stop {
                turn,
                socket: self.profile.socket_path_of(turn, attempt),
                grace_ms: self.profile.stop_grace_ms,
            });
        }
        // What the tool wrote while nobody was reading.
        self.pump(out, now_ms)
    }

    /// Takes up the live turn whose shim wrote this spool: reads it up to the position in the
    /// log, only to be where the actor before this one was (what those lines meant is in the log
    /// already), and holds the turn as live. Answers whether the tool skipped input. A glance
    /// ([`Actor::glance`], issue 935) reads the same and writes nothing: it makes no revision of
    /// its own and shows no reply that is not stored, so nothing it answers is above what was
    /// committed.
    pub(crate) fn take_up_spool(
        &mut self,
        turn: TurnId,
        message_seq: Seq,
        attempt: u32,
        now_ms: i64,
        glancing: bool,
    ) -> Result<bool, ActorError> {
        let spool = self.profile.spool_path_of(turn, attempt);
        let reader = SpoolReader::new(&spool);
        // A shim took this turn. Read its spool up to the position in the log, only to be where
        // the actor before this one was: what those lines meant is in the log already.
        let until = self.recorder.spool_offset(turn);
        let message = self.message_at(message_seq)?;
        let mut last_row = message.id.clone();
        let mut per_turn_cost = None;
        let mut provider_usage = Vec::new();
        let (mut model, mut tokens, mut context, mut cost) = (None, None, None, None);
        let (mut total, mut limits) = (None, None);
        let mut compacted = None;
        let mut concluded = false;
        let mut interpreter = self
            .backend
            .interpreter(turn.0, &attempt_of(turn_name(&message.id), attempt));
        let mut drafts = Vec::new();
        let mut tools = Vec::new();
        let mut calls = Vec::new();
        let mut first_written = HashMap::new();
        let mut signals = Vec::new();
        // Attach to the UUID actually sent to this process, including attempts
        // launched by an older Host before each retry had its own name. Its first line names
        // it: Claude's message, or the order of agy-acp's driver.
        let uuid = if self.backend.steers() == Steers::Stdin {
            std::fs::read(self.profile.stdin_path_of(turn, attempt))
                .ok()
                .and_then(|bytes| serde_json::from_slice::<serde_json::Value>(&bytes).ok())
                .and_then(|line| {
                    line["uuid"]
                        .as_str()
                        .filter(|id| !id.is_empty())
                        .map(str::to_owned)
                })
        } else {
            None
        };
        let mut steering = steering::State::for_prompt(self.backend.steers(), uuid);
        steering.mixed = conversation::mixed(self.recorder.log(), turn.0)?;
        // What the turn said is followed by the rules the live turn followed it by, from what
        // it was given at the attempt's start: a plan already told is not new after the
        // restart, and an answer a message read into the turn closed stays closed, also for
        // those who watch.
        let mut said = Unfollowed::from_log(unfollowed_at_start(
            self.recorder.log(),
            turn,
            attempt,
            message_seq,
        )?);
        // What promoting answers sends while the replay runs is for nobody, as what it shows.
        let mut unsent = Vec::new();
        let mut offset = 0;
        let mut last_output_ms = None;
        // Those who watch are shown the turn as it stands: its items are made again from the
        // same records, with the times the records have. What that sends is for nobody: no
        // client of this run of the Host has seen any of it.
        let name = shown_name(message.trace_id.as_deref(), &message.id);
        let began = match self.recorder.agent().live() {
            Some(Turn::Starting(held)) => held.started_at_ms,
            Some(Turn::Running(held)) => held.started_at_ms,
            _ => now_ms,
        };
        let began = self.shown_start(began, &message.id);
        let conversation = self.shown_conversation();
        let session = self.profile.session.clone();
        let audience = self.audience_of(turn)?;
        let _ = self
            .shown
            .begin_turn(&session, &conversation, &name, Some(began), audience, began);
        self.shown_turn = Some((turn, name.clone()));
        let stopped_at = self.recorder.agent().stopping_since_ms();
        let mut counted_calls: HashSet<String> = HashSet::new();
        let mut came_done: u32 = 0;
        let mut outside = None;
        let mut stopped_by_shim = false;
        let mut exit_signal = None;
        while offset < until {
            let read = reader
                .read_window(offset, until, WINDOW)
                .map_err(|error| io_error(&spool, error))?;
            if read.next_offset == offset {
                break; // the spool is shorter than the log says: go on from what is there
            }
            for record in &read.records {
                match &record.entry {
                    Line::Shim(ShimEvent::Signalled { signal }) => {
                        outside.get_or_insert_with(|| signal.clone());
                    }
                    Line::Shim(ShimEvent::Stopping { .. }) => stopped_by_shim = true,
                    Line::Shim(ShimEvent::Exited { signal, .. }) => exit_signal = *signal,
                    _ => {}
                }
                // A confirmed reading after the Stop is followed as the live turn followed it:
                // `replay` counts it only where the agent holds its read (issue 933).
                let late = after_stop(record, stopped_at);
                let late_read = late && steering.confirmed_read(&record.entry).is_some();
                if late && !late_read {
                    continue;
                }
                if !late_read {
                    note_output(&mut last_output_ms, record);
                }
                let evidence = steering.record(&record.entry);
                if !late_read {
                    interpreter.on_record(record, &mut signals);
                }
                for signal in signals.drain(..) {
                    match signal {
                        Signal::Live(live) => {
                            show(&mut drafts, turn, &message.origin, live, record.t);
                        }
                        Signal::Reply(reply) => {
                            drafts.retain(|draft| draft.id != reply.id);
                            let origin = steering
                                .separate
                                .as_ref()
                                .map_or_else(|| message.origin.clone(), |one| one.reply_origin());
                            let (text, _) = kept_words(reply.text, &origin);
                            // What its tools made said along the way is in the log already.
                            let _ = said.reply(
                                &reply.id,
                                !text.trim().is_empty(),
                                !reply.tools.is_empty(),
                                Some(Shown {
                                    hub: &mut self.shown,
                                    now: record.t,
                                    events: &mut unsent,
                                }),
                            );
                            if let Some(separate) = steering.separate.as_mut() {
                                separate.closes = reply.id;
                            } else {
                                last_row = reply.id;
                            }
                        }
                        Signal::Tool(call) => {
                            // Counted as the turn first counted it ([`LiveTurn::came_done`]).
                            if counted_calls.insert(call.id.clone())
                                && call.status != ToolStatus::Running
                            {
                                came_done = came_done.saturating_add(1);
                            }
                            let known = tools.iter().any(|tool: &LiveTool| tool.id == call.id);
                            if call.reply.is_none()
                                && (call.status == ToolStatus::Running || !known)
                            {
                                let _ = said.work();
                            }
                            follow_tool(&mut tools, &mut calls, &call);
                            // A use that is a part of a reply is no row: that reply is. A row
                            // was first written at the time of the record that first told it.
                            if call.reply.is_none() {
                                first_written.entry(call.id.clone()).or_insert(record.t);
                                last_row = call.id;
                            }
                        }
                        Signal::Notice(notice) => last_row = notice.id,
                        Signal::Model(named) => model = Some(named),
                        Signal::Usage {
                            tokens_in,
                            tokens_out,
                        } => tokens = Some((tokens_in, tokens_out)),
                        Signal::Total {
                            tokens_in,
                            tokens_out,
                        } => total = Some((tokens_in, tokens_out)),
                        Signal::Context { tokens: held } => context = Some(held),
                        Signal::Compacted(record) => {
                            compacted = compaction::newest(compacted, Some(record));
                        }
                        Signal::Concluded => concluded = true,
                        Signal::Limits(said) => limits = Some((record.t, said)),
                        Signal::TurnCost { micros } => per_turn_cost = Some(micros),
                        Signal::ProviderUsage(used) => provider_usage = used,
                        Signal::Cost { micros } => cost = Some(micros),
                        Signal::Glimpse(glimpse) => {
                            if let clarp_kernel::live::Glimpse::Plan { steps, .. } = &glimpse {
                                let _ = said.plan(steps);
                            }
                            let _ = self.shown.show(&glimpse, Some(&name), record.t);
                        }
                        _ => {}
                    }
                }
                if let Some(event) = evidence {
                    let facts = Facts {
                        trace_id: message.trace_id.clone(),
                        model: model.clone(),
                        tokens,
                        total,
                        context,
                        limits: limits.clone(),
                        per_turn_cost,
                        provider_usage: provider_usage.clone(),
                        cost,
                        ..Facts::default()
                    };
                    let separate_before = steering.separate.is_some();
                    let read = steering.replay(
                        &event,
                        self.recorder.agent(),
                        self.recorder.log(),
                        facts,
                        &last_row,
                    )?;
                    if read {
                        let own_turn = !separate_before && steering.separate.is_some();
                        let shown = Shown {
                            hub: &mut self.shown,
                            now: record.t,
                            events: &mut unsent,
                        };
                        said.read(own_turn, shown);
                    }
                }
            }
            offset = read.next_offset;
        }
        // What the turn read, those who watch it are told again: its working line goes below it.
        let read = self.read_rows(turn, &message.origin);
        let _ = self.shown.read_rows_at(&read, now_ms);
        self.unstored_changes = 0;
        if glancing {
            // What was shown and not stored is not what was committed: a glance answers none of
            // it, and gives nothing a revision.
            drafts.clear();
        } else {
            // One write to the log, so that every revision from here on is above every revision
            // the actor before this one gave to something it showed and did not store.
            let mut batch = self.recorder.batch();
            batch.cursor(turn, offset, now_ms);
            batch.commit()?;
            let base = self.recorder.last_seq() * REVISION_STEP;
            for draft in &mut drafts {
                self.unstored_changes += 1;
                draft.revision = base + self.unstored_changes.min(REVISION_STEP - 1);
                self.shown_revision = draft.revision;
            }
        }
        // As when the turn ran. It began as the newest of the user's messages read together
        // into its prompt said (they have no echo of their own to replay); then the newest of
        // the user's messages read into it decides, and another sender's can only ask for
        // speech. A call's turn is never turned off by a message read into it.
        let in_call = opening_message(&message) || message.in_call();
        let latest = self
            .recorder
            .agent()
            .gathered(turn)
            .last()
            .map(|one| self.message_at(one.message_seq))
            .transpose()?;
        let launched = latest.as_ref().map_or(message.speak, |one| one.speak);
        let speak = if in_call {
            launched || steering.joined_told
        } else {
            steering.joined_speech.unwrap_or(launched) || steering.joined_asked
        };
        // The tool was told how to speak at its launch, or with a message read into it that
        // asked.
        let told_speech = launched || steering.joined_told;
        let input_skipped = steering.input_skipped;
        self.live = Some(LiveTurn {
            steering,
            opening: opening_message(&message),
            launch_model: message
                .managed_model
                .clone()
                .or_else(|| self.profile.model.clone())
                .or_else(|| model.clone())
                .or_else(|| self.launch_preferences(&message).model),
            turn,
            client_id: message.told_id().to_string(),
            trace_id: together::reply_trace(&message, latest.as_ref()),
            message_id: message.id,
            origin: message.origin,
            sender_agent_id: message.sender.map(|sender| sender.agent_id),
            last_row,
            said,
            speak,
            told_speech,
            model,
            tokens,
            total,
            base: self.total_before(turn)?,
            context,
            limits,
            compacted,
            gauge: self.remembered.context_tokens,
            backend: self.backend.id(),
            concluded,
            per_turn_cost,
            provider_usage,
            cost,
            cost_before: self.cost_before(turn)?,
            interpreter,
            offset,
            last_output_ms,
            drafts,
            tools,
            calls,
            first_written,
            over: false,
            attempt,
            for_account: false,
            outside,
            stopped_by_shim,
            exit_signal,
            tool_count: 0,
            counted: counted_calls,
            came_done,
            in_call,
            out_until_ms: None,
            answered: false,
            ended_at: None,
            primed_with: None,
        });
        Ok(input_skipped)
    }

    /// What the user's compaction did, where its turn ended in a write that did not say it: a
    /// Stop of a turn that waited for its next attempt, one taken back before it began, one
    /// whose actor went before it could say it. From what the live turn saw, where it was that
    /// turn; else from how it ended.
    pub(crate) fn say_owed_compaction(&mut self) -> Result<(), ActorError> {
        let Some(turn) = self.recorder.agent().compaction_owed().map(|owed| owed.id) else {
            return Ok(());
        };
        let facts = match self.live.as_ref().filter(|live| live.turn == turn) {
            Some(live) => live.facts(),
            None => Facts {
                gauge: self.remembered.context_tokens,
                backend: self.backend.id(),
                ..Facts::default()
            },
        };
        let mut batch = self.recorder.batch();
        compaction_said(&mut batch, turn, &facts);
        batch.commit()?;
        Ok(())
    }

    /// Whether the next turn needs standing Clarp `guidance` and/or the `whose` identity line.
    pub(crate) fn prompt_priming(
        &self,
        backend_session: Option<&str>,
        persona: &str,
        fresh_context: bool,
    ) -> (bool, bool) {
        if fresh_context {
            return (true, true);
        }
        let Some(session_id) = backend_session.filter(|id| !id.is_empty()) else {
            return (true, true);
        };
        let Some(primed) = &self.primed else {
            return (true, true);
        };
        if primed.backend_session != session_id {
            return (true, true);
        }
        let whose_changed = primed.persona != persona || primed.session != self.profile.session;
        (false, whose_changed)
    }

    /// Updates session prompt-priming state after a live turn finishes.
    pub(crate) fn settle_prompt_priming(&mut self, live: &LiveTurn) {
        if live.origin.name() == COMPACTION || live.compacted.is_some() {
            self.primed = None;
            return;
        }
        let Some((persona, session)) = &live.primed_with else {
            return;
        };
        let completed = self
            .recorder
            .agent()
            .last()
            .filter(|last| last.id == live.turn)
            .is_some_and(|last| matches!(last.outcome, Outcome::Completed));
        if !completed {
            return;
        }
        if let Some(backend_session) = self
            .recorder
            .agent()
            .backend_session()
            .filter(|id| !id.is_empty())
        {
            self.primed = Some(PrimedSession {
                backend_session: backend_session.to_owned(),
                persona: persona.clone(),
                session: session.clone(),
            });
        }
    }

    /// The live turn is over, in the log: its files have done their work.
    pub(crate) fn forget_live(&mut self) {
        self.for_its_model = false;
        if let Some(live) = self.live.take() {
            self.settle_prompt_priming(&live);
            // What the turn's end says is kept for the agent's row.
            if let Ok(Some(end)) = self.turn_end(live.turn.0) {
                self.remembered.take(&end);
            }
            self.forget_attempts(live.turn, live.attempt);
        }
    }
}
