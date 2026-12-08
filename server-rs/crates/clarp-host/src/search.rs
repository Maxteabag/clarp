//! Message search (issue 803): `GET /search` and `clarp-admin search` over the conversations
//! the caller may read, from an index kept as the agents' rows change.
//!
//! The index is `search.db` beside the fleet's file. One thread of its own writes it
//! ([`Desk`]); each search reads it on a read-only connection of its own. Nothing an agent
//! writes waits for it: no agent's append and no fsync of an agent's log touches it. What
//! changed is read off the hub, which says `transcript-updated` with the conversation's head;
//! the indexer then asks the agent for the rows that changed since the revision it holds, the
//! same page an app asks for on that event (`after`), and keeps them. The rows are read through
//! the actor, not from its file, so they are the rows `/log` serves: the same ids, the same
//! text, the same view, the same beginning.
//!
//! History from before is read in the background once the Host is up: one page at a time, at
//! most one every [`PACE`], and of an agent while it has no turn running and nothing waiting
//! that could run (a queue a Stop holds runs nothing), so a working agent's thread is kept
//! from its work as little as can be and the disk never sees a burst (on 25 Nov 2026 a
//! laptop's evening stalls were filesystem-wide fsyncs). An agent that works on and on (a long
//! turn, or turns back to back) is read all the same once it has worked [`BUSY_AFTER`], one
//! page a minute ([`SLOW_EVERY`]), less than an app scrolling its chat; so `partial` ends. On
//! 26 Nov 2026 it never did on a laptop: five agents whose queue a Stop held never counted as
//! resting. A search meanwhile answers what is indexed and says `partial`. Where each agent stands is kept with
//! its rows, so a restart resumes; an index found damaged is thrown away and read anew.
//!
//! Who may read what is decided when a search is made, not when a row is kept: only agents in
//! the fleet now, here and not moved away, and whose words the reader may read
//! (`bound_privacy`) are searched. So a removed agent, a moved one or a bound agent withheld
//! from the reader is never matched, counted or shown. A removed or moved agent's rows leave
//! the index when the indexer next looks it over: at the roster change that removal or move
//! tells, or at the next start; until then they are kept and never searched.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, PoisonError, mpsc};
use std::time::Duration;

use axum::Json;
use axum::extract::{Extension, Query, State};
use axum::http::{HeaderMap, StatusCode};
use clarp_actor::conversation::{Page, Versioned, Which};
use clarp_kernel::conversation::{Entry, Notice};
use clarp_speech::markup;
use clarp_store_sqlite::search::{
    Asked, BatchEntry, Found, Mark, Matched, Row, SearchError, SearchIndex, SearchReader, Whole,
};
use serde::Deserialize;
use serde_json::{Value, json};
use tokio::sync::{Semaphore, broadcast, oneshot};
use tokio::time::Instant;

use crate::bound_privacy::{Reader, Withheld};
use crate::edge::{ApiError, App, Principal};
use crate::fleet::Member;
use crate::wire;

/// The file of the index, in the Host's data folder.
pub const SEARCH_DB: &str = "search.db";
/// How many rows one read of an agent asks for.
const PAGE: usize = 200;
/// The least time between two reads of one agent's changes: a reply that grows is told a few
/// times a second, and is kept once it has settled.
const EVERY: Duration = Duration::from_secs(2);
/// The least time between two pages of history read in the background.
const PACE: Duration = Duration::from_millis(250);
/// The pause after a read of an agent's changes.
const BREATH: Duration = Duration::from_millis(50);
/// How long after the Host is up the index begins: what a start does first comes first.
const AFTER_START: Duration = Duration::from_secs(5);
/// How many hits a page has when the caller does not say.
const LIMIT: usize = 20;
/// How many searches read at once.
const READERS: usize = 4;
/// Maximum warm read-only connections kept pooled between searches.
const POOLED_READERS: usize = 2;
/// How long after its last command the search writer waits before shrinking its SQLite cache.
const WRITER_IDLE_SHRINK: Duration = Duration::from_secs(30);
/// How long an agent with history to read may work before it is read while it works.
const BUSY_AFTER: Duration = Duration::from_secs(10 * 60);
/// How often an agent that works is read then: one page a minute.
const SLOW_EVERY: Duration = Duration::from_secs(60);
/// A page read slower than this skips the agent's next minute: a slow disk never adds to a
/// working agent's held time.
const SLOW_READ: Duration = Duration::from_millis(500);
/// Maximum UTF-8 byte length indexed per individual message row so gigantic pasted logs or tool
/// dumps cannot bloat `search.db`'s FTS5 inverted index.
const MAX_INDEXED_TEXT_BYTES: usize = 32 * 1024;

// ---- the index's own thread ------------------------------------------------------------------

type Answer<T> = oneshot::Sender<Result<T, SearchError>>;

enum Command {
    Marks(Answer<HashMap<String, Mark>>),
    Apply {
        agent_id: String,
        rows: Vec<Row>,
        mark: Mark,
        answer: Answer<()>,
    },
    Forget {
        agent_id: String,
        answer: Answer<()>,
    },
    /// One-time background migration of a legacy `auto_vacuum = NONE` index to `INCREMENTAL`.
    MigrateLegacyAutoVacuum(Answer<bool>),
    /// Periodic off-boot WAL truncation checkpoint, incremental vacuum, and `PRAGMA shrink_memory`.
    Maintain(Answer<()>),
    /// A reader found the file damaged: it is thrown away and made anew.
    Discard,
}

/// Pooled warm read-only SQLite connections to `search.db`, cleared whenever the index is rebuilt.
#[derive(Default)]
struct ReaderPool {
    readers: Mutex<Vec<SearchReader>>,
    generation: AtomicU64,
}

impl ReaderPool {
    fn take(&self) -> (u64, Option<SearchReader>) {
        let epoch = self.generation.load(Ordering::Acquire);
        let reader = self
            .readers
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .pop();
        (epoch, reader)
    }

    fn put(&self, epoch: u64, reader: SearchReader) {
        if self.generation.load(Ordering::Acquire) != epoch {
            return;
        }
        reader.shrink_memory();
        let mut guard = self.readers.lock().unwrap_or_else(PoisonError::into_inner);
        if self.generation.load(Ordering::Acquire) == epoch && guard.len() < POOLED_READERS {
            guard.push(reader);
        }
    }

    fn invalidate(&self) {
        self.generation.fetch_add(1, Ordering::AcqRel);
        self.readers
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clear();
    }

    fn shrink_all(&self) {
        let guard = self.readers.lock().unwrap_or_else(PoisonError::into_inner);
        for reader in guard.iter() {
            reader.shrink_memory();
        }
    }
}

struct PendingApply {
    agent_id: String,
    rows: Vec<Row>,
    mark: Mark,
    answer: Answer<()>,
}

