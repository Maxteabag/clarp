//! Message ingress, notes, stop/repair, resume, and queue mutations.

use super::*;

impl Actor {
    /// Takes a message for the agent. When this returns, the message is in the log.
    pub fn send(
        &mut self,
        message: &Message,
        admission: Admission,
        now_ms: i64,
    ) -> Result<(Sent, Outputs), ActorError> {
        self.take(
            message,
            admission,
            Vec::new(),
            None,
            &Marks::default(),
            now_ms,
        )
    }

    /// Takes a message for the agent as the Host decided it at the send: another agent's
    /// (its turn is marked so, in the same item as its acceptance) or the user's, and with a
    /// trace its caller named, which must be no other message's. A send again of the same
    /// message (the same id, sender and origin) is the same message.
    pub fn send_marked(
        &mut self,
        message: &Message,
        admission: Admission,
        reservation: Option<serde_json::Value>,
        marks: &Marks,
        now_ms: i64,
    ) -> Result<Result<(Sent, Outputs), TraceTaken>, ActorError> {
        let relay = marks.user_word && marks.coordination.is_some();
        let trace_named = marks.trace_named;
        let mut with = Vec::new();
        let mut revealed = None;
        if (trace_named || relay)
            && let Some(owner) = self.trace_owner(message.trace_id.as_deref())?
            && owner != trace_owner_of(message)
        {
            // Only a verified relay can add a new message to an earlier coordination
            // trace. The trace's first message remains its owner.
            let prior = if relay {
                self.relay_trace_owner(&owner)?
            } else {
                None
            };
            if let Some((turn, first)) = prior {
                if self.recorder.log().find(&message.id)?.is_none() {
                    with = conversation::loosen_from(self.recorder.log(), turn, first, now_ms)?;
                    revealed = (!with.is_empty()).then_some(turn);
                }
            } else if trace_named {
                return Ok(Err(TraceTaken));
            }
        }
        // Show this turn for good if it cannot leave a note at acceptance, even if
        // a later key or backend change allows notes from new turns.
        let marks = Marks {
            coordination: if self.profile.hides_coordination || marks.user_word {
                marks.coordination.clone()
            } else {
                None
            },
            trace_named: marks.trace_named,
            user_word: marks.user_word,
            wait_for_turn: marks.wait_for_turn,
        };
        let (sent, mut out) = self.take(message, admission, with, reservation, &marks, now_ms)?;
        if !sent.duplicate
            && let Some(turn) = revealed
        {
            out.changed.conversation = true;
            if self.recorder.agent().live().map(Turn::id) == Some(turn) {
                self.shown_events.extend(
                    self.shown
                        .set_turn_audience(clarp_kernel::coordination::USER, now_ms),
                );
            }
        }
        Ok(Ok((sent, out)))
    }

    pub(super) fn relay_trace_owner(
        &self,
        owner: &TraceOwner,
    ) -> Result<Option<(TurnId, Option<Seq>)>, ActorError> {
        let log = self.recorder.log();
        let Some(row) = log.find(&owner.id)? else {
            return Ok(None);
        };
        let Some(turn) = row
            .turn
            .filter(|_| matches!(row.kind, kind::MESSAGE | kind::WAITING))
        else {
            return Ok(None);
        };
        let first = (row.kind == kind::MESSAGE).then_some(row.seq);
        Ok(conversation::original_mark(log, turn)?.map(|_| (TurnId(turn), first)))
    }

    /// Whether a send of this message with a trace its caller named would be refused for it
    /// ([`Actor::send_marked`]): the trace is another message's. Read only: what a Host checks
    /// of an agent it cannot write to yet (issue 935).
    pub fn named_trace_taken(&self, message: &Message) -> Result<bool, ActorError> {
        Ok(self
            .trace_owner(message.trace_id.as_deref())?
            .is_some_and(|owner| owner != trace_owner_of(message)))
    }

    /// Whether the log has this message (by its id) already.
    pub fn has_message(&self, id: &str) -> Result<bool, ActorError> {
        Ok(self.recorder.log().find(id)?.is_some())
    }

