use clarp_kernel::agent::Command;
use clarp_kernel::conversation::Message;
use clarp_kernel::journal::kind;
use clarp_kernel::takeover;
use clarp_kernel::turn::{Origin, TurnId};

use super::super::{
    Action, Actor, ActorError, Outputs, Steering, message_at,
};
use super::*;

impl Actor {
    /// Before a message of the user's steers into the live turn, the user's older messages
    /// that still wait go in first, oldest first (issue 839): what the tool reads is in the
    /// order it was said. Stops at the first that cannot go in; the newer one then waits
    /// with it (the kernel refuses to let it jump).
    pub fn steer_older(&mut self, turn: TurnId, now_ms: i64) -> Result<Vec<Action>, ActorError> {
        let mut actions = Vec::new();
        for older in self.recorder.agent().older_words_waiting(turn) {
            let Some(message_seq) = self
                .recorder
                .agent()
                .waiting()
                .find(|waiting| waiting.id == older)
                .map(|waiting| waiting.message_seq)
            else {
                break;
            };
            #[derive(serde::Deserialize)]
            struct WaitingWords {
                #[serde(flatten)]
                message: Message,
                #[serde(default, rename = "_wait_for_turn")]
                wait_for_turn: bool,
            }
            let waiting: WaitingWords = crate::read_message_at(self.recorder.log(), message_seq)?;
            if waiting.wait_for_turn {
                break;
            }
            let message = waiting.message;
            let Some(uuid) = message.trace_id.as_deref().and_then(takeover::prompt_uuid) else {
                break;
            };
            match self.steer_active(older, uuid, &message.text, now_ms)? {
                Some(action) => actions.push(action),
                None => break,
            }
        }
        Ok(actions)
    }

    /// Whether the live turn's tool takes these words on its input now, as the turn's spool
    /// says: what [`Actor::steer_active`] asks of the turn before it writes anything.
    fn takes_now(&self, uuid: &str, text: &str) -> bool {
        self.backend.steers_message(text)
            && !text.trim().is_empty()
            && self
                .live
                .as_ref()
                .is_some_and(|live| live.steering.prompt_uuid() != Some(uuid))
            && self.turn_takes_words()
    }

    /// Whether the live turn's tool takes steered words on its input now, whatever they say:
    /// what [`Actor::takes_now`] asks of the turn beside the message itself.
    fn turn_takes_words(&self) -> bool {
        let Some(live) = self.live.as_ref() else {
            return false;
        };
        let can = self.backend.steers() != Steers::No
            && live.steering.stream.can_join()
            && !live.steering.input_skipped
            && !live.opening
            && live.origin.name() != COMPACTION;
        // A lane takes steered words until its turn ends; a tool that steers on its
        // input takes them once its process and session are known.
        can && if self.backend.steers() == Steers::Words {
            live.steering.lane_open
        } else {
            live.steering.owner.is_some() && self.recorder.agent().backend_session().is_some()
        }
    }

    /// Whether a message of the owner's sent now would be read into the running turn rather
    /// than wait until it is done (`steerable` on the live turn, issue 867): its tool takes
    /// steered words now and the agent lets them in. `offered`: whether the Host offers this
    /// tool's turns steered words at all (a lane's tool only while the owner's setting runs
    /// its chat turns there). The live turn is told when the answer changes.
    pub fn tell_steerable(&mut self, offered: bool, now_ms: i64) {
        // The turn that runs is the one shown first, so that it is the one told.
        self.show_turn(now_ms);
        let steerable =
            offered && self.turn_takes_words() && self.recorder.agent().live_takes_steers();
        self.steerable = steerable;
        let events = self.shown.set_turn_steerable(steerable, now_ms);
        self.shown_events.extend(events);
    }

