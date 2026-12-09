//! Actor status, history, turn fate, queue, and delivery queries.

use super::*;

impl Actor {
    pub fn status(&self) -> Status {
        let agent = self.recorder.agent();
        let stopping = agent.stopping().is_some();
        let (message_id, client_id, trace_id, tools) = match &self.live {
            Some(live) => (
                live.message_id.clone(),
                live.client_id.clone(),
                live.trace_id.clone(),
                live.tools.clone(),
            ),
            None => (String::new(), String::new(), None, Vec::new()),
        };
        let from_queue = agent.live_from_queue();
        let live = match agent.live() {
            Some(Turn::Starting(turn)) => Some(LiveStatus {
                turn: turn.id,
                message_id,
                client_id,
                trace_id,
                origin: turn.origin.clone(),
                from_queue,
                starting: true,
                activity: Activity::Thinking,
                started_at_ms: turn.started_at_ms,
                moved_at_ms: turn.moved_at_ms,
                tool_count: turn.tool_count,
                tools,
                stopping,
                parked: None,
                handoff_retry: None,
                held_for_an_account: self.held_for_an_account,
                waits_for_its_model: self.model_waited_for(),
                failed_attempts: turn.attempt.saturating_sub(1),
                waits_for_the_network: false,
                network_retry_at_ms: None,
            }),
            Some(Turn::Running(turn)) => Some(LiveStatus {
                turn: turn.id,
                message_id,
                client_id,
                trace_id,
                origin: turn.origin.clone(),
                from_queue,
                starting: false,
                activity: turn.activity.clone(),
                started_at_ms: turn.started_at_ms,
                moved_at_ms: turn.moved_at_ms,
                tool_count: turn.tool_count,
                tools,
                stopping,
                parked: None,
                handoff_retry: None,
                held_for_an_account: false,
                waits_for_its_model: None,
                failed_attempts: turn.attempt.saturating_sub(1),
                waits_for_the_network: false,
                network_retry_at_ms: None,
            }),
            // Between two attempts no tool works: the turn is as busy as one that thinks.
            Some(Turn::Parked(turn)) => Some(LiveStatus {
                turn: turn.id,
                message_id,
                client_id,
                trace_id,
                origin: turn.origin.clone(),
                from_queue,
                starting: false,
                activity: Activity::Thinking,
                started_at_ms: turn.started_at_ms,
                // Waiting began when it parked: the time never goes back to its start.
                moved_at_ms: turn.since_ms,
                tool_count: turn.tool_count,
                tools: Vec::new(),
                stopping,
                parked: Some(turn.clone()),
                handoff_retry: agent
                    .handoff_launch_failures()
                    .filter(|_| self.refused_launch(turn)),
                held_for_an_account: false,
                waits_for_its_model: self.model_waited_for(),
                failed_attempts: turn.attempts,
                waits_for_the_network: self.network_gone(),
                network_retry_at_ms: self.network_of(turn).and_then(|watch| match watch.next {
                    NetworkStep::Retry(at) => Some(at),
                    _ => None,
                }),
            }),
            _ => None,
        };
        let (queue_depth, listed_queue_depth) = self.recorder.queue_depths();
        Status {
            moved: agent.moved().cloned(),
            live,
            last: agent.last().cloned(),
            interrupted_since_ms: agent.interrupted_since_ms(),
            waiting: agent.waiting().map(|queued| queued.id).collect(),
            queue_depth,
            listed_queue_depth,
            paused: agent.is_paused(),
            queue_revision: agent.queue_revision(),
            stop_generation: agent.stop_generation(),
            head_revision: self.head_revision(),
            backend_session: agent.backend_session().map(str::to_string),
            label: agent.label().to_string(),
            label_at_ms: agent.label_at(),
            resting: agent.resting(),
            context_tokens: self.remembered.context_tokens,
            last_compaction: agent.last_compaction().cloned(),
            completed_at_ms: self.remembered.completed_at_ms,
            answered_by: self.remembered.answered_by.clone(),
            arrived: agent.arrived(),
            note: agent.note().cloned(),
        }
    }

