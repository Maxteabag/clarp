//! What agents made for the user and what they ask the user, as the Host serves it.
//!
//! The rules are in [`clarp_kernel::artifacts`]. An artifact is in the log of the agent that
//! made it, so everything that changes one is carried out on that agent's thread
//! ([`carry_out`]); what the apps read across agents (the library, the inbox, an artifact by
//! its id) is read off the books the agents publish. The routes answer as the Python Host's
//! do (`server/lib/routes/artifacts.py`): the same statuses, the same words.
//!
//! When the user answers a request, the answer is told to the agent that asked as a
//! message, and the request's mark that it was told is written in the same append: an
//! answer is told once, also across a kill of the Host between the two.

pub(crate) mod events;
use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, Mutex, OnceLock, PoisonError, Weak};

use axum::extract::{Extension, Path, Query, RawQuery, State};
use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use clarp_actor::{Actor, ActorError, Kept, Outputs};
use clarp_kernel::artifacts::decisions::{self, Ask, Given, OnBehalf};
use clarp_kernel::artifacts::forms::{self, Sent, Submission};
use clarp_kernel::artifacts::render_spec::{self as spec, Catalog, J, Publish};
use clarp_kernel::artifacts::reports::{self, Page, Revisions};
use clarp_kernel::artifacts::updates;
use clarp_kernel::artifacts::{
    self, Artifact, ArtifactBook, Ctx, Listing, Made, Maker, New, Refused, Shelf, Why,
};
use clarp_kernel::conversation::Message;
use clarp_kernel::goals::GoalBook;
use clarp_kernel::media::MediaBook;
use clarp_kernel::push;
use clarp_kernel::python;
use clarp_kernel::turn::{Admission, Origin};
use clarp_ports::blobs::Blobs;
use serde::Serialize;
use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};

use crate::agent::View;
use crate::edge::{ApiError, App, Presented, Principal};
use crate::fleet::{AgentRecord, Directory, Member};
use crate::ids;
use crate::pairing::Scope;
use crate::pusher::Requested;
use crate::render_spec;
use clarp_kernel::notify_events::Loc;

/// An agent's books as anyone may read them without asking the agent.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct Books {
    pub artifacts: ArtifactBook,
    pub goals: GoalBook,
    /// The files the agent published.
    pub media: Arc<MediaBook>,
}

/// What is asked of one agent's artifacts.
#[derive(Debug, Clone, PartialEq)]
pub enum Want {
    Create {
        new: New,
        /// Another agent has an artifact with the id this one is to get.
        taken_elsewhere: bool,
        /// And has not thrown it away.
        live_elsewhere: bool,
    },
    Update {
        artifact_id: String,
        data: Value,
    },
    /// A request to the user.
    Request(Box<Ask>),
    Resolve {
        decision_id: String,
        expected_revision: i64,
        choice: Option<Value>,
        answer: Option<Value>,
        on_behalf_session: Option<String>,
        /// The sessions the owner lets answer in his place.
        designated: Vec<String>,
        /// The session of the turn that asks, where it is one; empty otherwise.
        verified: String,
        /// An agent has the session that answers in the user's place.
        known: bool,
        /// The app asks for the agent's reply to the answer to be spoken.
        synthesize_audio: bool,
        /// How long the answer is held from the agent, for its user to take it back.
        hold_ms: i64,
    },
    /// The user takes their answer back while the agent does not have it yet.
    Undo {
        decision_id: String,
        expected_revision: i64,
    },
    /// The user takes answers they sent to a form back while its agent has not started on
    /// them.
    TakeBack {
        artifact_id: String,
        submission_id: String,
    },
    Dismiss {
        decision_id: String,
        expected_revision: i64,
    },
    Withdraw {
        decision_id: String,
        session: String,
    },
    Archive {
        artifact_id: String,
        archived: bool,
        expected_updated_at: i64,
    },
    Discard {
        artifact_id: String,
        expected_updated_at: i64,
    },
    Pin {
        artifact_id: String,
        pinned: bool,
    },
    /// A user's answers to a form.
    Submit {
        artifact_id: String,
        sent: Box<Sent>,
    },
    /// A render spec published, or published again as its next revision.
    SpecPublish(Box<Publish>),
    /// A user's answers to a render spec, read as the Python Host reads them. `elsewhere`
    /// is a submission under the same id in another agent's book, with its artifact's id.
    SpecSubmit {
        artifact_id: String,
        data: Box<J>,
        elsewhere: Option<Box<(String, Submission)>>,
        capable: render_spec::Access,
        /// How long the answers are held from the agent, for their user to take them back.
        hold_ms: i64,
    },
}

/// What was done: the artifact as it is shown, whether anything changed, and whether how a
/// request ended still waits to be told to its agent.
#[derive(Debug, Clone, PartialEq)]
pub struct Done {
    pub artifact: Value,
    pub changed: bool,
    pub delivery_pending: bool,
    /// What the one who sent answers to a form is answered.
    pub receipt: Option<Value>,
}

/// What carrying something out comes to, for the agent's thread: the answer, and what the
/// actor decided beside it.
pub struct Carried {
    pub said: Result<Done, Refused>,
    pub outs: Vec<Outputs>,
    /// The message an undo took out of the agent's queue, for those who watch the queue.
    pub taken_back: Option<clarp_actor::Waiting>,
}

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
fn kept_page(pages: &dyn Blobs, page: &Page) -> Option<String> {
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

/// The agents with what they publish, read once for one request.
struct Fleet(Vec<(Arc<Member>, Arc<View>)>);

impl Fleet {
    fn of(app: &App) -> Self {
        let directory = app.fleet.directory();
        let agents = directory.members.iter();
        Self(
            agents
                .map(|member| (member.clone(), member.agent.view()))
                .collect(),
        )
    }

    /// Collects both the full `Weak<Books>` slice for cache validation and only the members that
    /// actually hold artifacts in one pass over `directory`.
    fn with_books(directory: &Directory) -> (Self, Vec<Weak<Books>>) {
        let mut books = Vec::with_capacity(directory.members.len() + directory.janitors.len());
        let mut non_empty = Vec::new();
        for member in &directory.members {
            let view = member.agent.view();
            books.push(Arc::downgrade(&view.books));
            if view.books.artifacts.artifacts().next().is_some() {
                non_empty.push((member.clone(), view));
            }
        }
        for member in &directory.janitors {
            let view = member.agent.view();
            books.push(Arc::downgrade(&view.books));
        }
        (Self(non_empty), books)
    }

    /// Scoped variant of [`Self::with_books`] for `/artifacts?session=&agent_id=`.
    /// When scoped to a session or agent id, watches only the matching member(s)' `Books`
    /// handles so unrelated agent writes never bust scoped artifact queries.
    fn scoped_with_books(directory: &Directory, session: &str, id: &str) -> (Self, BookWatch) {
        if session.is_empty() && id.is_empty() {
            let (fleet, books) = Self::with_books(directory);
            return (fleet, BookWatch::All(books));
        }
        let mut watched = Vec::new();
        let mut non_empty = Vec::new();
        for (idx, member) in directory.members.iter().enumerate() {
            if (!session.is_empty() && member.record.session != session)
                || (!id.is_empty() && member.record.agent_id != id)
            {
                continue;
            }
            let view = member.agent.view();
            watched.push((idx, false, Arc::downgrade(&view.books)));
            if view.books.artifacts.artifacts().next().is_some() {
                non_empty.push((member.clone(), view));
            }
        }
        for (idx, member) in directory.janitors.iter().enumerate() {
            if (!session.is_empty() && member.record.session != session)
                || (!id.is_empty() && member.record.agent_id != id)
            {
                continue;
            }
            let view = member.agent.view();
            watched.push((idx, true, Arc::downgrade(&view.books)));
            if view.books.artifacts.artifacts().next().is_some() {
                non_empty.push((member.clone(), view));
            }
        }
        (Self(non_empty), BookWatch::Scoped(watched))
    }

    /// Published and moved artifacts both take their session and id from the maker
    /// of their shelf. Read just the matching shelf when either key is supplied.
    fn scoped(app: &App, session: &str, id: &str) -> Self {
        if session.is_empty() && id.is_empty() {
            return Self::of(app);
        }
        let dir = app.fleet.directory();
        let janitor = dir.janitor(if session.is_empty() { id } else { session });
        Self(
            dir.members
                .iter()
                .chain(janitor)
                .filter(|member| session.is_empty() || member.record.session == session)
                .filter(|member| id.is_empty() || member.record.agent_id == id)
                .map(|member| (member.clone(), member.agent.view()))
                .collect(),
        )
    }

    /// The roster and the one janitor whose shelf holds this decision (its exact id): a card of
    /// the Quota keeper answered by its id, as the Python Host's janitors, which are agents
    /// there, ask their owner. Never a list the roster's members make.
    fn holding(app: &App, decision_id: &str) -> Self {
        let mut fleet = Self::of(app);
        let dir = app.fleet.directory();
        let holds = |m: &&Arc<Member>| {
            let view = m.agent.view();
            view.books.artifacts.of_decision(decision_id).is_some()
        };
        if let Some(m) = dir.janitors.iter().find(holds) {
            fleet.0.push((m.clone(), m.agent.view()));
        }
        fleet
    }

    fn shelves(&self) -> Vec<Shelf<'_>> {
        self.0
            .iter()
            .map(|(member, view)| Shelf {
                maker: Maker {
                    agent_id: &member.record.agent_id,
                    session: &member.record.session,
                    persona: &member.record.persona,
                },
                artifacts: &view.books.artifacts,
                goals: &view.books.goals,
            })
            .collect()
    }

    /// The agent that has the artifact with this id. `discarded` also finds one that was
    /// discarded.
    fn holder(&self, artifact_id: &str, discarded: bool) -> Option<&Arc<Member>> {
        let has = |view: &View| {
            let found = view.books.artifacts.any(artifact_id);
            found.is_some_and(|artifact| discarded || artifact.deleted_at.is_none())
        };
        self.0
            .iter()
            .find(|(_, view)| has(view))
            .map(|(member, _)| member)
    }

    fn spec(&self, artifact_id: &str) -> Option<&Artifact> {
        self.0
            .iter()
            .find_map(|(_, view)| view.books.artifacts.any(artifact_id))
            .filter(|artifact| artifact.kind == spec::KIND)
    }

    /// The agent that asked the request with this id.
    fn asker(&self, decision_id: &str) -> Option<&Arc<Member>> {
        let asked = |view: &View| view.books.artifacts.of_decision(decision_id).is_some();
        self.0
            .iter()
            .find(|(_, view)| asked(view))
            .map(|(member, _)| member)
    }
}

/// The session of the agent that made the artifact with this id, a discarded one too; `None`
/// where no agent of the roster has it. The guard of bound agents' words asks it
/// ([`crate::bound_privacy`]).
pub(crate) fn maker_of(app: &App, artifact_id: &str) -> Option<String> {
    let fleet = Fleet::of(app);
    let maker = fleet.holder(artifact_id, true);
    maker.map(|member| member.record.session.clone())
}

fn refused(status: StatusCode, message: impl Into<String>) -> ApiError {
    ApiError::new(status, message)
}

/// A refusal of the rules as the routes answer it: what the caller may not do is forbidden,
/// everything else is a conflict with what is there.
fn conflict(why: Refused) -> ApiError {
    let status = match why.why {
        Why::Permission => StatusCode::FORBIDDEN,
        Why::Value | Why::Integrity => StatusCode::CONFLICT,
        Why::Spec(_) => return render_spec::said(why),
    };
    ApiError::new(status, why.message)
}

/// The body of a request, which has to be a JSON object.
fn object(body: &[u8]) -> Result<Map<String, Value>, ApiError> {
    match serde_json::from_slice(body) {
        Ok(Value::Object(fields)) => Ok(fields),
        _ => Err(refused(StatusCode::BAD_REQUEST, "json object required")),
    }
}

/// A field as the text it is, where what says nothing is no text.
fn said(data: &Map<String, Value>, key: &str, otherwise: &str) -> String {
    match data.get(key) {
        Some(Value::String(text)) if !text.is_empty() => text.clone(),
        Some(value) if decisions::says_yes(value) => value.to_string(),
        _ => otherwise.to_string(),
    }
}

/// A field that has to be a whole number, and is no truth value.
fn whole(data: &Map<String, Value>, key: &str) -> Result<Value, ApiError> {
    match data.get(key) {
        Some(value) if value.is_i64() || value.is_u64() => Ok(value.clone()),
        _ => Err(refused(
            StatusCode::BAD_REQUEST,
            format!("{key} must be an integer"),
        )),
    }
}

async fn ask_agent(member: &Member, want: Want) -> Result<Done, ApiError> {
    member.agent.artifact(want).await?.map_err(conflict)
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct PageCacheKey {
    blobs_ptr: usize,
    sha256: String,
    bytes: u64,
}

#[derive(Default)]
struct PageCache {
    entries: HashMap<PageCacheKey, Arc<String>>,
    order: VecDeque<PageCacheKey>,
    total_bytes: usize,
}

const PAGE_CACHE_MAX_ENTRIES: usize = 32;
const PAGE_CACHE_MAX_BYTES: usize = 4 << 20;
const PAGE_CACHE_SINGLE_MAX: usize = 2 << 20;

fn page_cache() -> &'static Mutex<PageCache> {
    static CACHE: OnceLock<Mutex<PageCache>> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(PageCache::default()))
}

fn blobs_id(blobs: &Arc<dyn Blobs>) -> usize {
    Arc::as_ptr(blobs) as *const () as usize
}

fn page_cache_key(blobs_ptr: usize, page: &Page) -> PageCacheKey {
    PageCacheKey {
        blobs_ptr,
        sha256: page.sha256.clone(),
        bytes: page.bytes,
    }
}

fn cached_page(blobs_ptr: usize, page: &Page) -> Option<Arc<String>> {
    let key = page_cache_key(blobs_ptr, page);
    let cache = page_cache().lock().unwrap_or_else(PoisonError::into_inner);
    cache.entries.get(&key).cloned()
}

fn store_page(blobs_ptr: usize, page: &Page, content: Arc<String>) {
    let size = content.len();
    if size > PAGE_CACHE_SINGLE_MAX {
        return;
    }
    let key = page_cache_key(blobs_ptr, page);
    let mut cache = page_cache().lock().unwrap_or_else(PoisonError::into_inner);
    if cache.entries.contains_key(&key) {
        return;
    }
    while cache.entries.len() >= PAGE_CACHE_MAX_ENTRIES
        || cache.total_bytes.saturating_add(size) > PAGE_CACHE_MAX_BYTES
    {
        let Some(oldest) = cache.order.pop_front() else {
            break;
        };
        if let Some(removed) = cache.entries.remove(&oldest) {
            cache.total_bytes = cache.total_bytes.saturating_sub(removed.len());
        }
    }
    cache.total_bytes = cache.total_bytes.saturating_add(size);
    cache.order.push_back(key.clone());
    cache.entries.insert(key, content);
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct HistoryDigestKey {
    plan_id: String,
    revision: u64,
    updated_at: i64,
    count: usize,
    last_at: String,
}

type HistoryDigestMap = HashMap<HistoryDigestKey, String>;

const HISTORY_DIGEST_CACHE_MAX: usize = 512;

fn history_digest_cache() -> &'static Mutex<HistoryDigestMap> {
    static CACHE: OnceLock<Mutex<HistoryDigestMap>> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(HashMap::new()))
}

fn history_digest_for(plan_meta: Option<(&str, u64, i64)>, history: &Value) -> String {
    let entries = history.as_array().map_or(&[][..], Vec::as_slice);
    let key = plan_meta
        .filter(|(id, rev, updated)| !id.is_empty() && *rev > 0 && *updated > 0)
        .map(|(plan_id, revision, updated_at)| HistoryDigestKey {
            plan_id: plan_id.to_owned(),
            revision,
            updated_at,
            count: entries.len(),
            last_at: entries
                .last()
                .and_then(|entry| entry.get("at"))
                .map(Value::to_string)
                .unwrap_or_default(),
        });
    if let Some(key) = &key {
        let cache = history_digest_cache()
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if let Some(digest) = cache.get(key) {
            return digest.clone();
        }
    }
    use std::fmt::Write as _;
    let raw = Sha256::digest(python::canonical(history).as_bytes());
    let mut digest = String::with_capacity(3 + raw.len() * 2);
    digest.push_str("h1:");
    for byte in raw {
        let _ = write!(digest, "{byte:02x}");
    }
    if let Some(key) = key {
        let mut cache = history_digest_cache()
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if cache.len() >= HISTORY_DIGEST_CACHE_MAX && !cache.contains_key(&key) {
            cache.clear();
        }
        cache.insert(key, digest.clone());
    }
    digest
}

/// A report's page as it is kept, served from the content-addressed cache or read on a blocking thread.
async fn page_of_shared(app: &App, page: &Page) -> Option<Arc<String>> {
    let blobs_ptr = blobs_id(&app.blobs);
    if let Some(cached) = cached_page(blobs_ptr, page) {
        return Some(cached);
    }
    let (blobs, cloned_page) = (app.blobs.clone(), page.clone());
    let read = tokio::task::spawn_blocking(move || kept_page(blobs.as_ref(), &cloned_page)).await;
    let content = Arc::new(read.ok().flatten()?);
    store_page(blobs_ptr, page, Arc::clone(&content));
    Some(content)
}

/// A report's page as it is kept, read on a thread that may wait for the disk.
async fn page_of(app: &App, page: &Page) -> Option<String> {
    page_of_shared(app, page).await.map(|s| (*s).clone())
}

/// A row as it is answered: as a representation asks for it, with its report's page put
/// back, or named where a list leaves it out.
pub(crate) async fn shown(
    app: &App,
    mut row: Value,
    representation: &str,
    capable: render_spec::Access,
) -> Value {
    mark_specs(app, std::slice::from_mut(&mut row), capable);
    with_page(app, row, representation).await
}

/// All spec rows of one response use the same fleet view. Release it before page I/O.
fn mark_specs(app: &App, rows: &mut [Value], capable: render_spec::Access) {
    if capable == render_spec::Access::default() {
        return;
    }
    let mut fleet = None;
    for row in rows.iter_mut().filter(|row| row["type"] == spec::KIND) {
        let fleet = fleet.get_or_insert_with(|| Fleet::of(app));
        let id = row["artifact_id"].as_str().unwrap_or("");
        if let Some(artifact) = fleet.spec(id)
            && capable.allows(artifact)
        {
            spec::marked(row, artifact);
        }
    }
}

async fn with_page(app: &App, mut row: Value, representation: &str) -> Value {
    let page = reports::named_page(&mut row);
    let mut row = represented(row, representation);
    match page {
        Some(page) if representation == "summary-v1" => reports::without_page(&mut row, &page),
        Some(page) => {
            let content = page_of_shared(app, &page).await;
            if content.is_none() {
                eprintln!("clarp-host: the page of a report is not where it is kept");
            }
            reports::with_page(&mut row, content.as_deref().map_or("", String::as_str));
        }
        None => {}
    }
    row
}

/// Rows as they are answered, in their order. Report page misses are deduplicated and batched
/// into one blocking read instead of awaiting disk I/O sequentially per row.
async fn all_shown(
    app: &App,
    mut rows: Vec<Value>,
    representation: &str,
    capable: render_spec::Access,
) -> Vec<Value> {
    mark_specs(app, &mut rows, capable);
    fill_pages(app, rows, representation).await
}