/// The way to the index: its writer's thread, and the file searches read.
pub struct Desk {
    tx: Option<mpsc::Sender<Command>>,
    path: PathBuf,
    readers: Arc<Semaphore>,
    pool: Arc<ReaderPool>,
}

impl Desk {
    pub fn new(path: PathBuf) -> Self {
        Self::start(path, None)
    }

    /// The index at `path`, where it was at `former` before: that one is thrown away once the
    /// index at `path` has opened, and the history is read into the new one.
    pub fn replacing(path: PathBuf, former: PathBuf) -> Self {
        Self::start(path, Some(former))
    }

    /// Disabled search desk used when `[modules] search = false`: spawns no writer thread and
    /// never opens or creates `search.db` on disk.
    pub fn disabled(path: PathBuf) -> Self {
        Self {
            tx: None,
            path,
            readers: Arc::new(Semaphore::new(READERS)),
            pool: Arc::new(ReaderPool::default()),
        }
    }

    fn start(path: PathBuf, former: Option<PathBuf>) -> Self {
        let (tx, rx) = mpsc::channel::<Command>();
        let at = path.clone();
        let pool = Arc::new(ReaderPool::default());
        let writer_pool = pool.clone();
        let spawned = std::thread::Builder::new()
            .name("search-index".to_string())
            .spawn(move || Writer::new(at, former, writer_pool).serve(&rx));
        if let Err(why) = spawned {
            eprintln!("clarp-host: the search index has no thread: {why}");
        }
        Self {
            tx: Some(tx),
            path,
            readers: Arc::new(Semaphore::new(READERS)),
            pool,
        }
    }

    async fn ask<T>(&self, make: impl FnOnce(Answer<T>) -> Command) -> Result<T, SearchError> {
        let Some(tx) = self.tx.as_ref() else {
            return Err(SearchError::Storage(
                "message search is disabled".to_string(),
            ));
        };
        let (answer, reply) = oneshot::channel();
        tx.send(make(answer))
            .map_err(|_| SearchError::Storage("the search index is closed".to_string()))?;
        reply
            .await
            .map_err(|_| SearchError::Storage("the search index did not answer".to_string()))?
    }

    async fn marks(&self) -> Result<HashMap<String, Mark>, SearchError> {
        self.ask(Command::Marks).await
    }

    async fn apply(&self, agent_id: &str, rows: Vec<Row>, mark: Mark) -> Result<(), SearchError> {
        let agent_id = agent_id.to_string();
        self.ask(|answer| Command::Apply {
            agent_id,
            rows,
            mark,
            answer,
        })
        .await
    }

    async fn forget(&self, agent_id: &str) -> Result<(), SearchError> {
        let agent_id = agent_id.to_string();
        self.ask(|answer| Command::Forget { agent_id, answer })
            .await
    }

    async fn migrate_legacy_auto_vacuum(&self) -> Result<bool, SearchError> {
        self.ask(Command::MigrateLegacyAutoVacuum).await
    }

    /// Runs bounded storage maintenance (WAL truncation checkpoint, incremental vacuum,
    /// and `PRAGMA shrink_memory`) on `search.db` and any pooled readers without opening the
    /// database when search is disabled or unopened.
    pub(crate) async fn maintain(&self) -> Result<(), SearchError> {
        if self.tx.is_none() {
            return Ok(());
        }
        self.pool.shrink_all();
        self.ask(Command::Maintain).await
    }

    /// A search, on a read-only connection of its own, off the runtime.
    async fn search(
        &self,
        words: String,
        agents: Vec<String>,
        limit: usize,
        before: Option<String>,
        whole: Whole,
    ) -> Result<Found, SearchError> {
        let Some(tx) = self.tx.as_ref() else {
            return Ok(Found::default());
        };
        let _turn = self
            .readers
            .clone()
            .acquire_owned()
            .await
            .map_err(|_| SearchError::Storage("the search index is closed".to_string()))?;
        let path = self.path.clone();
        let pool = self.pool.clone();
        let found = tokio::task::spawn_blocking(move || {
            let (epoch, cached) = pool.take();
            let reader = match cached {
                Some(reader) => reader,
                None => {
                    // Before the writer has made the file there is nothing yet: everything is to come.
                    let Some(opened) = SearchReader::open(&path)? else {
                        return Ok(Found {
                            partial: true,
                            ..Found::default()
                        });
                    };
                    opened
                }
            };
            let result = reader.search(Asked {
                words: &words,
                agents: &agents,
                limit,
                before: before.as_deref(),
                whole,
            });
            match &result {
                Ok(_) => pool.put(epoch, reader),
                Err(SearchError::Broken(_)) => pool.invalidate(),
                Err(_) => {}
            }
            result
        })
        .await
        .map_err(|why| SearchError::Storage(why.to_string()))?;
        if matches!(found, Err(SearchError::Broken(_))) {
            let _ = tx.send(Command::Discard);
        }
        found
    }
}

/// The index's one writer. A file that is damaged is thrown away and made anew; the next
/// answer to the indexer says so once ([`SearchError::Broken`]), so it reads everything again.
struct Writer {
    path: PathBuf,
    index: Option<SearchIndex>,
    began_anew: bool,
    pool: Arc<ReaderPool>,
}

impl Writer {
    fn new(path: PathBuf, former: Option<PathBuf>, pool: Arc<ReaderPool>) -> Self {
        let mut writer = Self {
            path,
            index: None,
            began_anew: false,
            pool,
        };
        // Made at once, so a search finds a file to read from the start.
        let opened = writer.index().is_ok();
        if let Some(former) = former.filter(|former| opened && *former != writer.path)
            && former.exists()
        {
            clarp_store_sqlite::search::discard(&former);
            eprintln!(
                "clarp-host: the search index moved to {}; it is read in anew",
                writer.path.display()
            );
        }
        writer
    }

    fn index(&mut self) -> Result<&mut SearchIndex, SearchError> {
        if self.index.is_none() {
            let (index, anew) = SearchIndex::open(&self.path)?;
            if anew {
                self.pool.invalidate();
            }
            self.began_anew |= anew;
            self.index = Some(index);
        }
        self.index
            .as_mut()
            .ok_or_else(|| SearchError::Storage("the search index did not open".to_string()))
    }

    fn discard(&mut self, why: &str) {
        eprintln!("clarp-host: the search index is made anew: {why}");
        self.index = None;
        self.pool.invalidate();
        clarp_store_sqlite::search::discard(&self.path);
        self.began_anew = true;
    }

    /// What one command answers, with what a damaged file means for it.
    fn done<T>(&mut self, done: Result<T, SearchError>) -> Result<T, SearchError> {
        if let Err(SearchError::Broken(why)) = &done {
            let why = why.clone();
            self.discard(&why);
        }
        if std::mem::take(&mut self.began_anew) {
            let _ = self.index();
            return Err(SearchError::Broken("the index was made anew".to_string()));
        }
        done
    }

