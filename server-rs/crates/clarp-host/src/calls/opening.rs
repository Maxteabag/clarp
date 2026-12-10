//! Claims and greetings are serialized with changes to the owning call. Raw
//! tokens are accepted only in the request and never published on the stream.
use super::{Desk, With, caller};
use crate::{
    agent::Unavailable,
    edge::{App, Principal},
};
use axum::{
    Extension, Json,
    body::Bytes,
    extract::State,
    http::StatusCode,
    response::{IntoResponse, Response},
};
use clarp_kernel::{
    calls::{Asker, Refused},
    rings::opening as rules,
};
use serde_json::{Value, json};

/// What this desk keeps, declared once (`kept.rs`: the registry walks it at every start).
pub(crate) const KEPT: &[crate::kept::Kind] = &[
    crate::kept::Kind::book("opening_audio", crate::kept::Key::Plain, crate::kept::any),
    crate::kept::Kind::book(
        "opening_by_token",
        crate::kept::Key::Secret,
        // The ring's id, as text.
        crate::kept::text,
    ),
];

#[derive(Clone, Copy)]
pub(crate) enum Change<'a> {
    Claim(&'a Value),
    Greeting {
        body: &'a Value,
        message: &'a str,
        trace: &'a str,
        session: &'a str,
        call: &'a str,
    },
}

struct Applied {
    status: u16,
    answer: Value,
    admit: bool,
    withdraw: bool,
    state: Value,
}

impl Desk {
    async fn apply_opening(
        &self,
        app: &App,
        owner: &str,
        change: Change<'_>,
        id: &str,
        queue: &Value,
    ) -> Result<Applied, Unavailable> {
        self.with_opening(app, id, |rings, calls, with, (out, call_effects)| {
            let now = with.at.now_ms;
            let body = match &change {
                Change::Claim(b) | Change::Greeting { body: b, .. } => *b,
            };
            let token = &body["token"];
            let found = rings.by_opening_token(token);
            let ring = found.map(|ring| ring.ring_id.clone()).unwrap_or_default();
            let fence = found.and_then(|ring| {
                with.world.opening.and_then(|proof| {
                    rules::fence(
                        ring,
                        rings.rings().iter().any(|r| r.ring_id == ring.ring_id),
                        calls,
                        with.at.host_id,
                        proof,
                    )
                    .map(str::to_owned)
                })
            });
            let generation = proven(with);
            let nonce = format!("own_{}", crate::ids::hex(16));
            let trace = format!(
                "{}{}",
                clarp_kernel::calls::OPENING_TRACE,
                crate::ids::hex(6)
            );
            let w = rules::World {
                generation: &generation,
                now,
                host: with.at.host_id,
                fence: fence.as_deref(),
                queue,
                nonce: &nonce,
                trace: &trace,
            };
            let perform = |op: &mut Value, fx: &mut rules::Effects| match &change {
                Change::Claim(body) => rules::claim(op, owner, body, &w, fx),
                Change::Greeting {
                    body,
                    message,
                    trace,
                    session,
                    call,
                } => rules::greet(
                    op,
                    rules::Greeting {
                        principal: owner,
                        token: &body["token"],
                        epoch: &body["epoch"],
                        message,
                        trace,
                        session,
                        call,
                    },
                    &w,
                    fx,
                ),
            };
            if let Change::Greeting { call, session, .. } = &change
                && let Err(failed) = calls.exact_recipient(owner, call, session)
            {
                return Applied {
                    status: failed.status,
                    answer: failed.body,
                    admit: false,
                    withdraw: false,
                    state: Value::Null,
                };
            }
            let ((status, answer, state), fx) = rings
                .change_opening(&ring, now, out, |ring, fx| {
                    let (status, answer) = perform(&mut ring.opening, fx);
                    (status, answer, ring.opening.clone())
                })
                .unwrap_or_else(|| {
                    let mut fx = rules::Effects::default();
                    let (status, answer) = perform(&mut Value::Null, &mut fx);
                    ((status, answer, Value::Null), fx)
                });
            if fx.announce {
                let claim = body["claim"].as_str().unwrap_or("greeting");
                rings.opening_audit(&ring, claim, owner, answer["route"].as_str(), now, out);
            }
            if status == 200
                && let Change::Greeting { call, session, .. } = change
            {
                let asker = Asker {
                    caller: owner,
                    call_id: call,
                    ..Default::default()
                };
                if let Err(Refused { status, body }) =
                    calls.route(asker, session, with.at, call_effects)
                {
                    return Applied {
                        status,
                        answer: body,
                        admit: false,
                        withdraw: false,
                        state,
                    };
                }
            }
            Applied {
                status,
                answer,
                admit: fx.admit,
                withdraw: fx.takes_waiter(queue, &state["intent"]["trace_id"]),
                state,
            }
        })
        .await
    }

