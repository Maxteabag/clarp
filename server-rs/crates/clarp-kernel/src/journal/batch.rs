//! Atomic transaction batches ([`Batch`]) written in one append to an agent's log.

use clarp_ports::log::{AgentLog, Kinds, NewItem, Seq};

use super::{
    Batch, Committed, JournalError, SpoolCursor, event_item, kind, later_rows, sent, turn_sessions,
};
use crate::agent::{Agent, AgentEvent, Command, Effect, Refusal};
use crate::turn::{Origin, Turn, TurnEvent, TurnId};

impl Batch<'_> {
    /// Decides a command against the agent as this batch has moved it, and adds its events.
    /// A command the agent refuses adds nothing: the refusal is returned and the batch stands.
    pub fn command(&mut self, command: Command, now_ms: i64) -> Result<(), Refusal> {
        let team_prompt = self.team_prompt_key(&command);
        let decision =
            self.work
                .decide_with_transit_hold(command, now_ms, self.recorder.transit_held)?;
        if let Some(key) = &team_prompt {
            self.team_prompt_read(key, now_ms);
        }
        for event in decision.events {
            match event_item(&event, now_ms) {
                Ok(item) => {
                    if matches!(event, AgentEvent::StartedAgain { .. }) {
                        self.started_again = Some(self.items.len());
                    }
                    self.items.push(item);
                    // Its position once the batch is written: the next ones after the log's last.
                    self.work
                        .at(self.recorder.last_seq + self.items.len() as Seq);
                }
                Err(error) => {
                    self.failed.get_or_insert(error);
                }
            }
            // Decided on this very state a moment ago: if it does not apply, the state machine
            // is wrong, and the batch must not be written.
            if let Err(transition) = self.work.apply(&event) {
                self.failed
                    .get_or_insert(JournalError::Illegal { seq: 0, transition });
            }
            if let Some(turn) = turn_sessions::affected(&event) {
                self.turn_bindings
                    .push((turn, self.work.backend_session().map(str::to_owned)));
            }
            // A message read into a running turn enters where it is read: right after the read,
            // which the conversation finds it by.
            if let AgentEvent::JoinRead { turn, .. } = &event
                && let Some(join) = self.work.joins().get(turn)
            {
                self.enter(*turn, join.message_seq, now_ms, false);
            }
            self.events.push(event);
        }
        // A turn that starts brings its message in after the rest of the batch.
        for effect in &decision.effects {
            if let Effect::StartTurn { turn, message_seq } = effect {
                self.enter(*turn, *message_seq, now_ms, true);
            }
        }
        self.effects.extend(decision.effects);
        Ok(())
    }

    /// Enter a queued message at its own turn's start or at Claude's read of a follow-up.
    /// A message that waited for its own turn keeps its original send time. `last`: its rows
    /// are written after the rest of the batch ([`Batch::entered`]).
    fn enter(&mut self, turn: TurnId, message_seq: Seq, now_ms: i64, last: bool) {
        if matches!(self.work.live(), Some(Turn::Starting(started)) if started.id == turn && started.origin == Origin::NativeGoal)
        {
            return;
        }
        // Work held before it reached the tool already entered the conversation on its
        // original start. Its message_seq may still point at the original WAITING item.
        if matches!(self.work.live(), Some(Turn::Starting(started)) if started.id == turn && started.attempt > 1)
        {
            return;
        }
        if message_seq > self.recorder.last_seq {
            // The message was written in this batch. If the turn went through the queue,
            // count its conversation row separately from joining and starting, as Python does.
            if self.work.live_from_queue() && self.work.live().is_some_and(|live| live.id() == turn)
            {
                self.queue_shown(turn, now_ms);
            }
            return;
        }
        let waiting = self.recorder.log.read_after(
            message_seq.saturating_sub(1),
            Kinds::only(kind::WAITING),
            1,
        );
        match waiting {
            Ok(found) => {
                if let Some(stored) = found.into_iter().find(|item| item.seq == message_seq) {
                    // A message a turn gave back to the queue (`Agent::give_back`) is in the
                    // conversation already: the turn that takes it again writes no second row.
                    let entered = stored.key.as_deref().map(|key| self.recorder.log.find(key));
                    match entered {
                        Some(Ok(Some(row))) if row.kind == kind::MESSAGE => return,
                        Some(Err(error)) => {
                            self.failed.get_or_insert(error.into());
                            return;
                        }
                        _ => {}
                    }
                    let steered = self
                        .work
                        .joins()
                        .get(&turn)
                        .is_some_and(|join| !join.join.together);
                    // The queue record keeps the send time. A steer enters at its read. A
                    // message taken into a turn's prompt is told as one whose own turn
                    // started: it waited until then.
                    let body = if steered {
                        stored.body
                    } else {
                        let sent_at = self
                            .recorder
                            .agent
                            .waiting()
                            .find(|queued| queued.id == turn);
                        let sent_at = sent_at.map_or(stored.ts_ms, |queued| queued.accepted_at_ms);
                        sent(stored.body, sent_at)
                    };
                    let mut item = NewItem::new(kind::MESSAGE, now_ms, body).in_turn(turn.0);
                    item.key = stored.key;
                    if last {
                        self.entered.push(
                            NewItem::new(kind::QUEUE_SHOWN, now_ms, Vec::new()).in_turn(turn.0),
                        );
                        self.work.queue_item_shown();
                        self.entered.push(item);
                    } else {
                        self.queue_shown(turn, now_ms);
                        self.items.push(item);
                    }
                }
            }
            Err(error) => {
                self.failed.get_or_insert(error.into());
            }
        }
    }

    fn queue_shown(&mut self, turn: TurnId, now_ms: i64) {
        self.items
            .push(NewItem::new(kind::QUEUE_SHOWN, now_ms, Vec::new()).in_turn(turn.0));
        self.work.queue_item_shown();
    }

    /// Adds an item that is not an event, such as a piece of the conversation. Returns its place
    /// in the batch, for [`Committed::seq_of`].
    pub fn item(&mut self, item: NewItem) -> usize {
        self.items.push(item);
        self.items.len() - 1
    }

    /// Records that everything before `offset` in the turn's spool is in the log with this batch.
    pub fn cursor(&mut self, turn: TurnId, offset: u64, now_ms: i64) {
        let cursor = SpoolCursor { turn, offset };
        match serde_json::to_vec(&cursor) {
            Ok(body) => {
                self.items
                    .push(NewItem::new(kind::SPOOL_CURSOR, now_ms, body).in_turn(turn.0));
                self.cursor = Some(cursor);
            }
            Err(error) => {
                self.failed
                    .get_or_insert(JournalError::Encode(error.to_string()));
            }
        }
    }

    pub fn is_empty(&self) -> bool {
        self.items.is_empty() && self.entered.is_empty()
    }

    /// The agent as it will be once this batch is in the log.
    pub fn agent(&self) -> &Agent {
        &self.work
    }

    /// Read messages from the committed portion of the transaction.
    pub fn log(&self) -> &dyn AgentLog {
        self.recorder.log()
    }

    pub fn queue_depths(&self) -> (usize, usize) {
        self.recorder
            .count_waiting(self.work.waiting().filter(|queued| {
                !queued.returning_to_tool() && !self.recorder.shown_waiting.contains(&queued.id)
            }))
    }

    /// Writes everything in one append, then changes the state.
    pub fn commit(mut self) -> Result<Committed, JournalError> {
        if let Some(error) = self.failed {
            return Err(error);
        }
        self.items.append(&mut self.entered);
        if self.items.is_empty() {
            return Ok(Committed::default());
        }
        self.recorder.row_ts = later_rows(
            &mut self.items,
            self.recorder.row_ts,
            self.recorder.log.as_ref(),
        )?;
        let last_seq = self.recorder.log.append(&self.items)?;
        // The items are durable. From here the state follows them.
        let first_seq = last_seq + 1 - self.items.len() as Seq;
        if let Some(newest) = self
            .items
            .iter()
            .rposition(|item| kind::CONVERSATION.has(item.kind))
        {
            self.recorder.conversation_seq = first_seq + newest as Seq;
        }
        if let Some(at) = self.started_again {
            self.recorder.floor = first_seq + at as Seq;
        }
        self.recorder.last_seq = last_seq;
        if let Some(last) = self
            .items
            .iter()
            .rposition(|item| item.kind == kind::TEAM_EFFECT)
        {
            self.recorder.team_effect_seq = first_seq + last as Seq;
        }
        self.recorder.agent = self.work;
        for event in &self.events {
            self.recorder.experience.observe(event);
            if let AgentEvent::Turn {
                turn,
                change: TurnEvent::Started { .. } | TurnEvent::Settled { .. },
            }
            | AgentEvent::JoinRead { turn, .. } = event
            {
                self.recorder.shown_waiting.remove(turn);
                self.recorder.waiting_answers.remove(turn);
            }
        }
        for (turn, session) in self.turn_bindings {
            self.recorder.turn_sessions.set(turn, session.as_deref());
        }
        if let Some(cursor) = self.cursor {
            self.recorder.cursor = Some(cursor);
        }
        Ok(Committed {
            first_seq,
            last_seq,
            events: self.events,
            effects: self.effects,
        })
    }
}
