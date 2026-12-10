//! ArtifactBook decision mutations, attention ordering, and pending delivery prompts.

use super::*;

/// An answer as it was given: for the revision of the request the one who answers saw, a
/// choice for an approval, an option or a text for a question.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Given<'a> {
    pub expected_revision: i64,
    pub choice: Option<&'a Value>,
    pub answer: Option<&'a Value>,
    /// The app that answers asks for the agent's reply to be spoken.
    pub synthesize_audio: bool,
    /// How long the answer is held from the agent so that the user can take it back
    /// (`undo_ms`, at most [`UNDO_MOST_MS`]); 0 tells it at once. Only the user's own answer
    /// is held.
    pub hold_ms: i64,
}

/// What taking an answer back comes to.
#[derive(Debug, Clone, PartialEq)]
pub enum Undo {
    /// The request is open already: nothing changes.
    Open(Artifact),
    /// The request open again. `queued` names the message the answer became, which has to
    /// be taken out of the agent's queue first: if it no longer waits there, it is too late.
    Reopened {
        artifact: Artifact,
        queued: Option<String>,
    },
}

/// Who answers a request in the user's place, when someone does.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct OnBehalf<'a> {
    /// The session that says it answers for the user.
    pub session: Option<&'a str>,
    /// The sessions the owner allows to do that.
    pub designated: &'a [String],
    /// The session the Host knows the caller to be, or empty.
    pub verified: &'a str,
}

impl ArtifactBook {
    /// The artifact that carries the request with this id.
    pub fn of_decision(&self, decision_id: &str) -> Option<&Artifact> {
        self.artifacts().find(|artifact| {
            artifact
                .decision
                .as_ref()
                .is_some_and(|decision| decision.decision_id == decision_id)
        })
    }

    /// Asks the user something: an approval, a question with choices, something to type.
    pub fn ask(&self, maker: Maker<'_>, ask: &Ask, ctx: &mut Ctx<'_>) -> Result<Artifact, Refused> {
        let (mut decision, payload) = asked(ask, ctx.now_ms)?;
        let kind = if decision.response_type == "approval" {
            "decision"
        } else {
            "question"
        };
        let new = New {
            kind: kind.to_string(),
            title: ask.title.clone(),
            summary: decision.question.clone(),
            status: "active".to_string(),
            reference_id: ask.reference_id.clone(),
            payload,
            artifact_id: String::new(),
            expected_version: None,
            validate_only: false,
            // A request to the user names no turn (it does not pass `POST /artifacts`).
            source_trace_id: String::new(),
        };
        let mut artifact = self.make(maker, &new, ctx)?;
        decision.decision_id = new_id("decision", ctx);
        artifact.decision = Some(decision);
        Ok(artifact)
    }

    /// The requests whose time ran out, each as its running out leaves it: closed, and to be
    /// told to the agent. Whoever keeps the book writes them before it answers anything.
    pub fn expired(&self, now: i64) -> Vec<Artifact> {
        let ran_out = |artifact: &&Artifact| {
            artifact.decision.as_ref().is_some_and(|decision| {
                decision.status == "pending" && decision.expires_at.is_some_and(|at| at <= now)
            })
        };
        self.artifacts()
            .filter(ran_out)
            .map(|artifact| {
                let mut artifact = artifact.clone();
                artifact.status = "expired".to_string();
                artifact.updated_at = now.max(artifact.updated_at + 1);
                artifact.completed_at = Some(now);
                if let Some(decision) = artifact.decision.as_mut() {
                    decision.status = "expired".to_string();
                    decision.resolved_at = Some(now);
                    decision.revision += 1;
                    decision.delivery = Some(Delivery {
                        status: "pending".to_string(),
                        choice: "expired".to_string(),
                        answer: Value::Null,
                        created_at: now,
                        delivered_at: None,
                        synthesize_audio: false,
                        hold_until: None,
                    });
                }
                artifact
            })
            .collect()
    }

    /// The earliest moment a pending request runs out, for whoever sets the alarm.
    pub fn next_expiry(&self) -> Option<i64> {
        self.artifacts()
            .filter_map(|artifact| artifact.decision.as_ref())
            .filter(|decision| decision.status == "pending")
            .filter_map(|decision| decision.expires_at)
            .min()
    }

