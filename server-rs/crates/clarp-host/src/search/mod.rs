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

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, PoisonError, mpsc};
use std::time::Duration;

use clarp_store_sqlite::search::{
    Asked, BatchEntry, Found, Mark, Row, SearchError, SearchIndex, SearchReader, Whole,
};
use tokio::sync::{Semaphore, oneshot};

use crate::edge::App;

mod indexer;
mod query;
#[cfg(test)]
mod tests;

use indexer::Indexer;
pub(crate) use query::{route, tool};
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
    ForgetMany {
        agent_ids: Vec<String>,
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

    async fn forget_many(&self, agent_ids: Vec<String>) -> Result<(), SearchError> {
        if agent_ids.is_empty() {
            return Ok(());
        }
        self.ask(|answer| Command::ForgetMany { agent_ids, answer })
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
                Command::ForgetMany { agent_ids, answer } => {
                    let done = self.index().and_then(|index| {
                        let refs: Vec<&str> = agent_ids.iter().map(String::as_str).collect();
                        index.forget_many(&refs).map(|_| ())
                    });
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

