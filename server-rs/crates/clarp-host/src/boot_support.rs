//! Storage engine selection, fixture/slow-disk wrappers, and boot step timing.

use std::sync::Arc;

use clarp_host::edge::App;
use clarp_ports::blobs::BlobEngine;
use clarp_ports::clock::{Clock, SystemClock};
use clarp_ports::kv::KeyValueEngine;
use clarp_ports::log::LogEngine;
use clarp_store_files::FileBlobs;
use clarp_store_mem::{MemBlobs, MemEngine, MemKeyValue};
use clarp_store_sqlite::{SqliteEngine, SqliteKeyValue};

/// The engines with this name in configuration: one for the agents' logs, one for the fleet.
pub(crate) fn engines(name: &str) -> Option<(Arc<dyn LogEngine>, Box<dyn KeyValueEngine>)> {
    match name {
        "sqlite" => Some((
            Arc::new(SqliteEngine::new()),
            Box::new(SqliteKeyValue::new()),
        )),
        "memory" => Some((Arc::new(MemEngine::new()), Box::new(MemKeyValue::new()))),
        _ => None,
    }
}

/// The store of the files agents publish with this name in configuration.
pub(crate) fn blob_engine(name: &str) -> Option<Box<dyn BlobEngine>> {
    match name {
        "files" => Some(Box::new(FileBlobs::new())),
        "memory" => Some(Box::new(MemBlobs::new())),
        _ => None,
    }
}

pub(crate) fn host_clock() -> Arc<dyn Clock + Send + Sync> {
    #[cfg(debug_assertions)]
    if let Some(file) = std::env::var_os("CLARP_TEST_CLOCK_OFFSET_FILE") {
        return Arc::new(FixtureClock(file.into()));
    }
    Arc::new(SystemClock)
}

/// The agents' logs as the Host keeps them. The integration tests can make each commit to them
/// take a while, as a sync does on a disk under pressure (issue 831).
pub(crate) fn slow_disk(engine: Arc<dyn LogEngine>) -> Arc<dyn LogEngine> {
    #[cfg(debug_assertions)]
    if let Some(ms) = std::env::var("CLARP_TEST_APPEND_DELAY_MS")
        .ok()
        .and_then(|ms| ms.parse().ok())
    {
        return Arc::new(SlowDisk {
            inner: engine,
            delay: std::time::Duration::from_millis(ms),
        });
    }
    engine
}

/// Logs each of whose commits waits a while before it is made.
#[cfg(debug_assertions)]
struct SlowDisk {
    inner: Arc<dyn LogEngine>,
    delay: std::time::Duration,
}

#[cfg(debug_assertions)]
impl LogEngine for SlowDisk {
    fn name(&self) -> &'static str {
        self.inner.name()
    }

    fn open(
        &self,
        agent_dir: &std::path::Path,
        codecs: clarp_ports::codec::CodecSet,
    ) -> Result<Box<dyn clarp_ports::log::AgentLog>, clarp_ports::log::LogError> {
        Ok(Box::new(SlowLog {
            inner: self.inner.open(agent_dir, codecs)?,
            delay: self.delay,
        }))
    }
}

#[cfg(debug_assertions)]
struct SlowLog {
    inner: Box<dyn clarp_ports::log::AgentLog>,
    delay: std::time::Duration,
}

#[cfg(debug_assertions)]
impl clarp_ports::log::AgentLog for SlowLog {
    fn append(
        &mut self,
        items: &[clarp_ports::log::NewItem],
    ) -> Result<clarp_ports::log::Seq, clarp_ports::log::LogError> {
        std::thread::sleep(self.delay);
        self.inner.append(items)
    }
    fn last_seq(&self) -> Result<clarp_ports::log::Seq, clarp_ports::log::LogError> {
        self.inner.last_seq()
    }
    fn read_after(
        &self,
        after: clarp_ports::log::Seq,
        kinds: clarp_ports::log::Kinds,
        limit: usize,
    ) -> Result<Vec<clarp_ports::log::Item>, clarp_ports::log::LogError> {
        self.inner.read_after(after, kinds, limit)
    }
    fn read_before(
        &self,
        before: clarp_ports::log::Seq,
        kinds: clarp_ports::log::Kinds,
        limit: usize,
    ) -> Result<Vec<clarp_ports::log::Item>, clarp_ports::log::LogError> {
        self.inner.read_before(before, kinds, limit)
    }
    fn find(
        &self,
        key: &str,
    ) -> Result<Option<clarp_ports::log::Item>, clarp_ports::log::LogError> {
        self.inner.find(key)
    }
    fn with_key_prefix(
        &self,
        prefix: &str,
        kinds: clarp_ports::log::Kinds,
    ) -> Result<Vec<clarp_ports::log::Item>, clarp_ports::log::LogError> {
        self.inner.with_key_prefix(prefix, kinds)
    }
    fn read_tail(
        &self,
        kinds: clarp_ports::log::Kinds,
        limit: usize,
    ) -> Result<Vec<clarp_ports::log::Item>, clarp_ports::log::LogError> {
        self.inner.read_tail(kinds, limit)
    }
}

/// The integration tests start the real Host in a child process and advance its clock
/// through a fixture file, so a minute of cache expiry takes no wall time.
#[cfg(debug_assertions)]
struct FixtureClock(std::path::PathBuf);

#[cfg(debug_assertions)]
impl Clock for FixtureClock {
    fn now_ms(&self) -> i64 {
        let offset = std::fs::read_to_string(&self.0)
            .ok()
            .and_then(|text| text.trim().parse().ok())
            .unwrap_or_default();
        SystemClock.now_ms().saturating_add(offset)
    }
}

/// How long each step of a start took, from the moment `serve` began, said in one line of the
/// journal once the Host answers (issue 935): a start that keeps the apps waiting is told by its
/// steps, not guessed from the lines around it.
pub(crate) struct Steps {
    pub(crate) began: std::time::Instant,
    marks: Vec<(&'static str, u128)>,
}

impl Steps {
    pub(crate) fn new() -> Self {
        Self {
            began: std::time::Instant::now(),
            marks: Vec::new(),
        }
    }

    pub(crate) fn mark(&mut self, step: &'static str) {
        self.marks.push((step, self.began.elapsed().as_millis()));
    }

    pub(crate) fn line(&self) -> String {
        let steps: Vec<String> = self
            .marks
            .iter()
            .map(|(step, ms)| format!("{step}={ms}"))
            .collect();
        format!(
            "clarp-host: its start, ms since it began: {}",
            steps.join(" ")
        )
    }
}

/// How many agents, janitors among them, are still being opened.
pub(crate) fn still_opening(app: &App) -> usize {
    let directory = app.fleet.directory();
    directory
        .members
        .iter()
        .chain(directory.janitors.iter())
        .filter(|member| member.agent.view().broken.as_deref() == Some(clarp_host::agent::OPENING))
        .count()
}