    /// The earliest moment a held answer or form submission is to be told to its agent, for
    /// whoever sets the alarm.
    pub fn next_hold(&self) -> Option<i64> {
        let held = self
            .artifacts()
            .filter_map(|artifact| artifact.decision.as_ref())
            .filter_map(Decision::undo_until);
        let forms = self.artifacts().flat_map(|artifact| {
            artifact
                .submissions
                .iter()
                .filter(|submission| submission.delivered_at.is_none())
                .filter_map(|submission| submission.hold_until)
        });
        held.chain(forms).min()
    }

    /// The requests whose end is to be told to the agent now: not held any more.
    pub fn due_deliveries(&self, now: i64) -> Vec<String> {
        self.artifacts()
            .filter_map(|artifact| artifact.decision.as_ref())
            .filter(|decision| decision.delivery_pending())
            .filter(|decision| decision.undo_until().is_none_or(|until| until <= now))
            .map(|decision| decision.decision_id.clone())
            .collect()
    }

    /// The requests whose end still waits to be told to the agent, by their ids.
    pub fn undelivered(&self) -> Vec<String> {
        self.artifacts()
            .filter_map(|artifact| artifact.decision.as_ref())
            .filter(|decision| decision.delivery_pending())
            .map(|decision| decision.decision_id.clone())
            .collect()
    }

    /// The user answers a request: accepts or rejects an approval, chooses an option or
    /// writes an answer. Answers the artifact and whether that changed anything: the same
    /// answer given again changes nothing.
    pub fn resolve(
        &self,
        decision_id: &str,
        given: &Given<'_>,
        by: &OnBehalf<'_>,
        session_exists: &dyn Fn(&str) -> bool,
        now: i64,
    ) -> Result<(Artifact, bool), Refused> {
        let resolved_by = acting(by)?.map_or_else(|| "user".to_string(), |s| format!("agent:{s}"));
        // Only the user may take an answer back, so only theirs is held.
        let hold_until = (given.hold_ms > 0 && resolved_by == "user")
            .then(|| now + given.hold_ms.min(UNDO_MOST_MS));
        let Some(artifact) = self.of_decision(decision_id) else {
            return refuse("decision not found");
        };
        let Some(decision) = &artifact.decision else {
            return refuse("decision not found");
        };
        let (outcome, normalized) = decision.answered(given.choice, given.answer)?;
        if let Some(acting) = resolved_by.strip_prefix("agent:") {
            if artifact.session == acting {
                return forbid("the asking agent may not answer its own request");
            }
            if !session_exists(acting) {
                return refuse("on-behalf session not found");
            }
        }
        if decision.status != "pending" {
            if decision.status == "expired" {
                return refuse("decision expired");
            }
            let same = decision.status == outcome
                && decision.resolved_by == resolved_by
                && decision.answer == normalized;
            return if same {
                Ok((artifact.clone(), false))
            } else {
                refuse("decision already resolved with a different choice or answer")
            };
        }
        if decision.expires_at.is_some_and(|at| at <= now) {
            return refuse("decision expired");
        }
        if decision.revision != given.expected_revision {
            return refuse("decision revision changed");
        }
        let now = now.max(artifact.updated_at + 1);
        let mut artifact = artifact.clone();
        artifact.status = "completed".to_string();
        artifact.updated_at = now;
        artifact.completed_at = Some(now);
        if let Some(decision) = artifact.decision.as_mut() {
            decision.status.clone_from(&outcome);
            decision.resolved_choice.clone_from(&outcome);
            decision.answer = normalized.clone();
            decision.resolved_at = Some(now);
            decision.resolved_by = resolved_by;
            decision.revision += 1;
            decision.delivery = Some(Delivery {
                status: "pending".to_string(),
                choice: outcome,
                answer: normalized,
                created_at: now,
                delivered_at: None,
                synthesize_audio: given.synthesize_audio,
                hold_until: hold_until.map(|until| until.max(now)),
            });
        }
        Ok((artifact, true))
    }

