//! The Host's own engine that listens: a worker process that keeps a Whisper model loaded and
//! hears one clip at a time.
//!
//! The model is hundreds of megabytes and takes seconds to load, so the worker is started
//! once and kept. It is a process of its own because hearing a clip is minutes of processor
//! time for a long one, and because what runs the model is not this Host's code: a worker
//! that falls over takes nothing with it, and the next clip starts another.
//!
//! The Host and the worker write each other lines of JSON, the Python Host's own protocol
//! (`server/lib/stt_worker.py`), so that either Host's worker serves:
//!
//! ```text
//! -> {"op":"load","model_source":...,"compute_type":...,"cpu_threads":N,"language":...}
//! <- {"event":"ready"} | {"event":"load_error","error":"..."}
//! -> {"op":"transcribe","id":"...","path":"/.../clip.m4a","prompt":"...","beam_size":1}
//! <- {"id":"...","segments":[{"text":"...","no_speech_prob":0.1}]} | {"id":"...","error":"..."}
//! ```
//!
//! This Host's worker also takes a `language` with a clip, for an agent that is spoken to in
//! another language than the Host's own.

use std::io::{BufRead, BufReader, Write};
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use serde_json::{Value, json};

use crate::listen::{Asked, Clip, Deaf, Heard, Listener, Segment, suffix};

/// How long an idle worker stays loaded by default before exiting to free its model memory.
pub const DEFAULT_IDLE_AFTER: Duration = Duration::from_secs(600);

/// How a worker is started and what it loads.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Worker {
    /// The program that runs the worker, and what it is given: an interpreter and the
    /// worker's script, say.
    pub program: PathBuf,
    pub args: Vec<String>,
    pub env: Vec<(String, String)>,
    /// The model: a name the worker's library knows (`small.en`), or a directory that
    /// holds one.
    pub model: String,
    /// How the model's numbers are kept in memory (`int8`).
    pub compute_type: String,
    /// How many threads the model may use. 0: the library's own choice.
    pub cpu_threads: u32,
    /// The language the model is loaded for. `None`: it finds the language itself.
    pub language: Option<String>,
    /// How wide the search for the words is. 1 is the fastest.
    pub beam_size: u32,
    /// Where a clip is written for the worker to read. What is written there is removed
    /// when the clip was heard.
    pub scratch: PathBuf,
    /// How long a model may take to load.
    pub load_within: Duration,
    /// How long one clip may take to hear.
    pub hear_within: Duration,
    /// How long an idle worker stays loaded before exiting to free its model memory.
    /// `None` disables automatic idle unloading.
    pub idle_after: Option<Duration>,
}

/// The threads a model is given on a machine with this many cores: half of them, four at
/// most, one at least. The Python Host's rule (`inference_cpu_threads`): a model left to
/// take every core starves the server that answers the apps beside it.
#[must_use]
pub fn threads_for(cores: usize) -> u32 {
    u32::try_from((cores / 2).clamp(1, 4)).unwrap_or(1)
}

impl Worker {
    pub fn new(program: impl Into<PathBuf>, model: impl Into<String>) -> Self {
        Self {
            program: program.into(),
            args: Vec::new(),
            env: Vec::new(),
            model: model.into(),
            compute_type: "int8".to_string(),
            cpu_threads: 0,
            language: None,
            beam_size: 1,
            scratch: std::env::temp_dir(),
            load_within: Duration::from_secs(600),
            hear_within: Duration::from_secs(900),
            idle_after: Some(DEFAULT_IDLE_AFTER),
        }
    }
}

/// How long a worker that could not be started is left alone before it is tried again.
const TRIED_AGAIN_AFTER: Duration = Duration::from_secs(30);

/// What is said when the worker is gone in the middle of something.
const ENDED: &str = "the transcription worker ended";
/// What is said when the worker took longer than a clip may take.
const SILENT: &str = "the transcription worker did not answer in time";

/// A worker that runs.
struct Running {
    child: Child,
    stdin: ChildStdin,
    /// What the worker writes, a line at a time. It ends when the worker does.
    lines: Receiver<String>,
}

