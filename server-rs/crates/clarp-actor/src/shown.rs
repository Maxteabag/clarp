//! Live shown-item projections, profile tuning, and agent-move coordination.

use super::*;

impl Actor {
    /// What those who watch the agent are to be sent now: the events of its turn that nobody
    /// has taken yet, each a `live` event as `docs/live-items.md` has it.
    pub fn take_shown(&mut self, now_ms: i64) -> Vec<serde_json::Value> {
        self.show_turn(now_ms);
        self.fork_show(now_ms);
        self.shown_taken()
    }

    /// When growth that is held back for a moment is to be sent at the latest: say
    /// [`Actor::shown_due`] then.
    pub fn shown_due_ms(&self) -> Option<i64> {
        match (self.shown.due_ms(), self.fork_due_ms()) {
            (Some(own), Some(fork)) => Some(own.min(fork)),
            (own, fork) => own.or(fork),
        }
    }

    /// The moment [`Actor::shown_due_ms`] named has come.
    pub fn shown_due(&mut self, now_ms: i64) {
        let events = self.shown.fire(now_ms);
        self.shown_events.extend(events);
        self.fork_due(now_ms);
    }

    /// Puts fields on an item of what is shown: the explanation of a tool's use on its row.
    /// An item that is shown no longer is left alone.
    pub fn shown_patch(&mut self, item: &str, fields: &serde_json::Value, now_ms: i64) {
        if self.fork_patch(item, fields, now_ms) {
            return;
        }
        let events = self.shown.patch(item, fields, None, now_ms);
        self.shown_events.extend(events);
    }

    /// Everything that is shown of the agent's turn, as `GET /live` answers it. An agent
    /// that has run no turn since the Host started shows an idle, empty view.
    pub fn shown_whole(&mut self, now_ms: i64) -> serde_json::Value {
        self.show_turn(now_ms);
        self.fork_show(now_ms);
        // While the agent's conversation fork answers, the user is shown the fork's turn,
        // with the agent's own beside it (`main_turn`).
        if let Some(whole) = self.fork_whole(now_ms) {
            return whole;
        }
        match self.shown.snapshot(now_ms) {
            Some((snapshot, events)) => {
                self.shown_events.extend(events);
                snapshot
            }
            None => {
                // An agent that was never written to has no conversation yet, here as in
                // its conversation's own answer.
                let written =
                    self.head_revision() > 0 || self.recorder.agent().backend_session().is_some();
                let conversation = match written {
                    true => self.profile.conversation_id.as_str(),
                    false => "",
                };
                live::empty_snapshot(
                    (conversation, &self.profile.session),
                    (&self.profile.agent_id, &self.profile.epoch),
                    now_ms,
                )
            }
        }
    }

    /// The status line of the agent's turn. `None` for an agent that has run no turn since
    /// the Host started.
    pub fn shown_activity(&self) -> Option<&serde_json::Value> {
        self.shown.activity()
    }

    /// The conversation a turn is shown as part of.
    pub(super) fn shown_conversation(&self) -> String {
        if self.profile.conversation_id.is_empty() {
            format!("pending:{}", self.profile.agent_id)
        } else {
            self.profile.conversation_id.clone()
        }
    }

    /// The rows of the messages read into a running turn (issue 808). A native goal's turn
    /// has no message of its own and reads none: its walk would read the log back to its start.
    pub(super) fn read_rows(&self, turn: TurnId, origin: &Origin) -> Vec<(String, &'static str)> {
        if *origin == Origin::NativeGoal {
            return Vec::new();
        }
        conversation::read_rows_of(self.recorder.log(), &self.anchor_cache, turn.0)
            .unwrap_or_default()
            .into_iter()
            .map(|(row, at)| (row, at.name()))
            .collect()
    }

    /// How many tool calls the conversation kept of a turn that ended: what its end says.
    pub(super) fn kept_tools(&self, turn: TurnId) -> Option<u64> {
        let stored = self
            .recorder
            .log()
            .find(&format!("t-{}", turn.0))
            .ok()
            .flatten()?;
        match Entry::from_item(&stored).ok().flatten()? {
            Entry::TurnEnd(end) => Some(u64::from(end.tool_count)),
            _ => None,
        }
    }

