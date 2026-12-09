//! The answer to each ask of the mailbox.

use super::*;

impl Worker {
    pub(super) fn handle(&mut self, ask: Ask) -> Result<(), ActorError> {
        let ask = match ask {
            Ask::NativeGoal {
                action,
                objective,
                answer,
            } => {
                return self.request_native_goal(action, objective, answer);
            }
            Ask::NativeGoalReply { result, answer } => {
                return self.finish_native_reply(result, answer);
            }
            Ask::NativeGoalSeen(state) => return self.observe_native(state),
            Ask::NativeGoalReconciled(result) => return self.finish_native_reconcile(result),
            Ask::NativeGoalWatchLost => {
                self.lost_native_watch();
                return Ok(());
            }
            Ask::NativeGoalRetired { thread, released } => {
                return self.finish_native_retirement(&thread, released);
            }
            Ask::ClaudeLane(ask) => {
                self.claude_lane_ask(ask);
                return Ok(());
            }
            Ask::CodexLaneFull(order) => {
                self.codex_bypass = Some((order.turn, order.attempt));
                if self.terminals > 0 {
                    self.behind_terminal = Some(order);
                } else {
                    self.carry_out_now(Action::Launch(order));
                }
                return Ok(());
            }
            // A Claude lane runs on the login it started with: it leaves once idle, and the
            // next turn starts on the new login (review of #774). The actor is told as before.
            Ask::LoginChanged => {
                self.end_claude_lane();
                Ask::LoginChanged
            }
            Ask::MuseTake => {
                self.muse_take();
                return Ok(());
            }
            Ask::MuseTaken => {
                self.muse_taken();
                return Ok(());
            }
            Ask::MuseMissed(order) => {
                self.muse_missed(order);
                return Ok(());
            }
            Ask::OpenCodeOwnServer(order) => {
                self.opencode_own_server(order);
                return Ok(());
            }
            other => other,
        };
        let mut ask = ask;
        // What the owner's send does while the agent works is read against the turn as its
        // spool says it is now (feature `send_while_busy`). A take-over is said direct from
        // here on, so that what holds the turn for the tool's own takeover lets it go first.
        if let Ask::Send {
            message,
            admission,
            reservation: None,
            marks,
            while_busy,
            ..
        } = &mut ask
            && let Busy::Asked(asked) = *while_busy
        {
            loop {
                let (read, more) = self.spool_step()?;
                self.after(read);
                self.tell_shown();
                if !more {
                    break;
                }
            }
            let plan =
                self.plan_while_busy(asked, message, *admission, marks.coordination.is_some());
            if matches!(plan, Plan::Direct(_)) {
                *admission = Admission::Direct;
            }
            *while_busy = Busy::Planned(plan);
        }
        // A Stop of the fork's turn touches nothing of the agent's own: its goals, its
        // takeover, its pool.
        let fork_stop = matches!(
            &ask,
            Ask::Stop {
                fork_first: true,
                ..
            }
        ) && self.actor.as_ref().is_some_and(Actor::fork_runs);
        if matches!(&ask, Ask::Stop { .. })
            && !fork_stop
            && self
                .actor
                .as_ref()
                .is_some_and(|actor| actor.moved().is_none())
        {
            self.stop_native_goal()?;
        }
        if matches!(&ask, Ask::AccountStop) {
            self.hold_native_for_account()?;
        }
        if !fork_stop
            && matches!(
                &ask,
                Ask::Stop { .. }
                    | Ask::Hold { .. }
                    | Ask::SetMove { to: Some(_), .. }
                    | Ask::Withdraw { .. }
                    | Ask::Reword { .. }
                    | Ask::SendNow { .. }
                    | Ask::TakeOver { .. }
                    | Ask::Send {
                        admission: Admission::Direct,
                        ..
                    }
            )
            && let Some((from, socket)) = self
                .actor
                .as_ref()
                .and_then(Actor::selected_takeover_socket)
        {
            // Release is ordered against the consume in the shim. Once it replies, a
            // missing marker means the old tool was never committed for takeover. If
            // the commit won, finish its journal batch before applying this command.
            let replied = crate::launcher::takeover_request(&socket, clarp_shim::Request::Release)
                .and_then(|reply| reply.let_go)
                .is_some();
            let now = self.now_ms();
            if let Some(actor) = self.actor.as_mut() {
                let out = actor.spool_changed(now)?;
                if replied && !actor.selected_takeover_has_marker()? {
                    actor.clear_takeover(from, now)?;
                }
                let defer = actor.selected_takeover().is_some();
                self.after(out);
                if defer {
                    self.takeover_wait.push_back(ask);
                    return Ok(());
                }
            }
        }
        let mut ask = match ask {
            Ask::OpenTerminal { answer } => {
                if let Some(actor) = self.actor.as_ref()
                    && let Err(why) = actor.require_here()
                {
                    let _ = answer.send(Err(unavailable(&why)));
                    return Ok(());
                }
                // The terminal takes up the tool's own conversation: while a turn's tool may
                // write it, the terminal is refused rather than opened as a second writer
                // (issue #770). Asked here, in the agent's thread, so no turn starts between
                // the look and the terminal counted as open.
                if self.turn_runs() {
                    let _ = answer.send(Err(Unavailable::turn_runs()));
                    return Ok(());
                }
                let result = self.terminal(true);
                let _ = answer.send(
                    result
                        .as_ref()
                        .map(|_| TerminalLease(self.tx.clone()))
                        .map_err(unavailable),
                );
                return result;
            }
            Ask::Artifact { want, answer } => return self.handle_artifact(&want, answer),
            Ask::ChangeTool { change, answer } => return self.handle_change_tool(&change, answer),
            Ask::RotateSession {
                conversation_id,
                seed,
                answer,
            } => return self.handle_rotate_session(conversation_id, seed, answer),
            Ask::TransitHold { held, answer } => {
                let held = held || self.setup.record.backend == clarp_backend::LEGACY_AGY;
                let now = self.now_ms();
                let Some(actor) = self.actor.as_mut() else {
                    let _ = answer.send(Err(Unavailable::new("the agent is not open".to_string())));
                    return Ok(());
                };
                if let Err(why) = actor.require_here() {
                    let _ = answer.send(Err(unavailable(&why)));
                    return Ok(());
                }
                match actor.hold_for_transit(held, now) {
                    Ok(out) => {
                        let offer = held.then(|| actor.transit_checkpoint_offer()).flatten();
                        self.after(out);
                        if let Some(offer) = offer {
                            self.request_transit_checkpoint(offer);
                        }
                        let _ = answer.send(Ok(()));
                        return Ok(());
                    }
                    Err(error) => {
                        let _ = answer.send(Err(unavailable(&error)));
                        return Err(error);
                    }
                }
            }
            Ask::TakePlans {
                source,
                plans,
                answer,
            } => return self.handle_plans(&source, &plans, answer),
            Ask::TakeLibrary { artifacts, answer } => {
                return self.handle_library(&artifacts, answer);
            }
            Ask::Goal {
                ask,
                caller,
                answer,
            } => return self.handle_goal(&ask, caller, answer),
            Ask::Amended { record, taken } => {
                self.amended(*record);
                // What it last finished is told by the name it now has.
                if self.finished.is_some() && self.actor.is_some() {
                    self.finished = self.last_finished();
                    self.publish_view();
                }
                let _ = taken.send(());
                return Ok(());
            }
            Ask::VisitProvider(native) => {
                self.visit_idle_provider(native);
                return Ok(());
            }
            Ask::Terminal { open } => {
                self.terminal(open)?;
                return Ok(());
            }
            Ask::ClaimLine { answer } => {
                return self.handle_speech(
                    |actor, now| {
                        Ok(actor.claim_line(now)?.map(|line| {
                            let owner_reply = actor.line_answers_owner(&line);
                            ClaimedLine { line, owner_reply }
                        }))
                    },
                    answer,
                );
            }
            Ask::LineBegun {
                id,
                clip,
                asked,
                event_id,
                answer,
            } => {
                let begun = |actor: &mut Actor, now| {
                    let asked = (asked.0.as_str(), asked.1.as_str());
                    let begun =
                        actor.line_begun(&id, (clip.0, clip.1.as_str()), asked, event_id, now);
                    begun.map(|line| line.is_some())
                };
                return self.handle_speech(begun, answer);
            }
            Ask::LineEnded {
                id,
                clip,
                outcome,
                answer,
            } => {
                let ended = |actor: &mut Actor, now| {
                    let outcome = match &outcome {
                        Ok(spoke) => Ok(Said {
                            bytes: spoke.bytes,
                            provider: &spoke.provider,
                            voice: &spoke.voice,
                        }),
                        Err(why) => Err(why.as_str()),
                    };
                    let ended = actor.line_ended(&id, clip, outcome, now);
                    ended.map(|line| line.is_some())
                };
                return self.handle_speech(ended, answer);
            }
            Ask::LineAnnounced {
                clip,
                event_id,
                across,
                answer,
            } => {
                let announced =
                    |actor: &mut Actor, now| actor.line_announced(clip, (event_id, across), now);
                return self.handle_speech(announced, answer);
            }
            Ask::MirrorPlayback(book) => {
                self.playback_to_mirror = Some(book);
                return Ok(());
            }
            other => other,
        };
        let now = self.now_ms();
        // How the journal names this thread when a part of this request holds it long.
        let thread = self.thread_name();
        // A tool whose running turn takes another message on its input (Claude Code, agy-acp)
        // is offered the user's. A Codex, Muse or OpenCode turn takes steered words only on its
        // lane, and only while the owner's setting runs chat turns there: with it off, a goal
        // turn is not steered, as before (review of 23 Nov 2026). The actor reads from the
        // turn's spool whether it can, and decides by the message's text.
        let transit_holds_queue = self.actor.as_ref().is_some_and(Actor::transit_holds_queue);
        let mut can_offer_steering = match self.setup.backend.steers() {
            clarp_backend::Steers::Stdin => true,
            clarp_backend::Steers::Words => self.chat_lane(),
            clarp_backend::Steers::No => false,
        } && match &ask {
            Ask::Send {
                message,
                admission,
                reservation: None,
                marks,
                ..
            } => {
                let direct_user = *admission == Admission::Queue
                    && message.origin.is_user_send()
                    && marks.coordination.is_none();
                let desk_relay = *admission == Admission::Later
                    && marks.user_word
                    && marks.coordination.is_some();
                !transit_holds_queue && (direct_user || desk_relay)
            }
            // The owner asks for a waiting message of theirs to be read in (issue 867).
            Ask::Steer { .. } => true,
            _ => false,
        } && !matches!(
            &ask,
            Ask::Send {
                while_busy: Busy::Planned(Plan::Wait(_)),
                ..
            }
        );
        if can_offer_steering {
            // Read any input fence that reached the spool before this send, even if its
            // wakeup is still behind the send in the mailbox: to its end, each window shown
            // as soon as it is on disk (issue 831).
            let _held = crate::held::Held::new(&thread, "a send's reading of the spool first");
            loop {
                let (read, more) = self.spool_step()?;
                self.after(read);
                self.tell_shown();
                if !more {
                    break;
                }
            }
        }
        // The owner's message never waits behind a turn that is not a person's (issue 839):
        // another agent's, a trigger's, a goal's wake. Where that turn takes it on its input
        // now, it is steered in and nothing is cut: from its reading on, the turn is his and
        // its words are shown in his chat (rule FU). Where it cannot be steered and no
        // conversation fork answers it beside that turn, it is said direct: the turn makes way
        // at once and the owner's starts, and the agent is left a note behind it to take the
        // cut work up again.
        let mut made_way = None;
        if let Ask::Send {
            message,
            admission,
            reservation: None,
            marks,
            while_busy,
            ..
        } = &mut ask
            && *admission == Admission::Queue
            && marks.coordination.is_none()
            && !transit_holds_queue
            // The owner asked for it to wait for the running turn (feature `send_while_busy`).
            && !matches!(while_busy, Busy::Planned(Plan::Wait(_) | Plan::Steer))
            && let Some(actor) = self.actor.as_ref()
            && let Some(goes) = actor.owner_goes_first(&message.origin)?
            && !(can_offer_steering && actor.can_steer(message))
            && !(Actor::fork_answers(message)
                && actor.fork_beside()?.is_some()
                && crate::conversation_forks::may_fork(
                    &self.setup.record.backend,
                    chat_view(&self.setup),
                    &self.setup.record.agent_id,
                    &self.setup.record.session,
                ))
        {
            *admission = Admission::Direct;
            made_way = goes.note.map(|note| (note, goes.coordination));
            can_offer_steering = false;
        } else if let Ask::Send {
            message,
            reservation: None,
            while_busy: Busy::Planned(Plan::Direct(_)),
            ..
        } = &ask
            && let Some(actor) = self.actor.as_ref()
            && let Some(goes) = actor.owner_goes_first(&message.origin)?
        {
            // The owner's take-over of a turn that was not a person's leaves the agent the
            // same note to take its work up again, as `POST /turn-queue/<id>/take-over` does.
            made_way = goes.note.map(|note| (note, goes.coordination));
        }
        let Some(actor) = self.actor.as_mut() else {
            return Ok(());
        };
        // A message may start a turn, and a turn's tool is told what holds when it starts:
        // the owner's settings and file are read now.
        if matches!(ask, Ask::Send { .. }) {
            let told = self.setup.telling.of(&self.setup.record);
            // The Codex lane is started with what the profile says of the agent, and is
            // started again when that changes: the same as the turn's tool is told.
            self.setup.profile.told = Some(told.clone());
            actor.retell(Some(told));
            // Whether its turns that answer another agent are shown as such: the key may have
            // been read since the agent was opened.
            actor.hide_coordination(clarp_kernel::coordination::can_leave_note(
                &self.setup.record.agent_id,
                Some(&self.setup.record.backend),
                self.setup.turns.has_key(),
            ));
        }
        let (out, owed) = match ask {
            Ask::NativeGoal { .. }
            | Ask::NativeGoalReply { .. }
            | Ask::NativeGoalSeen(_)
            | Ask::NativeGoalWatchLost
            | Ask::NativeGoalReconciled(_)
            | Ask::NativeGoalRetired { .. }
            | Ask::ClaudeLane(_)
            | Ask::CodexLaneFull(_)
            | Ask::MuseMissed(_)
            | Ask::MuseTake
            | Ask::MuseTaken
            | Ask::OpenCodeOwnServer(_) => unreachable!("lane asks handled above"),
            Ask::SetMove { to, answer } => {
                let held = self
                    .held
                    .as_ref()
                    .or(self.behind_terminal.as_ref())
                    .map(|order| order.turn);
                let was_moved = actor.moved().is_some();
                let (receipt, out) = match actor.set_move(to, held, now) {
                    Ok(done) => done,
                    Err(error) => {
                        let refusal = unavailable(&error);
                        let expected = refusal.1.is_some();
                        let _ = answer.send(Err(refusal));
                        return if expected { Ok(()) } else { Err(error) };
                    }
                };
                if receipt.changed && !was_moved {
                    self.behind_terminal = None;
                }
                self.after(out);
                if receipt.changed {
                    // The conversation goes to another Host: a lane kept for it here leaves.
                    if receipt.moved.is_some() {
                        self.end_claude_lane();
                        self.end_muse_lane();
                    }
                    self.setup
                        .hub
                        .publish(wire::roster("agent-moved", &self.setup.record.session), now);
                    if receipt.moved.is_none() {
                        self.settle_requests()?;
                    }
                }
                let _ = answer.send(Ok(receipt));
                return Ok(());
            }
            Ask::LaunchPermit {
                turn,
                attempt,
                answer,
            } => {
                if !actor.launch_pending(turn, attempt) {
                    let _ = answer.send(false);
                } else if actor.moved().is_some() {
                    let held = actor.refuse_moved_launch(turn, now)?;
                    self.after(held);
                    // A lane this turn started, or had take its session, before it asked (issue
                    // 833) leaves too: the move's own end may have run before that start.
                    self.end_claude_lane();
                    self.end_muse_lane();
                    let _ = answer.send(false);
                } else if actor.is_leader_tick()
                    && !self
                        .setup
                        .teams
                        .as_ref()
                        .is_some_and(|teams| teams.nudge_allowed(&self.setup.record.agent_id))
                {
                    let refused = actor.refuse_leader_launch(turn, now)?;
                    self.after(refused);
                    let _ = answer.send(false);
                } else {
                    let _ = answer.send(true);
                }
                return Ok(());
            }
            Ask::Send {
                message,
                admission,
                reservation,
                mut marks,
                while_busy,
                answer,
            } => {
                if let Err(why) = actor.require_here() {
                    let _ = answer.send(Err(unavailable(&why)));
                    return Ok(());
                }
                if message.origin.name() == clarp_kernel::teams::runtime::LEADER_TICK
                    && !self
                        .setup
                        .teams
                        .as_ref()
                        .is_some_and(|teams| teams.nudge_allowed(&self.setup.record.agent_id))
                {
                    let why = clarp_kernel::teams::runtime::NUDGE_DISABLED;
                    let _ = answer.send(Err(Unavailable::new(why.into())));
                    return Ok(());
                }
                let waits = matches!(while_busy, Busy::Planned(Plan::Wait(_)));
                marks.wait_for_turn = waits;
                let live = actor.live_turn();
                let held = crate::held::Held::new(&thread, "a send's commit");
                let mut sent = actor
                    .send_marked(&message, admission, reservation, &marks, now)
                    .map(|sent| match sent {
                        Ok((sent, out)) => (Ok(sent), out),
                        Err(taken) => (Err(taken), Outputs::default()),
                    });
                drop(held);
                if !matches!(&sent, Ok((Ok(sent), _)) if !sent.duplicate && sent.turn.is_some()) {
                    made_way = None;
                }
                if let Ok((Ok(sent), out)) = &mut sent
                    && !sent.duplicate
                    && let Some(turn) = sent.turn
                {
                    if let Some(c) = &self.setup.hub.capture {
                        c.turn(now, "accepted", &self.setup.record.agent_id, turn.0);
                    }
                    // In Conversation view, a message of the user's to an agent whose own turn
                    // works for other agents is answered at once by its fork (issue 718).
                    let direct_user = admission == Admission::Queue
                        && message.origin.is_user_send()
                        && marks.coordination.is_none();
                    // One the owner asked to wait for the running turn waits for it.
                    let forked = if sent.queued
                        && !transit_holds_queue
                        && direct_user
                        && !waits
                        && crate::conversation_forks::may_fork(
                            &self.setup.record.backend,
                            chat_view(&self.setup),
                            &self.setup.record.agent_id,
                            &self.setup.record.session,
                        ) {
                        let (taken, fork) = actor.fork_take(turn, now)?;
                        if taken {
                            out.actions.extend(fork.actions);
                            out.changed.status |= fork.changed.status;
                            out.changed.queue |= fork.changed.queue;
                        }
                        taken
                    } else {
                        false
                    };
                    let steer = if forked {
                        None
                    } else if sent.queued
                        && can_offer_steering
                        && let Some(uuid) = message
                            .trace_id
                            .as_deref()
                            .and_then(clarp_kernel::takeover::prompt_uuid)
                    {
                        // The user's older messages that wait go in first (issue 839).
                        out.actions.extend(actor.steer_older(turn, now)?);
                        actor.steer_active(turn, uuid, &message.text, now)?
                    } else {
                        None
                    };
                    // What the owner's send did while the agent worked (feature
                    // `send_while_busy`). One the turn could not take yet waits, and is read in
                    // once the turn can take it.
                    sent.while_busy = match while_busy {
                        Busy::Planned(Plan::Steer) if sent.queued || forked => {
                            if steer.is_none()
                                && !forked
                                && let Some(live) = live
                            {
                                self.steer_pending.push((live, turn));
                            }
                            Some(BusyDone::as_asked(WhileBusy::Steer))
                        }
                        Busy::Planned(Plan::Wait(done)) if sent.queued => Some(done),
                        Busy::Planned(Plan::Direct(done)) => Some(done),
                        _ => None,
                    };
                    if let Some(action) = steer {
                        out.actions.push(action);
                    } else if forked {
                    } else if sent.queued
                        && !waits
                        && matches!(self.setup.record.backend.as_str(), "claude" | "agy")
                        && let Ok(Some(offer)) = actor.request_takeover_hold(turn, now)
                        && let Some(program) = clarp_backend::program(&self.setup.record.backend)
                    {
                        let tx = self.tx.clone();
                        let backend = self.setup.record.backend.clone();
                        let versions = self.setup.versions.clone();
                        self.setup.runtime.spawn(async move {
                            if !crate::takeover::can_use(&backend, program.into(), &versions).await
                            {
                                return;
                            }
                            let socket = offer.socket.clone();
                            let request = clarp_shim::Request::Hold {
                                ms: clarp_shim::HOLD_MOST_MS,
                            };
                            let held = tokio::task::spawn_blocking(move || {
                                crate::launcher::takeover_request(&socket, request)
                                    .and_then(|reply| reply.held)
                            })
                            .await;
                            if let Ok(Some(held)) = held {
                                let _ = tx.send(Ask::TakeoverHeld { offer, held });
                            }
                        });
                    }
                }
                answered(sent, answer)?
            }
            Ask::LeaveNote {
                turn,
                id,
                text,
                answer,
            } => {
                let left = actor.leave_note(turn, &id, &text, now);
                let left = left.map(|(noted, out)| {
                    // Only a note written now tells the user: one asked again was told.
                    let told = match &noted {
                        clarp_actor::Noted::Written { id, .. } => {
                            Some(wire::note_notification(&self.setup.record, id, &text, now))
                        }
                        _ => None,
                    };
                    ((noted, told), out)
                });
                if let Ok(((_, Some(Ok(told))), _)) = &left {
                    let record = &self.setup.record;
                    let mut told = told.clone();
                    // The owner's choice of updates, for the push and for a desk's popup.
                    let directory = self.setup.hub.queue_directory();
                    let event = clarp_kernel::notify_events::Event::Update;
                    let alert =
                        crate::notify_settings::alerts_in(directory.as_deref(), event, record);
                    told["event"] = json!(event.id());
                    told["alert"] = json!(alert);
                    told["message_id"] = told["source_message_id"].clone();
                    let order = crate::pusher::Order::observe(self.setup.clock.as_ref());
                    order.event(&mut told);
                    let (body_loc, extra) = crate::pusher::preview_keys(record, &told);
                    // A phone that is not listening is pushed to, when the rule says so.
                    if told["push"] == true && alert {
                        self.setup.pusher.turn_done(TurnDone {
                            order,
                            badge: true,
                            unread: true,
                            session: record.session.clone(),
                            persona: record.persona.clone(),
                            notification_id: told["notification_id"]
                                .as_str()
                                .unwrap_or("")
                                .to_string(),
                            preview: crate::pusher::preview_of(
                                record,
                                told["preview"].as_str().unwrap_or(""),
                            ),
                            needs_response: actor.artifacts().has_pending_decision(now),
                            event,
                            agent_id: record.agent_id.clone(),
                            message_id: told["message_id"].as_str().unwrap_or("").to_string(),
                            category: crate::pusher::REPLY_CATEGORY.to_string(),
                            body_loc,
                            extra,
                            ..TurnDone::default()
                        });
                    }
                    self.setup.hub.publish(told, now);
                }
                answered(left, answer)?
            }
            // While the agent's conversation fork runs a turn, a Stop is the fork's: the user
            // stops what they talk to, never the agent's own turn by mistake. That one takes a
            // Stop that names it (`target: main`). One step, so the fork cannot end in between.
            Ask::Stop {
                fork_first: true,
                answer,
                ..
            } if actor.fork_runs() => {
                let (_, out) = actor.fork_halt();
                let queue = actor.queue_state();
                let stopped = Stopped {
                    told: 1,
                    goals_paused: 0,
                    paused: queue.paused,
                    waiting: queue.listed,
                };
                answered(Ok((stopped, out)), answer)?
            }
            Ask::Stop {
                by,
                start_waiting,
                answer,
                ..
            } => {
                // The turn is no longer the agent's to finish: the pool of its tool's
                // accounts does not wait for it, and does not take it up.
                if let (Some(pool), Some(_)) = (self.setup.pool(), self.pooled) {
                    pool.disowned(&self.setup.record.agent_id);
                }
                // A Stop holds the agent's goals too: each one that is being worked is paused
                // until someone resumes it, so that none wakes the agent the user just stopped.
                let reason = clarp_kernel::control::paused_by(&by);
                let stopped = if start_waiting {
                    actor.stop_and_start_waiting(by, now)
                } else {
                    actor.stop_as(by, now)
                };
                let stopped = stopped.and_then(|(told, mut out)| {
                    let paused = with_goals(actor, now, |book, world| book.stopped(&reason, world));
                    for change in &paused {
                        let kept = keep_goal(
                            actor,
                            &self.setup.record,
                            change,
                            None,
                            clarp_kernel::goals::ledger::Author::User,
                            now,
                        )?;
                        out.changed.goals |= kept.changed.goals;
                        out.changed.artifacts |= kept.changed.artifacts;
                    }
                    Ok(((told, paused.len()), out))
                });
                let queue = actor.queue_state();
                let stopped = stopped.map(|((told, goals_paused), out)| {
                    let stopped = Stopped {
                        told,
                        goals_paused,
                        paused: queue.paused,
                        waiting: queue.listed,
                    };
                    (stopped, out)
                });
                answered(stopped, answer)?
            }
            Ask::Repair { by, answer } => {
                answered(actor.repair(by, now).map(|out| ((), out)), answer)?
            }
            // The mailbox alone: the agent's goals stay as they are, and wait with it.
            Ask::Hold { by, answer } => {
                if let Err(why) = actor.require_here() {
                    let _ = answer.send(Err(unavailable(&why)));
                    return Ok(());
                }
                answered(actor.stop_as(by, now).map(|(_, out)| ((), out)), answer)?
            }
            Ask::Resume { by, answer } => {
                if let Err(why) = actor.require_here() {
                    let _ = answer.send(Err(unavailable(&why)));
                    return Ok(());
                }
                let resumed = actor.resume(&by, now);
                self.let_go_by_hand = true;
                let queue = actor.queue_state();
                answered(resumed.map(|(held, out)| ((held, queue), out)), answer)?
            }
            Ask::StartAgain { answer } => {
                if let Err(why) = actor.require_here() {
                    let _ = answer.send(Err(unavailable(&why)));
                    return Ok(());
                }
                answered(actor.start_again(now), answer)?
            }
            Ask::Queue { answer } => {
                let waiting = actor.queue().map(|waiting| (waiting, actor.queue_state()));
                return read(waiting, answer);
            }
            Ask::Experience { since, now, answer } => {
                let facts = actor.queue().and_then(|queue| {
                    let status = actor.status();
                    let parked = status.live.and_then(|live| {
                        live.parked
                            .filter(|turn| {
                                clarp_kernel::experience::is_user_wait(
                                    &turn.origin,
                                    &live.client_id,
                                    actor.live_sender_agent_id(turn.id).is_some(),
                                )
                            })
                            .map(|turn| turn.accepted_at_ms)
                    });
                    Ok(crate::experience_watch::AgentFacts {
                        queue,
                        parked,
                        paused: status.paused,
                        window: actor.experience_window(since, now)?,
                    })
                });
                return read(facts, answer);
            }
            Ask::OpeningRow { id, answer } => return read(actor.opening_row(&id), answer),
            Ask::Fate { message_id, answer } => return read(actor.fate_of(&message_id), answer),
            Ask::UnrunRequest {
                message_id,
                requester,
                answer,
            } => {
                return read(actor.unrun_request(&message_id, &requester), answer);
            }
            Ask::Standing { turn, answer } => return read(actor.standing_of(turn), answer),
            Ask::RunningTrace { turn, answer } => return read(actor.running_trace(turn), answer),
            Ask::Shown { answer } => return read(Ok(actor.shown_whole(now)), answer),
            Ask::SaidSoFar { most, answer } => return read(actor.said_so_far(most), answer),
            Ask::Import {
                from,
                backend_session,
                rows,
                answer,
            } => answered(actor.import(&from, backend_session, rows, now), answer)?,
            Ask::TakeUp {
                helpers,
                session,
                rows,
                answer,
            } => {
                let result = actor.take_up(&session, rows, now);
                if matches!(&result, Ok((Ok(_), _)))
                    && let Some(source) = helpers
                {
                    self.helper_source = Some(source);
                    self.helper_owner = Some((self.setup.record.cwd.clone(), session));
                    self.helper_generation += 1;
                }
                answered(result, answer)?
            }
            Ask::RefreshTelling => {
                let told = self.setup.telling.of(&self.setup.record);
                self.setup.profile.told = Some(told.clone());
                actor.retell(Some(told));
                return Ok(());
            }
            Ask::ExpireProviderLinks(native) => {
                if actor.expire_provider_links(&native, now)? {
                    self.publish_view();
                }
                return Ok(());
            }
            Ask::HistoricalRead {
                source,
                visit,
                generation,
            } => {
                if generation != self.helper_generation {
                    return Ok(());
                }
                self.historical_reading = false;
                if let Some(visit) = visit {
                    if source.has_uncommitted_bytes(&visit.cursor) {
                        self.historical_sources.insert(visit.native.clone(), source);
                    }
                    let revisions = &self.setup.revisions;
                    let out = actor.apply_provider_visit(visit, now, || revisions.next(now))?;
                    self.after(out);
                }
                return Ok(());
            }
            Ask::HelperRead {
                source,
                provider,
                more_helpers,
                cwd,
                session,
                generation,
                changed,
            } => {
                if self.helper_generation == generation {
                    if self.setup.record.cwd == cwd
                        && actor
                            .helper_context()
                            .1
                            .unwrap_or(&self.setup.profile.conversation_id)
                            == session.as_str()
                    {
                        {
                            if provider.is_none() {
                                self.provider_retry_at =
                                    Some(Instant::now() + Duration::from_secs(1));
                            }
                            if more_helpers {
                                self.helper_clock.finish_later();
                            }
                            let mut jobs_changed = false;
                            if let Some(visit) = provider {
                                let more = !visit.eof;
                                let revisions = &self.setup.revisions;
                                let applied = actor
                                    .apply_provider_visit(visit, now, || revisions.next(now))?;
                                jobs_changed = applied.changed.jobs;
                                if more && actor.helper_context().0 {
                                    self.provider_requested = true;
                                }
                            }
                            actor.track_helpers(&mut self.helper_rows)?;
                            let mut out = actor.refresh_helpers(
                                &mut self.helper_rows,
                                changed,
                                now,
                                |cell, imported, turn| source.apply(cell, imported, turn),
                            )?;
                            if out.changed.conversation {
                                self.helper_change_session = Some(session);
                            }
                            out.changed.jobs |= jobs_changed;
                            if out.changed.conversation || out.changed.jobs {
                                self.after(out);
                            }
                        }
                        self.helper_source = Some(source);
                    } else {
                        self.helper_source = Some(Default::default());
                        self.helper_owner = None;
                    }
                }
                return Ok(());
            }
            Ask::Withdraw { turn, by, answer } => {
                let item = actor.queue_item(turn)?;
                let withdrawn = actor.withdraw(turn, &by, now);
                if matches!(withdrawn, Ok((true, _))) {
                    self.queue_edit = item.map(QueueEdit::Deleted);
                }
                let queue = actor.queue_state();
                answered(withdrawn.map(|(was, out)| ((was, queue), out)), answer)?
            }
            Ask::SendNow {
                turn,
                by,
                speak,
                answer,
            } => {
                if let Err(why) = actor.require_here() {
                    let _ = answer.send(Err(unavailable(&why)));
                    return Ok(());
                }
                let sent = actor.send_now(turn, &by, speak, now);
                if matches!(&sent, Ok((ByHand::AtWork, out)) if out.changed.queue) {
                    self.queue_edit = Some(QueueEdit::Changed);
                }
                answered(sent, answer)?
            }
            Ask::Steer { turn, answer } => {
                if let Err(why) = actor.require_here() {
                    let _ = answer.send(Err(unavailable(&why)));
                    return Ok(());
                }
                let steered = actor.steer_waiting(turn, can_offer_steering, now);
                answered(steered, answer)?
            }
            Ask::TakeOver { turn, by, answer } => {
                if let Err(why) = actor.require_here() {
                    let _ = answer.send(Err(unavailable(&why)));
                    return Ok(());
                }
                let taken = actor.take_over(turn, &by, now).map(|(taken, goes, out)| {
                    // A turn that was not a person's leaves the agent a note to take its work
                    // up again, as when the owner's message is said direct.
                    made_way =
                        goes.and_then(|goes| goes.note.map(|note| (note, goes.coordination)));
                    (taken, out)
                });
                answered(taken, answer)?
            }
            Ask::Reword {
                turn,
                text,
                speak,
                answer,
            } => {
                let item = actor.queue_item(turn)?;
                let reworded = actor.reword(turn, &text, speak, now);
                if matches!(reworded, Ok((Reworded::Done, _))) {
                    self.queue_edit = item.map(|item| QueueEdit::Edited { item, text });
                }
                answered(reworded, answer)?
            }
            Ask::Note { id, text, answer } => answered(actor.note(&id, &text, now), answer)?,
            Ask::Tail {
                limit,
                which,
                answer,
            } => {
                // A chat once read as a helper's stays one ([`Actor::chat_of`]).
                let which = actor.chat_of(which, now);
                return read(actor.tail_of(limit, which), answer);
            }
            Ask::After {
                revision,
                limit,
                which,
                answer,
            } => {
                let which = actor.chat_of(which, now);
                return read(actor.after_of(revision, limit, which), answer);
            }
            Ask::Before {
                id,
                limit,
                which,
                answer,
            } => {
                let which = actor.chat_of(which, now);
                return read(actor.before_of(&id, limit, which), answer);
            }
            Ask::Label { text, answer } => {
                answered(actor.label(&text, now).map(|out| ((), out)), answer)?
            }
            Ask::RetireLabel { set_at_ms, answer } => {
                answered(actor.retire_label(set_at_ms, now), answer)?
            }
            Ask::Job {
                mut command,
                origin,
                answer,
            } => {
                if let (JobCommand::Register { metadata, .. }, Some(origin)) =
                    (&mut command, origin)
                {
                    let bound = actor.helper_context().1.filter(|native| {
                        actor
                            .provider_session(native)
                            .is_some_and(|s| s.ended_at.is_none() || s.newest_owner().is_some())
                    });
                    *metadata = origin
                        .metadata(
                            &self.setup.record.agent_id,
                            &self.setup.record.backend,
                            bound,
                        )
                        .unwrap_or(Value::Null);
                }
                answered(
                    actor.job(command, now, || self.setup.revisions.next(now)),
                    answer,
                )?
            }
            Ask::Publish { assets, answer } => {
                let kept = Kept {
                    media: &assets,
                    ..Kept::default()
                };
                answered(actor.keep(&kept, now).map(|out| ((), out)), answer)?
            }
            Ask::JobRecord { id, answer } => {
                return read(Ok(actor.jobs().get(&id).cloned()), answer);
            }
            Ask::JobTimeline { id, limit, answer } => {
                return read(actor.job_timeline(&id, limit), answer);
            }
            Ask::Delegation { command, answer } => {
                let result = (|| -> Result<DelegationState, ActorError> {
                    let mut version = None;
                    let mut activity = None;
                    let mut baseline = 0;
                    let mut applied = None;
                    let (prior, accepted) = match command {
                        #[cfg(test)]
                        DelegationCommand::Receipt { id, caller } => {
                            let written = actor.as_delegate(&id, Some(&caller), |a| {
                                a.keep(
                                    &Kept {
                                        applied_cursor: Some((&id, 0)),
                                        ..Kept::default()
                                    },
                                    now,
                                )
                            })?;
                            (None, written.is_some())
                        }
                        DelegationCommand::ListenerRead(id, caller, initial, known) => {
                            let accepted = actor.admits_delegate(&id, Some(&caller));
                            if accepted {
                                let progress = actor.applied_bookkeeping(&id, initial)?;
                                version = Some(actor.activity_version(&progress)?);
                                if version != known {
                                    activity = Some(actor.listener_activity(
                                        &id,
                                        &caller,
                                        &progress,
                                        crate::wire::row,
                                    )?);
                                }
                                applied = Some(progress);
                            }
                            (None, accepted)
                        }
                        DelegationCommand::ListenerWrite(id, caller, initial, update) => {
                            let accepted = actor.admits_delegate(&id, Some(&caller));
                            if accepted {
                                actor.keep_listener(&id, initial, update, now)?;
                            }
                            (None, accepted)
                        }
                        DelegationCommand::Applied(id, initial) => {
                            applied = Some(actor.applied_bookkeeping(&id, initial)?);
                            (None, true)
                        }
                        DelegationCommand::Baseline(offset) => {
                            baseline = actor.delegation_baseline(offset)?;
                            (None, true)
                        }
                        DelegationCommand::Inspect(id) => (
                            match id {
                                Some(id) => actor.recorded_delegation(&id)?,
                                None => None,
                            },
                            true,
                        ),
                        DelegationCommand::Change(t) => {
                            let id = match &t {
                                clarp_actor::delegation::Transition::Start { binding }
                                | clarp_actor::delegation::Transition::Stop { binding, .. } => {
                                    binding.delegation_id.clone()
                                }
                            };
                            let accepted = actor.change_delegation(t, now)?;
                            (actor.recorded_delegation(&id)?, accepted)
                        }
                    };
                    Ok(DelegationState {
                        version,
                        activity,
                        applied,
                        baseline,
                        active: actor.active_delegation().cloned(),
                        prior,
                        accepted,
                    })
                })();
                match result {
                    Ok(state) => {
                        let _ = answer.send(Ok(state));
                        return Ok(());
                    }
                    Err(error) => {
                        let _ = answer.send(Err(unavailable(&error)));
                        return Err(error);
                    }
                }
            }
            Ask::Bookkeeping { cmd, answer } => {
                answered(crate::bookkeeping::execute(actor, cmd, now), answer)?
            }
            Ask::KeeperEvents {
                plan,
                after,
                answer,
            } => {
                let page = actor.next_goal_event_id().and_then(|next| {
                    let after = after.clamp(0, next - 1);
                    actor
                        .goal_events(&plan, after, 500)
                        .map(|(events, more)| (after, events, more))
                });
                return read(page, answer);
            }
            Ask::GoalEvents {
                plan,
                after,
                limit,
                answer,
            } => return read(actor.goal_events(&plan, after, limit), answer),
            Ask::GoalList { now_ms, answer } => {
                return read(Ok(actor.goals().list(now_ms)), answer);
            }
            Ask::GoalShowForClient { now_ms, answer } => {
                return read(Ok(actor.goals().show_for_client(now_ms)), answer);
            }
            Ask::GoalGet {
                plan_id,
                now_ms,
                answer,
            } => {
                return read(Ok(actor.goals().get(&plan_id, now_ms)), answer);
            }
            Ask::GoalReadDocument {
                plan_id,
                name,
                revision,
                answer,
            } => {
                return read(
                    Ok(actor
                        .goals()
                        .read(&plan_id, &name, revision)
                        .map_err(|why| why.to_string())),
                    answer,
                );
            }
            Ask::Row { id, answer } => return read(actor.row(&id), answer),
            Ask::Delivery {
                mut turns,
                query,
                scope,
                answer,
            } => {
                let top = actor.delivery(&mut turns, &query, &scope);
                return read(Ok((turns, top)), answer);
            }
            Ask::RevisionAt { ts_ms, answer } => return read(actor.revision_at(ts_ms), answer),
            // Answered above, where what they change is published first.
            Ask::Artifact { .. }
            | Ask::ChangeTool { .. }
            | Ask::RotateSession { .. }
            | Ask::TransitHold { .. }
            | Ask::Goal { .. }
            | Ask::Amended { .. }
            | Ask::OpenTerminal { .. }
            | Ask::Terminal { .. }
            | Ask::VisitProvider(_)
            | Ask::TakeLibrary { .. }
            | Ask::TakePlans { .. }
            | Ask::ClaimLine { .. }
            | Ask::LineBegun { .. }
            | Ask::LineEnded { .. }
            | Ask::LineAnnounced { .. }
            | Ask::MirrorPlayback(_) => return Ok(()),
            Ask::TransitCheckpointHeld { offer, held } => {
                let whole = held.left_ms > 0
                    && held.partial_out == 0
                    && held.partial_err == 0
                    && held.partial_reports == 0;
                let acceptable = if whole
                    && let Some(native) = crate::takeover::native_transit_progress(
                        &crate::config::home(),
                        &self.setup.record.cwd,
                        &offer,
                    ) {
                    actor.expect_transit_checkpoint(&offer, held.spool, &native, now)?
                } else {
                    false
                };
                if !acceptable {
                    crate::launcher::takeover_request(&offer.socket, clarp_shim::Request::Release);
                    return Ok(());
                }
                let receipt = crate::launcher::takeover_request(
                    &offer.socket,
                    clarp_shim::Request::CheckpointForTransit { fence: held.spool },
                );
                if receipt.and_then(|reply| reply.killed) != Some(true) {
                    crate::launcher::takeover_request(&offer.socket, clarp_shim::Request::Release);
                }
                // The socket result alone never starts another writer. Process the physical
                // exit and its durable checkpoint through the source spool.
                let _ = self.tx.send(Ask::SpoolChanged);
                return Ok(());
            }
            Ask::TakeoverHeld { offer, held } => {
                let release = || {
                    crate::launcher::takeover_request(&offer.socket, clarp_shim::Request::Release);
                };
                let plan = if held.partial_out == 0
                    && held.partial_err == 0
                    && held.partial_reports == 0
                    && held.left_ms > 0
                    && actor.takeover_quiet(&offer, held.spool)?
                {
                    crate::takeover::plan(
                        &self.setup.record.backend,
                        &crate::config::home(),
                        &self.setup.record.cwd,
                        &offer,
                    )
                } else {
                    None
                };
                let Some((session, input)) = plan else {
                    release();
                    return Ok(());
                };
                if !actor.select_takeover(&offer, held.spool, session, input, now)? {
                    release();
                    return Ok(());
                }
                let reply = crate::launcher::takeover_request(
                    &offer.socket,
                    clarp_shim::Request::ConsumeHold {
                        fence: held.spool,
                        replaced_by: offer.into.0,
                    },
                );
                let now = self.setup.clock.now_ms();
                let out = match reply.and_then(|reply| reply.killed) {
                    Some(true) => actor.finish_takeover(offer.from, now)?,
                    Some(false) => {
                        actor.clear_takeover(offer.from, now)?;
                        release();
                        Outputs::default()
                    }
                    None => actor.spool_changed(now)?,
                };
                (out, nobody())
            }
            Ask::SpoolChanged => {
                // One window of the spool at a time: what it wrote is shown when this ask is
                // done, and the next window is read with another, behind what waits in the
                // mailbox (issue 831).
                let (out, more) = self.spool_step()?;
                if more {
                    let _ = self.tx.send(Ask::SpoolChanged);
                }
                (out, nobody())
            }
            Ask::LoginChanged => (actor.login_changed(now)?, nobody()),
            Ask::NetworkChecked { turn, attempts, up } => {
                (actor.network_checked(turn, attempts, up, now)?, nobody())
            }
            Ask::TerminalFacts { answer } => {
                if let Err(why) = actor.require_here() {
                    let _ = answer.send(Err(unavailable(&why)));
                    return Ok(());
                }
                // Its OpenCode in a terminal finds the agent's own database, as its turns do.
                opencode_lane::store(
                    &self.setup.record,
                    &self.setup.profile.dir,
                    actor.status().backend_session,
                );
                let profile = actor.profile();
                // A turn of the agent is told the agent's name and where its tools find
                // their Host: so is its tool in a terminal.
                let named = (
                    clarp_backend::SESSION_ENV.to_string(),
                    profile.session.clone(),
                );
                let facts = TerminalFacts {
                    tool_session: actor.status().backend_session,
                    cwd: profile.cwd.clone(),
                    env: std::iter::once(named)
                        .chain(profile.tool_env.iter().cloned())
                        .collect(),
                    run_dir: profile.run_dir.clone(),
                };
                return read(Ok(facts), answer);
            }
            Ask::AccountStop => {
                if self.held.is_some() {
                    // Its launch is held: nothing of it runs.
                    if let Some(pool) = self.setup.pool() {
                        pool.stopped(&self.setup.record.agent_id);
                    }
                    return Ok(());
                }
                (actor.stop_for_an_account(now)?, nobody())
            }
            Ask::AccountBack => match self.held.take() {
                // The launch that was held is carried out now, if the pool lets it.
                Some(order) => {
                    actor.held_for_an_account(false, now);
                    let out = Outputs {
                        actions: vec![Action::Launch(order)],
                        changed: Changed {
                            status: true,
                            ..Changed::default()
                        },
                        ..Outputs::default()
                    };
                    (out, nobody())
                }
                None => (actor.login_changed(now)?, nobody()),
            },
            Ask::AccountEnd => (actor.end_waiting(now)?, nobody()),
            Ask::AccountHeld => {
                actor.held_for_its_model();
                let out = Outputs {
                    changed: Changed {
                        status: true,
                        ..Changed::default()
                    },
                    ..Outputs::default()
                };
                (out, nobody())
            }
            Ask::Explained { item, fields } => {
                // Whoever watches is told with what else is shown, after this.
                actor.shown_patch(&item, &fields, now);
                return Ok(());
            }
            Ask::ShimGone { turn, attempt } => (actor.shim_gone(turn, attempt, now)?, nobody()),
            Ask::LaunchFailed {
                turn,
                attempt,
                reason,
                opening_tries,
            } => match opening_tries {
                Some(tries) => (
                    actor.opening_gave_up(turn, attempt, tries, &reason, now)?,
                    nobody(),
                ),
                None => (actor.launch_failed(turn, attempt, &reason, now)?, nobody()),
            },
            Ask::Close(_) => return Ok(()),
        };
        // What follows from a command is done and published before its answer is given.
        let held = crate::held::Held::new(&thread, "what follows a request, and its publishing");
        self.after(out);
        drop(held);
        // The note behind the owner's message that went first: work nobody sits waiting for,
        // which a Stop of the owner's holds like the rest.
        if let Some((note, coordination)) = made_way
            && let Some(actor) = self.actor.as_mut()
        {
            // It carries the cut turn's coordination mark: its turn is the agents' exactly when
            // the cut one was.
            let marks = clarp_actor::Marks {
                coordination,
                ..clarp_actor::Marks::default()
            };
            match actor.send_marked(&note, Admission::Background, None, &marks, now) {
                Ok(Ok((_, noted))) => self.after(noted),
                Ok(Err(_)) => eprintln!(
                    "clarp-host: agent {}: the note to take up a turn that made way was not \
                     left: its trace belongs to another message",
                    self.setup.record.session
                ),
                Err(error) => eprintln!(
                    "clarp-host: agent {}: the note to take up a turn that made way was not \
                     left: {error}",
                    self.setup.record.session
                ),
            }
        }
        if let Some(actor) = self.actor.as_mut()
            && let Some(held) = actor.settle_moved_wait(now)?
        {
            self.after(held);
        }
        owed();
        Ok(())
    }
}