    fn serve(mut self, rx: &mpsc::Receiver<Command>) {
        let mut pending: Option<Command> = None;
        let mut batches_since_maintain: u32 = 0;
        let mut dirty_since_shrink = true;
        loop {
            let command = match pending.take() {
                Some(cmd) => cmd,
                None if dirty_since_shrink => match rx.recv_timeout(WRITER_IDLE_SHRINK) {
                    Ok(cmd) => cmd,
                    Err(mpsc::RecvTimeoutError::Timeout) => {
                        if let Some(index) = self.index.as_ref() {
                            index.shrink_memory();
                        }
                        dirty_since_shrink = false;
                        continue;
                    }
                    Err(mpsc::RecvTimeoutError::Disconnected) => return,
                },
                None => match rx.recv() {
                    Ok(cmd) => cmd,
                    Err(_) => return,
                },
            };
            match command {
                Command::Marks(answer) => {
                    let done = self.index().and_then(|index| index.marks());
                    let _ = answer.send(self.done(done));
                    dirty_since_shrink = true;
                }
                Command::Apply {
                    agent_id,
                    rows,
                    mark,
                    answer,
                } => {
                    let mut batch = vec![PendingApply {
                        agent_id,
                        rows,
                        mark,
                        answer,
                    }];
                    while batch.len() < 16 {
                        match rx.try_recv() {
                            Ok(Command::Apply {
                                agent_id,
                                rows,
                                mark,
                                answer,
                            }) => batch.push(PendingApply {
                                agent_id,
                                rows,
                                mark,
                                answer,
                            }),
                            Ok(other) => {
                                pending = Some(other);
                                break;
                            }
                            Err(_) => break,
                        }
                    }
                    let done = self.index().and_then(|index| {
                        let refs: Vec<BatchEntry<'_>> = batch
                            .iter()
                            .map(|item| (item.agent_id.as_str(), item.rows.as_slice(), &item.mark))
                            .collect();
                        index.apply_batch(&refs)
                    });
                    let result = self.done(done);
                    for item in batch {
                        let _ = item.answer.send(result.clone());
                    }
                    dirty_since_shrink = true;
                    batches_since_maintain = batches_since_maintain.saturating_add(1);
                    if batches_since_maintain >= 100 {
                        batches_since_maintain = 0;
                        if let Some(index) = self.index.as_mut() {
                            let _ = index.maintain();
                            dirty_since_shrink = false;
                        }
                    }
                }
                Command::Forget { agent_id, answer } => {
                    let done = self.index().and_then(|index| index.forget(&agent_id));
                    let _ = answer.send(self.done(done));
                    dirty_since_shrink = true;
                }
                Command::MigrateLegacyAutoVacuum(answer) => {
                    let done = self
                        .index()
                        .and_then(SearchIndex::migrate_legacy_auto_vacuum);
                    if matches!(done, Ok(true)) {
                        self.pool.invalidate();
                    }
                    let _ = answer.send(self.done(done));
                    dirty_since_shrink = true;
                }
                Command::Maintain(answer) => {
                    let done = match self.index.as_mut() {
                        Some(index) => {
                            batches_since_maintain = 0;
                            dirty_since_shrink = false;
                            index.compact()
                        }
                        None => Ok(()),
                    };
                    let _ = answer.send(self.done(done));
                }
                Command::Discard => {
                    self.discard("a search found it damaged");
                    if let Err(error) = self.index() {
                        drop(error);
                    }
                    dirty_since_shrink = true;
                }
            }
        }
    }
}

// ---- keeping it ------------------------------------------------------------------------------

/// Starts keeping the index, once the Host is up. Never awaited by the start.
pub fn run(app: &App) {
    if !app.config.modules.search_enabled() {
        return;
    }
    let app = app.clone();
    tokio::spawn(async move {
        let events = app.hub.subscribe(None).1;
        app.start.reached(crate::start::Stage::Started).await;
        tokio::time::sleep(AFTER_START).await;
        Indexer::new(app).keep(events).await;
    });
}

struct Indexer {
    app: App,
    /// Where each agent the index holds stands, as the index has it.
    marks: HashMap<String, Mark>,
    /// The index's marks are to be read again (at the start, and after it began anew).
    reread: bool,
    /// The agents whose changes are to be read, and from when.
    due: BTreeMap<String, Instant>,
    /// When each agent's changes were last read.
    read_at: HashMap<String, Instant>,
    /// The agents the index holds nothing of yet: their newest page is read first, as history.
    unread: HashSet<String>,
    /// The agents whose history could not be read: tried again after their next change.
    stalled: HashSet<String>,
    /// The roster changed since the index was last looked over: many changes, one look.
    roster_changed: bool,
    /// When the last page of history was read.
    paced_from: Option<Instant>,
    /// When each agent with history to read was first found working.
    busy_since: HashMap<String, Instant>,
    /// When each working agent's last page was read, or its minute skipped.
    slow_at: HashMap<String, Instant>,
    /// How long each agent's last page of history took to read.
    took: HashMap<String, Duration>,
    /// [`BUSY_AFTER`] and [`SLOW_EVERY`], or what the Host's tests set.
    busy_after: Duration,
    slow_every: Duration,
    /// Whether the one-time background legacy `auto_vacuum` migration check has run this boot.
    legacy_vacuum_checked: bool,
}

/// What history is to be read: an agent's page now (and whether it works, so is read at the
/// slow rate), and when one is next due otherwise.
#[derive(Default)]
struct Next {
    now: Option<(String, bool)>,
    later: Option<Instant>,
}

/// A wait the Host's tests shorten (`CLARP_SEARCH_BUSY_MS`, `CLARP_SEARCH_SLOW_MS`); no owner's
/// setting.
fn waited(name: &str, otherwise: Duration) -> Duration {
    std::env::var(name)
        .ok()
        .and_then(|said| said.trim().parse::<u64>().ok())
        .filter(|ms| *ms > 0)
        .map_or(otherwise, Duration::from_millis)
}

impl Indexer {
    fn new(app: App) -> Self {
        Self {
            app,
            marks: HashMap::new(),
            reread: true,
            due: BTreeMap::new(),
            read_at: HashMap::new(),
            unread: HashSet::new(),
            stalled: HashSet::new(),
            roster_changed: true,
            paced_from: None,
            busy_since: HashMap::new(),
            slow_at: HashMap::new(),
            took: HashMap::new(),
            busy_after: waited("CLARP_SEARCH_BUSY_MS", BUSY_AFTER),
            slow_every: waited("CLARP_SEARCH_SLOW_MS", SLOW_EVERY),
            legacy_vacuum_checked: false,
        }
    }