    /// The owner's waiting message is read into the running turn now, as a send of it would
    /// be (issue 867): the user's older words that wait go in first, oldest first, and then
    /// it. `offered`: whether the Host offers this tool's turns steered words at all, as for
    /// [`Actor::tell_steerable`]. A message that cannot go in now waits on, untouched; older
    /// words that went in before it stay read.
    pub fn steer_waiting(
        &mut self,
        turn: TurnId,
        offered: bool,
        now_ms: i64,
    ) -> Result<(crate::Steered, Outputs), ActorError> {
        use crate::Steered;
        let agent = self.recorder.agent();
        let Some(waiting) = agent.waiting().find(|waiting| waiting.id == turn) else {
            return Ok((Steered::NotWaiting, Outputs::default()));
        };
        if agent.joins().contains_key(&turn) {
            return Ok((Steered::NotWaiting, Outputs::default()));
        }
        if !waiting.origin.is_user_send() {
            return Ok((Steered::NotTheOwners, Outputs::default()));
        }
        // Only what was said to the agent joins a running turn: a message left for later
        // waits for a turn of its own, as the kernel holds it (`Command::Join`).
        if waiting.admission != clarp_kernel::turn::Admission::Queue {
            return Ok((Steered::LeftForLater, Outputs::default()));
        }
        let message_seq = waiting.message_seq;
        let takes = offered && agent.live_takes_steers();
        let message = message_at(self.recorder.log(), message_seq)?;
        let uuid = message
            .trace_id
            .as_deref()
            .and_then(takeover::prompt_uuid)
            .filter(|uuid| takes && self.takes_now(uuid, &message.text));
        let Some(uuid) = uuid else {
            return Ok((Steered::NotSteerable, Outputs::default()));
        };
        let mut out = Outputs::default();
        out.actions.extend(self.steer_older(turn, now_ms)?);
        let steered = match self.steer_active(turn, uuid, &message.text, now_ms)? {
            Some(action) => {
                out.actions.push(action);
                Steered::Done
            }
            None => Steered::NotSteerable,
        };
        out.changed.queue = !out.actions.is_empty();
        out.changed.status = !out.actions.is_empty();
        Ok((steered, out))
    }

    /// The turn that runs, where one does.
    pub fn live_turn(&self) -> Option<TurnId> {
        self.recorder.agent().live().map(|live| live.id())
    }

    /// Whether the live turn may be cut for a message of the owner's that takes it over
    /// ([`clarp_kernel::agent::Agent::live_cuttable`]).
    pub fn live_cuttable(&self) -> bool {
        self.recorder.agent().live_cuttable()
    }

    /// Who started the live turn, where one runs: what an owner's message that cannot take its
    /// place waits for (issue 918).
    pub fn live_origin(&self) -> Option<&Origin> {
        self.recorder.agent().live().map(|live| live.origin())
    }

    /// How many waiting messages run before a message of the owner's said now
    /// ([`clarp_kernel::agent::Agent::ahead_of_owner`]).
    pub fn ahead_of_owner(&self) -> usize {
        self.recorder.agent().ahead_of_owner()
    }

    /// Whether the live turn was last found to take a message of the owner's now
    /// ([`Actor::tell_steerable`]).
    pub fn steerable(&self) -> bool {
        self.steerable
    }

    /// Whether the live turn's tool takes no more steered words in this turn, whatever is
    /// asked (feature `send_while_busy`): its input ended (a Claude Code or agy-acp turn that
    /// gave its result), it skipped the turn's own message, or the lane's turn is over. A turn
    /// whose process is not known yet, or a lane that has not said it takes words yet, may
    /// still take them: that is "not yet", not this. The tool's compaction is neither: a send
    /// waits for it, as it cannot be cut.
    pub fn input_ended(&self) -> bool {
        let Some(live) = self.live.as_ref() else {
            return false;
        };
        if live.origin.name() == COMPACTION {
            return false;
        }
        match self.backend.steers() {
            Steers::No => true,
            Steers::Stdin => !live.steering.stream.can_join() || live.steering.input_skipped,
            Steers::Words => live.steering.lane_end.is_some() || !live.steering.stream.can_join(),
        }
    }

    /// Whether the Host must say if it offers this tool's turns steered words for
    /// [`Actor::tell_steerable`]: only a lane's tool depends on the owner's setting, and only
    /// while its turn could take them.
    pub fn steering_needs_the_lane_setting(&self) -> bool {
        self.backend.steers() == Steers::Words && self.turn_takes_words()
    }

    /// Whether the owner's message, sent now, would be steered into the live turn rather than
    /// wait: the turn's tool takes it on its input now and the agent lets it in (issue 839).
    /// A turn that is not the owner's makes way for his message only where this is false.
    pub fn can_steer(&self, message: &Message) -> bool {
        message
            .trace_id
            .as_deref()
            .and_then(takeover::prompt_uuid)
            .is_some_and(|uuid| self.takes_now(&uuid, &message.text))
            && self.recorder.agent().live_takes_words()
    }

