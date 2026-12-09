//! The janitors at the Host's edge: agents with a job of maintenance, as the apps read and
//! set them.
//!
//! The rules are the kernel's ([`clarp_kernel::janitors`]): what a Host offers, what a
//! janitor's job may be, and the book that is kept of them. Here is what is kept (the book,
//! with the fleet: each row of its tables a record of its own, so that a change of one
//! janitor or one run writes that and nothing else), who a janitor is (a member of the fleet
//! that is no agent of the roster: [`crate::fleet::Directory::janitors`]), the seven janitors
//! a Host installs for itself, and the routes, which answer as the Python Host's do
//! (`server/lib/janitor_http.py`): the same statuses, bodies and words.
//!
//! **What runs: a scheduled task, and the router.** A janitor whose job is a scheduled task
//! is turned on, and then runs when its schedule says: the runner here looks every two
//! seconds at what the book says is due ([`clarp_kernel::janitors::runs`]), hands a run to
//! the janitor's own mailbox as a message the Host sends by itself, and tells the book how
//! the turn stands. The janitor that finds whom a spoken message is for runs too, once for
//! each message, when it is on ([`crate::router`]). The Quota keeper looks when its look is
//! due, in this runner too ([`crate::quota_keeper`]). Every job of
//! [`clarp_kernel::janitors::RUN_HERE`] runs; no other yet: turning such a
//! janitor on is refused in words, with the Python Host's word for a Host that cannot run
//! it (`janitor_runtime_unavailable`), and the janitors of the Host's own are installed
//! paused, where the Python Host starts three.

use std::sync::Arc;

use clarp_kernel::janitors::book::{Agent, Book, Effect, World};
use clarp_kernel::janitors::creation::Begun;
use clarp_kernel::janitors::{Refused, schedule};
use clarp_kernel::python;
use serde_json::{Value, json};

use crate::agent::Unavailable;
use crate::edge::App;
use crate::fleet::{Amend, Directory};
use crate::ids;

/// What this desk keeps, declared once (`kept.rs`: the registry walks it at every start).
pub(crate) const KEPT: &[crate::kept::Kind] = &[
    crate::kept::Kind::book(KIND, crate::kept::Key::Plain, crate::kept::fits::<Book>),
    crate::kept::Kind::book(
        "janitor-config",
        crate::kept::Key::Plain,
        crate::kept::fits::<clarp_kernel::janitors::book::Config>,
    ),
    crate::kept::Kind::book(
        "janitor-trigger",
        crate::kept::Key::Plain,
        crate::kept::fits::<clarp_kernel::janitors::book::Trigger>,
    ),
    crate::kept::Kind::book(
        "janitor-builtin",
        crate::kept::Key::Plain,
        crate::kept::fits::<String>,
    ),
    crate::kept::Kind::book(
        "janitor-run",
        crate::kept::Key::Plain,
        crate::kept::fits::<clarp_kernel::janitors::runs::Run>,
    ),
    crate::kept::Kind::book(
        "janitor-progress",
        crate::kept::Key::Plain,
        crate::kept::fits::<clarp_kernel::janitors::runs::Progress>,
    ),
    crate::kept::Kind::book(
        "janitor-creation",
        crate::kept::Key::Plain,
        crate::kept::fits::<clarp_kernel::janitors::creation::Creation>,
    ),
    crate::kept::Kind::book(
        "janitor-alert",
        crate::kept::Key::Plain,
        crate::kept::fits::<clarp_kernel::artifacts::Artifact>,
    ),
];

/// The kind of thing the janitors' book is, among what is left with the fleet: what is left
/// of it once its tables are kept apart.
const KIND: &str = "janitors";
const ALL: &str = "all";
/// The book's tables, each a kind of its own with one record a row: a run of a janitor, or
/// one change of one, writes what changed of it and nothing of the rest. A book kept whole
/// before is read, and kept apart at once.
const TABLES: [(&str, &str); 7] = [
    ("configs", "janitor-config"),
    ("triggers", "janitor-trigger"),
    ("builtins", "janitor-builtin"),
    ("runs", "janitor-run"),
    ("progress", "janitor-progress"),
    ("creations", "janitor-creation"),
    ("alerts", "janitor-alert"),
];

