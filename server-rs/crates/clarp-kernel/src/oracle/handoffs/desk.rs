//! Oracle handoff `Desk` state-machine methods and parent-finalization helpers.

use super::*;

/// Whether a handoff that is not the phone's newest may still be ended by its own number:
/// a way back that failed leaves the phone with the agent, and it must be able to end that.
fn finalizes_parent(book: &Book, record: &Record, phase: &str) -> bool {
    let active = book.active().map(|active| active.handoff_id.as_str());
    phase == "abandon" && active == Some(&record.handoff_id)
}

/// Whether this is the name of a handoff: `hof_` and thirty-two signs of a number in
/// sixteens, in small letters.
fn is_name(name: &str) -> bool {
    let sixteens = |sign: u8| sign.is_ascii_digit() || (b'a'..=b'f').contains(&sign);
    name.strip_prefix("hof_")
        .is_some_and(|rest| rest.len() == 32 && rest.bytes().all(sixteens))
}

impl Desk {
    fn work<'a>(&'a mut self, principal: &'a str, now: i64) -> Work<'a> {
        Work {
            host_id: &self.host_id,
            principal,
            book: self.books.entry(principal.to_string()).or_default(),
            calls: &mut self.calls,
            now,
            told: Vec::new(),
            last: None,
        }
    }

    /// A phone's book is kept once it has a record: asking about a phone keeps nothing.
    fn tidy(&mut self, principal: &str) {
        let empty = |book: &Book| book.generation == 0 && book.records.is_empty();
        if self.books.get(principal).is_some_and(empty) {
            self.books.remove(principal);
        }
    }

    /// A call of the Oracle was opened. Its phone is told which call this is, where it
    /// asked for handoffs; and what was offered to another call of the phone is over, as
    /// is a talk with an agent the phone came back from by itself.
    pub fn register(&mut self, call: Call, now: i64) -> Vec<Effect> {
        let principal = call.principal.clone();
        let host_id = self.host_id.clone();
        let mut told = Vec::new();
        if call.capable {
            let identity = call.identity(&host_id, now);
            let session = ToCall::Session(identity);
            told.push(Effect::Call(call.voice_session_id.clone(), session));
        }
        self.calls.insert(principal.clone(), call.clone());
        let mut work = self.work(&principal, now);
        let open: Vec<Record> = work.book.records.clone();
        for record in open.iter().filter(|record| !over(&record.state)) {
            // As it stands now: what was done for an earlier record may have ended it.
            let Some(record) = work.book.find(&record.handoff_id).cloned() else {
                continue;
            };
            let offered = matches!(record.state.as_str(), "offered" | "preparing");
            if over(&record.state) {
                continue;
            }
            if record.outward() {
                if offered && record.oracle.voice_session_id != call.voice_session_id {
                    work.set(&record.handoff_id, "cancelled", "superseded");
                } else if record.state == "active" && call.handoff_id.is_empty() {
                    work.set(&record.handoff_id, "ended", "client_returned");
                }
            } else if call.handoff_id != record.handoff_id && offered {
                // The talk with the agent it was the way back of is not ended here: where
                // the phone came back by itself that talk was ended a moment ago, in its
                // own turn, which comes before its way back's.
                work.set(&record.handoff_id, "cancelled", "superseded");
            }
        }
        told.append(&mut work.told);
        self.tidy(&principal);
        told
    }

    /// A call of the Oracle was closed: where it is still the phone's open call.
    pub fn unregister(&mut self, principal: &str, voice_session_id: &str) {
        let this = |call: &Call| call.voice_session_id == voice_session_id;
        if self.calls.get(principal).is_some_and(this) {
            self.calls.remove(principal);
        }
    }

    /// Whose call somebody acts on: a phone on its own; the administrator on the one it
    /// names, or on the one there is.
    fn whose(&self, caller: &str, named: Option<&str>, returning: bool) -> Result<String, Refused> {
        if caller != ADMINISTRATOR {
            return Ok(caller.to_string());
        }
        if let Some(named) = named.filter(|named| !named.is_empty()) {
            return Ok(named.to_string());
        }
        let found: Vec<&String> = if returning {
            let with_an_agent = |(_, book): &(&String, &Book)| book.active().is_some();
            let books = self.books.iter().filter(with_an_agent);
            books.map(|(principal, _)| principal).collect()
        } else {
            self.calls.keys().collect()
        };
        match found.as_slice() {
            [one] => Ok((*one).clone()),
            [] if returning => Err(Refused::plainly(404, "no active handoff")),
            [] => Err(Refused::plainly(404, "no live Oracle call")),
            _ => Err(Refused::plainly(409, "several live calls")),
        }
    }