    pub(crate) async fn greeting(
        &self,
        app: &App,
        owner: &str,
        change: Change<'_>,
    ) -> Result<Result<Value, Refused>, Unavailable> {
        let applied = self.resolve_opening(app, owner, change).await?;
        if applied.status != 200 {
            return Ok(Err(Refused {
                status: applied.status,
                body: applied.answer,
            }));
        }
        Ok(Ok(applied.answer))
    }

    pub(crate) async fn bind_clip(
        &self,
        app: &App,
        id: &str,
        agent: &str,
        binding: clarp_kernel::rings::binding::Binding,
    ) -> Result<(), Unavailable> {
        self.with_opening(app, id, |rings, _, with, (out, _)| {
            rings.change_opening(id, with.at.now_ms, out, |r, fx| {
                if r.agent_id == agent {
                    fx.dirty = binding.record(&mut r.opening);
                }
            });
        })
        .await
    }

    /// Only the accepted actor message can repair the fleet's copy. A retry
    /// with an existing client message ID cannot adopt an ordinary send.
    pub(crate) async fn recover_clip(
        &self,
        app: &App,
        member: &crate::fleet::Member,
        ring_id: &str,
        kind: clarp_kernel::rings::binding::Kind,
        id: &str,
    ) -> Result<(), Unavailable> {
        let row = member.agent.opening_row(id).await?;
        let proof = &row["reservation"];
        if proof["ring_id"] == ring_id
            && proof["kind"] == json!(kind)
            && let (Some(turn_id), Some(epoch)) = (row["turn"].as_u64(), proof["epoch"].as_u64())
        {
            self.bind_clip(
                app,
                ring_id,
                &member.record.agent_id,
                clarp_kernel::rings::binding::Binding {
                    turn_id,
                    kind,
                    epoch,
                    admission_id: id.into(),
                },
            )
            .await?;
        }
        Ok(())
    }

    pub(crate) async fn greeting_admitted(
        &self,
        app: &App,
        id: &str,
        message: &str,
        ok: bool,
    ) -> Result<(), Unavailable> {
        self.with_opening(app, id, |rings, _, with, (out, _)| {
            let g = proven(with);
            let world = rules::World {
                generation: &g,
                now: with.at.now_ms,
                host: with.at.host_id,
                fence: None,
                queue: &Value::Null,
                nonce: "",
                trace: "",
            };
            rings.change_opening(id, world.now, out, |ring, fx| {
                rules::greeting_admitted(&mut ring.opening, message, ok, &world, fx)
            });
        })
        .await
    }
}

/// What a ring whose clip could not be bound at the start is counted as, until it is.
const UNBOUND: &str = "opening_binding";

/// What recovers an agent's opening bindings for the one that speaks, once the Host can.
pub struct Recovering(pub App);

impl crate::voice::held::Recover for Recovering {
    fn recover(
        &self,
        agent_id: String,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = bool> + Send + '_>> {
        Box::pin(async move { self.0.calls.recover_agent(&self.0, &agent_id).await })
    }
}

impl super::Desk {
    /// Recovers the bindings of an agent that did not answer at the start: answers whether all
    /// of them are recovered now. Those that are are no longer counted.
    pub async fn recover_agent(&self, app: &App, agent_id: &str) -> bool {
        let _serial = self.opening_turn.lock().await;
        let mut unbound = self.unbound.lock().await;
        let Some(waiting) = unbound.remove(agent_id) else {
            return true;
        };
        let directory = app.fleet.directory();
        let Some(member) = super::member_by_agent_id(&directory, agent_id).cloned() else {
            unbound.insert(agent_id.to_string(), waiting);
            return false;
        };
        let mut left = Vec::new();
        for (ring_id, kind, id) in waiting {
            match self.recover_clip(app, &member, &ring_id, kind, &id).await {
                Ok(()) => app.fleet.recovered(UNBOUND, &ring_id),
                Err(_) => left.push((ring_id, kind, id)),
            }
        }
        let all = left.is_empty();
        if !all {
            unbound.insert(agent_id.to_string(), left);
        }
        all
    }
}

