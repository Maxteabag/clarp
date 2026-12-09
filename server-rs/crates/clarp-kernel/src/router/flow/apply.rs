use serde_json::{Map, Value, json};

use super::super::{
    AGENT_CONTROL, AGENT_MESSAGE, AMBIGUOUS, CLARIFY, CONTROL, CORRECTION, Decision, ERROR,
    IGNORED, STATUS,
};
use super::helpers::{
    agents_named, as_question, command_check, least_receipt, lookup, merged, name_of, resolved,
    status_of, valid,
};
use super::{
    AGENT_CONTROL_UNKNOWN, Around, Book, CANNOT_CHECK, CHANGED, COMMAND_REFUSED, CONTROL_UNKNOWN,
    Done, Effect, FAILED, FALLBACK, Give, HELD_MESSAGE_GONE, NOT_SEEN, NO_SUCH_AGENT,
    NO_VALID_TARGET, Outcome, Plan, REPEAT_MISSING, RETRYABLE, ROUTE, Routing, Say, Start,
    TOLD_STATUS, WHICH_AGENT,
};
use crate::janitors::demand;
use crate::python;

impl Book {
    /// Makes of a decision what is done. `hold_as`: an id nobody has, under which the
    /// message is held should it be held and the model named none.
    pub fn apply(&mut self, routing: &Routing, hold_as: &str, around: &Around<'_>) -> Plan {
        let requested = routing.requested_session.as_str();
        let (decision, raw) = routing.decided.clone().unwrap_or_default();
        let now = around.now_ms;
        if !around
            .janitors
            .is_current(&routing.run_id, around.world, now)
        {
            // Set anew while it was decided: nothing of the decision is done.
            let changed = Decision {
                kind: ERROR.to_string(),
                reason: CHANGED.to_string(),
                ..Decision::default()
            };
            return Plan {
                effects: Vec::new(),
                decision: changed,
                raw: Map::new(),
                action: FALLBACK.to_string(),
                target: requested.to_string(),
                command: false,
                fallback_used: true,
                error: decision.error,
            };
        }
        let agents = around.agents;
        let settings = &routing.settings;
        let listed = routing.packet["agents"].as_array();
        let shown: Vec<&str> = listed
            .map(|agents| {
                agents
                    .iter()
                    .filter_map(|agent| agent["session"].as_str())
                    .collect()
            })
            .unwrap_or_default();
        let mut decision = decision;
        let mut effects = Vec::new();
        let mut target = match decision.target_session.as_str() {
            "" => requested.to_string(),
            named => named.to_string(),
        };
        let error = decision.error.clone();
        // What became of the message. Nothing yet: each rule below takes it only while
        // none before it has.
        let mut action: Option<&str> = None;
        let sure = |decision: &Decision| decision.confidence >= settings.confidence_threshold;
        let asked = python::strip(&decision.control_action).to_lowercase();
        // Voice is answered aloud; an app's request never is, whichever sentence it would be.
        let aloud = !routing.fallback_request;
        let command = [CONTROL, AGENT_CONTROL].contains(&decision.kind.as_str());
        if command {
            let (refusal, resolved) = command_check(
                &decision,
                &asked,
                sure(&decision),
                &shown,
                requested,
                agents,
            );
            // The row, the event and the decision carry the session the name resolved to, or
            // nothing; the name as it was said stays in the model's own answer.
            target.clone_from(&resolved);
            decision.target_session = resolved;
            // Refused in its sentence, and never held: a later "yes" must not give its words to
            // an agent as a message.
            if let Some(refusal) = refusal {
                decision.kind = CLARIFY.to_string();
                decision.phrase_key = refusal.key.to_string();
                action = Some(CLARIFY);
                if aloud {
                    let said = self.as_agent(requested, refusal.text, refusal.key, around);
                    effects.extend(said.map(Effect::Say));
                }
            }
        }
        let for_an_agent = [AGENT_MESSAGE, CORRECTION].contains(&decision.kind.as_str());
        if routing.fallback_request && !for_an_agent {
            // An app that could place a message by no name asks one thing: whom it is
            // for. Nothing else is made of its message.
            action = Some(CLARIFY);
        }
        if for_an_agent {
            match valid(agents, &shown, &decision.target_session).map(str::to_string) {
                // A question: whom its row names is said when it is kept (`finish`).
                None => {
                    action = Some(CLARIFY);
                    decision = as_question(decision, NO_VALID_TARGET.text);
                    if aloud {
                        self.hold(&decision, routing, hold_as, around, &mut effects);
                    }
                }
                Some(agent) if !sure(&decision) => {
                    action = Some(CLARIFY);
                    let words = format!("Was that for {}?", name_of(agents, &agent));
                    decision = as_question(decision, &words);
                    if aloud {
                        self.hold(&decision, routing, hold_as, around, &mut effects);
                    }
                }
                Some(agent) => {
                    let held = self.claim(&decision.pending_id, requested, now);
                    if held.is_none() && !decision.pending_id.is_empty() {
                        // What the model confirms is no longer held here (its time is up,
                        // it was given, or it was held while speaking to another agent):
                        // the confirmation is not given in its place.
                        action = Some(CLARIFY);
                        decision.kind = CLARIFY.to_string();
                        decision.phrase_key = HELD_MESSAGE_GONE.key.to_string();
                        let gone = HELD_MESSAGE_GONE;
                        if aloud {
                            let said = self.as_agent(requested, gone.text, gone.key, around);
                            effects.extend(said.map(Effect::Say));
                        }
                    } else {
                        let own = python::strip(&decision.text_to_send);
                        let text = held.as_ref().map(|held| held.utterance.as_str());
                        let text = text.filter(|text| !text.is_empty());
                        let text = text.or(Some(own).filter(|own| !own.is_empty()));
                        let said = routing.packet["utterance"].as_str().unwrap_or_default();
                        effects.push(Effect::Give(Give {
                            text: text.unwrap_or(said).to_string(),
                            session: agent.clone(),
                            requested_session: requested.to_string(),
                            trace_id: routing.trace_id.clone(),
                            came: match held {
                                Some(held) => held.came,
                                None => routing.came.clone(),
                            },
                        }));
                        action = Some(ROUTE);
                    }
                    target = agent;
                }
            }
        }
        let kind = decision.kind.clone();
        if action.is_none() && [CLARIFY, AMBIGUOUS].contains(&kind.as_str()) {
            action = Some(CLARIFY);
            if aloud {
                self.hold(&decision, routing, hold_as, around, &mut effects);
            }
        }
        let router_says = |text: String| {
            Effect::Say(Say {
                text,
                voice_id: settings.voice_id.clone(),
                session: None,
                phrase_key: String::new(),
            })
        };
        if action.is_none() && kind == STATUS {
            action = Some(TOLD_STATUS);
            let named = python::strip(&decision.target_session);
            let found = if named.is_empty() {
                Vec::new()
            } else {
                agents_named(agents, named)
            };
            let agent = match found.as_slice() {
                [one] => valid(agents, &shown, &one.session),
                _ => None,
            };
            let text = if named.is_empty() || agent.is_some() {
                target = agent.unwrap_or(requested).to_string();
                // The model's words, as they were read (without the blanks at their ends).
                match decision.status_text.as_str() {
                    "" => lookup(agents, &target).map_or(NOT_SEEN.to_string(), status_of),
                    own => own.to_string(),
                }
            } else {
                // Not another agent's status, nor one the model made up: no such agent,
                // two of that name, or one this conversation cannot answer about (put
                // away, outside the call, a janitor).
                action = Some(CLARIFY);
                let refusal = match found.len() {
                    0 => NO_SUCH_AGENT,
                    1 => CANNOT_CHECK,
                    _ => WHICH_AGENT,
                };
                refusal.text.to_string()
            };
            effects.push(router_says(text));
        }
        // The agent a command acts on: a command carried out names it by now, by the name it was
        // given or as the agent the message was said to (`command_check`), and is kept for it.
        let on = decision.target_session.clone();
        if action.is_none() && kind == CONTROL {
            action = Some(CONTROL);
            match asked.as_str() {
                "repeat" | "repeat_last" | "say_again" => {
                    let nothing = REPEAT_MISSING.text;
                    effects.push(Effect::Repeat {
                        session: on.clone(),
                        or: self.as_agent(requested, nothing, "repeat_missing", around),
                    });
                }
                "who_am_i_talking_to" | "current_agent" => {
                    let name = name_of(agents, requested);
                    effects.push(router_says(format!("You are talking to {name}.")));
                }
                _ => {
                    let words = CONTROL_UNKNOWN.text;
                    effects.push(router_says(words.to_string()));
                }
            }
        }
        if action.is_none() && kind == AGENT_CONTROL {
            action = Some(CONTROL);
            let agent = lookup(agents, &on);
            match asked.as_str() {
                "switch" | "switch_focus" => {
                    effects.extend(agent.map(|agent| Effect::Focus {
                        agent_id: agent.agent_id.clone(),
                        session: on.clone(),
                    }));
                }
                "stop" | "stop_agent" | "interrupt" => {
                    effects.extend(agent.map(|agent| Effect::Stop {
                        agent_id: agent.agent_id.clone(),
                    }));
                }
                "create" => {
                    let payload = decision.control_payload.as_ref();
                    let name = payload.and_then(|payload| payload.get("name"));
                    let name = name.and_then(Value::as_str).map(python::strip);
                    effects.push(Effect::Start(Start {
                        again: None,
                        name: name.filter(|name| !name.is_empty()).map(str::to_string),
                    }));
                }
                // Started again as the Host knows it. Its command named an agent there is, or
                // was said to one: no agent is made of a name alone.
                "relaunch" | "restart" | "resume" => {
                    effects.extend(agent.map(|agent| {
                        Effect::Start(Start {
                            again: Some(agent.session.clone()),
                            name: None,
                        })
                    }));
                }
                _ => {
                    let words = AGENT_CONTROL_UNKNOWN.text;
                    effects.extend(self.as_agent(requested, words, "", around).map(Effect::Say));
                }
            }
        }
        if action.is_none() && kind == IGNORED {
            action = Some(IGNORED);
            target = requested.to_string();
        }
        Plan {
            effects,
            fallback_used: action.is_none(),
            action: action.unwrap_or(FALLBACK).to_string(),
            decision,
            raw,
            target,
            command,
            error,
        }
    }

