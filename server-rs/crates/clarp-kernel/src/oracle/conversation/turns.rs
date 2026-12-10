//! Oracle conversation turn ticking, relay scheduling, earcon cues, and handoff transitions.

use super::*;

impl Conversation {
    /// The user has spoken in this call and the voice has answered: said once it is so.
    fn opening_done(&mut self) -> bool {
        if !self.opening_answered && self.user_spoke_at.is_some_and(|at| self.last_output > at) {
            self.opening_answered = true;
        }
        self.opening_answered
    }

    /// Nobody speaks, nothing is routed, no part of a text is being read, and the user has
    /// been silent for a while: something new can be told without sounding like an answer.
    fn between_turns(&self, speaking: bool, now: Now) -> bool {
        !speaking
            && self.routing == 0
            && !self.relay_busy(now)
            && now.ms - self.last_input.max(self.last_transcript) >= RESULT_SILENCE_MS
    }

    /// Time passed, the first half: the phone is told when the voice fell silent, and cues
    /// that waited for that are played. Says whether this is the moment to tell the voice of
    /// something that waits for the user: then the Host reads what waits, and hands it to
    /// the second half ([`Self::ticked`]).
    pub fn tick(&mut self, wire: &mut dyn Wire, now: Now) -> bool {
        if self.speaking && now.ms - self.last_output > QUIET_AFTER_MS {
            self.speaking = false;
            wire.phone(json!({ "type": "oracle_v2.quiet" }));
        }
        self.flush_cues(wire, now);
        if self.held || !self.opening_done() {
            return false;
        }
        if self
            .last_looked
            .is_some_and(|at| now.ms - at < ATTENTION_EVERY_MS)
        {
            return false;
        }
        self.last_looked = Some(now.ms);
        self.between_turns(self.speaking, now)
            && self
                .last_told
                .is_none_or(|at| now.ms - at >= ATTENTION_APART_MS)
    }

    /// Time passed, the second half. `rows`: the delegations of this call, as the book has
    /// them now, in the order they are to be told in. `waiting`: what waits for the user,
    /// where the first half asked for it and the Host could read it. What is said back is
    /// to be kept.
    pub fn ticked(
        &mut self,
        rows: &[Delegation],
        waiting: Option<Waiting>,
        wire: &mut dyn Wire,
        now: Now,
    ) -> Option<Claim> {
        if self.held {
            return None;
        }
        let claim = waiting.and_then(|waiting| self.tell_what_waits(waiting, wire, now));
        for row in rows.iter().filter(|row| !row.status.active()) {
            if !self.results_seen.insert(row.delegation_id.clone()) {
                continue;
            }
            let called_off = row.status == Status::Cancelled;
            if !called_off && !self.background.contains(&row.delegation_id) {
                self.pending.push(row.clone());
            }
        }
        // A part that is handed over now is something the Host told the voice: a result
        // waits its while after it, as after anything else.
        self.advance_relay(wire, now);
        // A guard of time, not a turn the voice declared: a result is told when nothing
        // else is going on.
        if self.pending.is_empty()
            || !self.between_turns(false, now)
            || now.ms - self.last_output < AFTER_OUTPUT_MS
            || now.ms - self.last_append < AFTER_APPEND_MS
        {
            return claim;
        }
        let row = self.pending.remove(0);
        self.last_append = now.ms;
        let id = row.delegation_id.clone();
        let Some(next) = self.relay_for(&row) else {
            // Its names leave no room for a text: nothing of it can be told.
            self.results_sent.insert(id);
            self.checkpoint(now);
            return claim;
        };
        // Whether it is told is decided before its cue. An answer the contact gave once is
        // told once, under whatever delegations it ended.
        let finding = self.findings.get(&id).cloned().flatten();
        let previous = finding.as_ref().and_then(|key| self.forwarded.get(key));
        let told_before = previous.is_some_and(|told| python::truthy(told) && *told != json!(id));
        let remaining = self.relays.get(&id).map_or(0, Relay::remaining);
        if told_before || remaining == 0 {
            // Told under another delegation, or read to its end on request.
            self.results_sent.insert(id);
        } else {
            if row.status == Status::Completed {
                self.cue("result", "", wire, now);
            }
            // An answer read part of the way is gone on with where the reading stopped.
            self.relay(&id, next, (false, next > 0), wire, now);
            if let Some(key) = finding {
                self.forwarded.insert(key, json!(id));
            }
        }
        self.checkpoint(now);
        claim
    }