/// How often a store that did not answer is asked again while calls are recovered at the
/// start, and how long it is waited for before each time (longer each time).
const TRIES: u32 = 3;
const AGAIN_AFTER: std::time::Duration = std::time::Duration::from_millis(200);

/// Asks the store again, a few times, while it does not answer.
async fn again<T, F, Fut>(mut ask: F) -> Result<T, Unavailable>
where
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = Result<T, Unavailable>>,
{
    let mut tried = 0;
    loop {
        match ask().await {
            Ok(answer) => return Ok(answer),
            Err(why) => {
                tried += 1;
                if tried >= TRIES {
                    return Err(why);
                }
                tokio::time::sleep(AGAIN_AFTER * tried).await;
            }
        }
    }
}

pub(super) fn proven(with: &With) -> Value {
    let Some(proof) = with.world.opening else {
        return Value::Null;
    };
    let first = proof.generation();
    if first == proof.generation() {
        first
    } else {
        Value::Null
    }
}

pub(super) async fn claim(
    State(app): State<App>,
    Extension(principal): Extension<Principal>,
    body: Bytes,
) -> Response {
    let owner = match caller(&principal) {
        Ok(who) => who,
        Err(err) => return err.into_response(),
    };
    let body: Value = serde_json::from_slice(&body).unwrap_or(Value::Null);
    match app
        .calls
        .resolve_opening(&app, &owner, Change::Claim(&body))
        .await
    {
        Ok(applied) => {
            let status = StatusCode::from_u16(applied.status).unwrap_or(StatusCode::CONFLICT);
            (status, Json(applied.answer)).into_response()
        }
        Err(failed) => crate::edge::ApiError::from(failed).into_response(),
    }
}

impl Desk {
    async fn saved_opening(&self, app: &App, token: &Value) -> Result<Option<Value>, Unavailable> {
        let mut held = self.books.lock().await;
        let books = Self::read(&mut held, app).await?;
        if let Some(r) = books.rings.by_opening_token(token) {
            return Ok(Some(r.opening.clone()));
        }
        let Some(token) = token.as_str().filter(|t| t.starts_with("opn_")) else {
            return Ok(None);
        };
        let Some(id) = app.fleet.kept("opening_by_token", token.into()).await? else {
            return Ok(None);
        };
        let id = String::from_utf8(id).map_err(|e| Unavailable::new(e.to_string()))?;
        let Some(raw) = app.fleet.kept("opening_history", id).await? else {
            return Ok(None);
        };
        let ring: clarp_kernel::rings::Ring =
            serde_json::from_slice(&raw).map_err(|e| Unavailable::new(e.to_string()))?;
        Ok(Some(ring.opening))
    }

    pub(super) async fn queue_row(&self, app: &App, op: &Value) -> Result<Value, Unavailable> {
        let Some(id) = op["intent"]["admission_id"].as_str() else {
            return Ok(Value::Null);
        };
        let Some(member) = op["session"].as_str().and_then(|s| app.member(s)) else {
            return Ok(Value::Null);
        };
        member.agent.opening_row(id).await
    }

    async fn resolve_opening(
        &self,
        app: &App,
        owner: &str,
        change: Change<'_>,
    ) -> Result<Applied, Unavailable> {
        let _serial = self.opening_turn.lock().await;
        let body = match &change {
            Change::Claim(b) | Change::Greeting { body: b, .. } => *b,
        };
        let original = self
            .saved_opening(app, &body["token"])
            .await?
            .unwrap_or(Value::Null);
        let row = self.queue_row(app, &original).await?;
        let id = original["ring_id"].as_str().unwrap_or("");
        let mut applied = self.apply_opening(app, owner, change, id, &row).await?;
        if applied.withdraw
            && let Some(turn) = row["turn"].as_u64()
            && let Some(member) = original["session"].as_str().and_then(|s| app.member(s))
        {
            let _ = member
                .agent
                .withdraw(
                    clarp_kernel::turn::TurnId(turn),
                    "opening superseded".into(),
                )
                .await?;
        }
        if applied.admit {
            self.materialize(app, &applied.state).await?;
            if let Some(op) = self.saved_opening(app, &body["token"]).await? {
                applied.answer["opening"] = rules::public(&op, true);
            }
        }
        Ok(applied)
    }