    /// What the last turns' ends in the log say for the agent's row: of each thing, the
    /// newest word.
    pub(super) fn remembered_in_log(&self) -> Result<Remembered, ActorError> {
        let mut kept = Remembered::default();
        let Some(last) = self.recorder.agent().last() else {
            return Ok(kept);
        };
        // From the newest end back: an older one only fills what the newer ones left open.
        let floor = self.recorder.floor();
        // What a turn that ended before the agent changed its tool said of its conversation
        // was said of the tool it left.
        let changed_at = self.recorder.agent().changed_at_ms();
        for turn in (1..=last.id.0).rev().take(CONTEXT_LOOKBACK) {
            let stored = self.recorder.log().find(&format!("t-{turn}"))?;
            // A turn that ended before the agent was started again says when a turn last
            // ran to its end, and nothing of the conversation there is now.
            let earlier = stored.is_some_and(|stored| stored.seq <= floor);
            let mut before_the_change = false;
            if let Some(end) = self.turn_end(turn)? {
                let mut older = Remembered::default();
                older.take(&end);
                kept.completed_at_ms = kept.completed_at_ms.or(older.completed_at_ms);
                before_the_change = changed_at.is_some_and(|at| end.ended_at_ms <= at);
                if !earlier && !before_the_change {
                    kept.context_tokens = kept.context_tokens.or(older.context_tokens);
                    kept.answered_by = kept.answered_by.or(older.answered_by);
                }
            }
            if kept.is_whole() || ((earlier || before_the_change) && kept.completed_at_ms.is_some())
            {
                break;
            }
        }
        Ok(kept)
    }

    /// What the tool's conversation had taken before a turn, where the tool tells running
    /// totals: nothing where the conversation begins with the turn (the agent has no session
    /// of its tool yet), what was told at the end of the newest turn before it that told a
    /// total, where that was the same conversation, and otherwise not known: a session that
    /// was taken up, or one from before totals were kept. No further back than twenty turns.
    pub(super) fn total_before(&self, turn: TurnId) -> Result<Option<(u64, u64)>, ActorError> {
        let Some(session) = self.recorder.agent().backend_session() else {
            return Ok(Some((0, 0)));
        };
        for earlier in (turn.0.saturating_sub(20).max(1)..turn.0).rev() {
            if let Some(total) = self.turn_end(earlier)?.and_then(|end| end.total) {
                let same = total.session == session;
                return Ok(same.then_some((total.tokens_in, total.tokens_out)));
            }
        }
        Ok(None)
    }

    /// What the tool's conversation had cost before a turn, where the tool tells what it has
    /// cost so far: nothing where the conversation begins with the turn (the agent has no
    /// session of its tool yet), what was told at the end of the newest turn before it that
    /// told it, where that was the same conversation, and otherwise not known. No further
    /// back than twenty turns.
    pub(super) fn cost_before(&self, turn: TurnId) -> Result<Option<u64>, ActorError> {
        let Some(session) = self.recorder.agent().backend_session() else {
            return Ok(Some(0));
        };
        for earlier in (turn.0.saturating_sub(20).max(1)..turn.0).rev() {
            if let Some(told) = self.turn_end(earlier)?.and_then(|end| end.cost_so_far) {
                return Ok((told.session == session).then_some(told.micros));
            }
        }
        Ok(None)
    }

    /// How the last turn that held the agent ended, with what its tool said of itself.
    pub fn last_end(&self) -> Result<Option<TurnEnd>, ActorError> {
        match self.recorder.agent().last() {
            Some(last) => self.turn_end(last.id.0),
            None => Ok(None),
        }
    }

