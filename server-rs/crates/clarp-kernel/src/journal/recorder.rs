//! Opening, replaying, querying, and mutating an agent's [`Recorder`].

use std::collections::HashSet;

use clarp_ports::log::{AgentLog, Kinds, NewItem, Seq};

use super::{
    Accepted, Batch, Incoming, JournalError, KindCursor, PAGE, Recorder, RecorderState, Reworded,
    kind, mixed_turn, turn_sessions, waiting_answer,
};
use crate::agent::{Agent, AgentEvent, Command, Effect};
use crate::conversation::Message;
use crate::turn::{Admission, Origin, Queued, Turn, TurnEvent, TurnId};

impl Recorder {
    /// Opens an agent from its log: the state is whatever its history says.
    pub fn open(log: Box<dyn AgentLog>) -> Result<Self, JournalError> {
        let last_seq = log.last_seq()?;
        if last_seq == 0 {
            return Ok(Self {
                log,
                experience: crate::experience::History::default(),
                turn_sessions: turn_sessions::TurnSessions::default(),
                agent: Agent::new(),
                transit_held: false,
                shown_waiting: HashSet::new(),
                waiting_answers: HashSet::new(),
                cursor: None,
                last_seq: 0,
                conversation_seq: 0,
                row_ts: 0,
                team_effect_seq: 0,
                floor: 0,
            });
        }
        let mut agent = Agent::new();
        let mut experience = crate::experience::History::default();
        // What changed of a send's delivery before the Host started is not told again.
        agent.deliveries_mut().folding(true);
        let mut turn_sessions = turn_sessions::TurnSessions::default();
        let mut floor = 0;
        // Only the newest spool cursor matters on open; reading it via its single-kind index
        // avoids decompressing and parsing tens of thousands of historical cursor checkpoints.
        let cursor = log
            .read_before(Seq::MAX, Kinds::only(kind::SPOOL_CURSOR), 1)?
            .pop()
            .map(|item| {
                serde_json::from_slice(&item.body).map_err(|e| JournalError::Corrupt {
                    seq: item.seq,
                    why: e.to_string(),
                })
            })
            .transpose()?;
        // Merge the four replayed machinery kinds in ascending seq order via single-kind indexed
        // reads rather than scanning the full log table.
        let mut cursors = [
            KindCursor::open(log.as_ref(), kind::AGENT_EVENT)?,
            KindCursor::open(log.as_ref(), kind::NOTE)?,
            KindCursor::open(log.as_ref(), kind::QUEUE_SHOWN)?,
            KindCursor::open(log.as_ref(), kind::TRANSIT_CHECKPOINT_INTENT)?,
        ];
        let mut apply_item = |item: clarp_ports::log::Item| -> Result<(), JournalError> {
            let corrupt = |e: serde_json::Error| JournalError::Corrupt {
                seq: item.seq,
                why: e.to_string(),
            };
            match item.kind {
                kind::AGENT_EVENT | kind::NOTE | kind::TRANSIT_CHECKPOINT_INTENT => {
                    let event: AgentEvent = serde_json::from_slice(&item.body).map_err(corrupt)?;
                    if matches!(event, AgentEvent::StartedAgain { .. }) {
                        floor = item.seq;
                    }
                    experience.observe(&event);
                    agent.at(item.seq);
                    agent
                        .apply(&event)
                        .map_err(|transition| JournalError::Illegal {
                            seq: item.seq,
                            transition,
                        })?;
                    if let Some(turn) = turn_sessions::affected(&event) {
                        turn_sessions.set(turn, agent.backend_session());
                    }
                }
                kind::QUEUE_SHOWN => agent.queue_item_shown(),
                // A kind a newer build wrote: not ours to understand, not ours to refuse.
                _ => {}
            }
            Ok(())
        };
        let active_count = cursors.iter().filter(|c| c.peek_seq().is_some()).count();
        if active_count == 1 {
            // Common fast path (99%+ of agents): only AGENT_EVENT exists, so drain pages directly
            // without per-item 4-way cursor arbitration.
            if let Some(cursor) = cursors.iter_mut().find(|c| c.peek_seq().is_some()) {
                while let Some(item) = cursor.take(log.as_ref())? {
                    apply_item(item)?;
                }
            }
        } else {
            while let Some(next_idx) = cursors
                .iter()
                .enumerate()
                .filter_map(|(idx, c)| c.peek_seq().map(|seq| (idx, seq)))
                .min_by_key(|&(_, seq)| seq)
                .map(|(idx, _)| idx)
            {
                let Some(item) = cursors[next_idx].take(log.as_ref())? else {
                    break;
                };
                apply_item(item)?;
            }
        }
        experience.shrink_to_fit();
        agent.deliveries_mut().folding(false);
        let conversation_seq = log
            .read_before(Seq::MAX, kind::CONVERSATION, 1)?
            .last()
            .map_or(0, |item| item.seq);
        let row_ts = log
            .read_before(Seq::MAX, kind::ROWS, 1)?
            .last()
            .map_or(0, |item| item.ts_ms);
        let team_effect_seq = log
            .read_before(Seq::MAX, Kinds::only(kind::TEAM_EFFECT), 1)?
            .last()
            .map_or(0, |item| item.seq);
        let mut shown_waiting = HashSet::new();
        let mut waiting_answers = HashSet::new();
        for queued in agent.waiting() {
            let items = log.read_after(
                queued.message_seq.saturating_sub(1),
                Kinds::range(kind::WAITING, kind::MESSAGE),
                1,
            )?;
            if let Some(item) = items.first().filter(|item| item.seq == queued.message_seq) {
                if item.kind == kind::MESSAGE {
                    shown_waiting.insert(queued.id);
                } else if item.kind == kind::WAITING
                    && waiting_answer(item.key.as_deref(), &item.body)
                {
                    waiting_answers.insert(queued.id);
                }
            }
        }
        Ok(Self {
            log,
            experience,
            turn_sessions,
            agent,
            transit_held: false,
            shown_waiting,
            waiting_answers,
            cursor,
            last_seq,
            conversation_seq,
            row_ts,
            team_effect_seq,
            floor,
        })
    }

