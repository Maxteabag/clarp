//! The answer to each ask of the mailbox, split by ask family:
//! - [`turns`]: send, stop, queue control, transit/takeover, and runtime/account signals;
//! - [`reads`]: conversation/queue reads, helper & provider reads, labels, imports, terminal facts;
//! - [`goals`]: background jobs, delegations, bookkeeping, and goal queries.

use std::ops::ControlFlow;

use super::*;

mod goals;
mod reads;
mod turns;

/// Result of an ask once `self.actor` is open: `None` when the ask already answered or returned
/// early; `Some((out, owed))` when `Worker::finish_ask` must publish `out`, leave any `made_way`
/// note, settle moved waits, and run `owed`.
type AskOutcome = Option<(Outputs, Owed)>;

/// Background note left behind when the owner's message cuts a turn that was not a person's.
type MadeWay = Option<(Message, Option<String>)>;

impl Worker {
    pub(super) fn handle(&mut self, ask: Ask) -> Result<(), ActorError> {
        let mut ask = match self.handle_lane_ask(ask) {
            ControlFlow::Break(done) => return done,
            ControlFlow::Continue(ask) => ask,
        };
        self.prepare_send_while_busy(&mut ask)?;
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
        let ask = match self.release_selected_takeover(ask, fork_stop)? {
            ControlFlow::Break(()) => return Ok(()),
            ControlFlow::Continue(ask) => ask,
        };
        let mut ask = match self.handle_direct_ask(ask) {
            ControlFlow::Break(done) => return done,
            ControlFlow::Continue(ask) => ask,
        };
        let now = self.now_ms();
        // How the journal names this thread when a part of this request holds it long.
        let thread = self.thread_name();
        let (transit_holds_queue, can_offer_steering, mut made_way) =
            self.prepare_steering_and_made_way(&mut ask, &thread)?;
        if self.actor.is_none() {
            return Ok(());
        }
        // A message may start a turn, and a turn's tool is told what holds when it starts:
        // the owner's settings and file are read now.
        if matches!(ask, Ask::Send { .. }) {
            self.retell_for_send();
        }
        let outcome = match ask {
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
            | Ask::MirrorPlayback(_)
            | Ask::Close(_) => None,
            // Turn, queue, transit, takeover, and runtime/account asks (`asks/turns.rs`).
            ask @ (Ask::SetMove { .. }
            | Ask::LaunchPermit { .. }
            | Ask::Send { .. }
            | Ask::LeaveNote { .. }
            | Ask::Stop { .. }
            | Ask::Repair { .. }
            | Ask::Hold { .. }
            | Ask::Resume { .. }
            | Ask::StartAgain { .. }
            | Ask::Withdraw { .. }
            | Ask::SendNow { .. }
            | Ask::Steer { .. }
            | Ask::TakeOver { .. }
            | Ask::Reword { .. }
            | Ask::Note { .. }
            | Ask::TransitCheckpointHeld { .. }
            | Ask::TakeoverHeld { .. }
            | Ask::SpoolChanged
            | Ask::LoginChanged
            | Ask::NetworkChecked { .. }
            | Ask::AccountStop
            | Ask::AccountBack
            | Ask::AccountEnd
            | Ask::AccountHeld
            | Ask::ShimGone { .. }
            | Ask::LaunchFailed { .. }) => self.handle_turn_ask(
                ask,
                now,
                &thread,
                transit_holds_queue,
                can_offer_steering,
                &mut made_way,
            )?,
            // Conversation reads, helper/provider reads, labels, imports, terminal facts (`asks/reads.rs`).
            ask @ (Ask::Queue { .. }
            | Ask::Experience { .. }
            | Ask::OpeningRow { .. }
            | Ask::Fate { .. }
            | Ask::UnrunRequest { .. }
            | Ask::Standing { .. }
            | Ask::RunningTrace { .. }
            | Ask::Shown { .. }
            | Ask::SaidSoFar { .. }
            | Ask::Import { .. }
            | Ask::TakeUp { .. }
            | Ask::RefreshTelling
            | Ask::ExpireProviderLinks(_)
            | Ask::HistoricalRead { .. }
            | Ask::HelperRead { .. }
            | Ask::Tail { .. }
            | Ask::After { .. }
            | Ask::Before { .. }
            | Ask::Label { .. }
            | Ask::RetireLabel { .. }
            | Ask::Publish { .. }
            | Ask::Row { .. }
            | Ask::Delivery { .. }
            | Ask::RevisionAt { .. }
            | Ask::TerminalFacts { .. }
            | Ask::Explained { .. }) => self.handle_read_ask(ask, now)?,
            // Jobs, delegations, bookkeeping, and goal queries (`asks/goals.rs`).
            ask @ (Ask::Job { .. }
            | Ask::JobRecord { .. }
            | Ask::JobTimeline { .. }
            | Ask::Delegation { .. }
            | Ask::Bookkeeping { .. }
            | Ask::KeeperEvents { .. }
            | Ask::GoalEvents { .. }
            | Ask::GoalList { .. }
            | Ask::GoalShowForClient { .. }
            | Ask::GoalGet { .. }
            | Ask::GoalReadDocument { .. }) => self.handle_goal_ask(ask, now)?,
        };
        if let Some((out, owed)) = outcome {
            self.finish_ask(out, owed, made_way, now, &thread)?;
        }
        Ok(())
    }