async fn fill_pages(app: &App, rows: Vec<Value>, representation: &str) -> Vec<Value> {
    let blobs_ptr = blobs_id(&app.blobs);
    let mut answered = Vec::with_capacity(rows.len());
    let mut missing: Vec<(usize, Page)> = Vec::new();
    for mut row in rows {
        let page = reports::named_page(&mut row);
        let mut row = represented(row, representation);
        match page {
            Some(page) if representation == "summary-v1" => reports::without_page(&mut row, &page),
            Some(page) => {
                if let Some(content) = cached_page(blobs_ptr, &page) {
                    reports::with_page(&mut row, &content);
                } else {
                    missing.push((answered.len(), page));
                }
            }
            None => {}
        }
        answered.push(row);
    }
    if !missing.is_empty() {
        // Deduplicate blob reads when multiple rows reference the same report page.
        let mut unique_index: HashMap<(String, u64), usize> = HashMap::new();
        let mut to_read: Vec<Page> = Vec::new();
        let mut row_slot: Vec<(usize, usize)> = Vec::with_capacity(missing.len());
        for (idx, page) in missing {
            let key = (page.sha256.clone(), page.bytes);
            let slot = *unique_index.entry(key).or_insert_with(|| {
                let slot = to_read.len();
                to_read.push(page);
                slot
            });
            row_slot.push((idx, slot));
        }
        let blobs = app.blobs.clone();
        let read_pages = to_read.clone();
        let fetched = crate::packed::run_heavy(move || {
            read_pages
                .into_iter()
                .map(|page| {
                    kept_page(blobs.as_ref(), &page).map(|mut text| {
                        if text.capacity() > text.len() + text.len() / 8 {
                            text.shrink_to_fit();
                        }
                        Arc::new(text)
                    })
                })
                .collect::<Vec<_>>()
        })
        .await
        .unwrap_or_default();
        for (page, content) in to_read.iter().zip(fetched.iter()) {
            if let Some(shared) = content {
                store_page(blobs_ptr, page, Arc::clone(shared));
            }
        }
        for (idx, slot) in row_slot {
            match fetched.get(slot).and_then(Option::as_ref) {
                Some(shared) => {
                    reports::with_page(&mut answered[idx], shared);
                }
                None => {
                    eprintln!("clarp-host: the page of a report is not where it is kept");
                    reports::with_page(&mut answered[idx], "");
                }
            }
        }
    }
    answered
}

/// A render spec as its agent keeps it, also one that was thrown away.
fn spec_of(app: &App, artifact_id: &str) -> Option<Artifact> {
    Fleet::of(app).spec(artifact_id).cloned()
}

fn omit_plan_history(plan: &mut Value) {
    let plan_meta = (|| {
        Some((
            plan.get("plan_id")?.as_str()?.to_owned(),
            plan.get("revision")?.as_u64()?,
            plan.get("updated_at")?.as_i64()?,
        ))
    })();
    let goal = plan.get_mut("goal").and_then(Value::as_object_mut);
    if let Some(goal) = goal
        && let Some(history) = goal.remove("history")
    {
        let entries = history.as_array().map_or(&[][..], Vec::as_slice);
        let last_at = entries.last().and_then(|entry| entry.get("at")).cloned();
        let meta_ref = plan_meta
            .as_ref()
            .map(|(id, rev, updated)| (id.as_str(), *rev, *updated));
        let digest = history_digest_for(meta_ref, &history);
        let left_out = json!({
            "reason": "summary",
            "count": entries.len(),
            "last_at": last_at,
            "digest": digest,
        });
        goal.insert("history_omitted".to_string(), left_out);
    }
}

/// The artifact as a representation asks for it: as it is, without the payload its fields
/// were taken from, or also without the bodies a list does not need.
fn represented(mut item: Value, representation: &str) -> Value {
    if representation.is_empty() {
        return item;
    }
    if let Some(fields) = item.as_object_mut() {
        fields.remove("payload");
    }
    if representation == "flat-v1" {
        return item;
    }
    // A plan's history is left out of a list: how much there is of it, when the last of it
    // was, and a digest by which an app knows the history it holds is this one.
    if let Some(plan) = item.get_mut("plan") {
        omit_plan_history(plan);
    }
    item
}

fn representation(query: &std::collections::HashMap<String, String>) -> Result<&str, ApiError> {
    match query.get("representation").map_or("", String::as_str) {
        known @ ("" | "flat-v1" | "summary-v1") => Ok(known),
        _ => Err(refused(
            StatusCode::BAD_REQUEST,
            "unsupported artifact representation",
        )),
    }
}

const LIBRARY_CACHE_MAX: usize = 8;
const LIBRARY_CACHE_MAX_BYTES: usize = 12 << 20;
const LIBRARY_CACHE_TOTAL_MAX_BYTES: usize = 12 << 20;
const SCOPED_LIBRARY_CACHE_MAX: usize = 4;
const SCOPED_LIBRARY_CACHE_TOTAL_MAX_BYTES: usize = 4 << 20;
const LIBRARY_TTL_QUIET_MS: i64 = 60_000;
const LIBRARY_TTL_ACTIVE_MS: i64 = 5_000;

const RETIRED_ARTIFACT_TYPES: [&str; 4] = ["image", "image_gallery", "live_task", "event"];
const SAFE_INTEGER: i64 = 9_007_199_254_740_991;
const INTEGER_FIELDS: [&str; 9] = [
    "duration_ms",
    "size_bytes",
    "row_count",
    "source_count",
    "files_changed",
    "additions",
    "deletions",
    "total_steps",
    "completed_steps",
];
const PUBLIC_FIELDS: [&str; 51] = [
    "target_at",
    "url",
    "thumbnail_url",
    "mime_type",
    "file_name",
    "content",
    "source_url",
    "commit",
    "branch",
    "repository",
    "progress",
    "duration_ms",
    "size_bytes",
    "row_count",
    "source_count",
    "sources",
    "columns",
    "rows",
    "chart",
    "recipients",
    "subject",
    "starts_at",
    "ends_at",
    "time_zone",
    "location",
    "notes",
    "all_day",
    "version",
    "build",
    "environment",
    "files_changed",
    "additions",
    "deletions",
    "diff",
    "path_label",
    "artifact_ids",
    "asset_id",
    "asset_ids",
    "root",
    "relative_path",
    "provider",
    "run_id",
    "run_url",
    "workflow_name",
    "current_step",
    "conclusion",
    "total_steps",
    "completed_steps",
    "read_only",
    "connect_origins",
    "metadata",
];

fn artifact_is_listed(artifact: &Artifact) -> bool {
    artifact.deleted_at.is_none() && !RETIRED_ARTIFACT_TYPES.contains(&artifact.kind.as_str())
}

fn scalar_value(value: &Value) -> bool {
    match value {
        Value::Null | Value::String(_) | Value::Bool(_) => true,
        Value::Number(number) => match number.as_i64() {
            Some(whole) => whole.abs() <= SAFE_INTEGER,
            None => number.as_f64().is_some_and(f64::is_finite) && !number.is_u64(),
        },
        _ => false,
    }
}

fn chart_is_typed(chart: &Value) -> bool {
    chart.is_object()
        && matches!(
            chart.get("kind").and_then(Value::as_str),
            Some("bar" | "line")
        )
        && ["category_column", "value_column"]
            .iter()
            .all(|field| chart.get(field).is_none_or(Value::is_string))
}

fn shown_as_it_is(key: &str, value: &Value) -> bool {
    let strings = |value: &Value| {
        value
            .as_array()
            .is_some_and(|items| items.iter().all(Value::is_string))
    };
    match key {
        "progress" => value
            .as_f64()
            .is_some_and(|progress| value.is_number() && (0.0..=1.0).contains(&progress)),
        "all_day" | "read_only" => value.is_boolean(),
        "connect_origins" => reports::connect_origins(value).is_ok(),
        "columns" | "recipients" | "artifact_ids" | "asset_ids" => strings(value),
        "rows" => value.as_array().is_some_and(|rows| {
            rows.iter().all(|row| {
                row.as_array()
                    .is_some_and(|cells| cells.iter().all(scalar_value))
            })
        }),
        "sources" => value.as_array().is_some_and(|sources| {
            sources.iter().all(|source| {
                source.is_object()
                    && source.get("title").is_some_and(Value::is_string)
                    && source.get("url").is_some_and(Value::is_string)
            })
        }),
        "chart" => chart_is_typed(value),
        "metadata" => value.is_object(),
        key if INTEGER_FIELDS.contains(&key) => value.is_i64() || value.is_u64(),
        _ => value.is_string(),
    }
}

struct PayloadWithContent<'a> {
    payload: &'a Map<String, Value>,
    content: &'a str,
}

impl Serialize for PayloadWithContent<'_> {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        use serde::ser::SerializeMap as _;
        let has_content = self.payload.contains_key("content");
        let len = self.payload.len() + usize::from(!has_content);
        let mut map = serializer.serialize_map(Some(len))?;
        for (key, value) in self.payload {
            if key == "content" {
                map.serialize_entry("content", self.content)?;
            } else {
                map.serialize_entry(key, value)?;
            }
        }
        if !has_content {
            map.serialize_entry("content", self.content)?;
        }
        map.end()
    }
}

/// Threshold above which list responses omit bulky HTML form pages (emitting `content_omitted`)
/// and strip redundant `payload.content` / `payload.diff` duplicates.
const LIST_INLINE_CONTENT_LIMIT: usize = 4_096;
/// Threshold above which list responses cap non-`html_form` inline `content`/`diff` blobs.
const LIST_MAX_INLINE_TEXT_BYTES: usize = 16_384;
/// Plan history count above which default list responses omit history via `history_omitted`.
const LIST_PLAN_HISTORY_LIMIT: usize = 5;
/// Maximum step title characters kept in slimmed plan list rows.
const LIST_ITEM_TITLE_MAX_CHARS: usize = 120;
/// Maximum item detail characters kept in slimmed non-goal plan list rows.
const LIST_ITEM_DETAIL_MAX_CHARS: usize = 160;
/// Maximum goal outcome characters kept in slimmed plan list rows.
const LIST_GOAL_OUTCOME_MAX_CHARS: usize = 120;
/// Maximum continuation reason characters kept for attention/blocked/waiting goals in list rows.
const LIST_GOAL_REASON_MAX_CHARS: usize = 120;
/// Maximum unslimmed goal text length before a plan is treated as bulky on default lists.
const LIST_GOAL_BULKY_TEXT_BYTES: usize = 200;

fn sha256_hex(bytes: &[u8]) -> String {
    use std::fmt::Write as _;
    let finalized = Sha256::digest(bytes);
    let mut out = String::with_capacity(finalized.len() * 2);
    for byte in finalized {
        let _ = write!(out, "{byte:02x}");
    }
    out
}

fn truncate_list_text(text: &str, max_bytes: usize) -> String {
    if text.len() <= max_bytes {
        return text.to_owned();
    }
    let mut end = max_bytes;
    while end > 0 && !text.is_char_boundary(end) {
        end -= 1;
    }
    let mut out = String::with_capacity(end + 32);
    out.push_str(&text[..end]);
    out.push_str("\n… (truncated in list view)");
    out
}

fn clip_chars(text: &str, max_chars: usize) -> Option<String> {
    if text.chars().count() <= max_chars {
        return None;
    }
    let clipped: String = text.chars().take(max_chars).collect();
    Some(format!("{clipped}…"))
}

fn slim_plan_items(items: &mut [Value], has_goal: bool) {
    for item in items {
        let Some(obj) = item.as_object_mut() else {
            continue;
        };
        obj.remove("plan_id");
        if obj
            .get("required")
            .is_some_and(|v| v == &Value::Bool(true) || v.as_i64() == Some(1))
        {
            obj.remove("required");
        }
        if obj.get("parent_id").is_some_and(Value::is_null) {
            obj.remove("parent_id");
        }
        if obj
            .get("paused")
            .is_some_and(|v| v.is_null() || v == &Value::Bool(false))
        {
            obj.remove("paused");
        }
        if let Some(title) = obj.get("title").and_then(Value::as_str)
            && let Some(clipped) = clip_chars(title, LIST_ITEM_TITLE_MAX_CHARS)
        {
            obj.insert("title".to_owned(), Value::String(clipped));
        }
        if has_goal {
            // Durable goal plans carry `history_omitted`, so clients hydrate full detail on open.
            // Keep `detail: ""` (required String in iOS `AgentTaskItem`).
            obj.insert("detail".to_owned(), Value::String(String::new()));
            obj.remove("started_at");
            obj.remove("completed_at");
        } else {
            if let Some(detail) = obj.get("detail").and_then(Value::as_str)
                && let Some(clipped) = clip_chars(detail, LIST_ITEM_DETAIL_MAX_CHARS)
            {
                obj.insert("detail".to_owned(), Value::String(clipped));
            }
            if obj.get("started_at").is_some_and(Value::is_null) {
                obj.remove("started_at");
            }
            if obj.get("completed_at").is_some_and(Value::is_null) {
                obj.remove("completed_at");
            }
        }
        if let Some(subtasks) = obj.get_mut("subtasks").and_then(Value::as_array_mut) {
            slim_plan_items(subtasks, has_goal);
        }
    }
}

fn slim_plan_extras(plan: &mut Value) {
    let Some(obj) = plan.as_object_mut() else {
        return;
    };
    let has_goal = obj.get("goal").is_some_and(Value::is_object);
    for key in [
        "history",
        "subgoals",
        "ledger",
        "updater",
        "counts",
        "agent_id",
        "session",
        "recovery_enabled",
        "completion_verified",
    ] {
        obj.remove(key);
    }
    if obj.get("completed_at").is_some_and(Value::is_null) {
        obj.remove("completed_at");
    }
    if obj.get("legacy") == Some(&Value::Bool(false)) {
        obj.remove("legacy");
    }
    if let Some(items) = obj.get_mut("items").and_then(Value::as_array_mut) {
        slim_plan_items(items, has_goal);
    }
    if let Some(goal) = obj.get_mut("goal").and_then(Value::as_object_mut) {
        for key in [
            "documents",
            "updater",
            "checkpoint",
            "native_session_id",
            "owner_agent_id",
            "recovery_limit",
            "history_offset",
        ] {
            goal.remove(key);
        }
        if let Some(outcome) = goal.get("outcome").and_then(Value::as_str)
            && let Some(clipped) = clip_chars(outcome, LIST_GOAL_OUTCOME_MAX_CHARS)
        {
            goal.insert("outcome".to_owned(), Value::String(clipped));
        }
        if goal.contains_key("limits") {
            goal.insert("limits".to_owned(), Value::String(String::new()));
        }
        if goal.contains_key("criteria") {
            goal.insert("criteria".to_owned(), Value::Array(Vec::new()));
        }
        if let Some(continuation) = goal.get("continuation").and_then(Value::as_object) {
            let state = continuation
                .get("state")
                .and_then(Value::as_str)
                .unwrap_or("idle")
                .to_owned();
            let reason = if matches!(
                state.as_str(),
                "blocked" | "attention" | "waiting" | "retry"
            ) {
                let raw = continuation
                    .get("reason")
                    .and_then(Value::as_str)
                    .unwrap_or("");
                clip_chars(raw, LIST_GOAL_REASON_MAX_CHARS).unwrap_or_else(|| raw.to_owned())
            } else {
                String::new()
            };
            let mut slim_cont = Map::with_capacity(3);
            slim_cont.insert("state".to_owned(), Value::String(state));
            slim_cont.insert("reason".to_owned(), Value::String(reason));
            if let Some(due_at) = continuation.get("due_at").filter(|v| !v.is_null()) {
                slim_cont.insert("due_at".to_owned(), due_at.clone());
            }
            goal.insert("continuation".to_owned(), Value::Object(slim_cont));
        }
    }
}

fn plan_is_bulky(plan: &Value) -> bool {
    let goal = plan.get("goal").and_then(Value::as_object);
    let goal_bulky = goal.is_some_and(|g| {
        g.get("history_omitted").is_some_and(Value::is_object)
            || g.get("history")
                .and_then(Value::as_array)
                .is_some_and(|h| h.len() > LIST_PLAN_HISTORY_LIMIT)
            || g.get("checkpoint").is_some_and(Value::is_object)
            || g.get("updater").is_some_and(Value::is_object)
            || g.get("documents")
                .and_then(Value::as_array)
                .is_some_and(|d| !d.is_empty())
            || g.get("outcome")
                .and_then(Value::as_str)
                .is_some_and(|s| s.len() > LIST_GOAL_BULKY_TEXT_BYTES)
            || g.get("limits")
                .and_then(Value::as_str)
                .is_some_and(|s| s.len() > LIST_GOAL_BULKY_TEXT_BYTES)
            || g.get("criteria")
                .and_then(Value::as_array)
                .is_some_and(|criteria| {
                    criteria.iter().any(|c| {
                        c.get("evidence")
                            .and_then(Value::as_str)
                            .is_some_and(|e| !e.is_empty())
                            || c.get("text")
                                .and_then(Value::as_str)
                                .is_some_and(|t| t.len() > LIST_ITEM_DETAIL_MAX_CHARS)
                    })
                })
    });
    let plan_history_big = plan
        .get("history")
        .and_then(Value::as_array)
        .is_some_and(|h| h.len() > LIST_PLAN_HISTORY_LIMIT);
    let has_accounting = plan
        .get("ledger")
        .and_then(|l| l.get("accounting"))
        .and_then(Value::as_array)
        .is_some_and(|a| !a.is_empty());
    let has_subgoals = plan
        .get("subgoals")
        .and_then(Value::as_array)
        .is_some_and(|s| !s.is_empty());
    let has_items = plan
        .get("items")
        .and_then(Value::as_array)
        .is_some_and(|items| !items.is_empty());
    goal_bulky || plan_history_big || has_accounting || has_subgoals || has_items
}

struct SlimPayload<'a> {
    payload: &'a Map<String, Value>,
    page_content: Option<&'a str>,
    omit_content: bool,
    omit_large_duplicates: bool,
}

impl Serialize for SlimPayload<'_> {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        use serde::ser::SerializeMap as _;
        let mut map = serializer.serialize_map(None)?;
        let mut wrote_content = false;
        for (key, value) in self.payload {
            if key == "content" {
                if self.omit_content {
                    continue;
                }
                if let Some(content) = self.page_content {
                    map.serialize_entry("content", content)?;
                    wrote_content = true;
                    continue;
                }
                if self.omit_large_duplicates
                    && value
                        .as_str()
                        .is_some_and(|text| text.len() > LIST_INLINE_CONTENT_LIMIT)
                {
                    continue;
                }
                map.serialize_entry(key, value)?;
                wrote_content = true;
            } else if key == "diff"
                && self.omit_large_duplicates
                && value
                    .as_str()
                    .is_some_and(|text| text.len() > LIST_INLINE_CONTENT_LIMIT)
            {
                continue;
            } else {
                map.serialize_entry(key, value)?;
            }
        }
        if !self.omit_content
            && !wrote_content
            && let Some(content) = self.page_content
        {
            map.serialize_entry("content", content)?;
        }
        map.end()
    }
}

#[derive(Serialize)]
struct ContentOmitted<'a> {
    reason: &'static str,
    bytes: u64,
    sha256: String,
    version: Option<&'a Value>,
    updated_at: i64,
}