impl Running {
    fn say(&mut self, line: &Value) -> std::io::Result<()> {
        writeln!(self.stdin, "{line}")?;
        self.stdin.flush()
    }
    fn reply(&mut self, id: &str, within: Duration) -> Result<Value, Unheard> {
        let until = Instant::now() + within;
        loop {
            let left = until.saturating_duration_since(Instant::now());
            let line = match self.lines.recv_timeout(left) {
                Ok(line) => line,
                Err(RecvTimeoutError::Timeout) => return Err(Unheard::Gone(SILENT)),
                Err(RecvTimeoutError::Disconnected) => return Err(Unheard::Gone(ENDED)),
            };
            let Ok(said) = serde_json::from_str::<Value>(&line) else {
                continue;
            };
            if said["id"].as_str() != Some(id) {
                continue; // the answer to a clip nobody waits for any more
            }
            if let Some(why) = said["error"].as_str() {
                return Err(Unheard::Said(why.to_string()));
            }
            return Ok(said);
        }
    }
}

/// A worker nobody holds any more is ended: none is left behind, whoever let go of it.
impl Drop for Running {
    fn drop(&mut self) {
        // Asked nicely first: it may be in the middle of nothing, and ends at once.
        let _ = writeln!(self.stdin, "{}", json!({ "op": "quit" }));
        let _ = self.stdin.flush();
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// Why a worker gave no pieces for a clip.
enum Unheard {
    /// It said why, and is as good as before.
    Said(String),
    /// It is gone or stuck, and is not kept.
    Gone(&'static str),
}

enum State {
    /// Not started, or ended: it is started when it is next needed.
    Down,
    /// Started, and loading its model.
    Loading,
    /// Loaded and free.
    Up(Running),
    /// Loaded, and hearing a clip.
    Hearing,
    /// It could not be started, or could not load its model. Said to whoever asks, and
    /// tried again after a while.
    Broken { why: String, at: Instant },
}

struct Shared {
    state: State,
    deadline: Option<Instant>,
    reaper_running: bool,
    shutdown: bool,
}

pub struct Whisper {
    worker: Worker,
    shared: Arc<Mutex<Shared>>,
    available: Arc<Condvar>,
    reaper_wake: Arc<Condvar>,
    clips: AtomicU64,
}

fn locked(shared: &Mutex<Shared>) -> MutexGuard<'_, Shared> {
    shared.lock().unwrap_or_else(PoisonError::into_inner)
}

fn spawn_reaper(
    shared: Arc<Mutex<Shared>>,
    available: Arc<Condvar>,
    reaper_wake: Arc<Condvar>,
) -> bool {
    std::thread::Builder::new()
        .name("whisper-idle-reaper".into())
        .spawn(move || {
            let mut guard = locked(&shared);
            loop {
                if guard.shutdown {
                    guard.reaper_running = false;
                    return;
                }
                match (&guard.state, guard.deadline) {
                    (State::Up(_), Some(deadline)) => {
                        let now = Instant::now();
                        if now >= deadline {
                            let old = std::mem::replace(&mut guard.state, State::Down);
                            guard.deadline = None;
                            guard.reaper_running = false;
                            drop(guard);
                            drop(old);
                            available.notify_all();
                            return;
                        }
                        let wait = deadline.saturating_duration_since(now);
                        let (next, _) = reaper_wake
                            .wait_timeout(guard, wait)
                            .unwrap_or_else(PoisonError::into_inner);
                        guard = next;
                    }
                    (State::Hearing, _) => {
                        guard = reaper_wake
                            .wait(guard)
                            .unwrap_or_else(PoisonError::into_inner);
                    }
                    _ => {
                        guard.reaper_running = false;
                        return;
                    }
                }
            }
        })
        .is_ok()
}

fn park_up_shared(
    shared: &Arc<Mutex<Shared>>,
    available: &Arc<Condvar>,
    reaper_wake: &Arc<Condvar>,
    idle_after: Option<Duration>,
    running: Running,
    notify_all: bool,
) {
    let mut guard = locked(shared);
    if guard.shutdown {
        guard.state = State::Down;
        guard.deadline = None;
        drop(guard);
        drop(running);
        available.notify_all();
        reaper_wake.notify_all();
        return;
    }
    guard.state = State::Up(running);
    if let Some(timeout) = idle_after {
        guard.deadline = Some(Instant::now() + timeout);
        if guard.reaper_running {
            reaper_wake.notify_one();
        } else if spawn_reaper(
            Arc::clone(shared),
            Arc::clone(available),
            Arc::clone(reaper_wake),
        ) {
            guard.reaper_running = true;
        }
    } else {
        guard.deadline = None;
    }
    drop(guard);
    if notify_all {
        available.notify_all();
    } else {
        available.notify_one();
    }
}

/// Starts a worker and has it load its model.
fn load(worker: &Worker) -> std::io::Result<Running> {
    let mut command = clarp_child::command(&worker.program);
    command
        .args(&worker.args)
        .envs(worker.env.iter().map(|(name, value)| (name, value)))
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    let mut child = command.spawn().map_err(|error| {
        std::io::Error::other(format!(
            "the transcription worker could not be started ({}): {error}",
            worker.program.display()
        ))
    })?;
    let (Some(stdin), Some(stdout)) = (child.stdin.take(), child.stdout.take()) else {
        let _ = child.kill();
        let _ = child.wait();
        return Err(std::io::Error::other(
            "the transcription worker has no pipes",
        ));
    };
    let (sender, lines) = mpsc::channel();
    std::thread::spawn(move || {
        for line in BufReader::new(stdout).lines() {
            let Ok(line) = line else { break };
            if sender.send(line).is_err() {
                break;
            }
        }
    });
    let mut running = Running {
        child,
        stdin,
        lines,
    };
    let asked = json!({
        "op": "load",
        "model_source": worker.model,
        "compute_type": worker.compute_type,
        "cpu_threads": worker.cpu_threads,
        "language": worker.language,
    });
    if running.say(&asked).is_err() {
        return Err(std::io::Error::other(format!(
            "{ENDED} before it loaded its model"
        )));
    }
    let until = Instant::now() + worker.load_within;
    loop {
        let left = until.saturating_duration_since(Instant::now());
        let line = match running.lines.recv_timeout(left) {
            Ok(line) => line,
            Err(RecvTimeoutError::Timeout) => {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::TimedOut,
                    "the transcription model took too long to load",
                ));
            }
            Err(RecvTimeoutError::Disconnected) => {
                return Err(std::io::Error::other(format!(
                    "{ENDED} while it loaded its model"
                )));
            }
        };
        let Ok(said) = serde_json::from_str::<Value>(&line) else {
            continue; // a library's own chatter
        };
        match said["event"].as_str() {
            Some("ready") => return Ok(running),
            Some("load_error") => {
                let why = said["error"].as_str().unwrap_or("unknown reason");
                // The first line says what failed; what follows is where in the worker.
                let first = why.lines().next().unwrap_or(why);
                return Err(std::io::Error::other(format!(
                    "the transcription model did not load: {first}"
                )));
            }
            _ => {}
        }
    }
}