    fn handle_lane_ask(&mut self, ask: Ask) -> ControlFlow<Result<(), ActorError>, Ask> {
        match ask {
            Ask::NativeGoal {
                action,
                objective,
                answer,
            } => ControlFlow::Break(self.request_native_goal(action, objective, answer)),
            Ask::NativeGoalReply { result, answer } => {
                ControlFlow::Break(self.finish_native_reply(result, answer))
            }
            Ask::NativeGoalSeen(state) => ControlFlow::Break(self.observe_native(state)),
            Ask::NativeGoalReconciled(result) => {
                ControlFlow::Break(self.finish_native_reconcile(result))
            }
            Ask::NativeGoalWatchLost => {
                self.lost_native_watch();
                ControlFlow::Break(Ok(()))
            }
            Ask::NativeGoalRetired { thread, released } => {
                ControlFlow::Break(self.finish_native_retirement(&thread, released))
            }
            Ask::ClaudeLane(ask) => {
                self.claude_lane_ask(ask);
                ControlFlow::Break(Ok(()))
            }
            Ask::CodexLaneFull(order) => {
                self.codex_bypass = Some((order.turn, order.attempt));
                if self.terminals > 0 {
                    self.behind_terminal = Some(order);
                } else {
                    self.carry_out_now(Action::Launch(order));
                }
                ControlFlow::Break(Ok(()))
            }
            // A Claude lane runs on the login it started with: it leaves once idle, and the
            // next turn starts on the new login (review of #774). The actor is told as before.
            Ask::LoginChanged => {
                self.end_claude_lane();
                ControlFlow::Continue(Ask::LoginChanged)
            }
            Ask::MuseTake => {
                self.muse_take();
                ControlFlow::Break(Ok(()))
            }
            Ask::MuseTaken => {
                self.muse_taken();
                ControlFlow::Break(Ok(()))
            }
            Ask::MuseMissed(order) => {
                self.muse_missed(order);
                ControlFlow::Break(Ok(()))
            }
            Ask::OpenCodeOwnServer(order) => {
                self.opencode_own_server(order);
                ControlFlow::Break(Ok(()))
            }
            other => ControlFlow::Continue(other),
        }
    }

