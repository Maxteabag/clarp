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
mod tests {
    use std::os::unix::fs::PermissionsExt;
    use std::sync::atomic::AtomicU32;

    use super::*;

    static PLACES: AtomicU32 = AtomicU32::new(0);

    #[test]
    fn speech_child_drops_the_host_token() {
        if crate::run_with_fixture_host_token("whisper::tests::speech_child_drops_the_host_token") {
            return;
        }
        let script = "test -z \"${CLARP_HOST_TOKEN+x}\" || exit 9";
        let mut worker = Worker::new("/bin/sh", "synthetic");
        worker.args = vec![
            "-c".into(),
            format!("{script}; read -r line; echo '{{\"event\":\"ready\"}}'; read -r line"),
        ];
        worker.load_within = Duration::from_secs(3);
        assert!(load(&worker).is_ok());
    }

    #[test]
    fn a_model_is_given_half_the_cores_four_at_most_and_one_at_least() {
        let given: Vec<u32> = [0, 1, 2, 3, 4, 6, 8, 9, 64]
            .into_iter()
            .map(threads_for)
            .collect();
        assert_eq!(given, [1, 1, 1, 1, 2, 3, 4, 4, 4]);
    }

    /// A worker that hears nothing and answers as the real one does: how many bytes the clip
    /// has, and a piece it is not sure was speech. What it is prompted with says how it
    /// misbehaves. (A line with a backslash in it is written with `printf`: what `echo`
    /// makes of one differs from shell to shell.)
    const STAND_IN: &str = r#"#!/bin/sh
while IFS= read -r line; do
  case "$line" in
    *'"op":"load"'*)
      case "$line" in
        *'"model_source":"broken"'*|*'/broken"'*)
          printf '%s\n' '{"event":"load_error","error":"no such model\n  File \"worker.py\", line 1"}'
          exit 1 ;;
      esac
      echo 'a line that is no JSON'
      echo '{"event":"ready"}' ;;
    *'"op":"transcribe"'*)
      id=${line#*\"id\":\"}; id=${id%%\"*}
      path=${line#*\"path\":\"}; path=${path%%\"*}
      case "$line" in
        *'"prompt":"fail"'*) echo "{\"id\":\"$id\",\"error\":\"synthetic failure\"}" ;;
        *'"prompt":"die"'*) exit 3 ;;
        *)
          case "$line" in *'"prompt":"slow"'*) sleep 1 ;; esac
          bytes=$(wc -c < "$path" | tr -d ' ')
          language=none
          case "$line" in *'"language":"nb"'*) language=nb ;; esac
          echo "{\"id\":\"stale\",\"segments\":[]}"
          echo "{\"id\":\"$id\",\"segments\":[{\"text\":\" heard $bytes bytes in $language.\",\"no_speech_prob\":0.1},{\"text\":\" noise\",\"no_speech_prob\":0.9}]}" ;;
      esac ;;
    *'"op":"quit"'*) exit 0 ;;
  esac
