use super::super::*;

impl Actor {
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

    pub(crate) fn stop_with(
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
    pub(crate) fn asked(&mut self, command: Command, now_ms: i64) -> Result<(bool, Outputs), ActorError> {
        let effects = match self.recorder.handle(command, now_ms) {
            Ok(effects) => effects,
            Err(JournalError::Refused(_)) => return Ok((false, Outputs::default())),
            Err(error) => return Err(error.into()),
        };
        Ok((true, self.after_command(effects, now_ms)?))
    }

    pub(crate) fn after_command(&mut self, effects: Vec<Effect>, now_ms: i64) -> Result<Outputs, ActorError> {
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
