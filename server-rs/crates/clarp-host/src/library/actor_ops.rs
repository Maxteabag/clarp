//! Actor-thread artifact settlement and mutation execution.

use super::*;

fn kept(artifacts: &[Artifact]) -> Kept<'_> {
    Kept {
        artifacts,
        ..Kept::default()
    }
}

/// Closes the requests whose time ran out and tells every agent-bound end that still waits
/// to be told. Answers what the actor decided.
pub fn settle(actor: &mut Actor, now: i64) -> Result<Vec<Outputs>, ActorError> {
    let mut outs = Vec::new();
    let expired = actor.artifacts().expired(now);
    if !expired.is_empty() {
        outs.push(actor.keep(&kept(&expired), now)?);
    }
    if actor.moved().is_some() {
        return Ok(outs);
    }
    for decision_id in actor.artifacts().due_deliveries(now) {
        let Some(artifact) = actor.artifacts().of_decision(&decision_id).cloned() else {
            continue;
        };
        let (Some(prompt), Some(told)) = (
            decisions::delivery_prompt(&artifact),
            actor.artifacts().delivered(&decision_id, now),
        ) else {
            continue;
        };
        // An approval that was given or refused is said to the agent like anything said to
        // it. Every other end waits its turn, and is held with what a Stop holds.
        let approval = artifact.decision.as_ref().is_some_and(|decision| {
            decision.response_type == "approval"
                && matches!(decision.status.as_str(), "accepted" | "rejected")
        });
        let user_word = artifact.decision.as_ref().is_some_and(|decision| {
            clarp_kernel::user_word::is_user_word(
                "automation",
                &decision.resolved_by,
                &decision.status,
            )
        });
        let admission = if approval {
            Admission::Queue
        } else {
            Admission::Background
        };
        // Spoken when the app that answered asked for it, and not otherwise.
        let speak = artifact
            .decision
            .as_ref()
            .and_then(|decision| decision.delivery.as_ref())
            .is_some_and(|delivery| delivery.synthesize_audio);
        let message_id = artifact
            .decision
            .as_ref()
            .map_or_else(String::new, decisions::Decision::message_id);
        let message = Message {
            id: message_id,
            speak,
            text: prompt,
            origin: Origin::Trigger {
                name: "automation".to_string(),
            },
            trace_id: Some(ids::hex(8)),
            sender: None,
            client: None,
            ..Message::default()
        };
        let told = [told];
        let marks = clarp_actor::Marks {
            user_word,
            ..Default::default()
        };
        outs.push(
            actor
                .keep_with(&kept(&told), &message, admission, &marks, now)?
                .1,
        );
    }
    // What a user answered to a form is left for the form's agent the way a user leaves a
    // message for an agent that is busy: it waits its turn in the queue, where its user can
    // still take it back, and starts at once when the agent is free.
    for (artifact_id, submission_id) in actor.artifacts().untold_due(now) {
        let told = actor.artifacts().told(&artifact_id, &submission_id, now);
        let Some((form, prompt, spoken)) = told else {
            continue;
        };
        let message = Message {
            id: clarp_kernel::artifacts::forms::answer_row_id(&submission_id),
            speak: spoken,
            text: prompt,
            origin: Origin::User,
            trace_id: Some(ids::hex(8)),
            sender: None,
            client: None,
            ..Message::default()
        };
        let told = [form];
        let said = actor.keep_with(
            &kept(&told),
            &message,
            Admission::Later,
            &clarp_actor::Marks::default(),
            now,
        )?;
        outs.push(said.1);
    }
    Ok(outs)
}

/// A page as it is kept, whole. On a thread that may wait for the disk.
pub(super) fn kept_page(pages: &dyn Blobs, page: &Page) -> Option<String> {
    let most = usize::try_from(page.bytes).ok()?;
    let bytes = pages.read(&page.blob(), 0, most).ok()?;
    (bytes.len() == most)
        .then(|| String::from_utf8(bytes).ok())
        .flatten()
}