/// Directly serializes an `Artifact` into JSON wire format by borrowing its fields, payload
/// values, and cached report HTML without allocating an intermediate `serde_json::Value` DOM.
struct WireArtifactRow<'a> {
    artifact: &'a Artifact,
    persona: &'a str,
    goals: &'a GoalBook,
    now_ms: i64,
    representation: &'a str,
    full: bool,
    capable: render_spec::Access,
    page_content: Option<&'a str>,
    attention_bucket: Option<&'static str>,
    hydrated_plan: Option<&'a Value>,
}

impl Serialize for WireArtifactRow<'_> {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        if self.artifact.kind == spec::KIND {
            let mut row = self.artifact.public(self.persona, self.goals, self.now_ms);
            if self.capable.allows(self.artifact) {
                spec::marked(&mut row, self.artifact);
            }
            if let Some(bucket) = self.attention_bucket
                && let Some(fields) = row.as_object_mut()
            {
                fields.insert(
                    "attention_bucket".to_owned(),
                    Value::String(bucket.to_owned()),
                );
            }
            return row.serialize(serializer);
        }
        let is_html_form = self.artifact.kind == "html_form";
        let omit_page = self.artifact.page.as_ref().is_some_and(|page| {
            self.representation == "summary-v1"
                || (!self.full && page.bytes > LIST_INLINE_CONTENT_LIMIT as u64)
        });
        let inline_html_content = (is_html_form && self.artifact.page.is_none())
            .then(|| self.artifact.payload.get("content").and_then(Value::as_str))
            .flatten();
        let omit_inline_html = inline_html_content.is_some_and(|html| {
            self.representation == "summary-v1"
                || (!self.full && html.len() > LIST_INLINE_CONTENT_LIMIT)
        });
        let omit_html_content = omit_page || omit_inline_html;
        use serde::ser::SerializeMap as _;
        let mut map = serializer.serialize_map(None)?;
        map.serialize_entry("artifact_id", &self.artifact.artifact_id)?;
        map.serialize_entry("agent_id", &self.artifact.agent_id)?;
        map.serialize_entry("session", &self.artifact.session)?;
        map.serialize_entry("type", &self.artifact.kind)?;
        map.serialize_entry("title", &self.artifact.title)?;
        map.serialize_entry("summary", &self.artifact.summary)?;
        map.serialize_entry("status", &self.artifact.status)?;
        map.serialize_entry("reference_id", &self.artifact.reference_id)?;
        map.serialize_entry("payload_version", &1_u8)?;
        map.serialize_entry("source_message_id", "")?;
        map.serialize_entry("source_trace_id", &self.artifact.source_trace_id)?;
        map.serialize_entry("created_at", &self.artifact.created_at)?;
        map.serialize_entry("updated_at", &self.artifact.updated_at)?;
        map.serialize_entry("completed_at", &self.artifact.completed_at)?;
        map.serialize_entry("deleted_at", &self.artifact.deleted_at)?;
        map.serialize_entry("archived_at", &self.artifact.archived_at)?;
        map.serialize_entry("pinned_at", &self.artifact.pinned_at)?;
        map.serialize_entry("agent_name", self.persona)?;
        map.serialize_entry("pinned", &self.artifact.pinned_at.is_some())?;
        if self.representation.is_empty() {
            if !self.full {
                map.serialize_entry(
                    "payload",
                    &SlimPayload {
                        payload: &self.artifact.payload,
                        page_content: (!omit_page).then_some(self.page_content).flatten(),
                        omit_content: omit_html_content,
                        omit_large_duplicates: true,
                    },
                )?;
            } else if let Some(content) = self.page_content {
                map.serialize_entry(
                    "payload",
                    &PayloadWithContent {
                        payload: &self.artifact.payload,
                        content,
                    },
                )?;
            } else {
                map.serialize_entry("payload", &self.artifact.payload)?;
            }
        }
        let mut version_for_omitted: Option<&Value> = None;
        if !self.artifact.payload.is_empty() {
            for &key in &PUBLIC_FIELDS {
                if let Some(value) = self
                    .artifact
                    .payload
                    .get(key)
                    .filter(|value| shown_as_it_is(key, value))
                {
                    if key == "version" {
                        version_for_omitted = Some(value);
                    }
                    if key == "content" {
                        if self.artifact.page.is_some() || omit_inline_html {
                            continue;
                        }
                        if !self.full
                            && !is_html_form
                            && let Some(text) = value.as_str()
                            && text.len() > LIST_MAX_INLINE_TEXT_BYTES
                        {
                            let clipped = truncate_list_text(text, LIST_MAX_INLINE_TEXT_BYTES);
                            map.serialize_entry(key, &clipped)?;
                            continue;
                        }
                    }
                    if key == "diff"
                        && !self.full
                        && let Some(text) = value.as_str()
                        && text.len() > LIST_MAX_INLINE_TEXT_BYTES
                    {
                        let clipped = truncate_list_text(text, LIST_MAX_INLINE_TEXT_BYTES);
                        map.serialize_entry(key, &clipped)?;
                        continue;
                    }
                    map.serialize_entry(key, value)?;
                }
            }
        }
        match self.artifact.kind.as_str() {
            "decision" | "question" => {
                let decision = self
                    .artifact
                    .decision
                    .as_ref()
                    .map(|decision| decision.public(self.artifact));
                map.serialize_entry("decision", &decision)?;
            }
            "plan" if !self.artifact.reference_id.is_empty() => {
                let mut plan = self
                    .hydrated_plan
                    .cloned()
                    .or_else(|| self.goals.get(&self.artifact.reference_id, self.now_ms));
                let dehydrated = self.hydrated_plan.is_none()
                    && self
                        .goals
                        .plan(&self.artifact.reference_id)
                        .is_some_and(|p| p.dehydrated);
                if let Some(ref mut plan_val) = plan
                    && (self.representation == "summary-v1"
                        || (!self.full && (dehydrated || plan_is_bulky(plan_val))))
                {
                    omit_plan_history(plan_val);
                    slim_plan_extras(plan_val);
                }
                map.serialize_entry("plan", &plan)?;
            }
            _ => {}
        }
        if let Some(bucket) = self.attention_bucket {
            map.serialize_entry("attention_bucket", bucket)?;
        }
        if let Some(page) = &self.artifact.page {
            if omit_page {
                map.serialize_entry(
                    "content_omitted",
                    &ContentOmitted {
                        reason: "summary",
                        bytes: page.bytes,
                        sha256: format!("c1:{}", page.sha256),
                        version: version_for_omitted,
                        updated_at: self.artifact.updated_at,
                    },
                )?;
            } else {
                map.serialize_entry("content", self.page_content.unwrap_or(""))?;
            }
        } else if omit_inline_html && let Some(html) = inline_html_content {
            map.serialize_entry(
                "content_omitted",
                &ContentOmitted {
                    reason: "summary",
                    bytes: html.len() as u64,
                    sha256: format!("c1:{}", sha256_hex(html.as_bytes())),
                    version: version_for_omitted,
                    updated_at: self.artifact.updated_at,
                },
            )?;
        }
        map.end()
    }
}

struct PreparedArtifact {
    member: Arc<Member>,
    view: Arc<View>,
    artifact_id: String,
    page_content: Option<Arc<String>>,
    attention_bucket: Option<&'static str>,
    hydrated_plan: Option<Value>,
}

impl PreparedArtifact {
    fn artifact(&self) -> Option<&Artifact> {
        self.view.books.artifacts.any(&self.artifact_id)
    }
}

struct WireArtifactSlice<'a> {
    items: &'a [PreparedArtifact],
    now_ms: i64,
    representation: &'a str,
    full: bool,
    capable: render_spec::Access,
}

impl Serialize for WireArtifactSlice<'_> {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        use serde::ser::SerializeSeq as _;
        let mut seq = serializer.serialize_seq(Some(self.items.len()))?;
        for item in self.items {
            if let Some(artifact) = item.artifact() {
                seq.serialize_element(&WireArtifactRow {
                    artifact,
                    persona: &item.member.record.persona,
                    goals: &item.view.books.goals,
                    now_ms: self.now_ms,
                    representation: self.representation,
                    full: self.full,
                    capable: self.capable,
                    page_content: item.page_content.as_deref().map(String::as_str),
                    attention_bucket: item.attention_bucket,
                    hydrated_plan: item.hydrated_plan.as_ref(),
                })?;
            }
        }
        seq.end()
    }
}

#[derive(Serialize)]
struct WireArtifactsEnvelope<'a> {
    artifacts: WireArtifactSlice<'a>,
}

#[derive(Serialize)]
struct WireInboxEnvelope<'a> {
    artifacts: WireArtifactSlice<'a>,
    next_cursor: Option<&'a str>,
    snapshot_revision: &'a str,
    total: usize,
    index_version: u64,
}

fn estimate_selected_json_bytes(items: &[PreparedArtifact], representation: &str) -> usize {
    let dup = if representation.is_empty() { 2 } else { 1 };
    let mut bytes = items.len().saturating_mul(1024).max(4096);
    for item in items {
        if let Some(artifact) = item.artifact() {
            bytes = bytes
                .saturating_add(artifact.title.len())
                .saturating_add(artifact.summary.len());
            if let Some(content) = artifact.payload.get("content").and_then(Value::as_str) {
                bytes = bytes.saturating_add(content.len().saturating_mul(dup));
            }
            if let Some(diff) = artifact.payload.get("diff").and_then(Value::as_str) {
                bytes = bytes.saturating_add(diff.len().saturating_mul(dup));
            }
        }
        if let Some(page) = &item.page_content {
            bytes = bytes.saturating_add(page.len().saturating_mul(dup));
        }
    }
    bytes.min(12 << 20)
}

#[derive(Debug, Clone, Copy)]
struct LibraryTtl {
    /// How long the serialized body may be served verbatim without refreshing ticking plan clocks.
    body_ms: i64,
    /// How long the clock-insensitive ETag stays valid before any decision deadline can fire.
    etag_ms: i64,
}

fn library_ttl_for_selected(items: &[PreparedArtifact], now_ms: i64) -> LibraryTtl {
    let mut etag_ms = LIBRARY_TTL_QUIET_MS;
    let mut has_active_plan = false;
    for item in items {
        let Some(artifact) = item.artifact() else {
            continue;
        };
        if let Some(exp) = artifact.decision.as_ref().and_then(|d| d.expires_at)
            && exp > now_ms
        {
            etag_ms = etag_ms.min(exp.saturating_sub(now_ms));
        }
        if artifact.kind == "plan"
            && !artifact.reference_id.is_empty()
            && item
                .view
                .books
                .goals
                .plan(&artifact.reference_id)
                .is_some_and(|plan| matches!(plan.status.as_str(), "in_progress" | "active"))
        {
            has_active_plan = true;
        }
    }
    let body_ms = if has_active_plan {
        etag_ms.min(LIBRARY_TTL_ACTIVE_MS)
    } else {
        etag_ms
    };
    LibraryTtl { body_ms, etag_ms }
}

/// Lazily hydrates full plan JSON for selected `"plan"` artifacts when the caller explicitly
/// asks for unslimmed output (`full=1` or `representation=flat-v1`). Normal list views
/// (`summary-v1` and default `!full`) never wake dormant agents.
async fn hydrate_plans_for_selected(
    items: &mut [PreparedArtifact],
    now_ms: i64,
    representation: &str,
    full: bool,
) {
    if !full && representation != "flat-v1" {
        return;
    }
    for item in items.iter_mut() {
        let Some(ref_id) = item
            .artifact()
            .filter(|artifact| artifact.kind == "plan" && !artifact.reference_id.is_empty())
            .map(|artifact| artifact.reference_id.clone())
        else {
            continue;
        };
        if !item.view.books.goals.plan_needs_hydration(&ref_id) {
            continue;
        }
        if let Ok(Some(plan)) = item.member.agent.goal_get(ref_id, now_ms).await {
            item.hydrated_plan = Some(plan);
        }
    }
}

/// Lazily hydrates `row["plan"]` on a single-artifact or session-scoped full `"plan"` row when
/// its owning agent is parked with a dehydrated `GoalBook`.
async fn hydrate_plan_row(app: &App, row: &mut Value) {
    if row["type"] != "plan" {
        return;
    }
    let ref_id = row["reference_id"].as_str().unwrap_or("");
    let agent_id = row["agent_id"].as_str().unwrap_or("");
    if ref_id.is_empty() || agent_id.is_empty() {
        return;
    }
    let member = app.fleet.directory().anyone(agent_id).cloned();
    let Some(member) = member else {
        return;
    };
    if !member.agent.view().books.goals.plan_needs_hydration(ref_id) {
        return;
    }
    if let Ok(Some(plan)) = member
        .agent
        .goal_get(ref_id.to_owned(), app.clock.now_ms())
        .await
    {
        row["plan"] = plan;
    }
}

async fn load_pages_for_selected(
    app: &App,
    mut items: Vec<PreparedArtifact>,
    representation: &str,
    full: bool,
) -> Vec<PreparedArtifact> {
    if representation == "summary-v1" {
        return items;
    }
    let blobs_ptr = blobs_id(&app.blobs);
    let mut missing: Vec<(usize, Page)> = Vec::new();
    for (idx, item) in items.iter_mut().enumerate() {
        let Some(page) = item.artifact().and_then(|artifact| artifact.page.as_ref()) else {
            continue;
        };
        if !full && page.bytes > LIST_INLINE_CONTENT_LIMIT as u64 {
            continue;
        }
        if let Some(content) = cached_page(blobs_ptr, page) {
            item.page_content = Some(content);
        } else {
            missing.push((idx, page.clone()));
        }
    }
    if !missing.is_empty() {
        let mut unique_index: HashMap<(String, u64), usize> = HashMap::new();
        let mut to_read: Vec<Page> = Vec::new();
        let mut row_slot: Vec<(usize, usize)> = Vec::with_capacity(missing.len());
        for (idx, page) in missing {
            let key = (page.sha256.clone(), page.bytes);
            let slot = *unique_index.entry(key).or_insert_with(|| {
                let slot = to_read.len();
                to_read.push(page);
                slot
            });
            row_slot.push((idx, slot));
        }
        let blobs = app.blobs.clone();
        let read_pages = to_read.clone();
        let fetched = crate::packed::run_heavy(move || {
            read_pages
                .into_iter()
                .map(|page| {
                    kept_page(blobs.as_ref(), &page).map(|mut text| {
                        if text.capacity() > text.len() + text.len() / 8 {
                            text.shrink_to_fit();
                        }
                        Arc::new(text)
                    })
                })
                .collect::<Vec<_>>()
        })
        .await
        .unwrap_or_default();
        for (page, content) in to_read.iter().zip(fetched.iter()) {
            if let Some(shared) = content {
                store_page(blobs_ptr, page, Arc::clone(shared));
            }
        }
        let empty = Arc::new(String::new());
        for (idx, slot) in row_slot {
            match fetched.get(slot).and_then(Option::as_ref) {
                Some(shared) => {
                    items[idx].page_content = Some(Arc::clone(shared));
                }
                None => {
                    eprintln!("clarp-host: the page of a report is not where it is kept");
                    items[idx].page_content = Some(Arc::clone(&empty));
                }
            }
        }
    }
    items
}

fn select_artifacts(fleet: &Fleet, listing: &Listing) -> Vec<PreparedArtifact> {
    let needle_owned: String = listing.search.to_lowercase().chars().take(200).collect();
    let needle = needle_owned.as_str();
    let mut found: Vec<(&Arc<Member>, &Arc<View>, &Artifact)> = fleet
        .0
        .iter()
        .flat_map(|(member, view)| {
            view.books
                .artifacts
                .artifacts()
                .filter(move |artifact| {
                    artifact_is_listed(artifact)
                        && (listing.session.is_empty() || artifact.session == listing.session)
                        && (listing.agent_id.is_empty() || artifact.agent_id == listing.agent_id)
                        && (listing.kind.is_empty() || artifact.kind == listing.kind)
                        && (needle.is_empty()
                            || artifact.title.to_lowercase().contains(needle)
                            || artifact.summary.to_lowercase().contains(needle))
                        && listing
                            .created_from
                            .is_none_or(|from| artifact.created_at >= from)
                        && listing.created_to.is_none_or(|to| artifact.created_at < to)
                })
                .map(move |artifact| (member, view, artifact))
        })
        .collect();
    let time = |artifact: &Artifact| {
        if listing.by_creation {
            artifact.created_at
        } else {
            artifact.updated_at
        }
    };
    found.sort_by(|(_, _, left), (_, _, right)| {
        time(right)
            .cmp(&time(left))
            .then_with(|| right.artifact_id.cmp(&left.artifact_id))
    });
    let limit = usize::try_from(listing.limit.clamp(1, 500)).unwrap_or(1);
    let offset = usize::try_from(listing.offset.max(0)).unwrap_or(0);
    found
        .into_iter()
        .skip(offset)
        .take(limit)
        .map(|(member, view, artifact)| PreparedArtifact {
            member: Arc::clone(member),
            view: Arc::clone(view),
            artifact_id: artifact.artifact_id.clone(),
            page_content: None,
            attention_bucket: None,
            hydrated_plan: None,
        })
        .collect()
}

fn select_pinned(fleet: &Fleet, limit: i64) -> Vec<PreparedArtifact> {
    let mut found: Vec<(&Arc<Member>, &Arc<View>, &Artifact, i64)> = fleet
        .0
        .iter()
        .flat_map(|(member, view)| {
            view.books
                .artifacts
                .artifacts()
                .filter_map(move |artifact| {
                    let pinned_at = artifact
                        .pinned_at
                        .filter(|_| artifact_is_listed(artifact))?;
                    Some((member, view, artifact, pinned_at))
                })
        })
        .collect();
    found.sort_by(|(_, _, left, left_pin), (_, _, right, right_pin)| {
        right_pin
            .cmp(left_pin)
            .then_with(|| right.artifact_id.cmp(&left.artifact_id))
    });
    found
        .into_iter()
        .take(usize::try_from(limit.clamp(1, 500)).unwrap_or(1))
        .map(|(member, view, artifact, _)| PreparedArtifact {
            member: Arc::clone(member),
            view: Arc::clone(view),
            artifact_id: artifact.artifact_id.clone(),
            page_content: None,
            attention_bucket: None,
            hydrated_plan: None,
        })
        .collect()
}

struct Sha256Writer(Sha256);

impl std::io::Write for Sha256Writer {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.0.update(buf);
        Ok(buf.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

struct InboxRevisionRow<'a> {
    artifact: &'a Artifact,
    persona: &'a str,
    bucket: &'static str,
}

impl Serialize for InboxRevisionRow<'_> {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        use serde::ser::SerializeSeq as _;
        let mut seq = serializer.serialize_seq(Some(15))?;
        seq.serialize_element(&self.artifact.artifact_id)?;
        seq.serialize_element(&self.artifact.agent_id)?;
        seq.serialize_element(&self.artifact.session)?;
        seq.serialize_element(&self.artifact.kind)?;
        seq.serialize_element(&self.artifact.title)?;
        seq.serialize_element(&self.artifact.summary)?;
        seq.serialize_element(&self.artifact.status)?;
        seq.serialize_element(&self.artifact.reference_id)?;
        seq.serialize_element(&self.artifact.created_at)?;
        seq.serialize_element(&self.artifact.updated_at)?;
        seq.serialize_element(&self.artifact.completed_at)?;
        seq.serialize_element(&self.artifact.archived_at)?;
        seq.serialize_element(&self.artifact.pinned_at)?;
        seq.serialize_element(self.persona)?;
        seq.serialize_element(self.bucket)?;
        seq.end()
    }
}