done
"#;

    struct Place {
        dir: PathBuf,
    }

    impl Place {
        fn new() -> Self {
            let number = PLACES.fetch_add(1, Ordering::SeqCst);
            let dir = std::env::temp_dir().join(format!(
                "clarp-whisper-test-{}-{number}",
                std::process::id()
            ));
            let _ = std::fs::remove_dir_all(&dir);
            std::fs::create_dir_all(dir.join("clips")).unwrap();
            let script = dir.join("worker.sh");
            std::fs::write(&script, STAND_IN).unwrap();
            std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
            Self { dir }
        }

        fn worker(&self, model: &str) -> Worker {
            Worker {
                args: vec![self.dir.join("worker.sh").to_string_lossy().to_string()],
                scratch: self.dir.join("clips"),
                load_within: Duration::from_secs(30),
                hear_within: Duration::from_secs(30),
                ..Worker::new("sh", model)
            }
        }

        fn clips(&self) -> usize {
            std::fs::read_dir(self.dir.join("clips")).unwrap().count()
        }
    }

    impl Drop for Place {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.dir);
        }
    }

    fn clip() -> Clip<'static> {
        Clip {
            audio: b"made-up audio",
            content_type: "audio/mp4",
        }
    }

    fn asked(listen_for: &str, wait_ms: u64) -> Asked<'_> {
        Asked {
            listen_for,
            language: None,
            wait: Duration::from_millis(wait_ms),
        }
    }

    fn until(what: &str, mut holds: impl FnMut() -> bool) {
        let end = Instant::now() + Duration::from_secs(20);
        while !holds() {
            assert!(Instant::now() < end, "waited in vain for {what}");
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    #[test]
    fn an_installed_variant_loads_before_its_first_clip() {
        let place = Place::new();
        let default = Whisper::new(place.worker("small.en"));
        let variant = default
            .installed_variant("faster-whisper:medium", &place.dir, None)
            .unwrap();
        assert!(variant.ready());
        assert!(!default.ready());
        let mut observed = crate::listen::Observation::default();
        let heard = variant
            .hear_observed(clip(), asked("", 0), &mut observed)
            .unwrap();
        assert_eq!(observed.handed.as_deref(), Some("auto"));
        assert!(heard.segments[0].text.contains("13 bytes"));
        let broken =
            default.installed_variant("faster-whisper:broken", &place.dir.join("broken"), None);
        assert!(matches!(broken, Err(Deaf::Failed(why)) if why.contains("no such model")));
    }

    #[test]
    fn a_worker_loads_its_model_and_then_hears_clips() {
        let place = Place::new();
        let whisper = Whisper::new(place.worker("small.en"));
        assert!(!whisper.ready());
        // The first clip starts the worker, and is told that it is loading.
        assert_eq!(whisper.hear(clip(), asked("", 0)), Err(Deaf::Loading));
        until("the model to be loaded", || whisper.ready());
        let heard = whisper.hear(clip(), asked("Clarp, Maximus", 0)).unwrap();
        assert_eq!(
            heard.segments,
            [
                Segment {
                    text: " heard 13 bytes in none.".to_string(),
                    no_speech_prob: 0.1
                },
                Segment {
                    text: " noise".to_string(),
                    no_speech_prob: 0.9
                },
            ]
        );
        assert!(heard.seconds >= 0.0);
        assert_eq!(place.clips(), 0, "a clip that was heard is not kept");
        // A clip can say which language is spoken in it.
        let other = Asked {
            language: Some("nb"),
            ..asked("", 0)
        };
        let heard = whisper.hear(clip(), other).unwrap();
        assert_eq!(heard.segments[0].text, " heard 13 bytes in nb.");
        assert!(whisper.ready());
    }

    #[test]
    fn a_worker_started_ahead_is_ready_when_the_first_clip_comes() {
        let place = Place::new();
        let whisper = Whisper::new(place.worker("small.en"));
        whisper.warm();
        until("the model to be loaded", || whisper.ready());
        assert!(whisper.hear(clip(), asked("", 0)).is_ok());
    }

    #[test]
    fn one_clip_is_heard_at_a_time_and_the_next_waits_or_is_told_busy() {
        let place = Place::new();
        let whisper = Arc::new(Whisper::new(place.worker("small.en")));
        whisper.warm();
        until("the model to be loaded", || whisper.ready());
        let slow = {
            let whisper = Arc::clone(&whisper);
            std::thread::spawn(move || whisper.hear(clip(), asked("slow", 0)))
        };
        until("the slow clip to be taken", || {
            matches!(locked(&whisper.shared).state, State::Hearing)
        });
        // Who does not wait is told it is busy; who waits long enough is heard after.
        assert_eq!(whisper.hear(clip(), asked("", 0)), Err(Deaf::Busy));
        assert!(whisper.hear(clip(), asked("", 20_000)).is_ok());
        assert!(slow.join().unwrap().is_ok());
        assert_eq!(place.clips(), 0);
    }

    #[test]
    fn a_worker_that_says_why_stays_and_one_that_dies_is_started_again() {
        let place = Place::new();
        let whisper = Whisper::new(place.worker("small.en"));
        whisper.warm();
        until("the model to be loaded", || whisper.ready());
        assert_eq!(
            whisper.hear(clip(), asked("fail", 0)),
            Err(Deaf::Failed("synthetic failure".to_string()))
        );
        assert!(whisper.ready(), "it said why: it is as good as before");
        assert!(whisper.hear(clip(), asked("", 0)).is_ok());
        // It falls over in the middle of a clip.
        assert_eq!(
            whisper.hear(clip(), asked("die", 0)),
            Err(Deaf::Failed(ENDED.to_string()))
        );
        assert!(!whisper.ready());
        assert_eq!(place.clips(), 0, "the clip it died over is removed too");
        // The next clip starts another worker.
        assert_eq!(whisper.hear(clip(), asked("", 0)), Err(Deaf::Loading));
        until("the model to be loaded again", || whisper.ready());
        assert!(whisper.hear(clip(), asked("", 0)).is_ok());
    }

    #[test]
    fn a_model_that_does_not_load_is_said_so_and_a_worker_that_is_not_there_too() {
        let place = Place::new();
        let whisper = Whisper::new(place.worker("broken"));
        whisper.warm();
        until("the load to fail", || {
            matches!(locked(&whisper.shared).state, State::Broken { .. })
        });
        assert_eq!(
            whisper.hear(clip(), asked("", 0)),
            Err(Deaf::Failed(
                "the transcription model did not load: no such model".to_string()
            ))
        );
        assert!(!whisper.ready());

        let nowhere = Worker::new(place.dir.join("no-such-program"), "small.en");
        let whisper = Whisper::new(nowhere);
        whisper.warm();
        until("the start to fail", || {
            matches!(locked(&whisper.shared).state, State::Broken { .. })
        });
        let Err(Deaf::Failed(why)) = whisper.hear(clip(), asked("", 0)) else {
            panic!("a worker that is not there hears nothing");
        };
        assert!(
            why.starts_with("the transcription worker could not be started"),
            "{why}"
        );
    }

    fn fake_python_worker(place: &Place, idle_after: Option<Duration>) -> Worker {
        let script = concat!(env!("CARGO_MANIFEST_DIR"), "/../../tools/whisper-worker.py");
        Worker {
            args: vec![script.to_string()],
            env: vec![("CLARP_WHISPER_FAKE".into(), "1".into())],
            scratch: place.dir.join("clips"),
            load_within: Duration::from_secs(30),
            hear_within: Duration::from_secs(30),
            idle_after,
            ..Worker::new("python3", "small.en")
        }
    }

    #[test]
    fn worker_defaults_to_ten_minute_idle_timeout() {
        let worker = Worker::new("python3", "small.en");
        assert_eq!(worker.idle_after, Some(Duration::from_secs(600)));
    }

    #[test]
    fn lazy_start_idle_unload_and_transparent_respawn_with_fake_worker() {
        let place = Place::new();
        let whisper = Whisper::new(fake_python_worker(&place, Some(Duration::from_millis(80))));

        // Starts completely down with no worker process spawned.
        assert!(!whisper.ready());
        assert!(matches!(locked(&whisper.shared).state, State::Down));

        // First transcription lazily spawns the worker, waits for readiness, and succeeds.
        let first = whisper.hear(clip(), asked("", 10_000)).unwrap();
        assert_eq!(first.segments[0].text, " fake transcript.");
        assert!(whisper.ready());
        let first_pid = match &locked(&whisper.shared).state {
            State::Up(running) => running.child.id(),
            _ => panic!("expected worker to be Up right after transcription"),
        };

        // Once idle_after elapses with no clips, the reaper cleanly unloads to State::Down.
        until("idle worker to unload", || {
            let guard = locked(&whisper.shared);
            matches!(guard.state, State::Down) && !guard.reaper_running
        });
        assert!(!whisper.ready());
        #[cfg(target_os = "linux")]
        assert!(
            !Path::new(&format!("/proc/{first_pid}")).exists(),
            "idle-reaped worker pid {first_pid} must be exited and reaped"
        );

        // Next transcription transparently respawns a fresh worker and succeeds.
        let second = whisper.hear(clip(), asked("", 10_000)).unwrap();
        assert_eq!(second.segments[0].text, " fake transcript.");
        assert!(whisper.ready());
        let second_pid = match &locked(&whisper.shared).state {
            State::Up(running) => running.child.id(),
            _ => panic!("expected respawned worker to be Up"),
        };
        assert_ne!(first_pid, second_pid);

        // Unloads cleanly a second time after going idle again.
        until("respawned worker to unload after idle", || {
            let guard = locked(&whisper.shared);
            matches!(guard.state, State::Down) && !guard.reaper_running
        });
        assert!(!whisper.ready());
    }

    #[test]
    fn activity_resets_idle_deadline_and_none_pins_worker() {
        let place = Place::new();
        // Activity before idle_after keeps the same worker alive without respawning.
        let active = Whisper::new(fake_python_worker(&place, Some(Duration::from_millis(350))));
        assert!(active.hear(clip(), asked("", 10_000)).is_ok());
        let pid = match &locked(&active.shared).state {
            State::Up(running) => running.child.id(),
            _ => panic!("expected worker Up"),
        };
        for _ in 0..3 {
            std::thread::sleep(Duration::from_millis(150));
            assert!(active.hear(clip(), asked("", 10_000)).is_ok());
            let current_pid = match &locked(&active.shared).state {
                State::Up(running) => running.child.id(),
                _ => panic!("expected worker Up during active use"),
            };
            assert_eq!(current_pid, pid, "activity must reset the idle deadline");
        }
        until("active worker to unload once silent", || {
            matches!(locked(&active.shared).state, State::Down)
        });

        // `idle_after: None` pins the worker with no idle reaper spawned.
        let pinned = Whisper::new(fake_python_worker(&place, None));
        assert!(pinned.hear(clip(), asked("", 10_000)).is_ok());
        std::thread::sleep(Duration::from_millis(120));
        {
            let guard = locked(&pinned.shared);
            assert!(matches!(guard.state, State::Up(_)));
            assert!(!guard.reaper_running);
        }
        assert!(pinned.ready());
    }
}