    /// Offers a handoff: of the caller's call to the agent `target` names, or, where it
    /// names the Oracle, of the phone's talk with an agent back to the Oracle. `agent`
    /// says which agent a name means, or why none. `id` is the name the handoff gets.
    /// Says whose handoff it is and its name.
    pub fn offer(
        &mut self,
        (caller, named): (&str, Option<&str>),
        target: &Value,
        agent: impl FnOnce(&str) -> Result<Agent, String>,
        id: &str,
        now: i64,
    ) -> (Result<(String, String), Refused>, Vec<Effect>) {
        let wanted = python::strip(&said(target)).to_string();
        if wanted.is_empty() {
            return (Err(Refused::plainly(400, "agent required")), Vec::new());
        }
        let returning = python::casefold(&wanted) == "oracle";
        let who = match self.whose(caller, named, returning) {
            Ok(who) => who,
            Err(refused) => return (Err(refused), Vec::new()),
        };
        let mut work = self.work(&who, now);
        let offered = Self::offered(&mut work, &wanted, returning, agent, id);
        let told = std::mem::take(&mut work.told);
        self.tidy(&who);
        (offered.map(|()| (who, id.to_string())), told)
    }

    fn offered(
        work: &mut Work<'_>,
        wanted: &str,
        returning: bool,
        agent: impl FnOnce(&str) -> Result<Agent, String>,
        id: &str,
    ) -> Result<(), Refused> {
        let in_progress = || Refused::plainly(409, "handoff in progress");
        let activating = |record: &Record| record.state == "activating";
        if work.book.records.iter().any(activating) {
            return Err(in_progress());
        }
        if returning {
            let Some(parent) = work.book.active().cloned() else {
                return Err(Refused::plainly(404, "no active handoff"));
            };
            let on_its_way = |record: &Record| {
                waits_ms(&record.state).is_some() && record.parent_handoff_id == parent.handoff_id
            };
            if work.book.records.iter().any(on_its_way) {
                return Err(in_progress());
            }
            let whom = (parent.agent.clone(), parent.oracle.clone());
            let record = work.new_offer(id, "agent_to_oracle", whom, &parent.handoff_id);
            work.emit(&record);
            return Ok(());
        }
        let agent = agent(wanted).map_err(|why| {
            let status = if why == "unknown agent" { 404 } else { 409 };
            Refused::plainly(status, &why)
        })?;
        let Some(call) = work.calls.get(work.principal).cloned() else {
            return Err(Refused::plainly(404, "no live Oracle call"));
        };
        if !call.capable {
            return Err(Refused::plainly(409, "handoff_unsupported"));
        }
        // What was offered before and not yet activated is over.
        let older: Vec<String> = work.book.records.iter().map(named).collect();
        for older in older {
            let offered =
                |record: &Record| matches!(record.state.as_str(), "offered" | "preparing");
            if work.book.find(&older).is_some_and(offered) {
                work.set(&older, "cancelled", "superseded");
            }
        }
        let oracle = Left {
            voice_session_id: call.voice_session_id.clone(),
            provider_session: call.provider_session,
            thread_id: call.thread_id,
        };
        let record = work.new_offer(id, "oracle_to_agent", (agent, oracle), "");
        work.tell(
            &call.voice_session_id,
            ToCall::Offer(record.agent.persona.clone()),
        );
        work.emit(&record);
        Ok(())
    }

    /// Whether whoever asked for a handoff need wait no longer: it is over, or, where it
    /// was to an agent, the phone is with the agent.
    pub fn settled(&self, who: &str, handoff_id: &str) -> bool {
        let record = self.books.get(who).and_then(|book| book.find(handoff_id));
        record.is_none_or(|record| {
            over(&record.state) || (record.state == "active" && record.outward())
        })
    }

    /// What whoever asked for a handoff is answered: `waited` where they were kept waiting
    /// for the phone. `None`: there is no such handoff.
    pub fn outcome(
        &self,
        who: &str,
        handoff_id: &str,
        waited: bool,
        now: i64,
    ) -> Option<Result<Value, Refused>> {
        let record = self.books.get(who)?.find(handoff_id)?;
        let wire = shown(&self.calls, record, now);
        let (state, reason) = (record.state.as_str(), record.reason.as_str());
        let done = state == "active" || record.is("ended", "returned");
        Some(if done || (!waited && state == "offered") {
            Ok(json!({
                "ok": true, "handoff_id": record.handoff_id, "state": state, "handoff": wire,
            }))
        } else if state == "broken" {
            let why = "the handoff broke and the call could not be resumed";
            Err(Refused::with(409, why, wire))
        } else if over(state) {
            let why = format!("the handoff did not happen ({state}: {reason})");
            Err(Refused::with(409, &why, wire))
        } else {
            Err(Refused::with(
                504,
                &format!("the handoff is still {state}"),
                wire,
            ))
        })
    }