impl Whisper {
    pub fn new(worker: Worker) -> Self {
        Self {
            worker,
            shared: Arc::new(Mutex::new(Shared {
                state: State::Down,
                deadline: None,
                reaper_running: false,
                shutdown: false,
            })),
            available: Arc::new(Condvar::new()),
            reaper_wake: Arc::new(Condvar::new()),
            clips: AtomicU64::new(0),
        }
    }

    fn park_up(&self, running: Running, notify_all: bool) {
        park_up_shared(
            &self.shared,
            &self.available,
            &self.reaper_wake,
            self.worker.idle_after,
            running,
            notify_all,
        );
    }

    fn mark_down(&self) {
        let mut guard = locked(&self.shared);
        guard.state = State::Down;
        guard.deadline = None;
        drop(guard);
        self.available.notify_all();
        self.reaper_wake.notify_all();
    }

    /// Load an installed alternative on the calling thread. The caller serializes
    /// replacement so the child that used the old model has exited first.
    pub fn installed_variant(
        &self,
        id: &str,
        directory: &Path,
        language: Option<String>,
    ) -> Result<Self, Deaf> {
        let mut worker = self.worker.clone();
        if !directory.is_absolute() {
            return Err(Deaf::Failed(
                "an installed transcription model needs an absolute path".into(),
            ));
        }
        worker.model = directory
            .to_str()
            .ok_or_else(|| {
                Deaf::Failed("the installed transcription model path is not UTF-8".into())
            })?
            .to_owned();
        worker.language = language;
        worker.scratch = worker.scratch.join("variant");
        worker.env.push(("HF_HUB_OFFLINE".into(), "1".into()));
        worker.load_within = Duration::from_secs(150);
        let child = load(&worker).map_err(|error| {
            if error.kind() == std::io::ErrorKind::TimedOut {
                Deaf::Loading
            } else {
                Deaf::Failed(format!("could not load transcription model {id}: {error}"))
            }
        })?;
        let loaded = Self::new(worker);
        loaded.park_up(child, true);
        Ok(loaded)
    }