    fn release_selected_takeover(
        &mut self,
        ask: Ask,
        fork_stop: bool,
    ) -> Result<ControlFlow<(), Ask>, ActorError> {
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
                    return Ok(ControlFlow::Break(()));
                }
            }
        }
        Ok(ControlFlow::Continue(ask))
    }

    fn handle_direct_ask(&mut self, ask: Ask) -> ControlFlow<Result<(), ActorError>, Ask> {
        match ask {
            Ask::OpenTerminal { answer } => {
                if let Some(actor) = self.actor.as_ref()
                    && let Err(why) = actor.require_here()
                {
                    let _ = answer.send(Err(unavailable(&why)));
                    return ControlFlow::Break(Ok(()));
                }
                // The terminal takes up the tool's own conversation: while a turn's tool may
                // write it, the terminal is refused rather than opened as a second writer
                // (issue #770). Asked here, in the agent's thread, so no turn starts between
                // the look and the terminal counted as open.
                if self.turn_runs() {
                    let _ = answer.send(Err(Unavailable::turn_runs()));
                    return ControlFlow::Break(Ok(()));
                }
                let result = self.terminal(true);
                let _ = answer.send(
                    result
                        .as_ref()
                        .map(|_| TerminalLease(self.tx.clone()))
                        .map_err(unavailable),
                );
                ControlFlow::Break(result)
            }
            Ask::Artifact { want, answer } => {
                ControlFlow::Break(self.handle_artifact(&want, answer))
            }
            Ask::ChangeTool { change, answer } => {
                ControlFlow::Break(self.handle_change_tool(&change, answer))
            }
            Ask::RotateSession {
                conversation_id,
                seed,
                answer,
            } => ControlFlow::Break(self.handle_rotate_session(conversation_id, seed, answer)),
            Ask::TransitHold { held, answer } => {
                let held = held || self.setup.record.backend == clarp_backend::LEGACY_AGY;
                let now = self.now_ms();
                let Some(actor) = self.actor.as_mut() else {
                    let _ = answer.send(Err(Unavailable::new("the agent is not open".to_string())));
                    return ControlFlow::Break(Ok(()));
                };
                if let Err(why) = actor.require_here() {
                    let _ = answer.send(Err(unavailable(&why)));
                    return ControlFlow::Break(Ok(()));
                }
                match actor.hold_for_transit(held, now) {
                    Ok(out) => {
                        let offer = held.then(|| actor.transit_checkpoint_offer()).flatten();
                        self.after(out);
                        if let Some(offer) = offer {
                            self.request_transit_checkpoint(offer);
                        }
                        let _ = answer.send(Ok(()));
                        ControlFlow::Break(Ok(()))
                    }
                    Err(error) => {
                        let _ = answer.send(Err(unavailable(&error)));
                        ControlFlow::Break(Err(error))
                    }
                }
            }
            Ask::TakePlans {
                source,
                plans,
                answer,
            } => ControlFlow::Break(self.handle_plans(&source, &plans, answer)),
            Ask::TakeLibrary { artifacts, answer } => {
                ControlFlow::Break(self.handle_library(&artifacts, answer))
            }
            Ask::Goal {
                ask,
                caller,
                answer,
            } => ControlFlow::Break(self.handle_goal(&ask, caller, answer)),
            Ask::Amended { record, taken } => {
                self.amended(*record);
                // What it last finished is told by the name it now has.
                if self.finished.is_some() && self.actor.is_some() {
                    self.finished = self.last_finished();
                    self.publish_view();
                }
                let _ = taken.send(());
                ControlFlow::Break(Ok(()))
            }
            Ask::VisitProvider(native) => {
                self.visit_idle_provider(native);
                ControlFlow::Break(Ok(()))
            }
            Ask::Terminal { open } => ControlFlow::Break(self.terminal(open)),
            Ask::ClaimLine { answer } => ControlFlow::Break(self.handle_speech(
                |actor, now| {
                    Ok(actor.claim_line(now)?.map(|line| {
                        let owner_reply = actor.line_answers_owner(&line);
                        ClaimedLine { line, owner_reply }
                    }))
                },
                answer,
            )),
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
                ControlFlow::Break(self.handle_speech(begun, answer))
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
                ControlFlow::Break(self.handle_speech(ended, answer))
            }
            Ask::LineAnnounced {
                clip,
                event_id,
                across,
                answer,
            } => {
                let announced =
                    |actor: &mut Actor, now| actor.line_announced(clip, (event_id, across), now);
                ControlFlow::Break(self.handle_speech(announced, answer))
            }
            Ask::MirrorPlayback(book) => {
                self.playback_to_mirror = Some(book);
                ControlFlow::Break(Ok(()))
            }
            other => ControlFlow::Continue(other),
        }
    }

    fn retell_for_send(&mut self) {
        let Some(actor) = self.actor.as_mut() else {
            return;
        };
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

    fn finish_ask(
        &mut self,
        out: Outputs,
        owed: Owed,
        made_way: MadeWay,
        now: i64,
        thread: &str,
    ) -> Result<(), ActorError> {
        // What follows from a command is done and published before its answer is given.
        let held = crate::held::Held::new(thread, "what follows a request, and its publishing");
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