    /// A phone says how far it is with a handoff. The same said again is answered as it
    /// was, and changes nothing.
    pub fn ack(
        &mut self,
        caller: &str,
        body: &Value,
        now: i64,
    ) -> (Result<Value, Refused>, Vec<Effect>) {
        let handoff_id = said(&body["handoff_id"]);
        let (phase, reason) = (said(&body["phase"]), said(&body["reason"]));
        let generation = body["generation"]
            .as_i64()
            .filter(|_| !body["generation"].is_f64());
        let (true, true, Some(generation)) = (
            is_name(&handoff_id),
            PHASES.contains(&phase.as_str()),
            generation,
        ) else {
            let why = "handoff_id, generation and a known phase are required";
            return (Err(Refused::plainly(400, why)), Vec::new());
        };
        let has = |book: &Book| book.find(&handoff_id).is_some();
        let principal = if caller == ADMINISTRATOR {
            let found = self.books.iter().find(|(_, book)| has(book));
            found.map(|(principal, _)| principal.clone())
        } else {
            Some(caller.to_string()).filter(|caller| self.books.get(caller).is_some_and(has))
        };
        let Some(principal) = principal else {
            return (Err(Refused::plainly(404, "unknown_handoff")), Vec::new());
        };
        let mut work = self.work(&principal, now);
        let Some(record) = work.book.find(&handoff_id).cloned() else {
            return (Err(Refused::plainly(404, "unknown_handoff")), Vec::new());
        };
        let said_before = (generation, phase.clone());
        if record.acks.contains(&said_before) {
            return (Ok(json!({ "handoff": work.shown(&record) })), Vec::new());
        }
        let older = record.generation < work.book.generation;
        if generation != record.generation
            || (older && !finalizes_parent(work.book, &record, &phase))
        {
            let stale = Refused::with(409, "stale_generation", work.shown(&record));
            return (Err(stale), Vec::new());
        }
        if !work.apply(&handoff_id, &phase, &reason) {
            let illegal = Refused::with(409, "illegal_transition", work.shown(&record));
            return (Err(illegal), work.told);
        }
        if let Some(at) = work.book.at(&handoff_id) {
            work.book.records[at].acks.push(said_before);
        }
        work.book.retain();
        // As the step left it: also where the book let go of it at once.
        let left = work
            .last
            .take()
            .filter(|last| last.handoff_id == handoff_id);
        let after = work.book.find(&handoff_id).cloned().or(left);
        let answer = json!({ "handoff": after.map(|record| work.shown(&record)) });
        (Ok(answer), work.told)
    }

    /// What a phone is shown of its handoffs: the newest, and the one it is with an agent
    /// by.
    pub fn snapshot(&self, principal: &str, now: i64) -> Value {
        let book = self.books.get(principal);
        let newest = book.and_then(|book| book.records.last());
        let active = book.and_then(Book::active);
        let shown = |record: Option<&Record>| record.map(|record| shown(&self.calls, record, now));
        json!({
            "principal": principal, "host_id": self.host_id, "server_now": now,
            "handoff": shown(newest), "active": shown(active),
        })
    }

    /// The deadlines that stand: for each handoff in a state that has a time, its name,
    /// the moment, and the revision it stands for; the earliest first.
    pub fn deadlines(&self) -> Vec<(String, String, i64, i64)> {
        let mut stand = Vec::new();
        for (principal, book) in &self.books {
            for record in &book.records {
                if let Some(deadline) = record
                    .deadline
                    .filter(|_| waits_ms(&record.state).is_some())
                {
                    let name = record.handoff_id.clone();
                    stand.push((principal.clone(), name, deadline, record.revision));
                }
            }
        }
        stand.sort_by_key(|(_, _, deadline, _)| *deadline);
        stand
    }

    /// A deadline passed.
    pub fn expire(
        &mut self,
        principal: &str,
        handoff_id: &str,
        revision: i64,
        now: i64,
    ) -> Vec<Effect> {
        let mut work = self.work(principal, now);
        work.expire(handoff_id, revision);
        let told = std::mem::take(&mut work.told);
        self.tidy(principal);
        told
    }

    /// The Host started again: no call is open, and for a handoff that was in the middle
    /// of a step the time of that step runs anew.
    pub fn recovered(&mut self, now: i64) {
        self.calls.clear();
        for book in self.books.values_mut() {
            for record in &mut book.records {
                if let Some(waits) = waits_ms(&record.state) {
                    record.deadline = Some(now + waits);
                }
            }
            book.retain();
        }
    }
}