/// Carries out what is asked of an agent's artifacts. On the agent's own thread. `pages` is
/// where the pages of reports are kept.
pub fn carry_out(
    actor: &mut Actor,
    record: &AgentRecord,
    want: &Want,
    now: i64,
    pages: &dyn Blobs,
) -> Result<Carried, ActorError> {
    // What ran out is closed before anything is answered about it.
    let mut outs = settle(actor, now)?;
    match want {
        Want::Undo {
            decision_id,
            expected_revision,
        } => {
            let planned = actor
                .artifacts()
                .undo(decision_id, *expected_revision, now)
                .map(|undo| match undo {
                    decisions::Undo::Open(artifact) => (artifact, false, None),
                    decisions::Undo::Reopened { artifact, queued } => (artifact, true, queued),
                });
            return reopened(actor, record, planned, outs, now);
        }
        Want::TakeBack {
            artifact_id,
            submission_id,
        } => {
            let planned = actor
                .artifacts()
                .take_back(artifact_id, submission_id, now)
                .map(|taken| match taken {
                    forms::Taken::Gone(form) => (form, false, None),
                    forms::Taken::Back { form, queued } => (form, true, queued),
                });
            return reopened(actor, record, planned, outs, now);
        }
        _ => {}
    }
    let maker = Maker {
        agent_id: &record.agent_id,
        session: &record.session,
        persona: &record.persona,
    };
    let mut receipt = None;
    let decided = {
        let (book, published) = (actor.artifacts(), actor.media());
        let page = |page: &Page| kept_page(pages, page);
        let made =
            |made: Result<Made, Refused>| made.map(|made| (made.artifact, made.changed, made.page));
        let changed = |changed: Result<(Artifact, bool), Refused>| {
            changed.map(|(artifact, changed)| (artifact, changed, None))
        };
        match want {
            Want::Create {
                new,
                taken_elsewhere,
                live_elsewhere,
            } => {
                let mut ctx = Ctx {
                    now_ms: now,
                    token_hex: &mut ids::hex,
                    taken: &|id| *taken_elsewhere || book.any(id).is_some(),
                    published,
                    elsewhere: &|_| *live_elsewhere,
                    page: &page,
                };
                made(book.create(maker, new, &mut ctx))
            }
            Want::Request(ask) => {
                let mut ctx = Ctx {
                    now_ms: now,
                    token_hex: &mut ids::hex,
                    taken: &|id| book.any(id).is_some(),
                    published,
                    elsewhere: &|_| false,
                    page: &page,
                };
                changed(
                    book.ask(maker, ask, &mut ctx)
                        .map(|artifact| (artifact, true)),
                )
            }
            Want::Update { artifact_id, data } => {
                let mut ctx = Ctx {
                    now_ms: now,
                    token_hex: &mut ids::hex,
                    taken: &|id| book.any(id).is_some(),
                    published,
                    elsewhere: &|_| false,
                    page: &page,
                };
                made(book.update(artifact_id, data, &mut ctx))
            }
            Want::Resolve {
                decision_id,
                expected_revision,
                choice,
                answer,
                on_behalf_session,
                designated,
                verified,
                known,
                synthesize_audio,
                hold_ms,
            } => {
                let given = Given {
                    expected_revision: *expected_revision,
                    choice: choice.as_ref(),
                    answer: answer.as_ref(),
                    synthesize_audio: *synthesize_audio,
                    hold_ms: *hold_ms,
                };
                let by = OnBehalf {
                    session: on_behalf_session.as_deref(),
                    designated,
                    verified,
                };
                changed(book.resolve(decision_id, &given, &by, &|_| *known, now))
            }
            Want::Dismiss {
                decision_id,
                expected_revision,
            } => changed(book.dismiss(decision_id, *expected_revision, now)),
            // Carried out above, where the agent's queue can be changed.
            Want::Undo { .. } | Want::TakeBack { .. } => Err(Refused {
                why: Why::Value,
                message: "an undo is carried out apart".to_string(),
            }),
            Want::Withdraw {
                decision_id,
                session,
            } => changed(book.withdraw(decision_id, session, now)),
            Want::Archive {
                artifact_id,
                archived,
                expected_updated_at,
            } => changed(book.archive(artifact_id, *archived, *expected_updated_at, now)),
            Want::Discard {
                artifact_id,
                expected_updated_at,
            } => changed(book.discard(artifact_id, *expected_updated_at, now)),
            Want::Pin {
                artifact_id,
                pinned,
            } => changed(book.pin(artifact_id, *pinned, now)),
            // Answers that came before under their id are answered as they were: two that
            // were sent at once come here one after the other.
            Want::Submit { artifact_id, sent } => match book.submission(&sent.submission_id) {
                Some((form, before)) => before.again(&form.artifact_id, sent).map(|said| {
                    receipt = Some(said);
                    (form.clone(), false, None)
                }),
                None => book.submitted(artifact_id, sent, now).map(|(form, said)| {
                    receipt = Some(said);
                    (form, true, None)
                }),
            },
            Want::SpecPublish(asked) => {
                let mut ctx = Ctx {
                    now_ms: now,
                    token_hex: &mut ids::hex,
                    taken: &|id| book.any(id).is_some(),
                    published,
                    elsewhere: &|_| false,
                    page: &page,
                };
                // What is only checked is checked where it is asked, and never comes here.
                book.spec_published(maker, asked, &mut ctx)
                    .and_then(|made| {
                        made.ok_or_else(|| spec::Refusal::new("not_open", "").refused())
                    })
                    .map(|made| (made, true, None))
            }
            Want::SpecSubmit {
                artifact_id,
                data,
                elsewhere,
                capable,
                hold_ms,
            } => {
                let elsewhere = elsewhere
                    .as_deref()
                    .map(|(id, before)| (id.as_str(), before));
                let catalog = book
                    .get(artifact_id)
                    .filter(|form| form.kind == spec::KIND)
                    .ok_or_else(|| spec::Refusal::new("not_open", "").refused())
                    .and_then(|form| {
                        if !capable.allows(form) {
                            return Err(spec::Refusal::new("client_contract", "").refused());
                        }
                        Catalog::embedded_version(render_spec::version(form)).map_err(|_| {
                            spec::Refusal::new(spec::CATALOG_UNAVAILABLE, "").refused()
                        })
                    });
                catalog
                    .and_then(|catalog| {
                        book.spec_submitted(&catalog, artifact_id, data, elsewhere, *hold_ms, now)
                    })
                    .map(|(form, said, changed)| {
                        receipt = Some(said);
                        (form, changed, None)
                    })
            }
        }
    };
    let (artifact, changed, page) = match decided {
        Ok(decided) => decided,
        Err(refused) => {
            return Ok(Carried {
                said: Err(refused),
                outs,
                taken_back: None,
            });
        }
    };
    // A report's page is kept before the report is written: what the log says of a report
    // never names a page that is not there.
    if let (Some(content), Some(named)) = (&page, &artifact.page) {
        pages
            .put(&named.blob(), content.as_bytes())
            .map_err(|error| ActorError::Io(format!("a report's page was not kept: {error}")))?;
    }
    if changed {
        outs.push(actor.keep(&kept(std::slice::from_ref(&artifact)), now)?);
    }
    // The artifact is shown as the change left it; then an answer is told to its agent.
    let shown = artifact.public(&record.persona, actor.goals(), now);
    outs.extend(settle(actor, now)?);
    let delivery_pending = actor
        .artifacts()
        .any(&artifact.artifact_id)
        .and_then(|artifact| artifact.decision.as_ref())
        .is_some_and(decisions::Decision::delivery_pending);
    Ok(Carried {
        said: Ok(Done {
            artifact: shown,
            changed,
            delivery_pending,
            receipt,
        }),
        outs,
        taken_back: None,
    })
}

