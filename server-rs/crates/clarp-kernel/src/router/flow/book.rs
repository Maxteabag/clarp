use serde_json::{Map, Value, json};

use super::super::packet::{self, Pending, Said, Shown};
use super::super::{CLARIFY, Decision, ERROR, JOB, Settings, asks_again, should_run};
use super::helpers::{answerable, lookup, name_of, request_id, settings_of, sha256};
use super::{
    AMBIGUOUS_TARGET, Again, Around, Begun, Book, CANCELLED, CHANGED, DECISIONS_MOST, Done, Effect,
    FAILED, FALLBACK, GIVEN_MOST, Give, HELD_FOR_MS, HELD_KEPT_MS, Kept, Message, Next, Outcome,
    PENDING, RETRYABLE, ROUTE, Routing, Say,
};
use crate::janitors::book::Book as Janitors;
use crate::python;

impl Book {
    /// What the router gave an agent, to be shown among what the agent was last told.
    pub fn given_to(&self, agent_id: &str) -> &[Said] {
        self.given
            .get(agent_id)
            .map(Vec::as_slice)
            .unwrap_or_default()
    }

    /// The decisions, the newest first: at most so many, and no more than are kept.
    pub fn recent(&self, limit: i64, only: Option<&str>) -> Vec<Value> {
        let most = usize::try_from(limit.clamp(1, 200)).unwrap_or(1);
        let newest = self.decisions.iter().rev();
        let wanted = newest.filter(|kept| only.is_none_or(|action| kept.final_action == action));
        wanted.take(most).map(Kept::shown).collect()
    }

    /// The packet for a message.
    fn packet_for(
        &self,
        message: &Message<'_>,
        settings: &Settings,
        scope_all: bool,
        around: &Around<'_>,
    ) -> Value {
        packet::packet(&Shown {
            utterance: message.text,
            requested_session: message.requested_session,
            trace_id: message.trace_id,
            hands_free: message.hands_free,
            settings,
            scope_all,
            fallback_request: message.fallback_request,
            only_sessions: message.only_sessions,
            focus: around.focus,
            agents: around.agents,
            pending: &self.held,
            now_ms: around.now_ms,
        })
    }

    /// Keeps a decision. Answers its number.
    #[allow(clippy::too_many_arguments)]
    pub(super) fn keep(
        &mut self,
        decision: &Decision,
        raw: &Map<String, Value>,
        packet: &Value,
        settings: &Settings,
        message: &Message<'_>,
        latency_ms: i64,
        target: &str,
        action: &str,
        fallback_used: bool,
        error: &str,
        now_ms: i64,
    ) -> i64 {
        self.decided += 1;
        let context = &packet["context_summary"];
        self.decisions.push(Kept {
            decision_id: self.decided,
            trace_id: message.trace_id.to_string(),
            utterance: packet["utterance"].as_str().unwrap_or_default().to_string(),
            requested_session: message.requested_session.to_string(),
            hands_free: message.hands_free,
            enabled: settings.enabled,
            provider: settings.provider.clone(),
            model: settings.model.clone(),
            effort: settings.effort.clone(),
            latency_ms,
            context_hash: context["hash"].as_str().map(str::to_string),
            context_agent_count: context["agent_count"].as_i64().unwrap_or(0),
            context_message_count: context["message_count"].as_i64().unwrap_or(0),
            decision_kind: decision.kind.clone(),
            target_session: target.to_string(),
            confidence: decision.confidence,
            addressing: decision.addressing,
            mentioned_sessions: decision.mentioned_sessions.clone(),
            name_corrections: decision.name_corrections.clone(),
            candidate_scores: decision.candidate_scores.clone(),
            reason: decision.reason.clone(),
            raw_response: raw.clone(),
            final_action: action.to_string(),
            fallback_used,
            phrase_key: decision.phrase_key.clone(),
            error: error.to_string(),
            created_at: now_ms,
        });
        let over = self.decisions.len().saturating_sub(DECISIONS_MOST);
        self.decisions.drain(..over);
        self.decided
    }