    /// How a turn that no longer holds the agent ended, in the words of those who watch:
    /// `completed`, `failed` with what went wrong, or `interrupted`.
    pub(super) fn ended_as(&self, turn: TurnId) -> (&'static str, Option<serde_json::Value>) {
        let last = self.recorder.agent().last();
        let Some(settled) = last.filter(|settled| settled.id == turn) else {
            return ("interrupted", None);
        };
        match &settled.outcome {
            Outcome::Completed => ("completed", None),
            Outcome::Replaced { .. } => ("replaced", None),
            Outcome::Failed { reason, kind } => {
                let kind = match kind.as_str() {
                    "" => failures::classify_error(reason),
                    kind => kind,
                };
                let model = self.turn_model().unwrap_or_default();
                let told = failures::told(kind, reason, &model, failures::Known::default());
                let mut error = serde_json::json!({
                    "reason": kind,
                    "message": clarp_kernel::python::first(&told.message, 300),
                    "detail": clarp_kernel::python::first(&told.provider_message, 500),
                });
                // The same failure as every app draws it (feature `turn_error_explained`): the
                // fields above stay for the apps that read only them.
                // Only the user's own message can be sent again (`POST /turn-retry`).
                let message_id = self
                    .message_at(settled.message_seq)
                    .ok()
                    .filter(|message| message.origin == Origin::User && message.sender.is_none())
                    .map(|message| message.id)
                    .unwrap_or_default();
                explain_into(
                    &mut error,
                    &clarp_kernel::turn_error::Failure {
                        kind,
                        said: reason,
                        backend: self.backend.id(),
                        model: &model,
                        message_id: &message_id,
                        trace_id: self
                            .shown_turn
                            .as_ref()
                            .map_or("", |(_, name)| name.as_str()),
                        resets_at_ms: None,
                        at_ms: settled.ended_at_ms,
                        // The tool's own words, not a row that tells them.
                        row: false,
                    },
                );
                ("failed", Some(error))
            }
            Outcome::Stopped { .. } | Outcome::Interrupted { .. } | Outcome::Withdrawn { .. } => {
                ("interrupted", None)
            }
        }
    }

    /// When those who watch are told a turn began: when it started, or when its message's row
    /// stands where that is later. A row is later than the row above it in the conversation
    /// (issue 798), so a message that waited for its turn can stand a millisecond after the
    /// turn's start; a client that places the turn's working line by time puts it below that
    /// message.
    pub(super) fn shown_start(&self, started_at_ms: i64, message_id: &str) -> i64 {
        self.recorder
            .log()
            .find(message_id)
            .ok()
            .flatten()
            .filter(|row| row.kind == kind::MESSAGE)
            .map_or(started_at_ms, |row| row.ts_ms.max(started_at_ms))
    }

