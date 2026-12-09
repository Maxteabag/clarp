//! Spool record pumping and incremental turn state progression.

use super::*;

impl Actor {
    /// Reads on in the spools of the agent's turn and of its fork's, the fork's first: a
    /// fork that has begun to answer has read its message before the agent's own turn,
    /// ending, could give the message back.
    pub(super) fn pump(&mut self, out: &mut Outputs, now_ms: i64) -> Result<(), ActorError> {
        self.pump_as(out, now_ms, Reading::All).map(|_| ())
    }

    /// [`Actor::pump`], reading the live turn's spool as far as `reading` says.
    pub(super) fn pump_as(
        &mut self,
        out: &mut Outputs,
        now_ms: i64,
        reading: Reading,
    ) -> Result<Stepped, ActorError> {
        // What a step left to do is done before anything else is read.
        if let Some(effects) = self.step_owes.take() {
            self.carry_out(effects, out, now_ms)?;
        }
        self.pump_lingering(out, now_ms)?;
        self.pump_fork(out, now_ms)?;
        let stepped = self.pump_main(out, now_ms, reading)?;
        if stepped == Stepped::Wrote {
            return Ok(stepped);
        }
        self.after_main(out, now_ms)?;
        Ok(stepped)
    }

    /// What follows a reading of the live turn's spool.
    pub(super) fn after_main(&mut self, out: &mut Outputs, now_ms: i64) -> Result<(), ActorError> {
        // A turn that ended before its process may have its exit in what was read already.
        self.pump_lingering(out, now_ms)?;
        self.fork_reconcile(out, now_ms)?;
        self.resume_deferred(out, now_ms)
    }