    /// How the turn that answered the message with this id ended, once it has.
    pub fn end_of(&self, message_id: &str) -> Result<Option<TurnEnd>, ActorError> {
        let message = self.recorder.log().find(message_id)?;
        match message.and_then(|message| message.turn) {
            Some(turn) => self.turn_end(turn),
            None => Ok(None),
        }
    }

    pub fn opening_row(&self, id: &str) -> Result<serde_json::Value, ActorError> {
        use serde_json::{Value, json};
        let (filed, _) = Message::filed(id);
        let Some(item) = self.recorder.log().find(&filed)? else {
            return Ok(Value::Null);
        };
        let Some(turn) = item.turn else {
            return Ok(Value::Null);
        };
        let raw: Value =
            serde_json::from_slice(&item.body).map_err(|e| ActorError::Corrupt(e.to_string()))?;
        let message = self.message_at(item.seq)?;
        let foreign = !message.unminted
            || !matches!(&message.origin,Origin::Trigger{name} if name=="automation");
        let status = match self.fate_of(&filed)? {
            TurnFate::Unknown => return Ok(Value::Null),
            TurnFate::Waits => "queued",
            // The Host can have selected the turn while its launch gate is
            // still waiting. Only an opening marked started owns that launch.
            TurnFate::Runs => "claimed",
            TurnFate::Ended { .. } => "ended",
            TurnFate::Gone => "withdrawn",
        };
        Ok(
            json!({"reservation":raw["_call_opening"],"status":status,"trace_id":message.trace_id,"foreign":foreign,"turn":turn,"claimed_at":Value::Null}),
        )
    }

    /// What became of the turn that answers the message with this id: for whoever handed
    /// the agent that message and follows what comes of it.
    pub fn fate_of(&self, message_id: &str) -> Result<TurnFate, ActorError> {
        let message = self.recorder.log().find(message_id)?;
        let Some(turn) = message.and_then(|message| message.turn) else {
            return Ok(TurnFate::Unknown);
        };
        if let Some(end) = self.turn_end(turn)? {
            // What it left: the answer, in the row that closed it; of a turn that did not
            // finish, the row under its message that says why, where there is one.
            let left = if end.status == "completed" {
                end.closes.clone()
            } else {
                format!("marker-{message_id}")
            };
            let left = self.recorder.log().find(&left)?;
            let text = match left.as_ref().map(Entry::from_item) {
                Some(Ok(Some(Entry::Reply(reply)))) => reply.text,
                Some(Ok(Some(Entry::Notice(notice)))) => notice.text,
                _ => String::new(),
            };
            return Ok(TurnFate::Ended {
                status: end.status,
                closes: end.closes,
                text,
                ended_at_ms: end.ended_at_ms,
            });
        }
        let agent = self.recorder.agent();
        if agent.live().is_some_and(|live| live.id().0 == turn) {
            return Ok(TurnFate::Runs);
        }
        let waits = agent.waiting().any(|queued| queued.id.0 == turn);
        Ok(if waits {
            TurnFate::Waits
        } else {
            TurnFate::Gone
        })
    }

    /// Non-delivery of a peer request, proved by a failed launch and the original sender.
    pub fn unrun_request(
        &self,
        message_id: &str,
        requester: &str,
    ) -> Result<Option<String>, ActorError> {
        let log = self.recorder.log();
        let Some(item) = log.find(message_id)? else {
            return Ok(None);
        };
        let Some(turn) = item.turn else {
            return Ok(None);
        };
        let Some(end) = self.turn_end(turn)? else {
            return Ok(None);
        };
        if end.status != "failed" || end.never_ran == Some(false) {
            return Ok(None);
        }
        let message = self.message_at(item.seq)?;
        if message
            .sender
            .is_none_or(|sender| sender.agent_id != requester)
        {
            return Ok(None);
        }
        let marker = log.find(&format!("marker-{message_id}"))?;
        let notice = marker
            .as_ref()
            .and_then(|item| match Entry::from_item(item) {
                Ok(Some(Entry::Notice(notice)))
                    if notice.turn == Some(turn)
                        && notice.text.starts_with(launch_refused::NEVER_RUN) =>
                {
                    Some(notice.text)
                }
                _ => None,
            });
        // Older ends have the refusal notice but no saved launch evidence. The
        // journal can tell whether any attempt had actually run before that refusal.
        let proved = match (end.never_ran, marker) {
            (Some(proved), _) => proved,
            (None, Some(marker)) if notice.is_some() => {
                self.recorder.never_ran_before(turn, marker.seq)?
            }
            _ => false,
        };
        if !proved {
            return Ok(None);
        }
        Ok(
            clarp_kernel::requests::unrun_reason(&end.status, false, notice.as_deref())
                .map(str::to_owned),
        )
    }