    /// Reserve the already accepted row before handing its bytes to the tool's stdin. A restart
    /// replays echoes but never attempts an uncertain write a second time.
    pub fn steer_active(
        &mut self,
        turn: TurnId,
        uuid: String,
        text: &str,
        now_ms: i64,
    ) -> Result<Option<Action>, ActorError> {
        if !self.takes_now(&uuid, text) {
            return Ok(None);
        }
        let Some(live) = self.live.as_ref() else {
            return Ok(None);
        };
        // A lane takes steered words; a tool that steers on its input takes the message
        // there.
        let lane = self.backend.steers() == Steers::Words;
        // A tool that keeps its own record of what it read (Claude): the process that reads
        // it, and where it says it did, for a restart. Any other (agy-acp, a lane's turn
        // that said it takes steered words): its reading is in the spool alone.
        let recovery = match (
            &live.steering.owner,
            self.recorder.agent().backend_session(),
        ) {
            (Some(owner), Some(session)) if !lane && self.backend.records_reads() => {
                Some(Recovery {
                    owner: owner.clone(),
                    session: session.to_owned(),
                })
            }
            _ => None,
        };
        // The reference steers with team instructions and the inbox only. Its coordination
        // reminder belongs to a new attempt's protocol.
        let brief = self.teams.as_ref().map(|teams| {
            let mut origin = "user".to_owned();
            if let Some(waiting) = self
                .recorder
                .agent()
                .waiting()
                .find(|waiting| waiting.id == turn)
            {
                origin = waiting.origin.name().to_owned();
            }
            teams.brief(&self.profile.agent_id, &self.profile.session, &origin)
        });
        let prompt = brief
            .as_ref()
            .map_or_else(|| text.to_owned(), |brief| brief.prompt(text));
        // A message that asks for its answer to be spoken, read into a turn whose tool was not
        // told how to speak: it is told now, as it would have been at the turn's launch, so
        // that the answer is written for the ear.
        let seq = self
            .recorder
            .agent()
            .waiting()
            .find(|waiting| waiting.id == turn);
        let seq = seq.map(|waiting| waiting.message_seq);
        let steered = match seq {
            Some(seq) => Some(message_at(self.recorder.log(), seq)?),
            None => None,
        };
        let asks = steered.as_ref().is_some_and(|message| message.speak);
        let tell = (asks && !live.told_speech)
            .then_some(self.profile.told.as_ref())
            .flatten()
            .map(|told| told::Turn {
                persona: told.persona.clone(),
                spoken: Some(told.sound),
                call: None,
                text_ack: false,
                intention: steered
                    .as_ref()
                    .and_then(|message| message.intention.clone()),
                include_guidance: false,
                include_whose: true,
            });
        let blocks = match &tell {
            Some(told) => self
                .backend
                .steered_with_speech(told, &self.profile.session, &prompt),
            None => vec![prompt],
        };
        let input = if lane {
            Steering::Words {
                id: uuid.clone(),
                text: blocks.join("\n\n"),
            }
        } else {
            let texts: Vec<&str> = blocks.iter().map(String::as_str).collect();
            let mut line = takeover::claude_user_line(&uuid, &texts).to_string();
            line.push('\n');
            Steering::Stdin(line)
        };
        let join = Join {
            into: live.turn,
            uuid,
            recovery,
            together: false,
        };
        let socket = self.profile.socket_path_of(live.turn, live.attempt);
        let mut batch = self.recorder.batch();
        if batch.command(Command::Join { turn, join }, now_ms).is_err() {
            return Ok(None);
        }
        if let Some(brief) = brief.filter(|brief| !brief.ids.is_empty()) {
            let key = clarp_kernel::journal::team_transit::followup_key(turn);
            batch.item(crate::record_item(
                kind::TEAM_PROMPT,
                key,
                &brief.ids,
                now_ms,
            )?);
        }
        batch.commit()?;
        if tell.is_some()
            && let Some(live) = self.live.as_mut()
        {
            live.told_speech = true;
        }
        Ok(Some(Action::Steer { socket, input }))
    }
}