    /// The user takes their answer back while the agent does not have it yet: the request is
    /// open again as it was before the answer. `expected_revision` is the revision the answer
    /// left. Refused with [`TOO_LATE`] once the agent has it, or for an answer the user did
    /// not give themselves.
    pub fn undo(
        &self,
        decision_id: &str,
        expected_revision: i64,
        now: i64,
    ) -> Result<Undo, Refused> {
        let found = self.of_decision(decision_id);
        let Some((artifact, decision)) = found.and_then(|a| Some((a, a.decision.as_ref()?))) else {
            return refuse("decision not found");
        };
        if decision.status == "pending" {
            return Ok(Undo::Open(artifact.clone()));
        }
        let answered = matches!(
            decision.status.as_str(),
            "accepted" | "rejected" | "answered"
        );
        let delivery = decision.delivery.as_ref();
        let ran_out = decision.expires_at.is_some_and(|at| at <= now);
        let Some(delivery) =
            delivery.filter(|_| answered && decision.resolved_by == "user" && !ran_out)
        else {
            return refuse(TOO_LATE);
        };
        if decision.revision != expected_revision {
            return refuse("decision revision changed");
        }
        // Told already: only a message that still waits its turn can be taken back, and only
        // of an answer the app offered to undo (held). Another, such as the answer to one of
        // the Host's own cards, did what it asked when it was given.
        let queued = match delivery.status.as_str() {
            "pending" => None,
            "delivered" if delivery.hold_until.is_some() => Some(decision.message_id()),
            _ => return refuse(TOO_LATE),
        };
        let now = now.max(artifact.updated_at + 1);
        let mut artifact = artifact.clone();
        artifact.status = "active".to_string();
        artifact.updated_at = now;
        artifact.completed_at = None;
        if let Some(decision) = artifact.decision.as_mut() {
            decision.status = "pending".to_string();
            decision.resolved_choice = String::new();
            decision.resolved_at = None;
            decision.resolved_by = String::new();
            decision.answer = Value::Null;
            decision.delivery = None;
            decision.revision += 1;
            decision.undone += 1;
        }
        Ok(Undo::Reopened { artifact, queued })
    }

    /// The user discards a pending request without answering it. Nothing is told to the
    /// agent.
    pub fn dismiss(
        &self,
        decision_id: &str,
        expected_revision: i64,
        now: i64,
    ) -> Result<(Artifact, bool), Refused> {
        let found = self.of_decision(decision_id);
        let Some((artifact, decision)) = found.and_then(|a| Some((a, a.decision.as_ref()?))) else {
            return refuse("decision not found");
        };
        if decision.status == "cancelled" && decision.resolved_choice == "dismissed" {
            return Ok((artifact.clone(), false));
        }
        if decision.status != "pending" {
            return refuse("decision is no longer pending");
        }
        if decision.expires_at.is_some_and(|at| at <= now) {
            return refuse("decision expired");
        }
        if decision.revision != expected_revision {
            return refuse("decision revision changed");
        }
        Ok((closed(artifact, "dismissed", "user", now), true))
    }

    /// The agent that asked takes its own pending request back: it no longer holds.
    pub fn withdraw(
        &self,
        decision_id: &str,
        session: &str,
        now: i64,
    ) -> Result<(Artifact, bool), Refused> {
        let session = session.trim();
        if session.is_empty() {
            return refuse("session required");
        }
        let found = self.of_decision(decision_id);
        let Some((artifact, decision)) = found.and_then(|a| Some((a, a.decision.as_ref()?))) else {
            return refuse("decision not found");
        };
        if artifact.session != session {
            return forbid("only the asking agent may withdraw this request");
        }
        if decision.status == "cancelled" && decision.resolved_choice == "withdrawn" {
            return Ok((artifact.clone(), false));
        }
        if decision.status != "pending" {
            return refuse("decision is no longer pending");
        }
        Ok((closed(artifact, "withdrawn", "agent", now), true))
    }

    /// What was told to the agent is told: the request's delivery is done.
    pub fn delivered(&self, decision_id: &str, now: i64) -> Option<Artifact> {
        let mut artifact = self.of_decision(decision_id)?.clone();
        let delivery = artifact.decision.as_mut()?.delivery.as_mut()?;
        if delivery.status != "pending" {
            return None;
        }
        delivery.status = "delivered".to_string();
        delivery.delivered_at = Some(now);
        Some(artifact)
    }

    /// The agent goes: what it still asks is closed, what waits to be told to it is not
    /// told, and what it was working on is cancelled.
    pub fn cancelled_with_agent(&self, now: i64) -> Vec<Artifact> {
        let mut changed = Vec::new();
        for artifact in self.artifacts() {
            let mut next = artifact.clone();
            let asking = matches!(artifact.kind.as_str(), "decision" | "question");
            if let Some(decision) = next.decision.as_mut() {
                if let Some(delivery) = decision.delivery.as_mut().filter(|d| d.status == "pending")
                {
                    delivery.status = "cancelled".to_string();
                }
                if asking && artifact.status == "active" && decision.status == "pending" {
                    decision.status = "cancelled".to_string();
                    decision.revision += 1;
                }
            }
            if artifact.status == "active" {
                next.status = "cancelled".to_string();
                next.updated_at = now.max(artifact.updated_at + 1);
                next.completed_at = Some(now);
            }
            if next != *artifact {
                changed.push(next);
            }
        }
        changed
    }