    /// Snapshots the replayed journal state so a writable open at the same log tail
    /// can reuse it without scanning the log a second time.
    pub fn snapshot_state(&self) -> RecorderState {
        RecorderState {
            experience: self.experience.clone(),
            turn_sessions: self.turn_sessions.clone(),
            agent: self.agent.clone(),
            shown_waiting: self.shown_waiting.clone(),
            waiting_answers: self.waiting_answers.clone(),
            cursor: self.cursor,
            last_seq: self.last_seq,
            conversation_seq: self.conversation_seq,
            row_ts: self.row_ts,
            team_effect_seq: self.team_effect_seq,
            floor: self.floor,
        }
    }

    /// Reconstructs a recorder from a previously replayed [`RecorderState`] paired with
    /// a log positioned at the same tail.
    pub fn from_state(log: Box<dyn AgentLog>, state: RecorderState) -> Self {
        Self {
            log,
            experience: state.experience,
            turn_sessions: state.turn_sessions,
            agent: state.agent,
            transit_held: false,
            shown_waiting: state.shown_waiting,
            waiting_answers: state.waiting_answers,
            cursor: state.cursor,
            last_seq: state.last_seq,
            conversation_seq: state.conversation_seq,
            row_ts: state.row_ts,
            team_effect_seq: state.team_effect_seq,
            floor: state.floor,
        }
    }

    /// Native session of this particular turn, as its own log last bound it.
    pub fn turn_session(&self, turn: u64) -> Option<&str> {
        self.turn_sessions.get(turn)
    }

    /// Run-length encoded map of turn ranges to bound native sessions, suitable for persisting
    /// lightweight dormant read metadata without replaying `AGENT_EVENT`s.
    pub fn turn_session_runs(&self) -> &std::collections::BTreeMap<u64, Option<String>> {
        self.turn_sessions.runs()
    }

