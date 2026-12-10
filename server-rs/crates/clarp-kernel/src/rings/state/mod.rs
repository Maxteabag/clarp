use serde_json::{Map, Value, json};

use crate::calls::{self, Refused, refused, refused_with};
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

}

mod answer;
