use super::*;

impl Actor {
    /// Whether the actor follows this attempt of this turn. What is said of another attempt's
    /// shim is late news: that attempt is over, and its turn may be at its next one.
    pub(crate) fn follows(&self, turn: TurnId, attempt: u32) -> bool {
        self.live
            .as_ref()
            .is_some_and(|live| live.turn == turn && live.attempt == attempt)
    }

    /// The shim for this attempt of the turn could not be started.
    pub fn launch_failed(
        &mut self,
        turn: TurnId,
        attempt: u32,
        reason: &str,
        now_ms: i64,
    ) -> Result<Outputs, ActorError> {
        if self.fork_follows(turn, attempt) {
            return self.fork_gone(turn, attempt, reason, now_ms);
        }
        if !self.follows(turn, attempt) {
            return Ok(Outputs::default());
        }
        // Nothing was given to the tool: the turn is tried again, or ends with its sender told
        // (R121). An opening has a rule of its own, and a turn that is stopped ends. A turn
        // the Host refused for its provider, or whose agent's folder is gone, ends at once:
        // trying again would only be refused again until the agent is put right.
        let kind = failures::classify_error(reason);
        let starting = self.recorder.agent().stopping().is_none()
            && matches!(self.recorder.agent().live(), Some(Turn::Starting(start)) if start.id == turn)
            && self
                .live
                .as_ref()
                .is_some_and(|live| live.turn == turn && !live.opening);
        if starting && let Some(dir) = failures::missing_folder(reason) {
            self.never_run = Some(launch_refused::folder_missing_notice(dir));
        }
        let refusable =
            kind != failures::PROVIDER_MISMATCH && kind != failures::FOLDER_MISSING && starting;
        if refusable {
            let after = after_refusal(
                &mut self.refused,
                self.recorder.agent(),
                turn,
                NO_SHIM,
                reason,
                now_ms,
            );
            match after {
                AfterRefusal::Wait { until_ms } => {
                    let parked = Command::TurnParked {
                        turn,
                        wait: Wait::Retry {
                            until_ms,
                            resume: false,
                        },
                        kind: failures::NOT_STARTED.to_string(),
                        reason: reason.to_string(),
                    };
                    let mut out = Outputs::default();
                    let mut batch = self.recorder.batch();
                    if batch.command(parked, now_ms).is_ok() {
                        let effects = batch.commit()?.effects;
                        out.changed.status = true;
                        self.carry_out(effects, &mut out, now_ms)?;
                        return Ok(out);
                    }
                }
                AfterRefusal::End { notice } => self.never_run = Some(notice),
            }
        }
        let command = Command::StartFailed {
            turn,
            reason: reason.to_string(),
        };
        self.ended_outside_the_spool(turn, command, now_ms)
    }

    /// A call's opening whose shim could not be started in `tries` tries, each a growing pause
    /// apart (issue 769): the turn ends, and the caller is told why in the conversation the
    /// call shows. Nothing was given to the tool.
    pub fn opening_gave_up(
        &mut self,
        turn: TurnId,
        attempt: u32,
        tries: u32,
        reason: &str,
        now_ms: i64,
    ) -> Result<Outputs, ActorError> {
        if !self.follows(turn, attempt) {
            return Ok(Outputs::default());
        }
        if self
            .live
            .as_ref()
            .is_some_and(|live| live.turn == turn && live.opening)
        {
            self.never_run = Some(launch_refused::opening_notice(
                tries,
                reason,
                failures::missing_folder(reason),
            ));
        }
        let command = Command::StartFailed {
            turn,
            reason: reason.to_string(),
        };
        self.ended_outside_the_spool(turn, command, now_ms)
    }