    /// The message a trace belongs to, by one look by key.
    pub(super) fn trace_owner(&self, trace: Option<&str>) -> Result<Option<TraceOwner>, ActorError> {
        let Some(trace) = trace.filter(|trace| !trace.is_empty()) else {
            return Ok(None);
        };
        let Some(stored) = self.recorder.log().find(&trace_key(trace))? else {
            return Ok(None);
        };
        serde_json::from_slice(&stored.body)
            .map(Some)
            .map_err(|error| ActorError::Corrupt(format!("log item {}: {error}", stored.seq)))
    }

    /// File the Host's opening reservation in the same message as the
    /// assigned turn, so a crash cannot turn a matching client id into proof.
    pub fn send_for_opening(
        &mut self,
        message: &Message,
        admission: Admission,
        reservation: serde_json::Value,
        now_ms: i64,
    ) -> Result<(Sent, Outputs), ActorError> {
        self.take(
            message,
            admission,
            Vec::new(),
            Some(reservation),
            &Marks::default(),
            now_ms,
        )
    }

    /// Tells the agent something of the Host's own, and writes what belongs with it in the
    /// same append: a goal's record of the wake it is, a request's mark that its answer was
    /// told. So there is never a message without its record, nor a record of a message that
    /// was not sent.
    pub fn keep_with(
        &mut self,
        kept: &Kept<'_>,
        message: &Message,
        admission: Admission,
        marks: &Marks,
        now_ms: i64,
    ) -> Result<(Sent, Outputs), ActorError> {
        let mut written = self.written(kept, now_ms)?;
        let items = std::mem::take(&mut written.items);
        let (sent, mut out) = self.take(message, admission, items, None, marks, now_ms)?;
        if sent.duplicate {
            // The message is there already; what belongs with it has still to be written.
            return Ok((sent, self.keep(kept, now_ms)?));
        }
        self.take_written(&written, &mut out);
        Ok((sent, out))
    }

    /// Takes a message, and writes `with` with it.
    pub(super) fn take(
        &mut self,
        message: &Message,
        admission: Admission,
        mut with: Vec<NewItem>,
        reservation: Option<serde_json::Value>,
        marks: &Marks,
        now_ms: i64,
    ) -> Result<(Sent, Outputs), ActorError> {
        self.require_here()?;
        // The first message of a trace owns it: a send that names it later is found by key.
        if let Some(trace) = message
            .trace_id
            .as_deref()
            .filter(|trace| !trace.is_empty())
            && self.recorder.log().find(&message.id)?.is_none()
            && self.trace_owner(Some(trace))?.is_none()
        {
            let owner = serde_json::to_vec(&trace_owner_of(message)).map_err(|error| {
                ActorError::Corrupt(format!("a trace could not be written: {error}"))
            })?;
            with.push(NewItem::new(kind::TRACE, now_ms, owner).keyed(trace_key(trace)));
        }
        let encoded = if reservation.is_some() || marks.wait_for_turn {
            serde_json::to_value(message).and_then(|mut row| {
                if let Some(reservation) = reservation {
                    row["_call_opening"] = reservation;
                }
                if marks.wait_for_turn {
                    row["_wait_for_turn"] = true.into();
                }
                serde_json::to_vec(&row)
            })
        } else {
            serde_json::to_vec(message)
        };
        let body = encoded.map_err(|error| {
            ActorError::Corrupt(format!("a message could not be written: {error}"))
        })?;
        let accepted = self.recorder.accept_message_with(
            Incoming {
                key: Some(message.id.clone()),
                body,
                origin: message.origin.clone(),
                admission,
                coordination: marks.coordination.clone(),
                user_word: marks.user_word,
            },
            with,
            now_ms,
        )?;
        let mut out = Outputs::default();
        if accepted.duplicate {
            let sent = Sent {
                message_seq: accepted.message_seq,
                turn: None,
                queued: false,
                duplicate: true,
                queue: self.queue_state(),
                while_busy: None,
            };
            return Ok((sent, out));
        }
        let started = accepted.effects.iter().any(
            |effect| matches!(effect, Effect::StartTurn { turn, .. } if Some(*turn) == accepted.turn),
        );
        self.unstored_changes = 0;
        out.changed = Changed {
            conversation: accepted.entered,
            status: !accepted.effects.is_empty(),
            queue: !started,
            ..Changed::default()
        };
        self.carry_out(accepted.effects, &mut out, now_ms)?;
        // A send of a user, an agent or the Oracle asks for the agent again: a turn that waits
        // because its launch was refused is tried at once, on a count begun anew (R121,
        // `clear_recovery_backoff`). It is still the agent's turn: the send waits behind it.
        let asks_again = matches!(message.origin.name(), "user" | "agent" | "oracle");
        let waits_on_refusal = matches!(self.recorder.agent().live(),
            Some(Turn::Parked(parked)) if self.r121_wait(parked));
        if asks_again && waits_on_refusal {
            self.refused = None;
            let again = self.retry(now_ms)?;
            out.actions.extend(again.actions);
            out.changed.status |= again.changed.status;
        }
        let sent = Sent {
            message_seq: accepted.message_seq,
            turn: accepted.turn,
            queued: !started,
            duplicate: false,
            queue: self.queue_state(),
            while_busy: None,
        };
        Ok((sent, out))
    }