    /// Starts the worker now, so that its model is loaded when the first clip comes.
    pub fn warm(&self) {
        let mut guard = locked(&self.shared);
        if matches!(guard.state, State::Down) {
            self.start(&mut guard);
        }
    }

    /// Has a worker loaded on a thread of its own. The state says `Loading` until it is.
    fn start(&self, guard: &mut Shared) {
        guard.state = State::Loading;
        guard.deadline = None;
        let (worker, shared, available, reaper_wake) = (
            self.worker.clone(),
            Arc::clone(&self.shared),
            Arc::clone(&self.available),
            Arc::clone(&self.reaper_wake),
        );
        let idle_after = self.worker.idle_after;
        std::thread::spawn(move || match load(&worker) {
            Ok(running) => {
                park_up_shared(&shared, &available, &reaper_wake, idle_after, running, true);
            }
            Err(why) => {
                let mut guard = locked(&shared);
                guard.state = if guard.shutdown {
                    State::Down
                } else {
                    State::Broken {
                        why: why.to_string(),
                        at: Instant::now(),
                    }
                };
                guard.deadline = None;
                drop(guard);
                available.notify_all();
                reaper_wake.notify_all();
            }
        });
    }

    /// The worker, for one clip. It is waited for when it hears another or loads on demand,
    /// as long as `wait`.
    fn take(&self, wait: Duration) -> Result<Running, Deaf> {
        let until = Instant::now() + wait;
        let mut guard = locked(&self.shared);
        loop {
            match std::mem::replace(&mut guard.state, State::Hearing) {
                State::Up(running) => {
                    guard.deadline = None;
                    return Ok(running);
                }
                State::Hearing => {
                    let left = until.saturating_duration_since(Instant::now());
                    if left.is_zero() {
                        return Err(Deaf::Busy);
                    }
                    let (next, result) = self
                        .available
                        .wait_timeout(guard, left)
                        .unwrap_or_else(PoisonError::into_inner);
                    guard = next;
                    if result.timed_out() && matches!(guard.state, State::Hearing) {
                        return Err(Deaf::Busy);
                    }
                }
                State::Loading => {
                    guard.state = State::Loading;
                    let left = until.saturating_duration_since(Instant::now());
                    if left.is_zero() {
                        return Err(Deaf::Loading);
                    }
                    let (next, result) = self
                        .available
                        .wait_timeout(guard, left)
                        .unwrap_or_else(PoisonError::into_inner);
                    guard = next;
                    if result.timed_out() && matches!(guard.state, State::Loading) {
                        return Err(Deaf::Loading);
                    }
                }
                State::Down => {
                    self.start(&mut guard);
                    let left = until.saturating_duration_since(Instant::now());
                    if left.is_zero() {
                        return Err(Deaf::Loading);
                    }
                    let (next, result) = self
                        .available
                        .wait_timeout(guard, left)
                        .unwrap_or_else(PoisonError::into_inner);
                    guard = next;
                    if result.timed_out() && matches!(guard.state, State::Loading) {
                        return Err(Deaf::Loading);
                    }
                }
                State::Broken { why, at } => {
                    if at.elapsed() >= TRIED_AGAIN_AFTER {
                        self.start(&mut guard);
                        let left = until.saturating_duration_since(Instant::now());
                        if left.is_zero() {
                            return Err(Deaf::Loading);
                        }
                        let (next, result) = self
                            .available
                            .wait_timeout(guard, left)
                            .unwrap_or_else(PoisonError::into_inner);
                        guard = next;
                        if result.timed_out() && matches!(guard.state, State::Loading) {
                            return Err(Deaf::Loading);
                        }
                    } else {
                        guard.state = State::Broken {
                            why: why.clone(),
                            at,
                        };
                        return Err(Deaf::Failed(why));
                    }
                }
            }
        }
    }