/// A record written with a change of the book, by a desk that keeps its own beside it.
pub(crate) type Row = (&'static str, String, Vec<u8>);
/// A record let go with a change of the book.
pub(crate) type Gone = (&'static str, String);

/// What one change of the book writes: each row of a table that is new or changed, each
/// that went, and what is left of the book where that changed. `before`: nothing, where all
/// of it is written.
fn written(before: Option<&Book>, after: &Book) -> (Vec<Row>, Vec<Gone>) {
    let as_value = |book: &Book| serde_json::to_value(book).unwrap_or(Value::Null);
    let mut after = as_value(after);
    let mut before = before.map(as_value).unwrap_or(Value::Null);
    let (mut rows, mut gone) = (Vec::new(), Vec::new());
    for (table, kind) in TABLES {
        let table_of = |book: &mut Value| {
            let fields = book.as_object_mut();
            fields
                .and_then(|fields| fields.remove(table))
                .unwrap_or(Value::Null)
        };
        let (now, was) = (table_of(&mut after), table_of(&mut before));
        let (now, was) = (
            now.as_object().cloned().unwrap_or_default(),
            was.as_object().cloned().unwrap_or_default(),
        );
        for (key, row) in &now {
            if was.get(key) != Some(row) {
                rows.push((
                    kind,
                    key.clone(),
                    serde_json::to_vec(row).unwrap_or_default(),
                ));
            }
        }
        let went = was.keys().filter(|key| !now.contains_key(*key));
        gone.extend(went.map(|key| (kind, key.clone())));
    }
    if after != before {
        rows.push((
            KIND,
            ALL.to_string(),
            serde_json::to_vec(&after).unwrap_or_default(),
        ));
    }
    (rows, gone)
}

/// Keeps a change of the book, and what a desk keeps beside it, in one write. What reached the
/// owner of a janitor that fails is brought in line with the change first, and kept with it.
/// Kept, then shown: only once the write answered well does the owner see the change (what
/// the counts and lists read, the apps told, the badge moved); a write that fails tells
/// nobody anything, and what is shown stays what was kept.
async fn keep(
    app: &App,
    before: Option<&Book>,
    after: &mut Book,
    (mut rows, mut gone): (Vec<Row>, Vec<Gone>),
) -> Result<(), Unavailable> {
    let raised = after.reconcile_attention(&Around::new(app), app.clock.now_ms());
    let moved = before.is_none_or(|before| before.alerts != after.alerts);
    let (book, went) = written(before, after);
    rows.extend(book);
    gone.extend(went);
    let after = &*after;
    kept_then_shown(app.fleet.change_together(rows, gone), || {
        app.janitors
            .changes
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        app.janitors.mirror(after);
        app.janitors.wake();
        if raised > 0 {
            // The apps read the janitors again, as the Python Host tells them.
            let told = json!({ "type": "agent-roster", "kind": "janitor-attention" });
            app.hub.publish(told, app.clock.now_ms());
        }
        if moved {
            app.hub.badge_moved();
        }
    })
    .await
}

/// Waits for a write, and only once it answered well does what shows it.
async fn kept_then_shown<E>(
    written: impl std::future::Future<Output = Result<(), E>>,
    shown: impl FnOnce(),
) -> Result<(), E> {
    written.await?;
    shown();
    Ok(())
}
/// What a schedule is taken to be apart when it cannot be read: a day.
const A_DAY_S: i64 = 86_400;
/// The tool a janitor of the Host's own runs on where its job recommends one this Host
/// has not.
const OWN_TOOL: &str = "codex";

/// Who a run's turn is from, as the apps file it: the Host itself, for a janitor.
const FROM_A_JANITOR: &str = "janitor";

/// The janitors of this Host. `None` until the book was read where it is kept.
#[derive(Default)]
pub struct Desk {
    book: tokio::sync::Mutex<Option<Book>>,
    /// How often the book was kept since the Host started: whoever arms itself on the book
    /// (the Quota keeper) sees by it that the book changed since.
    changes: std::sync::atomic::AtomicU64,
    /// The janitors' jobs and what reached their owners, as the book last kept them: read by
    /// what counts and lists for the owner without waiting for the book.
    attention: std::sync::RwLock<Book>,
    /// Wakes the janitor runner when configuration, triggers, or keeper deadlines change.
    wake: tokio::sync::Notify,
}

/// What the book asks of the Host around it: the fleet as it stands, the machine's zones,
/// the pictures the Host ships.
pub(crate) struct Around<'a> {
    app: &'a App,
    directory: Arc<Directory>,
}

impl<'a> Around<'a> {
    fn new(app: &'a App) -> Self {
        Self {
            app,
            directory: app.fleet.directory(),
        }
    }
}

impl World for Around<'_> {
    fn agent(&self, key: &str) -> Option<Agent> {
        let member = self.directory.anyone(key)?;
        let record = &member.record;
        let status = member.agent.view().status.clone();
        Some(Agent {
            agent_id: record.agent_id.clone(),
            session: record.session.clone(),
            name: record.persona.clone(),
            backend: record.backend.clone(),
            model: record.model.clone(),
            effort: record.effort.clone(),
            is_janitor: record.is_janitor,
            archived: record.archived_at_ms.is_some(),
            busy: status.live.is_some() || !status.waiting.is_empty(),
            bound: record.bound(),
        })
    }

    fn zone(&self, name: &str) -> bool {
        schedule::zone(name).is_some()
    }

    fn draw(&mut self) -> String {
        format!("attachment-{}", ids::hex(16))
    }

    fn backend(&self, name: &str) -> bool {
        clarp_backend::by_id(name).is_some()
    }

    fn model(&self, _backend: &str, _model: &str) -> bool {
        // This Host keeps no catalogue of models: a model is set by its name, and the tool
        // says at the next turn when it has none of that name.
        true
    }

    fn policy_model_error(&self, backend: &str, model: &str) -> Option<String> {
        self.app.models.policy_model_error(backend, model)
    }

    fn efforts(&self, backend: &str) -> Vec<String> {
        let efforts = clarp_backend::efforts(backend).iter();
        efforts.map(|effort| (*effort).to_string()).collect()
    }

    fn base_interval(&self, expression: &str, zone: &str, now_ms: i64) -> i64 {
        schedule::base_interval(expression, zone, now_ms).unwrap_or(A_DAY_S)
    }

    fn next_run(&self, expression: &str, zone: &str, from_ms: i64) -> Option<i64> {
        schedule::next_run(expression, zone, from_ms).ok().flatten()
    }

    fn directory(&self, path: &str) -> String {
        let home = std::env::var("HOME").unwrap_or_else(|_| "/".to_string());
        let named = python::strip(path);
        let named = match named.strip_prefix("~/") {
            Some(rest) => format!("{home}/{rest}"),
            None if named == "~" => home.clone(),
            None => named.to_string(),
        };
        let there = !named.is_empty() && std::path::Path::new(&named).is_dir();
        if there { named } else { home }
    }

    fn drawn(&mut self) -> String {
        ids::hex(6)
    }

    fn face(&self, file: &str) -> String {
        self.app.faces.janitor(file)
    }
}