    async fn keep(mut self, mut events: broadcast::Receiver<Arc<crate::hub::Published>>) {
        loop {
            if self.reread {
                match self.app.search.marks().await {
                    Ok(marks) => {
                        self.marks = marks;
                        self.reread = false;
                        self.roster_changed = true;
                    }
                    Err(why) => self.failed(&why),
                }
            }
            // What the hub said meanwhile, without waiting.
            loop {
                match events.try_recv() {
                    Ok(event) => self.heard(&event.json),
                    Err(broadcast::error::TryRecvError::Empty) => break,
                    Err(broadcast::error::TryRecvError::Lagged(_)) => self.roster_changed = true,
                    Err(broadcast::error::TryRecvError::Closed) => return,
                }
            }
            if !self.reread && std::mem::take(&mut self.roster_changed) {
                self.sweep().await;
            }
            if !self.reread && !self.legacy_vacuum_checked {
                self.legacy_vacuum_checked = true;
                match self.app.search.migrate_legacy_auto_vacuum().await {
                    Ok(true) => {
                        eprintln!("clarp-host: search.db migrated to incremental auto_vacuum");
                    }
                    Ok(false) => {}
                    Err(why) => self.failed(&why),
                }
            }
            let now = Instant::now();
            let ready = self
                .due
                .iter()
                .find(|(_, at)| **at <= now)
                .map(|(agent, _)| agent.clone());
            if let (Some(agent_id), false) = (ready, self.reread) {
                self.due.remove(&agent_id);
                self.read_at.insert(agent_id.clone(), Instant::now());
                self.changes(&agent_id).await;
                tokio::time::sleep(BREATH).await;
                continue;
            }
            // History, one page, when the last is far enough behind.
            let paced = self.paced_from.map(|from| from + PACE);
            let next = if self.reread {
                Next::default()
            } else {
                self.next_history(now)
            };
            if paced.is_none_or(|at| at <= now)
                && let Some((agent_id, working)) = next.now.clone()
            {
                if working {
                    self.slow_at.insert(agent_id.clone(), now);
                }
                self.paced_from = Some(Instant::now());
                self.history(&agent_id).await;
                continue;
            }
            // Nothing to do now: wait for the hub, the next change that is due, or the pace.
            let wake = self
                .due
                .values()
                .copied()
                // The pace, where history is to be read now; one that works and is not due
                // yet is read when it rests (its turn's end wakes this) or at its minute.
                .chain(paced.filter(|_| next.now.is_some()))
                .chain(next.later)
                .chain(self.reread.then(|| now + PACE * 4))
                .min();
            let heard = match wake {
                Some(at) => tokio::select! {
                    heard = events.recv() => Some(heard),
                    () = tokio::time::sleep_until(at.max(now)) => None,
                },
                None => Some(events.recv().await),
            };
            match heard {
                Some(Ok(event)) => self.heard(&event.json),
                // What was missed is found by looking every agent over.
                Some(Err(broadcast::error::RecvError::Lagged(_))) => self.roster_changed = true,
                Some(Err(broadcast::error::RecvError::Closed)) => return,
                None => {}
            }
        }
    }

    /// The index answered with an error. One that says it began anew has everything read
    /// again; any other is told and the work it was for waits for the agent's next change.
    fn failed(&mut self, why: &SearchError) {
        if matches!(why, SearchError::Broken(_)) {
            self.marks.clear();
            self.unread.clear();
            self.stalled.clear();
            self.busy_since.clear();
            self.slow_at.clear();
            self.took.clear();
            self.reread = true;
        } else {
            eprintln!("clarp-host: search index: {why}");
        }
    }

