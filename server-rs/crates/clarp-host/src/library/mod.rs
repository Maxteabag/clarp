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


mod actor_ops;
mod artifact_routes;
mod cache;
mod decision_routes;
mod pages;
mod wire_rows;

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests;

pub use actor_ops::{carry_out, settle};
pub(crate) use artifact_routes::{change, create, label_document, posted, report_history};
pub use cache::LibraryCache;
pub(crate) use cache::{
    ArtifactsCacheHint, ArtifactsCacheKey, BookWatch, cached_library_response,
    lookup_scoped_artifacts, parse_artifacts_cache_key, store_scoped_artifacts,
};
pub(crate) use decision_routes::{asked_of, decide, request};
pub(crate) use pages::shown;

use artifact_routes::{
    Params, create_artifact, get_artifact, list_artifacts, pinned_artifacts, post_artifact,
};
use cache::{
    CachedArtifactsEntry, CachedInboxEntry, CachedPinnedEntry, InboxCacheKey, InboxCursorError,
    PinnedCacheKey, books_match, evict_library_vec, lookup_owner_artifacts, select_artifacts,
    select_inbox_page, select_pinned, weak_arc_eq,
};
use decision_routes::{attention, create_decision, post_decision, updates_page};
use pages::{
    all_shown, hydrate_plan_row, hydrate_plans_for_selected, load_pages_for_selected,
    omit_plan_history, page_of, representation, spec_of,
};
use wire_rows::{
    LIBRARY_CACHE_MAX, LIBRARY_CACHE_MAX_BYTES, LIBRARY_CACHE_TOTAL_MAX_BYTES, PreparedArtifact,
    SCOPED_LIBRARY_CACHE_MAX, SCOPED_LIBRARY_CACHE_TOTAL_MAX_BYTES, WireArtifactSlice,
    WireArtifactsEnvelope, WireInboxEnvelope, artifact_is_listed, estimate_selected_json_bytes,
    library_ttl_for_selected,
};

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

