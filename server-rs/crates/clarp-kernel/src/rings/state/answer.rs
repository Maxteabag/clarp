use serde_json::{Value, json};

use crate::calls::{self, Asker, Calls, Refused, refused};
use crate::python;
use super::super::*;

impl Rings {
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

    pub(crate) fn answered(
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