    /// Brings what is shown of the turn in step with what the log says of it: a turn that
    /// holds the agent is begun for those who watch, one that holds it no longer is ended as
    /// it ended, and a turn that waits for an account says so.
    pub(super) fn show_turn(&mut self, now_ms: i64) {
        let held = match self.recorder.agent().live() {
            Some(Turn::Starting(turn)) => Some((turn.id, turn.started_at_ms)),
            Some(Turn::Running(turn)) => Some((turn.id, turn.started_at_ms)),
            Some(Turn::Parked(turn)) => Some((turn.id, turn.started_at_ms)),
            _ => None,
        };
        let shown = self.shown_turn.as_ref().map(|(turn, _)| *turn);
        if shown != held.map(|(turn, _)| turn) {
            if let Some(turn) = shown {
                let (status, error) = self.ended_as(turn);
                let kept = self.kept_tools(turn);
                let events = self
                    .shown
                    .end_turn_kept(status, error.as_ref(), kept, now_ms);
                self.shown_events.extend(events);
                self.shown_turn = None;
            }
            let followed = self.live.as_ref();
            if let Some((turn, started_at_ms)) = held
                && let Some(live) = followed.filter(|live| live.turn == turn)
            {
                let name = shown_name(live.trace_id.as_deref(), &live.message_id);
                let conversation = self.shown_conversation();
                // A mark that cannot be read shows the turn to the user: never hidden by a fault.
                let audience = self
                    .audience_of(turn)
                    .unwrap_or(clarp_kernel::coordination::USER);
                let started_at_ms = self.shown_start(started_at_ms, &live.message_id);
                let events = self.shown.begin_turn(
                    &self.profile.session,
                    &conversation,
                    &name,
                    Some(started_at_ms),
                    audience,
                    now_ms,
                );
                self.shown_events.extend(events);
                // What the turn read before it was shown: read with its own message at its
                // start, or steered in already.
                let read = self.read_rows(turn, &live.origin);
                let events = self.shown.read_rows_at(&read, now_ms);
                self.shown_events.extend(events);
                self.shown_turn = Some((turn, name));
            }
        }
        if self.shown_turn.is_some() {
            // A turn whose network is gone waits as one that waits for an account does, and
            // says what it waits for.
            let offline = self.network_gone();
            let waits = offline
                || self.held_for_an_account
                || matches!(
                    self.recorder.agent().live(),
                    Some(Turn::Parked(parked)) if matches!(parked.wait, Wait::Account { .. })
                );
            // One that waits for its model says so, as its state does.
            let plan = self.parked_for_its_plan().then(|| {
                let model = self.turn_model().unwrap_or_default();
                let model = Some(model.as_str()).filter(|model| !model.is_empty());
                failures::account_wait_message(self.backend.id(), model)
            });
            // One that waits for a reset it was told says when.
            let resets = match self.recorder.agent().live() {
                Some(Turn::Parked(parked)) => resets_of(parked),
                _ => None,
            };
            let said = if offline {
                failures::NETWORK_WAIT.to_string()
            } else {
                failures::with_reset(plan.as_deref().unwrap_or(ACCOUNT_WAIT), resets)
            };
            let events = self
                .shown
                .account_recovery(waits.then_some(said.as_str()), now_ms);
            self.shown_events.extend(events);
            // The tool asks a provider again that would not answer: the status line says so.
            let retry = match self.recorder.agent().live() {
                Some(Turn::Running(turn)) => match &turn.activity {
                    Activity::Retrying(retry) => Some(retry.headline()),
                    _ => None,
                },
                _ => None,
            };
            let events = self.shown.provider_retry(retry.as_deref(), now_ms);
            self.shown_events.extend(events);
        }
    }

    pub fn profile(&self) -> &Profile {
        &self.profile
    }

    pub fn turn_model(&self) -> Option<String> {
        self.live.as_ref().map_or_else(
            || self.profile.model.clone(),
            |live| live.launch_model.clone(),
        )
    }

    pub(super) fn launch_preferences(&self, message: &Message) -> LaunchPreferences {
        let model = message
            .managed_model
            .as_ref()
            .or(self.profile.model.as_ref());
        let effort = self.profile.effort.as_ref();
        // A managed primary is already pinned and takes the agent's own effort.
        let defaults = if message.managed_model.is_none() && (model.is_none() || effort.is_none()) {
            self.launch_defaults
                .as_ref()
                .map_or_else(LaunchPreferences::default, |read| read(self.backend.id()))
        } else {
            LaunchPreferences::default()
        };
        let effort = effort
            .cloned()
            .or(defaults.effort)
            .map(|effort| clarp_kernel::python::strip(&effort).to_lowercase())
            .filter(|effort| self.backend.efforts().contains(&effort.as_str()));
        LaunchPreferences {
            model: model.cloned().or(defaults.model),
            effort,
        }
    }

    /// Sets which model the agent's next turn runs with, and how much effort. A turn that
    /// runs keeps what it was started with. `None` is the tool's own choice.
    pub fn retune(&mut self, model: Option<String>, effort: Option<String>) {
        self.profile.model = model;
        self.profile.effort = effort;
    }

    /// Sets what the agent's tool is told from its next turn on: who the agent is now, and
    /// how its spoken answers sound. A turn that runs was told when it started.
    pub fn retell(&mut self, told: Option<Told>) {
        self.profile.told = told;
    }