    /// Writes a clip where the worker reads it, for the owner's eyes only.
    fn written(&self, clip: Clip<'_>) -> std::io::Result<PathBuf> {
        let number = self.clips.fetch_add(1, Ordering::Relaxed);
        let name = format!(
            "clarp-heard-{}-{number}{}",
            std::process::id(),
            suffix(clip.content_type)
        );
        let path = self.worker.scratch.join(name);
        let mut file = match std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&path)
        {
            Ok(file) => file,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                std::fs::create_dir_all(&self.worker.scratch)?;
                std::fs::OpenOptions::new()
                    .write(true)
                    .create_new(true)
                    .mode(0o600)
                    .open(&path)?
            }
            Err(error) => return Err(error),
        };
        file.write_all(clip.audio)?;
        file.flush()?;
        Ok(path)
    }

    /// Only an already-loaded, idle worker may probe; probing never starts a model.
    pub fn probe(&self, clip: Clip<'_>) -> Option<f64> {
        let mut running = {
            let mut guard = locked(&self.shared);
            if !matches!(guard.state, State::Up(_)) {
                return None;
            }
            guard.deadline = None;
            match std::mem::replace(&mut guard.state, State::Hearing) {
                State::Up(r) => r,
                _ => unreachable!(),
            }
        };
        let Ok(path) = self.written(clip) else {
            self.park_up(running, false);
            return None;
        };
        let id = format!("p{}", self.clips.load(Ordering::Relaxed));
        let request = json!({"op":"probe","id":id,"path":path});
        let answer = running
            .say(&request)
            .map_err(|_| Unheard::Gone(ENDED))
            .and_then(|()| running.reply(&id, Duration::from_secs(6)));
        if matches!(answer, Err(Unheard::Gone(_))) {
            drop(running);
            self.mark_down();
            let _ = std::fs::remove_file(path);
            return None;
        }
        self.park_up(running, false);
        let _ = std::fs::remove_file(path);
        answer
            .ok()
            .and_then(|v| v["seconds"].as_f64())
            .filter(|s| s.is_finite() && *s > 0.)
    }

    /// Asks the worker for one clip.
    fn ask(
        &self,
        running: &mut Running,
        path: &Path,
        asked: Asked<'_>,
        observed: &mut Option<String>,
    ) -> Result<Vec<Segment>, Unheard> {
        let id = format!("c{}", self.clips.load(Ordering::Relaxed));
        let mut request = json!({
            "op": "transcribe",
            "id": id,
            "path": path.to_string_lossy(),
            "prompt": asked.listen_for,
            "beam_size": self.worker.beam_size.max(1),
        });
        if let Some(language) = asked.language.filter(|language| !language.is_empty()) {
            request["language"] = json!(language);
        }
        if running.say(&request).is_err() {
            return Err(Unheard::Gone(ENDED));
        }
        *observed = Some(
            asked
                .language
                .or(self.worker.language.as_deref())
                .unwrap_or("auto")
                .to_string(),
        );
        let said = running.reply(&id, self.worker.hear_within)?;
        let pieces = said["segments"].as_array().cloned().unwrap_or_default();
        Ok(pieces
            .iter()
            .map(|piece| Segment {
                text: piece["text"].as_str().unwrap_or("").to_string(),
                no_speech_prob: piece["no_speech_prob"].as_f64().unwrap_or(0.0),
            })
            .collect())
    }
}

impl Listener for Whisper {
    fn hear_observed(
        &self,
        clip: Clip<'_>,
        asked: Asked<'_>,
        observed: &mut crate::listen::Observation,
    ) -> Result<Heard, Deaf> {
        let mut running = self.take(asked.wait)?;
        let started = Instant::now();
        let path = match self.written(clip) {
            Ok(path) => path,
            Err(error) => {
                self.park_up(running, false);
                return Err(Deaf::Failed(format!(
                    "the clip could not be written for the transcription worker: {error}"
                )));
            }
        };
        let answered = self.ask(&mut running, &path, asked, &mut observed.handed);
        let result = match answered {
            Ok(segments) => {
                self.park_up(running, false);
                Ok(Heard {
                    segments,
                    seconds: started.elapsed().as_secs_f64(),
                })
            }
            Err(Unheard::Said(why)) => {
                self.park_up(running, false);
                Err(Deaf::Failed(why))
            }
            Err(Unheard::Gone(why)) => {
                // Gone or stuck: it is ended, and the next clip starts another.
                drop(running);
                self.mark_down();
                Err(Deaf::Failed(why.to_string()))
            }
        };
        let _ = std::fs::remove_file(&path);
        result
    }

    fn ready(&self) -> bool {
        matches!(locked(&self.shared).state, State::Up(_) | State::Hearing)
    }
}

impl Drop for Whisper {
    fn drop(&mut self) {
        // The worker goes with the engine. One that is still loading ends when it has.
        let old = {
            let mut guard = locked(&self.shared);
            guard.shutdown = true;
            guard.deadline = None;
            std::mem::replace(&mut guard.state, State::Down)
        };
        drop(old);
        self.available.notify_all();
        self.reaper_wake.notify_all();
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
#[path = "whisper_tests.rs"]
mod tests;