    /// An event of the hub: a conversation that changed is read again, no sooner than
    /// [`EVERY`] after its last read; a change of the roster has the index looked over. Every
    /// event wakes the indexer, so an agent that stood busy has its history read once a turn's
    /// end (which changes its conversation) has been told.
    fn heard(&mut self, event: &str) {
        if event.contains("\"type\":\"transcript-updated\"") {
            #[derive(serde::Deserialize)]
            struct TranscriptEvent<'a> {
                #[serde(borrow)]
                agent_id: Option<&'a str>,
            }
            if let Ok(parsed) = serde_json::from_str::<TranscriptEvent<'_>>(event)
                && let Some(agent_id) = parsed.agent_id
            {
                self.stalled.remove(agent_id);
                self.mark_due(agent_id.to_owned());
            }
        } else if event.contains("\"type\":\"agent-roster\"") {
            self.roster_changed = true;
        }
    }

    fn mark_due(&mut self, agent_id: String) {
        let at = self
            .read_at
            .get(&agent_id)
            .map_or_else(Instant::now, |read| *read + EVERY);
        self.due.entry(agent_id).or_insert(at);
    }

    /// The agent of this id, while it is in the fleet, here, and eligible for indexing.
    fn here(&self, agent_id: &str) -> Option<Arc<Member>> {
        let directory = self.app.fleet.directory();
        directory
            .anyone(agent_id)
            .filter(|member| is_indexable(member))
            .cloned()
    }

    /// The next agent whose history is read: one the index holds nothing of first. One that
    /// rests now (no turn running, nothing that could run waiting) at once; one that works only
    /// once it has worked [`BUSY_AFTER`], and then once each [`SLOW_EVERY`], its minute skipped
    /// where its last page took longer than [`SLOW_READ`] to read.
    fn next_history(&mut self, now: Instant) -> Next {
        let older = self
            .marks
            .iter()
            .filter(|(_, mark)| !mark.complete)
            .map(|(agent, _)| agent);
        let wanted: Vec<String> = self
            .unread
            .iter()
            .chain(older)
            .filter(|agent| !self.stalled.contains(*agent))
            .cloned()
            .collect();
        if wanted.is_empty() {
            return Next::default();
        }
        let directory = self.app.fleet.directory();
        let mut next = Next::default();
        let mut rests = None;
        let mut works = None;
        for agent in wanted {
            // One that is gone or no longer indexable is taken out of the index by the read.
            let Some(member) = directory
                .anyone(agent.as_str())
                .filter(|member| is_indexable(member))
            else {
                rests.get_or_insert(agent);
                continue;
            };
            if resting(member) {
                self.busy_since.remove(&agent);
                rests.get_or_insert(agent);
                continue;
            }
            let since = *self.busy_since.entry(agent.clone()).or_insert(now);
            let mut due = since + self.busy_after;
            if let Some(last) = self.slow_at.get(&agent) {
                due = due.max(*last + self.slow_every);
            }
            if due <= now && self.took.get(&agent).is_some_and(|took| *took > SLOW_READ) {
                // Its last page was slow: this minute is passed over.
                self.took.remove(&agent);
                self.slow_at.insert(agent.clone(), now);
                due = now + self.slow_every;
            }
            if due <= now {
                works.get_or_insert(agent);
            } else {
                next.later = Some(next.later.map_or(due, |later| later.min(due)));
            }
        }
        next.now = rests
            .map(|agent| (agent, false))
            .or(works.map(|agent| (agent, true)));
        next
    }

    /// Looks the index over against the fleet: an agent that is gone or moved away leaves it,
    /// one it holds nothing of is to be read, and one whose conversation is newer than what
    /// the index holds of it is read.
    async fn sweep(&mut self) {
        let directory = self.app.fleet.directory();
        let present: Vec<(String, u64)> = directory
            .members
            .iter()
            .filter(|member| is_indexable(member))
            .map(|member| {
                (
                    member.record.agent_id.clone(),
                    member.agent.view().status.head_revision,
                )
            })
            .collect();
        let here: HashSet<&str> = present.iter().map(|(id, _)| id.as_str()).collect();
        let gone: Vec<String> = self
            .marks
            .keys()
            .filter(|agent_id| !here.contains(agent_id.as_str()))
            .cloned()
            .collect();
        self.unread
            .retain(|agent_id| here.contains(agent_id.as_str()));
        // Purge removed, janitor, and archived ephemeral helper agents in bounded chunks so
        // upgrade cleanups never starve live searches or indexing on the background thread.
        const PURGE_CHUNK: usize = 16;
        for (idx, agent_id) in gone.into_iter().enumerate() {
            if !self.forget(&agent_id).await && self.reread {
                return;
            }
            if (idx + 1).is_multiple_of(PURGE_CHUNK) {
                tokio::time::sleep(BREATH).await;
            }
        }
        for (agent_id, head) in present {
            match self.marks.get(&agent_id) {
                None => {
                    self.unread.insert(agent_id);
                }
                Some(mark) if mark.revision < head => self.mark_due(agent_id),
                Some(_) => {}
            }
        }
    }

    /// Answers whether the agent is out of the index now.
    async fn forget(&mut self, agent_id: &str) -> bool {
        match self.app.search.forget(agent_id).await {
            Ok(()) => {
                self.marks.remove(agent_id);
                self.due.remove(agent_id);
                self.read_at.remove(agent_id);
                self.stalled.remove(agent_id);
                self.done_with_history(agent_id);
                true
            }
            Err(why) => {
                self.failed(&why);
                false
            }
        }
    }

    /// Reads what changed in an agent's conversation since the index last read it. An agent
    /// the index holds nothing of is left to the history, read while it rests; one whose
    /// conversation began again is forgotten, and read anew the same way.
    async fn changes(&mut self, agent_id: &str) {
        let Some(member) = self.here(agent_id) else {
            if self.marks.contains_key(agent_id) {
                let _ = self.forget(agent_id).await;
            }
            self.unread.remove(agent_id);
            return;
        };
        let which = which(&member);
        loop {
            let Some(mark) = self.marks.get(agent_id).cloned() else {
                self.unread.insert(agent_id.to_string());
                return;
            };
            let page = match member.agent.after(mark.revision, PAGE, which).await {
                Ok(page) => page,
                Err(why) => {
                    eprintln!("clarp-host: search index: {agent_id}: {}", why.0);
                    return;
                }
            };
            // The conversation began again: what the index held of it is gone.
            if page.begins_after != mark.begins_after || mark.revision > page.head_revision {
                if self.forget(agent_id).await {
                    self.unread.insert(agent_id.to_string());
                }
                return;
            }
            let more = page.has_more && page.latest_revision > mark.revision;
            let next = Mark {
                revision: page.latest_revision.max(mark.revision),
                ..mark
            };
            if !self.keep_page(agent_id, &page, next).await || !more {
                return;
            }
        }
    }

    /// One page of an agent's history: its newest page when the index holds nothing of it,
    /// else the page before the oldest row read.
    async fn history(&mut self, agent_id: &str) {
        let Some(member) = self.here(agent_id) else {
            self.unread.remove(agent_id);
            if self.marks.contains_key(agent_id) && !self.forget(agent_id).await {
                self.stalled.insert(agent_id.to_string());
            }
            return;
        };
        let which = which(&member);
        let mark = self.marks.get(agent_id).cloned();
        let started = Instant::now();
        let (page, mark) = match mark {
            None => match member.agent.tail(PAGE, which).await {
                Ok(page) => {
                    let mark = Mark {
                        revision: page.latest_revision,
                        begins_after: page.begins_after,
                        ..Mark::default()
                    };
                    (page, mark)
                }
                Err(why) => return self.stall(agent_id, &why.0),
            },
            Some(mark) => {
                let Some(older_than) = mark.older_than.clone() else {
                    return self.stall(agent_id, "nothing read to go back from");
                };
                match member.agent.before(older_than, PAGE, which).await {
                    Ok(Some(page)) => (page, mark),
                    // A row the conversation no longer has: it began again, and is read anew.
                    Ok(None) => {
                        if self.forget(agent_id).await {
                            self.unread.insert(agent_id.to_string());
                        }
                        return;
                    }
                    Err(why) => return self.stall(agent_id, &why.0),
                }
            }
        };
        self.took.insert(agent_id.to_string(), started.elapsed());
        let older_than = page
            .entries
            .first()
            .map(|row| row.entry.id().to_string())
            .or(mark.older_than.clone());
        let next = Mark {
            complete: !page.has_more || page.entries.is_empty(),
            older_than,
            ..mark
        };
        let complete = next.complete;
        if self.keep_page(agent_id, &page, next).await {
            self.unread.remove(agent_id);
            if complete {
                self.done_with_history(agent_id);
            }
        }
    }

    /// An agent whose history is all read, or gone: nothing of it is waited for.
    fn done_with_history(&mut self, agent_id: &str) {
        self.busy_since.remove(agent_id);
        self.slow_at.remove(agent_id);
        self.took.remove(agent_id);
    }

    /// History that could not be read is tried again after the agent's next change.
    fn stall(&mut self, agent_id: &str, why: &str) {
        eprintln!("clarp-host: search index: {agent_id}: {why}");
        self.stalled.insert(agent_id.to_string());
    }

    async fn keep_page(&mut self, agent_id: &str, page: &Page, mark: Mark) -> bool {
        let rows: Vec<Row> = page.entries.iter().filter_map(kept).collect();
        if rows.is_empty() && self.marks.get(agent_id) == Some(&mark) {
            return true;
        }
        match self.app.search.apply(agent_id, rows, mark.clone()).await {
            Ok(()) => {
                self.marks.insert(agent_id.to_string(), mark);
                true
            }
            Err(why) => {
                if !matches!(why, SearchError::Broken(_)) {
                    self.stalled.insert(agent_id.to_string());
                }
                self.failed(&why);
                false
            }
        }
    }
}

/// Whether an agent's conversation is indexed and searched in `search.db`.
///
/// Built-in/custom maintenance janitors and archived ephemeral helper agents are skipped so
/// short-lived automation logs never bloat `search.db`. Active helpers and archived primary
/// conversations remain searchable.
fn is_indexable(member: &Member) -> bool {
    if member.record.is_janitor {
        return false;
    }
    if member.record.archived_at_ms.is_some() && member.record.is_helper_chat() {
        return false;
    }
    member.agent.view().status.moved.is_none()
}