    /// Where one of the agent's turns stands, by its number: what tells whether a token given
    /// to that turn still names the agent. Two keyed reads, never a scan: the turn that runs,
    /// and the row that ended this one.
    pub fn standing_of(&self, turn: u64) -> Result<Standing, ActorError> {
        let live = self.recorder.agent().live().map(|live| live.id().0);
        if live == Some(turn) {
            return Ok(Standing::Live);
        }
        Ok(match self.turn_end(turn)? {
            Some(end) => Standing::Ended {
                at_ms: end.ended_at_ms,
            },
            None => Standing::Unknown,
        })
    }

    /// Whether the turn answers another agent: that agent's id, empty for a peer Host's.
    /// `None`: the user's turn. One look by key.
    pub fn mark(&self, turn: u64) -> Result<Option<String>, ActorError> {
        conversation::mark_of(self.recorder.log(), turn)
    }

    /// How many notes the turn left after its message, read from the notes alone.
    pub(super) fn notes_since(&self, turn: TurnId, message_seq: Seq) -> Result<u32, ActorError> {
        let mut after = message_seq;
        let mut count = 0;
        loop {
            let items =
                self.recorder
                    .log()
                    .read_after(after, Kinds::only(kind::AGENT_NOTE), 256)?;
            let Some(last) = items.last() else {
                return Ok(count);
            };
            after = last.seq;
            let ours = items
                .iter()
                .filter(|item| item.turn == Some(turn.0))
                .count();
            count += u32::try_from(ours).unwrap_or(u32::MAX);
        }
    }

    /// The trace of this turn, as its rows carry it, when it is the agent's running turn now
    /// (starting, running, or between two attempts after a dropped connection, as the Python
    /// Host's release owner ruled at his merge of PR 470): `None` for a turn that does not run
    /// (one that ended, one that waits for an account, or another), and the empty text for a
    /// running turn whose message came without one.
    pub fn running_trace(&self, turn: u64) -> Result<Option<String>, ActorError> {
        let message_seq = match self.recorder.agent().live() {
            Some(Turn::Starting(live)) if live.id.0 == turn => live.message_seq,
            Some(Turn::Running(live)) if live.id.0 == turn => live.message_seq,
            // Between two attempts after one that passed (a dropped connection): the same turn
            // goes on in a moment. Not one that waits for an account: it makes no progress.
            Some(Turn::Parked(live)) if live.id.0 == turn && !live.wait.is_for_an_account() => {
                live.message_seq
            }
            // The turn of the agent's fork runs as well, beside the agent's own.
            _ => return Ok(self.fork_trace(turn)),
        };
        let message = self.message_at(message_seq)?;
        Ok(Some(message.trace_id.unwrap_or_default()))
    }