/// Computes the `/attention/inbox` `snapshot_revision` by streaming canonical JSON directly into
/// SHA-256 without allocating a `Vec<Value>` or intermediate JSON `String`.
fn inbox_snapshot_revision(shown: &[(&str, &Artifact, &'static str)]) -> String {
    use std::fmt::Write as _;
    use std::io::Write as _;
    let mut writer = Sha256Writer(Sha256::new());
    let _ = writer.write_all(b"[");
    for (idx, &(persona, artifact, bucket)) in shown.iter().enumerate() {
        if idx > 0 {
            let _ = writer.write_all(b",");
        }
        let _ = serde_json::to_writer(
            &mut writer,
            &InboxRevisionRow {
                artifact,
                persona,
                bucket,
            },
        );
    }
    let _ = writer.write_all(b"]");
    let finalized = writer.0.finalize();
    let mut out = String::with_capacity(finalized.len() * 2);
    for byte in finalized {
        let _ = write!(out, "{byte:02x}");
    }
    out
}

const CURSOR_SIGNS: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_";

fn encode_inbox_cursor(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len().div_ceil(3) * 4);
    for chunk in bytes.chunks(3) {
        let at = |place: usize| u32::from(chunk.get(place).copied().unwrap_or(0));
        let held = (at(0) << 16) | (at(1) << 8) | at(2);
        for (place, shift) in [18u32, 12, 6, 0].into_iter().enumerate() {
            if place <= chunk.len() {
                out.push(char::from(CURSOR_SIGNS[((held >> shift) & 63) as usize]));
            } else {
                out.push('=');
            }
        }
    }
    out
}

fn decode_inbox_cursor(text: &str) -> Option<Vec<u8>> {
    if !text.len().is_multiple_of(4) {
        return None;
    }
    let mut out = Vec::with_capacity(text.len() / 4 * 3);
    let (mut held, mut bits) = (0u32, 0u32);
    for byte in text.trim_end_matches('=').bytes() {
        let six = CURSOR_SIGNS.iter().position(|sign| *sign == byte)?;
        held = (held << 6) | u32::try_from(six).ok()?;
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            out.push(u8::try_from((held >> bits) & 0xff).ok()?);
            held &= (1 << bits) - 1;
        }
    }
    Some(out)
}

enum InboxCursorError {
    Invalid,
    Stale,
}

fn parse_inbox_cursor(cursor: &str, name: &str) -> Result<usize, InboxCursorError> {
    let said =
        decode_inbox_cursor(cursor).and_then(|bytes| serde_json::from_slice::<Value>(&bytes).ok());
    let Some(Value::Object(said)) = said else {
        return Err(InboxCursorError::Invalid);
    };
    let offset = said
        .get("offset")
        .filter(|_| said.len() == 2 && said.contains_key("revision"))
        .and_then(Value::as_u64);
    let Some(offset) = offset else {
        return Err(InboxCursorError::Invalid);
    };
    if said.get("revision").and_then(Value::as_str) != Some(name) {
        return Err(InboxCursorError::Stale);
    }
    Ok(usize::try_from(offset).unwrap_or(usize::MAX))
}

struct SelectedInboxPage {
    items: Vec<PreparedArtifact>,
    next_cursor: Option<String>,
    snapshot_revision: String,
    total: usize,
}

fn select_inbox_page(
    fleet: &Fleet,
    limit: i64,
    cursor: &str,
    now_ms: i64,
) -> Result<SelectedInboxPage, InboxCursorError> {
    let limit = usize::try_from(limit.clamp(1, 200)).unwrap_or(1);
    if cursor.chars().count() > 2048 {
        return Err(InboxCursorError::Invalid);
    }
    let mut shown: Vec<(&Arc<Member>, &Arc<View>, &Artifact, &'static str)> = fleet
        .0
        .iter()
        .flat_map(|(member, view)| {
            view.books
                .artifacts
                .artifacts()
                .filter_map(move |artifact| {
                    Some((member, view, artifact, updates::bucket(artifact, now_ms)?))
                })
        })
        .collect();
    let rank = |bucket: &str| match bucket {
        "blocking" => 0_u8,
        "review" => 1_u8,
        _ => 2_u8,
    };
    shown.sort_by(|(_, _, left, left_b), (_, _, right, right_b)| {
        (rank(left_b), left.created_at)
            .cmp(&(rank(right_b), right.created_at))
            .then_with(|| left.artifact_id.cmp(&right.artifact_id))
    });
    let snapshot_revision = {
        let rev_rows: Vec<(&str, &Artifact, &'static str)> = shown
            .iter()
            .map(|(member, _, artifact, bucket)| {
                (member.record.persona.as_str(), *artifact, *bucket)
            })
            .collect();
        inbox_snapshot_revision(&rev_rows)
    };
    let offset = match cursor {
        "" => 0,
        cursor => parse_inbox_cursor(cursor, &snapshot_revision)?,
    };
    let total = shown.len();
    let items: Vec<PreparedArtifact> = shown
        .into_iter()
        .skip(offset)
        .take(limit)
        .map(|(member, view, artifact, bucket)| PreparedArtifact {
            member: Arc::clone(member),
            view: Arc::clone(view),
            artifact_id: artifact.artifact_id.clone(),
            page_content: None,
            attention_bucket: Some(bucket),
            hydrated_plan: None,
        })
        .collect();
    let end = offset.saturating_add(items.len());
    let next_cursor = (end < total).then(|| {
        encode_inbox_cursor(
            format!("{{\"revision\": \"{snapshot_revision}\", \"offset\": {end}}}").as_bytes(),
        )
    });
    Ok(SelectedInboxPage {
        items,
        next_cursor,
        snapshot_revision,
        total,
    })
}

#[derive(Clone, PartialEq, Eq)]
pub(crate) struct ArtifactsCacheKey {
    limited: bool,
    capable: render_spec::Access,
    representation: String,
    full: bool,
    session: String,
    agent_id: String,
    kind: String,
    search: String,
    created_from: Option<i64>,
    created_to: Option<i64>,
    limit: i64,
    offset: i64,
    by_creation: bool,
}

#[derive(Clone)]
pub(crate) enum BookWatch {
    All(Vec<Weak<Books>>),
    Scoped(Vec<(usize, bool, Weak<Books>)>),
}

impl BookWatch {
    pub(crate) fn matches(&self, directory: &Directory) -> bool {
        match self {
            Self::All(kept) => books_match(kept, directory),
            Self::Scoped(kept) => kept.iter().all(|(idx, is_janitor, weak)| {
                let member = if *is_janitor {
                    directory.janitors.get(*idx)
                } else {
                    directory.members.get(*idx)
                };
                member.is_some_and(|member| weak_arc_eq(weak, &member.agent.view().books))
            }),
        }
    }
}

/// Metadata passed from non-owner `list_artifacts` through `bound_privacy::guard` so
/// post-privacy responses can be cached per `tagged::Caller` without re-walking `Books`.
#[derive(Clone)]
pub(crate) struct ArtifactsCacheHint {
    pub(crate) books: BookWatch,
    pub(crate) ttl_ms: i64,
    pub(crate) etag_ttl_ms: i64,
    pub(crate) directory: Arc<Directory>,
    pub(crate) cached_at_ms: i64,
}

struct CachedArtifactsEntry {
    key: ArtifactsCacheKey,
    directory: Weak<Directory>,
    books: BookWatch,
    etag: String,
    exact_digest: crate::tagged::ExactDigest,
    body: axum::body::Bytes,
    cached_at_ms: i64,
    ttl_ms: i64,
    etag_ttl_ms: i64,
}

struct ScopedArtifactsEntry {
    caller: crate::tagged::Caller,
    key: ArtifactsCacheKey,
    directory: Weak<Directory>,
    books: BookWatch,
    etag: String,
    exact_digest: crate::tagged::ExactDigest,
    body: axum::body::Bytes,
    cached_at_ms: i64,
    ttl_ms: i64,
    etag_ttl_ms: i64,
}

#[derive(PartialEq, Eq)]
struct InboxCacheKey {
    limited: bool,
    capable: render_spec::Access,
    representation: String,
    limit: i64,
    cursor: String,
}

struct CachedInboxEntry {
    key: InboxCacheKey,
    directory: Weak<Directory>,
    books: Vec<Weak<Books>>,
    etag: String,
    exact_digest: crate::tagged::ExactDigest,
    body: axum::body::Bytes,
    cached_at_ms: i64,
    ttl_ms: i64,
    etag_ttl_ms: i64,
}

#[derive(PartialEq, Eq)]
struct PinnedCacheKey {
    capable: render_spec::Access,
    representation: String,
}

struct CachedPinnedEntry {
    key: PinnedCacheKey,
    directory: Weak<Directory>,
    books: Vec<Weak<Books>>,
    exact_digest: crate::tagged::ExactDigest,
    body: axum::body::Bytes,
    cached_at_ms: i64,
    ttl_ms: i64,
}

fn weak_arc_eq<T>(kept: &Weak<T>, live: &Arc<T>) -> bool {
    std::ptr::eq(kept.as_ptr(), Arc::as_ptr(live))
}

fn books_match(kept: &[Weak<Books>], directory: &Directory) -> bool {
    if kept.len() != directory.members.len() + directory.janitors.len() {
        return false;
    }
    kept.iter()
        .zip(directory.members.iter().chain(&directory.janitors))
        .all(|(weak, member)| weak_arc_eq(weak, &member.agent.view().books))
}

/// Per-Host cache of pre-serialized `/artifacts`, `/pinned-artifacts`, and `/attention/inbox`
/// responses, keyed by ABA-safe `Weak<Directory>`, per-agent CoW `Weak<Books>` handles, and
/// exact caller privacy scope (`tagged::Caller`) for non-owner readers.
#[derive(Default)]
pub struct LibraryCache {
    artifacts: Mutex<Vec<CachedArtifactsEntry>>,
    scoped_artifacts: Mutex<Vec<ScopedArtifactsEntry>>,
    inbox: Mutex<Vec<CachedInboxEntry>>,
    pinned: Mutex<Vec<CachedPinnedEntry>>,
    artifacts_fill: tokio::sync::Mutex<()>,
    pub(crate) scoped_artifacts_fill: tokio::sync::Mutex<()>,
}

fn evict_bounded_vec<T>(
    entries: &mut Vec<T>,
    max_entries: usize,
    max_total_bytes: usize,
    incoming_bytes: usize,
    body_len: impl Fn(&T) -> usize,
) {
    let mut total_bytes: usize = entries.iter().map(&body_len).sum();
    while entries.len() >= max_entries
        || total_bytes.saturating_add(incoming_bytes) > max_total_bytes
    {
        if entries.is_empty() {
            break;
        }
        let evicted = entries.remove(0);
        total_bytes = total_bytes.saturating_sub(body_len(&evicted));
    }
}

fn evict_library_vec<T>(
    entries: &mut Vec<T>,
    incoming_bytes: usize,
    body_len: impl Fn(&T) -> usize,
) {
    evict_bounded_vec(
        entries,
        LIBRARY_CACHE_MAX,
        LIBRARY_CACHE_TOTAL_MAX_BYTES,
        incoming_bytes,
        body_len,
    );
}

pub(crate) fn cached_library_response(
    etag: Option<&str>,
    exact_digest: crate::tagged::ExactDigest,
    body: axum::body::Bytes,
) -> Response {
    let mut builder = Response::builder()
        .status(StatusCode::OK)
        .header(header::CONTENT_TYPE, "application/json");
    if etag.is_some() {
        builder = builder.header(header::CACHE_CONTROL, crate::tagged::KEEP);
    }
    let mut response = builder
        .body(axum::body::Body::from(body))
        .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response());
    if let Some(tag) = etag
        && let Ok(value) = HeaderValue::from_str(&format!("W/\"{tag}\""))
    {
        response.headers_mut().insert(header::ETAG, value);
    }
    response.extensions_mut().insert(exact_digest);
    response
}

fn lookup_owner_artifacts(
    app: &App,
    key: &ArtifactsCacheKey,
    directory: &Arc<Directory>,
    headers: &HeaderMap,
    now_ms: i64,
) -> Option<Response> {
    enum Hit {
        NotModified(String),
        Body(String, crate::tagged::ExactDigest, axum::body::Bytes),
    }
    let hit = {
        let entries = app
            .library_cache
            .artifacts
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        entries.iter().find_map(|entry| {
            if entry.key != *key
                || !weak_arc_eq(&entry.directory, directory)
                || !entry.books.matches(directory)
                || now_ms < entry.cached_at_ms
                || now_ms - entry.cached_at_ms >= entry.etag_ttl_ms
            {
                return None;
            }
            if crate::edge::if_none_match_hits(headers, &entry.etag) {
                return Some(Hit::NotModified(entry.etag.clone()));
            }
            if now_ms - entry.cached_at_ms < entry.ttl_ms {
                return Some(Hit::Body(
                    entry.etag.clone(),
                    entry.exact_digest,
                    entry.body.clone(),
                ));
            }
            None
        })
    };
    match hit? {
        Hit::NotModified(etag) => Some(crate::tagged::not_modified(&etag)),
        Hit::Body(etag, exact_digest, body) => {
            Some(cached_library_response(Some(&etag), exact_digest, body))
        }
    }
}

pub(crate) fn parse_artifacts_cache_key(
    query_str: &str,
    app: &App,
    headers: &HeaderMap,
    limited: bool,
) -> Option<ArtifactsCacheKey> {
    let query: std::collections::HashMap<String, String> =
        url::form_urlencoded::parse(query_str.as_bytes())
            .into_owned()
            .collect();
    let repr = representation(&query).ok()?.to_owned();
    let full = query.get("full").is_some_and(|v| {
        let trimmed = v.trim();
        trimmed == "1" || trimmed.eq_ignore_ascii_case("true")
    });
    let text = |key: &str| query.get(key).map_or("", |value| value.trim()).to_string();
    let number = |key: &str, otherwise: Option<i64>| match query.get(key).map(String::as_str) {
        None | Some("") => Some(otherwise),
        Some(given) => given.trim().parse::<i64>().ok().map(Some),
    };
    let created_from = number("created_from", None)?;
    let created_to = number("created_to", None)?;
    let limit = number("limit", Some(100))?.unwrap_or(100);
    let offset = number("offset", Some(0))?.unwrap_or(0);
    Some(ArtifactsCacheKey {
        limited,
        capable: render_spec::capable(app, headers),
        representation: repr,
        full,
        session: text("session"),
        agent_id: text("agent_id"),
        kind: text("type"),
        search: text("search"),
        created_from,
        created_to,
        limit,
        offset,
        by_creation: text("order") == "created",
    })
}

pub(crate) fn lookup_scoped_artifacts(
    app: &App,
    caller: &crate::tagged::Caller,
    key: &ArtifactsCacheKey,
    directory: &Arc<Directory>,
    headers: &HeaderMap,
    now_ms: i64,
) -> Option<Response> {
    enum Hit {
        NotModified(String),
        Body(String, crate::tagged::ExactDigest, axum::body::Bytes),
    }
    let hit = {
        let entries = app
            .library_cache
            .scoped_artifacts
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        entries.iter().find_map(|entry| {
            if entry.caller != *caller
                || entry.key != *key
                || !weak_arc_eq(&entry.directory, directory)
                || !entry.books.matches(directory)
                || now_ms < entry.cached_at_ms
                || now_ms - entry.cached_at_ms >= entry.etag_ttl_ms
            {
                return None;
            }
            if crate::edge::if_none_match_hits(headers, &entry.etag) {
                return Some(Hit::NotModified(entry.etag.clone()));
            }
            if now_ms - entry.cached_at_ms < entry.ttl_ms {
                return Some(Hit::Body(
                    entry.etag.clone(),
                    entry.exact_digest,
                    entry.body.clone(),
                ));
            }
            None
        })
    };
    match hit? {
        Hit::NotModified(etag) => Some(crate::tagged::not_modified(&etag)),
        Hit::Body(etag, exact_digest, body) => {
            Some(cached_library_response(Some(&etag), exact_digest, body))
        }
    }
}

pub(crate) fn store_scoped_artifacts(
    app: &App,
    caller: crate::tagged::Caller,
    key: ArtifactsCacheKey,
    hint: ArtifactsCacheHint,
    etag: String,
    exact_digest: crate::tagged::ExactDigest,
    body: axum::body::Bytes,
) {
    if hint.etag_ttl_ms <= 0
        || body.len() > SCOPED_LIBRARY_CACHE_TOTAL_MAX_BYTES
        || !Arc::ptr_eq(&app.fleet.directory(), &hint.directory)
        || !hint.books.matches(&hint.directory)
    {
        return;
    }
    let mut entries = app
        .library_cache
        .scoped_artifacts
        .lock()
        .unwrap_or_else(PoisonError::into_inner);
    entries.retain(|entry| !(entry.caller == caller && entry.key == key));
    evict_bounded_vec(
        &mut entries,
        SCOPED_LIBRARY_CACHE_MAX,
        SCOPED_LIBRARY_CACHE_TOTAL_MAX_BYTES,
        body.len(),
        |entry| entry.body.len(),
    );
    entries.push(ScopedArtifactsEntry {
        caller,
        key,
        directory: Arc::downgrade(&hint.directory),
        books: hint.books,
        etag,
        exact_digest,
        body,
        cached_at_ms: hint.cached_at_ms,
        ttl_ms: hint.ttl_ms,
        etag_ttl_ms: hint.etag_ttl_ms,
    });
}

type Params = Query<std::collections::HashMap<String, String>>;

async fn list_artifacts(
    State(app): State<App>,
    Extension(principal): Extension<Principal>,
    Query(query): Params,
    headers: HeaderMap,
) -> Result<Response, ApiError> {
    let representation = representation(&query)?;
    let full = query.get("full").is_some_and(|v| {
        let trimmed = v.trim();
        trimmed == "1" || trimmed.eq_ignore_ascii_case("true")
    });
    let text = |key: &str| query.get(key).map_or("", |value| value.trim()).to_string();
    let number = |key: &str, otherwise: Option<i64>| match query.get(key).map(String::as_str) {
        None | Some("") => Ok(otherwise),
        Some(given) => given
            .trim()
            .parse::<i64>()
            .map(Some)
            .map_err(|_| refused(StatusCode::BAD_REQUEST, "invalid limit")),
    };
    let listing = Listing {
        session: text("session"),
        agent_id: text("agent_id"),
        kind: text("type"),
        search: text("search"),
        created_from: number("created_from", None)?,
        created_to: number("created_to", None)?,
        limit: number("limit", Some(100))?.unwrap_or(100),
        offset: number("offset", Some(0))?.unwrap_or(0),
        by_creation: text("order") == "created",
    };
    let capable = render_spec::capable(&app, &headers);
    let limited = matches!(
        principal,
        Principal::Device {
            scope: Scope::Limited,
            ..
        }
    );
    let owner_reader = crate::edge::is_owner_reader(&principal, &headers);
    let now_ms = app.clock.now_ms();
    if owner_reader {
        let key = ArtifactsCacheKey {
            limited,
            capable,
            representation: representation.to_owned(),
            full,
            session: listing.session.clone(),
            agent_id: listing.agent_id.clone(),
            kind: listing.kind.clone(),
            search: listing.search.clone(),
            created_from: listing.created_from,
            created_to: listing.created_to,
            limit: listing.limit,
            offset: listing.offset,
            by_creation: listing.by_creation,
        };
        let directory = app.fleet.directory();
        if let Some(response) = lookup_owner_artifacts(&app, &key, &directory, &headers, now_ms) {
            return Ok(response);
        }
        // Singleflight coalescing on miss: concurrent client refreshes share one build + serialize.
        let _fill = app.library_cache.artifacts_fill.lock().await;
        let now_ms = app.clock.now_ms();
        let directory = app.fleet.directory();
        if let Some(response) = lookup_owner_artifacts(&app, &key, &directory, &headers, now_ms) {
            return Ok(response);
        }
        let (fleet, books) =
            Fleet::scoped_with_books(&directory, &listing.session, &listing.agent_id);
        let selected = select_artifacts(&fleet, &listing);
        drop(fleet);
        let mut selected = load_pages_for_selected(&app, selected, representation, full).await;
        hydrate_plans_for_selected(&mut selected, now_ms, representation, full).await;
        let ttl = library_ttl_for_selected(&selected, now_ms);
        let estimated = estimate_selected_json_bytes(&selected, representation);
        let representation_owned = representation.to_owned();
        let built = crate::packed::run_heavy(move || {
            let envelope = WireArtifactsEnvelope {
                artifacts: WireArtifactSlice {
                    items: &selected,
                    now_ms,
                    representation: &representation_owned,
                    full,
                    capable,
                },
            };
            let mut serialized = Vec::with_capacity(estimated);
            serde_json::to_writer(&mut serialized, &envelope).ok()?;
            drop(selected);
            if serialized.capacity() > serialized.len() + serialized.len() / 8 {
                serialized.shrink_to_fit();
            }
            let caller = crate::tagged::Caller {
                reader: crate::bound_privacy::Reader::Owner,
                limited,
            };
            let (etag, exact_digest) =
                crate::tagged::tag_and_exact_ignoring_clock(&caller, &serialized);
            Some((axum::body::Bytes::from(serialized), etag, exact_digest))
        })
        .await
        .flatten();
        if let Some((bytes, etag, exact_digest)) = built {
            if ttl.etag_ms > 0
                && bytes.len() <= LIBRARY_CACHE_MAX_BYTES
                && Arc::ptr_eq(&app.fleet.directory(), &directory)
                && books.matches(&directory)
            {
                let mut entries = app
                    .library_cache
                    .artifacts
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner);
                entries.retain(|entry| entry.key != key);
                evict_library_vec(&mut entries, bytes.len(), |entry| entry.body.len());
                entries.push(CachedArtifactsEntry {
                    key,
                    directory: Arc::downgrade(&directory),
                    books,
                    etag: etag.clone(),
                    exact_digest,
                    body: bytes.clone(),
                    cached_at_ms: now_ms,
                    ttl_ms: ttl.body_ms,
                    etag_ttl_ms: ttl.etag_ms,
                });
            }
            if crate::edge::if_none_match_hits(&headers, &etag) {
                return Ok(crate::tagged::not_modified(&etag));
            }
            return Ok(cached_library_response(Some(&etag), exact_digest, bytes));
        }
        return Err(refused(
            StatusCode::INTERNAL_SERVER_ERROR,
            "failed to serialize artifacts",
        ));
    }
    let directory = app.fleet.directory();
    let (fleet, books) = Fleet::scoped_with_books(&directory, &listing.session, &listing.agent_id);
    let selected = select_artifacts(&fleet, &listing);
    drop(fleet);
    let mut selected = load_pages_for_selected(&app, selected, representation, full).await;
    hydrate_plans_for_selected(&mut selected, now_ms, representation, full).await;
    let ttl = library_ttl_for_selected(&selected, now_ms);
    let estimated = estimate_selected_json_bytes(&selected, representation);
    let representation_owned = representation.to_owned();
    let bytes = crate::packed::run_heavy(move || {
        let envelope = WireArtifactsEnvelope {
            artifacts: WireArtifactSlice {
                items: &selected,
                now_ms,
                representation: &representation_owned,
                full,
                capable,
            },
        };
        let mut serialized = Vec::with_capacity(estimated);
        serde_json::to_writer(&mut serialized, &envelope).ok()?;
        drop(selected);
        if serialized.capacity() > serialized.len() + serialized.len() / 8 {
            serialized.shrink_to_fit();
        }
        Some(axum::body::Bytes::from(serialized))
    })
    .await
    .flatten()
    .ok_or_else(|| {
        refused(
            StatusCode::INTERNAL_SERVER_ERROR,
            "failed to serialize artifacts",
        )
    })?;
    let mut response = Response::builder()
        .status(StatusCode::OK)
        .header(header::CONTENT_TYPE, "application/json")
        .body(axum::body::Body::from(bytes))
        .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response());
    response.extensions_mut().insert(ArtifactsCacheHint {
        books,
        ttl_ms: ttl.body_ms,
        etag_ttl_ms: ttl.etag_ms,
        directory,
        cached_at_ms: now_ms,
    });
    Ok(response)
}

