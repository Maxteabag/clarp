use serde_json::{Map, Value, json};

use crate::calls::{self, Asker, Calls, Refused, refused, refused_with};
use crate::python;

use super::*;

impl Rings {
    /// From what is kept. `settings` is what [`Rings::settings`] gave.
    pub fn kept(rings: Vec<Ring>, audit: Vec<Value>, settings: &Value, voip: Vec<Value>) -> Self {
        Self {
            archived: Vec::new(),
            rings,
            audit,
            enabled: settings["enabled"].as_bool().unwrap_or(true),
            show_reason: settings["show_reason"].as_bool().unwrap_or(false),
            voip,
            prefs: Vec::new(),
        }
    }

    /// The rings, to be kept.
    pub fn rings(&self) -> &[Ring] {
        &self.rings
    }

    /// The trail, the oldest line first, to be kept.
    pub fn audit(&self) -> &[Value] {
        &self.audit
    }

    /// The tokens phones left for calls, to be kept.
    pub fn voip(&self) -> &[Value] {
        &self.voip
    }

    /// The owner's switches: whether agents may ring at all, and whether a locked phone
    /// shows why.
    pub fn settings(&self) -> Value {
        json!({ "enabled": self.enabled, "show_reason": self.show_reason })
    }

    /// Whether a locked phone shows why an agent calls.
    pub fn shows_reason(&self) -> bool {
        self.show_reason
    }

    /// The ring that rings now, when one does and it is not overdue: what a timer is set by.
    pub fn ringing(&self) -> Option<&Ring> {
        self.rings.iter().rev().find(|ring| ring.rings())
    }

    pub(super) fn write(&mut self, entry: Value, now_ms: i64, out: &mut Effects) {
        let mut line = Map::new();
        line.insert("at".to_string(), json!(now_ms));
        if let Value::Object(entry) = entry {
            line.extend(entry);
        }
        let line = Value::Object(line);
        self.audit.push(line.clone());
        if self.audit.len() > AUDIT_KEPT {
            let dropped = self.audit.len() - AUDIT_KEPT;
            self.audit.drain(..dropped);
        }
        out.audited.push(line);
        out.changed.audit = true;
    }

    /// The event, the push and the agent's notice for one change of a ring.
    pub(super) fn announce(ring: &Ring, kind: &'static str, now_ms: i64, out: &mut Effects) {
        out.events.push(ring.event(now_ms));
        out.pushes.push(Pushed {
            ring: ring.clone(),
            kind,
        });
        if let Some(text) = notice_of(kind, &ring.reason) {
            out.notices.push(Notice {
                agent_id: ring.agent_id.clone(),
                id: format!("{}:{}", ring.ring_id, ring.state),
                text,
            });
        }
    }

    /// Every ring that is overdue is missed from now on. Answers which became so.
    pub(super) fn settle(&mut self, now_ms: i64, out: &mut Effects) -> Vec<String> {
        self.settle_live(now_ms, out);
        let mut missed = Vec::new();
        for place in 0..self.rings.len() {
            if !self.rings[place].rings() || now_ms < self.rings[place].expires_at {
                continue;
            }
            self.rings[place].state = MISSED.to_string();
            self.rings[place].ended_at = Some(now_ms);
            self.rings[place].unheld();
            let ring = self.rings[place].clone();
            out.changed.rings = true;
            let entry = json!({
                "outcome": MISSED, "ring_id": ring.ring_id, "session": ring.session, "by": "timeout",
            });
            self.write(entry, now_ms, out);
            missed.push(ring);
        }
        for ring in &missed {
            Self::announce(ring, MISSED, now_ms, out);
        }
        missed.into_iter().map(|ring| ring.ring_id).collect()
    }

    /// The timer of a ring went: what is overdue is missed. Answers the rings that became so.
    pub fn timer(&mut self, now_ms: i64, out: &mut Effects) -> Vec<String> {
        self.settle(now_ms, out)
    }

    pub(super) fn place_of(&self, ring_id: &str) -> Result<usize, Refused> {
        let found = self.rings.iter().position(|ring| ring.ring_id == ring_id);
        found.ok_or_else(|| refused(404, "unknown call"))
    }