    /// Whether the agent waits for an answer it may not go on without: an approval or a
    /// question it asked as blocking its progress. One asked without that lets it go on with
    /// other work while the user decides, so its goal still wakes it for a job's result or its
    /// own timer. (The Python Host held the goal for every open approval.)
    pub fn has_blocking_decision(&self, now: i64) -> bool {
        self.artifacts().any(|artifact| {
            artifact
                .decision
                .as_ref()
                .is_some_and(|decision| decision.open(now) && decision.blocks_progress)
        })
    }

    /// Whether the agent has anything the user has not answered.
    pub fn has_pending_decision(&self, now: i64) -> bool {
        self.artifacts()
            .any(|artifact| artifact.decision.as_ref().is_some_and(|d| d.open(now)))
    }

    /// IDs of pending decisions open at `now`, newest first (ties broken by id).
    pub fn pending_decision_ids(&self, now: i64) -> Vec<String> {
        let mut open: Vec<(i64, &str)> = self
            .artifacts()
            .filter_map(|artifact| {
                artifact
                    .decision
                    .as_ref()
                    .filter(|d| d.open(now))
                    .map(|_| (artifact.created_at, artifact.artifact_id.as_str()))
            })
            .collect();
        open.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.cmp(b.1)));
        open.into_iter().map(|(_, id)| id.to_owned()).collect()
    }

    /// Soonest expiry timestamp among open pending decisions at `now`, if any carry a deadline.
    pub fn earliest_pending_decision_expiry(&self, now: i64) -> Option<i64> {
        self.artifacts()
            .filter_map(|artifact| {
                artifact
                    .decision
                    .as_ref()
                    .filter(|d| d.open(now))
                    .and_then(|d| d.expires_at)
            })
            .min()
    }
}

/// The session that answers in the user's place, once it is known that it may.
fn acting<'a>(by: &OnBehalf<'a>) -> Result<Option<&'a str>, Refused> {
    let Some(session) = by.session else {
        return if by.verified.is_empty() {
            Ok(None)
        } else {
            forbid("agent resolution requires on_behalf_session")
        };
    };
    let session = session.trim();
    if session.is_empty() {
        return refuse("on_behalf_session must be a nonempty session");
    }
    if !by.designated.iter().any(|known| known.trim() == session) {
        return forbid("session is not designated to answer on the user's behalf");
    }
    if by.verified.trim() != session {
        return forbid("on-behalf answer requires the designated agent's verified turn identity");
    }
    Ok(Some(session))
}

/// A pending request closed without an answer, and without a word to the agent.
fn closed(artifact: &Artifact, choice: &str, by: &str, now: i64) -> Artifact {
    let now = now.max(artifact.updated_at + 1);
    let mut artifact = artifact.clone();
    artifact.status = "cancelled".to_string();
    artifact.updated_at = now;
    artifact.completed_at = Some(now);
    if let Some(decision) = artifact.decision.as_mut() {
        decision.status = "cancelled".to_string();
        decision.resolved_choice = choice.to_string();
        decision.resolved_by = by.to_string();
        decision.resolved_at = Some(now);
        decision.revision += 1;
    }
    artifact
}