    /// The router has nothing to say of a message: it goes where it was said to, and that
    /// is kept as a decision of its own.
    pub(super) fn unavailable(
        &mut self,
        packet: &Value,
        settings: &Settings,
        message: &Message<'_>,
        reason: &str,
        now_ms: i64,
    ) -> Outcome {
        let decision = Decision {
            kind: ERROR.to_string(),
            reason: reason.to_string(),
            ..Decision::default()
        };
        let session = message.requested_session;
        let none = Map::new();
        let id = self.keep(
            &decision, &none, packet, settings, message, 0, session, FALLBACK, true, "", now_ms,
        );
        Outcome {
            ok: true,
            session: session.to_string(),
            trace_id: message.trace_id.to_string(),
            action: FALLBACK.to_string(),
            decision_id: Some(id),
            decision: Some(decision.told()),
            status: 200,
            ..Outcome::default()
        }
    }

    /// Reconstruct the first client-facing decision. The row's target can differ from
    /// the target in the reply. A retryable legacy receipt may have only the decision id.
    fn replayed_decision(&self, receipt: &Map<String, Value>) -> Option<(&Kept, Value)> {
        let id = receipt.get("decision_id")?.as_i64()?;
        let target = receipt.get("decision_target")?;
        let kept = self.decisions.iter().find(|kept| kept.decision_id == id)?;
        let word = |value: &Value| {
            if !python::truthy(value) {
                String::new()
            } else {
                value
                    .as_str()
                    .map(str::to_owned)
                    .unwrap_or_else(|| python::repr(value))
            }
        };
        let action = receipt.get("decision_action").unwrap_or(&Value::Null);
        let decision = Decision {
            kind: kept.decision_kind.clone(),
            target_session: word(target),
            confidence: kept.confidence,
            addressing: kept.addressing,
            reason: kept.reason.clone(),
            phrase_key: kept.phrase_key.clone(),
            control_action: word(action),
            ..Decision::default()
        };
        Some((kept, decision.told()))
    }

    /// What a message is answered that was routed before: by what its run came to.
    fn replayed(&self, run_id: &str, message: &Message<'_>, around: &mut Around<'_>) -> Outcome {
        let out = |status: &str| ["queued", "running"].contains(&status);
        let is_out = |janitors: &Janitors| {
            janitors
                .runs
                .get(run_id)
                .is_some_and(|run| out(&run.status))
        };
        if is_out(around.janitors) {
            // A message sent again never begins a run, which is where runs that were not
            // finished in their time are given up: so they are given up here too.
            around.janitors.recover_expired(around.now_ms);
        }
        let run = around.janitors.runs.get(run_id);
        let status = run.map(|run| run.status.as_str()).unwrap_or_default();
        let receipt = run.and_then(|run| run.demand_result.as_ref());
        let receipt = receipt
            .and_then(Value::as_object)
            .filter(|receipt| !receipt.is_empty());
        let decision = receipt
            .filter(|_| !out(status))
            .and_then(|receipt| self.replayed_decision(receipt));
        let answer = |ok: bool, session: &str, action: &str, status: u16, error: &str| Outcome {
            ok,
            session: session.to_string(),
            trace_id: decision
                .as_ref()
                .map(|(kept, _)| kept.trace_id.as_str())
                .filter(|trace| !trace.is_empty())
                .unwrap_or(message.trace_id)
                .to_string(),
            decision_id: decision.as_ref().map(|(kept, _)| kept.decision_id),
            decision: decision.as_ref().map(|(_, answer)| answer.clone()),
            action: action.to_string(),
            error: error.to_string(),
            status,
            ..Outcome::default()
        };
        let Some(receipt) = receipt else {
            if status == CANCELLED {
                let said = run
                    .map(|run| run.error.as_str())
                    .filter(|error| !error.is_empty());
                let error = said.unwrap_or("Message routing was cancelled before completion");
                return answer(false, message.requested_session, CANCELLED, 409, error);
            }
            let action = if out(status) { PENDING } else { CLARIFY };
            let status = if out(status) { 202 } else { 200 };
            return answer(true, message.requested_session, action, status, "");
        };
        let requested = message.requested_session;
        if out(status) {
            return answer(true, requested, PENDING, 202, "");
        }
        let action = receipt
            .get("status")
            .and_then(Value::as_str)
            .unwrap_or(CLARIFY);
        let failed = action == ERROR;
        let error = if failed { FAILED } else { "" };
        // What the first answer said, where the receipt keeps it in a form a client can be
        // answered with: its status one a reply can carry, and its session a text that is not
        // empty, or none (the first answer named the session asked for, too long to keep).
        let said_status = receipt.get("answer_status").and_then(answerable);
        let said_session = receipt.get("answer_session").map(|session| {
            session
                .as_str()
                .filter(|session| !session.is_empty())
                .map(str::to_string)
        });
        let readable = said_session.as_ref().is_none_or(Option::is_some);
        if let Some(status) = said_status.filter(|_| readable) {
            let session = said_session
                .flatten()
                .unwrap_or_else(|| requested.to_string());
            let dispatched = receipt.get("answer_dispatch").and_then(Value::as_str);
            let mut outcome = answer(!failed, &session, action, status, error);
            outcome.dispatch = dispatched.unwrap_or_default().to_string();
            return outcome;
        }
        // A receipt written before the answer was kept, or one that keeps it in no form a
        // client can be answered with: answered by its recipient.
        let recipient = receipt.get("target_agent_id").and_then(Value::as_str);
        let recipient = recipient.and_then(|id| lookup(around.agents, id));
        let session = recipient.map_or(requested, |agent| agent.session.as_str());
        if failed {
            let said = receipt.get("http_status").and_then(answerable);
            return answer(false, session, ERROR, said.unwrap_or(500), FAILED);
        }
        let mut outcome = answer(true, session, action, 200, "");
        if action == ROUTE {
            outcome.dispatch = recipient
                .map(|agent| agent.backend.clone())
                .unwrap_or_default();
        }
        outcome
    }