    /// The agent that calls. One proven by its turn rings as itself only.
    pub(super) fn caller(asked: &Asked, people: People) -> Result<Caller, Refused> {
        let named = python::strip(asked.agent);
        if !asked.turn_agent_id.is_empty() {
            let me = (people.known)(asked.turn_agent_id);
            let me = me.ok_or_else(|| refused(404, "unknown agent"))?;
            if !named.is_empty() && calls::named(named, people.roster, &[])?.agent_id != me.agent_id
            {
                return Err(refused(403, "an agent can only ring as itself"));
            }
            return Ok(me);
        }
        if named.is_empty() {
            return Err(refused(400, "agent required"));
        }
        let contact = calls::named(named, people.roster, &[])?;
        Ok((people.known)(&contact.agent_id).unwrap_or_else(|| Caller {
            session: contact.session.clone(),
            persona: contact.persona.clone(),
            agent_id: contact.agent_id.clone(),
            muted: false,
            can_call: true,
        }))
    }

    /// Whether this agent may ring now.
    pub(super) fn may_ring(&self, caller: &Caller, now_ms: i64) -> Result<(), Refused> {
        if !self.enabled {
            return Err(refused(403, "agent calls are turned off"));
        }
        if !caller.can_call {
            return Err(refused(403, "this agent cannot call"));
        }
        if caller.muted {
            return Err(refused(403, "this agent is muted"));
        }
        if self.rings.iter().any(Ring::rings) {
            return Err(refused(409, "the user is already being called"));
        }
        let mut own = self.rings.iter().rev();
        let own_ring =
            |ring: &&Ring| ring.agent_id == caller.agent_id && ring.of_the_user().is_none();
        if let Some(last) = own.find(own_ring)
            && now_ms - last.created_at < BETWEEN_MS
        {
            let wait = (BETWEEN_MS - (now_ms - last.created_at) + 999) / 1000;
            return Err(refused_with(
                429,
                "wait before calling again",
                json!({ "retry_after_s": wait }),
            ));
        }
        let this_hour = self.rings.iter();
        if this_hour
            .filter(|ring| ring.of_the_user().is_none() && now_ms - ring.created_at < HOUR_MS)
            .count()
            >= HOURLY_MOST
        {
            return Err(refused(429, "too many calls this hour"));
        }
        Ok(())
    }

    /// `POST /calls/ring`, its first half: whether this ring may be placed, as the kind of
    /// ring it asks to be. What is refused is written to the trail with the reason it gave.
    /// An admitted ring is placed ([`Rings::place`]), an ordinary one once its line is
    /// voiced: no other ring is admitted in between. One that asks to be held as a live
    /// voice call is admitted as that or not at all, never as an ordinary ring in its place.
    pub fn admit(
        &mut self,
        asked: &Asked,
        people: People,
        world: &World,
        now_ms: i64,
        out: &mut Effects,
    ) -> Result<Admission, Refused> {
        if names_live(asked.conversation_mode) {
            return self.admit_live(asked, people, world, now_ms, out);
        }
        let admitted = self.admit_ordinary(asked, people, world.opening, now_ms, out);
        admitted.map(Admission::Place)
    }