/// The inbox: what waits for the user across the agents, the heaviest first, then the one
/// that is due first, then the oldest.
pub fn attention(
    shelves: &[Shelf<'_>],
    include_questions: bool,
    include_archived: bool,
    now: i64,
) -> Vec<Value> {
    let mut items: Vec<(i64, bool, i64, i64, String, Value)> = Vec::new();
    for shelf in shelves {
        for artifact in shelf.artifacts.artifacts() {
            let Some(decision) = &artifact.decision else {
                continue;
            };
            let shown = decision.open(now)
                && artifact.deleted_at.is_none()
                && (include_questions || decision.response_type == "approval")
                && (include_archived || artifact.archived_at.is_none());
            if shown {
                items.push((
                    -decision.priority(),
                    decision.deadline_at.is_none(),
                    decision.deadline_at.unwrap_or(0),
                    artifact.created_at,
                    decision.decision_id.clone(),
                    decision.inbox_item(artifact, shelf.maker.persona),
                ));
            }
        }
    }
    items.sort_by(|a, b| (a.0, a.1, a.2, a.3, &a.4).cmp(&(b.0, b.1, b.2, b.3, &b.4)));
    items.into_iter().map(|item| item.5).collect()
}

/// How a request ended, as it waits to be told to its agent.
pub fn delivery_row(artifact: &Artifact) -> Option<Value> {
    let decision = artifact.decision.as_ref()?;
    let delivery = decision.delivery.as_ref()?;
    let answer_json = match &delivery.answer {
        Value::Null => Value::Null,
        answer => json!(python::dumps(answer)),
    };
    Some(json!({
        "decision_id": decision.decision_id,
        "artifact_id": artifact.artifact_id,
        "session": artifact.session,
        "question": decision.question,
        "context": decision.context,
        "reference_id": artifact.reference_id,
        "payload_json": Value::Object(artifact.payload.clone()).to_string(),
        "choice": delivery.choice,
        "status": delivery.status,
        "created_at": delivery.created_at,
        "delivered_at": delivery.delivered_at,
        "response_type": decision.response_type,
        "answer_json": answer_json,
        "resolved_by": decision.resolved_by,
        "answer": delivery.answer,
    }))
}

/// What waits to be told to the agents, the oldest first.
pub fn pending_deliveries<'a>(shelves: &[Shelf<'a>]) -> Vec<&'a Artifact> {
    let mut waiting: Vec<(i64, &Artifact)> = shelves
        .iter()
        .flat_map(|shelf| shelf.artifacts.artifacts())
        .filter_map(|artifact| {
            let delivery = artifact.decision.as_ref()?.delivery.as_ref()?;
            (delivery.status == "pending").then_some((delivery.created_at, artifact))
        })
        .collect();
    waiting.sort_by_key(|(created_at, artifact)| (*created_at, artifact.artifact_id.clone()));
    waiting.into_iter().map(|(_, artifact)| artifact).collect()
}

/// The message an agent is told with how its request ended. `None` for a request that has
/// nothing to be told.
pub fn delivery_prompt(artifact: &Artifact) -> Option<String> {
    let decision = artifact.decision.as_ref()?;
    let delivery = decision.delivery.as_ref()?;
    let resolved_by = match decision.resolved_by.as_str() {
        "" => "user",
        by => by,
    };
    let actor = match resolved_by.strip_prefix("agent:") {
        Some(session) => format!("The user, through agent {session}"),
        None => "The user".to_string(),
    };
    let answered = delivery.choice == "answered" && delivery.answer.is_object();
    let outcome = match (delivery.choice.as_str(), decision.response_type.as_str()) {
        ("expired", _) => "The request expired without an answer or approval. Do not infer a \
                           choice or perform the protected action. Continue independent work only."
            .to_string(),
        ("dismissed", _) => "The user discarded this request. This is not an answer or approval. \
                             Do not guess permission or repeat the unchanged request. Continue \
                             independent work only."
            .to_string(),
        (_, "single_choice" | "text_input") if answered => format!(
            "{actor} answered this clarification: {}. Continue using this answer. This does not \
             grant approval for unrelated protected actions.",
            python::dumps(&delivery.answer)
        ),
        ("accepted", "approval") => {
            let question = decision.question.trim();
            let scope = match decision.context.trim() {
                "" => String::new(),
                context => format!(" Approved scope/context: {context}"),
            };
            format!(
                "{actor} approved this exact action: {question}{scope} Proceed with exactly \
                 that action and scope after revalidating the target and payload. This does \
                 not approve any broader, additional, or repeated action."
            )
        }
        ("answered", "approval") if answered => format!(
            "{actor} neither approved nor rejected this exact action and replied: {}. This is \
             not approval: do not perform the protected action unless they approve it \
             explicitly.",
            delivery.answer["text"].as_str().unwrap_or_default()
        ),
        ("rejected", "approval") => format!(
            "{actor} rejected this exact action: {} Do not perform it or a broader version of it.",
            decision.question.trim()
        ),
        _ => return None,
    };
    Some(format!(
        "[Clarp decision resolved]\nDecision ID: {}\nArtifact ID: {}\nResolved by: {resolved_by}\n\
         Question: {}\nContext: {}\nReference: {}\nPayload: {}\n{outcome}",
        decision.decision_id,
        artifact.artifact_id,
        decision.question,
        decision.context,
        artifact.reference_id,
        Value::Object(artifact.payload.clone()),
    ))
}

/// Whether a value says yes, as the callers of this module give it.
pub fn says_yes(value: &Value) -> bool {
    is_true(value)
}
