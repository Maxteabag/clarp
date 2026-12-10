//! Turn, queue control, transit/takeover, and runtime/account asks for [`Worker::handle`].

use super::super::*;
use super::{AskOutcome, MadeWay};

impl Worker {
    pub(super) fn prepare_send_while_busy(&mut self, ask: &mut Ask) -> Result<(), ActorError> {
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
        } = ask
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
        Ok(())
    }

    pub(super) fn prepare_steering_and_made_way(
        &mut self,
        ask: &mut Ask,
        thread: &str,
    ) -> Result<(bool, bool, MadeWay), ActorError> {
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
        } && match &*ask {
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
            &*ask,
            Ask::Send {
                while_busy: Busy::Planned(Plan::Wait(_)),
                ..
            }
        );
        if can_offer_steering {
            // Read any input fence that reached the spool before this send, even if its
            // wakeup is still behind the send in the mailbox: to its end, each window shown
            // as soon as it is on disk (issue 831).
            let _held = crate::held::Held::new(thread, "a send's reading of the spool first");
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
        } = ask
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
        } = &*ask
            && let Some(actor) = self.actor.as_ref()
            && let Some(goes) = actor.owner_goes_first(&message.origin)?
        {
            // The owner's take-over of a turn that was not a person's leaves the agent the
            // same note to take its work up again, as `POST /turn-queue/<id>/take-over` does.
            made_way = goes.note.map(|note| (note, goes.coordination));
        }
        Ok((transit_holds_queue, can_offer_steering, made_way))
    }

    pub(super) fn handle_turn_ask(
        &mut self,
        ask: Ask,
        now: i64,
        thread: &str,
        transit_holds_queue: bool,
        can_offer_steering: bool,
        made_way: &mut MadeWay,
    ) -> Result<AskOutcome, ActorError> {
        let Some(actor) = self.actor.as_mut() else {
            return Ok(None);
        };
        let done = match ask {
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
                        return if expected { Ok(None) } else { Err(error) };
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
                return Ok(None);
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
                return Ok(None);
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
                    return Ok(None);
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
                    return Ok(None);
                }
                let waits = matches!(while_busy, Busy::Planned(Plan::Wait(_)));
                marks.wait_for_turn = waits;
                let live = actor.live_turn();
                let held = crate::held::Held::new(thread, "a send's commit");
                let mut sent = actor
                    .send_marked(&message, admission, reservation, &marks, now)
                    .map(|sent| match sent {
                        Ok((sent, out)) => (Ok(sent), out),
                        Err(taken) => (Err(taken), Outputs::default()),
                    });
                drop(held);
                if !matches!(&sent, Ok((Ok(sent), _)) if !sent.duplicate && sent.turn.is_some()) {
                    *made_way = None;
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
                    let order = crate::pusher::observe_order(self.setup.clock.as_ref());
                    crate::pusher::stamp_order_event(order, &mut told);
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
                    return Ok(None);
                }
                answered(actor.stop_as(by, now).map(|(_, out)| ((), out)), answer)?
            }
            Ask::Resume { by, answer } => {
                if let Err(why) = actor.require_here() {
                    let _ = answer.send(Err(unavailable(&why)));
                    return Ok(None);
                }
                let resumed = actor.resume(&by, now);
                self.let_go_by_hand = true;
                let queue = actor.queue_state();
                answered(resumed.map(|(held, out)| ((held, queue), out)), answer)?
            }
            Ask::StartAgain { answer } => {
                if let Err(why) = actor.require_here() {
                    let _ = answer.send(Err(unavailable(&why)));
                    return Ok(None);
                }
                answered(actor.start_again(now), answer)?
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
                    return Ok(None);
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
                    return Ok(None);
                }
                let steered = actor.steer_waiting(turn, can_offer_steering, now);
                answered(steered, answer)?
            }
            Ask::TakeOver { turn, by, answer } => {
                if let Err(why) = actor.require_here() {
                    let _ = answer.send(Err(unavailable(&why)));
                    return Ok(None);
                }
                let taken = actor.take_over(turn, &by, now).map(|(taken, goes, out)| {
                    // A turn that was not a person's leaves the agent a note to take its work
                    // up again, as when the owner's message is said direct.
                    *made_way =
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
                    return Ok(None);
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
                return Ok(None);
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
                    return Ok(None);
                };
                if !actor.select_takeover(&offer, held.spool, session, input, now)? {
                    release();
                    return Ok(None);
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
            Ask::AccountStop => {
                if self.held.is_some() {
                    // Its launch is held: nothing of it runs.
                    if let Some(pool) = self.setup.pool() {
                        pool.stopped(&self.setup.record.agent_id);
                    }
                    return Ok(None);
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
            _ => unreachable!("non-turn ask dispatched to handle_turn_ask"),
        };
        Ok(Some(done))
    }
}