    /// What the agent last finished for one of those `asked_by` names (by the contract's
    /// word for who began a turn), when none of them wrote to it since: the message that
    /// began that turn and the row that closed it, which says how and when it ended.
    ///
    /// It is the turn that answers the newest message of one of them in the conversation,
    /// and only where that turn ran to its end with something said, no earlier than
    /// `since_ms`. A newer message of theirs that waits its turn, is being answered or was
    /// not answered to the end is what they wrote since, and then there is nothing. Nor is
    /// there anything of a conversation that ended when the agent was started again.
    pub fn last_finished_for(
        &self,
        asked_by: impl Fn(&str) -> bool,
        since_ms: i64,
    ) -> Result<Option<(Versioned, Versioned)>, ActorError> {
        // What one of them wrote and the agent has not come to yet, they wrote since.
        let mut waiting = self.recorder.agent().waiting();
        if waiting.any(|queued| asked_by(queued.origin.name())) {
            return Ok(None);
        }
        let log = self.recorder.log();
        // How the turn that answers a message ended, once it has.
        let ended = |item: &Item| match item.turn {
            Some(turn) => self.turn_end(turn),
            None => Ok(None),
        };
        let floor = self.recorder.floor();
        let mut before = Seq::MAX;
        loop {
            let page = log.read_before(before, Kinds::only(kind::MESSAGE), MESSAGES_AT_A_TIME)?;
            let Some(oldest) = page.first() else {
                return Ok(None);
            };
            before = oldest.seq;
            for item in page.iter().rev() {
                if item.seq <= floor {
                    return Ok(None);
                }
                let message: Message = serde_json::from_slice(&item.body).map_err(|error| {
                    ActorError::Corrupt(format!(
                        "the message at {} cannot be read: {error}",
                        item.seq
                    ))
                })?;
                if !asked_by(message.origin.name()) {
                    // A message enters a conversation when its turn starts, after the
                    // turn before it has ended: what stands before one that entered so
                    // long ago ended longer ago still, and need not be read.
                    if item.ts_ms < since_ms {
                        return Ok(None);
                    }
                    continue;
                }
                // A message taken into another turn's prompt is answered by that turn.
                let end = match ended(item)? {
                    Some(end) => Some(end),
                    None => match self.gathered_into(item)? {
                        Some(into) => self.turn_end(into)?,
                        None => None,
                    },
                };
                let Some(end) = end else {
                    return Ok(None);
                };
                if end.status != "completed" || end.ended_at_ms < since_ms {
                    return Ok(None);
                }
                let asked = conversation::one(log, &message.id)?;
                let answer = conversation::one(log, &end.closes)?;
                let said = |answer: &Versioned| matches!(answer.entry, Entry::Reply(_));
                return Ok(asked.zip(answer.filter(said)));
            }
        }
    }

    /// The turn a message's row was taken into with the message that turn began for: the
    /// reservation (`Join` with `together`) is written in the same append, a few events before
    /// its row (its read, and what the read did, stand between). None for every other row.
    pub(super) fn gathered_into(&self, row: &Item) -> Result<Option<u64>, ActorError> {
        let Some(turn) = row.turn else {
            return Ok(None);
        };
        let receipts =
            self.recorder
                .log()
                .read_before(row.seq, Kinds::only(kind::AGENT_EVENT), 8)?;
        Ok(receipts.iter().find_map(|receipt| {
            match serde_json::from_slice::<AgentEvent>(&receipt.body) {
                Ok(AgentEvent::Joined { turn: joined, join })
                    if joined.0 == turn && join.together =>
                {
                    Some(join.into.0)
                }
                _ => None,
            }
        }))
    }

    pub(super) fn turn_end(&self, turn: u64) -> Result<Option<TurnEnd>, ActorError> {
        let Some(stored) = self.recorder.log().find(&format!("t-{turn}"))? else {
            return Ok(None);
        };
        match Entry::from_item(&stored) {
            Ok(Some(Entry::TurnEnd(end))) => Ok(Some(end)),
            Ok(_) => Ok(None),
            Err(error) => Err(ActorError::Corrupt(format!(
                "the end of turn {turn} cannot be read: {error}"
            ))),
        }
    }