    /// Reads what is new in the live turn's spool and writes what it means to the log, one
    /// commit for each window: the records up to where the turn moved on to something else,
    /// or [`WINDOW`] of them. Reading one window, it stops once that window is written.
    pub(super) fn pump_main(
        &mut self,
        out: &mut Outputs,
        now_ms: i64,
        reading: Reading,
    ) -> Result<Stepped, ActorError> {
        loop {
            // The turn is shown from before its first record is read, and its end after its
            // last one was.
            self.show_turn(now_ms);
            let Some(live) = self.live.as_ref().filter(|live| !live.over) else {
                return Ok(Stepped::Done);
            };
            let turn = live.turn;
            let spool = self.profile.spool_path_of(turn, live.attempt);
            let began = std::time::Instant::now();
            let read = SpoolReader::new(&spool)
                .read_window(live.offset, u64::MAX, WINDOW)
                .map_err(|error| io_error(&spool, error))?;
            held(&self.profile.session, "a window's read", began);
            let began = std::time::Instant::now();
            if read.records.is_empty() && read.damaged.is_empty() {
                return Ok(Stepped::Done);
            }
            out.damaged_lines += read.damaged.len();
            if read.records.iter().any(|record| record.is_final())
                && self.recover_transit_checkpoint(now_ms)?
            {
                out.changed.status = true;
                return Ok(Stepped::Done);
            }
            // Once the terminal record is in this read, a takeover marker cannot arrive
            // between the recovery check and ordinary settlement.
            if read.records.iter().any(|record| record.is_final())
                && let Some(recovered) = self.recover_takeover(now_ms)?
            {
                out.actions.extend(recovered.actions);
                out.changed.conversation = true;
                out.changed.status = true;
                out.changed.queue = true;
                return Ok(Stepped::Done);
            }
            let Some(live) = self.live.as_mut() else {
                return Ok(Stepped::Done);
            };

            let model = live.launch_model.clone().unwrap_or_default();
            let accounts = self.profile.accounts;
            let already_refused = self.recorder.agent().refused_live_binding();
            let mut batch = self.recorder.batch();
            let mut signals = Vec::new();
            let mut shown: Vec<String> = Vec::new();
            let mut aloud: Vec<Spoken> = Vec::new();
            // Where this reading stops before the end of what was read: after the record in
            // which the turn moved on to something else.
            let mut stopped_at: Option<u64> = None;
            let mut cut_short_candidate: Option<(Origin, bool, bool, Vec<u64>)> = None;
            let mut revealed_at = None;
            // Where this reading stops because the turn ended before its process
            // ([`lingering`]): the rest is that process's.
            let mut ended_until: Option<u64> = None;
            for (place, record) in read.records.iter().enumerate() {
                let t = record.t;
                let late = after_stop(record, batch.agent().stopping_since_ms());
                // What a stopped tool prints is not taken, but for its own end of the turn: it
                // settles what was being written when the Stop came, as the exit would, and the
                // turn ends for the user there. What it says of the messages it read does not
                // count: they end with the stopped turn.
                let stop_end = late
                    && matches!(&record.entry, Line::Out(line) if self.backend.ends_turn(line))
                    && lingering::ends_at_answer(live, batch.agent(), EndsAt::Stop);
                // But for words a lane found its tool read, by the tool's own record, while the
                // stopped attempt still holds them unread: they were read before the turn ended,
                // and are not given back to run again (issue 933). The reading is no output.
                let late_read = late
                    && !stop_end
                    && live
                        .steering
                        .confirmed_read_into(&record.entry, batch.agent(), turn);
                if late && !stop_end && !late_read {
                    continue;
                }
                if !late_read {
                    note_output(&mut live.last_output_ms, record);
                }
                let input_skipped = live.steering.input_skipped;
                let evidence = if stop_end {
                    None
                } else {
                    live.steering.record(&record.entry)
                };
                if !input_skipped && live.steering.input_skipped {
                    out.actions.push(Action::Stop {
                        turn,
                        socket: self.profile.socket_path_of(turn, live.attempt),
                        grace_ms: self.profile.stop_grace_ms,
                    });
                }
                let doing = told_activity(batch.agent());
                // What the shim says about the process means the same for every backend. A
                // command the agent refuses is about a turn that is no longer live: late news.
                match &record.entry {
                    Line::Shim(ShimEvent::Spawned { .. }) => {
                        // A launch that went through ends the count of its refusals.
                        self.refused = None;
                        let _ = batch.command(Command::TurnStarted { turn }, t);
                        // The note of the agent's fork this turn was given is told now.
                        if let Some(told) = self.fork.ran(turn, t)? {
                            batch.item(told);
                        }
                    }
                    Line::Shim(ShimEvent::SpawnFailed { error }) => {
                        let reason = error.clone();
                        let stopping = batch.agent().stopping().is_some();
                        // Nothing was given to the tool: a call's opening is tried again a
                        // few times with growing pauses, and then its caller is told why
                        // (issue 769); any other turn as the Python Host tries a launch it
                        // refused before anything was sent, or ended with its sender told
                        // (R121).
                        let mut said = None;
                        // The agent's folder went between the Host's look and the launch:
                        // the turn ends at once, as it would have before the launch. An
                        // opening keeps its own rule: the folder may be back by its next try.
                        let missing = failures::missing_folder(&reason);
                        let folder = missing
                            .filter(|_| !live.opening)
                            .map(launch_refused::folder_missing_notice);
                        if !stopping && folder.is_some() {
                            said = folder;
                        } else if !stopping {
                            let after = if live.opening {
                                match launch_refused::after_opening_refused(live.attempt) {
                                    launch_refused::Next::Wait { ms } => AfterRefusal::Wait {
                                        until_ms: t.saturating_add(ms),
                                    },
                                    launch_refused::Next::End => AfterRefusal::End {
                                        notice: launch_refused::opening_notice(
                                            live.attempt,
                                            &reason,
                                            missing,
                                        ),
                                    },
                                }
                            } else {
                                after_refusal(
                                    &mut self.refused,
                                    batch.agent(),
                                    turn,
                                    NO_TOOL,
                                    &reason,
                                    t,
                                )
                            };
                            match after {
                                AfterRefusal::Wait { until_ms } => {
                                    let park = Command::TurnParked {
                                        turn,
                                        wait: Wait::Retry {
                                            until_ms,
                                            resume: false,
                                        },
                                        kind: failures::NOT_STARTED.into(),
                                        reason: reason.clone(),
                                    };
                                    if batch.command(park, t).is_ok() {
                                        live.over = true;
                                        continue;
                                    }
                                }
                                AfterRefusal::End { notice } => said = Some(notice),
                            }
                        }
                        let failed = batch
                            .command(Command::StartFailed { turn, reason }, t)
                            .is_ok();
                        if failed && let Some(notice) = said {
                            let told =
                                never_run(turn, &live.message_id, notice, live.trace_id.clone());
                            batch.item(written(&told, t)?);
                        } else if failed
                            && !stopping
                            && let Some(marker) = failure_marker(Failure {
                                turn,
                                message_id: &live.message_id,
                                origin: &live.origin,
                                kind: failures::NOT_STARTED,
                                reason: error,
                                model: &model,
                                trace_id: live.trace_id.clone(),
                                resets: None,
                            })
                        {
                            batch.item(written(&marker, t)?);
                        }
                        if failed
                            && let Some(end) = closing(
                                &mut batch,
                                turn,
                                &live.last_row,
                                Facts {
                                    notes: notes_of(self.turn_notes, turn),
                                    ..live.facts()
                                },
                            )
                        {
                            batch.item(written(&end, t)?);
                        }
                        live.over = true;
                    }
                    Line::Shim(ShimEvent::Stopping { .. }) => live.stopped_by_shim = true,
                    Line::Shim(ShimEvent::Exited { signal, .. }) => {
                        live.over = true;
                        live.exit_signal = *signal;
                    }
                    Line::Shim(ShimEvent::Signalled { signal }) => {
                        live.outside.get_or_insert_with(|| signal.clone());
                    }
                    _ => {}
                }
                if !late_read {
                    live.interpreter.on_record(record, &mut signals);
                }
                for signal in signals.drain(..) {
                    let piece = match signal {
                        Signal::Bound { backend_session } => {
                            // Another conversation than the agent had, of a tool that has
                            // that one no more: the Host carried the conversation over.
                            let had = batch.agent().backend_session().map(str::to_string);
                            let command = Command::TurnBound {
                                turn,
                                backend_session,
                            };
                            if batch.command(command, t).is_ok()
                                && let Some(bound) = batch.agent().backend_session()
                                && let Some(had) =
                                    had.filter(|had| had != bound && !self.backend.keeps(had))
                            {
                                out.carried.push((had, bound.to_owned()));
                            }
                            continue;
                        }
                        Signal::Moved(activity) => {
                            let _ = batch.command(Command::TurnMoved { turn, activity }, t);
                            continue;
                        }
                        // The tool must not go on: its shim is told to end it. The turn ends
                        // when the process is gone, as the interpreter then says.
                        Signal::Halt => {
                            out.actions.push(Action::Stop {
                                turn,
                                socket: self.profile.socket_path_of(turn, live.attempt),
                                grace_ms: self.profile.stop_grace_ms,
                            });
                            continue;
                        }
                        Signal::Ended(outcome) => {
                            let outcome = if live.steering.input_skipped {
                                RunOutcome::Failed {
                                    reason:
                                        "Claude completed the input command without starting it"
                                            .into(),
                                }
                            } else {
                                outcome
                            };
                            // Ended from outside the Host, which was not asked to stop it: not
                            // the tool's failure, whatever it wrote as it went (issue 829).
                            let stopping = batch.agent().stopping().is_some();
                            let outcome =
                                outside::settled(outcome, live.outside.as_deref(), stopping);
                            // A tool process killed directly from outside (OOM / kill -9 / kill)
                            // without a Stop says so the same way on every backend (issue #889).
                            let outcome = if !stopping
                                && !live.stopped_by_shim
                                && live.outside.is_none()
                                && let Some(sig) = live.exit_signal
                                && matches!(outcome, RunOutcome::Interrupted { .. })
                            {
                                RunOutcome::Interrupted {
                                    reason: format!(
                                        "The turn's process was ended from outside ({}).",
                                        signal_name(sig)
                                    ),
                                }
                            } else {
                                outcome
                            };
                            if steering::recover_reads(
                                &mut batch,
                                self.backend.as_ref(),
                                &self.profile.cwd,
                                live.open_rows(),
                                t,
                                out,
                            )? {
                                revealed_at = Some(t);
                            }
                            live.steering.finish_read(&mut batch, t)?;
                            let (outcome, parent_facts) = match live.steering.parent() {
                                Some((outcome, facts, closes)) => {
                                    live.last_row.clone_from(closes);
                                    (outcome.clone(), Some(facts.clone()))
                                }
                                None => (outcome, None),
                            };
                            // An attempt that was stopped for its account did not fail: the
                            // turn waits for an account, and the pool is told that nothing
                            // of it runs. One that completed all the same is the turn's end.
                            if live.for_account
                                && outcome != RunOutcome::Completed
                                && batch.agent().stopping().is_none()
                            {
                                let most = recovery::ACCOUNT_WAIT_MOST_MS + POOL_MARGIN_MS;
                                let parked = Command::TurnParked {
                                    turn,
                                    wait: Wait::account(t + most),
                                    kind: failures::USAGE_LIMIT.to_string(),
                                    reason: STOPPED_FOR_AN_ACCOUNT.to_string(),
                                };
                                if batch.command(parked, t).is_ok() {
                                    live.for_account = false;
                                    live.drafts.clear();
                                    live.tools.clear();
                                    live.calls.clear();
                                    let events = self.shown.settle("interrupted", t);
                                    self.shown_events.extend(events);
                                    self.stopped_for_pool = true;
                                    continue;
                                }
                            }
                            // An attempt that failed on something that passes is not the
                            // turn's end: the turn waits, and is tried again.
                            if let RunOutcome::Failed { reason } = &outcome
                                && batch.agent().stopping().is_none()
                            {
                                let kind = failures::classify_error(reason);
                                let waits = batch.agent().live().map(Turn::account_waits);
                                let waits = waits.unwrap_or_default();
                                let offline = batch.agent().live().map_or(0, Turn::offline);
                                // When the account has usage again, where the tool said so
                                // with a usage limit.
                                let resets_at_ms = live
                                    .reset_to_wait_for(t)
                                    .filter(|_| kind == failures::USAGE_LIMIT);
                                // Its last row is still its message only while no attempt
                                // has said or begun anything; and the turn's own record
                                // counts the tools of every attempt, across a restart too.
                                let tools_before = match batch.agent().live() {
                                    Some(Turn::Running(running)) => running.tool_count,
                                    _ => 0,
                                };
                                let nothing_done =
                                    !closed_by_marker(&live.last_row, &live.message_id)
                                        && live.tool_count == 0
                                        && tools_before == 0
                                        && live.said.is_empty()
                                        && live.steering.separate.is_none();
                                let wait = match recovery::after_failed_attempt(
                                    recovery::Failed {
                                        kind,
                                        attempt: live.attempt,
                                        account_waits: waits.count,
                                        offline,
                                        account_wait_since_ms: waits.since_ms,
                                        nothing_done,
                                        busy: failures::provider_busy(reason),
                                        in_call: live.in_call,
                                        resets_at_ms,
                                        now_ms: t,
                                    },
                                    accounts,
                                ) {
                                    recovery::Next::Retry { after_ms, resume } => {
                                        Some(Wait::Retry {
                                            until_ms: t + after_ms,
                                            resume,
                                        })
                                    }
                                    recovery::Next::Account { until_ms } => Some(Wait::Account {
                                        until_ms,
                                        resets_at_ms,
                                    }),
                                    // The Host checks the network at once: the turn's wait
                                    // is new, and nothing is known of it yet.
                                    recovery::Next::Network { until_ms, resume } => {
                                        Some(Wait::Network { until_ms, resume })
                                    }
                                    recovery::Next::Pool { .. }
                                        if kind == failures::USAGE_LIMIT
                                            && self.pool.as_ref().is_some_and(|pool| {
                                                pool.login_changed_since_dispatch(
                                                    turn,
                                                    live.attempt,
                                                )
                                            }) =>
                                    {
                                        // This attempt crossed a login change. Try its turn on
                                        // the current login before stopping the rest of the pool.
                                        Some(Wait::Retry {
                                            until_ms: t,
                                            resume: !nothing_done,
                                        })
                                    }
                                    recovery::Next::Pool { plan } => {
                                        let pool = self.pool.as_ref();
                                        let waits = pool.is_some_and(|pool| {
                                            pool.failed(turn, plan, resets_at_ms, t)
                                        });
                                        let until_ms = recovery::pool_wait_until(resets_at_ms, t)
                                            + POOL_MARGIN_MS;
                                        // The reset the wait shows is the pool's: none while
                                        // another seat would take the turn, and the first
                                        // seat's that regains room where none would.
                                        let shown = pool.map_or(resets_at_ms, |pool| {
                                            pool.shown_reset(resets_at_ms, t)
                                        });
                                        waits.then_some(Wait::Account {
                                            until_ms,
                                            resets_at_ms: shown,
                                        })
                                    }
                                    recovery::Next::Fail
                                    | recovery::Next::Offline { .. }
                                    | recovery::Next::NetworkGone => None,
                                };
                                if let Some(wait) = wait {
                                    let parked = Command::TurnParked {
                                        turn,
                                        wait,
                                        kind: kind.to_string(),
                                        reason: reason.clone(),
                                    };
                                    if batch.command(parked, t).is_ok() {
                                        // What the attempt was writing when it failed is
                                        // not said: the next one says it.
                                        live.drafts.clear();
                                        live.tools.clear();
                                        live.calls.clear();
                                        // Nor does anything of it still run for those who
                                        // watch.
                                        let events = self.shown.settle("interrupted", t);
                                        self.shown_events.extend(events);
                                        continue;
                                    }
                                }
                            }
                            // What is said of the end, and whether that row closes the turn.
                            let told = match &outcome {
                                // It went because it was told to: nothing to explain.
                                _ if batch.agent().stopping().is_some() => None,
                                RunOutcome::Failed { reason } => failure_marker(Failure {
                                    turn,
                                    message_id: &live.message_id,
                                    origin: &live.origin,
                                    kind: failures::classify_error(reason),
                                    reason,
                                    model: &model,
                                    trace_id: live.trace_id.clone(),
                                    resets: live.reset_to_wait_for(t).map(|at_ms| {
                                        failures::Resets {
                                            at_ms,
                                            said_at_ms: t,
                                        }
                                    }),
                                })
                                .map(|marker| {
                                    let closes = closed_by_marker(&live.last_row, &live.message_id);
                                    (marker, closes)
                                }),
                                RunOutcome::Interrupted { reason } => {
                                    let name = turn_name(&live.message_id);
                                    let trace = live.trace_id.clone();
                                    let code = "turn-interrupted";
                                    Some((ending_notice(turn, name, code, reason, trace), true))
                                }
                                RunOutcome::Completed | RunOutcome::Stopped { .. } => None,
                            };
                            if matches!(outcome, RunOutcome::Interrupted { .. }) {
                                cut_short_candidate = Some((
                                    live.origin.clone(),
                                    stopping,
                                    live.stopped_by_shim,
                                    Self::cut_short_seqs(batch.agent(), turn),
                                ));
                            }
                            let ended = batch
                                .command(Command::TurnEnded { turn, outcome }, t)
                                .is_ok();
                            if let (true, Some((notice, closing_row))) = (ended, told) {
                                if closing_row {
                                    live.last_row = notice.id().to_string();
                                }
                                batch.item(written(&notice, t)?);
                            }
                            if ended
                                && let Some(end) = closing(
                                    &mut batch,
                                    turn,
                                    &live.last_row,
                                    Facts {
                                        notes: notes_of(self.turn_notes, turn),
                                        ..parent_facts.unwrap_or_else(|| live.facts())
                                    },
                                )
                            {
                                cut_off(&mut batch, &mut live.calls, &live.first_written, &end, t)?;
                                batch.item(written(&end, t)?);
                            }
                            continue;
                        }
                        Signal::Live(reply) => {
                            if !shown.contains(&reply.id) {
                                shown.push(reply.id.clone());
                            }
                            show(&mut live.drafts, turn, &live.origin, reply, t);
                            continue;
                        }
                        Signal::Glimpse(glimpse) => {
                            // A plan the tool changes is work: what was said before it was said
                            // along the way.
                            if let clarp_kernel::live::Glimpse::Plan { steps, .. } = &glimpse
                                && let Some(followed) = live.said.plan(steps)
                            {
                                follow(&mut batch, followed, turn, t)?;
                            }
                            // Of the turn that is shown, and of no other: what a turn that
                            // is over still says is not given to the one after it.
                            if let Some((_, name)) =
                                self.shown_turn.as_ref().filter(|(held, _)| *held == turn)
                            {
                                let events = self.shown.show(&glimpse, Some(name), t);
                                self.shown_events.extend(events);
                            }
                            continue;
                        }
                        Signal::Model(named) => {
                            live.model = Some(named);
                            continue;
                        }
                        Signal::Usage {
                            tokens_in,
                            tokens_out,
                        } => {
                            live.tokens = Some((tokens_in, tokens_out));
                            continue;
                        }
                        Signal::Total {
                            tokens_in,
                            tokens_out,
                        } => {
                            live.total = Some((tokens_in, tokens_out));
                            continue;
                        }
                        Signal::Context { tokens } => {
                            live.context = Some(tokens);
                            continue;
                        }
                        Signal::Compacted(record) => {
                            live.compacted = compaction::newest(live.compacted, Some(record));
                            continue;
                        }
                        Signal::Concluded => {
                            live.concluded = true;
                            continue;
                        }
                        Signal::Answered => {
                            live.answered = true;
                            continue;
                        }
                        Signal::Limits(said) => {
                            live.limits = Some((t, said));
                            continue;
                        }
                        Signal::OutUntil { at_ms } => {
                            live.out_until_ms = Some(at_ms);
                            continue;
                        }
                        Signal::ProviderUsage(used) => {
                            live.provider_usage = used;
                            continue;
                        }
                        Signal::TurnCost { micros } => {
                            live.per_turn_cost = Some(micros);
                            continue;
                        }
                        Signal::Cost { micros } => {
                            live.cost = Some(micros);
                            continue;
                        }
                        Signal::Reply(mut reply) => {
                            // The finished reply takes the place of the one being written.
                            live.drafts.retain(|draft| draft.id != reply.id);
                            reply.trace_id = live.trace_id.clone();
                            reply.origin = live.origin.clone();
                            // Whose words these are: the agent's own session with its tool.
                            reply.backend_session =
                                batch.agent().backend_session().map(str::to_owned);
                            let speak = if let Some(separate) = &live.steering.separate {
                                reply.turn = separate.turn.0;
                                reply.trace_id.clone_from(&separate.message.trace_id);
                                reply.origin = separate.reply_origin();
                                separate.message.speak
                            } else {
                                live.speak
                            };
                            let has_teams = self.teams.is_some();
                            let (text, idle) =
                                kept_words(std::mem::take(&mut reply.text), &reply.origin);
                            reply.text = text;
                            if idle && has_teams {
                                teams::record_noop(&mut batch, &reply.id, t)?;
                            }
                            if has_teams {
                                teams::capture(&mut batch, &reply, t)?;
                            }
                            let followed = live.said.reply(
                                &reply.id,
                                !reply.text.trim().is_empty(),
                                !reply.tools.is_empty(),
                                Some(Shown {
                                    hub: &mut self.shown,
                                    now: t,
                                    events: &mut self.shown_events,
                                }),
                            );
                            follow(&mut batch, followed, turn, t)?;
                            // What the reply marks for the ear waits to be spoken from the
                            // moment the reply is in the conversation.
                            if speak {
                                let trace = reply.trace_id.as_deref();
                                for line in lines_of(&reply.id, reply.turn, &reply.text, trace, t) {
                                    batch.item(record_item(kind::LINE, line.id.clone(), &line, t)?);
                                    aloud.push(line);
                                }
                            }
                            Entry::Reply(reply)
                        }
                        Signal::Tool(mut call) => {
                            call.origin = live.origin.clone();
                            call.trace_id = live.trace_id.clone();
                            if let Some(separate) = &live.steering.separate {
                                call.turn = separate.turn.0;
                                call.trace_id.clone_from(&separate.message.trace_id);
                                call.origin = separate.reply_origin();
                            }
                            // A call no message carries is a row, and work, when it begins.
                            let known = live.tools.iter().any(|tool| tool.id == call.id);
                            if call.reply.is_none()
                                && (call.status == ToolStatus::Running || !known)
                            {
                                follow(&mut batch, live.said.work(), turn, t)?;
                            }
                            // Every call is counted once, when it is first seen, also one that
                            // comes already done (a file change): as those who watch the turn
                            // are shown it (issue 801).
                            if live.counted.insert(call.id.clone()) {
                                live.tool_count = live.tool_count.saturating_add(1);
                                if call.status != ToolStatus::Running {
                                    live.came_done = live.came_done.saturating_add(1);
                                }
                            }
                            follow_tool(&mut live.tools, &mut live.calls, &call);
                            Entry::Tool(call)
                        }
                        Signal::Notice(notice) => Entry::Notice(notice),
                    };
                    // A part of a row is no row: the row it is a part of stays the last.
                    if piece.part_of().is_none() {
                        if let Some(separate) = live.steering.separate.as_mut() {
                            separate.closes = piece.id().to_string();
                        } else {
                            live.last_row = piece.id().to_string();
                        }
                    }
                    // A call that is a row by itself and is written again keeps the time of
                    // its first writing.
                    let at = match &piece {
                        Entry::Tool(call) if call.reply.is_none() => {
                            *live.first_written.entry(call.id.clone()).or_insert(t)
                        }
                        _ => t,
                    };
                    batch.item(written(&piece, at)?);
                }
                if let Some(event) = evidence {
                    let facts = live.facts();
                    let rows = conversation::OpenRows {
                        drafts: &live.drafts,
                        calls: &live.calls,
                    };
                    let read_before = out.joined_reads.len();
                    let separate_before = live.steering.separate.is_some();
                    if let Some(sharing) = live.steering.observe(
                        &event,
                        &mut batch,
                        facts,
                        (&live.last_row, rows),
                        t,
                        out,
                    )? {
                        // The user's own message carries the app's audio setting now: it
                        // turns the turn's speech on or off. Another sender's can only
                        // ask for it.
                        // A call's turn is speech by nature: a message read into it may only
                        // ask for speech, never turn it off.
                        if sharing.user && !live.in_call {
                            live.speak = sharing.speak;
                        } else {
                            live.speak |= sharing.speak;
                        }
                        if sharing.revealed {
                            revealed_at = Some(t);
                        }
                        out.changed.status = true;
                    }
                    // A message read into the turn closes what the turn said before it.
                    if out.joined_reads.len() > read_before {
                        let own_turn = !separate_before && live.steering.separate.is_some();
                        let shown = Shown {
                            hub: &mut self.shown,
                            now: t,
                            events: &mut self.shown_events,
                        };
                        live.said.read(own_turn, shown);
                        // Those who watch the turn are told what it read: its working line goes
                        // below the newest of them (issue 808).
                        let read: Vec<String> = out.joined_reads[read_before..]
                            .iter()
                            .map(|read| read.row.clone())
                            .collect();
                        let events = self.shown.read_rows(&read, t);
                        self.shown_events.extend(events);
                    }
                }
                // The turn ends for the user at its tool's own end line, while the process goes
                // on a moment longer: where the tool said its answer is whole and nothing else
                // of the turn is owed, or where it was stopped.
                let answered = std::mem::take(&mut live.answered);
                let ends_at = if stop_end {
                    Some(EndsAt::Stop)
                } else if answered && lingering::ends_at_answer(live, batch.agent(), EndsAt::Answer)
                {
                    Some(EndsAt::Answer)
                } else {
                    None
                };
                if let Some(at) = ends_at {
                    live.steering.finish_read(&mut batch, t)?;
                    // A stopped turn is told stopped, whatever the tool said.
                    let outcome = match at {
                        EndsAt::Answer => RunOutcome::Completed,
                        EndsAt::Stop => RunOutcome::Interrupted {
                            reason: "the turn was stopped".to_string(),
                        },
                    };
                    if batch
                        .command(Command::TurnEnded { turn, outcome }, t)
                        .is_ok()
                    {
                        if let Some(end) = closing(
                            &mut batch,
                            turn,
                            &live.last_row,
                            Facts {
                                notes: notes_of(self.turn_notes, turn),
                                ..live.facts()
                            },
                        ) {
                            cut_off(&mut batch, &mut live.calls, &live.first_written, &end, t)?;
                            batch.item(written(&end, t)?);
                        }
                        live.ended_at = Some(at);
                        ended_until =
                            Some(read.ends.get(place).copied().unwrap_or(read.next_offset));
                        break;
                    }
                }
                // The turn moved on to something else: what was read up to here is written
                // down by itself, and how the agent stood is noted, before what came after.
                if !live.over && told_activity(batch.agent()) != doing {
                    stopped_at = Some(read.ends.get(place).copied().unwrap_or(read.next_offset));
                    break;
                }
            }
            let read_until = stopped_at.or(ended_until).unwrap_or(read.next_offset);
            if live.over
                && batch
                    .agent()
                    .live()
                    .is_some_and(|held| held.id() == turn && held.has_process())
            {
                // The process is gone and its backend did not say how the turn went.
                let reason = "the tool ended and nothing said how";
                if steering::recover_reads(
                    &mut batch,
                    self.backend.as_ref(),
                    &self.profile.cwd,
                    live.open_rows(),
                    now_ms,
                    out,
                )? {
                    revealed_at = Some(now_ms);
                }
                live.steering.finish_read(&mut batch, now_ms)?;
                let stopping = batch.agent().stopping().is_some();
                cut_short_candidate = Some((
                    live.origin.clone(),
                    stopping,
                    live.stopped_by_shim,
                    Self::cut_short_seqs(batch.agent(), turn),
                ));
                let outcome = RunOutcome::Interrupted {
                    reason: reason.to_string(),
                };
                let ended = batch
                    .command(Command::TurnEnded { turn, outcome }, now_ms)
                    .is_ok();
                if ended && !stopping {
                    let notice = ending_notice(
                        turn,
                        turn_name(&live.message_id),
                        "turn-interrupted",
                        reason,
                        live.trace_id.clone(),
                    );
                    live.last_row = notice.id().to_string();
                    batch.item(written(&notice, now_ms)?);
                }
                if ended
                    && let Some(end) = closing(
                        &mut batch,
                        turn,
                        &live.last_row,
                        Facts {
                            notes: notes_of(self.turn_notes, turn),
                            ..live.facts()
                        },
                    )
                {
                    cut_off(
                        &mut batch,
                        &mut live.calls,
                        &live.first_written,
                        &end,
                        now_ms,
                    )?;
                    batch.item(written(&end, now_ms)?);
                }
            }
            let wrote = !batch.is_empty();
            if wrote {
                batch.cursor(turn, read_until, now_ms);
            }
            held(&self.profile.session, "a window's records", began);
            let began = std::time::Instant::now();
            let committed = batch.commit()?;
            held(&self.profile.session, "a window's commit", began);
            if let Some(at) = revealed_at {
                let events = self
                    .shown
                    .set_turn_audience(clarp_kernel::coordination::USER, at);
                self.shown_events.extend(events);
            }
            if !already_refused && self.recorder.agent().refused_live_binding() {
                clarp_backend::past::report_refused_session(self.backend.id());
            }
            live.offset = read_until;
            for line in &aloud {
                self.speech.apply(line);
                out.changed.speech = true;
            }
            if wrote {
                self.unstored_changes = 0;
                out.changed.conversation = true;
                out.changed.status |= !committed.events.is_empty();
            }
            let base = self.recorder.last_seq() * REVISION_STEP;
            for draft in &mut live.drafts {
                if shown.contains(&draft.id) {
                    self.unstored_changes += 1;
                    draft.revision = base + self.unstored_changes.min(REVISION_STEP - 1);
                    self.shown_revision = draft.revision;
                    out.changed.conversation = true;
                }
            }
            let over = live.over;
            let lingers = live.ended_at.is_some();
            self.say_owed_compaction()?;
            // The turn is over when its attempt is and it does not wait for another. One that
            // ended before its process is followed to its exit.
            if lingers {
                self.linger(now_ms);
            } else if over && self.recorder.agent().live().map(Turn::id) != Some(turn) {
                self.forget_live();
            }
            if let Some((origin, was_stopping, was_stopped_by_shim, seqs)) = cut_short_candidate
                && let Some(note) = self.maybe_cut_short_note(
                    turn,
                    &origin,
                    was_stopping,
                    was_stopped_by_shim,
                    &seqs,
                )?
            {
                out.cut_short = Some(note);
            }
            // Reading one window, what follows from it waits for the next step: what the window
            // wrote is shown first.
            if reading == Reading::Window {
                self.step_owes = Some(committed.effects);
            } else {
                self.carry_out(committed.effects, out, now_ms)?;
            }
            // That nothing of the turn runs any more is in the log: the pool is told.
            if std::mem::take(&mut self.stopped_for_pool)
                && let Some(pool) = &self.pool
            {
                pool.stopped(now_ms);
            }
            if let Some(until) = stopped_at {
                // What could not be read after that point is found again by the next reading.
                let again = read.damaged.iter().filter(|line| line.offset >= until);
                out.damaged_lines = out.damaged_lines.saturating_sub(again.count());
                out.passed.push(self.status());
            }
            // One window is in the log: a step ends here, for what it wrote to be shown before
            // anything follows from it.
            if reading == Reading::Window {
                return Ok(Stepped::Wrote);
            }
        }
    }
}