    /// The ring whose opening line is said, and whose answer starts an ordinary call.
    fn admit_ordinary(
        &mut self,
        asked: &Asked,
        people: People,
        proof: Option<&dyn opening::Proof>,
        now_ms: i64,
        out: &mut Effects,
    ) -> Result<Admitted, Refused> {
        let reason = one_line(asked.reason, REASON_MOST);
        let opening = one_line(asked.opening_line, OPENING_MOST);
        self.settle(now_ms, out);
        let mut generation = Value::Null;
        let mut who = (
            String::new(),
            String::new(),
            asked.turn_agent_id.to_string(),
        );
        let mut admitted = || -> Result<Caller, Refused> {
            // What is no way to hold a conversation is refused before anything else.
            live_asked(asked.conversation_mode)?;
            let caller = Self::caller(asked, people)?;
            who = (
                caller.session.clone(),
                caller.persona.clone(),
                caller.agent_id.clone(),
            );
            if reason.is_empty() {
                return Err(refused(400, "reason required"));
            }
            let listens = match asked.opening_mode {
                None => false,
                Some(Value::String(mode)) if mode == SAY => false,
                Some(Value::String(mode)) if mode == LISTEN_FIRST => true,
                Some(_) => return Err(refused(400, "unknown opening_mode")),
            };
            if opening.is_empty() {
                return Err(refused(400, "opening_line required"));
            }
            if !asked.event_context.is_null() {
                return Err(refused(400, "live_context_invalid"));
            }
            if listens {
                generation = proof.map_or(Value::Null, opening::Proof::generation);
                if generation.is_null() {
                    return Err(refused(
                        409,
                        "listen-first opening is unavailable: host identity unprovable; ring with opening_mode say",
                    ));
                }
            }
            self.may_ring(&caller, now_ms)?;
            Ok(caller)
        };
        match admitted() {
            Ok(caller) => Ok(Admitted {
                generation,
                caller,
                reason,
                opening,
                at: now_ms,
                answer_devices: Vec::new(),
                live: None,
            }),
            Err(why) => {
                let (session, persona, agent_id) = who;
                let entry = json!({
                    "outcome": "refused", "error": why.body["error"], "session": session,
                    "persona": persona, "agent_id": agent_id, "reason": reason,
                });
                self.write(entry, now_ms, out);
                Err(why)
            }
        }
    }

    /// Freeze the actual VoIP push destinations while the ring is placed. A ring held as a
    /// live voice call has no answer grace (issue 217 is for classic rings): it keeps its 45
    /// seconds and its own grant identity.
    pub fn for_voip(&self, mut admitted: Admitted, world: &World) -> Admitted {
        if admitted.is_live() {
            return admitted;
        }
        let phones = self.voip_recipients(false);
        admitted.answer_devices = self
            .pushed_as_calls(&phones, world)
            .into_iter()
            .map(|(principal, _, _)| principal)
            .collect();
        admitted
    }

    /// `POST /calls/ring`, its second half: the admitted ring rings. `opening_audio_url` is
    /// where its opening line is, voiced, or empty; `new_id` is a new id for it.
    pub fn place(
        &mut self,
        admitted: Admitted,
        opening_audio_url: &str,
        new_id: &str,
        now_ms: i64,
        out: &mut Effects,
    ) -> Ring {
        let Admitted {
            generation,
            caller,
            reason,
            opening,
            at,
            answer_devices,
            live,
        } = admitted;
        let duration = if answer_devices.is_empty() {
            RING_MS
        } else {
            ANSWER_GRACE_MS
        };
        let ring = Ring {
            opening_mode: if generation.is_null() {
                String::new()
            } else {
                LISTEN_FIRST.into()
            },
            generation,
            opening: Value::Null,
            ring_id: format!("rng_{new_id}"),
            session: caller.session,
            persona: caller.persona,
            agent_id: caller.agent_id,
            reason,
            opening_line: opening,
            opening_audio_url: opening_audio_url.to_string(),
            state: RINGING.to_string(),
            created_at: at,
            expires_at: at.saturating_add(duration),
            answer_devices,
            answer_receipts: Vec::new(),
            ended_at: None,
            answered_by: String::new(),
            call_id: String::new(),
            conversation_mode: live.as_ref().map_or_else(String::new, |_| LIVE.to_string()),
            live,
        };
        self.rings.push(ring.clone());
        if self.rings.len() > KEPT {
            let dropped = self.rings.len() - KEPT;
            self.rings.drain(..dropped);
        }
        out.changed.rings = true;
        let entry = json!({
            "outcome": RINGING, "ring_id": ring.ring_id, "session": ring.session,
            "persona": ring.persona, "agent_id": ring.agent_id, "reason": ring.reason,
        });
        self.write(entry, now_ms, out);
        Self::announce(&ring, "ring", now_ms, out);
        ring
    }

    /// What the one who rang is answered, once the phones were pushed: `delivery` is what
    /// became of that.
    pub fn rung(ring: &Ring, delivery: Value, now_ms: i64) -> Value {
        json!({
            "ok": true, "ring": ring.told(now_ms), "delivery": delivery,
            "summary": format!("Calling the user. The call rings for {} seconds.",
                               ring.expires_at.saturating_sub(ring.created_at) / 1000),
        })
    }