async fn pinned_artifacts(
    State(app): State<App>,
    Query(query): Params,
    headers: HeaderMap,
) -> Result<Response, ApiError> {
    let representation = representation(&query)?;
    let capable = render_spec::capable(&app, &headers);
    let now_ms = app.clock.now_ms();
    let directory = app.fleet.directory();
    let key = PinnedCacheKey {
        capable,
        representation: representation.to_owned(),
    };
    {
        let entries = app
            .library_cache
            .pinned
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if let Some(hit) = entries.iter().find(|entry| {
            entry.key == key
                && weak_arc_eq(&entry.directory, &directory)
                && books_match(&entry.books, &directory)
                && now_ms >= entry.cached_at_ms
                && now_ms - entry.cached_at_ms < entry.ttl_ms
        }) {
            return Ok(cached_library_response(
                None,
                hit.exact_digest,
                hit.body.clone(),
            ));
        }
    }
    let (fleet, miss_books) = Fleet::with_books(&directory);
    let selected = select_pinned(&fleet, 100);
    drop(fleet);
    let mut selected = load_pages_for_selected(&app, selected, representation, false).await;
    hydrate_plans_for_selected(&mut selected, now_ms, representation, false).await;
    let ttl_ms = library_ttl_for_selected(&selected, now_ms).body_ms;
    let estimated = estimate_selected_json_bytes(&selected, representation);
    let representation_owned = representation.to_owned();
    let built = crate::packed::run_heavy(move || {
        let envelope = WireArtifactsEnvelope {
            artifacts: WireArtifactSlice {
                items: &selected,
                now_ms,
                representation: &representation_owned,
                full: false,
                capable,
            },
        };
        let mut serialized = Vec::with_capacity(estimated);
        serde_json::to_writer(&mut serialized, &envelope).ok()?;
        drop(selected);
        if serialized.capacity() > serialized.len() + serialized.len() / 8 {
            serialized.shrink_to_fit();
        }
        let exact_digest = crate::tagged::body_exact_digest(&serialized);
        Some((axum::body::Bytes::from(serialized), exact_digest))
    })
    .await
    .flatten();
    if let Some((bytes, exact_digest)) = built {
        if ttl_ms > 0 && bytes.len() <= LIBRARY_CACHE_MAX_BYTES {
            let mut entries = app
                .library_cache
                .pinned
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            entries.retain(|entry| entry.key != key);
            evict_library_vec(&mut entries, bytes.len(), |entry| entry.body.len());
            entries.push(CachedPinnedEntry {
                key,
                directory: Arc::downgrade(&directory),
                books: miss_books,
                exact_digest,
                body: bytes.clone(),
                cached_at_ms: now_ms,
                ttl_ms,
            });
        }
        return Ok(cached_library_response(None, exact_digest, bytes));
    }
    Err(refused(
        StatusCode::INTERNAL_SERVER_ERROR,
        "failed to serialize pinned artifacts",
    ))
}

/// `GET /artifacts/<id>`, and what is read of a report beside it: `/html`, its page as a
/// browser is given it, and `/revisions`, what it was.
async fn get_artifact(
    State(app): State<App>,
    Path(rest): Path<String>,
    Query(query): Params,
    Extension(principal): Extension<Principal>,
    Extension(presented): Extension<Presented>,
    headers: HeaderMap,
) -> Result<Response, ApiError> {
    let rest = rest.trim_matches('/');
    if let Some(id) = rest.strip_suffix("/events-config") {
        events::full(&principal)?;
        return Ok(Json(events::configure(&app, id, None).await?).into_response());
    }
    if let Some(id) = rest.strip_suffix("/events") {
        events::full(&principal)?;
        let integer = |key: &str| {
            query
                .get(key)
                .filter(|v| !v.is_empty())
                .map(|s| {
                    python::int(s).ok_or_else(|| {
                        refused(
                            StatusCode::BAD_REQUEST,
                            format!("invalid literal for int() with base 10: '{s}'"),
                        )
                    })
                })
                .transpose()
        };
        let page = events::page(
            &app,
            id,
            integer("after")?.unwrap_or(0),
            integer("limit")?.unwrap_or(100),
            integer("through")?,
        )
        .await?;
        return match query.get("format").map(String::as_str).unwrap_or("json") {
            "" | "json" => Ok(Json(page).into_response()),
            "jsonl" => Ok((
                [(header::CONTENT_TYPE, "application/x-ndjson")],
                events::jsonl(&page),
            )
                .into_response()),
            _ => Err(refused(StatusCode::BAD_REQUEST, "unsupported event format")),
        };
    }
    if let Some(artifact_id) = rest.strip_suffix("/html") {
        return page_for_a_browser(&app, artifact_id.trim_matches('/'), &principal, presented)
            .await;
    }
    if let Some(artifact_id) = rest.strip_suffix("/revisions") {
        return revisions(&app, artifact_id.trim_matches('/'), &query).await;
    }
    if let Some(artifact_id) = rest.strip_suffix("/export") {
        return export(&app, artifact_id.trim_matches('/'), &principal, presented);
    }
    let Some(mut row) = find(&app, rest) else {
        return Err(refused(StatusCode::NOT_FOUND, "artifact not found"));
    };
    hydrate_plan_row(&app, &mut row).await;
    // A render spec is read whole only by a client that can see it.
    if row["type"] == spec::KIND {
        let opened = match spec_of(&app, rest) {
            Some(artifact) if render_spec::capable(&app, &headers).allows(&artifact) => {
                render_spec::opened(row, &artifact)?
            }
            _ => row,
        };
        return Ok(Json(json!({ "artifact": opened })).into_response());
    }
    // Only this one representation is known here; any other is the artifact as it is.
    let flat = query
        .get("representation")
        .is_some_and(|given| given == "flat-v1");
    let row = shown(
        &app,
        row,
        if flat { "flat-v1" } else { "" },
        render_spec::Access::default(),
    )
    .await;
    Ok(Json(json!({ "artifact": row })).into_response())
}

/// `GET /artifacts/<id>/export` (R137, the Python Host's PR 474): what a move to another Host
/// needs of a render spec, whatever the caller's display negotiation, for the administrator
/// only: any device is refused, limited or full. `{kind: "render_spec", render_spec: {artifact,
/// stored, submission}}`: the row as it is listed, the payload as it is kept, and the answer
/// that was accepted with what became of it, or none (`render_spec_store.export`). Another kind
/// is refused in words, its kind beside them, so that a kind can be added later.
fn export(
    app: &App,
    artifact_id: &str,
    principal: &Principal,
    presented: Presented,
) -> Result<Response, ApiError> {
    // The administrator's token from the Authorization header only: never one an address
    // carries, nor a browser's cookie, for a route that hands out a user's answers.
    let by_header = matches!(presented, Presented::Header | Presented::Nowhere);
    if *principal != Principal::Administrator || !by_header {
        return Err(refused(StatusCode::FORBIDDEN, "administrator only"));
    }
    let Some(row) = find(app, artifact_id) else {
        return Err(refused(StatusCode::NOT_FOUND, "not found"));
    };
    let Some(artifact) = spec_of(app, artifact_id) else {
        let kind = row["type"].as_str().unwrap_or_default().to_string();
        let said = json!({ "error": format!("export is not available for {kind} artifacts"), "kind": kind });
        return Ok((StatusCode::CONFLICT, Json(said)).into_response());
    };
    // The first answer that was taken: a spec is answered once.
    let accepted = artifact
        .submissions
        .iter()
        .min_by(|a, b| (a.created_at, &a.submission_id).cmp(&(b.created_at, &b.submission_id)));
    let submission = accepted.map_or(Value::Null, |taken| {
        json!({
            "submission_id": taken.submission_id,
            "version": taken.version,
            "answers": taken.answers.clone().unwrap_or(Value::Null),
            "accepted_at": taken.created_at,
            "payload_hash": taken.payload_hash,
            "synthesize_audio": taken.synthesize_audio,
            "delivery_status": taken.status(),
            "delivered_at": taken.delivered_at,
        })
    });
    let body = json!({
        "kind": spec::KIND,
        "render_spec": { "artifact": row, "stored": artifact.payload, "submission": submission },
    });
    Ok(Json(body).into_response())
}

/// `GET /artifacts/<id>/html`: a report's page as a browser is given it, behind the policy
/// that keeps it from reaching anything the artifact does not name. The page's own scripts
/// can read the address it was fetched by, so a token in the address is refused; and a
/// device that may only read and send does not get pages that run.
async fn page_for_a_browser(
    app: &App,
    artifact_id: &str,
    principal: &Principal,
    presented: Presented,
) -> Result<Response, ApiError> {
    let limited = matches!(
        principal,
        Principal::Device {
            scope: Scope::Limited,
            ..
        }
    );
    if limited {
        return Err(refused(
            StatusCode::FORBIDDEN,
            "full device access required",
        ));
    }
    // Where the token that let the request in was found, not which headers came with it.
    if presented == Presented::Address {
        return Err(refused(
            StatusCode::FORBIDDEN,
            "send the credential in a header or cookie, not the URL",
        ));
    }
    let artifact = {
        let fleet = Fleet::of(app);
        let held = fleet.holder(artifact_id, false);
        held.and_then(|member| {
            member
                .agent
                .view()
                .books
                .artifacts
                .get(artifact_id)
                .cloned()
        })
    };
    let Some((artifact, page)) = artifact
        .filter(|artifact| artifact.kind == "html_form")
        .and_then(|artifact| artifact.page.clone().map(|page| (artifact, page)))
    else {
        return Err(refused(StatusCode::NOT_FOUND, "HTML artifact not found"));
    };
    let content = page_of(app, &page).await.unwrap_or_default();
    let (body, policy) = reports::rendered(&artifact.payload, &content);
    let mut response = (
        [
            (header::CONTENT_TYPE, "text/html; charset=utf-8"),
            (header::X_CONTENT_TYPE_OPTIONS, "nosniff"),
            (header::REFERRER_POLICY, "no-referrer"),
        ],
        body,
    )
        .into_response();
    if let Ok(policy) = HeaderValue::from_str(&policy) {
        response
            .headers_mut()
            .insert(header::CONTENT_SECURITY_POLICY, policy);
    }
    Ok(response)
}

/// `GET /artifacts/<id>/revisions`: what a report was, version by version, or one version
/// of it with its page.
async fn revisions(
    app: &App,
    artifact_id: &str,
    query: &std::collections::HashMap<String, String>,
) -> Result<Response, ApiError> {
    let not_found = |why: String| refused(StatusCode::NOT_FOUND, why);
    let number = |key: &str, otherwise: i64| match query.get(key) {
        None => Ok(otherwise),
        Some(given) => given
            .trim()
            .parse::<i64>()
            .map_err(|_| not_found(format!("invalid literal for int() with base 10: '{given}'"))),
    };
    let (limit, offset) = (number("limit", 50)?, number("offset", 0)?);
    let version = query.get("version").map(String::as_str);
    let answer = report_history(app, artifact_id, version, limit, offset).await?;
    Ok(Json(answer).into_response())
}

/// What a report was, as `GET /artifacts/<id>/revisions` answers it: its versions, or one
/// of them with its page.
pub(crate) async fn report_history(
    app: &App,
    artifact_id: &str,
    version: Option<&str>,
    limit: i64,
    offset: i64,
) -> Result<Value, ApiError> {
    let not_found = |why: String| refused(StatusCode::NOT_FOUND, why);
    let asked = {
        let fleet = Fleet::of(app);
        let held = fleet.holder(artifact_id, false);
        held.map(|member| {
            let view = member.agent.view();
            view.books
                .artifacts
                .revisions(artifact_id, version, limit, offset)
        })
    };
    let asked = asked.unwrap_or_else(|| {
        Err(Refused {
            why: Why::Value,
            message: "read-only report not found".to_string(),
        })
    });
    match asked.map_err(|why| not_found(why.message))? {
        Revisions::Listed(listed) => Ok(json!({ "revisions": listed })),
        Revisions::One(mut one) => {
            // The page of that version, back in its payload.
            if let Some(page) = one.get_mut("payload").and_then(reports::named_page) {
                let content = page_of(app, &page).await.unwrap_or_default();
                one["payload"]["content"] = json!(content);
            }
            Ok(json!({ "revision": one }))
        }
    }
}

async fn create_artifact(
    State(app): State<App>,
    RawQuery(query): RawQuery,
    headers: HeaderMap,
    body: axum::body::Bytes,
) -> Result<Response, ApiError> {
    let validate_only = render_spec::validate_only(query.as_deref());
    let capable = render_spec::capable(&app, &headers);
    // The turn that publishes it, by the token its Host gave it (`X-Clarp-Turn`).
    let turn = headers
        .get(crate::turn_identity::HEADER)
        .and_then(|value| value.to_str().ok());
    let (status, answer) = posted(&app, &body, validate_only, capable, turn).await?;
    Ok((status, Json(answer)).into_response())
}

/// What `POST /artifacts` answers for this body: the status and the body of the answer.
/// `turn`: the token the request presents as its turn's, which names the turn a new artifact
/// was published in ([`crate::turn_identity::publishing_trace`]).
pub(crate) async fn posted(
    app: &App,
    body: &[u8],
    validate_only: bool,
    capable: render_spec::Access,
    turn: Option<&str>,
) -> Result<(StatusCode, Value), ApiError> {
    // A render spec is read as the Python Host reads it: the rules see what that reader
    // sees (a key twice, a number's spelling).
    if let Some(J::Object(data)) = render_spec::body(body)
        && render_spec::is_spec(&data)
    {
        return render_spec::publish(app, &data, validate_only, capable, turn).await;
    }
    let artifact = made(app, &object(body)?, validate_only, capable, turn).await?;
    Ok((StatusCode::CREATED, json!({ "artifact": artifact })))
}

/// Makes an artifact from what a request says, in the turn whose token `turn` is. Answers the
/// artifact as it is shown.
pub(crate) async fn create(
    app: &App,
    data: &Map<String, Value>,
    turn: Option<&str>,
) -> Result<Value, ApiError> {
    made(app, data, false, render_spec::Access::default(), turn).await
}