/// An answer taken back, as it was planned on the agent's books: the artifact open again,
/// whether that changes anything, and the message the answer became where it is in the
/// agent's queue. That message is taken out of the queue first; once it no longer waits
/// there, the agent has the answer and it is too late. On the agent's own thread, so that
/// nothing starts in between.
fn reopened(
    actor: &mut Actor,
    record: &AgentRecord,
    planned: Result<(Artifact, bool, Option<String>), Refused>,
    mut outs: Vec<Outputs>,
    now: i64,
) -> Result<Carried, ActorError> {
    let (artifact, changed, queued) = match planned {
        Ok(planned) => planned,
        Err(refused) => {
            return Ok(Carried {
                said: Err(refused),
                outs,
                taken_back: None,
            });
        }
    };
    let records = kept(std::slice::from_ref(&artifact));
    let mut taken_back = None;
    if let Some(message_id) = queued {
        let waiting = actor
            .queue()?
            .into_iter()
            .find(|w| w.message_id == message_id);
        if let Some(waiting) = waiting {
            let (withdrawn, out) = actor.withdraw_with(&records, waiting.turn, "user", now)?;
            if withdrawn {
                outs.push(out);
                taken_back = Some(waiting);
            }
        }
        if taken_back.is_none() {
            return Ok(Carried {
                said: Err(Refused {
                    why: Why::Value,
                    message: decisions::TOO_LATE.to_string(),
                }),
                outs,
                taken_back: None,
            });
        }
    } else if changed {
        outs.push(actor.keep(&records, now)?);
    }
    let shown = artifact.public(&record.persona, actor.goals(), now);
    Ok(Carried {
        said: Ok(Done {
            artifact: shown,
            changed,
            delivery_pending: false,
            receipt: None,
        }),
        outs,
        taken_back,
    })
}

