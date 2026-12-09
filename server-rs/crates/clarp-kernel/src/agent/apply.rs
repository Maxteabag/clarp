//! Event application and turn state-machine transitions for [`Agent`].

use crate::control::Control;
use crate::steering::{FollowUp, Gathered, Stage};
use crate::turn::{
    Activity, Admission, COMPACTION, IllegalTransition, Origin, Outcome, Settled, Turn, TurnEvent,
    TurnId,
};

use super::types::gives_back;
use super::{Agent, AgentEvent, IMPORT, Note, Rest};

impl Agent {
    /// Changes the state by one event. The only way the state changes.
    pub fn apply(&mut self, event: &AgentEvent) -> Result<(), IllegalTransition> {
        match event {
            AgentEvent::TransitCheckpointExpected { checkpoint } => {
                self.transit_checkpoint = Some(*checkpoint);
            }
            AgentEvent::MoveMarked { mark } => {
                self.moved.clone_from(mark);
                self.queue_revision += 1;
            }
            AgentEvent::HeldUnsentForMove { turn } => {
                let held = self.unsent(*turn).ok_or(IllegalTransition {
                    turn: *turn,
                    state: "may have reached the tool",
                    event: "held-unsent-for-move",
                })?;
                if self.live_user_word {
                    self.held_user_word.insert(*turn);
                }
                self.live = None;
                self.live_from_queue = false;
                self.live_takeover = None;
                self.live_resumed_session = false;
                self.stopping = None;
                self.stopping_since_ms = None;
                self.selected_takeover = None;
                self.joins.clear();
                self.carried_joins.clear();
                self.mailbox.push_front(held);
                self.waited.insert(*turn);
                self.queue_revision += 1;
            }
            AgentEvent::Joined { turn, join } => {
                let invalid = IllegalTransition {
                    turn: *turn,
                    state: "unavailable",
                    event: "joined",
                };
                if !self.can_join(*turn, join) {
                    return Err(invalid);
                }
                let waiting = self
                    .mailbox
                    .iter()
                    .find(|waiting| waiting.id == *turn)
                    .ok_or(invalid)?;
                self.joins.insert(
                    *turn,
                    FollowUp {
                        join: join.clone(),
                        message_seq: waiting.message_seq,
                        stage: Stage::Pending,
                    },
                );
            }
            AgentEvent::JoinRead { turn, at_ms } => {
                let invalid = IllegalTransition {
                    turn: *turn,
                    state: "unavailable",
                    event: "join-read",
                };
                let position = self
                    .mailbox
                    .iter()
                    .position(|waiting| waiting.id == *turn)
                    .ok_or_else(|| invalid.clone())?;
                let join = self
                    .joins
                    .get_mut(turn)
                    .filter(|join| join.stage == Stage::Pending)
                    .ok_or(invalid)?;
                join.stage = Stage::Read(*at_ms);
                if join.join.together {
                    let waiting = &self.mailbox[position];
                    self.gathered
                        .entry(join.join.into)
                        .or_default()
                        .push(Gathered {
                            turn: *turn,
                            message_seq: join.message_seq,
                            origin: waiting.origin.clone(),
                            accepted_at_ms: waiting.accepted_at_ms,
                            given_back: waiting.given_back,
                        });
                }
                self.mailbox.remove(position);
                self.unheld.remove(turn);
                self.stop_released.remove(turn);
                self.held_user_word.remove(turn);
                if self.waited.remove(turn) {
                    self.queue_revision += 1;
                }
                self.deliveries
                    .hand(turn.0, crate::delivery::revision(self.at, 0), *at_ms);
                self.deliveries.launch(turn.0);
            }
            AgentEvent::JoinSettled { turn } => {
                let join = self
                    .joins
                    .get_mut(turn)
                    .filter(|join| join.stage.read_at().is_some())
                    .ok_or(IllegalTransition {
                        turn: *turn,
                        state: "unread",
                        event: "join-settled",
                    })?;
                join.stage = Stage::Settled;
                self.deliveries.over(turn.0);
                self.settled += 1;
            }
            AgentEvent::Paused {
                by,
                verified,
                reason,
                at_ms,
            } => {
                // A Stop is a state of its own: a note left before it is no longer the latest.
                self.note = None;
                // Only the user's Stop withdraws the user's sends not yet launched, and moves the
                // generation a send is shown stopped by; an agent's own verified Stop does not.
                let control = crate::control::Control {
                    actor: by.clone(),
                    verified: *verified,
                    reason: reason.clone(),
                };
                if control.is_the_users() {
                    self.user_stop_generation += 1;
                    self.deliveries.fence(self.at, *at_ms);
                }
                self.stop_generation += 1;
                let relaunch = control.is_relaunch();
                if !self.paused || (!relaunch && !self.unheld.is_empty()) {
                    self.queue_revision += 1;
                }
                self.paused = true;
                // The old importer recorded this same hold after writing the history.
                self.import_held |= self.arrived && by == IMPORT && !verified && reason.is_empty();
                if !relaunch {
                    self.user_stop_floor = (by == crate::control::USER).then_some(self.next_turn);
                }
                self.unheld.clear();
                self.stop_released.clear();
                // A Stop after a take-over holds the message that took over with the rest.
                self.taking_over = None;
            }
            AgentEvent::StopReleasedWaiting { turns } => {
                self.unheld.extend(turns);
                self.stop_released.extend(turns);
            }
            AgentEvent::Resumed { .. } => {
                self.paused = false;
                self.import_held = false;
                self.user_stop_floor = None;
                self.unheld.clear();
                self.queue_revision += 1;
            }
            AgentEvent::Reworded {
                turn, message_seq, ..
            } => {
                let waiting = self.mailbox.iter_mut().find(|queued| queued.id == *turn);
                let Some(queued) = waiting else {
                    return Err(IllegalTransition {
                        turn: *turn,
                        state: "not waiting",
                        event: "reworded",
                    });
                };
                queued.message_seq = *message_seq;
                // What waits changed: a client that orders queue news by the revision asks again.
                self.queue_revision += 1;
            }
            AgentEvent::SentNow { turn, by, .. } => {
                let Some(at) = self.mailbox.iter().position(|queued| queued.id == *turn) else {
                    return Err(IllegalTransition {
                        turn: *turn,
                        state: "not waiting",
                        event: "sent-now",
                    });
                };
                // Ahead of everything that waits, and held by nothing.
                if let Some(queued) = self.mailbox.remove(at) {
                    self.mailbox.push_front(queued);
                }
                self.unheld.insert(*turn);
                // Sent by hand while a turn runs: it took that turn over (issue 867).
                if self.live.is_some() {
                    self.taking_over = Some((*turn, by.clone()));
                }
                // Taken out of its place by hand, the queue changed; and it changes once
                // more when the turn starts. The Python Host counts a message sent by hand
                // so (it is claimed, then started), and a client orders queue news by this.
                self.queue_revision += 1;
            }
            AgentEvent::StopRequested {
                turn,
                by,
                verified,
                reason,
                at_ms,
            } => {
                if self.live_id() != Some(*turn) {
                    return Err(IllegalTransition {
                        turn: *turn,
                        state: "not live",
                        event: "stop-requested",
                    });
                }
                self.stopping = Some(Control {
                    actor: by.clone(),
                    verified: *verified,
                    reason: reason.clone(),
                });
                self.stopping_since_ms = Some(*at_ms);
                self.note_turn_activity(*at_ms);
                self.note = None;
            }
            AgentEvent::Repaired {
                by,
                verified,
                reason,
                released,
                at_ms,
            } => {
                let by = Control {
                    actor: by.clone(),
                    verified: *verified,
                    reason: reason.clone(),
                };
                self.note = Some(Note {
                    by,
                    released: released.clone(),
                    at_ms: *at_ms,
                });
            }
            AgentEvent::Adopted {
                backend_session, ..
            } => {
                self.bind_session(backend_session.as_deref());
                self.arrived = true;
            }
            AgentEvent::TookUp {
                backend_session, ..
            } => self.bind_session(Some(backend_session)),
            AgentEvent::ChangedTool {
                from,
                backend,
                selection,
                resume,
                backend_session,
                opening,
                at_ms,
            } => {
                self.changed_at_ms = Some(*at_ms);
                self.bind_session(backend_session.as_deref());
                self.carried_from = self.backend_session.is_none().then(|| from.clone());
                self.carried_opening = opening.clone().filter(|_| self.carried_from.is_some());
                self.changed = Some((from.clone(), backend.clone(), selection.clone()));
                self.transit_attempt.clone_from(resume);
                if let Some(next) = resume
                    && let Some(Turn::Parked(waiting)) = self.live.as_mut()
                    && waiting.id == next.turn
                {
                    waiting.backend_session.clone_from(backend_session);
                }
            }
            AgentEvent::StartedAgain { .. } => {
                self.backend_session = None;
                self.carried_from = None;
                self.changed = None;
                self.transit_attempt = None;
                self.changed_at_ms = None;
                self.note = None;
                // Python counts both the pause and its release even for an idle agent.
                // For a busy agent the Host records those transitions around the relaunch.
                if !self.paused {
                    self.queue_revision += 2;
                }
            }
            AgentEvent::Labelled { text, at_ms } => {
                self.resting = Some(if text.is_empty() {
                    Rest::Idle
                } else {
                    Rest::Background
                });
                self.label.clone_from(text);
                self.label_at = (!text.is_empty()).then_some(*at_ms);
            }
            AgentEvent::Compacted { turn, said } => {
                if self.compaction_owed.as_ref().map(|owed| owed.id) != Some(*turn) {
                    return Err(IllegalTransition {
                        turn: *turn,
                        state: "no compaction owed",
                        event: "compacted",
                    });
                }
                self.compaction_owed = None;
                self.last_compaction = Some(said.clone());
            }
            AgentEvent::TakeoverOffered { .. } => {
                // An offer never changes a turn's state. Its shim releases an unconsumed
                // hold on its own, including when the Host dies between these events.
            }
            AgentEvent::TakeoverSelected { selected } => {
                if self.selected_takeover.is_some()
                    || !self.can_take_over(selected.start.from, selected.into, selected.attempt)
                {
                    return Err(IllegalTransition {
                        turn: selected.start.from,
                        state: "takeover unavailable",
                        event: "takeover-selected",
                    });
                }
                self.selected_takeover = Some(selected.clone());
            }
            AgentEvent::TakeoverCleared { from } => {
                if self
                    .selected_takeover
                    .as_ref()
                    .is_some_and(|selected| selected.start.from == *from)
                {
                    self.selected_takeover = None;
                }
            }
            AgentEvent::Turn { turn, change } => self.apply_turn(*turn, change)?,
        }
        Ok(())
    }