    pub(super) fn text_turn_ack(&self, message: &Message) -> bool {
        message.text_chat
            && message.origin == Origin::User
            && !message.in_call()
            && self.teams.as_ref().is_some_and(|host| host.text_turn_ack())
    }

    /// Sets whether the agent's turns that answer another agent are shown as such: only an
    /// agent that can leave a note for its user is (`coordination::can_leave_note`), which
    /// the Host decides. A turn begun before is shown as it was begun.
    pub fn hide_coordination(&mut self, hides: bool) {
        self.profile.hides_coordination = hides;
    }

    /// Whom a turn is for, as those who watch it run are told: `agents` for a turn that
    /// answers another agent of an agent that can leave a note, else `user`. One look by key.
    pub(super) fn audience_of(&self, turn: TurnId) -> Result<&'static str, ActorError> {
        if !self.profile.hides_coordination {
            return Ok(clarp_kernel::coordination::USER);
        }
        Ok(match self.mark(turn.0)? {
            Some(_) => clarp_kernel::coordination::AGENTS,
            None => clarp_kernel::coordination::USER,
        })
    }

    /// The name of the backend that runs this agent's turns.
    pub fn backend_id(&self) -> &'static str {
        self.backend.id()
    }

    /// The newest revision of the conversation: that of its newest change, stored or shown.
    /// What the log holds besides the conversation does not move it.
    pub fn last_seq(&self) -> Seq {
        self.recorder.last_seq()
    }

    pub fn head_revision(&self) -> u64 {
        (self.recorder.conversation_seq() * REVISION_STEP).max(self.shown_revision)
    }

    /// Where the conversation begins, as it is read, and how far it has got.
    pub(super) fn span(&self) -> conversation::Span<'_> {
        conversation::Span {
            floor: self.recorder.floor(),
            head_revision: self.head_revision(),
            imported_anchors: Some(&self.imported_anchors),
            anchor_cache: Some(&self.anchor_cache),
        }
    }

    /// The revision the conversation, as it is read, begins after: 0 for an agent that was
    /// never started again. A reader that holds an older revision holds a conversation
    /// that has ended.
    pub fn begins_after(&self) -> u64 {
        self.recorder.floor() * REVISION_STEP
    }

    pub fn latest_turn_start(&self) -> i64 {
        self.recorder.agent().latest_turn_start()
    }

    pub fn latest_turn_activity(&self) -> Option<i64> {
        self.recorder.agent().latest_turn_activity()
    }

    pub fn moved(&self) -> Option<&clarp_kernel::agent_moves::Mark> {
        self.recorder.agent().moved()
    }

    pub fn require_here(&self) -> Result<(), ActorError> {
        self.recorder
            .agent()
            .require_here()
            .map_err(|why| JournalError::Refused(why).into())
    }

    pub fn set_move(
        &mut self,
        to: Option<clarp_kernel::agent_moves::Target>,
        unsent: Option<TurnId>,
        now_ms: i64,
    ) -> Result<(clarp_kernel::agent_moves::Receipt, Outputs), ActorError> {
        let previous = self.moved().cloned();
        let setting = to.is_some();
        let mut batch = self.recorder.batch();
        batch
            .command(Command::SetMoved { to }, now_ms)
            .map_err(JournalError::Refused)?;
        let changed = batch.agent().moved() != previous.as_ref();
        let held = if changed
            && setting
            && let Some(turn) = unsent
        {
            match batch.command(Command::HoldUnsentForMove { turn }, now_ms) {
                Ok(()) => {
                    // In the same batch, as at a retry: where the next attempt begins.
                    batch.cursor(turn, 0, now_ms);
                    true
                }
                Err(Refusal::UnsentNotProven(_)) => {
                    batch
                        .command(
                            Command::TurnEnded {
                                turn,
                                outcome: RunOutcome::Interrupted {
                                    reason: clarp_kernel::agent_moves::MOVED.into(),
                                },
                            },
                            now_ms,
                        )
                        .map_err(JournalError::Refused)?;
                    if let Some(live) = self.live.as_ref() {
                        // What every other end of a moved turn says under it (issue 729).
                        let notice = ending_notice(
                            turn,
                            turn_name(&live.message_id),
                            "turn-interrupted",
                            clarp_kernel::agent_moves::MOVED,
                            live.trace_id.clone(),
                        );
                        batch.item(written(&notice, now_ms)?);
                        if let Some(end) = closing(&mut batch, turn, notice.id(), live.facts()) {
                            batch.item(written(&end, now_ms)?);
                        }
                    }
                    true
                }
                Err(why) => return Err(JournalError::Refused(why).into()),
            }
        } else {
            false
        };
        let effects = batch.commit()?.effects;
        let mut out = Outputs {
            changed: Changed {
                queue: changed,
                status: changed,
                conversation: held,
                ..Changed::default()
            },
            ..Outputs::default()
        };
        if held {
            self.held_for_an_account = false;
            self.forget_live();
        }
        self.carry_out(effects, &mut out, now_ms)?;
        if let Some(waited) = self.settle_moved_wait(now_ms)? {
            out.changed.conversation |= waited.changed.conversation;
            out.changed.status |= waited.changed.status;
            out.changed.queue |= waited.changed.queue;
        }
        let moved = self.moved().cloned();
        Ok((clarp_kernel::agent_moves::Receipt { changed, moved }, out))
    }

    /// Whether a message from `origin` said to the agent now goes ahead of its live turn
    /// ([`clarp_kernel::agent::Agent::owner_goes_first`]), and if so what the agent is told
    /// after it: a note, behind the owner's message, to take the turn that made way up again.
    /// A routine wake (a heartbeat, a leader's tick, a watcher) comes again by
    /// itself and leaves none.
    pub fn owner_goes_first(&self, origin: &Origin) -> Result<Option<GoesFirst>, ActorError> {
        let agent = self.recorder.agent();
        let Some(live) = agent.live().filter(|_| agent.owner_goes_first(origin)) else {
            return Ok(None);
        };
        let cut = live.origin();
        if matches!(cut.name(), "heartbeat" | "leader_tick" | "watcher") {
            return Ok(Some(GoesFirst {
                note: None,
                coordination: None,
            }));
        }
        let message = self.message_at(live.message_seq())?;
        // Whom the cut turn answered: another agent, who learns nothing from a stopped turn
        // and is told not to send again, is answered once the work is done.
        let sender = match (cut, &message.sender) {
            (Origin::Agent { .. }, Some(sender)) => Some(
                [&sender.name, &sender.session, &sender.agent_id]
                    .into_iter()
                    .find(|name| !name.trim().is_empty())
                    .map_or("that agent", |name| name.as_str()),
            ),
            (Origin::Agent { .. }, None) => Some("that agent"),
            _ => None,
        };
        // `prompt --to` names a session: it stands beside the name the agent knows them by.
        let session = message
            .sender
            .as_ref()
            .map(|sender| sender.session.trim())
            .filter(|session| !session.is_empty() && Some(*session) != sender);
        let whom = match (sender, session) {
            (Some(name), Some(session)) => Some(format!("{name} ({session})")),
            (Some(name), None) => Some(name.to_owned()),
            (None, _) => None,
        };
        let what = match sender {
            Some("that agent") => "another agent's message".to_owned(),
            Some(name) => format!("the message from {name}"),
            None if clarp_kernel::turn::message_automation_kind(cut.name(), &message.id)
                == clarp_kernel::turn::GOAL_WAKE =>
            {
                "your goal's wake".to_owned()
            }
            None => format!("the {} message", cut.name()),
        };
        let answer = whom.map_or_else(String::new, |whom| {
            format!(
                " When it is done, answer {whom}: `clarp-admin reply` for a request, else \
                 `clarp-admin prompt`, since your cut turn told them nothing."
            )
        });
        let said = clarp_kernel::python::first(message.text.trim(), 600);
        let text = format!(
            "Your turn on {what} was cut short because the owner wrote to you, and the \
             owner's message went first. Take that work up again now: finish what you had \
             begun, or do it if you had not begun.{answer} It said: \u{ab}{said}\u{bb}"
        );
        let coordination = self.mark(live.id().0)?;
        Ok(Some(GoesFirst {
            coordination,
            note: Some(Message {
                id: format!("u-made-way-{}", live.id().0),
                text,
                origin: Origin::Trigger {
                    name: MADE_WAY.to_owned(),
                },
                unminted: true,
                ..Message::default()
            }),
        }))
    }

    pub fn launch_pending(&self, turn: TurnId, attempt: u32) -> bool {
        matches!(self.recorder.agent().live(),
            Some(Turn::Starting(state)) if state.id == turn && state.attempt == attempt)
    }

    pub fn refuse_moved_launch(
        &mut self,
        turn: TurnId,
        now_ms: i64,
    ) -> Result<Outputs, ActorError> {
        if matches!(self.recorder.agent().live(), Some(Turn::Starting(state)) if !state.ran_before)
        {
            self.hold_unsent_for_move(turn, now_ms)
        } else {
            self.ended_outside_the_spool(
                turn,
                Command::TurnEnded {
                    turn,
                    outcome: RunOutcome::Interrupted {
                        reason: clarp_kernel::agent_moves::MOVED.into(),
                    },
                },
                now_ms,
            )
        }
    }

    /// Keep the original queue entry when there is proof nothing reached the tool.
    pub fn hold_unsent_for_move(
        &mut self,
        turn: TurnId,
        now_ms: i64,
    ) -> Result<Outputs, ActorError> {
        self.hold_unsent(turn, Command::HoldUnsentForMove { turn }, now_ms)
    }

    pub(super) fn hold_unsent(
        &mut self,
        turn: TurnId,
        command: Command,
        now_ms: i64,
    ) -> Result<Outputs, ActorError> {
        let mut batch = self.recorder.batch();
        batch
            .command(command, now_ms)
            .map_err(JournalError::Refused)?;
        // In the same batch, as at a retry: where the next attempt begins.
        batch.cursor(turn, 0, now_ms);
        batch.commit()?;
        self.held_for_an_account = false;
        self.forget_live();
        Ok(Outputs {
            changed: Changed {
                status: true,
                queue: true,
                ..Changed::default()
            },
            ..Outputs::default()
        })
    }

    /// Resolve a parked attempt without launching it. A retry whose first attempt may have
    /// reached the native session ends interrupted. A provably unsent turn goes back to the queue.
    pub fn settle_moved_wait(&mut self, now_ms: i64) -> Result<Option<Outputs>, ActorError> {
        if self.moved().is_none() {
            return Ok(None);
        }
        let Some(Turn::Parked(waiting)) = self.recorder.agent().live() else {
            return Ok(None);
        };
        let turn = waiting.id;
        if !waiting.ran {
            return self.hold_unsent_for_move(turn, now_ms).map(Some);
        }

        // A parked attempt has no process to end or spool to drain.
        let message = self.message_at(waiting.message_seq)?;
        let mut facts = self.live.as_ref().map(LiveTurn::facts).unwrap_or_default();
        facts.trace_id = message.trace_id;
        facts.notes = notes_of(self.turn_notes, turn);
        let notice = ending_notice(
            turn,
            turn_name(&message.id),
            "turn-interrupted",
            clarp_kernel::agent_moves::MOVED,
            facts.trace_id.clone(),
        );
        let mut batch = self.recorder.batch();
        batch
            .command(Command::InterruptMovedRetry { turn }, now_ms)
            .map_err(JournalError::Refused)?;
        batch.item(written(&notice, now_ms)?);
        if let Some(end) = closing(&mut batch, turn, notice.id(), facts) {
            batch.item(written(&end, now_ms)?);
        }
        let effects = batch.commit()?.effects;
        self.unstored_changes = 0;
        self.held_for_an_account = false;
        self.forget_live();
        let mut out = Outputs {
            changed: Changed {
                status: true,
                conversation: true,
                queue: true,
                ..Changed::default()
            },
            ..Outputs::default()
        };
        self.carry_out(effects, &mut out, now_ms)?;
        Ok(Some(out))
    }
}