    /// Takes over the conversation an agent had on another Host: its rows as that Host served
    /// them, and the tool's session to continue. Everything arrives in one write or not at all.
    /// Only an agent that has no history here can be taken over; the inner error says so.
    pub fn import(
        &mut self,
        from: &str,
        backend_session: Option<String>,
        rows: Vec<ImportedRow>,
        now_ms: i64,
    ) -> Result<(Result<usize, String>, Outputs), ActorError> {
        let adopt = Command::Adopt {
            from: from.to_string(),
            backend_session,
        };
        self.begin_with(adopt, rows, now_ms)
    }

    /// Begins with a session the agent's tool kept on this machine: what was said in it, as
    /// rows read from the tool's own transcript, and the session to continue. In one write or
    /// not at all, and only for an agent that has no history here.
    pub fn take_up(
        &mut self,
        session: &str,
        mut rows: Vec<ImportedRow>,
        now_ms: i64,
    ) -> Result<(Result<usize, String>, Outputs), ActorError> {
        for row in &mut rows {
            if row.row["role"] == "user"
                && let Some(text) = row.row["text"]
                    .as_str()
                    .and_then(clarp_kernel::teams::runtime::strip_prompt_context)
            {
                row.row["text"] = text.into();
            }
        }
        let take = Command::TakeUp {
            backend_session: session.to_string(),
        };
        self.begin_with(take, rows, now_ms)
    }

    /// Writes the rows an agent begins with and what says where they came from, together.
    pub(super) fn begin_with(
        &mut self,
        how: Command,
        rows: Vec<ImportedRow>,
        now_ms: i64,
    ) -> Result<(Result<usize, String>, Outputs), ActorError> {
        if self.recorder.last_seq() != 0 {
            let refusal = "the agent already has a history on this Host".to_string();
            return Ok((Err(refusal), Outputs::default()));
        }
        let count = rows.len();
        // The adopted runtime starts here. Older launches in its existing
        // transcript cannot create new jobs for this agent.
        let binding = if self.backend_id() == "claude" {
            match &how {
                Command::TakeUp { backend_session }
                | Command::Adopt {
                    backend_session: Some(backend_session),
                    ..
                } => Some(clarp_kernel::provider_tasks::JournalEntry {
                    native: backend_session.clone(),
                    session: clarp_kernel::provider_tasks::Session {
                        revision: 1,
                        bound_at: now_ms,
                        cwd: self.profile.cwd.to_string_lossy().into_owned(),
                        ..Default::default()
                    },
                    records: Vec::new(),
                }),
                _ => None,
            }
        } else {
            None
        };
        let hold = matches!(&how, Command::Adopt { .. });
        let mut batch = self.recorder.batch();
        for row in rows {
            let ts_ms = row.ts_ms;
            let piece = Entry::Imported(Imported {
                id: row.id,
                row: row.row,
            });
            batch.item(written(&piece, ts_ms)?);
        }
        if let Err(refusal) = batch.command(how, now_ms) {
            return Ok((Err(refusal.to_string()), Outputs::default()));
        }
        if hold {
            // The conversation and its move hold become durable together.
            batch
                .command(
                    Command::Stop {
                        by: Control::by(clarp_kernel::agent::IMPORT),
                    },
                    now_ms,
                )
                .map_err(JournalError::Refused)?;
        }
        if let Some(entry) = &binding {
            batch.item(NewItem::new(
                kind::PROVIDER_JOBS,
                now_ms,
                serde_json::to_vec(entry).map_err(|e| ActorError::Corrupt(e.to_string()))?,
            ));
        }
        batch.commit()?;
        if let Some(entry) = binding {
            self.provider_sessions.insert(entry.native, entry.session);
        }
        self.primed = None;
        self.unstored_changes = 0;
        let out = Outputs {
            changed: Changed {
                conversation: true,
                status: true,
                queue: hold,
                ..Changed::default()
            },
            ..Outputs::default()
        };
        Ok((Ok(count), out))
    }