/// Internal publication to the claimed checker. Public artifact POSTs cannot select a Janitor.
pub(crate) async fn label_document(member: &Member, row: &Value) -> Result<(), ApiError> {
    let row = row
        .as_object()
        .ok_or_else(|| refused(StatusCode::BAD_REQUEST, "invalid label document"))?;
    let id = said(row, "artifact_id", "");
    if member.agent.view().books.artifacts.get(&id).is_some() {
        return Ok(());
    }
    let new = New {
        kind: "document".into(),
        status: "completed".into(),
        title: said(row, "title", ""),
        summary: said(row, "summary", ""),
        reference_id: said(row, "reference_id", ""),
        payload: row.get("payload").cloned(),
        artifact_id: id,
        expected_version: None,
        validate_only: false,
        // The Host's own: published in no turn.
        source_trace_id: String::new(),
    };
    ask_agent(
        member,
        Want::Create {
            new,
            taken_elsewhere: false,
            live_elsewhere: false,
        },
    )
    .await?;
    Ok(())
}

/// Makes an artifact, or only checks a render spec when `validate_only` says so; the row as
/// this client is shown it.
async fn made(
    app: &App,
    data: &Map<String, Value>,
    validate_only: bool,
    capable: render_spec::Access,
    turn: Option<&str>,
) -> Result<Value, ApiError> {
    if let J::Object(fields) = J::of(&Value::Object(data.clone()))
        && render_spec::is_spec(&fields)
    {
        let (_, answer) = render_spec::publish(app, &fields, validate_only, capable, turn).await?;
        return Ok(answer.get("artifact").cloned().unwrap_or(answer));
    }
    let kind = said(data, "type", "");
    if matches!(
        kind.trim().to_lowercase().as_str(),
        "decision" | "question" | "plan"
    ) {
        return Err(refused(StatusCode::CONFLICT, "reserved artifact type"));
    }
    let mut new = New {
        kind,
        title: said(data, "title", ""),
        summary: said(data, "summary", ""),
        status: said(data, "status", "ready"),
        reference_id: said(data, "reference_id", ""),
        payload: data.get("payload").cloned(),
        artifact_id: said(data, "artifact_id", ""),
        expected_version: data.get("expected_version").cloned(),
        validate_only,
        source_trace_id: String::new(),
    };
    let fleet = Fleet::of(app);
    let session = said(data, "session", "");
    let Some(member) = app.member(session.trim()) else {
        return Err(conflict(artifacts::create_of_nobody(&new)));
    };
    new.source_trace_id =
        crate::turn_identity::publishing_trace(app, turn, &member.record.agent_id).await?;
    // Auto-probe duration_ms for audio/video/video-story artifacts referencing /media/<asset_id>
    // when omitted or 0 (and always for video stories so the 90s story cap is enforced).
    let kind_lower = new.kind.trim().to_lowercase();
    if matches!(kind_lower.as_str(), "audio" | "video" | "story")
        && let Some(Value::Object(ref mut payload)) = new.payload
    {
        let needs_duration = kind_lower == "story"
            || match payload.get("duration_ms") {
                None | Some(Value::Null) => true,
                Some(Value::Number(n)) => n.as_i64() == Some(0) || n.as_u64() == Some(0),
                _ => false,
            };
        if needs_duration
            && let Some(asset_id) = payload
                .get("url")
                .and_then(Value::as_str)
                .and_then(|url| url.strip_prefix("/media/"))
                .filter(|id| {
                    (1..=180).contains(&id.len())
                        && id
                            .bytes()
                            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
                })
        {
            let expected_prefix = if kind_lower == "audio" {
                "audio/"
            } else {
                "video/"
            };
            let asset = member
                .agent
                .view()
                .books
                .media
                .own(asset_id)
                .filter(|a| a.mime_type.to_lowercase().starts_with(expected_prefix))
                .cloned();
            if let Some(asset) = asset
                && let Some(duration_ms) = crate::media::probe_duration_ms(app, &asset).await
                && duration_ms > 0
            {
                payload.insert("duration_ms".to_string(), json!(duration_ms));
            }
        }
    }
    let id = new.artifact_id.trim();
    let elsewhere = |has: &dyn Fn(&ArtifactBook) -> bool| {
        !id.is_empty()
            && fleet.0.iter().any(|(other, view)| {
                other.record.agent_id != member.record.agent_id && has(&view.books.artifacts)
            })
    };
    let (taken_elsewhere, live_elsewhere) = (
        elsewhere(&|book| book.any(id).is_some()),
        elsewhere(&|book| book.get(id).is_some()),
    );
    let want = Want::Create {
        new,
        taken_elsewhere,
        live_elsewhere,
    };
    let made = ask_agent(&member, want).await?.artifact;
    Ok(shown(app, made, "", capable).await)
}

/// `POST /artifacts/<id>` and what a user does with an artifact: `/archive`, `/discard`,
/// `/pin`.
async fn post_artifact(
    State(app): State<App>,
    Path(rest): Path<String>,
    Extension(principal): Extension<Principal>,
    headers: HeaderMap,
    body: axum::body::Bytes,
) -> Result<Json<Value>, ApiError> {
    let path = rest.trim_matches('/');
    if principal == Principal::Tools {
        if path.ends_with("/submit") {
            eprintln!("clarp-host: agent token submitted form /artifacts/{path}");
        }
        let id = path.split('/').next().unwrap_or_default();
        if let Some(member) = Fleet::of(&app).holder(id, true) {
            let reader = crate::bound_privacy::reader_of(&app, Some(&principal), &headers).await?;
            if !crate::bound_privacy::may_read(&reader, &member.record) {
                return Err(crate::bound_privacy::words_refused(&member.record.persona));
            }
        }
    }
    if let Some(id) = path.strip_suffix("/events") {
        events::full(&principal)?;
        let data = clarp_kernel::artifacts::form_events::posted(&body)
            .map_err(|why| refused(StatusCode::CONFLICT, why))?;
        return Ok(Json(events::append(&app, id, &data).await?));
    }
    if let Some(id) = path.strip_suffix("/events-config") {
        events::full(&principal)?;
        return Ok(Json(
            events::configure(
                &app,
                id,
                Some(&serde_json::from_slice(&body).unwrap_or(Value::Null)),
            )
            .await?,
        ));
    }
    // `/artifacts/<id>/submissions/<submission id>/undo`: the user takes answers back.
    if let Some((artifact_id, submission_id)) = path
        .strip_suffix("/undo")
        .and_then(|rest| rest.split_once("/submissions/"))
    {
        if principal == Principal::Tools {
            eprintln!("clarp-host: agent token requested undo on /artifacts/{path}");
        }
        return Ok(Json(take_back(&app, artifact_id, submission_id).await?));
    }
    let capable = render_spec::capable(&app, &headers);
    if let Some(artifact_id) = rest.trim_matches('/').strip_suffix("/submit") {
        return Ok(Json(
            submit(&app, artifact_id.trim_matches('/'), &body, capable).await?,
        ));
    }
    // A render spec is revised as a whole, from the body as the Python Host reads it.
    let id = rest.trim_matches('/');
    if let Some(current) = spec_of(&app, id).filter(|spec| spec.deleted_at.is_none()) {
        let Some(J::Object(data)) = render_spec::body(&body) else {
            return Err(refused(StatusCode::BAD_REQUEST, "json object required"));
        };
        return Ok(Json(
            render_spec::update(&app, &current, &data, capable).await?,
        ));
    }
    Ok(Json(
        changed_as(&app, &rest, object(&body)?, capable).await?,
    ))
}

/// `POST /artifacts/<id>/submit`: a user sends answers to a form. Answered with a receipt;
/// the same answers under the same id are answered with the same.
async fn submit(
    app: &App,
    artifact_id: &str,
    body: &[u8],
    capable: render_spec::Access,
) -> Result<Value, ApiError> {
    // Answers to a render spec are read as the Python Host reads them.
    let spec = {
        let fleet = Fleet::of(app);
        fleet.holder(artifact_id, true).cloned().and_then(|member| {
            let found = member
                .agent
                .view()
                .books
                .artifacts
                .any(artifact_id)
                .cloned();
            found
                .filter(|form| form.kind == spec::KIND)
                .map(|form| (member, form))
        })
    };
    if let Some((member, form)) = spec {
        let Some(data @ J::Object(_)) = render_spec::body(body) else {
            return Err(refused(StatusCode::BAD_REQUEST, "JSON object required"));
        };
        return render_spec::submit(app, &member, &form, &data, capable).await;
    }
    let Ok(Value::Object(data)) = serde_json::from_slice(body) else {
        return Err(refused(StatusCode::BAD_REQUEST, "JSON object required"));
    };
    // What a report answers is a request that was wrong; every other refusal is one that
    // cannot be now.
    let told = |why: Refused| match why.message.as_str() {
        forms::READ_ONLY => refused(StatusCode::BAD_REQUEST, why.message),
        bad if bad.starts_with("undo_ms ") => refused(StatusCode::BAD_REQUEST, why.message),
        _ => refused(StatusCode::CONFLICT, why.message),
    };
    let mut sent = forms::sent(artifact_id, &data).map_err(told)?;
    let fleet = Fleet::of(app);
    // Answered aloud only where something on this Host could speak the form's agent, as a
    // send is (issue 802). Read before answers sent again are compared, so that they are held
    // to the same rule as the first time.
    let holder = fleet
        .holder(artifact_id, true)
        .map(|member| member.record.clone());
    if sent.synthesize_audio == Some(true)
        && let Some(record) = holder
    {
        sent.synthesize_audio = Some(app.mouth.can_speak(&record).await);
    }
    // An id is used once on the whole Host: it is looked for before the form is.
    let before = fleet.0.iter().find_map(|(_, view)| {
        let (form, before) = view.books.artifacts.submission(&sent.submission_id)?;
        Some(before.again(&form.artifact_id, &sent))
    });
    if let Some(answered) = before {
        return answered.map_err(told);
    }
    let Some(member) = fleet.holder(artifact_id, false) else {
        return Err(refused(StatusCode::CONFLICT, "HTML form not found"));
    };
    let want = Want::Submit {
        artifact_id: artifact_id.to_string(),
        sent: Box::new(sent),
    };
    let done = member.agent.artifact(want).await?.map_err(told)?;
    done.receipt
        .ok_or_else(|| refused(StatusCode::INTERNAL_SERVER_ERROR, "no receipt"))
}

/// The user takes answers they sent to a form back, while its agent has not started on them.
async fn take_back(app: &App, artifact_id: &str, submission_id: &str) -> Result<Value, ApiError> {
    let member = Fleet::of(app).holder(artifact_id, false).cloned();
    let Some(member) = member else {
        return Err(refused(StatusCode::CONFLICT, "form not found"));
    };
    let want = Want::TakeBack {
        artifact_id: artifact_id.to_string(),
        submission_id: submission_id.to_string(),
    };
    let done = ask_agent(&member, want).await?;
    Ok(json!({ "artifact": done.artifact, "undone": done.changed }))
}

/// Changes an artifact, or does with it what a user does. `rest` is what follows
/// `/artifacts/`: the artifact's id, and `/archive`, `/discard` or `/pin` when it is one of
/// those. Answers the body of the answer.
pub(crate) async fn change(
    app: &App,
    rest: &str,
    data: Map<String, Value>,
) -> Result<Value, ApiError> {
    changed_as(app, rest, data, render_spec::Access::default()).await
}

/// The same, with the row as this client is shown it.
async fn changed_as(
    app: &App,
    rest: &str,
    data: Map<String, Value>,
    capable: render_spec::Access,
) -> Result<Value, ApiError> {
    let rest = rest.trim_matches('/');
    let (artifact_id, action) = ["archive", "discard", "pin"]
        .iter()
        .find_map(|action| Some((rest.strip_suffix(&format!("/{action}"))?, *action)))
        .unwrap_or((rest, "update"));
    let artifact_id = artifact_id.trim_matches('/').to_string();
    let fleet = Fleet::of(app);
    let missing = || {
        conflict(Refused {
            why: Why::Value,
            message: "artifact not found".to_string(),
        })
    };
    let want = match action {
        "update" => Want::Update {
            artifact_id: artifact_id.clone(),
            data: Value::Object(data),
        },
        "pin" => {
            let Some(pinned) = data.get("pinned").and_then(Value::as_bool) else {
                return Err(refused(StatusCode::BAD_REQUEST, "pinned must be a boolean"));
            };
            Want::Pin {
                artifact_id: artifact_id.clone(),
                pinned,
            }
        }
        _ => {
            let expected = whole(&data, "expected_updated_at")?;
            let archived = data.get("archived").and_then(Value::as_bool);
            if action == "archive" && archived.is_none() {
                return Err(refused(
                    StatusCode::BAD_REQUEST,
                    "archived must be a boolean",
                ));
            }
            let expected_updated_at =
                decisions::integer(&expected, "expected_updated_at", 0).map_err(conflict)?;
            match archived.filter(|_| action == "archive") {
                Some(archived) => Want::Archive {
                    artifact_id: artifact_id.clone(),
                    archived,
                    expected_updated_at,
                },
                None => Want::Discard {
                    artifact_id: artifact_id.clone(),
                    expected_updated_at,
                },
            }
        }
    };
    // What reached the owner of a janitor that fails is the janitors' book's: the owner puts
    // it away or discards it there, by the artifacts' own rules.
    let put_away = match &want {
        Want::Archive {
            archived,
            expected_updated_at,
            ..
        } => Some((Some(*archived), *expected_updated_at)),
        Want::Discard {
            expected_updated_at,
            ..
        } => Some((None, *expected_updated_at)),
        _ => None,
    };
    if let Some((archived, expected)) =
        put_away.filter(|_| clarp_kernel::janitors::attention::is_alert(&artifact_id))
    {
        let put = app.janitors.put_away(app, &artifact_id, archived, expected);
        let put = put
            .await
            .map_err(|why| refused(StatusCode::SERVICE_UNAVAILABLE, why.0))?;
        if let Some(done) = put {
            let (alert, changed) = done.map_err(conflict)?;
            let artifact = shown(app, alert_row(app, &alert), "", capable).await;
            return Ok(json!({ "artifact": artifact, "changed": changed }));
        }
    }
    let Some(member) = fleet.holder(&artifact_id, action == "discard") else {
        // A pin of an artifact that is not there is the one refusal that says not found.
        return Err(if action == "pin" {
            refused(StatusCode::NOT_FOUND, "artifact not found")
        } else {
            missing()
        });
    };
    let done = ask_agent(member, want).await?;
    let artifact = shown(app, done.artifact, "", capable).await;
    Ok(if action == "update" {
        json!({ "artifact": artifact })
    } else {
        json!({ "artifact": artifact, "changed": done.changed })
    })
}

async fn create_decision(
    State(app): State<App>,
    body: axum::body::Bytes,
) -> Result<Response, ApiError> {
    let artifact = request(&app, &object(&body)?).await?;
    Ok((StatusCode::CREATED, Json(json!({ "artifact": artifact }))).into_response())
}

/// Asks the user something for an agent, from what a request says. Answers the artifact
/// the request is, as it is shown.
pub(crate) async fn request(app: &App, data: &Map<String, Value>) -> Result<Value, ApiError> {
    let session = said(data, "session", "");
    let Some(member) = app.member(session.trim()) else {
        return Err(conflict(decisions::ask_of_nobody(
            &ask_of(data),
            app.clock.now_ms(),
        )));
    };
    asked_of(app, &member, data).await
}

/// Asks the user something for this agent or janitor, from what a request says: the
/// artifact the request is, as it is shown. The Quota keeper asks its owner so.
pub(crate) async fn asked_of(
    app: &App,
    member: &Member,
    data: &Map<String, Value>,
) -> Result<Value, ApiError> {
    let asked = ask_agent(member, Want::Request(Box::new(ask_of(data))))
        .await?
        .artifact;
    push_request(app, &asked);
    Ok(asked)
}

/// What a request for a decision asks, from its fields.
fn ask_of(data: &Map<String, Value>) -> Ask {
    let given = |key: &str, otherwise: Value| data.get(key).cloned().unwrap_or(otherwise);
    Ask {
        title: said(data, "title", "Decision"),
        question: json!(said(data, "question", "")),
        context: json!(said(data, "context", "")),
        yes_label: json!(said(data, "yes_label", "Yes")),
        no_label: json!(said(data, "no_label", "No")),
        payload: data.get("payload").cloned(),
        reference_id: said(data, "reference_id", ""),
        expires_at: data.get("expires_at").cloned(),
        response_type: given("response_type", json!("approval")),
        options: data.get("options").cloned(),
        allow_custom_text: data.get("allow_custom_text").cloned(),
        recommended_option_id: data.get("recommended_option_id").cloned(),
        blocks_progress: given("blocks_progress", json!(false)),
        priority_reason: given("priority_reason", json!("")),
        urgency: given("urgency", json!("normal")),
        response_effort: given("response_effort", json!("review")),
        deadline_at: data.get("deadline_at").cloned(),
        input_hint: data.get("input_hint").cloned(),
    }
}

/// Tells the phones of a request that was just made. A request is the one thing an agent
/// cannot finish without its user, and an agent that asks in the middle of a turn goes on
/// working: without this the request would sit unseen until the user opened that chat.
fn push_request(app: &App, artifact: &Value) {
    let decision = &artifact["decision"];
    let text = |value: &Value| value.as_str().unwrap_or("").to_string();
    let decision_id = text(&decision["decision_id"]);
    if decision_id.is_empty() || decision["status"].as_str().unwrap_or("pending") != "pending" {
        return;
    }
    // An agent the user muted pages nobody, also when it asks. The request waits in the
    // inbox like any other. A quiet agent (a janitor: the Quota keeper's card) pages nobody
    // either, as the Python Host's push of a request is suppressed for it (`quiet-agent`).
    let directory = app.fleet.directory();
    let asker = artifact["agent_id"].as_str().unwrap_or("");
    let muted = directory
        .members
        .iter()
        .any(|member| member.record.agent_id == asker && member.record.muted);
    let quiet = directory
        .janitors
        .iter()
        .any(|janitor| janitor.record.agent_id == asker && janitor.record.is_quiet());
    if muted || quiet {
        return;
    }
    // A push goes through the phone maker's service: of an agent bound to a model provider of
    // its own it says that it asks, not what.
    let bound = directory
        .members
        .iter()
        .find(|member| member.record.agent_id == asker && member.record.bound());
    let or = |said: String, otherwise: String| if said.is_empty() { otherwise } else { said };
    let (title, question, title_loc, body_loc, options) = match bound {
        Some(member) => {
            let asks = Loc::new(
                "notify.body.asks",
                &[crate::pusher::display_name(&member.record)],
            );
            let open = Loc::new("notify.body.open_to_answer", &[]);
            // What it asks is withheld, so nothing answers it from a banner: no choices and no
            // answering category. A tap opens the card, behind the app's own sign-in.
            (
                asks.english(),
                open.english(),
                Some(asks),
                Some(open),
                Vec::new(),
            )
        }
        None => (
            text(&artifact["title"]),
            or(text(&decision["question"]), text(&artifact["summary"])),
            None,
            None,
            if decision["response_type"] == "approval" {
                approval_options(
                    decision["yes_label"].as_str().unwrap_or(""),
                    decision["no_label"].as_str().unwrap_or(""),
                )
            } else {
                decision["options"].as_array().cloned().unwrap_or_default()
            },
        ),
    };
    // The owner's choice of questions (`needs_you`). Where it is on, the apps are told at
    // once, so a desk shows it while the phones wait (`crate::pusher::ESCALATE_AFTER`).
    let event = clarp_kernel::notify_events::Event::NeedsYou;
    if !crate::notify_settings::settings(&directory).alerts(event, asker, false, true) {
        return;
    }
    let session = text(&artifact["session"]);
    let persona = or(text(&artifact["agent_name"]), "Clarp".to_string());
    // How it is answered, where it may be answered from a notification; empty where what it
    // asks is withheld.
    let response_type = if bound.is_some() {
        String::new()
    } else {
        text(&decision["response_type"])
    };
    let text_input = response_type == "text_input";
    let mut told = serde_json::json!({
        "type": "user-notification",
        "event": event.id(),
        "alert": true,
        "notification_id": push::decision_notification_id(&decision_id),
        "agent_id": asker,
        "session": session,
        "persona": persona,
        "origin": "decision",
        "reason": "decision",
        "decision_id": decision_id,
        "artifact_id": text(&artifact["artifact_id"]),
        "response_type": response_type,
        "revision": decision["revision"].as_i64().unwrap_or(1),
        "title": title,
        "preview": question,
        "cause_message_id": "",
        "source_message_id": "",
        "done_ts": app.clock.now_ms(),
        "badge": false,
        "unread": false,
        "push": true,
        "muted": false,
    });
    // The answers a desk can offer as buttons, as the push offers them.
    let category = push::decision_category(&response_type, options.len(), text_input);
    if let Some(offered) = push::offered_options(&category, &options) {
        told["options"] = serde_json::json!(offered);
    }
    if let Some(loc) = &body_loc {
        told["body_loc_key"] = serde_json::json!(loc.key);
        told["body_loc_args"] = serde_json::json!(loc.args);
    }
    let now = app.clock.now_ms();
    let order = crate::pusher::Order::observe(app.clock.as_ref());
    order.event(&mut told);
    app.hub.publish(told, now);
    app.pusher.requested(Requested {
        order,
        agent_id: asker.to_string(),
        response_type,
        options,
        title_loc,
        body_loc,
        session: text(&artifact["session"]),
        persona: or(text(&artifact["agent_name"]), "Clarp".to_string()),
        title,
        question,
        decision_id,
        artifact_id: text(&artifact["artifact_id"]),
        time_sensitive: push::needs_interruption(
            decision["blocks_progress"] == true,
            decision["urgency"].as_str().unwrap_or(""),
        ),
        text_input,
        revision: decision["revision"].as_i64().unwrap_or(1),
        expires_at: decision["expires_at"].as_i64(),
        ..Requested::default()
    });
}