    /// Nothing answers at the shim of this attempt of the turn any more.
    pub fn shim_gone(
        &mut self,
        turn: TurnId,
        attempt: u32,
        now_ms: i64,
    ) -> Result<Outputs, ActorError> {
        if self.fork_follows(turn, attempt) {
            let reason = "the fork's process is gone and did not say how it went";
            return self.fork_gone(turn, attempt, reason, now_ms);
        }
        let mut out = Outputs::default();
        if self.lingering_gone(turn, attempt, &mut out, now_ms)? {
            return Ok(out);
        }
        if !self.follows(turn, attempt) {
            return Ok(Outputs::default());
        }
        let command = Command::TurnEnded {
            turn,
            outcome: RunOutcome::Interrupted {
                reason: "the turn's process is gone and did not say how it went".to_string(),
            },
        };
        let mut out = self.ended_outside_the_spool(turn, command, now_ms)?;
        // Reading what the spool still held may have ended the turn at its end line: its
        // process is the one that is gone, and nothing waits for it any more.
        self.lingering_gone(turn, attempt, &mut out, now_ms)?;
        Ok(out)
    }

    /// Ends a turn on someone's word instead of the spool's. The spool is read first: if it does
    /// say how the turn went, that is what counts.
    pub(crate) fn ended_outside_the_spool(
        &mut self,
        turn: TurnId,
        command: Command,
        now_ms: i64,
    ) -> Result<Outputs, ActorError> {
        let mut out = Outputs::default();
        if self.live.as_ref().map(|live| live.turn) != Some(turn) {
            return Ok(out);
        }
        self.pump(&mut out, now_ms)?;
        if self.live.as_ref().map(|live| live.turn) != Some(turn) {
            return Ok(out);
        }
        // A turn between two attempts has no shim and no tool: what is said of the attempt
        // that is over is late news.
        if !self.recorder.agent().live().is_some_and(Turn::has_process) {
            return Ok(out);
        }
        if !steering::inactive_owner(self.recorder.agent())? {
            out.actions.push(Action::Follow {
                turn,
                attempt: self.attempt_of_live(turn),
                socket: self
                    .profile
                    .socket_path_of(turn, self.attempt_of_live(turn)),
            });
            return Ok(out);
        }
        // An attempt that was stopped for its account, and went without a word in its
        // spool: the turn waits for an account all the same, and the pool is told.
        if self.live.as_ref().is_some_and(|live| live.for_account)
            && self.recorder.agent().stopping().is_none()
        {
            let most = recovery::ACCOUNT_WAIT_MOST_MS + POOL_MARGIN_MS;
            let parked = Command::TurnParked {
                turn,
                wait: Wait::account(now_ms + most),
                kind: failures::USAGE_LIMIT.to_string(),
                reason: STOPPED_FOR_AN_ACCOUNT.to_string(),
            };
            let mut batch = self.recorder.batch();
            steering::recover_reads(
                &mut batch,
                self.backend.as_ref(),
                &self.profile.cwd,
                self.live
                    .as_ref()
                    .map(LiveTurn::open_rows)
                    .unwrap_or_default(),
                now_ms,
                &mut out,
            )?;
            if let Some(live) = self.live.as_mut() {
                live.steering.finish_read(&mut batch, now_ms)?;
            }
            if batch.command(parked, now_ms).is_ok() {
                let effects = batch.commit()?.effects;
                if let Some(live) = self.live.as_mut() {
                    live.for_account = false;
                    live.drafts.clear();
                    live.tools.clear();
                    live.calls.clear();
                }
                let events = self.shown.settle("interrupted", now_ms);
                self.shown_events.extend(events);
                out.changed.status = true;
                out.changed.conversation = true;
                self.carry_out(effects, &mut out, now_ms)?;
                if let Some(pool) = &self.pool {
                    pool.stopped(now_ms);
                }
                return Ok(out);
            }
        }
        // What the agent had written and nobody stored is kept: the user saw it.
        let unfinished = self.drafts().to_vec();
        let mut facts = self.live.as_ref().map(LiveTurn::facts).unwrap_or_default();
        facts.notes = notes_of(self.turn_notes, turn);
        let (message_id, origin) = self
            .live
            .as_ref()
            .map(|live| (live.message_id.clone(), live.origin.clone()))
            .unwrap_or_default();
        let name = turn_name(&message_id).to_string();
        let model = self.turn_model().unwrap_or_default();
        let mut closes = self
            .live
            .as_ref()
            .map(|live| live.last_row.clone())
            .unwrap_or_default();
        let (mut calls, first_written) = self
            .live
            .as_mut()
            .map(|live| {
                let first = std::mem::take(&mut live.first_written);
                (std::mem::take(&mut live.calls), first)
            })
            .unwrap_or_default();
        let was_stopping = self.recorder.agent().stopping().is_some();
        let was_stopped_by_shim = self.live.as_ref().is_some_and(|live| live.stopped_by_shim);
        let mut batch = self.recorder.batch();
        steering::recover_reads(
            &mut batch,
            self.backend.as_ref(),
            &self.profile.cwd,
            conversation::OpenRows {
                drafts: &unfinished,
                calls: &calls,
            },
            now_ms,
            &mut out,
        )?;
        let cut_seqs = Self::cut_short_seqs(batch.agent(), turn);
        if let Some(live) = self.live.as_mut() {
            live.steering.finish_read(&mut batch, now_ms)?;
        }
        for draft in unfinished {
            let piece = Entry::Reply(Reply {
                id: draft.id,
                turn: draft.turn,
                text: kept(draft.text, &draft.origin),
                trace_id: facts.trace_id.clone(),
                origin: draft.origin,
                ..Reply::default()
            });
            closes = piece.id().to_string();
            batch.item(written(&piece, now_ms)?);
        }
        // What is said of the end, and whether that row closes the turn.
        let told = match &command {
            _ if batch.agent().stopping().is_some() => None,
            Command::StartFailed { .. } if self.never_run.is_some() => {
                let text = self.never_run.take().unwrap_or_default();
                Some((
                    never_run(turn, &message_id, text, facts.trace_id.clone()),
                    false,
                ))
            }
            Command::StartFailed { reason, .. } => failure_marker(Failure {
                turn,
                message_id: &message_id,
                origin: &origin,
                kind: failures::NOT_STARTED,
                reason,
                model: &model,
                trace_id: facts.trace_id.clone(),
                resets: None,
            })
            .map(|marker| (marker, false)),
            Command::TurnEnded {
                outcome: RunOutcome::Interrupted { reason },
                ..
            } => {
                let trace = facts.trace_id.clone();
                let notice = ending_notice(turn, &name, "turn-interrupted", reason, trace);
                Some((notice, true))
            }
            _ => None,
        };
        if batch.command(command, now_ms).is_ok() {
            if let Some((notice, closing_row)) = &told {
                if *closing_row {
                    closes = notice.id().to_string();
                }
                batch.item(written(notice, now_ms)?);
            }
            if let Some(end) = closing(&mut batch, turn, &closes, facts) {
                cut_off(&mut batch, &mut calls, &first_written, &end, now_ms)?;
                batch.item(written(&end, now_ms)?);
            }
        }
        let effects = batch.commit()?.effects;
        self.unstored_changes = 0;
        self.never_run = None;
        self.forget_live();
        out.changed.status = true;
        out.changed.conversation = true;
        self.carry_out(effects, &mut out, now_ms)?;
        if let Some(note) =
            self.maybe_cut_short_note(turn, &origin, was_stopping, was_stopped_by_shim, &cut_seqs)?
        {
            out.cut_short = Some(note);
        }
        // The turn that started next may already have something in its spool.
        self.pump(&mut out, now_ms)?;
        Ok(out)
    }