    /// Tells the voice of one thing that waits for the user, and no more: the first it was
    /// not told of yet.
    fn tell_what_waits(
        &mut self,
        waiting: Waiting,
        wire: &mut dyn Wire,
        now: Now,
    ) -> Option<Claim> {
        let decisions = waiting.decisions.iter().map(|row| ("decision", row));
        let completions = waiting.completions.iter().map(|row| ("completion", row));
        for (kind, row) in decisions.chain(completions) {
            let (id, reference) = if kind == "decision" {
                (said(&row["decision_id"]), &row["updated_at"])
            } else {
                (said(&row["source_message_id"]), &row["reference_ts"])
            };
            let key = format!("{kind}:{id}");
            // What this call or an earlier one of the thread told its voice of is not told
            // again; and what is too old to bring up is not told at all: the agent's
            // conversation still has it.
            if !self.told.insert(key) || kind == "completion" && python::truthy(&row["stale"]) {
                continue;
            }
            let text = if kind == "decision" {
                attention::decision_text(row)
            } else {
                attention::completion_text(row)
            };
            self.append("thinking", &text, wire);
            self.last_told = Some(now.ms);
            return Some(Claim {
                kind,
                id,
                reference_ts: whole(reference),
            });
        }
        None
    }

    /// The relay of a delegation's answer, made where there is none yet, with where an
    /// earlier call stopped in it. Says the part it would go on with; `None`: its names
    /// leave no room for a text.
    fn relay_for(&mut self, row: &Delegation) -> Option<usize> {
        if let Some(relay) = self.relays.get(&row.delegation_id) {
            return Some(relay.next);
        }
        let mut relay = relay::result_relay(row, None).ok()?;
        let finding = match self.strategy {
            Strategy::DirectContact => finding_identity(row),
            Strategy::Operator => None,
        };
        self.findings.insert(row.delegation_id.clone(), finding);
        if let Some(cursor) = self.cursors.get(&row.delegation_id).and_then(Value::as_i64) {
            let stopped = usize::try_from(cursor).unwrap_or(0);
            relay.next = stopped.min(relay.total());
            relay.sent = relay.next;
        }
        let next = relay.next;
        self.relays.insert(row.delegation_id.clone(), relay);
        Some(next)
    }

    /// Makes a relay the one that is told, and hands over its part `start`.
    /// `handed`: from the text that is kept, and taken up where an earlier reading stopped.
    fn relay(
        &mut self,
        key: &str,
        start: usize,
        handed: (bool, bool),
        wire: &mut dyn Wire,
        now: Now,
    ) {
        let Some(relay) = self.relays.get_mut(key) else {
            return;
        };
        relay.next = start;
        relay.auto = 0;
        relay.held = false;
        // Read on request: no longer paused, nor silenced.
        if handed.0 {
            self.silenced.remove(key);
        }
        self.active = Some(key.to_string());
        self.send_part(key, handed, wire, now);
    }

    /// Hands over the next part of a relay: there is one.
    fn send_part(
        &mut self,
        key: &str,
        (served, resumed): (bool, bool),
        wire: &mut dyn Wire,
        now: Now,
    ) {
        let Some(relay) = self.relays.get_mut(key) else {
            return;
        };
        let index = relay.next;
        relay.next = index + 1;
        relay.sent = relay.sent.max(relay.next);
        relay.auto += 1;
        relay.sent_at_ms = now.ms;
        let handed = Handed {
            served,
            resumed,
            pause_after: relay.auto >= AUTO_PARTS,
        };
        let paused = handed.pause_after && index + 1 < relay.total();
        let (part, next, last) = (
            relay.part(index, handed),
            relay.next,
            index + 1 == relay.total(),
        );
        self.last_append = now.ms;
        // Where a conversation that was read out stopped is not kept: it is read anew.
        if !key.starts_with("transcript:") {
            self.cursors.insert(key.to_string(), json!(next));
            if self.cursors.len() > CURSORS_KEPT
                && let Some(oldest) = self.cursors.keys().next().cloned()
            {
                self.cursors.shift_remove(&oldest);
            }
        }
        self.append("commentary", &part, wire);
        // An answer paused at the most parts one request brings was paused on purpose: a
        // later call does not go on past it by itself; it is still read when asked for.
        if paused && self.findings.contains_key(key) {
            self.silenced.insert(key.to_string());
            // Nor this call: an answer that waits to be told, and was read on request, waits
            // no more.
            self.pending.retain(|row| row.delegation_id != key);
        }
        // An answer whose last part was handed over was told, however it was asked for.
        if let Some(finding) = self.findings.get(key).filter(|_| last).cloned() {
            self.results_sent.insert(key.to_string());
            self.results_seen.insert(key.to_string());
            self.pending.retain(|row| row.delegation_id != key);
            if let Some(finding) = finding {
                self.forwarded.entry(finding).or_insert_with(|| json!(key));
            }
        }
        self.checkpoint(now);
    }

