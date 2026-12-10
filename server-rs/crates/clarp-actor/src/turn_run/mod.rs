//! Turn launch, rejoin, spool attachment, and prompt priming.

use super::*;
mod rejoin;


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

}