    /// Called under opening_turn. An admitted-but-not-yet-written agent row
    /// can be recovered using its reserved id; a foreign row is never adopted.
    pub(super) async fn materialize(&self, app: &App, op: &Value) -> Result<(), Unavailable> {
        use clarp_kernel::conversation::Message;
        use clarp_kernel::turn::{Admission, Origin};
        let id = op["intent"]["admission_id"].as_str().unwrap_or("");
        let trace = op["intent"]["trace_id"].as_str().unwrap_or("");
        let ring_id = op["ring_id"].as_str().unwrap_or("");
        let member = app
            .member(op["session"].as_str().unwrap_or(""))
            .ok_or_else(|| Unavailable::new("opening agent gone".into()))?;
        let row = member.agent.opening_row(id).await?;
        let (authorized,withdraw) = self
            .with_opening(app,ring_id, |rings, calls, with, (out, _)| {
                let present = rings.rings().iter().any(|r| r.ring_id == ring_id);
                let generation = proven(with);
                rings
                    .change_opening(ring_id, with.at.now_ms, out, |ring, fx| {
                        let fence = with.world.opening.and_then(|p| {
                            rules::fence(ring, present, calls, with.at.host_id, p).map(str::to_owned)
                        });
                        let op = &mut ring.opening;
                        if op["intent"]["admission_id"] != id
                            || op["intent"]["trace_id"] != trace
                        {
                            return false;
                        }
                        let world = rules::World {
                            generation: &generation,
                            now: with.at.now_ms,
                            host: with.at.host_id,
                            queue: &row,
                            nonce: "",
                            trace: "",
                            fence: fence.as_deref(),
                        };
                        let admission = if row.is_null() { Value::Null } else {
                            json!({"channel": if row["foreign"] == true {"message"} else {"call"}, "trace_id":row["trace_id"]})
                        };
                        let decision = rules::admit(op,&admission,true,&world,fx);
                        fx.announce = fx.dirty && decision == "fenced";
                        decision == "admitted"
                    })
                    .map(|(send, fx)| (send,fx.takes_waiter(&row,&op["intent"]["trace_id"]))).unwrap_or_default()
            })
            .await?;
        if withdraw && let Some(turn) = row["turn"].as_u64() {
            member
                .agent
                .withdraw(clarp_kernel::turn::TurnId(turn), "opening retired".into())
                .await?;
        }
        if !authorized {
            return Ok(());
        }
        let (filed, marked) = Message::filed(id);
        let msg = Message {
            managed_model: None,
            text_chat: false,
            sent_at_ms: None,
            id: filed,
            marked,
            unminted: true,
            call: None,
            voice_call: None,
            sender: None,
            client: None,
            speak: true,
            unheard: false,
            trace_id: Some(trace.into()),
            origin: Origin::Trigger {
                name: "automation".into(),
            },
            text: rules::header(op),
            intention: None,
        };
        let _guard = app.mouth.binding_admission.write().await;
        let proof = json!({"ring_id":ring_id,"kind":"initiative","epoch":op["epoch"]});
        let sent = member
            .agent
            .send_reserved(msg, Admission::Later, Some(proof))
            .await?;
        if let Some(turn) = sent.turn {
            self.bind_clip(
                app,
                ring_id,
                &member.record.agent_id,
                clarp_kernel::rings::binding::Binding {
                    turn_id: turn.0,
                    kind: clarp_kernel::rings::binding::Kind::Initiative,
                    admission_id: id.into(),
                    epoch: op["epoch"].as_u64().unwrap_or(1),
                },
            )
            .await?;
        }
        if sent.duplicate {
            // Another send may have won the id after our initial read. Only
            // the actor can establish the provenance of the winning message.
            let winner = member.agent.opening_row(id).await?;
            if winner["foreign"] == true || winner["trace_id"] != trace {
                self.with_opening(app, ring_id, |rings, _, with, (out, _)| {
                    rings.change_opening(ring_id, with.at.now_ms, out, |r, fx| {
                        if r.opening["intent"]["admission_id"] == id
                            && r.opening["intent"]["trace_id"] == trace
                            && r.opening["intent"]["state"] == "admitted"
                        {
                            r.opening["intent"]["state"] = json!("unknown");
                            if r.opening["retired"].is_null() {
                                r.opening["state"] = json!("unknown");
                            }
                            fx.dirty = true;
                            fx.announce = true;
                        }
                    });
                })
                .await?;
            }
        }
        Ok(())
    }
}

#[path = "opening_desk.rs"]
mod desk_ops;

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
#[path = "opening_tests.rs"]
mod tests;