    /// The Host says something in the conversation that belongs to no turn, quietly: that the
    /// agent was asked into a call, put on hold, that the call ended. A notice is written
    /// once, under its id. Answers whether it was written now.
    pub fn note(
        &mut self,
        id: &str,
        text: &str,
        now_ms: i64,
    ) -> Result<(bool, Outputs), ActorError> {
        if id.is_empty() || text.trim().is_empty() || self.row(id)?.is_some() {
            return Ok((false, Outputs::default()));
        }
        // The Host's row on a change of the agent's backend is told as that.
        let code = if id.starts_with(TRANSIT_ROW) {
            Notice::TRANSIT
        } else {
            Notice::SYSTEM
        };
        let notice = Entry::Notice(Notice {
            id: id.to_string(),
            turn: None,
            code: code.to_string(),
            text: text.to_string(),
            trace_id: None,
            kind: None,
        });
        let mut batch = self.recorder.batch();
        batch.item(written(&notice, now_ms)?);
        batch.commit()?;
        let out = Outputs {
            changed: Changed {
                conversation: true,
                ..Changed::default()
            },
            ..Outputs::default()
        };
        Ok((true, out))
    }

    /// Leaves a note for the user from the turn `turn` of the agent, under the row id `id`
    /// (`note-<agent>-<note id>`): a row of the conversation in the turn's trace, always shown.
    /// Only while that turn runs ([`Actor::running_trace`]). A note the agent has under the id
    /// already is the same note when its words are the same, and refused otherwise. Nothing
    /// of the conversation is read but by key: the turn's state, and the id.
    pub fn leave_note(
        &mut self,
        turn: u64,
        id: &str,
        text: &str,
        now_ms: i64,
    ) -> Result<(Noted, Outputs), ActorError> {
        let Some(trace) = self.running_trace(turn)? else {
            return Ok((Noted::NotRunning, Outputs::default()));
        };
        if let Some(stored) = self.recorder.log().find(id)? {
            let again = match Entry::from_item(&stored)
                .map_err(|error| ActorError::Corrupt(format!("log item {}: {error}", stored.seq)))?
            {
                Some(Entry::Note(note)) if note.text == text => Noted::Again {
                    id: id.to_string(),
                    trace_id: note.trace_id.unwrap_or_default(),
                },
                _ => Noted::OtherWords,
            };
            return Ok((again, Outputs::default()));
        }
        let note = Entry::Note(AgentNote {
            id: id.to_string(),
            turn,
            text: text.to_string(),
            trace_id: Some(trace.clone()).filter(|trace| !trace.is_empty()),
        });
        let mut batch = self.recorder.batch();
        batch.item(written(&note, now_ms)?);
        batch.commit()?;
        self.unstored_changes = 0;
        self.turn_notes = (turn, notes_of(self.turn_notes, TurnId(turn)) + 1);
        // A turn for another agent that the user wrote into is the user's until a note answers
        // them: what it says after is the agents' again, shown neither in the conversation nor
        // while it is written (rule FU).
        if self.recorder.agent().live().map(Turn::id) == Some(TurnId(turn))
            && conversation::split_by_the_user(self.recorder.log(), turn)?
        {
            let events = self
                .shown
                .set_turn_audience(clarp_kernel::coordination::AGENTS, now_ms);
            self.shown_events.extend(events);
        }
        let out = Outputs {
            changed: Changed {
                conversation: true,
                ..Changed::default()
            },
            ..Outputs::default()
        };
        Ok((
            Noted::Written {
                id: id.to_string(),
                trace_id: trace,
            },
            out,
        ))
    }

    /// Ends the live turn and holds the mailbox, as this actor's claim and for no reason given.
    /// Returns how many turns were told to end.
    pub fn stop(&mut self, by: &str, now_ms: i64) -> Result<(u32, Outputs), ActorError> {
        self.stop_as(Control::by(by), now_ms)
    }