    /// A ring that rings ends as `state`. `own`: the agent that may end it, when only one may.
    fn end(
        &mut self,
        ring_id: &str,
        (state, by): (&'static str, &str),
        own: Option<&str>,
        now_ms: i64,
        out: &mut Effects,
    ) -> Result<Value, Refused> {
        self.settle(now_ms, out);
        let place = self.place_of(ring_id)?;
        let ring = &self.rings[place];
        if ring.of_the_user().is_some_and(|phone| phone != by) {
            return Err(refused(404, "unknown call"));
        }
        if own.is_some_and(|agent| !agent.is_empty() && ring.agent_id != agent) {
            return Err(refused(403, "an agent can only cancel its own call"));
        }
        if ring.state == state {
            return Ok(json!({ "ok": true, "ring": ring.told(now_ms), "changed": false }));
        }
        if !ring.rings() {
            return Err(over(ring, now_ms));
        }
        self.rings[place].state = state.to_string();
        self.rings[place].ended_at = Some(now_ms);
        self.rings[place].unheld();
        out.changed.rings = true;
        let ring = self.rings[place].clone();
        let entry = json!({
            "outcome": state, "ring_id": ring.ring_id, "session": ring.session, "by": by,
        });
        self.write(entry, now_ms, out);
        Self::announce(&ring, state, now_ms, out);
        Ok(json!({ "ok": true, "ring": ring.told(now_ms), "changed": true }))
    }

    /// `POST /calls/ring/decline`: the user does not take the call.
    pub fn decline(
        &mut self,
        (principal, ring_id): (&str, &str),
        now_ms: i64,
        out: &mut Effects,
    ) -> Result<Value, Refused> {
        self.end(ring_id, (DECLINED, principal), None, now_ms, out)
    }

    /// `POST /calls/ring/cancel`: the agent hangs up before the user answers. An agent
    /// proven by its turn cancels its own ring only; the owner's tools any.
    pub fn cancel(
        &mut self,
        (turn_agent_id, ring_id): (&str, &str),
        now_ms: i64,
        out: &mut Effects,
    ) -> Result<Value, Refused> {
        let ring = &self.rings[self.place_of(ring_id)?];
        if ring.of_the_user().is_some() {
            return Err(refused(404, "unknown call"));
        }
        if !ring.rings() {
            return Ok(json!({ "ok": true, "ring": ring.told(now_ms), "changed": false }));
        }
        let by = if turn_agent_id.is_empty() {
            "owner"
        } else {
            turn_agent_id
        };
        self.end(ring_id, (CANCELLED, by), Some(turn_agent_id), now_ms, out)
    }

    /// `POST /calls/ring/answer`: the user takes the call, as the ring was placed. For an
    /// ordinary ring a call starts with the agent on the floor, and the answer hands back the
    /// opening line to play first; the same phone asking again is given the same call, and
    /// another is told the call was answered elsewhere. For a ring held as a live voice call
    /// the phone is given its grant instead, and no call of the ordinary kind starts.
    pub fn answer(
        &mut self,
        calls: &mut Calls,
        asked: &Answer,
        given: Given,
        world: &World,
        at: calls::At,
        (out, of_calls): (&mut Effects, &mut calls::Effects),
    ) -> Result<Value, Refused> {
        self.answer_projected(
            calls,
            asked,
            (given, |_, answer| answer),
            world,
            at,
            (out, of_calls),
        )
    }

    /// Project a classic answer before saving its retry receipt.
    pub fn answer_projected(
        &mut self,
        calls: &mut Calls,
        asked: &Answer,
        (given, project): (Given, impl FnOnce(&Calls, Value) -> Value),
        world: &World,
        at: calls::At,
        (out, of_calls): (&mut Effects, &mut calls::Effects),
    ) -> Result<Value, Refused> {
        let now_ms = at.now_ms;
        self.settle(now_ms, out);
        let place = self.place_of(asked.ring_id)?;
        let ring = &self.rings[place];
        // A live ring is answered as before the grace: by its own refusals (`live_auth`,
        // `live_owner_conflict`), which the apps draw for a live call. So is an answer that
        // asks for a live call, or names a way of answering that is none: it is no classic
        // answer, and is refused first for that (`live_mode_conflict`), as by the Python Host.
        if ring.conversation_mode == LIVE || live_asked(asked.conversation_mode) != Ok(false) {
            return self
                .answer_uncached(calls, asked, given, world, at, (out, of_calls))
                .map(|answer| project(calls, answer));
        }
        let paired = asked.principal.starts_with("device_");
        if paired && !(world.device_ok)(asked.principal) {
            return Err(refused(403, "ring_not_for_device"));
        }
        // Classic CallKit retries supply the identity that older classic answers lacked.
        // Live has its own durable grant identity, and can report a retired grant safely.
        let retry = if paired && (!asked.request_id.is_null() || !asked.client_nonce.is_null()) {
            Some(live::intent(asked.request_id, asked.client_nonce)?)
        } else {
            None
        };
        if let Some((request_id, nonce)) = retry
            && let Some(held) = ring.answer_receipts.iter().find(|held| {
                held.principal == asked.principal
                    && held.request_id == request_id
                    && held.nonce == nonce
            })
        {
            return match held.status {
                Some(status) => Err(Refused {
                    status,
                    body: held.body.clone(),
                }),
                None => Ok(held.body.clone()),
            };
        }
        let grace = !ring.answer_devices.is_empty();
        let boundary = ring.created_at.saturating_add(RING_MS);
        let refusal = if !(grace || retry.is_some()) {
            None
        } else if ring.state == ANSWERED && ring.answered_by != asked.principal {
            Some(refused(409, "ring_answered_elsewhere"))
        } else if !ring.rings() && ring.state != ANSWERED {
            Some(refused(410, "ring_expired"))
        } else if ring.rings()
            && now_ms >= boundary
            && !ring
                .answer_devices
                .iter()
                .any(|device| device == asked.principal)
        {
            Some(refused(403, "ring_not_for_device"))
        } else {
            None
        };
        let answer = refusal
            .map_or_else(
                || self.answer_uncached(calls, asked, given, world, at, (&mut *out, of_calls)),
                Err,
            )
            .map(|answer| project(calls, answer));
        if let Some((request_id, nonce)) = retry {
            let ring = &mut self.rings[place];
            // A successful answer must remain replayable while its ring is kept.
            if ring.answer_receipts.len() == ANSWERS_KEPT
                && let Some(remove) = ring
                    .answer_receipts
                    .iter()
                    .position(|item| item.status.is_some())
            {
                ring.answer_receipts.remove(remove);
            }
            if ring.answer_receipts.len() < ANSWERS_KEPT {
                let (status, body) = match &answer {
                    Ok(body) => (None, body.clone()),
                    Err(why) => (Some(why.status), why.body.clone()),
                };
                ring.answer_receipts.push(AnswerReceipt {
                    principal: asked.principal.to_string(),
                    request_id: request_id.to_string(),
                    nonce: nonce.to_string(),
                    status,
                    body,
                });
                out.changed.rings = true;
            }
        }
        answer
    }

    fn answer_uncached(
        &mut self,
        calls: &mut Calls,
        asked: &Answer,
        given: Given,
        world: &World,
        at: calls::At,
        (out, of_calls): (&mut Effects, &mut calls::Effects),
    ) -> Result<Value, Refused> {
        let now_ms = at.now_ms;
        if self.is_live(asked.ring_id) {
            return self.answer_live(asked, (calls, given.minted), world, now_ms, out);
        }
        let live = live_asked(asked.conversation_mode)?;
        let known = self.rings.iter().any(|ring| ring.ring_id == asked.ring_id);
        if known && live {
            // A ring is answered as it was placed, and this one is no live voice call.
            return Err(refused(409, "live_mode_conflict"));
        }
        let place = self.place_of(asked.ring_id)?;
        let ring = &self.rings[place];
        if ring.state == ANSWERED {
            if ring.answered_by != asked.principal {
                return Err(refused(409, "the call was answered elsewhere"));
            }
            if asked.opening_mode.is_some_and(|m| m == LISTEN_FIRST)
                && !ring.opening.is_null()
                && ring.opening["state"] != "fallback"
            {
                let generation = world
                    .opening
                    .map_or(Value::Null, opening::Proof::generation);
                if opening::breach(&ring.generation, &generation).is_some()
                    || opening::breach(&ring.opening["fence"]["host_gen"], &generation).is_some()
                    || !ring.opening["retired"].is_null()
                    || !ring.opening["identity_breach"].is_null()
                {
                    return Err(over(ring, now_ms));
                }
            }
            let call = calls.by_id(&ring.call_id, now_ms).unwrap_or(Value::Null);
            return Ok(Self::answered(
                ring,
                call,
                false,
                asked.opening_mode,
                now_ms,
            ));
        }
        if !ring.rings() {
            return Err(over(ring, now_ms));
        }
        let mut placed = json!({
            "ring_id": ring.ring_id, "reason": ring.reason, "opening_line": ring.opening_line,
        });
        let capable = asked.opening_mode.is_some_and(|mode| mode == LISTEN_FIRST);
        let listen = ring.opening_mode == LISTEN_FIRST;
        let generation = if listen {
            let first = world
                .opening
                .map_or(Value::Null, opening::Proof::generation);
            let second = world
                .opening
                .map_or(Value::Null, opening::Proof::generation);
            let proven = if first == second { first } else { Value::Null };
            if let Some(cause) = opening::breach(&ring.generation, &proven) {
                let ring = &mut self.rings[place];
                ring.state = MISSED.into();
                ring.ended_at = Some(now_ms);
                let ring = ring.clone();
                out.changed.rings = true;
                self.write(json!({"outcome":"refused","error":"the call is over","ring_id":ring.ring_id,"cause":cause,"by":asked.principal}),now_ms,out);
                out.events.push(ring.event(now_ms));
                out.pushes.push(Pushed {
                    ring: ring.clone(),
                    kind: "missed",
                });
                return Err(over(&ring, now_ms));
            }
            if capable {
                placed["opening_mode"] = json!(LISTEN_FIRST);
            }
            proven
        } else {
            Value::Null
        };
        let asker = Asker {
            caller: asked.principal,
            by: &ring.session,
            ..Asker::default()
        };
        let agents = [ring.session.clone()];
        let started = calls.start(
            asker,
            (&agents, &ring.ring_id, Some(placed)),
            (given.roster, given.new_id),
            at,
            of_calls,
        )?;
        let call = started["call"].clone();
        let ring = &mut self.rings[place];
        ring.state = ANSWERED.to_string();
        ring.ended_at = Some(now_ms);
        ring.answered_by = asked.principal.to_string();
        ring.call_id = call["call_id"].as_str().unwrap_or("").to_string();
        if let Some(proof) = world.opening.filter(|_| listen) {
            let token = if capable {
                format!("opn_{}", python::first(given.minted.ticket, 32))
            } else {
                String::new()
            };
            let nonce = if capable {
                format!("own_{}", python::first(given.minted.nonce, 32))
            } else {
                String::new()
            };
            let before = proof.generation();
            let after = proof.generation();
            let proven = if before == after { before } else { Value::Null };
            let late = opening::breach(&generation, &proven);
            ring.opening = opening::record(
                opening::Record {
                    ring,
                    principal: asked.principal,
                    host: world.host_id,
                    token: &token,
                    nonce: &nonce,
                    now: now_ms,
                    generation: if late.is_some() {
                        Value::Null
                    } else {
                        generation
                    },
                },
                proof,
            );
            if let Some(cause) = late {
                ring.opening["retired"] = json!({"reason":cause,"at":now_ms});
                ring.opening["identity_breach"] = json!({"cause":cause,"at":now_ms});
                if ring.opening["state"] != "fallback" {
                    ring.opening["state"] = json!("unknown");
                }
                out.changed.rings = true;
                let ring = ring.clone();
                self.write(json!({"outcome":"refused","error":"the call is over","ring_id":ring.ring_id,"cause":cause,"by":asked.principal,"call_id":ring.call_id}),now_ms,out);
                let _ = calls.end(
                    Asker {
                        caller: asked.principal,
                        call_id: &ring.call_id,
                        by: &ring.session,
                        ..Default::default()
                    },
                    at,
                    of_calls,
                );
                Self::announce(&ring, ANSWERED, now_ms, out);
                return Err(over(&ring, now_ms));
            }
        }
        out.changed.rings = true;
        let ring = ring.clone();
        let entry = json!({
            "outcome": ANSWERED, "ring_id": ring.ring_id, "session": ring.session,
            "by": asked.principal, "call_id": ring.call_id,
        });
        self.write(entry, now_ms, out);
        Self::announce(&ring, ANSWERED, now_ms, out);
        Ok(Self::answered(
            &ring,
            call,
            true,
            asked.opening_mode,
            now_ms,
        ))
    }

    pub(super) fn answered(
        ring: &Ring,
        call: Value,
        changed: bool,
        opening_mode: Option<&Value>,
        now_ms: i64,
    ) -> Value {
        if opening_mode.is_some_and(|m| m == LISTEN_FIRST)
            && !ring.opening.is_null()
            && ring.opening["state"] != "fallback"
        {
            return json!({"ok":true,"ring":ring.told(now_ms),"call":call,"changed":changed,"opening":opening::public(&ring.opening,true)});
        }
        let mut opening = json!({
            "text": ring.opening_line, "audio_url": ring.opening_audio_url,
            "session": ring.session, "persona": ring.persona,
        });
        // A phone that says how it would open is told how this ring opens: its line is said.
        if opening_mode.is_some() {
            opening["mode"] = json!(SAY);
        }
        json!({
            "ok": true, "ring": ring.told(now_ms), "call": call, "changed": changed,
            "opening": opening,
        })
    }

    /// `GET /calls/ring/settings`: the owner's switches and the newest of the trail.
    pub fn shown(&self) -> Value {
        let newest: Vec<&Value> = self.audit.iter().rev().take(AUDIT_SHOWN).collect();
        json!({ "ok": true, "settings": self.settings(), "audit": newest })
    }

    /// `POST /calls/ring/settings`: the owner turns rings on or off, or says whether a
    /// locked phone shows why an agent calls.
    pub fn change(
        &mut self,
        said: &Value,
        now_ms: i64,
        out: &mut Effects,
    ) -> Result<Value, Refused> {
        if let Some(enabled) = said.get("enabled") {
            let Some(enabled) = enabled.as_bool() else {
                return Err(refused(400, "enabled must be true or false"));
            };
            self.enabled = enabled;
            out.changed.settings = true;
            self.write(
                json!({ "outcome": "settings", "enabled": enabled }),
                now_ms,
                out,
            );
        }
        if let Some(show) = said.get("show_reason") {
            let Some(show) = show.as_bool() else {
                return Err(refused(400, "show_reason must be true or false"));
            };
            self.show_reason = show;
            out.changed.settings = true;
            self.write(
                json!({ "outcome": "settings", "show_reason": show }),
                now_ms,
                out,
            );
        }
        Ok(self.shown())
    }

    /// `POST /calls/ring/voip-token`: a phone leaves the token an incoming call would be
    /// pushed to, one for each phone; an empty token forgets it. `modes`: the ways it can
    /// hold a ring's conversation, when it says.
    pub fn voip_token(
        &mut self,
        principal: &str,
        (token, environment, modes): (&str, &str, &Value),
        now_ms: i64,
        out: &mut Effects,
    ) -> Result<Value, Refused> {
        let token = python::strip(token).to_lowercase();
        let environment = if environment.to_lowercase() == "sandbox" {
            "sandbox"
        } else {
            "production"
        };
        let signs = token.chars().count();
        let hex = token
            .chars()
            .all(|sign| sign.is_ascii_digit() || ('a'..='f').contains(&sign));
        if !token.is_empty() && !((32..=200).contains(&signs) && hex) {
            return Err(refused(400, "token must be hex"));
        }
        let modes = declared_modes(modes)?;
        let place = self
            .voip
            .iter()
            .position(|row| row["principal"] == principal);
        if token.is_empty() {
            if let Some(place) = place {
                self.voip.remove(place);
            }
        } else {
            let mut row = json!({
                "principal": principal, "token": token, "environment": environment,
                "updated_at": now_ms,
            });
            if !modes.is_empty() {
                row["supported_conversation_modes"] = json!(modes);
            }
            match place {
                Some(place) => self.voip[place] = row,
                None => self.voip.push(row),
            }
        }
        out.changed.voip = true;
        Ok(json!({ "ok": true, "registered": !token.is_empty() }))
    }
}