    /// Collects the message sequences belonging to `turn` and every follow-up read into it
    /// (gathered messages, earlier parked attempts' read joins, and this attempt's read/settled
    /// joins), in order, before `TurnEnded` clears them (issue #863).
    pub(crate) fn cut_short_seqs(agent: &clarp_kernel::agent::Agent, turn: TurnId) -> Vec<u64> {
        let mut seqs = Vec::new();
        let mut push = |seq: u64| {
            if !seqs.contains(&seq) {
                seqs.push(seq);
            }
        };
        if let Some(live) = agent.live().filter(|live| live.id() == turn) {
            push(live.message_seq());
        }
        for one in agent.gathered(turn) {
            push(one.message_seq);
        }
        for &seq in agent.carried_joins() {
            push(seq);
        }
        for follow in agent.joins().values() {
            if follow.join.into == turn
                && matches!(
                    follow.stage,
                    clarp_kernel::steering::Stage::Read { .. }
                        | clarp_kernel::steering::Stage::Settled
                )
            {
                push(follow.message_seq);
            }
        }
        seqs
    }

    /// Builds ONE automated note to take up a turn cut short by a restart or external kill
    /// without answering (issue #863). Returns `None` when the user stopped the turn, when a
    /// newer user message already waits or ran, for a compaction/janitor/automated turn, or
    /// when the turn did not end interrupted.
    pub(crate) fn maybe_cut_short_note(
        &self,
        turn: TurnId,
        origin: &Origin,
        was_stopping: bool,
        was_stopped_by_shim: bool,
        seqs: &[u64],
    ) -> Result<Option<CutShort>, ActorError> {
        if was_stopping
            || was_stopped_by_shim
            || matches!(
                origin.name(),
                "heartbeat"
                    | "leader_tick"
                    | "watcher"
                    | "janitor"
                    | clarp_kernel::turn::COMPACTION
                    | clarp_kernel::turn::MADE_WAY
            )
        {
            return Ok(None);
        }
        let agent = self.recorder.agent();
        if agent.live().is_some() || agent.waiting().any(|w| w.origin.is_user_send()) {
            return Ok(None);
        }
        let interrupted = agent.last().is_some_and(|last| {
            last.id == turn
                && matches!(
                    &last.outcome,
                    Outcome::Interrupted { reason } if reason != clarp_kernel::agent_moves::MOVED
                )
        });
        if !interrupted || seqs.is_empty() {
            return Ok(None);
        }
        let mut texts = Vec::with_capacity(seqs.len());
        for &seq in seqs {
            if let Ok(message) = self.message_at(seq) {
                let trimmed = message.text.trim();
                if !trimmed.is_empty() {
                    texts.push(clarp_kernel::python::first(trimmed, 600).to_owned());
                }
            }
        }
        if texts.is_empty() {
            return Ok(None);
        }
        let text = if texts.len() == 1 {
            format!(
                "Your turn was cut short before it answered because its process ended \
                 unexpectedly. Take that work up again from where it stopped (check what you \
                 already did before repeating anything). The message said: \u{ab}{}\u{bb}",
                texts[0]
            )
        } else {
            let mut body = String::from(
                "Your turn was cut short before it answered because its process ended \
                 unexpectedly. Take these messages up again from where it stopped (check what \
                 you already did before repeating anything):",
            );
            body.push_str(&format!("\n- Original message: \u{ab}{}\u{bb}", texts[0]));
            for follow in &texts[1..] {
                body.push_str(&format!(
                    "\n- Message read into the turn: \u{ab}{follow}\u{bb}"
                ));
            }
            body
        };
        let coordination = self.mark(turn.0)?;
        Ok(Some(CutShort {
            coordination,
            note: Message {
                id: format!("u-cut-short-{}", turn.0),
                text,
                origin: Origin::Trigger {
                    name: MADE_WAY.to_owned(),
                },
                trace_id: Some(format!("cut-short-{}", turn.0)),
                unminted: true,
                ..Message::default()
            },
        }))
    }

    /// The silence of the running tool itself. An unlaunched, stopping or parked
    /// turn has no live tool on which to offer this remedy.
    pub fn running_silence_since(&self) -> Option<i64> {
        let Turn::Running(running) = self.recorder.agent().live()? else {
            return None;
        };
        let live = self
            .live
            .as_ref()
            .filter(|live| live.turn == running.id && !live.over)?;
        self.recorder
            .agent()
            .stopping()
            .is_none()
            .then(|| {
                live.last_output_ms
                    .filter(|at| *at > 0)
                    .unwrap_or(running.started_at_ms)
            })
            .filter(|at| *at > 0)
    }
}