    /// A message that was decided before and not taken by its agent: what is given again,
    /// by the decision that is kept. No model is asked a second time.
    fn again(&self, receipt: &Value, message: &Message<'_>, around: &Around<'_>) -> Begun {
        let recipient = receipt["target_agent_id"].as_str();
        let recipient = recipient.and_then(|id| lookup(around.agents, id));
        let number = receipt["decision_id"].as_i64();
        let kept = self
            .decisions
            .iter()
            .find(|kept| Some(kept.decision_id) == number);
        let (Some(recipient), Some(kept)) = (recipient, kept) else {
            return Begun::Answered(Outcome {
                session: message.requested_session.to_string(),
                trace_id: message.trace_id.to_string(),
                action: ERROR.to_string(),
                error: FAILED.to_string(),
                status: 500,
                ..Outcome::default()
            });
        };
        let said = Decision::read(&kept.raw_response);
        let held = Some(said.pending_id.as_str()).filter(|id| !id.is_empty());
        let held = held.and_then(|id| self.held.iter().find(|held| held.pending_id == id));
        let own = Some(said.text_to_send.as_str()).filter(|text| !text.is_empty());
        let text = held.map(|held| held.utterance.as_str());
        let text = text.filter(|text| !text.is_empty()).or(own);
        let routed_trace = match kept.trace_id.as_str() {
            "" => message.trace_id,
            trace => trace,
        };
        Begun::Again(Again {
            give: Give {
                text: text.unwrap_or(&kept.utterance).to_string(),
                session: recipient.session.clone(),
                requested_session: message.requested_session.to_string(),
                trace_id: message.trace_id.to_string(),
                came: match held {
                    Some(held) => held.came.clone(),
                    None => message.came.cloned(),
                },
            },
            decision_id: kept.decision_id,
            routed_trace: routed_trace.to_string(),
        })
    }