    /// Where the queue stands right now.
    pub fn queue_state(&self) -> QueueState {
        let agent = self.recorder.agent();
        let (waiting, listed) = self.recorder.queue_depths();
        QueueState {
            waiting,
            listed,
            paused: agent.is_paused(),
            revision: agent.queue_revision(),
            steerable: self.steerable && agent.live().is_some(),
        }
    }

    /// The messages that wait, in the order they will run.
    pub fn queue(&self) -> Result<Vec<Waiting>, ActorError> {
        self.recorder
            .unshown_waiting()
            .map(|queued| {
                self.queue_message(
                    queued.id,
                    queued.message_seq,
                    queued.accepted_at_ms,
                    queued.admission,
                )
            })
            .collect()
    }

    pub fn experience_window(
        &self,
        since: i64,
        now: i64,
    ) -> Result<clarp_kernel::experience::Window, ActorError> {
        Ok(self.recorder.experience_window(since, now)?)
    }

    /// The item a user can edit or withdraw while it is waiting.
    pub fn queue_item(&self, turn: TurnId) -> Result<Option<Waiting>, ActorError> {
        self.recorder
            .unshown_waiting()
            .find(|queued| queued.id == turn)
            .map(|queued| {
                self.queue_message(
                    queued.id,
                    queued.message_seq,
                    queued.accepted_at_ms,
                    queued.admission,
                )
            })
            .transpose()
    }

    pub(super) fn queue_message(
        &self,
        turn: TurnId,
        message_seq: Seq,
        accepted_at_ms: i64,
        admission: Admission,
    ) -> Result<Waiting, ActorError> {
        let agent = self.recorder.agent();
        let status = if agent.joins().contains_key(&turn) {
            // The follow-up belongs to the running turn until its echo writes the row.
            QueueItemStatus::Started
        } else if agent
            .selected_takeover()
            .is_some_and(|selected| selected.into == turn)
        {
            QueueItemStatus::Claimed
        } else {
            QueueItemStatus::Queued
        };
        let message = self.message_at(message_seq)?;
        // What a turn that runs now does not take goes with the user's other waiting messages
        // once it is over (`together`). The queue hint is for ordinary messages. A call's
        // utterances are told as read together only once the start has checked the call boundary.
        let read_together = status == QueueItemStatus::Queued
            && agent.live().is_some()
            && agent
                .waiting()
                .find(|queued| queued.id == turn)
                .is_some_and(|queued| agent.goes_together(queued))
            && !message.in_call()
            && self.mark(turn.0)?.is_none();
        Ok(Waiting {
            read_together,
            ..Waiting::from_message(&message, turn, accepted_at_ms, admission, status)
        })
    }

    /// The sender stored on the message that opened the live turn.
    pub fn live_sender_agent_id(&self, turn: TurnId) -> Option<&str> {
        self.live
            .as_ref()
            .filter(|live| live.turn == turn)?
            .sender_agent_id
            .as_deref()
    }

    /// The message a turn that ended answered.
    pub fn message_of(&self, turn: &Settled) -> Result<Message, ActorError> {
        self.message_at(turn.message_seq)
    }

    /// Whether a turn that ended carried the user's word (a front desk's relay of it): known
    /// of the last turn that ended, and false of any other.
    pub fn carried_user_word(&self, turn: &Settled) -> bool {
        let agent = self.recorder.agent();
        agent.last().is_some_and(|last| last.id == turn.id) && agent.last_carried_user_word()
    }