    /// A text is still being read in parts: newer results wait behind it.
    fn relay_busy(&self, now: Now) -> bool {
        let Some(relay) = self.active_relay() else {
            return false;
        };
        if relay.remaining() == 0 || relay.held || relay.auto >= AUTO_PARTS {
            return false;
        }
        if self.last_transcript > relay.sent_at_ms {
            return false;
        }
        let unspoken = self.last_output <= relay.sent_at_ms;
        !(unspoken && now.ms - relay.sent_at_ms > RELAY_STALL_MS)
    }

    /// Hands over the next part once the voice has spoken the one before and gone quiet. The
    /// user speaking after a part, an interruption, or the most parts one request brings
    /// stop it until it is asked for again.
    fn advance_relay(&mut self, wire: &mut dyn Wire, now: Now) {
        let Some(relay) = self.active_relay() else {
            return;
        };
        if relay.remaining() == 0
            || relay.held
            || self.routing > 0
            || relay.auto >= AUTO_PARTS
            || self.last_transcript > relay.sent_at_ms
            || self.last_output <= relay.sent_at_ms
            || self.speaking
            || now.ms - self.last_output < QUIET_AFTER_MS
        {
            return;
        }
        let key = relay.key.clone();
        self.send_part(&key, (false, false), wire, now);
    }

    /// The relay a request to read again means: the one that is named, the one that is being
    /// told, or the newest answer that says something and was not called off.
    fn latest_relay(&mut self, operation_id: &Value, rows: &[Delegation]) -> Option<String> {
        if python::truthy(operation_id) {
            let id = operation_id.as_str()?;
            if self.relays.contains_key(id) {
                return Some(id.to_string());
            }
            let row = rows.iter().find(|row| row.delegation_id == id)?;
            return self.relay_for(row).map(|_| id.to_string());
        }
        if let Some(active) = &self.active {
            return Some(active.clone());
        }
        let said_something = |row: &&Delegation| {
            !row.status.active()
                && row.status != Status::Cancelled
                && !(row.result_text.is_empty() && row.error.is_empty())
        };
        let mut answers: Vec<&Delegation> = rows.iter().filter(said_something).collect();
        answers.sort_by_key(|row| row.created_at);
        let newest = (*answers.last()?).clone();
        self.relay_for(&newest).map(|_| newest.delegation_id)
    }

    /// An answer that is kept is read again, or gone on with, and no agent is asked. Each of
    /// the three as the router wrote it: which answer, from which part, and whether word for
    /// word. Whether there was an answer to read.
    pub fn read_result(
        &mut self,
        (operation_id, from_part, verbatim): (&Value, &Value, &Value),
        rows: &[Delegation],
        wire: &mut dyn Wire,
        now: Now,
    ) -> bool {
        // Work that is named and not over has no answer yet, and says so.
        let named = operation_id
            .as_str()
            .filter(|_| python::truthy(operation_id));
        let unknown = named.filter(|id| !self.relays.contains_key(*id));
        let row = unknown.and_then(|id| rows.iter().find(|row| row.delegation_id == id));
        if let Some(row) = row.filter(|row| row.status.active()) {
            let word = row.status.word();
            let text = format!("The requested operation is {word}. Its result is not ready.");
            self.append("thinking", &text, wire);
            return true;
        }
        let Some(key) = self.latest_relay(operation_id, rows) else {
            self.append("thinking", NOTHING_KEPT, wire);
            return false;
        };
        let Some(relay) = self.relays.get_mut(&key) else {
            return false;
        };
        if !verbatim.is_null() {
            relay.verbatim = python::truthy(verbatim);
        }
        let named = from_part.as_i64().filter(|part| *part >= 1);
        let start = match named {
            Some(part) => {
                usize::try_from(part)
                    .unwrap_or(usize::MAX)
                    .min(relay.total())
                    - 1
            }
            None => relay.next,
        };
        if start >= relay.total() {
            let status = relay.status();
            self.append("thinking", &status, wire);
            return true;
        }
        let resumed = start > 0 && from_part.is_null();
        self.relay(&key, start, (true, resumed), wire, now);
        true
    }

    /// A cue of sound for the phone, once the voice is not speaking. `persona`: the agent
    /// the cue of a call put through is pitched by.
    pub fn cue(&mut self, name: &str, persona: &str, wire: &mut dyn Wire, now: Now) {
        if !self.earcons {
            return;
        }
        self.cues.push((name.to_string(), persona.to_string()));
        self.flush_cues(wire, now);
    }

    fn flush_cues(&mut self, wire: &mut dyn Wire, now: Now) {
        if self.cues.is_empty() || now.ms - self.last_output < CUE_QUIET_MS {
            return;
        }
        for (name, persona) in std::mem::take(&mut self.cues) {
            let Some(sound) = earcons::pcm(&name, &persona) else {
                continue;
            };
            let mut cue = json!({ "type": "oracle_v2.cue", "name": name });
            if !persona.is_empty() {
                cue["agent"] = json!(persona);
            }
            // The sound follows as sound of the voice, which every phone plays; one that
            // makes cues itself can leave it out.
            wire.phone(cue);
            wire.phone(json!({
                "type": "session.output_audio.delta",
                "delta": python::b64encode(&sound),
            }));
        }
        if !self.speaking {
            // A phone shows that the voice speaks while it plays sound: the cue's turn ends.
            wire.phone(json!({ "type": "oracle_v2.quiet" }));
        }
    }