/// The two answers of an approval, as a notification's buttons: the card's own words for yes
/// and no, or Yes and No where it gave none. Their ids are the choices `resolve` takes.
fn approval_options(yes: &str, no: &str) -> Vec<Value> {
    let or = |said: &str, otherwise: &str| match said.trim() {
        "" => otherwise.to_string(),
        said => said.to_string(),
    };
    vec![
        serde_json::json!({ "id": "accepted", "label": or(yes, "Yes") }),
        serde_json::json!({ "id": "rejected", "label": or(no, "No") }),
    ]
}

/// A request ended (answered, dismissed, withdrawn): its notification is taken down on every
/// phone, wherever it was answered.
fn push_ended(app: &App, member: &crate::fleet::Member, decision_id: &str) {
    app.pusher.read(crate::pusher::Read {
        order: Default::default(),
        session: member.record.session.clone(),
        decision_id: decision_id.to_string(),
    });
}

/// `POST /decisions/<id>/resolve`, `/dismiss` and `/withdraw`.
async fn post_decision(
    State(app): State<App>,
    Extension(principal): Extension<Principal>,
    Path(rest): Path<String>,
    headers: HeaderMap,
    body: axum::body::Bytes,
) -> Result<Json<Value>, ApiError> {
    // A header that is no text is a token that names nobody.
    let turn = headers
        .get(crate::turn_identity::HEADER)
        .map(|token| token.to_str().unwrap_or_default());
    let data = object(&body)?;
    Ok(Json(
        decide(&app, &rest, turn, Some(&principal), &data).await?,
    ))
}

/// Ends a request: the user answers or discards it, the agent takes it back. `rest` is what
/// follows `/decisions/`: the request's id and `/resolve`, `/dismiss` or `/withdraw`.
/// `turn`: the token the caller presents as an agent's turn (`X-Clarp-Turn`, or what the call
/// of a tool carries), where it presents one. The direct HTTP principal is absent when a
/// Host tool calls this internally. Answers the body of the answer.
pub(crate) async fn decide(
    app: &App,
    rest: &str,
    turn: Option<&str>,
    principal: Option<&Principal>,
    data: &Map<String, Value>,
) -> Result<Value, ApiError> {
    let found = rest
        .trim_matches('/')
        .rsplit_once('/')
        .filter(|(_, action)| {
            matches!(
                *action,
                "resolve" | "dismiss" | "withdraw" | "undo" | "match"
            )
        });
    let Some((decision_id, action)) = found else {
        return Err(ApiError::plain(StatusCode::NOT_FOUND, "not found"));
    };
    let decision_id = decision_id.trim_matches('/').to_string();
    let is_agent_token = principal == Some(&Principal::Tools);
    let tool_caller = if is_agent_token {
        let caller = crate::turn_identity::presented(app, turn).await?;
        let who = caller
            .as_ref()
            .map_or("unattributed", |c| c.record.session.as_str());
        eprintln!("clarp-host: agent ({who}) POST /decisions/{decision_id}/{action}");
        caller
    } else {
        None
    };
    if action == "match" {
        return spoken(app, &decision_id, data);
    }
    let mut want = match action {
        "undo" => {
            let expected = whole(data, "expected_revision")?;
            Want::Undo {
                expected_revision: decisions::integer(&expected, "expected_revision", 1)
                    .map_err(conflict)?,
                decision_id: decision_id.clone(),
            }
        }
        "resolve" => {
            let on_behalf = data
                .get("on_behalf_session")
                .filter(|value| !value.is_null());
            let on_behalf_session = match on_behalf.map(Value::as_str) {
                None => None,
                Some(Some(session)) if !session.trim().is_empty() => Some(session.to_string()),
                Some(_) => {
                    let why = "on_behalf_session must be a nonempty session";
                    return Err(refused(StatusCode::BAD_REQUEST, why));
                }
            };
            let choice = data.get("choice").filter(|value| !value.is_null());
            let answer = data.get("answer").filter(|value| !value.is_null());
            if choice.is_some() == answer.is_some() {
                let why = "exactly one of choice or answer is required";
                return Err(refused(StatusCode::BAD_REQUEST, why));
            }
            let choice = match choice.map(|choice| choice.as_str().map(|c| c.trim().to_lowercase()))
            {
                None => None,
                Some(Some(choice)) if matches!(choice.as_str(), "accepted" | "rejected") => {
                    Some(json!(choice))
                }
                Some(_) => return Err(refused(StatusCode::BAD_REQUEST, "invalid decision choice")),
            };
            let expected = whole(data, "expected_revision")?;
            let hold_ms = forms::undo_ms(data.get("undo_ms"))
                .map_err(|why| refused(StatusCode::BAD_REQUEST, why.message))?;
            // The message the answer becomes is spoken only when the app asks for it.
            let synthesize_audio = match data.get("synthesize_audio") {
                None | Some(Value::Null) => false,
                Some(Value::Bool(audio)) => *audio,
                Some(_) => {
                    let why = "synthesize_audio must be a boolean";
                    return Err(refused(StatusCode::BAD_REQUEST, why));
                }
            };
            // Whose turn asks, where one says it is a turn: a token that names nobody is
            // refused, and an agent never answers as the user.
            let caller = match &tool_caller {
                Some(caller) => Some(Arc::clone(caller)),
                None => crate::turn_identity::presented(app, turn).await?,
            };
            if caller.is_some() && on_behalf_session.is_none() {
                let why = "agent resolution requires on_behalf_session";
                return Err(refused(StatusCode::FORBIDDEN, why));
            }
            // In the user's place: those the owner names, the session of the turn that asks, and
            // whether an agent has the session that answers (every agent counts, the janitors
            // and those put away too, as on the Python Host).
            let (designated, verified, known) = match &on_behalf_session {
                None => (Vec::new(), String::new(), false),
                Some(acting) => {
                    let owners = crate::owner::OwnerFile::new(app.config.speech_keys.clone());
                    let designated = owners.read().as_ref().map(crate::owner::on_behalf_sessions);
                    let verified = caller.as_ref().map(|member| member.record.session.clone());
                    let directory = app.fleet.directory();
                    let mut everyone = directory.members.iter().chain(directory.janitors.iter());
                    let known = everyone.any(|member| member.record.session == acting.trim());
                    (
                        designated.unwrap_or_default(),
                        verified.unwrap_or_default(),
                        known,
                    )
                }
            };
            Want::Resolve {
                expected_revision: decisions::integer(&expected, "expected_revision", 1)
                    .map_err(conflict)?,
                decision_id: decision_id.clone(),
                choice,
                answer: answer.cloned(),
                on_behalf_session,
                designated,
                verified,
                known,
                synthesize_audio,
                hold_ms,
            }
        }
        "dismiss" => {
            let expected = whole(data, "expected_revision")?;
            Want::Dismiss {
                expected_revision: decisions::integer(&expected, "expected_revision", 1)
                    .map_err(conflict)?,
                decision_id: decision_id.clone(),
            }
        }
        _ => {
            let session = data.get("session").and_then(Value::as_str);
            let Some(session) = session.filter(|session| !session.trim().is_empty()) else {
                return Err(refused(StatusCode::BAD_REQUEST, "session required"));
            };
            Want::Withdraw {
                decision_id: decision_id.clone(),
                session: session.to_string(),
            }
        }
    };
    let on_behalf = match &want {
        Want::Resolve {
            on_behalf_session, ..
        } => on_behalf_session.clone(),
        _ => None,
    };
    let fleet = Fleet::holding(app, &decision_id);
    let Some(member) = fleet.asker(&decision_id) else {
        return Err(refused(StatusCode::CONFLICT, "decision not found"));
    };
    // Authorize the same holder and decision id that the actor will use. A second
    // lookup could apply privacy to a different request or find no holder at all.
    if is_agent_token {
        let reader = match &tool_caller {
            Some(caller) => crate::bound_privacy::Reader::agent(&caller.record),
            None => crate::bound_privacy::Reader::Unknown,
        };
        if !crate::bound_privacy::may_read(&reader, &member.record) {
            return Err(crate::bound_privacy::words_refused(&member.record.persona));
        }
    }
    // The message the answer becomes is spoken only where something on this Host could speak
    // the agent, as a send is (issue 802).
    if let Want::Resolve {
        synthesize_audio, ..
    } = &mut want
        && *synthesize_audio
    {
        *synthesize_audio = app.mouth.can_speak(&member.record).await;
    }
    // A card of the Host's own does what it asked the moment it is answered: there is nothing
    // to hold, and nothing an undo could take back.
    if let Want::Resolve { hold_ms, .. } = &mut want
        && *hold_ms > 0
        && crate::bound_privacy::asks(app, &decision_id).await
    {
        *hold_ms = 0;
    }
    if matches!(want, Want::Undo { .. }) {
        // Too late is a conflict like the others: `{"error": "too_late"}`.
        let done = ask_agent(member, want).await?;
        return Ok(json!({ "artifact": done.artifact, "undone": done.changed }));
    }
    let done = ask_agent(member, want).await?;
    if done.changed {
        push_ended(app, member, &decision_id);
    }
    if action != "resolve" {
        // A card withdrawn or dismissed asks nothing any more: what the Host kept of it goes.
        crate::bound_privacy::let_go(app, &decision_id, done.changed).await;
    } else {
        // A card that asked whether an agent may read a bound agent: a yes lets it in.
        crate::bound_privacy::answered(
            app,
            &decision_id,
            &done.artifact,
            done.changed,
            on_behalf.as_deref(),
        )
        .await;
    }
    Ok(if action == "withdraw" {
        json!({ "artifact": done.artifact, "changed": done.changed })
    } else {
        json!({
            "artifact": done.artifact,
            "changed": done.changed,
            "delivery_pending": done.delivery_pending,
        })
    })
}

/// `POST /decisions/<id>/match` `{text, commands}`: what a spoken answer to the request means.
/// Changes nothing.
fn spoken(app: &App, decision_id: &str, data: &Map<String, Value>) -> Result<Value, ApiError> {
    let Some(text) = data.get("text").and_then(Value::as_str) else {
        return Err(refused(StatusCode::BAD_REQUEST, "text must be a string"));
    };
    let commands = clarp_kernel::artifacts::voice_match::Commands::of(data.get("commands"));
    let fleet = Fleet::holding(app, decision_id);
    let decision = fleet.0.iter().find_map(|(_, view)| {
        let artifact = view.books.artifacts.of_decision(decision_id)?;
        artifact.decision.clone()
    });
    let Some(decision) = decision else {
        return Err(refused(StatusCode::CONFLICT, "decision not found"));
    };
    Ok(clarp_kernel::artifacts::voice_match::voice_match(
        &decision, text, &commands,
    ))
}

async fn attention(State(app): State<App>, Query(query): Params) -> Json<Value> {
    let is = |key: &str, value: &str| query.get(key).is_some_and(|given| given == value);
    Json(inbox(
        &app,
        is("decision_format", "2"),
        is("include_archived", "1"),
    ))
}

/// `GET /attention/inbox?limit=&cursor=&representation=`: a page of Updates, what agents
/// made that their user may want to look at. A cursor of a list that has changed since is
/// answered 409: the client begins again.
async fn updates_page(
    State(app): State<App>,
    Extension(principal): Extension<Principal>,
    Query(query): Params,
    headers: HeaderMap,
) -> Result<Response, ApiError> {
    let wrong = || refused(StatusCode::BAD_REQUEST, "invalid attention query");
    let limit = query
        .get("limit")
        .map_or(Ok(100), |given| given.trim().parse::<i64>());
    let limit = limit.map_err(|_| wrong())?;
    let cursor = query.get("cursor").map_or("", String::as_str);
    let representation = representation(&query).map_err(|_| wrong())?;
    let capable = render_spec::capable(&app, &headers);
    let limited = matches!(
        principal,
        Principal::Device {
            scope: Scope::Limited,
            ..
        }
    );
    let owner_reader = crate::edge::is_owner_reader(&principal, &headers);
    let now_ms = app.clock.now_ms();
    let cache_state = if owner_reader {
        let directory = app.fleet.directory();
        let key = InboxCacheKey {
            limited,
            capable,
            representation: representation.to_owned(),
            limit,
            cursor: cursor.to_owned(),
        };
        Some((directory, key))
    } else {
        None
    };
    if let Some((directory, key)) = &cache_state {
        enum Hit {
            NotModified(String),
            Body(String, crate::tagged::ExactDigest, axum::body::Bytes),
        }
        let hit = {
            let entries = app
                .library_cache
                .inbox
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            entries.iter().find_map(|entry| {
                if entry.key != *key
                    || !weak_arc_eq(&entry.directory, directory)
                    || !books_match(&entry.books, directory)
                    || now_ms < entry.cached_at_ms
                    || now_ms - entry.cached_at_ms >= entry.etag_ttl_ms
                {
                    return None;
                }
                if crate::edge::if_none_match_hits(&headers, &entry.etag) {
                    return Some(Hit::NotModified(entry.etag.clone()));
                }
                if now_ms - entry.cached_at_ms < entry.ttl_ms {
                    return Some(Hit::Body(
                        entry.etag.clone(),
                        entry.exact_digest,
                        entry.body.clone(),
                    ));
                }
                None
            })
        };
        if let Some(hit) = hit {
            return match hit {
                Hit::NotModified(etag) => Ok(crate::tagged::not_modified(&etag)),
                Hit::Body(etag, exact_digest, body) => {
                    Ok(cached_library_response(Some(&etag), exact_digest, body))
                }
            };
        }
    }
    let (fleet, miss_books) = if let Some((directory, _)) = &cache_state {
        let (fleet, books) = Fleet::with_books(directory);
        (fleet, Some(books))
    } else {
        (Fleet::of(&app), None)
    };
    let page = select_inbox_page(&fleet, limit, cursor, now_ms).map_err(|err| match err {
        InboxCursorError::Stale => refused(StatusCode::CONFLICT, updates::STALE),
        InboxCursorError::Invalid => wrong(),
    })?;
    drop(fleet);
    let selected = load_pages_for_selected(&app, page.items, representation, false).await;
    let ttl = library_ttl_for_selected(&selected, now_ms);
    let estimated = estimate_selected_json_bytes(&selected, representation);
    let representation_owned = representation.to_owned();
    let next_cursor = page.next_cursor;
    let snapshot_revision = page.snapshot_revision;
    let total = page.total;
    if let (Some((directory, key)), Some(books)) = (cache_state, miss_books) {
        let built = crate::packed::run_heavy(move || {
            let envelope = WireInboxEnvelope {
                artifacts: WireArtifactSlice {
                    items: &selected,
                    now_ms,
                    representation: &representation_owned,
                    full: false,
                    capable,
                },
                next_cursor: next_cursor.as_deref(),
                snapshot_revision: &snapshot_revision,
                total,
                index_version: updates::INDEX_VERSION,
            };
            let mut serialized = Vec::with_capacity(estimated);
            serde_json::to_writer(&mut serialized, &envelope).ok()?;
            drop(selected);
            if serialized.capacity() > serialized.len() + serialized.len() / 8 {
                serialized.shrink_to_fit();
            }
            let caller = crate::tagged::Caller {
                reader: crate::bound_privacy::Reader::Owner,
                limited,
            };
            let (etag, exact_digest) =
                crate::tagged::tag_and_exact_ignoring_clock(&caller, &serialized);
            Some((axum::body::Bytes::from(serialized), etag, exact_digest))
        })
        .await
        .flatten();
        if let Some((bytes, etag, exact_digest)) = built {
            if ttl.etag_ms > 0 && bytes.len() <= LIBRARY_CACHE_MAX_BYTES {
                let mut entries = app
                    .library_cache
                    .inbox
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner);
                entries.retain(|entry| entry.key != key);
                evict_library_vec(&mut entries, bytes.len(), |entry| entry.body.len());
                entries.push(CachedInboxEntry {
                    key,
                    directory: Arc::downgrade(&directory),
                    books,
                    etag: etag.clone(),
                    exact_digest,
                    body: bytes.clone(),
                    cached_at_ms: now_ms,
                    ttl_ms: ttl.body_ms,
                    etag_ttl_ms: ttl.etag_ms,
                });
            }
            if crate::edge::if_none_match_hits(&headers, &etag) {
                return Ok(crate::tagged::not_modified(&etag));
            }
            return Ok(cached_library_response(Some(&etag), exact_digest, bytes));
        }
        return Err(refused(
            StatusCode::INTERNAL_SERVER_ERROR,
            "failed to serialize attention inbox",
        ));
    }
    let bytes = crate::packed::run_heavy(move || {
        let envelope = WireInboxEnvelope {
            artifacts: WireArtifactSlice {
                items: &selected,
                now_ms,
                representation: &representation_owned,
                full: false,
                capable,
            },
            next_cursor: next_cursor.as_deref(),
            snapshot_revision: &snapshot_revision,
            total,
            index_version: updates::INDEX_VERSION,
        };
        let mut serialized = Vec::with_capacity(estimated);
        serde_json::to_writer(&mut serialized, &envelope).ok()?;
        drop(selected);
        if serialized.capacity() > serialized.len() + serialized.len() / 8 {
            serialized.shrink_to_fit();
        }
        Some(axum::body::Bytes::from(serialized))
    })
    .await
    .flatten()
    .ok_or_else(|| {
        refused(
            StatusCode::INTERNAL_SERVER_ERROR,
            "failed to serialize attention inbox",
        )
    })?;
    Ok(Response::builder()
        .status(StatusCode::OK)
        .header(header::CONTENT_TYPE, "application/json")
        .body(axum::body::Body::from(bytes))
        .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response()))
}