/// Caps a single indexed message body at [`MAX_INDEXED_TEXT_BYTES`] on a valid UTF-8 boundary
/// so gigantic pasted logs or tool dumps never bloat `search.db`'s FTS5 inverted index.
fn cap_indexed_text(mut text: String) -> String {
    if text.len() <= MAX_INDEXED_TEXT_BYTES {
        return text;
    }
    let mut end = MAX_INDEXED_TEXT_BYTES;
    while end > 0 && !text.is_char_boundary(end) {
        end -= 1;
    }
    text.truncate(end);
    text
}

/// Whether an agent rests: no turn of it runs, and nothing waits that could run. What a Stop
/// holds (its queue paused) runs nothing until someone speaks to the agent again, which may be
/// never: such an agent rests.
fn resting(member: &Member) -> bool {
    let view = member.agent.view();
    view.status.live.is_none() && (view.status.waiting.is_empty() || view.status.paused)
}

/// The rows an agent's chat shows, as `/log` reads them for an app.
fn which(member: &Member) -> Which {
    Which::chat(true).of_helper(member.record.is_helper_chat())
}

/// A row as it is kept: what a person or an agent said (the user's messages, the agent's
/// replies and notes, and such rows brought from another Host), as `/log` shows it. Other rows
/// (tool cards, the Host's notices) are kept with no words, which takes an earlier version out.
/// A reply still being written is not kept: it is read again when it has settled.
fn kept(version: &Versioned) -> Option<Row> {
    if version.live {
        return None;
    }
    let automation_kind = version.entry.automation_kind();
    let (role, text, ts_ms) = match &version.entry {
        Entry::Message(message) if automation_kind.is_empty() => (
            "user".to_string(),
            markup::strip_hidden_blocks(&message.text),
            version.ts_ms,
        ),
        Entry::Reply(reply) if automation_kind.is_empty() => (
            "assistant".to_string(),
            markup::strip_hidden_blocks(&reply.text),
            version.ts_ms,
        ),
        Entry::Note(note) => ("assistant".to_string(), note.text.clone(), version.ts_ms),
        Entry::Tool(_) => ("assistant".to_string(), String::new(), version.ts_ms),
        Entry::Notice(notice) if notice.code == Notice::TRANSIT => {
            ("system".to_string(), String::new(), version.ts_ms)
        }
        Entry::Notice(notice)
            if matches!(notice.code.as_str(), Notice::TURN_FAILED | Notice::SYSTEM) =>
        {
            ("assistant".to_string(), notice.text.clone(), version.ts_ms)
        }
        Entry::Notice(_) | Entry::TurnEnd(_) | Entry::Commentary(_) => {
            ("assistant".to_string(), String::new(), version.ts_ms)
        }
        _ => {
            let row = wire::row(version);
            let role = row["role"].as_str().unwrap_or_default().to_string();
            let kind = row["kind"].as_str().unwrap_or_default();
            let said = matches!(role.as_str(), "user" | "assistant")
                && matches!(kind, "" | clarp_kernel::coordination::NOTE_KIND);
            let text = if said {
                row["text"].as_str().unwrap_or_default().to_string()
            } else {
                String::new()
            };
            let ts_ms = row["timestamp"]
                .as_str()
                .and_then(wire::from_iso)
                .unwrap_or(version.ts_ms);
            (role, text, ts_ms)
        }
    };
    Some(Row {
        row_id: version.entry.id().to_string(),
        role,
        ts_ms,
        revision: version.revision,
        text: cap_indexed_text(text),
    })
}

// ---- searching -------------------------------------------------------------------------------

#[derive(Debug, Default, Deserialize)]
pub(crate) struct Asking {
    q: Option<String>,
    session: Option<String>,
    limit: Option<usize>,
    before: Option<String>,
    /// `1`: with `session`, where each matching row of that chat stands.
    positions: Option<String>,
}

/// `GET /search`: the rows of the conversations this caller may read that have every word of
/// `q`, newest first, a page at a time.
pub(crate) async fn route(
    State(app): State<App>,
    Extension(principal): Extension<Principal>,
    headers: HeaderMap,
    Query(asking): Query<Asking>,
) -> Result<Json<Value>, ApiError> {
    let reader = crate::bound_privacy::reader_of(&app, Some(&principal), &headers).await?;
    find(&app, &reader, asking).await.map(Json)
}

/// A search as this reader may make it.
pub(crate) async fn find(app: &App, reader: &Reader, asking: Asking) -> Result<Value, ApiError> {
    let words = asking.q.unwrap_or_default();
    if words.trim().is_empty() {
        return Err(ApiError::new(StatusCode::BAD_REQUEST, "q is required"));
    }
    let limit = asking
        .limit
        .unwrap_or(LIMIT)
        .clamp(1, clarp_store_sqlite::search::MOST);
    let session = asking
        .session
        .map(|session| session.trim().to_string())
        .filter(|session| !session.is_empty());
    let positions = match asking.positions.as_deref().map(str::trim) {
        None | Some("" | "0" | "false") => false,
        Some("1" | "true") => true,
        Some(_) => {
            return Err(ApiError::new(
                StatusCode::BAD_REQUEST,
                "positions must be 1 or 0",
            ));
        }
    };
    if positions && session.is_none() {
        return Err(ApiError::new(
            StatusCode::BAD_REQUEST,
            "positions needs session",
        ));
    }
    // One chat's search counts its matches; with `positions`, it says where each stands.
    let whole = match (session.is_some(), positions) {
        (false, _) => Whole::Not,
        (true, false) => Whole::Count,
        (true, true) => Whole::Positions,
    };
    let withheld = Withheld::of(app, reader);
    let directory = app.fleet.directory();
    let searched: Vec<&std::sync::Arc<Member>> = directory
        .members
        .iter()
        .filter(|member| is_indexable(member))
        .filter(|member| {
            session.as_ref().is_none_or(|session| {
                member.record.session == *session || member.record.agent_id == *session
            })
        })
        .filter(|member| {
            withheld
                .as_ref()
                .is_none_or(|withheld| !withheld.has(&member.record.agent_id))
        })
        .collect();
    let agents = searched
        .iter()
        .map(|member| member.record.agent_id.clone())
        .collect();
    let found = app
        .search
        .search(words.clone(), agents, limit, asking.before, whole)
        .await
        .map_err(|why| match why {
            SearchError::Asked(why) => ApiError::new(StatusCode::BAD_REQUEST, why),
            SearchError::Storage(why) | SearchError::Broken(why) => {
                ApiError::retryable(StatusCode::SERVICE_UNAVAILABLE, format!("search: {why}"))
            }
        })?;
    let hits: Vec<Value> = found
        .hits
        .iter()
        .filter_map(|hit| {
            let member = searched
                .iter()
                .find(|member| member.record.agent_id == hit.agent_id)?;
            let snippet: String = hit.parts.iter().map(|(text, _)| text.as_str()).collect();
            let parts: Vec<Value> = hit
                .parts
                .iter()
                .map(|(text, matched)| json!({ "text": text, "match": matched }))
                .collect();
            Some(json!({
                "session": member.record.session,
                "agent_id": member.record.agent_id,
                "name": member.record.persona,
                "message_id": hit.row_id,
                "role": hit.role,
                "timestamp": wire::iso(hit.ts_ms),
                "revision": hit.revision,
                "snippet": snippet,
                "parts": parts,
            }))
        })
        .collect();
    let mut answer = json!({
        "q": words,
        "hits": hits,
        "next_before": found.next,
        "partial": found.partial,
    });
    // A chat the Host does not have, or one moved away, has none. An index not made yet has
    // none so far, and says `partial`.
    if whole != Whole::Not {
        answer["total"] = json!(found.whole.total().unwrap_or(0));
    }
    if whole == Whole::Positions {
        let truncated = found.whole.truncated();
        let newest = match found.whole {
            Matched::Positions { newest, .. } => newest,
            Matched::Not | Matched::Count(_) => Vec::new(),
        };
        let positions: Vec<Value> = newest
            .iter()
            .map(|at| {
                json!({
                    "message_id": at.row_id,
                    "revision": at.revision,
                    "timestamp": wire::iso(at.ts_ms),
                })
            })
            .collect();
        answer["positions"] = json!(positions);
        answer["positions_truncated"] = json!(truncated);
    }
    Ok(answer)
}