    /// The launch evidence for a failed turn written before its end carried that evidence.
    /// Called only for a legacy refusal; new ends carry the result by key.
    pub fn never_ran_before(&self, turn: u64, mut before: Seq) -> Result<bool, JournalError> {
        if let Some(last) = self.agent.last().filter(|last| last.id.0 == turn) {
            return Ok(last.never_ran);
        }
        let mut events = Vec::new();
        loop {
            let page = self
                .log
                .read_before(before, Kinds::only(kind::AGENT_EVENT), PAGE)?;
            let Some(first) = page.first() else {
                return Ok(false);
            };
            before = first.seq;
            for item in page
                .into_iter()
                .rev()
                .filter(|item| item.turn == Some(turn))
            {
                let event: AgentEvent =
                    serde_json::from_slice(&item.body).map_err(|error| JournalError::Corrupt {
                        seq: item.seq,
                        why: error.to_string(),
                    })?;
                if let AgentEvent::Turn { change, .. } = event {
                    let accepted = matches!(change, TurnEvent::Accepted { .. });
                    events.push(change);
                    if accepted {
                        let replayed = Turn::replay(events.iter().rev()).map_err(|transition| {
                            JournalError::Illegal {
                                seq: item.seq,
                                transition,
                            }
                        })?;
                        return Ok(matches!(replayed, Some(Turn::Settled(end)) if end.never_ran));
                    }
                }
            }
        }
    }

    /// The position of the newest item in the log.
    pub fn last_seq(&self) -> Seq {
        self.last_seq
    }

    /// The position of the newest item of the conversation: the conversation changed last when
    /// that item was written. 0 when there is none: nothing was ever written, or nothing
    /// since the agent was started again.
    pub fn conversation_seq(&self) -> Seq {
        if self.conversation_seq > self.floor {
            self.conversation_seq
        } else {
            0
        }
    }

    /// Where the agent was last started again: its conversation, as it is read, is what
    /// was written after this position. 0: it never was.
    pub fn floor(&self) -> Seq {
        self.floor
    }

    /// Starts the agent again: its next turn begins a conversation with its tool, and its
    /// conversation, as it is read, begins anew. What waits its turn and is in the
    /// conversation already (a build before issue 491 wrote it there) is written anew, after
    /// where the old conversation ends: it is part of the new one, and its turn answers it
    /// there. What waits outside enters the new one when its turn starts. Answers how many such messages there were; `None`,
    /// with nothing changed, while a turn of the agent runs: that turn is stopped first.
    pub fn start_again(&mut self, now_ms: i64) -> Result<Option<usize>, JournalError> {
        if self.agent.live().is_some() {
            return Ok(None);
        }
        let waiting: Vec<(TurnId, Seq)> = self
            .agent
            .waiting()
            .map(|queued| (queued.id, queued.message_seq))
            .collect();
        let mut said = Vec::new();
        for (turn, message_seq) in waiting {
            let from = message_seq.saturating_sub(1);
            let kept = self.log.read_after(from, Kinds::only(kind::MESSAGE), 1)?;
            // What waits outside the conversation enters it when its turn starts.
            if let Some(stored) = kept.into_iter().find(|item| item.seq == message_seq) {
                said.push((turn, stored));
            }
        }
        // This recorder is the log's one writer: the item it writes first is the next one.
        let first = self.last_seq + 1;
        let moved = said.len();
        let mut batch = self.batch();
        batch
            .command(Command::StartAgain, now_ms)
            .map_err(JournalError::Refused)?;
        for (turn, stored) in said {
            let mut item = NewItem::new(kind::MESSAGE, stored.ts_ms, stored.body).in_turn(turn.0);
            item.key = stored.key;
            let message_seq = first + batch.item(item) as Seq;
            let anew = Command::Reword { turn, message_seq };
            batch.command(anew, now_ms).map_err(JournalError::Refused)?;
        }
        batch.commit()?;
        Ok(Some(moved))
    }

    pub fn team_effect_seq(&self) -> Seq {
        self.team_effect_seq
    }

    pub fn agent(&self) -> &Agent {
        &self.agent
    }

    pub fn hold_for_transit(&mut self, held: bool) {
        self.transit_held = held;
    }

    pub fn transit_held(&self) -> bool {
        self.transit_held
    }

    /// The public queue contains messages whose conversation row does not exist yet.
    pub fn unshown_waiting(&self) -> impl Iterator<Item = &Queued> {
        self.agent.waiting().filter(|queued| {
            !queued.returning_to_tool() && !self.shown_waiting.contains(&queued.id)
        })
    }

