//! Live call join, lifecycle transitions, close, and mode-switch rules for [`Rings`].

use super::*;

impl Rings {
    /// The call of this id, when a ring has one.
    fn call(&self, call_id: &str) -> Option<usize> {
        let of_the_call = |ring: &Ring| {
            let live = ring.live.as_ref();
            !call_id.is_empty() && live.is_some_and(|live| live.call_id == call_id)
        };
        self.rings.iter().position(of_the_call)
    }

    /// The first thing a phone says on the socket of a call: its join, with the grant. Every
    /// part of it is held against the ring before anything is opened, and its ticket is used
    /// up for good, whatever becomes of the session. `Err`: the code it is refused with.
    pub fn join(
        &mut self,
        principal: &str,
        event: &Value,
        world: &World,
        now_ms: i64,
        out: &mut Effects,
    ) -> Result<Joined, &'static str> {
        const CONFLICT: &str = "live_owner_conflict";
        const STALE: &str = "live_call_stale";
        const NAMED: [&str; 9] = [
            "protocol",
            "host_id",
            "ring_id",
            "call_id",
            "call_epoch",
            "attempt_id",
            "context_digest",
            "owner_nonce",
            "join_ticket",
        ];
        let said = event.as_object().ok_or(CONFLICT)?;
        if event["type"] != "agent_live.join" || !NAMED.iter().all(|name| said.contains_key(*name))
        {
            return Err(CONFLICT);
        }
        let place = self.call(event["call_id"].as_str().unwrap_or(""));
        let place = place.ok_or(CONFLICT)?;
        let ring = &self.rings[place];
        let none = Live::default();
        let live = ring.live.as_deref().unwrap_or(&none);
        let nonce = event["owner_nonce"].as_str().ok_or(CONFLICT)?;
        if ring.answered_by != principal
            || !same(&live.owner_nonce, nonce)
            || event["attempt_id"] != live.attempt_id.as_str()
        {
            return Err(CONFLICT);
        }
        // What is no number is a join that is not well made, and not one that came late.
        let protocol = counted(&event["protocol"]).ok_or(CONFLICT)?;
        let epoch = counted(&event["call_epoch"]).ok_or(CONFLICT)?;
        if protocol != live_call::PROTOCOL
            || event["host_id"] != world.host_id
            || event["ring_id"] != ring.ring_id.as_str()
            || epoch != live.call_epoch
            || event["context_digest"] != live.context_digest.as_str()
        {
            return Err(STALE);
        }
        let ticket = event["join_ticket"].as_str().ok_or(CONFLICT)?;
        if !same(&live.join_ticket, ticket) {
            return Err(CONFLICT);
        }
        if live.join_consumed {
            return Err("live_join_consumed");
        }
        if live.retired_reason == JOIN_EXPIRED {
            return Err(JOIN_EXPIRED);
        }
        if live.phase != WAITING {
            return Err(STALE);
        }
        if now_ms >= live.join_expires_at {
            return Err(JOIN_EXPIRED);
        }
        if !(world.device_ok)(principal) {
            return Err("live_auth");
        }
        let joined = Joined {
            ring_id: ring.ring_id.clone(),
            agent_id: ring.agent_id.clone(),
            call_id: live.call_id.clone(),
            call_epoch: live.call_epoch,
            attempt_id: live.attempt_id.clone(),
            context_digest: live.context_digest.clone(),
            snapshot: live.snapshot.clone(),
            principal: principal.to_string(),
            model: live.running().to_string(),
        };
        if let Some(live) = self.rings[place].live.as_mut() {
            live.join_consumed = true;
            live.phase = CONNECTING.to_string();
        }
        out.changed.rings = true;
        let entry = json!({
            "outcome": "live_joined", "ring_id": joined.ring_id, "by": principal,
            "live_call_id": joined.call_id,
        });
        self.write(entry, now_ms, out);
        Ok(joined)
    }

    /// The call a control of its phone is about. Whatever does not fit (the call, the phone,
    /// the nonce, the attempt) is refused in one way, so that nobody learns of a call that is
    /// not theirs.
    fn owned(&self, principal: &str, data: &Value) -> Result<usize, Refused> {
        let named = |name: &str| data[name].as_str().filter(|text| !text.is_empty());
        let (Some(call_id), Some(nonce), Some(attempt)) =
            (named("call_id"), named("owner_nonce"), named("attempt_id"))
        else {
            return Err(no_request());
        };
        let place = self.call(call_id).ok_or_else(not_the_owner)?;
        let ring = &self.rings[place];
        let none = Live::default();
        let live = ring.live.as_deref().unwrap_or(&none);
        if ring.answered_by != principal
            || !same(&live.owner_nonce, nonce)
            || live.attempt_id != attempt
        {
            return Err(not_the_owner());
        }
        Ok(place)
    }

    /// Whether the call of this id and epoch still has its authority: what its session asks
    /// before it does anything for the call.
    pub fn holds(&self, call_id: &str, call_epoch: i64) -> bool {
        let live = self
            .call(call_id)
            .and_then(|place| self.rings[place].live.as_deref());
        live.is_some_and(|live| live.call_epoch == call_epoch && live.holds())
    }

    /// The session of a call writes on its ring, while the call has its authority.
    fn session(
        &mut self,
        (call_id, call_epoch): (&str, i64),
        change: impl FnOnce(&mut Live) -> bool,
        out: &mut Effects,
    ) -> bool {
        if !self.holds(call_id, call_epoch) {
            return false;
        }
        let live = self
            .call(call_id)
            .and_then(|place| self.rings[place].live.as_mut());
        let changed = live.is_some_and(|live| change(live));
        out.changed.rings |= changed;
        changed
    }

    /// The voice of a call is given its opening: once. `false`: it was given before, or the
    /// call has no authority any more, and the opening is not given.
    pub fn opening(&mut self, call: (&str, i64), out: &mut Effects) -> bool {
        let consume = |live: &mut Live| {
            if live.opening_consumed {
                return false;
            }
            live.opening_consumed = true;
            live.phase = READY.to_string();
            true
        };
        self.session(call, consume, out)
    }

    /// The voice took the opening: the call is under way.
    pub fn under_way(&mut self, call: (&str, i64), out: &mut Effects) -> bool {
        let activate = |live: &mut Live| {
            live.phase = ACTIVE.to_string();
            true
        };
        self.session(call, activate, out)
    }

    /// The user's sound went to the voice.
    pub fn heard(&mut self, call: (&str, i64), out: &mut Effects) -> bool {
        let forward = |live: &mut Live| {
            live.audio_forwarded = true;
            true
        };
        self.session(call, forward, out)
    }

    /// The session of a call ends it: its authority is retired on the ring first.
    pub fn retired(&mut self, call: (&str, i64), reason: &str, out: &mut Effects) -> bool {
        self.session(call, |live| live.retire(reason), out)
    }

    /// When a Host starts, no call of an earlier one has a session: what was joined then is
    /// over (the Python Host's `agent_rings.recover_joined_live_calls`). A call that was
    /// granted and not yet joined keeps its minute. Which calls were retired so.
    pub fn orphaned(&mut self, out: &mut Effects) -> Vec<String> {
        let mut ended = Vec::new();
        for ring in &mut self.rings {
            let Some(live) = ring.live.as_mut() else {
                continue;
            };
            if live.holds() && live.phase != WAITING && live.retire(HOST_RESTART) {
                ended.push(live.call_id.clone());
                out.changed.rings = true;
            }
        }
        ended
    }

    /// `POST /calls/ring/live/close`: the phone hangs up. The call is retired on its ring
    /// first; its session, named beside the answer, is to be stopped after. The request that
    /// closed a call may be asked again and is answered the same; any other is too late.
    pub fn close(
        &mut self,
        principal: &str,
        data: &Value,
        world: &World,
        now_ms: i64,
        out: &mut Effects,
    ) -> Result<(Value, String), Refused> {
        if !world.a_phone(principal) {
            return Err(refused(403, "live_auth"));
        }
        if !data.is_object() {
            return Err(no_request());
        }
        let place = self.owned(principal, data)?;
        let epoch = live_call::epoch(data.get("call_epoch"))?;
        let reason = data["reason"].as_str().unwrap_or("");
        let request_id = live_call::request_id(&data["request_id"]);
        let (true, Some(request_id)) = (live_call::CLOSE_REASONS.contains(&reason), request_id)
        else {
            return Err(no_request());
        };
        let fingerprint =
            json!({ "request_id": request_id, "call_epoch": epoch, "reason": reason });
        let ring_id = self.rings[place].ring_id.clone();
        let Some(live) = self.rings[place].live.as_mut() else {
            return Err(not_the_owner());
        };
        match &live.close_receipt {
            Some(receipt) => {
                // Only the request that closed it is answered again, and as it was made.
                if receipt["request_id"] != request_id {
                    return Err(stale());
                }
                if *receipt != fingerprint {
                    return Err(no_request());
                }
            }
            None if epoch != live.call_epoch => return Err(stale()),
            None => {}
        }
        let mut changed = live.retire(reason);
        // A switch to an ordinary call that has not started it yet is called off.
        if !live.fallback_request_id.is_empty() && live.phase == RETIRED && !live.fallback_cancelled
        {
            live.fallback_cancelled = true;
            changed = true;
        }
        if live.close_receipt.is_none() && live.phase == RETIRED {
            live.close_receipt = Some(fingerprint);
            changed = true;
        }
        let call_id = live.call_id.clone();
        let closed_at = live
            .close_receipt
            .as_ref()
            .map(|receipt| receipt["call_epoch"].clone());
        let answer = json!({
            "ok": true, "call_id": call_id,
            "call_epoch": closed_at.unwrap_or_else(|| json!(live.call_epoch)),
            "state": if live.phase == SWITCHED { SWITCHED } else { RETIRED },
        });
        if changed {
            out.changed.rings = true;
            let entry = json!({
                "outcome": "live_closed", "ring_id": ring_id, "by": principal,
                "live_call_id": call_id, "reason": reason,
            });
            self.write(entry, now_ms, out);
        }
        Ok((answer, call_id))
    }

    /// `POST /calls/ring/live/fallback`, its first half: the one switch of a live call to an
    /// ordinary one, allowed before its voice was given its opening and before the user was
    /// heard, with the phone's word that its sound has stopped. The call is retired for it
    /// and its epoch moves on; its session is stopped next, and only then the ordinary call
    /// started ([`Rings::switched`]). A call the user started is never switched.
    pub fn switch(
        &mut self,
        principal: &str,
        data: &Value,
        (calls, world): (&Calls, &World),
        now_ms: i64,
        out: &mut Effects,
    ) -> Result<Claim, Refused> {
        if !world.a_phone(principal) {
            return Err(refused(403, "live_auth"));
        }
        if !data.is_object() {
            return Err(no_request());
        }
        let place = self.owned(principal, data)?;
        if self.rings[place].of_the_user().is_some() {
            return Err(not_allowed());
        }
        let epoch = live_call::epoch(data.get("expected_epoch"))?;
        let request_id = live_call::request_id(&data["request_id"]);
        let (true, Some(request_id)) = (data["audio_stopped"] == true, request_id) else {
            return Err(no_request());
        };
        let ring = &self.rings[place];
        let none = Live::default();
        let live = ring.live.as_deref().unwrap_or(&none);
        if live.phase == SWITCHED {
            if request_id != live.fallback_request_id {
                return Err(not_allowed());
            }
            let call = calls.by_id(&ring.call_id, now_ms).unwrap_or(Value::Null);
            let mut answer = Self::answered(ring, call, false, None, now_ms);
            answer["conversation_mode"] = json!(super::super::CLASSIC);
            return Ok(Claim::Before(answer));
        }
        // A call that a Host's start ended is not switched: its phone calls anew.
        if live.retired_reason == HOST_RESTART {
            return Err(not_allowed());
        }
        // Claimed before, by a switch under way or one that failed; or the owner hung up.
        if !live.fallback_request_id.is_empty() {
            return Err(not_allowed());
        }
        let hung_up = live.close_receipt.as_ref();
        if hung_up.is_some_and(|receipt| receipt["reason"] == "user_hangup") {
            return Err(not_allowed());
        }
        if epoch != live.call_epoch {
            return Err(stale());
        }
        if live.opening_consumed || live.audio_forwarded {
            return Err(not_allowed());
        }
        let Some(live) = self.rings[place].live.as_mut() else {
            return Err(not_allowed());
        };
        if !live.retire("fallback") && live.phase != RETIRED {
            return Err(not_allowed());
        }
        live.retired_reason = "fallback".to_string();
        live.call_epoch = epoch + 1;
        live.fallback_request_id = request_id.to_string();
        out.changed.rings = true;
        Ok(Claim::Stop {
            call_id: live.call_id.clone(),
        })
    }

    /// `POST /calls/ring/live/fallback`, its second half, once the session of the call was
    /// stopped: `settled` says whether it ended for certain. Only then the ordinary call
    /// starts, under the ring's own id, with the opening line voiced at `opening_audio_url`.
    /// A close in between called the switch off.
    pub fn switched(
        &mut self,
        calls: &mut Calls,
        (principal, data): (&str, &Value),
        (settled, opening_audio_url): (bool, &str),
        with: (&[Contact], &str),
        at: calls::At,
        (out, of_calls): (&mut Effects, &mut calls::Effects),
    ) -> Result<Value, Refused> {
        if !settled {
            return Err(refused(503, "live_unavailable"));
        }
        let now_ms = at.now_ms;
        let call_id = data["call_id"].as_str().unwrap_or("");
        let place = self.call(call_id).ok_or_else(not_allowed)?;
        let ring = &self.rings[place];
        let none = Live::default();
        let live = ring.live.as_deref().unwrap_or(&none);
        if data["request_id"] != live.fallback_request_id.as_str()
            || live.phase != RETIRED
            || live.fallback_cancelled
        {
            return Err(not_allowed());
        }
        let placed = json!({
            "ring_id": ring.ring_id, "reason": ring.reason, "opening_line": ring.opening_line,
        });
        let asker = Asker {
            caller: principal,
            by: &ring.session,
            ..Asker::default()
        };
        let agents = [ring.session.clone()];
        let started = calls.start(
            asker,
            (&agents, &ring.ring_id, Some(placed)),
            with,
            at,
            of_calls,
        )?;
        let call = started["call"].clone();
        let live_call_id = live.call_id.clone();
        let ring = &mut self.rings[place];
        ring.call_id = call["call_id"].as_str().unwrap_or("").to_string();
        if ring.opening_audio_url.is_empty() {
            ring.opening_audio_url = opening_audio_url.to_string();
        }
        if let Some(live) = ring.live.as_mut() {
            live.phase = SWITCHED.to_string();
        }
        out.changed.rings = true;
        let ring = self.rings[place].clone();
        let entry = json!({
            "outcome": "live_fallback", "ring_id": ring.ring_id, "by": principal,
            "live_call_id": live_call_id, "call_id": ring.call_id,
        });
        self.write(entry, now_ms, out);
        let mut answer = Self::answered(&ring, call, true, None, now_ms);
        answer["conversation_mode"] = json!(super::super::CLASSIC);
        Ok(answer)
    }

    /// Whether a phone that asks about its own switch may: a paired phone with all rights.
    fn its_own_switch(principal: &str, world: &World) -> Result<(), Refused> {
        if world.a_phone(principal) {
            Ok(())
        } else {
            Err(refused(403, "ring_device_required"))
        }
    }

    /// What a phone is told of its own switch. `unbound`: how many alert tokens nobody is
    /// known to own: while there is one, a phone that switched rings off may still be told
    /// of a ring by it, and is told so.
    fn switch_state(&self, principal: &str, unbound: usize) -> Value {
        let off = !self.receives(principal);
        let suppressed = off && unbound == 0;
        let state = match (off, suppressed) {
            (false, _) => "on",
            (true, true) => "off",
            (true, false) => "partial",
        };
        let mut answer = json!({
            "ok": true, "receive_rings": !off, "alerts_suppressed": suppressed, "state": state,
        });
        if off && !suppressed {
            answer["reason"] = json!("unbound_alert_tokens");
            answer["unbound_alert_tokens"] = json!(unbound);
        }
        answer
    }

    /// `GET /calls/ring/device`: whether this phone receives rings.
    pub fn receiving(
        &self,
        principal: &str,
        world: &World,
        unbound: usize,
    ) -> Result<Value, Refused> {
        Self::its_own_switch(principal, world)?;
        Ok(self.switch_state(principal, unbound))
    }

    /// `POST /calls/ring/device`: a phone switches rings on or off for itself alone.
    pub fn receive(
        &mut self,
        principal: &str,
        said: &Value,
        (world, unbound): (&World, usize),
        now_ms: i64,
        out: &mut Effects,
    ) -> Result<Value, Refused> {
        Self::its_own_switch(principal, world)?;
        let fields = said.as_object().filter(|fields| fields.len() == 1);
        let Some(receive) = fields.and_then(|fields| fields.get("receive_rings")?.as_bool()) else {
            return Err(refused(400, "ring_device_invalid"));
        };
        self.prefs.retain(|row| row["principal"] != principal);
        if !receive {
            self.prefs
                .push(json!({ "principal": principal, "updated_at": now_ms }));
        }
        out.changed.prefs = true;
        Ok(self.switch_state(principal, unbound))
    }
}