    /// What changed of the user sends' delivery since this was last asked: the message ids a
    /// client is told may have changed (`delivery-updated`), each once. What can change no
    /// more and is older than a week is let go.
    pub fn take_deliveries(&mut self, now_ms: i64) -> Result<Vec<String>, ActorError> {
        let changed = self.recorder.take_deliveries();
        let mut told = Vec::new();
        for send in changed {
            let turn = send.turn;
            let names = if self.deliveries.message_id(turn).is_some() {
                None
            } else {
                self.send_names(send.message_seq)?
            };
            if self.deliveries.changed(send, names)
                && let Some(id) = self.deliveries.message_id(turn)
            {
                told.push(id);
            }
        }
        // Each launch of a shown send's tool is told, as the Python Host tells it after a spawn.
        for turn in self.recorder.take_launched() {
            if let Some(id) = self.deliveries.message_id(turn) {
                told.push(id);
            }
        }
        let ledger = self.recorder.agent().deliveries();
        self.deliveries
            .forget_before(now_ms - deliveries::KEPT_FOR_MS, |turn| ledger.holds(turn));
        Ok(told)
    }

    /// The delivery fields of a `GET /log` answer: the user rows of `turns` are given theirs,
    /// and the fields of the answer are returned. Nothing of the log is read.
    pub fn delivery(
        &self,
        turns: &mut [serde_json::Value],
        query: &clarp_kernel::delivery::Query,
        scope: &clarp_kernel::delivery::Scope,
    ) -> serde_json::Map<String, serde_json::Value> {
        let agent_id = &self.profile.agent_id;
        let generation = self.recorder.agent().user_stop_generation();
        let feed = self.deliveries.feed(agent_id, generation);
        clarp_kernel::delivery::answer(&feed, scope, turns, query, |trace| {
            self.deliveries.receipt(agent_id, trace)
        })
    }

    /// How many sends' delivery the actor holds.
    pub fn held_deliveries(&self) -> usize {
        self.deliveries.len()
    }

    /// The client's id and the trace of the message a send answers; nothing for a message no
    /// app named, or the opening of a call.
    pub(super) fn send_names(&self, message_seq: Seq) -> Result<Option<(String, String)>, ActorError> {
        let message = self.message_at(message_seq)?;
        if opening_message(&message) {
            return Ok(None);
        }
        Ok(deliveries::names(
            message.told_id(),
            message.trace_id.as_deref(),
        ))
    }

    /// The message the log holds at this position.
    pub(super) fn message_at(&self, message_seq: Seq) -> Result<Message, ActorError> {
        message_at(self.recorder.log(), message_seq)
    }

    pub(super) fn drafts(&self) -> &[Draft] {
        self.live
            .as_ref()
            .map_or(&[], |live| live.drafts.as_slice())
    }
}

/// Adds to a live turn's `error` the failure as every app draws it (feature
/// `turn_error_explained`): its `reason`, `message` and `detail` stay for the apps that read
/// only them.
pub(crate) fn explain_into(
    error: &mut serde_json::Value,
    failure: &clarp_kernel::turn_error::Failure<'_>,
) {
    if let (Some(error), serde_json::Value::Object(more)) = (
        error.as_object_mut(),
        clarp_kernel::turn_error::explained(failure),
    ) {
        for (key, value) in more {
            if key != "detail" {
                error.insert(key, value);
            }
        }
    }
}

pub(super) fn message_at(log: &dyn AgentLog, message_seq: Seq) -> Result<Message, ActorError> {
    read_message_at(log, message_seq)
}

pub(super) fn read_message_at<T: serde::de::DeserializeOwned>(
    log: &dyn AgentLog,
    message_seq: Seq,
) -> Result<T, ActorError> {
    let stored = log
        .read_after(message_seq.saturating_sub(1), Kinds::ALL, 1)?
        .into_iter()
        .next()
        .filter(|item| {
            item.seq == message_seq
                && matches!(
                    item.kind,
                    kind::MESSAGE | kind::WAITING | kind::NATIVE_GOAL_ATTEMPT
                )
        })
        .ok_or_else(|| {
            ActorError::Corrupt(format!(
                "a turn answers the message at {message_seq}, and the log has none there"
            ))
        })?;
    serde_json::from_slice(&stored.body).map_err(|error| {
        ActorError::Corrupt(format!(
            "the message at {message_seq} cannot be read: {error}"
        ))
    })
}
