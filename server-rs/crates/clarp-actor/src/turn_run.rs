//! Turn launch, rejoin, spool attachment, and prompt priming.

use super::*;

impl Actor {
    /// The live turn's spool may have grown.
    pub fn spool_changed(&mut self, now_ms: i64) -> Result<Outputs, ActorError> {
        let mut out = Outputs::default();
        self.pump(&mut out, now_ms)?;
        Ok(out)
    }

    /// The live turn's spool may have grown: a step of reading it. A step that reads writes
    /// one window of it to the log in one commit, the records up to where the turn moved on to
    /// something else, and stops there ([`Stepped::Wrote`]), for what it wrote to be shown at
    /// once; the next step does what follows from that window (the next turn it starts) and
    /// says whether the spool may hold more. A long reading so shows each window as soon as it
    /// is on disk, and a turn's answer before the turn after it starts (issue 831).
    pub fn spool_step(&mut self, now_ms: i64) -> Result<(Outputs, Stepped), ActorError> {
        let mut out = Outputs::default();
        if let Some(effects) = self.step_owes.take() {
            let began = std::time::Instant::now();
            self.carry_out(effects, &mut out, now_ms)?;
            self.after_main(&mut out, now_ms)?;
            held(&self.profile.session, "what follows a window", began);
            // A turn that is still followed, or the one the window started, may have more in its
            // spool. One that ended, or whose process is gone, has nothing more to be read:
            // what its process still prints after its end is read for it as it lingers.
            let more = self.live.as_ref().is_some_and(|live| !live.over);
            return Ok((out, if more { Stepped::More } else { Stepped::Done }));
        }
        let stepped = self.pump_as(&mut out, now_ms, Reading::Window)?;
        Ok((out, stepped))
    }

    pub(super) fn carry_out(
        &mut self,
        effects: Vec<Effect>,
        out: &mut Outputs,
        now_ms: i64,
    ) -> Result<(), ActorError> {
        self.flush_teams()?;
        for effect in effects {
            match effect {
                Effect::StartTurn { turn, message_seq } => {
                    out.changed.status = true;
                    let attempt = match self.recorder.agent().live() {
                        Some(Turn::Starting(starting)) if starting.id == turn => starting.attempt,
                        _ => 1,
                    };
                    self.start(turn, message_seq, attempt, out, now_ms)?;
                }
                Effect::RetryTurn {
                    turn,
                    message_seq,
                    attempt,
                } => {
                    out.changed.status = true;
                    self.start(turn, message_seq, attempt, out, now_ms)?;
                }
                // A turn that waits for the agent's fork has no shim: it is gone at once.
                Effect::StopTurn { turn } if self.launch_deferred(turn) => {
                    let attempt = self.attempt_of_live(turn);
                    self.undefer_launch();
                    let gone = self.shim_gone(turn, attempt, now_ms)?;
                    out.actions.extend(gone.actions);
                    out.changed.status |= gone.changed.status;
                    out.changed.queue |= gone.changed.queue;
                    out.changed.conversation |= gone.changed.conversation;
                }
                Effect::StopTurn { turn } => out.actions.push(Action::Stop {
                    turn,
                    socket: self
                        .profile
                        .socket_path_of(turn, self.attempt_of_live(turn)),
                    grace_ms: self.profile.stop_grace_ms,
                }),
            }
        }
        Ok(())
    }

    /// Which attempt of this turn the actor follows: 1 when it follows none of it.
    pub(super) fn attempt_of_live(&self, turn: TurnId) -> u32 {
        self.live
            .as_ref()
            .filter(|live| live.turn == turn)
            .map_or(1, |live| live.attempt)
    }