    /// A turn that nothing runs is looked for and given back, and a note of who and why is kept
    /// on the agent's state. Nothing is ended, and nothing that waits is held or let go.
    pub fn repair(&mut self, by: Control, now_ms: i64) -> Result<Outputs, ActorError> {
        self.recorder.handle(Command::Repair { by }, now_ms)?;
        Ok(Outputs {
            changed: Changed {
                status: true,
                ..Changed::default()
            },
            ..Outputs::default()
        })
    }

    /// Ends the live turn and holds the mailbox: who asks it, and why. Returns how many turns
    /// were told to end.
    pub fn stop_as(&mut self, by: Control, now_ms: i64) -> Result<(u32, Outputs), ActorError> {
        self.stop_with(by, false, now_ms)
    }

    /// The user's non-deferred Stop also gives its already waiting messages their turn.
    pub fn stop_and_start_waiting(
        &mut self,
        by: Control,
        now_ms: i64,
    ) -> Result<(u32, Outputs), ActorError> {
        self.stop_with(by, true, now_ms)
    }

    pub(super) fn stop_with(
        &mut self,
        by: Control,
        start_waiting: bool,
        now_ms: i64,
    ) -> Result<(u32, Outputs), ActorError> {
        let silenced = by.is_the_users();
        let command = if start_waiting {
            Command::StopAndStartWaiting { by }
        } else {
            Command::Stop { by }
        };
        let conversation_before = self.recorder.conversation_seq();
        // A turn that waits between two attempts has no process to end: the Stop settles it
        // at once, and the end that a process's ending would have written is written here.
        let parked = match self.recorder.agent().live() {
            Some(Turn::Parked(parked)) => Some((parked.id, parked.message_seq)),
            _ => None,
        };
        let parked = match parked {
            Some((turn, message_seq)) => {
                let message = self.message_at(message_seq)?;
                let live = self.live.as_ref().filter(|live| live.turn == turn);
                let mut facts = live.map(LiveTurn::facts).unwrap_or_default();
                facts.trace_id = message.trace_id;
                facts.notes = notes_of(self.turn_notes, turn);
                let closes = live.map_or(message.id, |live| live.last_row.clone());
                Some((turn, closes, facts))
            }
            None => None,
        };
        let mut batch = self.recorder.batch();
        batch
            .command(command, now_ms)
            .map_err(JournalError::Refused)?;
        let mut settled_parked = false;
        if let Some((turn, closes, facts)) = parked
            && let Some(end) = closing(&mut batch, turn, &closes, facts)
        {
            batch.item(written(&end, now_ms)?);
            settled_parked = true;
        }
        let committed = batch.commit()?;
        if settled_parked {
            self.unstored_changes = 0;
            self.held_for_an_account = false;
            self.forget_live();
        }
        let stop_released_waiting = committed
            .events
            .iter()
            .any(|event| matches!(event, AgentEvent::StopReleasedWaiting { .. }));
        let effects = committed.effects;
        self.say_owed_compaction()?;
        let told = effects
            .iter()
            .filter(|effect| matches!(effect, Effect::StopTurn { .. }))
            .count();
        let mut out = Outputs {
            changed: Changed {
                conversation: self.recorder.conversation_seq() != conversation_before,
                status: true,
                queue: true,
                stop_released_waiting,
                ..Changed::default()
            },
            ..Outputs::default()
        };
        self.carry_out(effects, &mut out, now_ms)?;
        // A process whose turn is over for the user and still runs is ended too: the turn it
        // was stays as it ended.
        self.stop_lingering(&mut out, now_ms);
        // Only the user's own Stop means "be quiet": the rest of what the agent had to say is
        // not spoken. An agent that stops another orchestrates; what was about to be said is
        // still the user's to hear.
        if silenced {
            out.changed.speech = self.drop_lines(now_ms)? > 0;
        }
        Ok((u32::try_from(told).unwrap_or(u32::MAX), out))
    }