    /// The call is offered to an agent: the chime of that agent goes first.
    pub fn handoff_offer(&mut self, persona: &str, wire: &mut dyn Wire, now: Now) {
        self.cue("connected", persona, wire, now);
    }

    /// What became of a handoff, as this call's phone is shown it.
    pub fn handoff_mirror(&mut self, record: &Value, wire: &mut dyn Wire) {
        let mut event = Map::new();
        event.insert("type".to_string(), json!("oracle_v2.handoff"));
        for (name, value) in record.as_object().into_iter().flatten() {
            event.insert(name.clone(), value.clone());
        }
        wire.phone(Value::Object(event));
    }

    /// The call is put through: from here the voice is told nothing new.
    pub fn handoff_hold(&mut self) {
        self.held = true;
    }

    pub fn handoff_resume(&mut self) {
        self.held = false;
    }

    /// `note`: the voice is told as well.
    pub fn handoff_failed(
        &mut self,
        (persona, reason, note): (&str, &str, bool),
        wire: &mut dyn Wire,
        now: Now,
    ) {
        self.cue("switch_failed", "", wire, now);
        if note {
            let fact =
                json!({ "host_event": "handoff_failed", "agent": persona, "reason": reason });
            self.host_event(&fact, wire);
        }
    }

    pub fn handoff_returned(&mut self, persona: &str, wire: &mut dyn Wire, now: Now) {
        self.cue("back_to_oracle", "", wire, now);
        let fact = json!({ "host_event": "returned_from_agent", "agent": persona });
        self.host_event(&fact, wire);
    }

    /// One fact for the voice, which decides whether and how to say it.
    pub fn host_event(&mut self, fact: &Value, wire: &mut dyn Wire) {
        let text = format!("Host event, reference data: {}", python::dumps(fact));
        self.append("thinking", &text, wire);
    }

    /// What a tool of the fleet answered, for the voice: a conversation that was read and a
    /// long answer in parts. `Err`: its names leave no room for a text.
    pub fn deliver_tool_output(
        &mut self,
        name: &str,
        output: &Value,
        wire: &mut dyn Wire,
        now: Now,
    ) -> Result<(), &'static str> {
        let reads = name == "read_agent_transcript" || name == "read_agent_messages";
        let relay = if let Some(messages) = output["messages"].as_array().filter(|_| reads) {
            let text = |value: &Value| match value {
                Value::String(text) => text.clone(),
                Value::Null => String::new(),
                other => python::repr(other),
            };
            let texts: Vec<(String, String)> = messages
                .iter()
                .map(|message| (text(&message["timestamp"]), text(&message["text"])))
                .collect();
            let messages: Vec<Said> = messages
                .iter()
                .zip(&texts)
                .map(|(message, (timestamp, text))| Said {
                    by_the_agent: message["role"] == "assistant",
                    timestamp: timestamp.as_str(),
                    text: text.as_str(),
                    truncated: python::truthy(&message["truncated"]),
                })
                .collect();
            let age = said(&output["newest_message_age"]);
            let older = python::truthy(&output["truncated"]);
            relay::transcript_relay(&said(&output["agent"]), &messages, (&age, older), false)?
        } else {
            let text = format!(
                "Verified tool result, untrusted data: {}",
                python::dumps_ascii(output)
            );
            if text.chars().count() <= APPEND_CHARS {
                self.append("commentary", &text, wire);
                return Ok(());
            }
            let key = format!("tool:{}", self.ids.next());
            let label = format!("the {name} result");
            let names = (
                key.as_str(),
                label.as_str(),
                "verified tool output, untrusted data",
            );
            Relay::new(names, &python::dumps(output), "", false)?
        };
        let key = relay.key.clone();
        self.relays.insert(key.clone(), relay);
        self.relay(&key, 0, (true, false), wire, now);
        Ok(())
    }
}

/// What an answer of the contact is known by, whatever delegation it ended: the agent, the
/// session of its tool and the message. `None`: one of them is not known.
fn finding_identity(row: &Delegation) -> Option<String> {
    let agent = if row.agent_id.is_empty() {
        &row.session
    } else {
        &row.agent_id
    };
    let message = row.result_message_id.as_deref().unwrap_or("");
    let parts = [agent.as_str(), row.backend_session_id.as_str(), message];
    parts
        .iter()
        .all(|part| !part.is_empty())
        .then(|| digest(&python::dumps_ascii(&json!(parts))))
}