impl Desk {
    /// How often the book was kept since the Host started.
    pub(crate) fn changes(&self) -> u64 {
        self.changes.load(std::sync::atomic::Ordering::SeqCst)
    }

    /// Wakes the janitor runner so it recomputes due work without waiting for the idle timer.
    pub(crate) fn wake(&self) {
        self.wake.notify_one();
    }

    /// The book, read where it is kept the first time it is asked for.
    async fn held(
        &self,
        app: &App,
    ) -> Result<tokio::sync::MutexGuard<'_, Option<Book>>, Unavailable> {
        let mut held = self.book.lock().await;
        if held.is_none() {
            // The book's own document, through the loader: one that is not the book's is set
            // aside first, and the book starts from its tables (`kept.rs`).
            let kept = app.fleet.kept_book(KIND, ALL.to_string()).await?;
            let mut whole: Value = kept
                .and_then(|kept| serde_json::from_slice(&kept).ok())
                .filter(Value::is_object)
                .unwrap_or_else(|| json!({}));
            let filled = |table: &str, whole: &Value| {
                whole[table]
                    .as_object()
                    .is_some_and(|rows| !rows.is_empty())
            };
            let kept_whole = TABLES.iter().any(|(table, _)| filled(table, &whole));
            // Each row alone: one that is not its table's is carried through, left out of the
            // book and kept as it came (the book's writes touch only rows it holds, and delete
            // none it does not), counted and said once (`kept.rs`).
            for (table, kind) in TABLES {
                for (key, row) in app.fleet.kept_all(kind).await? {
                    let alone = serde_json::from_slice::<Value>(&row).ok().filter(|row| {
                        let mut book = json!({});
                        book[table] = json!({ key.as_str(): row });
                        serde_json::from_value::<Book>(book).is_ok()
                    });
                    match alone {
                        Some(row) => whole[table][key] = row,
                        None => app.fleet.leave_out(kind, &key),
                    }
                }
            }
            let mut book: Book = serde_json::from_value(whole).unwrap_or_default();
            if kept_whole {
                keep(app, None, &mut book, Default::default()).await?;
            }
            self.mirror(&book);
            *held = Some(book);
        }
        Ok(held)
    }

    /// Hold the same ownership fence as a configure/pause while the checker publishes.
    pub(crate) async fn label_document(
        &self,
        app: &App,
        run: &str,
        member: &crate::fleet::Member,
        doc: &Value,
    ) -> Result<bool, Unavailable> {
        let held = self.held(app).await?;
        if !held
            .as_ref()
            .is_some_and(|b| b.is_current(run, &Around::new(app), app.clock.now_ms()))
        {
            return Ok(false);
        }
        crate::library::label_document(member, doc)
            .await
            .map_err(|_| Unavailable::new("label report could not be saved".into()))?;
        Ok(true)
    }

    /// Keeps what the owner is shown of the janitors as the book has it now.
    fn mirror(&self, book: &Book) {
        if let Ok(mut shown) = self.attention.write() {
            shown.configs.clone_from(&book.configs);
            shown.alerts.clone_from(&book.alerts);
        }
    }

    /// What reached the owner of janitors that failed again and again and waits for them, as
    /// `GET /attention` lists it among its `janitor_items` (`attention.rs`).
    pub(crate) fn pending(&self, app: &App, include_archived: bool) -> Vec<Value> {
        let shown = self.attention.read();
        let shown = shown.as_deref().ok();
        shown.map_or_else(Vec::new, |book| {
            book.pending_attention(&Around::new(app), include_archived)
        })
    }

    /// One such item, by its id, whatever became of it.
    pub(crate) fn alert(&self, artifact_id: &str) -> Option<clarp_kernel::artifacts::Artifact> {
        let shown = self.attention.read().ok()?;
        shown.alerts.get(artifact_id).cloned()
    }

    /// The owner archives such an item, or shows it again, or discards it: by the artifacts'
    /// own rules, in a write of the book. `None`: the book has no such item.
    pub(crate) async fn put_away(
        &self,
        app: &App,
        artifact_id: &str,
        archived: Option<bool>,
        expected_updated_at: i64,
    ) -> Result<
        Option<Result<(clarp_kernel::artifacts::Artifact, bool), clarp_kernel::artifacts::Refused>>,
        Unavailable,
    > {
        self.update(app, |book, _, now_ms| {
            let current = book.alerts.get(artifact_id)?;
            let done = match archived {
                Some(archived) => clarp_kernel::artifacts::archived(
                    current,
                    archived,
                    expected_updated_at,
                    now_ms,
                ),
                None => clarp_kernel::artifacts::discarded(current, expected_updated_at, now_ms),
            };
            if let Ok((changed, true)) = &done {
                book.alerts.insert(artifact_id.to_string(), changed.clone());
            }
            Some(done)
        })
        .await
        .map(|(done, _)| done)
    }

    /// One reading of the book. Nothing is kept, and nothing of it is copied.
    pub(crate) async fn read<T>(
        &self,
        app: &App,
        read: impl FnOnce(&Book, &Around<'_>, i64) -> T,
    ) -> Result<T, Unavailable> {
        let held = self.held(app).await?;
        let Some(book) = held.as_ref() else {
            return Err(Unavailable::new(
                "the janitors' book could not be read".to_string(),
            ));
        };
        Ok(read(book, &Around::new(app), app.clock.now_ms()))
    }

    /// One change of the book and of the agents it is about: the book is kept, then what
    /// has to become of an agent is done, and the janitor is read as it then is. Nobody
    /// else reads or changes the book meanwhile.
    pub(crate) async fn change(
        &self,
        app: &App,
        key: &str,
        change: impl FnOnce(&mut Book, &mut Around<'_>, i64) -> Result<Vec<Effect>, Refused>,
    ) -> Result<Result<Value, Refused>, Unavailable> {
        let mut held = self.held(app).await?;
        let Some(book) = held.as_mut() else {
            return Err(Unavailable::new(
                "the janitors' book could not be read".to_string(),
            ));
        };
        let now_ms = app.clock.now_ms();
        let before = book.clone();
        let effects = match change(book, &mut Around::new(app), now_ms) {
            Ok(effects) => effects,
            Err(refused) => {
                *book = before;
                return Ok(Err(refused));
            }
        };
        if *book != before {
            keep(app, Some(&before), book, Default::default()).await?;
        }
        for effect in effects {
            let (agent_id, amend) = match effect {
                Effect::Convert { agent_id } => (agent_id, Amend::Janitor(true)),
                Effect::PutAway { agent_id } => (agent_id, Amend::Archive(true)),
                Effect::Release { agent_id } => (agent_id, Amend::Janitor(false)),
                Effect::Tune {
                    agent_id,
                    backend,
                    model,
                    effort,
                } => {
                    // Its tool first, then the model and the effort that go with it.
                    if let Some(backend) = backend {
                        let tool = Amend::Tool(backend);
                        let amended = app.fleet.amend_any(agent_id.clone(), tool).await?;
                        not_amended(app, amended);
                    }
                    (agent_id, Amend::Tune { model, effort })
                }
            };
            let amended = app.fleet.amend_any(agent_id, amend).await?;
            not_amended(app, amended);
        }
        // A run the change cut off may not go on: its turn is taken back.
        let was_out = before.runs.values().filter(|run| run.out());
        let cut_off = was_out.filter(|run| book.runs.get(&run.run_id).is_none_or(|run| !run.out()));
        for run in cut_off {
            take_back(app, &run.agent_id, &run.run_id).await;
        }
        Ok(book.shown(key, &Around::new(app), now_ms))
    }

    /// A request for a janitor that is made as a new agent, at its first asking or any
    /// later one: where it stands, with a session kept for its agent.
    async fn begin(
        &self,
        app: &App,
        request_id: &Value,
        payload: &Value,
    ) -> Result<Result<Begun, Refused>, Unavailable> {
        let mut held = self.held(app).await?;
        let Some(book) = held.as_mut() else {
            return Err(Unavailable::new(
                "the janitors' book could not be read".to_string(),
            ));
        };
        let before = book.clone();
        let now_ms = app.clock.now_ms();
        let begun = book.begin_creation(request_id, payload, &mut Around::new(app), now_ms);
        if *book != before {
            keep(app, Some(&before), book, Default::default()).await?;
        }
        Ok(begun)
    }

    /// One look at the book, or one change of it, by another desk of the Host that keeps
    /// its runs here: the router of spoken messages, whose every message is routed in a
    /// run of its janitor. Kept when it changed anything.
    pub(crate) async fn with<T>(
        &self,
        app: &App,
        change: impl FnOnce(&mut Book, &dyn World, i64) -> T,
    ) -> Result<T, Unavailable> {
        let changed = self.update(app, |book, around, now_ms| change(book, around, now_ms));
        Ok(changed.await?.0)
    }

    /// One change of the book by a desk of the Host that keeps records of its own beside
    /// it: what the change answers, with the records to write and to let go, which are kept
    /// in the same write as the book. Nobody else reads or changes the book meanwhile.
    pub(crate) async fn with_kept<T>(
        &self,
        app: &App,
        change: impl FnOnce(&mut Book, &dyn World, i64) -> (T, Vec<Row>, Vec<Gone>),
    ) -> Result<T, Unavailable> {
        let mut held = self.held(app).await?;
        let Some(book) = held.as_mut() else {
            return Err(Unavailable::new(
                "the janitors' book could not be read".to_string(),
            ));
        };
        let before = book.clone();
        let (done, rows, gone) = change(book, &Around::new(app), app.clock.now_ms());
        if *book != before || !rows.is_empty() || !gone.is_empty() {
            keep(app, Some(&before), book, (rows, gone)).await?;
        }
        Ok(done)
    }

    /// One change of the book by the Host itself, kept when it changed anything. Answers
    /// what the change answered, and whether anything changed.
    async fn update<T>(
        &self,
        app: &App,
        change: impl FnOnce(&mut Book, &Around<'_>, i64) -> T,
    ) -> Result<(T, bool), Unavailable> {
        let mut held = self.held(app).await?;
        let Some(book) = held.as_mut() else {
            return Err(Unavailable::new(
                "the janitors' book could not be read".to_string(),
            ));
        };
        let before = book.clone();
        let done = change(book, &Around::new(app), app.clock.now_ms());
        let changed = *book != before;
        if changed {
            keep(app, Some(&before), book, Default::default()).await?;
        }
        Ok((done, changed))
    }
}


mod routes;
mod runner;
#[cfg(test)]
mod tests;

pub(crate) use routes::{asked, changed, tool_can_change};
pub use routes::{install, jobs, routes};
pub use runner::run;
use runner::{not_amended, take_back};