    /// Starts the agent again: its next turn begins a conversation with its tool, and its
    /// conversation, as it is read, begins anew: empty, but for what waits its turn and was
    /// said already. Answers `false`, with nothing changed, while a turn of the agent runs:
    /// whoever starts an agent again stops that turn first.
    pub fn start_again(&mut self, now_ms: i64) -> Result<(bool, Outputs), ActorError> {
        let Some(moved) = self.recorder.start_again(now_ms)? else {
            return Ok((false, Outputs::default()));
        };
        // Nothing of the conversation that ended is shown any more. What the agent last
        // said stays what a list of chats shows of it, until it says something new. How
        // full its tool's conversation was and which model answered in it were said of the
        // conversation that ended: the new one has no such word yet.
        self.shown_revision = 0;
        self.remembered.context_tokens = None;
        self.remembered.answered_by = None;
        let out = Outputs {
            changed: Changed {
                status: true,
                queue: moved > 0,
                ..Changed::default()
            },
            ..Outputs::default()
        };
        Ok((true, out))
    }

    /// Lets a held mailbox run again. Returns whether it was held.
    pub fn resume(&mut self, by: &str, now_ms: i64) -> Result<(bool, Outputs), ActorError> {
        let command = Command::Resume { by: by.to_string() };
        self.asked(command, now_ms)
    }

    /// Takes a waiting message back. Returns whether it was waiting.
    pub fn withdraw(
        &mut self,
        turn: TurnId,
        by: &str,
        now_ms: i64,
    ) -> Result<(bool, Outputs), ActorError> {
        let command = Command::Withdraw {
            turn,
            by: by.to_string(),
        };
        self.asked(command, now_ms)
    }

    /// Changes the words of a message that waits outside the conversation. Its turn answers
    /// the new words; everything else about it stays: its id, its place, who sent it.
    /// `speak`, where it is given, replaces whether the message is answered aloud: the app
    /// says its current audio setting.
    pub fn reword(
        &mut self,
        turn: TurnId,
        text: &str,
        speak: Option<bool>,
        now_ms: i64,
    ) -> Result<(Reworded, Outputs), ActorError> {
        let unreadable = |error: serde_json::Error| JournalError::Encode(error.to_string());
        let anew = |kept: &[u8]| {
            let mut message: serde_json::Value =
                serde_json::from_slice(kept).map_err(unreadable)?;
            message["text"] = text.into();
            if let Some(speak) = speak {
                message["speak"] = speak.into();
            }
            serde_json::to_vec(&message).map_err(unreadable)
        };
        let reworded = self.recorder.reword(turn, anew, now_ms)?;
        let out = Outputs {
            changed: Changed {
                queue: reworded == Reworded::Done,
                ..Changed::default()
            },
            ..Outputs::default()
        };
        Ok((reworded, out))
    }

    /// Sends one waiting message now, whatever holds the mailbox: its user sends it by hand.
    /// The rest of what waits stays as it is, held where it was held.
    /// `speak`, where it is given, first replaces whether the message is answered aloud: the
    /// app says its current audio setting, which may differ from the one it was sent with.
    /// A message that cannot be changed any more (its row is in the conversation) keeps its
    /// own.
    pub fn send_now(
        &mut self,
        turn: TurnId,
        by: &str,
        speak: Option<bool>,
        now_ms: i64,
    ) -> Result<(ByHand, Outputs), ActorError> {
        let mut respoken = false;
        // What the message says already is not written again.
        let seq = self
            .recorder
            .agent()
            .waiting()
            .find(|waiting| waiting.id == turn);
        let seq = seq.map(|waiting| waiting.message_seq);
        let current = match seq {
            Some(seq) => Some(self.message_at(seq)?.speak),
            None => None,
        };
        let speak = speak.filter(|speak| current.is_some_and(|now| now != *speak));
        if let Some(speak) = speak {
            let unreadable = |error: serde_json::Error| JournalError::Encode(error.to_string());
            let anew = |kept: &[u8]| {
                let mut message: Message = serde_json::from_slice(kept).map_err(unreadable)?;
                message.speak = speak;
                serde_json::to_vec(&message).map_err(unreadable)
            };
            respoken = self.recorder.reword(turn, anew, now_ms)? == Reworded::Done;
        }
        let command = Command::SendNow {
            turn,
            by: by.to_string(),
        };
        let effects = match self.recorder.handle(command, now_ms) {
            Ok(effects) => effects,
            Err(JournalError::Refused(Refusal::AtWork)) => {
                // It waits on, as the app now says it is to be answered.
                let out = Outputs {
                    changed: Changed {
                        queue: respoken,
                        ..Changed::default()
                    },
                    ..Outputs::default()
                };
                return Ok((ByHand::AtWork, out));
            }
            Err(JournalError::Refused(_)) => return Ok((ByHand::NotWaiting, Outputs::default())),
            Err(error) => return Err(error.into()),
        };
        let mut out = Outputs {
            changed: Changed {
                conversation: false,
                status: !effects.is_empty(),
                queue: true,
                ..Changed::default()
            },
            ..Outputs::default()
        };
        self.carry_out(effects, &mut out, now_ms)?;
        Ok((ByHand::Sent, out))
    }