    /// Hands an attempt of a turn to a shim: the message goes to disk, and the world is asked
    /// to launch. A later attempt is given the same message; the tool is started on the
    /// session it named in an earlier one, when it named one.
    pub(super) fn start(
        &mut self,
        turn: TurnId,
        message_seq: Seq,
        attempt: u32,
        out: &mut Outputs,
        now_ms: i64,
    ) -> Result<(), ActorError> {
        let message = self.message_at(message_seq)?;
        let origin_is_user = message.origin.is_user_send();
        let opening = if opening_message(&message) {
            // A missing tool leaves only the shim's optional session record and
            // SpawnFailed. A lost, damaged, or already invoked attempt has no
            // evidence that can release its launch.
            let previous_unsent = attempt > 1 && {
                let path = self.profile.spool_path_of(turn, attempt - 1);
                SpoolReader::new(path)
                    .read_window(0, u64::MAX, 3)
                    .is_ok_and(|read| {
                        read.damaged.is_empty()
                            && matches!(
                                read.records.as_slice(),
                                [clarp_spool::Record {
                                    entry: Line::Shim(ShimEvent::SpawnFailed { .. }),
                                    ..
                                }] | [
                                    clarp_spool::Record {
                                        entry: Line::Shim(ShimEvent::Session { .. }),
                                        ..
                                    },
                                    clarp_spool::Record {
                                        entry: Line::Shim(ShimEvent::SpawnFailed { .. }),
                                        ..
                                    }
                                ]
                            )
                    })
            };
            Some(Box::new(OpeningOrder {
                id: message.client_id().to_string(),
                trace: message.trace_id.clone().unwrap_or_default(),
                previous_unsent,
            }))
        } else {
            None
        };
        let client_id = message.told_id().to_string();
        // Whatever an attempt before it waited for, this one begins.
        self.for_its_model = false;
        // What the attempts before put into the conversation is still the turn's.
        let before = self.live.take().filter(|live| live.turn == turn);
        let takeover = self.recorder.agent().live_takeover().cloned();
        let (backend_session, new_session) = match &takeover {
            Some(start)
                if matches!(
                    start.input,
                    clarp_kernel::takeover::Input::ClaudeFresh { .. }
                ) =>
            {
                (None, start.session.clone())
            }
            Some(start) => (
                Some(start.session.clone()),
                self.profile.conversation_id.clone(),
            ),
            None => (
                self.recorder.agent().backend_session().map(str::to_string),
                self.profile.conversation_id.clone(),
            ),
        };
        // A tool that lets go of old conversations no longer has this one: named, it would
        // begin an empty one without a word. The turn begins a new one instead, which opens
        // with the Host's own record of the old.
        let lost = takeover.is_none()
            && backend_session
                .as_deref()
                .is_some_and(|session| !self.backend.keeps(session));
        // A session whose history the provider rejected fails the same way however often it
        // is asked (a tool result it calls empty, a call id too long), and one too long for
        // its model fits no better: the turn after such a failure begins a new session, which
        // opens with the Host's own record of the conversation (`docs/turn-errors.md`). A
        // tool that can shorten its own conversation is asked to (`compact_retry`) instead.
        // Only the turn's first attempt: the session it begins is the turn's from then on, and
        // a later attempt (after a wait, a busy provider, a restart) goes on in it. Never a
        // compaction, whose word means nothing in an empty session.
        let compacting = matches!(&message.origin, Origin::Trigger { name } if name == COMPACTION);
        let rejected = takeover.is_none()
            && attempt <= 1
            && before.is_none()
            && !matches!(self.recorder.agent().live(), Some(Turn::Starting(starting)) if starting.ran_before)
            && !compacting
            && backend_session.is_some()
            && self.recorder.agent().last().is_some_and(|last| {
                matches!(&last.outcome, Outcome::Failed { kind, .. }
                    if kind == failures::INVALID_REQUEST
                        || (kind == failures::PROMPT_TOO_LONG && self.backend.shortens_with().is_none()))
            });
        let lost = lost || rejected;
        let backend_session = backend_session.filter(|_| !lost);
        // An agent that changed its tool, whose new tool has no session of its conversation:
        // the turn begins one, which opens with the Host's record of it.
        let carried_from = self
            .recorder
            .agent()
            .carried_from()
            .filter(|_| takeover.is_none() && backend_session.is_none())
            .map(str::to_string);
        // A turn that waited for an account is taken up again: the tool, which has the turn
        // in its own session, is told so. One whose tool never got as far as a session is
        // given the message, as if for the first time.
        let recovering = match self.recorder.agent().live() {
            Some(Turn::Starting(starting)) if starting.recovering && backend_session.is_some() => {
                Some(starting.account.count > 1)
            }
            _ => None,
        };
        // Compaction takes the tool's own word alone. Native goal reservations are
        // bare too: the lane sends no prompt, so it cannot deliver a team brief.
        let bare = message.origin == Origin::NativeGoal
            || matches!(&message.origin, Origin::Trigger { name } if name == COMPACTION);
        let preferences = self.launch_preferences(&message);
        // A turn whose provider turned an attempt away after its work had begun goes on from
        // where it stands; one that has done nothing is given its message anew.
        let resuming = matches!(
            self.recorder.agent().live(),
            Some(Turn::Starting(starting)) if starting.resuming && backend_session.is_some()
        );
        // The user's messages that waited directly behind this one go to the tool with it, as
        // one turn. A later attempt is given the same ones again: the kernel keeps them.
        let gather = attempt <= 1
            && origin_is_user
            && takeover.is_none()
            && message.can_be_read_together()
            && !self.fork_runs()
            && !self.lingers()
            && self.mark(turn.0)?.is_none();
        let together = if bare || opening.is_some() {
            Vec::new()
        } else {
            self.together(turn, gather.then_some(&message), out, now_ms)?
        };
        // Each of the user's sends carries the app's audio setting when it was sent: the
        // newest of those read together says whether the turn is spoken.
        let speak = together.last().map_or(message.speak, |one| one.speak);
        let unheard = message.unheard || together.iter().any(|one| one.unheard);
        let reply_trace = together::reply_trace(&message, together.last());
        let resumed_by_transit = self.recorder.agent().resumed_by_transit(turn, attempt);
        // When recovering or resuming a turn after an account limit or retry, include any
        // follow-up messages that were steered/read into earlier attempts so they are never lost
        // from the recovery prompt (issue #1003).
        let carried_join_messages: Vec<Message> =
            if !bare && (recovering.is_some() || resuming || resumed_by_transit) {
                let mut loaded = Vec::new();
                for &seq in self.recorder.agent().carried_joins() {
                    if let Ok(joined) = self.message_at(seq)
                        && !joined.text.trim().is_empty()
                    {
                        loaded.push(joined);
                    }
                }
                loaded
            } else {
                Vec::new()
            };
        let text = if together.is_empty() && carried_join_messages.is_empty() {
            message.text.clone()
        } else {
            let texts: Vec<&str> = std::iter::once(message.text.as_str())
                .chain(together.iter().map(|one| one.text.as_str()))
                .chain(carried_join_messages.iter().map(|one| one.text.as_str()))
                .collect();
            told::together(&texts)
        };
        let prompt = match recovering.filter(|_| !bare) {
            _ if resumed_by_transit && !bare => recovery::transit_prompt(&text),
            Some(relapsed) => recovery::resume_prompt(self.backend.id(), &text, relapsed),
            None if resuming && !bare => recovery::continue_prompt(&text),
            None => text,
        };
        let prompt = if (lost || carried_from.is_some()) && !bare {
            let label = |id: &str| {
                clarp_backend::catalogue::declared(id)["shown"]["label"]
                    .as_str()
                    .map_or_else(|| id.to_string(), str::to_string)
            };
            let tool = label(self.backend.id());
            let opening = self.recorder.agent().carried_opening().map(str::to_string);
            match carried_from.as_deref().filter(|_| !lost) {
                // What was carried when the agent moved, made then.
                Some(_) if opening.is_some() => told::opened(opening.as_deref(), &prompt),
                // What moved with the agent is carried with the tools it used, as quoted
                // blocks: the new tool has no form of its own for another's calls.
                Some(from) => {
                    let mut said = self.said_until(told::CARRIED_MOST, Some(&message.id))?;
                    if from == "claude" {
                        let home = std::env::var_os("HOME")
                            .map_or_else(|| PathBuf::from("/"), PathBuf::from);
                        let projects =
                            clarp_backend::transit::tool_home("claude", &home).join("projects");
                        let cwd = self.profile.cwd.to_string_lossy();
                        clarp_backend::transit::whole_results(&mut said, &projects, &cwd);
                    }
                    let said: Vec<(bool, String)> = said
                        .iter()
                        .map(|one| {
                            let by_user = one.role == clarp_backend::transit::Role::User;
                            (by_user, clarp_backend::transit::with_quoted(one))
                        })
                        .collect();
                    let said: Vec<(bool, &str)> = said
                        .iter()
                        .map(|(by_user, text)| (*by_user, text.as_str()))
                        .collect();
                    told::carried(&tool, &label(from), &said, &prompt)
                }
                None => {
                    let said = self.said_before(&message.id)?;
                    let said: Vec<(bool, &str)> = said
                        .iter()
                        .map(|(by_user, text)| (*by_user, text.as_str()))
                        .collect();
                    told::restored(&tool, &said, &prompt)
                }
            }
        } else {
            prompt
        };
        // A user who began to speak before hearing the last reply: the tool is told so before
        // the words. The conversation keeps the words as they were said.
        let prompt = if unheard && !bare {
            told::unheard(&prompt)
        } else {
            prompt
        };
        let fork_note = self.fork_note(turn, bare || opening.is_some(), out, now_ms)?;
        let told = self.profile.told.as_ref().filter(|_| !bare);
        let mut brief = if let Some(teams) = &self.teams
            && !bare
        {
            teams.brief(
                &self.profile.agent_id,
                &self.profile.session,
                message.origin.name(),
            )
        } else {
            clarp_kernel::teams::runtime::Brief::default()
        };
        if self.profile.hides_coordination
            && told.is_some_and(|told| told.coordination_hidden)
            && let Ok(Some(agent_id)) = self.mark(turn.0)
        {
            let sender = message
                .sender
                .as_ref()
                .filter(|sender| sender.agent_id == agent_id)
                .map(|sender| {
                    if sender.name.is_empty() {
                        sender.session.as_str()
                    } else {
                        sender.name.as_str()
                    }
                });
            let reminder =
                clarp_kernel::hidden_coordination::reminder(&self.profile.session, sender);
            brief.append_protocol(&reminder);
        } else {
            brief.append_protocol(&brief.chat_view.reminder(&self.profile.session));
        }
        if self.teams.is_some() && !bare {
            let key = clarp_kernel::journal::team_transit::launch_key(turn, attempt);
            if !brief.ids.is_empty() || self.recorder.log().find(&key)?.is_some() {
                let mut batch = self.recorder.batch();
                batch.item(record_item(kind::TEAM_PROMPT, key, &brief.ids, 0)?);
                batch.commit()?;
            }
        }
        let prompt = brief.prompt(&prompt);
        // What the agent's fork said and did while this session was busy opens its next turn.
        let prompt = match fork_note {
            Some(note) => format!("{note}\n\n{prompt}"),
            None => prompt,
        };
        let named_session = self
            .backend
            .binds_at_spawn()
            .then(|| {
                backend_session
                    .clone()
                    .unwrap_or_else(|| new_session.clone())
            })
            .filter(|id| !id.is_empty());
        let fresh_context = takeover.is_some() || lost || carried_from.is_some();
        let (include_guidance, include_whose) = told.map_or((true, true), |told| {
            self.prompt_priming(backend_session.as_deref(), &told.persona, fresh_context)
        });
        let primed_with = told.map(|told| (told.persona.clone(), self.profile.session.clone()));
        let mut launch = self.backend.launch(&TurnSpec {
            agent_id: self.profile.agent_id.clone(),
            session: self.profile.session.clone(),
            turn: turn.0,
            attempt,
            trace_id: message.trace_id.clone(),
            takeover: takeover.map(|start| start.input),
            cwd: self.profile.cwd.clone(),
            prompt,
            // The first turn starts the tool's session under the conversation's own name.
            new_session: Some(new_session)
                .filter(|name| backend_session.is_none() && !name.is_empty()),
            backend_session,
            model: preferences.model.clone(),
            effort: preferences.effort.clone(),
            identity: told.and_then(|told| told.identity.clone()),
            // How to speak is told to a turn whose answer is read aloud, and to no other.
            told: told.map(|told| told::Turn {
                persona: told.persona.clone(),
                spoken: speak.then_some(told.sound),
                call: message.call.clone(),
                text_ack: opening.is_none()
                    && !resuming
                    && recovering.is_none()
                    && !resumed_by_transit
                    && together.iter().all(|message| message.text_chat)
                    && self.text_turn_ack(&message),
                intention: None,
                include_guidance,
                include_whose,
            }),
        });
        // A goal lane sends no prompt and an opening of a call is answered by itself: neither
        // takes the user's messages while it runs.
        let streams_input = self.backend.steers() == Steers::Stdin && !bare && opening.is_none();
        if streams_input && self.backend.id() == "claude" {
            launch
                .args
                .push(clarp_kernel::steering::REPLAY_USER_MESSAGES.to_owned());
        }
        // The turn in which an agent about to move summarizes its conversation only reads:
        // as for a fork, the Host's own tools refuse it helpers, jobs and new agents, and
        // Claude Code refuses it file edits.
        if matches!(&message.origin, Origin::Trigger { name } if name == TRANSIT_SUMMARY) {
            if self.backend.id() == "claude" {
                launch
                    .args
                    .extend(["--settings".to_owned(), fork::edit_guard().to_string()]);
            }
            launch.env.push((fork::FORK_ENV.to_owned(), "1".to_owned()));
        }
        let stdin_file = self.profile.stdin_path_of(turn, attempt);
        write_whole(&stdin_file, &launch.stdin)?;
        let interpreter = self
            .backend
            .interpreter(turn.0, &attempt_of(turn_name(&message.id), attempt));
        // What the tool's conversation had taken before the turn is what it had taken before
        // the turn's first attempt.
        let base = match &before {
            Some(before) => before.base,
            None => self.total_before(turn)?,
        };
        let cost_before = match &before {
            Some(before) => before.cost_before,
            None => self.cost_before(turn)?,
        };
        // What the tool said of its account in an attempt before this one stands until it
        // says it anew.
        let limits = before.as_ref().and_then(|before| before.limits.clone());
        let (compacted, gauge) = before.as_ref().map_or_else(
            || (None, self.remembered.context_tokens),
            |before| (before.compacted, before.gauge),
        );
        let (last_row, model, tokens, total, context) = match before {
            Some(before) => (
                before.last_row,
                before.model,
                before.tokens,
                before.total,
                before.context,
            ),
            None => (message.id.clone(), None, None, None, None),
        };
        let in_call = opening.is_some() || message.in_call();
        let said = Unfollowed::from_log(unfollowed(self.recorder.log(), turn)?);
        self.live = Some(LiveTurn {
            steering: steering::State::for_prompt(
                self.backend.steers(),
                (self.backend.steers() == Steers::Stdin).then(|| {
                    clarp_kernel::takeover::attempt_prompt_uuid(
                        &self.profile.agent_id,
                        turn.0,
                        message.trace_id.as_deref(),
                        attempt,
                    )
                }),
            ),
            opening: opening.is_some(),
            launch_model: preferences.model.clone(),
            turn,
            last_row,
            said,
            speak,
            told_speech: speak,
            client_id,
            message_id: message.id,
            trace_id: reply_trace,
            origin: message.origin,
            sender_agent_id: message.sender.map(|sender| sender.agent_id),
            model,
            tokens,
            total,
            base,
            context,
            limits,
            compacted,
            gauge,
            backend: self.backend.id(),
            // A new attempt has not said how it went yet.
            concluded: false,
            // What the conversation has cost so far is said again by the next attempt, with
            // what this one cost in it.
            per_turn_cost: None,
            provider_usage: Vec::new(),
            cost: None,
            cost_before,
            interpreter,
            offset: 0,
            last_output_ms: None,
            drafts: Vec::new(),
            tools: Vec::new(),
            calls: Vec::new(),
            first_written: HashMap::new(),
            over: false,
            attempt,
            for_account: false,
            outside: None,
            stopped_by_shim: false,
            exit_signal: None,
            tool_count: 0,
            counted: HashSet::new(),
            came_done: 0,
            in_call,
            out_until_ms: None,
            answered: false,
            ended_at: None,
            primed_with,
        });
        // Never two sessions answer the user at once: a turn of the user's waits while the
        // agent's fork answers, and begins once the fork's turn is over, told what it said.
        // Never two processes work in one conversation: any turn waits while the process of
        // the turn before it, over for the user, is not gone yet.
        let defer = (attempt <= 1 && origin_is_user && self.fork_runs()) || self.lingers();
        if defer {
            self.defer_launch(turn, message_seq, attempt);
            return Ok(());
        }
        out.actions.push(Action::Launch(Box::new(ShimOrder {
            opening,
            turn,
            attempt,
            spool: self.profile.spool_path_of(turn, attempt),
            socket: self.profile.socket_path_of(turn, attempt),
            stdin_file,
            prompt_as_file: launch.prompt_as_file,
            streams_input,
            named_session,
            model: preferences.model,
            effort: preferences.effort,
            cwd: self.profile.cwd.clone(),
            before_stop: launch.before_stop,
            program: launch.program,
            args: launch.args,
            env: launch
                .env
                .into_iter()
                .chain(self.profile.tool_env.iter().cloned())
                .collect(),
        })));
        Ok(())
    }

    /// Takes up a turn that was live when the actor was last closed.
    pub(super) fn rejoin(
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
    pub(super) fn take_up_spool(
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
    pub(super) fn say_owed_compaction(&mut self) -> Result<(), ActorError> {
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
    pub(super) fn prompt_priming(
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
    pub(super) fn settle_prompt_priming(&mut self, live: &LiveTurn) {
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
    pub(super) fn forget_live(&mut self) {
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