    fn apply_turn(&mut self, turn: TurnId, change: &TurnEvent) -> Result<(), IllegalTransition> {
        // What a turn does is a state of the agent: a note left before it is no longer the
        // latest. A message that only joins the queue changes no state.
        if !matches!(change, TurnEvent::Accepted { .. }) {
            self.note = None;
        }
        // A launch anew after a wait for an account is a launch the apps are told of.
        let for_an_account = matches!(
            &self.live,
            Some(Turn::Parked(parked)) if parked.id == turn && parked.wait.is_for_an_account()
        );
        let was_live = self.live_id() == Some(turn);
        self.move_turn(turn, change)?;
        match change {
            TurnEvent::Started { at_ms, .. }
            | TurnEvent::Moved { at_ms, .. }
            | TurnEvent::Parked { at_ms, .. }
            | TurnEvent::Retried { at_ms, .. } => self.note_turn_activity(*at_ms),
            TurnEvent::Settled { at_ms, .. } if was_live => self.note_turn_activity(*at_ms),
            _ => {}
        }
        // What a user's send is shown of its delivery (send_delivery_state): admitted with a
        // revision of this event, handed over once its tool process is being started, and over
        // when its turn ends without that.
        let revision = crate::delivery::revision(self.at, 0);
        match change {
            TurnEvent::Accepted {
                message_seq,
                origin,
                admission,
                at_ms,
                ..
            } => {
                if origin.is_user() && matches!(admission, Admission::Queue | Admission::Direct) {
                    let stops = self.user_stop_generation;
                    self.deliveries
                        .admit(turn.0, *message_seq, stops, revision, *at_ms);
                }
            }
            _ => {
                let handed = self
                    .live
                    .as_ref()
                    .is_some_and(|live| live.id() == turn && live.has_process());
                let waits = self.mailbox.iter().any(|queued| queued.id == turn);
                if handed {
                    let at_ms = change_at(change).unwrap_or_default();
                    self.deliveries.hand(turn.0, revision, at_ms);
                    let launch = matches!(change, TurnEvent::Started { .. })
                        || (matches!(change, TurnEvent::Retried { .. }) && for_an_account);
                    if launch {
                        self.deliveries.launch(turn.0);
                    }
                } else if !waits && self.live_id() != Some(turn) {
                    self.deliveries.over(turn.0);
                }
            }
        }
        Ok(())
    }