    /// Keeps what came of a decision, ends the run it was made in, and says what the
    /// message's sender is answered and the apps are told. `latency_ms`: how long the
    /// model took.
    pub fn finish(
        &mut self,
        routing: &Routing,
        plan: Plan,
        done: Done,
        latency_ms: i64,
        around: &mut Around<'_>,
    ) -> Outcome {
        let Plan {
            effects,
            mut decision,
            raw,
            mut action,
            mut target,
            command,
            fallback_used,
            mut error,
        } = plan;
        let now = around.now_ms;
        let (mut given, mut refused_with, mut say) = (None, 0, None);
        match done {
            Done::Fine => {}
            Done::Given { session, backend } => {
                let gave = effects.iter().find_map(|effect| match effect {
                    Effect::Give(give) => Some(give),
                    _ => None,
                });
                if let Some(give) = gave {
                    self.gave(&give.session, &give.text, &routing.trace_id, false, around);
                }
                given = Some((session, backend));
            }
            Done::NotGiven { status, error: why } => {
                (error, action, refused_with) = (why, ERROR.to_string(), status);
            }
            // What it acted on: a new agent's session, for one that was made.
            Done::Started { session } => {
                decision.target_session.clone_from(&session);
                target = session;
            }
            // Refused by the Host (a name or a session in use, ...): said, and kept as a
            // question, never as a silent error. Nothing was done.
            Done::Refused { code } => {
                (error, action) = (code, CLARIFY.to_string());
                let refused = COMMAND_REFUSED;
                decision.kind = CLARIFY.to_string();
                decision.spoken_text = refused.text.to_string();
                decision.phrase_key = refused.key.to_string();
                say = self.as_agent(
                    &routing.requested_session,
                    refused.text,
                    refused.key,
                    around,
                );
            }
            Done::Broke(why) => (error, action) = (why, ERROR.to_string()),
        }
        if action == CLARIFY {
            // A question delivered nothing. Its row and its event name the session the decision's
            // target resolves to, or none, and the decision keeps that as its suggestion.
            target = resolved(around.agents, &decision.target_session);
            decision.target_session.clone_from(&target);
        }
        let message = routing.message();
        let id = self.keep(
            &decision,
            &raw,
            &routing.packet,
            &routing.settings,
            &message,
            latency_ms,
            &target,
            &action,
            fallback_used,
            &error,
            now,
        );
        let told = json!({
            "type": "orchestrator-decision", "decision_id": id, "trace_id": routing.trace_id,
            "action": action, "kind": decision.kind, "target_session": target,
            "confidence": decision.confidence, "reason": decision.reason,
        });
        let failed = action == ERROR;
        let status = match (failed, refused_with) {
            (false, _) => 200,
            (true, 0) => 500,
            (true, status) => status,
        };
        // Nothing was delivered, or a command did nothing (refused, a question, or an error after
        // it was taken): the answer names the agent spoken to, so that a client that acts on this
        // session (a stop of a send it cancelled) never acts on another agent.
        let nothing_done = action == CLARIFY || (command && action != CONTROL);
        let session = if nothing_done {
            routing.requested_session.clone()
        } else {
            target.clone()
        };
        let mut outcome = Outcome {
            ok: !failed,
            session,
            dispatch: String::new(),
            trace_id: routing.trace_id.clone(),
            action,
            decision_id: Some(id),
            decision: Some(decision.told()),
            error,
            status,
            told: Some(told),
            say,
            target: Some(target),
        };
        if let Some((session, backend)) = given {
            outcome = Outcome {
                ok: true,
                session,
                dispatch: backend,
                error: String::new(),
                status: 200,
                target: None,
                ..outcome
            };
        }
        // The receipt of the run: what a message that is sent again is answered by.
        let recipient = outcome.target.as_deref().unwrap_or(&outcome.session);
        let recipient = lookup(around.agents, recipient);
        let recipient = recipient
            .map(|agent| agent.agent_id.as_str())
            .unwrap_or_default();
        let mut receipt = json!({
            "summary": format!("Message routing finished: {}", outcome.action),
            "status": outcome.action, "target_agent_id": recipient,
        });
        if failed && outcome.status != 500 {
            receipt["http_status"] = json!(outcome.status);
        }
        if failed && refused_with >= 500 {
            // The decision stands: sent again, the message is given again.
            receipt["reason"] = json!(RETRYABLE);
            receipt["decision_id"] = json!(id);
        }
        // What the first answer said, so that the message sent again is answered exactly this.
        // Its status and its tool always fit the history's bound; its session is kept only where
        // it fits too, never cut (a name cut short is another name). Only a session that was
        // asked for can be too long, and a status kept without a session means just that.
        let said = json!({ "answer_dispatch": outcome.dispatch, "answer_status": outcome.status });
        if demand::fits(&merged(&receipt, &said)) {
            receipt = merged(&receipt, &said);
            let session = json!({ "answer_session": outcome.session });
            if demand::fits(&merged(&receipt, &session)) {
                receipt = merged(&receipt, &session);
            }
        }
        if let (Some(id), Some(decision)) = (outcome.decision_id, &outcome.decision) {
            let replied = json!({
                "decision_id": id,
                "decision_target": decision["target_session"],
                "decision_action": decision["control_action"],
            });
            if demand::fits(&merged(&receipt, &replied)) {
                receipt = merged(&receipt, &replied);
            }
        }
        let answered = routing.decided.as_ref();
        let failed = failed || answered.is_some_and(|(decision, _)| decision.kind == ERROR);
        let (ended, why) = if failed {
            ("failed", FAILED)
        } else {
            ("completed", "")
        };
        let janitors = &mut *around.janitors;
        let run = &routing.run_id;
        let world = around.world;
        if janitors
            .complete_run(run, ended, Some(&receipt), why, None, world, now)
            .is_err()
        {
            // The receipt never costs the answer, and the run is never left claimed: it is closed
            // with its least receipt, which keeps what the first answer said where that fits.
            let least = least_receipt(&receipt, &outcome.action);
            let _ = janitors.complete_run(run, ended, Some(&least), why, None, world, now);
        }
        outcome
    }
}