/// What waits for the user, as `GET /attention` answers it.
pub(crate) fn inbox(app: &App, include_questions: bool, include_archived: bool) -> Value {
    let fleet = Fleet::of(app);
    let now = app.clock.now_ms();
    let items = decisions::attention(&fleet.shelves(), include_questions, include_archived, now);
    json!({
        "items": items,
        "count": items.len(),
        "decision_format": 2,
        "janitor_items": app.janitors.pending(app, include_archived),
    })
}

/// What the apps' badge counts, as the agent each thing is of: every request that waits for
/// the user, each janitor that failed again and again, and everything an agent made that
/// blocks on the user and is not put away.
pub(crate) fn badge(app: &App) -> Vec<String> {
    let fleet = Fleet::of(app);
    let (shelves, now) = (fleet.shelves(), app.clock.now_ms());
    let agent_of = |row: &Value| row["agent_id"].as_str().unwrap_or("").to_string();
    let waiting = decisions::attention(&shelves, true, false, now);
    let mut items: Vec<String> = waiting.iter().map(agent_of).collect();
    items.extend(app.janitors.pending(app, false).iter().map(agent_of));
    items.extend(updates::blocking_agents(&shelves, now));
    items
}

/// One artifact by its id, as it is shown.
pub(crate) fn find(app: &App, artifact_id: &str) -> Option<Value> {
    let directory = app.fleet.directory();
    let now_ms = app.clock.now_ms();
    for member in &directory.members {
        let view = member.agent.view();
        if let Some(art) = view.books.artifacts.get(artifact_id) {
            let mut row = art.public(&member.record.persona, &view.books.goals, now_ms);
            if let Some(submission) = art.latest_html_submission() {
                row["latest_submission"] = submission.receipt(artifact_id);
            }
            return Some(row);
        }
    }
    for member in &directory.janitors {
        let view = member.agent.view();
        if let Some(art) = view.books.artifacts.get(artifact_id) {
            return Some(art.public(&member.record.persona, &view.books.goals, now_ms));
        }
    }
    // What reached the owner of a janitor that fails, while it is not discarded.
    let alert = app.janitors.alert(artifact_id);
    let alert = alert.filter(|alert| alert.deleted_at.is_none())?;
    Some(alert_row(app, &alert))
}

/// What reached the owner of a janitor that fails, as an artifact of the janitor is shown.
fn alert_row(app: &App, alert: &Artifact) -> Value {
    let directory = app.fleet.directory();
    let mut janitor = directory.janitors.iter();
    let persona = janitor.find(|m| m.record.agent_id == alert.agent_id);
    let persona = persona
        .map(|m| m.record.persona.clone())
        .unwrap_or_default();
    let goals = clarp_kernel::goals::GoalBook::default();
    alert.public(&persona, &goals, app.clock.now_ms())
}

/// The decisions asked in one session, the newest hundred, as rows (with `payload` and
/// `decision`): what the Quota keeper reads its owner's answers from.
pub(crate) fn decisions_of(app: &App, session: &str) -> Vec<Value> {
    let listing = Listing {
        session: session.to_string(),
        kind: "decision".to_string(),
        limit: 100,
        by_creation: true,
        ..Listing::default()
    };
    let fleet = Fleet::scoped(app, session, "");
    artifacts::list(&fleet.shelves(), &listing, app.clock.now_ms())
}

/// The artifacts of one session, as `GET /artifacts?session=` answers them.
pub(crate) async fn of_session(app: &App, session: &str) -> Value {
    let listing = Listing {
        session: session.trim().to_string(),
        limit: 100,
        ..Listing::default()
    };
    let mut rows = {
        let fleet = Fleet::scoped(app, &listing.session, &listing.agent_id);
        artifacts::list(&fleet.shelves(), &listing, app.clock.now_ms())
    };
    for row in &mut rows {
        hydrate_plan_row(app, row).await;
    }
    json!({ "artifacts": all_shown(app, rows, "", render_spec::Access::default()).await })
}

/// The artifacts of one session filtered by artifact kind.
pub(crate) async fn of_session_kind(app: &App, session: &str, kind: &str) -> Vec<Value> {
    let listing = Listing {
        session: session.trim().to_string(),
        kind: kind.trim().to_lowercase(),
        limit: 100,
        ..Listing::default()
    };
    let rows = {
        let fleet = Fleet::scoped(app, &listing.session, &listing.agent_id);
        artifacts::list(&fleet.shelves(), &listing, app.clock.now_ms())
    };
    all_shown(app, rows, "", render_spec::Access::default()).await
}

/// A request to `/artifacts` or `/decisions` that is not a read, whose body holds half of a
/// UTF-16 pair in any text or key, is refused here with one sentence, before any route
/// looks at it, and nothing is kept (the Python Host's `request_texts`, R79). A render spec's
/// own requests are left to the contract's refusals, which name the field (R71).
pub(crate) async fn texts(
    State(app): State<App>,
    request: axum::extract::Request,
    next: axum::middleware::Next,
) -> Response {
    if request.method() == axum::http::Method::GET {
        return next.run(request).await;
    }
    let path = request.uri().path().to_string();
    let (parts, body) = request.into_parts();
    let Ok(bytes) = axum::body::to_bytes(body, clarp_kernel::request_body::JSON_LIMIT).await else {
        return crate::edge::too_large(true);
    };
    let data = render_spec::body(&bytes);
    let lone =
        matches!(&data, Some(J::Object(_))) && data.as_ref().is_some_and(spec::json::holds_lone);
    if lone && !spec_request(&app, &path, data.as_ref()) {
        eprintln!(
            "clarp-host: requestTextRefused {}",
            path.split('/').nth(1).unwrap_or_default()
        );
        return refused(StatusCode::BAD_REQUEST, spec::UNSTORABLE).into_response();
    }
    let request = axum::extract::Request::from_parts(parts, axum::body::Body::from(bytes));
    next.run(request).await
}

/// Whether a request is a render spec's own: one made (`type` render_spec), or one to a
/// render spec that is there.
fn spec_request(app: &App, path: &str, data: Option<&J>) -> bool {
    if path == "/artifacts" {
        return data.and_then(J::object).is_some_and(render_spec::is_spec);
    }
    let Some(rest) = path.strip_prefix("/artifacts/") else {
        return false;
    };
    let rest = percent_decoded(rest);
    let id = rest.trim_matches('/').split('/').next().unwrap_or_default();
    spec_of(app, id).is_some_and(|spec| spec.deleted_at.is_none())
}

/// A part of a path with its `%XX` read, as Python's `unquote` reads it.
fn percent_decoded(part: &str) -> String {
    let bytes = part.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut at = 0;
    while at < bytes.len() {
        let hex = bytes
            .get(at + 1..at + 3)
            .and_then(|two| std::str::from_utf8(two).ok())
            .and_then(|two| u8::from_str_radix(two, 16).ok());
        match (bytes[at], hex) {
            (b'%', Some(byte)) => {
                out.push(byte);
                at += 3;
            }
            (byte, _) => {
                out.push(byte);
                at += 1;
            }
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// The routes of the library and the inbox.
pub fn routes() -> Router<App> {
    Router::new()
        .route("/artifacts", get(list_artifacts).post(create_artifact))
        .route("/artifacts/{*rest}", get(get_artifact).post(post_artifact))
        .route("/pinned-artifacts", get(pinned_artifacts))
        .route("/artifact-catalogs/clarp.form/1", get(render_spec::catalog))
        .route(
            "/artifact-catalogs/clarp.form/2",
            get(render_spec::catalog_v2),
        )
        .route("/decisions", post(create_decision))
        .route("/decisions/{*rest}", post(post_decision))
        .route("/attention", get(attention))
        .route("/attention/inbox", get(updates_page))
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;

    /// How deep a body of an ordinary route (`POST /decisions`, `/decisions/<id>/...`,
    /// `/artifacts/<id>` for a kind other than a render spec) may nest, measured through its
    /// reader: the outermost container is the first level. serde_json stops by its own limit,
    /// below the 512 levels of the render spec's reader (`docs/differences.md`).
    #[test]
    fn an_ordinary_body_is_read_to_serde_jsons_depth_and_refused_below_it() {
        // `{"a":0}`, `{"a":[0]}`, `{"a":[[0]]}`: the object and the lists inside it.
        let nested = |levels: usize| {
            let inner = levels - 1;
            format!("{{\"a\":{}0{}}}", "[".repeat(inner), "]".repeat(inner))
        };
        let deepest = (1..=600)
            .take_while(|levels| object(nested(*levels).as_bytes()).is_ok())
            .last();
        assert_eq!(deepest, Some(127));
        let refused = object(nested(128).as_bytes()).unwrap_err();
        assert_eq!(
            (refused.status(), refused.message()),
            (StatusCode::BAD_REQUEST, "json object required")
        );
    }

    #[test]
    fn a_list_leaves_a_plans_history_out_and_says_what_it_left_out() {
        let row = json!({
            "artifact_id": "a1", "type": "plan", "payload": { "plan_id": "p" },
            "plan": { "plan_id": "p", "goal": { "outcome": "x", "history": [
                { "at": 5, "kind": "created" }, { "at": 9, "kind": "step" },
            ] } },
        });
        assert_eq!(represented(row.clone(), ""), row);
        let flat = represented(row.clone(), "flat-v1");
        assert!(flat.get("payload").is_none());
        assert_eq!(flat["plan"]["goal"]["history"].as_array().unwrap().len(), 2);
        let summary = represented(row, "summary-v1");
        let goal = &summary["plan"]["goal"];
        assert!(goal.get("history").is_none());
        let left_out = &goal["history_omitted"];
        assert_eq!(
            (
                &left_out["reason"],
                &left_out["count"],
                &left_out["last_at"]
            ),
            (&json!("summary"), &json!(2), &json!(9))
        );
        let digest = left_out["digest"].as_str().unwrap();
        assert!(
            digest.starts_with("h1:") && digest.len() == 3 + 64,
            "{digest}"
        );
        // An artifact that is no plan has nothing to leave out.
        let plain = represented(json!({ "artifact_id": "a2", "payload": {} }), "summary-v1");
        assert_eq!(plain, json!({ "artifact_id": "a2" }));
    }

    #[test]
    fn a_field_is_read_as_the_text_it_is() {
        let data = object(br#"{"title": "T", "count": 3, "none": null, "empty": ""}"#).unwrap();
        assert_eq!(said(&data, "title", "x"), "T");
        assert_eq!(said(&data, "count", "x"), "3");
        assert_eq!(said(&data, "none", "x"), "x");
        assert_eq!(said(&data, "empty", "x"), "x");
        assert_eq!(said(&data, "absent", "x"), "x");
        assert!(object(b"[1]").is_err());
        assert!(whole(&data, "count").is_ok());
        assert!(whole(&data, "title").is_err());
    }

    #[test]
    fn an_approval_offers_the_cards_yes_and_no_or_yes_and_no() {
        assert_eq!(
            approval_options("Ship it", " "),
            vec![
                serde_json::json!({"id": "accepted", "label": "Ship it"}),
                serde_json::json!({"id": "rejected", "label": "No"}),
            ]
        );
        assert_eq!(approval_options("", "")[0]["label"], "Yes");
    }

    #[test]
    fn single_pass_clock_tag_matches_reference_tagger_and_exact_digest() {
        let cases: &[&[u8]] = &[
            br#"{"artifacts":[]}"#,
            br#"{"artifacts":[{"server_now":1700000000123,"elapsed_ms":42,"title":"a"}]}"#,
            br#"{"artifacts":[{"server_now": -99,"elapsed_ms": null,"server_now":0}]}"#,
            br#"{"artifacts":[{"text":"quote \" here","elapsed_ms":   999999}]}"#,
        ];
        for &limited in &[false, true] {
            let caller = crate::tagged::Caller {
                reader: crate::bound_privacy::Reader::Owner,
                limited,
            };
            for body in cases {
                let (tag, exact) = crate::tagged::tag_and_exact_ignoring_clock(&caller, body);
                assert_eq!(tag, crate::tagged::tag_ignoring_clock_fields(&caller, body));
                assert_eq!(exact, crate::tagged::body_exact_digest(body));
            }
        }
        // Two bodies differing only in server_now and elapsed_ms share an ETag but differ in exact digest.
        let a = br#"{"artifacts":[{"server_now":100,"elapsed_ms":1}]}"#;
        let b = br#"{"artifacts":[{"server_now":200,"elapsed_ms":9999}]}"#;
        let owner = crate::tagged::Caller {
            reader: crate::bound_privacy::Reader::Owner,
            limited: false,
        };
        let (tag_a, exact_a) = crate::tagged::tag_and_exact_ignoring_clock(&owner, a);
        let (tag_b, exact_b) = crate::tagged::tag_and_exact_ignoring_clock(&owner, b);
        assert_eq!(tag_a, tag_b);
        assert_ne!(exact_a, exact_b);
    }

    #[test]
    fn wire_artifact_row_matches_reference_public_and_represented_across_representations() {
        let goals = GoalBook::default();
        let page_html = "<html><body><h1>Report</h1></body></html>";
        let page = Page::of(page_html);
        let mut payload = Map::new();
        payload.insert("version".to_owned(), json!("v1"));
        payload.insert("read_only".to_owned(), json!(true));
        payload.insert("answer_schema".to_owned(), reports::read_only_schema());
        let html_artifact = Artifact {
            artifact_id: "art-html-1".to_owned(),
            agent_id: "agent-1".to_owned(),
            session: "sess-1".to_owned(),
            kind: "html_form".to_owned(),
            title: "My \"Quoted\" Report\nLine2".to_owned(),
            summary: "Summary".to_owned(),
            status: "ready".to_owned(),
            reference_id: String::new(),
            payload,
            created_at: 1_700_000_000_000,
            updated_at: 1_700_000_001_000,
            completed_at: None,
            deleted_at: None,
            archived_at: None,
            pinned_at: Some(1_700_000_002_000),
            decision: None,
            page: Some(page),
            revisions: Vec::new(),
            submissions: Vec::new(),
            taken_back: Vec::new(),
            source_trace_id: "tr-1".to_owned(),
        };
        for repr in ["", "flat-v1", "summary-v1"] {
            let mut expected = html_artifact.public("Maximus", &goals, 1_700_000_005_000);
            expected["attention_bucket"] = json!("review");
            let named = reports::named_page(&mut expected).unwrap();
            let mut expected = represented(expected, repr);
            if repr == "summary-v1" {
                reports::without_page(&mut expected, &named);
            } else {
                reports::with_page(&mut expected, page_html);
            }
            let wire = WireArtifactRow {
                artifact: &html_artifact,
                persona: "Maximus",
                goals: &goals,
                now_ms: 1_700_000_005_000,
                representation: repr,
                full: false,
                capable: render_spec::Access::default(),
                page_content: (repr != "summary-v1").then_some(page_html),
                attention_bucket: Some("review"),
                hydrated_plan: None,
            };
            let actual: Value =
                serde_json::from_slice(&serde_json::to_vec(&wire).unwrap()).unwrap();
            assert_eq!(actual, expected, "representation={repr}");
        }

        // Verify streaming inbox_snapshot_revision matches clarp_kernel::artifacts::updates::page.
        let book = ArtifactBook::from_artifacts(vec![html_artifact.clone()]);
        let shelf = Shelf {
            maker: Maker {
                agent_id: "agent-1",
                session: "sess-1",
                persona: "Maximus",
            },
            artifacts: &book,
            goals: &goals,
        };
        let reference = updates::page(&[shelf], 100, "", 1_700_000_005_000).unwrap();
        let streaming = inbox_snapshot_revision(&[("Maximus", &html_artifact, "review")]);
        assert_eq!(streaming, reference.snapshot_revision);
    }

    #[test]
    fn library_cache_eviction_enforces_total_byte_budget() {
        let mut entries: Vec<usize> = vec![6 << 20, 6 << 20];
        evict_library_vec(&mut entries, 6 << 20, |len| *len);
        assert_eq!(entries, vec![6 << 20]);
        let mut many: Vec<usize> = vec![1024; LIBRARY_CACHE_MAX];
        evict_library_vec(&mut many, 1024, |len| *len);
        assert_eq!(many.len(), LIBRARY_CACHE_MAX - 1);

        // Scoped non-owner cache enforces its own tighter entry + byte caps.
        let mut scoped: Vec<usize> = vec![2 << 20, 2 << 20];
        evict_bounded_vec(
            &mut scoped,
            SCOPED_LIBRARY_CACHE_MAX,
            SCOPED_LIBRARY_CACHE_TOTAL_MAX_BYTES,
            2 << 20,
            |len| *len,
        );
        assert_eq!(scoped, vec![2 << 20]);
        let mut scoped_many: Vec<usize> = vec![512; SCOPED_LIBRARY_CACHE_MAX];
        evict_bounded_vec(
            &mut scoped_many,
            SCOPED_LIBRARY_CACHE_MAX,
            SCOPED_LIBRARY_CACHE_TOTAL_MAX_BYTES,
            512,
            |len| *len,
        );
        assert_eq!(scoped_many.len(), SCOPED_LIBRARY_CACHE_MAX - 1);
    }

    #[test]
    fn scoped_artifacts_entries_never_share_across_privacy_scopes() {
        let dir = Arc::new(Directory::default());
        let key = ArtifactsCacheKey {
            limited: false,
            capable: render_spec::Access::default(),
            representation: String::new(),
            full: false,
            session: String::new(),
            agent_id: String::new(),
            kind: String::new(),
            search: String::new(),
            created_from: None,
            created_to: None,
            limit: 200,
            offset: 0,
            by_creation: false,
        };
        let agent_a = crate::tagged::Caller {
            reader: crate::bound_privacy::Reader::Agent {
                agent_id: "a1".into(),
                kind: "claude".into(),
                home: "/tmp/a".into(),
                provider: "p1".into(),
            },
            limited: false,
        };
        let agent_b = crate::tagged::Caller {
            reader: crate::bound_privacy::Reader::Agent {
                agent_id: "a2".into(),
                kind: "claude".into(),
                home: "/tmp/b".into(),
                provider: "p2".into(),
            },
            limited: false,
        };
        let unknown = crate::tagged::Caller {
            reader: crate::bound_privacy::Reader::Unknown,
            limited: false,
        };
        let entries = vec![ScopedArtifactsEntry {
            caller: agent_a.clone(),
            key: key.clone(),
            directory: Arc::downgrade(&dir),
            books: BookWatch::Scoped(Vec::new()),
            etag: "tag-a".into(),
            exact_digest: crate::tagged::ExactDigest([1u8; 16]),
            body: axum::body::Bytes::from_static(br#"{"artifacts":[{"title":"secret-a"}]}"#),
            cached_at_ms: 1000,
            ttl_ms: 5000,
            etag_ttl_ms: 60_000,
        }];
        let matches = |caller: &crate::tagged::Caller| {
            entries.iter().any(|entry| {
                entry.caller == *caller && entry.key == key && weak_arc_eq(&entry.directory, &dir)
            })
        };
        assert!(matches(&agent_a));
        assert!(!matches(&agent_b));
        assert!(!matches(&unknown));
    }
}