    /// What came of giving a message again.
    pub fn given_again(&mut self, again: &Again, done: Done, around: &Around<'_>) -> Outcome {
        let give = &again.give;
        let refused = |status: u16, error: String| Outcome {
            session: give.session.clone(),
            trace_id: give.trace_id.clone(),
            action: ERROR.to_string(),
            error,
            status,
            ..Outcome::default()
        };
        match done {
            Done::Given { session, backend } => {
                // What the agent was given is kept once, under the trace it was routed
                // by: sent a third time, the message is known already.
                let trace = &again.routed_trace;
                self.gave(&give.session, &give.text, trace, true, around);
                Outcome {
                    ok: true,
                    session,
                    dispatch: backend,
                    trace_id: give.trace_id.clone(),
                    action: ROUTE.to_string(),
                    decision_id: Some(again.decision_id),
                    status: 200,
                    ..Outcome::default()
                }
            }
            Done::NotGiven { status, error } => refused(status, error),
            Done::Broke(error) => refused(500, error),
            Done::Fine | Done::Started { .. } | Done::Refused { .. } => {
                refused(500, FAILED.to_string())
            }
        }
    }

    /// Keeps what the router gave an agent. `once`: only if nothing is kept for the agent
    /// under this trace yet.
    pub(super) fn gave(&mut self, session: &str, text: &str, trace_id: &str, once: bool, around: &Around<'_>) {
        let text = python::strip(text);
        let Some(agent) = lookup(around.agents, session).filter(|_| !text.is_empty()) else {
            return;
        };
        let kept = self.given.entry(agent.agent_id.clone()).or_default();
        let known = |said: &Said| said.role == "user" && said.trace_id == trace_id;
        if once && kept.iter().any(known) {
            return;
        }
        kept.push(Said {
            role: "user".to_string(),
            text: text.to_string(),
            trace_id: trace_id.to_string(),
            source: "orchestrator".to_string(),
            created_at: around.now_ms,
        });
        let over = kept.len().saturating_sub(GIVEN_MOST);
        kept.drain(..over);
    }

    /// Forgets what nobody can ask for any more: what was given to agents that are gone,
    /// and messages that were held a day ago.
    pub(super) fn forget(&mut self, around: &Around<'_>) {
        let there = |id: &String| around.agents.iter().any(|agent| agent.agent_id == *id);
        self.given.retain(|id, _| there(id));
        let kept_from = around.now_ms - HELD_KEPT_MS;
        self.held.retain(|held| held.expires_at > kept_from);
    }