    fn move_turn(&mut self, turn: TurnId, change: &TurnEvent) -> Result<(), IllegalTransition> {
        if let TurnEvent::Accepted {
            turn: accepted,
            user_word,
            ..
        } = change
        {
            if *accepted != turn || turn.0 != self.next_turn {
                return Err(IllegalTransition {
                    turn,
                    state: "out of order",
                    event: "accepted",
                });
            }
            if let Turn::Queued(queued) = Turn::begin(change)? {
                // A hold holds what waited when it was placed, and background work that comes
                // later. What someone says after the stop is not held by it.
                let held = self.paused && queued.admission == Admission::Background;
                if self.paused && matches!(queued.admission, Admission::Queue | Admission::Later) {
                    self.unheld.insert(turn);
                }
                // Does it go through the queue? It does when it has to wait, behind a turn or
                // because of a hold: a free agent has nothing waiting that could run, so nothing
                // else can be in its way. And it does when it was left for later, whether or not
                // anything is in its way: whoever left it there is told that it joined and, in
                // the same breath, that it left to run. The Python Host counts it so, and an app
                // that orders queue news by the revision sees the same numbers from both.
                if self.live.is_some() || held || queued.admission.left_for_later() {
                    self.waited.insert(turn);
                    self.queue_revision += 1;
                }
                if queued.admission == Admission::Direct {
                    // Ahead of what waits its turn, behind the direct messages already waiting.
                    let at = self
                        .mailbox
                        .iter()
                        .position(|waiting| waiting.admission != Admission::Direct)
                        .unwrap_or(self.mailbox.len());
                    self.mailbox.insert(at, queued);
                } else if *user_word == Some(true) {
                    let at = crate::user_word::slot(self.mailbox.iter().map(|waiting| {
                        waiting.user_word || waiting.admission == Admission::Direct
                    }));
                    self.mailbox.insert(at, queued);
                } else {
                    self.mailbox.push_back(queued);
                }
            }
            self.next_turn += 1;
            return Ok(());
        }
        if self.live_id() == Some(turn) {
            if matches!(change, TurnEvent::Parked { .. } | TurnEvent::Settled { .. }) {
                self.transit_checkpoint = None;
            }
            let Some(live) = self.live.take() else {
                return Ok(());
            };
            if let TurnEvent::Bound { backend_session } = change {
                self.bind_session(Some(backend_session));
                self.refused_live_binding |= self.backend_session.is_none();
                if self.backend_session.is_some() {
                    self.carried_from = None;
                }
            }
            match live.apply(change)? {
                Turn::Settled(ended) => {
                    match &ended.outcome {
                        Outcome::Failed { .. }
                        | Outcome::Interrupted { .. }
                        | Outcome::Stopped { .. } => {
                            self.interrupted_since_ms.get_or_insert(ended.ended_at_ms);
                        }
                        Outcome::Completed => {
                            self.interrupted_since_ms = None;
                        }
                        _ => {}
                    }
                    self.joins.clear();
                    self.carried_joins.clear();
                    let gathered = self.gathered.remove(&turn).unwrap_or_default();
                    if !self.live_worked && gives_back(&ended.outcome) {
                        self.give_back(gathered);
                    } else {
                        // What the turn took into its prompt is over with it, also where no
                        // process settled it (a turn held back for a move ends without one).
                        for gathered in gathered {
                            self.deliveries.over(gathered.turn.0);
                        }
                    }
                    self.live_worked = false;
                    let held_user_word = self.held_user_word.remove(&turn);
                    self.last_user_word =
                        std::mem::take(&mut self.live_user_word) || held_user_word;
                    self.settled += 1;
                    self.stopping = None;
                    self.stopping_since_ms = None;
                    self.live_from_queue = false;
                    self.owe_compaction(&ended);
                    self.live_takeover = None;
                    self.live_resumed_session = false;
                    self.selected_takeover = None;
                    self.last = Some(ended);
                }
                next => {
                    if matches!(
                        change,
                        TurnEvent::Moved {
                            activity: Activity::Waiting,
                            ..
                        }
                    ) {
                        self.interrupted_since_ms = None;
                    }
                    if matches!(
                        change,
                        TurnEvent::Moved {
                            activity: Activity::Responding | Activity::Tool { .. },
                            ..
                        }
                    ) {
                        self.live_worked = true;
                    }
                    if let Turn::Parked(parked) = &next {
                        if self.live_from_queue
                            && !parked.ran
                            && matches!(change, TurnEvent::Parked { kind, .. } if kind == crate::failures::NOT_STARTED)
                        {
                            self.handoff_launch_failures =
                                self.handoff_launch_failures.saturating_add(1);
                        }
                        for follow in self.joins.values() {
                            if matches!(
                                follow.stage,
                                crate::steering::Stage::Read { .. }
                                    | crate::steering::Stage::Settled
                            ) && !self.carried_joins.contains(&follow.message_seq)
                            {
                                self.carried_joins.push(follow.message_seq);
                            }
                        }
                        self.joins.clear();
                    }
                    self.live = Some(next);
                }
            }
            return Ok(());
        }
        let Some(index) = self.mailbox.iter().position(|queued| queued.id == turn) else {
            return Err(IllegalTransition {
                turn,
                state: "unknown",
                event: "turn",
            });
        };
        // A waiting turn starts only when nothing is live, and only when it is the next to run.
        let starting = matches!(change, TurnEvent::Started { .. });
        let next = self.next_to_run().map(|queued| queued.id);
        if starting && (self.live.is_some() || next != Some(turn)) {
            return Err(IllegalTransition {
                turn,
                state: "waiting behind another",
                event: "started",
            });
        }
        let Some(queued) = self.mailbox.remove(index) else {
            return Ok(());
        };
        let waited = self.waited.remove(&turn);
        if waited {
            self.queue_revision += 1;
        }
        self.unheld.remove(&turn);
        self.stop_released.remove(&turn);
        if self.taking_over.as_ref().is_some_and(|(id, _)| *id == turn) {
            self.taking_over = None;
        }
        let user_word = queued.user_word;
        match Turn::Queued(queued).apply(change)? {
            Turn::Settled(ended) => {
                self.held_user_word.remove(&turn);
                for gathered in self.gathered.remove(&turn).unwrap_or_default() {
                    self.deliveries.over(gathered.turn.0);
                }
                self.settled += 1;
                self.owe_compaction(&ended);
            }
            next => {
                if let TurnEvent::Started { at_ms, takeover } = change {
                    self.live_resumed_session = self.backend_session.is_some();
                    self.live_worked = false;
                    self.live_user_word = user_word;
                    self.live_takeover.clone_from(takeover);
                    if let Some(start) = takeover {
                        self.bind_session(Some(&start.session));
                    }
                    self.latest_turn_start =
                        Some(self.latest_turn_start.map_or(*at_ms, |old| old.max(*at_ms)));
                }
                self.live = Some(next);
                self.live_from_queue = waited;
                self.handoff_launch_failures = 0;
                // A turn runs: what the agent rested in before is over.
                self.resting = None;
            }
        }
        Ok(())
    }

    /// A turn ended: if it was the user's compaction, what it did is owed. Only that turn, and
    /// never a compaction the tool made by itself within another turn.
    fn owe_compaction(&mut self, ended: &Settled) {
        if matches!(&ended.origin, Origin::Trigger { name } if name == COMPACTION) {
            self.compaction_owed = Some(ended.clone());
        }
    }
}

/// When a turn's change happened, where it says.
fn change_at(change: &TurnEvent) -> Option<i64> {
    match change {
        TurnEvent::Accepted { at_ms, .. }
        | TurnEvent::Started { at_ms, .. }
        | TurnEvent::Moved { at_ms, .. }
        | TurnEvent::Parked { at_ms, .. }
        | TurnEvent::Retried { at_ms, .. }
        | TurnEvent::Settled { at_ms, .. } => Some(*at_ms),
        TurnEvent::Bound { .. } => None,
    }
}