    /// The owner's waiting message takes over the running turn (issue 867): that turn ends as
    /// stopped for a newer message, as one said direct ends it (`owner_preempts`), and this one
    /// runs next. The queue is not held. Answered with the note to leave behind it where the
    /// cut turn was not a person's ([`Actor::owner_goes_first`]).
    pub fn take_over(
        &mut self,
        turn: TurnId,
        by: &str,
        now_ms: i64,
    ) -> Result<(TakenOver, Option<GoesFirst>, Outputs), ActorError> {
        let origin = self
            .recorder
            .agent()
            .waiting()
            .find(|waiting| waiting.id == turn)
            .map(|waiting| waiting.origin.clone());
        let goes = match &origin {
            Some(origin) => self.owner_goes_first(origin)?,
            None => None,
        };
        let command = Command::TakeOver {
            turn,
            by: by.to_string(),
        };
        let refused = |taken| Ok((taken, None, Outputs::default()));
        let effects = match self.recorder.handle(command, now_ms) {
            Ok(effects) => effects,
            Err(JournalError::Refused(Refusal::NotTheOwners(_))) => {
                return refused(TakenOver::NotTheOwners);
            }
            Err(JournalError::Refused(Refusal::Uncuttable)) => {
                return refused(TakenOver::Uncuttable);
            }
            Err(JournalError::Refused(Refusal::NoTurn)) => return refused(TakenOver::NoTurn),
            Err(JournalError::Refused(_)) => return refused(TakenOver::NotWaiting),
            Err(error) => return Err(error.into()),
        };
        let mut out = Outputs {
            changed: Changed {
                status: !effects.is_empty(),
                queue: true,
                ..Changed::default()
            },
            ..Outputs::default()
        };
        self.carry_out(effects, &mut out, now_ms)?;
        Ok((TakenOver::Done, goes, out))
    }

    /// Withdraws a queued answer and saves its reopened card in the same journal append.
    /// A refusal leaves both as they were.
    pub fn withdraw_with(
        &mut self,
        kept: &Kept<'_>,
        turn: TurnId,
        by: &str,
        now_ms: i64,
    ) -> Result<(bool, Outputs), ActorError> {
        let mut written = self.written(kept, now_ms)?;
        let mut batch = self.recorder.batch();
        let command = Command::Withdraw {
            turn,
            by: by.to_string(),
        };
        if batch.command(command, now_ms).is_err() {
            return Ok((false, Outputs::default()));
        }
        for item in std::mem::take(&mut written.items) {
            batch.item(item);
        }
        let effects = batch.commit()?.effects;
        let mut out = self.after_command(effects, now_ms)?;
        self.take_written(&written, &mut out);
        Ok((true, out))
    }

    /// A command a client asked for, which the agent may refuse. Returns whether it was done.
    pub(super) fn asked(&mut self, command: Command, now_ms: i64) -> Result<(bool, Outputs), ActorError> {
        let effects = match self.recorder.handle(command, now_ms) {
            Ok(effects) => effects,
            Err(JournalError::Refused(_)) => return Ok((false, Outputs::default())),
            Err(error) => return Err(error.into()),
        };
        Ok((true, self.after_command(effects, now_ms)?))
    }

    pub(super) fn after_command(&mut self, effects: Vec<Effect>, now_ms: i64) -> Result<Outputs, ActorError> {
        self.say_owed_compaction()?;
        let mut out = Outputs {
            changed: Changed {
                conversation: false,
                status: !effects.is_empty(),
                queue: true,
                ..Changed::default()
            },
            ..Outputs::default()
        };
        self.carry_out(effects, &mut out, now_ms)?;
        Ok(out)
    }
}