    /// A message's way begins: whether the router takes it, and what a model is shown.
    pub fn begin(&mut self, message: &Message<'_>, around: &mut Around<'_>) -> Begun {
        self.forget(around);
        let answer = |status: u16, error: String| {
            Begun::Answered(Outcome {
                session: message.requested_session.to_string(),
                trace_id: message.trace_id.to_string(),
                action: ERROR.to_string(),
                error,
                status,
                ..Outcome::default()
            })
        };
        let request = request_id(message.came, message.trace_id);
        let target = lookup(around.agents, message.requested_session);
        let target = target.map(|agent| agent.agent_id.clone());
        let weighed = json!({
            "utterance": message.text, "requested_session": message.requested_session,
            "hands_free": message.hands_free, "fallback_request": message.fallback_request,
            "origin": message.came.map_or("user", |came| came.origin.as_str()),
            "sender_agent_id": message.came.map_or("", |came| came.sender_agent_id.as_str()),
        });
        let context = json!({ "input_hash": sha256(&python::sorted_ascii(&weighed)) });
        let conflict = "Request identity already refers to different work";
        if let Ok(Some(prior)) = around.janitors.request_run(JOB, &request) {
            let frozen = &prior["configuration"];
            if frozen["context"] != context || frozen["target_agent_id"] != json!(target) {
                return answer(409, conflict.to_string());
            }
            if prior["demand_result"]["reason"] == RETRYABLE {
                return self.again(&prior["demand_result"], message, around);
            }
            let run_id = prior["run_id"].as_str().unwrap_or_default();
            return Begun::Answered(self.replayed(run_id, message, around));
        }
        let owner = around
            .janitors
            .resolve(JOB, target.as_deref(), around.world);
        let Ok(Some(owner)) = owner else {
            return Begun::NotMine;
        };
        let (Some(config), Some(janitor)) = (
            around.janitors.configs.get(&owner),
            around.world.agent(&owner),
        ) else {
            return Begun::NotMine;
        };
        let provider = config.execution.get("provider").and_then(Value::as_str);
        let options = Value::Object(config.options.clone());
        let settings = settings_of(
            Some(&options),
            config.enabled,
            provider.unwrap_or_default(),
            &janitor.model,
            &janitor.effort,
        );
        if !should_run(&settings, message.hands_free, message.fallback_request) {
            return Begun::NotMine;
        }
        let mut packet = self.packet_for(message, &settings, false, around);
        let now = around.now_ms;
        let begun = around.janitors.begin_run(
            JOB,
            &request,
            Some(&context),
            target.as_deref(),
            around.world,
            now,
        );
        let run = match begun {
            // The id of a message that is other work now is no reason to send that work
            // where it was said to: it is refused.
            Err(refused) => return answer(refused.status, refused.message),
            Ok(None) => {
                let why = "Message delegator is busy or paused";
                return Begun::Answered(self.unavailable(&packet, &settings, message, why, now));
            }
            Ok(Some(run)) => run,
        };
        let run_id = run["run_id"].as_str().unwrap_or_default().to_string();
        if !around.janitors.claim_run(&run_id, around.world, now) {
            return Begun::Answered(self.replayed(&run_id, message, around));
        }
        // From here on the router is as it was when the run began, whatever is set since.
        let frozen = &run["configuration"];
        let word = |key: &str| frozen[key].as_str().unwrap_or_default();
        let settings = settings_of(
            frozen.get("options"),
            true,
            word("provider"),
            word("model"),
            word("effort"),
        );
        packet["settings"] = settings.shown();
        packet["routing_policy"]["automatic_confidence_threshold"] =
            json!(settings.confidence_threshold);
        if !should_run(&settings, message.hands_free, message.fallback_request) {
            let result = json!({
                "summary": "Routing policy changed before execution", "status": FALLBACK,
            });
            let janitors = &mut *around.janitors;
            let _ = janitors.complete_run(
                &run_id,
                CANCELLED,
                Some(&result),
                "",
                None,
                around.world,
                now,
            );
            let why = "Message delegator policy changed";
            return Begun::Answered(self.unavailable(&packet, &settings, message, why, now));
        }
        Begun::Ask(Box::new(Routing {
            run_id,
            settings,
            packet,
            wider: None,
            widening: false,
            decided: None,
            text: message.text.to_string(),
            requested_session: message.requested_session.to_string(),
            trace_id: message.trace_id.to_string(),
            hands_free: message.hands_free,
            fallback_request: message.fallback_request,
            only_sessions: message.only_sessions.map(<[String]>::to_vec),
            came: message.came.cloned(),
        }))
    }

    /// What a model answered: the object in its answer, or why there is none. The first
    /// answer may send the router to ask once more with every agent in view; when that
    /// second asking fails, the first answer stands.
    pub fn answered(
        &mut self,
        routing: &mut Routing,
        answer: Result<Map<String, Value>, String>,
        around: &mut Around<'_>,
    ) -> Next {
        if routing.widening {
            routing.widening = false;
            let wider = routing.wider.take();
            if let (Ok(raw), Some(wider)) = (answer, wider) {
                routing.decided = Some((Decision::read(&raw), raw));
                routing.packet = wider;
            }
            return Next::Decided;
        }
        let raw = match answer {
            Ok(raw) => raw,
            Err(error) => {
                let failed = Decision {
                    kind: ERROR.to_string(),
                    reason: "orchestrator model failed".to_string(),
                    error,
                    ..Decision::default()
                };
                routing.decided = Some((failed, Map::new()));
                return Next::Decided;
            }
        };
        let now = around.now_ms;
        if !around
            .janitors
            .is_current(&routing.run_id, around.world, now)
        {
            let janitors = &mut *around.janitors;
            let _ = janitors.complete_run(
                &routing.run_id,
                CANCELLED,
                None,
                "",
                None,
                around.world,
                now,
            );
            let message = routing.message();
            let outcome =
                self.unavailable(&routing.packet, &routing.settings, &message, CHANGED, now);
            return Next::Answered(Box::new(outcome));
        }
        let decision = Decision::read(&raw);
        let scope = routing.packet["context_scope"].as_str();
        let again = asks_again(&decision, scope, &routing.requested_session);
        routing.decided = Some((decision, raw));
        if !again {
            return Next::Decided;
        }
        let wider = self.packet_for(&routing.message(), &routing.settings, true, around);
        routing.wider = Some(wider);
        routing.widening = true;
        Next::AskAgain
    }