/// `clarp-admin search WORDS... [--session S] [--limit N] [--before CURSOR] [--positions]`:
/// the same search for an agent, as the reader its turn is.
pub(crate) async fn tool(
    app: &App,
    call: &crate::tools::ToolCall,
    args: &[String],
    owner_token: bool,
) -> crate::tools::ToolAnswer {
    use crate::tools::ToolAnswer;
    // One word or more, as many as were typed.
    let names: Vec<&str> = std::iter::once("words")
        .chain(std::iter::repeat_n("[words]", args.len()))
        .collect();
    let parsed = match crate::artifact_tool::parse(
        args,
        &["--session", "--limit", "--before"],
        &["--positions"],
        &names,
    ) {
        Ok(parsed) => parsed,
        Err(why) => return ToolAnswer::said(2, format!("clarp-admin search: error: {why}")),
    };
    let limit = match parsed.whole("--limit") {
        Ok(limit) => limit.map(|limit| usize::try_from(limit.max(1)).unwrap_or(1)),
        Err(why) => return ToolAnswer::said(2, format!("clarp-admin search: error: {why}")),
    };
    let reader = crate::bound_privacy::reader_of_call(app, call, owner_token)
        .await
        .unwrap_or(Reader::Unknown);
    let asking = Asking {
        q: Some(parsed.positional.join(" ")),
        session: parsed.option("--session").map(str::to_string),
        limit,
        before: parsed.option("--before").map(str::to_string),
        positions: parsed
            .flags
            .contains("--positions")
            .then(|| "1".to_string()),
    };
    match find(app, &reader, asking).await {
        Ok(found) => {
            let mut answer = ToolAnswer::code(0);
            answer.stdout = serde_json::to_string_pretty(&found).unwrap_or_default();
            answer.stdout.push('\n');
            answer
        }
        Err(why) => ToolAnswer::said(1, format!("clarp-admin search: {}", why.message())),
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;

    #[test]
    fn cap_indexed_text_bounds_oversized_messages_on_utf8_boundaries() {
        let short = "hello world".to_string();
        assert_eq!(cap_indexed_text(short.clone()), short);

        let exact = "a".repeat(MAX_INDEXED_TEXT_BYTES);
        assert_eq!(
            cap_indexed_text(exact.clone()).len(),
            MAX_INDEXED_TEXT_BYTES
        );

        let oversized = "x".repeat(MAX_INDEXED_TEXT_BYTES + 4096);
        let capped = cap_indexed_text(oversized);
        assert_eq!(capped.len(), MAX_INDEXED_TEXT_BYTES);

        // Multi-byte UTF-8 character straddling the 32 KiB boundary is cleanly excluded.
        let mut multibyte = "a".repeat(MAX_INDEXED_TEXT_BYTES - 1);
        multibyte.push('ø'); // 2 bytes in UTF-8
        multibyte.push_str("tail");
        let capped_utf8 = cap_indexed_text(multibyte);
        assert_eq!(capped_utf8.len(), MAX_INDEXED_TEXT_BYTES - 1);
        assert!(capped_utf8.is_ascii());
    }

    #[tokio::test]
    async fn desk_migrates_legacy_search_db_on_background_thread() {
        let unique = format!(
            "clarp-host-search-vacuum-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        );
        let dir = std::env::temp_dir().join(unique);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join(SEARCH_DB);

        // Seed a legacy auto_vacuum=NONE search.db with >50% dead freelist.
        {
            let db = rusqlite::Connection::open(&path).unwrap();
            db.execute_batch(
                "PRAGMA auto_vacuum=NONE;
                 PRAGMA journal_mode=WAL;
                 CREATE TABLE hit (
                     id INTEGER PRIMARY KEY,
                     agent_id TEXT NOT NULL,
                     row_id TEXT NOT NULL,
                     role TEXT NOT NULL,
                     ts_ms INTEGER NOT NULL,
                     revision INTEGER NOT NULL,
                     UNIQUE (agent_id, row_id)
                 ) STRICT;
                 CREATE VIRTUAL TABLE words USING fts5(
                     text, tokenize = 'unicode61 remove_diacritics 2'
                 );
                 CREATE TABLE agent (
                     agent_id TEXT PRIMARY KEY,
                     revision INTEGER NOT NULL,
                     begins_after INTEGER NOT NULL,
                     older_than TEXT,
                     complete INTEGER NOT NULL
                 ) STRICT;",
            )
            .unwrap();
            let body = "ephemeral archived helper transcript noise ".repeat(60);
            let tx = db.unchecked_transaction().unwrap();
            for n in 1..=180_i64 {
                tx.execute(
                    "INSERT INTO hit(id, agent_id, row_id, role, ts_ms, revision) VALUES (?1, 'helper', ?2, 'assistant', ?3, ?4)",
                    rusqlite::params![n << 10, format!("h-{n}"), n, n],
                )
                .unwrap();
                tx.execute(
                    "INSERT INTO words(rowid, text) VALUES (?1, ?2)",
                    rusqlite::params![n << 10, body],
                )
                .unwrap();
            }
            tx.execute(
                "INSERT INTO hit(id, agent_id, row_id, role, ts_ms, revision) VALUES (?1, 'kept', 'k-1', 'user', 500, 1)",
                rusqlite::params![500_i64 << 10],
            )
            .unwrap();
            tx.execute(
                "INSERT INTO words(rowid, text) VALUES (?1, 'trondheim harbour report')",
                rusqlite::params![500_i64 << 10],
            )
            .unwrap();
            tx.execute(
                "INSERT INTO agent(agent_id, revision, begins_after, older_than, complete) VALUES ('kept', 1, 0, 'k-1', 1)",
                [],
            )
            .unwrap();
            tx.commit().unwrap();
            db.execute(
                "DELETE FROM words WHERE rowid IN (SELECT id FROM hit WHERE agent_id = 'helper')",
                [],
            )
            .unwrap();
            db.execute("DELETE FROM hit WHERE agent_id = 'helper'", [])
                .unwrap();
            db.execute_batch("PRAGMA wal_checkpoint(TRUNCATE);")
                .unwrap();
        }

        let desk = Desk::new(path.clone());
        // Warm the reader pool before migration to verify pool invalidation after VACUUM.
        let before = desk
            .search(
                "trondheim".to_string(),
                vec!["kept".to_string()],
                10,
                None,
                Whole::Not,
            )
            .await
            .unwrap();
        assert_eq!(before.hits.len(), 1);

        assert!(desk.migrate_legacy_auto_vacuum().await.unwrap());
        assert!(!desk.migrate_legacy_auto_vacuum().await.unwrap());

        let after = desk
            .search(
                "trondheim".to_string(),
                vec!["kept".to_string()],
                10,
                None,
                Whole::Not,
            )
            .await
            .unwrap();
        assert_eq!(after.hits.len(), 1);

        let db = rusqlite::Connection::open(&path).unwrap();
        let av: i64 = db
            .query_row("PRAGMA auto_vacuum", [], |row| row.get(0))
            .unwrap();
        let uv: i64 = db
            .query_row("PRAGMA user_version", [], |row| row.get(0))
            .unwrap();
        assert_eq!(av, 2);
        assert_eq!(uv, 0);
        drop(db);
        drop(desk);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn desk_maintain_truncates_bloated_wal_and_respects_disabled_desk() {
        let dir =
            std::env::temp_dir().join(format!("clarp-search-wal-maintain-{}", crate::ids::hex(8)));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();

        let disabled_path = dir.join("disabled-search.db");
        let disabled = Desk::disabled(disabled_path.clone());
        disabled.maintain().await.unwrap();
        assert!(
            !disabled_path.exists(),
            "disabled search desk maintain must not create search.db"
        );

        let path = dir.join("search.db");
        let wal_path = dir.join("search.db-wal");
        let desk = Desk::new(path.clone());
        let body = format!("trondheim fjord {}", "word ".repeat(500));
        let rows: Vec<Row> = (0..60_u64)
            .map(|i| Row {
                row_id: format!("r-{i}"),
                role: "user".to_string(),
                ts_ms: i64::try_from(i).unwrap() + 1_000,
                revision: i + 1,
                text: body.clone(),
            })
            .collect();
        let mark = Mark {
            revision: 60,
            begins_after: 0,
            older_than: Some("r-0".to_string()),
            complete: true,
        };
        desk.apply("agent-1", rows, mark).await.unwrap();
        let wal_before = std::fs::metadata(&wal_path).map_or(0, |m| m.len());
        assert!(
            wal_before > 64 * 1024,
            "expected search.db-wal >64 KiB before maintain(), got {wal_before} bytes"
        );

        // Warm the reader pool and verify maintain() truncates WAL cleanly without blocking.
        let found_before = desk
            .search(
                "trondheim".to_string(),
                vec!["agent-1".to_string()],
                10,
                None,
                Whole::Not,
            )
            .await
            .unwrap();
        assert_eq!(found_before.hits.len(), 10);

        desk.maintain().await.unwrap();
        let wal_after = std::fs::metadata(&wal_path).map_or(0, |m| m.len());
        assert_eq!(
            wal_after, 0,
            "search::Desk::maintain() must truncate search.db-wal to 0 bytes"
        );

        let found_after = desk
            .search(
                "trondheim".to_string(),
                vec!["agent-1".to_string()],
                10,
                None,
                Whole::Not,
            )
            .await
            .unwrap();
        assert_eq!(found_after.hits.len(), 10);
        drop(desk);

        let db = rusqlite::Connection::open(&path).unwrap();
        let uv: i64 = db
            .query_row("PRAGMA user_version", [], |row| row.get(0))
            .unwrap();
        assert_eq!(uv, 0);
        drop(db);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn desk_maintain_compacts_fragmented_fts5_and_bounds_regrowth() {
        let dir = std::env::temp_dir().join(format!("clarp-search-compact-{}", crate::ids::hex(8)));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join(SEARCH_DB);

        let desk = Desk::new(path.clone());
        let baseline: Vec<Row> = (1..=600_u64)
            .map(|n| Row {
                row_id: format!("k-{n}"),
                role: "assistant".to_string(),
                ts_ms: i64::try_from(n).unwrap() + 10_000,
                revision: n,
                text: format!("trondheim harbour entry {n} tok{} tok{} ", n % 251, n % 397)
                    .repeat(4),
            })
            .collect();
        desk.apply(
            "primary",
            baseline,
            Mark {
                revision: 600,
                begins_after: 0,
                older_than: Some("k-1".to_string()),
                complete: true,
            },
        )
        .await
        .unwrap();
        desk.maintain().await.unwrap();
        let size_after_baseline = std::fs::metadata(&path).unwrap().len();

        for cycle in 0..25_u64 {
            let helper = format!("ephemeral-{cycle}");
            let rows = vec![Row {
                row_id: format!("e-{cycle}"),
                role: "assistant".to_string(),
                ts_ms: i64::try_from(cycle).unwrap() + 50_000,
                revision: 1,
                text: format!("ephemeral helper {cycle} output uniq{cycle} ").repeat(6),
            }];
            desk.apply(
                &helper,
                rows,
                Mark {
                    revision: 1,
                    begins_after: 0,
                    older_than: Some(format!("e-{cycle}")),
                    complete: true,
                },
            )
            .await
            .unwrap();
            desk.forget(&helper).await.unwrap();
        }
        desk.maintain().await.unwrap();

        let size_after_churn = std::fs::metadata(&path).unwrap().len();
        assert!(
            size_after_churn <= size_after_baseline + 256 * 1024,
            "search.db regrew unexpectedly after ephemeral churn: baseline={size_after_baseline}B after={size_after_churn}B"
        );
        let found = desk
            .search(
                "harbour".to_string(),
                vec!["primary".to_string()],
                5,
                None,
                Whole::Not,
            )
            .await
            .unwrap();
        assert_eq!(found.hits.len(), 5);
        drop(desk);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