    /// The waiting depth for the client's queue read and its events.
    pub fn queue_depths(&self) -> (usize, usize) {
        self.count_waiting(self.unshown_waiting())
    }

    pub(super) fn count_waiting<'a>(&self, waiting: impl Iterator<Item = &'a Queued>) -> (usize, usize) {
        waiting.fold((0, 0), |(total, listed), queued| {
            let visible = !self.waiting_answers.contains(&queued.id);
            (total + 1, listed + usize::from(visible))
        })
    }

    /// What changed of the user sends' delivery since this was last asked (send_delivery_state).
    pub fn take_deliveries(&mut self) -> Vec<crate::delivery::Send> {
        self.agent.deliveries_mut().take()
    }

    /// The turns of shown sends whose tool was launched since this was last asked.
    pub fn take_launched(&mut self) -> Vec<u64> {
        self.agent.deliveries_mut().take_launched()
    }

    /// The log, for reading. Only a [`Batch`] writes to it.
    pub fn experience_window(
        &self,
        since: i64,
        now: i64,
    ) -> Result<crate::experience::Window, JournalError> {
        self.experience.window(since, now, |seq| {
            let items = self.log.read_after(seq.saturating_sub(1), Kinds::ALL, 1)?;
            let Some(item) = items.first().filter(|item| {
                item.seq == seq && matches!(item.kind, kind::MESSAGE | kind::WAITING)
            }) else {
                return Ok(false);
            };
            let message: Message =
                serde_json::from_slice(&item.body).map_err(|why| JournalError::Corrupt {
                    seq,
                    why: why.to_string(),
                })?;
            Ok(crate::experience::is_user_wait(
                &message.origin,
                message.client_id(),
                message.sender.is_some(),
            ))
        })
    }

    pub fn log(&self) -> &dyn AgentLog {
        self.log.as_ref()
    }

    pub fn log_mut(&mut self) -> &mut dyn AgentLog {
        self.log.as_mut()
    }

    /// How far into this turn's spool the log has got: 0 when none of it is in the log yet.
    pub fn spool_offset(&self, turn: TurnId) -> u64 {
        match self.cursor {
            Some(cursor) if cursor.turn == turn => cursor.offset,
            _ => 0,
        }
    }

    /// Starts a batch: things that happened together and are written together.
    pub fn batch(&mut self) -> Batch<'_> {
        Batch {
            work: self.agent.clone(),
            recorder: self,
            items: Vec::new(),
            entered: Vec::new(),
            events: Vec::new(),
            effects: Vec::new(),
            cursor: None,
            failed: None,
            started_again: None,
            turn_bindings: Vec::new(),
        }
    }

    /// Writes the words of a waiting message anew. Every message that waits does so outside the
    /// conversation, and its words can change; one that an older build wrote into the
    /// conversation while it waited was said, and stands.
    /// `rewrite` is given the message as it is kept, and answers it as it is to be kept. The
    /// message as it was stays in the log where it is, and nothing reads it there any more.
    pub fn reword(
        &mut self,
        turn: TurnId,
        rewrite: impl FnOnce(&[u8]) -> Result<Vec<u8>, JournalError>,
        now_ms: i64,
    ) -> Result<Reworded, JournalError> {
        if self.agent.joins().contains_key(&turn) {
            return Ok(Reworded::NotWaiting);
        }
        let waiting = self.agent.waiting().find(|queued| queued.id == turn);
        let Some(waiting) = waiting else {
            return Ok(Reworded::NotWaiting);
        };
        if waiting.returning_to_tool() {
            return Ok(Reworded::InConversation);
        }
        let message_seq = waiting.message_seq;
        let kept =
            self.log
                .read_after(message_seq.saturating_sub(1), Kinds::only(kind::WAITING), 1)?;
        let Some(stored) = kept.into_iter().find(|item| item.seq == message_seq) else {
            return Ok(Reworded::InConversation);
        };
        // A message a turn gave back to the queue (`Agent::give_back`) waits with its row
        // already in the conversation: new words would part the row from what the tool is
        // given. It stands as it was said, as `enter` finds it.
        if let Some(key) = stored.key.as_deref()
            && self
                .log
                .find(key)?
                .is_some_and(|row| row.kind == kind::MESSAGE)
        {
            return Ok(Reworded::InConversation);
        }
        let body = rewrite(&stored.body)?;
        // This recorder is the log's one writer: the item it writes first is the next one.
        let anew = self.last_seq + 1;
        let mut batch = self.batch();
        let mut item = NewItem::new(kind::WAITING, now_ms, body).in_turn(turn.0);
        item.key = stored.key;
        batch.item(item);
        batch
            .command(
                Command::Reword {
                    turn,
                    message_seq: anew,
                },
                now_ms,
            )
            .map_err(JournalError::Refused)?;
        batch.commit()?;
        Ok(Reworded::Done)
    }

    /// Records a command's events, then applies them. Returns the effects to carry out.
    pub fn handle(&mut self, command: Command, now_ms: i64) -> Result<Vec<Effect>, JournalError> {
        let mut batch = self.batch();
        batch
            .command(command, now_ms)
            .map_err(JournalError::Refused)?;
        Ok(batch.commit()?.effects)
    }

    /// Accepts a message that waits its turn and has no id of its own.
    pub fn accept(
        &mut self,
        body: Vec<u8>,
        origin: Origin,
        now_ms: i64,
    ) -> Result<Accepted, JournalError> {
        self.accept_message(
            Incoming {
                key: None,
                body,
                origin,
                admission: Admission::Queue,
                coordination: None,
                user_word: false,
            },
            now_ms,
        )
    }

    /// Accepts a message: the message and the turn it becomes are written in one transaction, so
    /// there is never a message without its turn or a turn without its message. A message whose
    /// id the log already holds was accepted before; it is not accepted again.
    pub fn accept_message(
        &mut self,
        message: Incoming,
        now_ms: i64,
    ) -> Result<Accepted, JournalError> {
        self.accept_message_with(message, Vec::new(), now_ms)
    }

    /// Accepts a message, and writes `with` in the same transaction: what is true only if
    /// the message was taken, and without which the message must not have been. For a message
    /// the log already holds, nothing is written.
    pub fn accept_message_with(
        &mut self,
        message: Incoming,
        with: Vec<NewItem>,
        now_ms: i64,
    ) -> Result<Accepted, JournalError> {
        if let Some(key) = &message.key
            && let Some(earlier) = self.log.find(key)?
        {
            return Ok(Accepted {
                message_seq: earlier.seq,
                turn: None,
                duplicate: true,
                entered: false,
                effects: Vec::new(),
            });
        }
        let message_seq = self.last_seq + 1;
        let turn = self.agent.next_turn();
        // A message enters the conversation when its turn starts, whoever sent it and however
        // it was admitted: at once when its turn starts at once, and otherwise in the write
        // that starts it (D14, issue 491).
        let outside = !self.agent.starts_at_once(message.admission);
        let native_goal = message.origin == Origin::NativeGoal;
        let kind = if native_goal {
            kind::NATIVE_GOAL_ATTEMPT
        } else if outside {
            kind::WAITING
        } else {
            kind::MESSAGE
        };
        let hides = kind == kind::WAITING && waiting_answer(message.key.as_deref(), &message.body);
        let mut batch = self.batch();
        let mut item = NewItem::new(kind, now_ms, message.body).in_turn(turn.0);
        item.key = message.key;
        batch.item(item);
        for item in with {
            batch.item(item);
        }
        if message.user_word && message.coordination.is_some() {
            batch.item(mixed_turn(turn.0, now_ms));
        }
        batch
            .command(
                Command::Accept {
                    message_seq,
                    origin: message.origin,
                    admission: message.admission,
                    coordination: message.coordination,
                    user_word: message.user_word,
                },
                now_ms,
            )
            .map_err(JournalError::Refused)?;
        let committed = batch.commit()?;
        if hides {
            self.waiting_answers.insert(turn);
        }
        Ok(Accepted {
            message_seq,
            turn: Some(turn),
            duplicate: false,
            entered: !outside && !native_goal,
            effects: committed.effects,
        })
    }
}