    /// Makes the packet with every agent in view anew, from agents that are given whole.
    /// For a Host that gives [`Book::answered`] only what a first asking shows (the last
    /// words of the agent a message was said to and of the one that is open), and reads
    /// the others' only when a model is in fact asked a second time.
    pub fn widen(&self, routing: &mut Routing, around: &Around<'_>) {
        if routing.widening {
            let wider = self.packet_for(&routing.message(), &routing.settings, true, around);
            routing.wider = Some(wider);
        }
    }

    /// Holds a message while its user is asked whom it was for, and asks. A message that
    /// is held already in this session, and whose time is not up, keeps its own words, id,
    /// trace and way in when it is asked about again: only the question is new (whom it may
    /// be for, why it is asked, and until when). Any other message is held anew, under
    /// `hold_as`: a hold made while speaking to another agent is not that agent's to renew.
    pub(super) fn hold(
        &mut self,
        decision: &Decision,
        routing: &Routing,
        hold_as: &str,
        around: &Around<'_>,
        effects: &mut Vec<Effect>,
    ) {
        let now = around.now_ms;
        let candidate = decision.target_session.as_str();
        let requested = routing.requested_session.as_str();
        let waiting = |held: &&mut Pending| {
            held.pending_id == decision.pending_id
                && held.status == "pending"
                && held.expires_at > now
                && held.requested_session == requested
        };
        if let Some(held) = self.held.iter_mut().find(waiting) {
            held.candidate_session = candidate.to_string();
            held.reason.clone_from(&decision.reason);
            held.expires_at = now + HELD_FOR_MS;
        } else {
            let said = routing.packet["utterance"].as_str().unwrap_or_default();
            self.held.push(Pending {
                pending_id: hold_as.to_string(),
                trace_id: routing.trace_id.clone(),
                utterance: said.to_string(),
                requested_session: routing.requested_session.clone(),
                candidate_session: candidate.to_string(),
                speak_as_session: routing.requested_session.clone(),
                reason: decision.reason.clone(),
                created_at: now,
                expires_at: now + HELD_FOR_MS,
                status: "pending".to_string(),
                came: routing.came.clone(),
            });
        }
        let own = python::strip(&decision.spoken_text);
        let text = match (own, candidate) {
            ("", "") => AMBIGUOUS_TARGET.text.to_string(),
            ("", candidate) => format!("Was that for {}?", name_of(around.agents, candidate)),
            (own, _) => own.to_string(),
        };
        let asked = self.as_agent(
            &routing.requested_session,
            text,
            &decision.phrase_key,
            around,
        );
        effects.extend(asked.map(Effect::Say));
    }

    /// Something said as an agent, in its voice: where there is such an agent.
    pub(super) fn as_agent(
        &self,
        session: &str,
        text: impl Into<String>,
        phrase_key: &str,
        around: &Around<'_>,
    ) -> Option<Say> {
        let agent = lookup(around.agents, session)?;
        Some(Say {
            text: text.into(),
            voice_id: agent.voice_id.clone(),
            session: Some(session.to_string()),
            phrase_key: phrase_key.to_string(),
        })
    }

    /// The held message a decision names, taken to be given: once, while it is held and
    /// its time is not up, and only in the session it was held in (one held while speaking
    /// to another agent is not released from here; its time runs out).
    pub(super) fn claim(&mut self, pending_id: &str, requested: &str, now_ms: i64) -> Option<Pending> {
        let waiting = |held: &&mut Pending| {
            held.pending_id == pending_id
                && held.status == "pending"
                && held.expires_at > now_ms
                && held.requested_session == requested
        };
        let held = self.held.iter_mut().find(waiting)?;
        held.status = "sent".to_string();
        Some(held.clone())
    }

}
