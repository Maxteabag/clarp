use std::fs::OpenOptions;
use std::io::{self, BufRead, BufReader, Read, Write};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use clarp_shim::lane::{LOGIN_CHANGED, Lifecycle, Status, owner_group, owner_lock};
use serde::Serialize;
use serde::de::DeserializeOwned;

use super::room::make_room;
use super::{
    ENDED_WAIT, LEAVE_WAIT, LEAVING_LOOK, LoginChanged, MAX_STATE, Place, RELEASE_LOOK,
    ROOM_INSPECT_WAIT, RPC_TIMEOUT, Room, TURN_LEAVE_WAIT, Tool, gate, holder, scope, turn_file,
};

/// An agent's lane of one tool, as the Host reaches it: its control socket in the run folder.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Endpoint {
    pub(super) tool: Tool,
    pub(super) socket: PathBuf,
}

impl Endpoint {
    pub(crate) fn of(tool: Tool, run: &Path, agent_id: &str) -> Self {
        Self {
            tool,
            socket: run.join(format!("{agent_id}{}", tool.suffix())),
        }
    }

    /// The lane a socket in the run folder is, by its name.
    pub(super) fn found(socket: PathBuf) -> Option<Self> {
        let name = socket.file_name()?.to_str()?;
        let tool = Tool::ALL
            .into_iter()
            .find(|tool| name.ends_with(tool.suffix()))?;
        Some(Self { tool, socket })
    }

    pub(crate) fn socket(&self) -> &Path {
        &self.socket
    }

    /// The turn file of this lane's agent, named from its socket.
    pub(crate) fn turn_file(&self, run: &Path) -> PathBuf {
        turn_file(run, self.agent().unwrap_or("lane"))
    }

    /// The agent this lane is of, from its socket's name.
    pub(super) fn agent(&self) -> Option<&str> {
        self.socket
            .file_name()
            .and_then(|name| name.to_str())
            .and_then(|name| name.strip_suffix(self.tool.suffix()))
    }

    /// Decides whether the lane that runs is used for `thread` with options of `digest`: one
    /// started otherwise (another thread, other options, or what `kept` says the tool keeps from
    /// an earlier turn) is retired while idle; one that still runs work is used as it is, for
    /// its own thread. Before a new lane starts, room is made for it within `room`. Where every
    /// place runs work, a lane that is `needed` (a native goal's) still starts and counts; any
    /// other is not started (`Place::Full`), so the limits hold (issue 786).
    pub(crate) fn place(
        &self,
        run: &Path,
        thread: Option<&str>,
        digest: &str,
        kept: impl FnOnce(&Status) -> bool,
        room: Room,
        needed: bool,
    ) -> io::Result<Place> {
        self.place_within(run, (thread, digest), kept, room, needed, LEAVE_WAIT)
    }

    /// [`Self::place`], waiting at most `bound` for a lane that must make way to let go.
    pub(super) fn place_within(
        &self,
        run: &Path,
        (thread, digest): (Option<&str>, &str),
        kept: impl FnOnce(&Status) -> bool,
        room: Room,
        needed: bool,
        bound: Duration,
    ) -> io::Result<Place> {
        let mut look = self.inspect();
        // Nobody listens on its socket, and its owner lock is held: a lane on its way out
        // (retired, idle, or refused for its login: it stops answering before it ends its tool,
        // and lets go of the lock up to seconds later), or one that is starting (every lane takes
        // its lock before it binds its socket; OpenCode's starts its server in between, about
        // 1.5 s). It is waited for, at most TURN_LEAVE_WAIT since a turn may stand behind this
        // start, until its lock is let go, or its socket answers, and then looked at as any
        // lane that answers. It is never ended from here (issue 860).
        if matches!(&look, Err(error) if gone(error)) && !self.released()? {
            let seen = Instant::now();
            look = self.answers_or_lets_go(seen + TURN_LEAVE_WAIT.min(bound), look);
            // Neither let go nor answered: the turn goes on without it, and a lane that hangs
            // while leaving is ended in the background, no turn waiting on it (issue 861).
            if matches!(&look, Err(error) if gone(error)) && !self.released()? {
                self.end_if_hung_later(seen);
            }
        }
        if let Ok(state) = look {
            let same_thread = state.thread == thread.unwrap_or_default();
            if same_thread && state.options == digest && !kept(&state) {
                return Ok(Place::Kept);
            }
            // A lane that does not let go in time has been ended with its tool, where it may
            // be; the look at its owner lock below says whether it has gone. One that holds this
            // turn's conversation is retired as a turn's must be, never run beside (one writer);
            // one of another thread is retired while the turn waits at most TURN_LEAVE_WAIT,
            // and carries on without it (issue 861).
            let retired = if same_thread {
                self.retire_for_a_turn_within(bound, TURN_LEAVE_WAIT.min(bound))
            } else {
                self.retire_beside(bound, TURN_LEAVE_WAIT.min(bound))
            };
            if retired.is_err() {
                return if same_thread {
                    Ok(Place::Kept)
                } else {
                    Err(io::Error::other(format!(
                        "the {} lane owns another thread",
                        self.tool.name()
                    )))
                };
            }
        }
        if !self.released()? {
            return Err(io::Error::other(format!(
                "the {} lane owner has not disconnected",
                self.tool.name()
            )));
        }
        std::fs::create_dir_all(run)?;
        // A needed lane is let start whatever room was made, and counts.
        if let Some(admission) = make_room(run, self, room, needed) {
            Ok(Place::Free(admission))
        } else {
            // Said, so a turn that ran cold for want of a place is known in the Host's log.
            eprintln!(
                "clarp-host: no place for the {} lane of {}: no idle lane that may leave for it made room; its turn runs in a process of its own",
                self.tool.name(),
                self.agent().unwrap_or("an agent"),
            );
            Ok(Place::Full)
        }
    }

    /// Waits until `until` for a lane nobody answers for while its owner lock is held: until the
    /// lock is let go (it was leaving), or its socket answers (it was starting), whichever comes
    /// first. Never ends it. What the lane answered, or `missing` (the look that found nobody)
    /// where it did not.
    fn answers_or_lets_go(
        &self,
        until: Instant,
        missing: io::Result<Status>,
    ) -> io::Result<Status> {
        loop {
            if self.released()? {
                return missing;
            }
            let left = until.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return missing;
            }
            if self.socket.exists()
                && let Ok(state) = self
                    .connect(&Lifecycle::Inspect, left)
                    .and_then(|stream| replied::<Status>(&mut BufReader::new(stream), self.tool))
            {
                return Ok(state);
            }
            std::thread::sleep(left.min(RELEASE_LOOK));
        }
    }

    pub(crate) fn inspect(&self) -> io::Result<Status> {
        self.ask(&Lifecycle::Inspect)
    }

    /// What the lane answers what it is, and which instance of it answered ([`gate::Instance`]):
    /// `None` where its socket file changed while the connection was made. Bounded by
    /// [`ROOM_INSPECT_WAIT`] so a hung lane never stalls a start's room scan for 30 s.
    pub(super) fn inspect_seen(&self) -> io::Result<(Status, Option<gate::Instance>)> {
        let before = gate::identity(&self.socket);
        let stream = self.connect(&Lifecycle::Inspect, ROOM_INSPECT_WAIT)?;
        let seen = gate::Instance::reached(&self.socket, before, &stream);
        let state = replied(&mut BufReader::new(stream), self.tool)?;
        Ok((state, seen))
    }

    /// One request, and the state the lane answers with, read as `T`.
    pub(crate) fn ask<T: DeserializeOwned>(&self, request: &impl Serialize) -> io::Result<T> {
        let stream = self.connect(request, RPC_TIMEOUT)?;
        replied(&mut BufReader::new(stream), self.tool)
    }

    /// What the lane is, asked without blocking a thread: a connect that cannot be taken (the
    /// lane's queue is full, or nothing listens) fails or waits as a future, so the one who asks
    /// bounds the whole of it with a deadline.
    pub(super) async fn inspect_async(&self) -> io::Result<Status> {
        use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt};
        let mut stream = tokio::net::UnixStream::connect(&self.socket).await?;
        let mut request = serde_json::to_vec(&Lifecycle::Inspect).map_err(io::Error::other)?;
        request.push(b'\n');
        stream.write_all(&request).await?;
        let mut answer = Vec::new();
        tokio::io::BufReader::new(stream)
            .take(MAX_STATE)
            .read_until(b'\n', &mut answer)
            .await?;
        replied(&mut answer.as_slice(), self.tool)
    }

    /// Losing a watcher says nothing about thread ownership. The agent must
    /// reconcile it with the lane lock/claim before choosing another launcher.
    pub(crate) fn watch<T: DeserializeOwned>(
        &self,
        request: &impl Serialize,
        mut observe: impl FnMut(T) -> bool,
    ) -> io::Result<()> {
        let stream = self.connect(request, RPC_TIMEOUT)?;
        let mut input = BufReader::new(stream);
        if !observe(replied(&mut input, self.tool)?) {
            return Ok(());
        }
        input.get_ref().set_read_timeout(None)?;
        loop {
            let state =
                serde_json::from_slice(&line(&mut input, self.tool)?).map_err(io::Error::other)?;
            if !observe(state) {
                return Ok(());
            }
        }
    }

    /// Asks an idle lane to leave and waits at most `bound` for it to have gone: `true` once its
    /// owner lock is free. It is asked what it does first, and never ended while it works: a
    /// lane busy with a turn may be slow to answer (Codex loads a long conversation for up to
    /// 25 s), and a slow answer is no sign of a lane on its way out (review of 25 Nov 2026).
    /// - A lane that answers it works, or does not say, is asked to leave and may refuse, which
    ///   is an error; one that is slow to answer is an error too. Either is waited for, never
    ///   ended.
    /// - A lane that said it was idle answers a retirement only once it has gone, so its answer
    ///   is waited for within the bound; one that has not let go by then is ended with its tool
    ///   ([`Self::let_go_within`]).
    /// - A socket nobody listens on any more is a lane on its way out: it stops answering before
    ///   it ends its tool. It too is ended once the bound has passed.
    ///
    /// `false`: the lane has not let go, and was not ended, or even that did not free it.
    pub(crate) fn retire_within(&self, bound: Duration) -> io::Result<bool> {
        if self.released()? {
            return Ok(true);
        }
        let until = Instant::now() + bound;
        let asked = self
            .connect(&Lifecycle::Inspect, bound)
            .and_then(|stream| replied::<Status>(&mut BufReader::new(stream), self.tool));
        let idle = match asked {
            Ok(state) => state.working == Some(false) && state.claim.is_none(),
            Err(error) if gone(&error) => return self.let_go_within(until, true),
            Err(error) => return Err(error),
        };
        let left = until.saturating_duration_since(Instant::now());
        let retired = self
            .connect(&Lifecycle::Retire, left)
            .and_then(|stream| replied::<Status>(&mut BufReader::new(stream), self.tool));
        match retired {
            Ok(_) => {}
            Err(error) if gone(&error) => {}
            Err(error) if idle && unanswered(&error) => {}
            Err(error) => return Err(error),
        }
        self.let_go_within(until, idle)
    }

    /// Waits until `until` for a lane on its way out to let go of its owner lock. One that has
    /// not by then is ended with its tool, where `may_end` says it may be (it said it was idle,
    /// or it stopped answering on its way out): by its own systemd scope ([`scope`]), which
    /// holds the lane and every process it started; where it has none, by its tool's process
    /// group and its own id. The lane's id is the lock's holder as the kernel names it
    /// ([`holder`]), never the lock file's words alone, and never a name or a pattern. Said once
    /// in the Host's log, and given a moment to be gone. `true`: the lock is free.
    pub(crate) fn let_go_within(&self, until: Instant, may_end: bool) -> io::Result<bool> {
        if self.released_by(until)? {
            return Ok(true);
        }
        let name = self
            .socket
            .file_name()
            .map(|name| name.to_string_lossy().into_owned())
            .unwrap_or_default();
        if !may_end {
            eprintln!(
                "clarp-host: the {} lane {name} did not let go in time; it said it works, or \
                 did not say, so it is left as it is",
                self.tool.name()
            );
            return Ok(false);
        }
        // The lock's holder now, from the kernel: the lock file may still name the lane before
        // this one, which wrote it before this one took the lock and wrote its own.
        let lock = owner_lock(&self.socket);
        let Some(pid) = holder::of(&lock).filter(|pid| may_signal(*pid)) else {
            eprintln!(
                "clarp-host: the {} lane {name} did not let go in time and no process of it \
                 holds its lock; it is left as it is",
                self.tool.name()
            );
            return self.released();
        };
        // A handle on that process, opened before the holder is looked at again: from here it
        // names this process whatever its id comes to name, and the second look shows that it
        // held the lock when the handle was opened.
        let Ok(process) = handle_on(pid) else {
            return self.released();
        };
        if holder::of(&lock) != Some(pid) {
            return self.released();
        }
        // Its own scope ends the lane and its tool together, whatever their process groups: a
        // tool that hangs may not read the end of its input, and with only the lane's process
        // gone it would write the conversation beside the lane or turn that comes next. Where
        // it has no scope of its own (started outside systemd), its tool's group goes first,
        // while the lane is still that group leader's parent, then the lane. Its tool also ends
        // with the lane by itself: the lane starts it with a death signal (`tool-child`).
        let found = scope::of_process(pid);
        // The scope was read by the id: had the process ended meanwhile, the id might have
        // named a process of another lane's scope. Its handle says whether it still lives.
        if process.as_ref().is_some_and(ended) {
            return self.released();
        }
        let how = match found {
            Some(unit) if scope::end(&unit) => {
                format!("its scope {unit} is ended, its tool with it")
            }
            unended => {
                let group = owner_group(&self.socket)
                    .filter(|group| may_signal(*group) && holder::leads_for(*group, pid));
                if let Some(group) = group {
                    signal(group, true);
                }
                match &process {
                    #[cfg(target_os = "linux")]
                    Some(handle) => {
                        let _ = rustix::process::pidfd_send_signal(
                            handle,
                            rustix::process::Signal::KILL,
                        );
                    }
                    #[cfg(not(target_os = "linux"))]
                    Some(_) => signal(pid, false),
                    None => signal(pid, false),
                }
                let tool = group.map_or_else(
                    || "its tool leads no group of its own any more".to_owned(),
                    |group| format!("its tool's process group {group}"),
                );
                let why = unended.map_or_else(
                    || "it runs in no scope of its own".to_owned(),
                    |unit| format!("its scope {unit} could not be ended"),
                );
                format!("{why}, so its process {pid} is ended, and {tool}")
            }
        };
        eprintln!(
            "clarp-host: the {} lane {name} did not let go in time; {how}",
            self.tool.name()
        );
        self.released_by(Instant::now() + ENDED_WAIT)
    }

    /// Looks at the owner lock until it is free or `until` has passed. A lock cannot be waited
    /// for with a deadline, so it is looked at again and again, for a bounded time.
    pub(super) fn released_by(&self, until: Instant) -> io::Result<bool> {
        loop {
            if self.released()? {
                return Ok(true);
            }
            let left = until.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return Ok(false);
            }
            std::thread::sleep(left.min(RELEASE_LOOK));
        }
    }

    /// Waits at most `bound` for a lane on its way out to let go of its owner lock, its own proof
    /// that it has gone, and never ends it: what a turn waits for (with [`TURN_LEAVE_WAIT`])
    /// before it starts the lane in its place. `true`: the lock is free.
    pub(crate) fn gone_within(&self, bound: Duration) -> io::Result<bool> {
        let seen = Instant::now();
        let gone = self.released_by(seen + bound)?;
        if !gone {
            self.end_if_hung_later(seen);
        }
        Ok(gone)
    }

    /// The end of a lane that hangs while leaving, which a turn gave up on without ending it
    /// (issue 861): once [`LEAVE_WAIT`] has passed since it was seen leaving, it is ended, on a
    /// thread of its own that no turn waits on, only if its socket still does not answer and its
    /// owner lock is still held. A lane that answers by then (one that was starting) is never
    /// ended. One such watch per lane at a time.
    pub(crate) fn end_if_hung_later(&self, seen: Instant) {
        static WATCHED: std::sync::LazyLock<std::sync::Mutex<std::collections::HashSet<PathBuf>>> =
            std::sync::LazyLock::new(Default::default);
        let watched = |socket: &Path, add: bool| {
            let mut set = WATCHED
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if add {
                set.insert(socket.to_owned())
            } else {
                set.remove(socket)
            }
        };
        if !watched(&self.socket, true) {
            return;
        }
        let lane = self.clone();
        let spawned = std::thread::Builder::new()
            .name("lane-hung-end".into())
            .spawn(move || {
                lane.end_if_hung_at(seen + LEAVE_WAIT);
                watched(&lane.socket, false);
            });
        if spawned.is_err() {
            watched(&self.socket, false);
        }
    }

    /// What [`Self::end_if_hung_later`] does at `at`: `true` when it ended the lane.
    pub(super) fn end_if_hung_at(&self, at: Instant) -> bool {
        if self.released_by(at).unwrap_or(true) {
            return false;
        }
        let silent = matches!(self.inspect(), Err(error) if gone(&error));
        if !silent || self.released().unwrap_or(true) {
            return false;
        }
        eprintln!(
            "clarp-host: the {} lane hung while leaving for {} s; it is ended",
            self.tool.name(),
            LEAVE_WAIT.as_secs()
        );
        self.let_go_within(Instant::now(), true).unwrap_or(false)
    }

    /// Retires a lane of another thread, within `bound`, on a thread of its own: the caller waits
    /// at most `wait` for its answer, and goes on without it after that, while the retirement
    /// carries on. An error when it refused, or had not let go by then.
    fn retire_beside(&self, bound: Duration, wait: Duration) -> io::Result<bool> {
        let (sender, answer) = std::sync::mpsc::channel();
        let lane = self.clone();
        std::thread::Builder::new()
            .name("lane-retire-beside".into())
            .spawn(move || {
                let _ = sender.send(lane.retire_within(bound));
            })?;
        match answer.recv_timeout(wait) {
            Ok(retired) => retired,
            Err(_) => Err(io::Error::new(
                io::ErrorKind::TimedOut,
                format!("the {} lane is still leaving", self.tool.name()),
            )),
        }
    }

    /// The retirement a turn stands behind: the agent's lane must let go of the conversation
    /// before the turn may write it (one writer), so a lane that refuses because it runs work
    /// is an error and the turn queues, as for [`Self::retire_within`]. The turn's time is
    /// counted from when the lane is seen to begin leaving, its socket gone, which every lane
    /// removes first: [`TURN_LEAVE_WAIT`] from then (the 2 s its own clock gives its tool, and
    /// a second), after which an idle lane is ended with what is left of it, so no end lands
    /// inside its own clean exit or flush. Before it begins leaving (still in its loop), the
    /// wait is capped by [`LEAVE_WAIT`] from the ask, as a retirement's (issue 861).
    pub(crate) fn retire_for_a_turn(&self) -> io::Result<bool> {
        self.retire_for_a_turn_within(LEAVE_WAIT, TURN_LEAVE_WAIT)
    }

    /// [`Self::retire_for_a_turn`] with the cap before leaving and the wait after it given.
    pub(super) fn retire_for_a_turn_within(&self, cap: Duration, after_leaving: Duration) -> io::Result<bool> {
        if self.released()? {
            return Ok(true);
        }
        let capped = Instant::now() + cap;
        let mut asked = self
            .connect(&Lifecycle::Inspect, cap)
            .and_then(|stream| replied::<Status>(&mut BufReader::new(stream), self.tool));
        // Nobody on its socket with its lock held: on its way out, seen now, or starting.
        if matches!(&asked, Err(error) if gone(error)) {
            asked = self.answers_or_lets_go(Instant::now() + after_leaving, asked);
            if matches!(&asked, Err(error) if gone(error)) {
                return if self.released()? {
                    Ok(true)
                } else {
                    self.let_go_within(Instant::now(), true)
                };
            }
        }
        let state = asked?;
        let idle = state.working == Some(false) && state.claim.is_none();
        // The answer to the ask to leave comes once the lane has gone (Claude's) or at once:
        // read beside the wait, which watches the lane itself.
        let (sender, answer) = std::sync::mpsc::channel();
        let lane = self.clone();
        let left = capped.saturating_duration_since(Instant::now());
        let _ = std::thread::Builder::new()
            .name("lane-retire".into())
            .spawn(move || {
                let retired = lane
                    .connect(&Lifecycle::Retire, left)
                    .and_then(|stream| replied::<Status>(&mut BufReader::new(stream), lane.tool));
                let _ = sender.send(retired);
            });
        let mut seen_leaving = None;
        // Whether the lane took the ask (answered it, or went away from it), as
        // retire_within reads it.
        let mut took = false;
        loop {
            if self.released()? {
                return Ok(true);
            }
            match answer.try_recv() {
                Ok(Ok(_)) => took = true,
                Ok(Err(error)) if gone(&error) => took = true,
                Ok(Err(error)) if idle && unanswered(&error) => {}
                Ok(Err(error)) => return Err(error),
                Err(_) => {}
            }
            let now = Instant::now();
            if seen_leaving.is_none() && !self.socket.exists() {
                seen_leaving = Some(now);
            }
            let deadline = seen_leaving.map_or(capped, |seen| seen + after_leaving);
            if now >= deadline {
                // A lane that works, or did not say, is never ended: one that took the ask is
                // left as it is; one that did not answer it did not leave.
                if !idle {
                    if took {
                        return self.let_go_within(now, false);
                    }
                    return Err(io::Error::new(
                        io::ErrorKind::TimedOut,
                        format!("the {} lane did not leave", self.tool.name()),
                    ));
                }
                return self.let_go_within(now, true);
            }
            std::thread::sleep(deadline.saturating_duration_since(now).min(RELEASE_LOOK));
        }
    }

    /// A retirement response only acknowledges the request. The process
    /// releases the owner lock after reaping its tool.
    ///
    /// The look takes the lock shared, for a moment: the lane holds it exclusive, so a lane that
    /// is there still refuses it, while two of the Host's own looks never refuse each other. A
    /// look that took it exclusive made a lane that had left seem there to another thread looking
    /// at the same moment (on a seat switch, while other agents' lanes made room), and a turn's
    /// start of the next lane failed for it (issue 857).
    pub(crate) fn released(&self) -> io::Result<bool> {
        let file = match OpenOptions::new()
            .read(true)
            .write(true)
            .open(owner_lock(&self.socket))
        {
            Ok(file) => file,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(true),
            Err(error) => return Err(error),
        };
        match file.try_lock_shared() {
            Ok(()) => Ok(true),
            Err(std::fs::TryLockError::WouldBlock) => Ok(false),
            Err(std::fs::TryLockError::Error(error)) => Err(error),
        }
    }

    /// Asks an idle lane to leave so another may start in its place, waiting at most `bound` for
    /// it to say it goes or remove its socket (issue #908). Only the instance `seen` is asked.
    pub(super) fn asked_to_leave(&self, seen: gate::Instance, bound: Duration) -> bool {
        if !seen.is_at(&self.socket) {
            return false;
        }
        let Ok(stream) = UnixStream::connect(&self.socket) else {
            return false;
        };
        if !seen.is_reached_by(&self.socket, &stream) {
            return false;
        }
        let Ok(mut stream) = Self::send(stream, &Lifecycle::Retire, LEAVING_LOOK) else {
            return false;
        };
        let until = Instant::now() + bound;
        said_it_goes(&mut stream, self.tool, until, || !seen.is_at(&self.socket))
    }

    /// One request sent, its answer to be read within `wait`.
    fn connect(&self, request: &impl Serialize, wait: Duration) -> io::Result<UnixStream> {
        Self::send(UnixStream::connect(&self.socket)?, request, wait)
    }

    /// One request sent on a connection made, its answer to be read within `wait`.
    fn send(
        mut stream: UnixStream,
        request: &impl Serialize,
        wait: Duration,
    ) -> io::Result<UnixStream> {
        stream.set_read_timeout(Some(wait.max(Duration::from_millis(1))))?;
        stream.set_write_timeout(Some(RPC_TIMEOUT))?;
        serde_json::to_writer(&mut stream, request).map_err(io::Error::other)?;
        stream.write_all(b"\n")?;
        Ok(stream)
    }
}

/// Starts a lane in place of one that has just left (refused for its login, or idle and of
/// another login): a start that fails, which may be one that still found the old lane's owner
/// there a moment after it was seen gone, is tried once more once that owner has let go. All of
/// it within `bound`, counted from before the first try, so a start's own wait and this one
/// never add up: on a turn's path [`TURN_LEAVE_WAIT`]. Never more than twice (issues 857, 860).
pub(crate) fn start_once_more<T>(
    lane: &Endpoint,
    bound: Duration,
    mut start: impl FnMut() -> io::Result<T>,
) -> io::Result<T> {
    let until = Instant::now() + bound;
    match start() {
        Err(first) => {
            if lane.released_by(until).unwrap_or(false) {
                eprintln!(
                    "clarp-host: a {} lane start is tried once more: {first}",
                    lane.tool.name()
                );
                start()
            } else {
                Err(first)
            }
        }
        started => started,
    }
}

/// An attempt is offered to a lane once more when the first offer `first` failed and nothing of
/// it reached the tool (its `spool` is not there): the login changed and the lane left, or an
/// idle lane left between the look and the offer (its own idle time, another agent's room). A
/// lane that refused for its login is on its way out and is waited for; any other may still be
/// there, and is looked at again by `again` rather than waited for.
/// - A chat turn (`turn`) waits at most [`TURN_LEAVE_WAIT`] and ends nothing: a lane that has
///   not let go by then is left to leave on its own (and ended in the background should it
///   hang), and the refusal comes back, so the turn runs in a process of its own (issue 861).
/// - Anything else (a goal's attempt, which no process of its own can run) waits as a
///   retirement does: one that does not let go in time is ended by its process id, and `again`
///   finds out whether it has gone.
pub(crate) fn once_more<T>(
    first: io::Result<T>,
    spool: &Path,
    lane: &Endpoint,
    turn: bool,
    again: impl FnOnce() -> io::Result<T>,
) -> io::Result<T> {
    match first {
        Err(error) if !spool.try_exists().unwrap_or(true) => {
            if LoginChanged::is(&error) {
                if turn {
                    if !lane.gone_within(TURN_LEAVE_WAIT)? {
                        return Err(error);
                    }
                } else {
                    lane.let_go_within(Instant::now() + LEAVE_WAIT, true)?;
                }
            }
            again()
        }
        other => other,
    }
}

/// Keeps this Host's lanes, of every tool, the one about to start (`own`) included, within the
/// limits of `room`: at most `room.most` of them, holding at most `room.budget` bytes together,
/// and in auto with the machine's free memory, less the new lane's typical size, at or above the
/// reserve, each lane that leaves giving back what it weighed (issue 792).
/// A lane counts at what it weighed itself (`Status::memory_bytes`), or at its tool's typical
/// size where it has not said one or said nothing (its `/proc` could not be read); the one about
/// to start at its typical size. The idle lanes that held no turn the longest are asked to leave
/// first, until both limits hold. A lane that runs a turn, or whose work may continue, refuses
/// and counts. Read only when a lane is about to start. The Host reads no `/proc` here: each
/// lane weighed itself, in its own process. Answers whether both limits hold with the new lane
/// counted: `false` when the lanes that are left all run work.
///
/// The owner's agents come first (his rule of 25 Nov 2026). The idle lanes of agents he is not
/// talking with leave first, longest idle first, then idle lanes of his, longest idle first. A
/// lane for an agent of his may send any idle lane away; a lane of the agents' own may send
/// away only idle lanes of the agents' own, so it never takes a lane the owner's next turn is
/// about to use. A start of his is counted at the [`gate`] before it looks at the lanes: a start
/// of the agents' own that chooses while his is still looking leaves room for his, so where one
/// place can be made it is his. Nobody waits for another's start.
///
/// What may leave is reckoned first. A lane that is not `needed` sends nothing away unless what
/// may leave makes room for it, within the limits or in the place of idle lanes: a start that
/// will not happen ends no lane. A `needed` lane starts whatever the answer, so it sends away
/// what it may, toward the limits. Only a lane that left counts as a place: one that refused,
/// said nothing, or had gone before it was asked does not, nor one some start merely chose, and
/// a plan within the limits is checked against the limits again once they were asked, never
/// taken as paid.
///
/// What a start looked at may be stale by the time it chooses or settles: other starts may have
/// sent lanes it counted away, and been let start lanes it does not see yet. Both are reconciled
/// at the [`gate`] from what it keeps of every start, so two starts never take one place and no
/// lane that left is counted again. The place a start is given counts for every other start
/// until its lane listens or its launch fails ([`gate::Admission`]). `None` when no place could
/// be made; a `needed` lane is always given one.

#[derive(serde::Deserialize)]
struct Reply<T> {
    state: Option<T>,
    error: Option<String>,
    #[serde(default)]
    code: Option<String>,
}

/// A refusal for a changed login is a [`LoginChanged`]: the lane has left, and nothing of the
/// attempt reached the tool.
pub(super) fn replied<T: DeserializeOwned>(input: &mut impl BufRead, tool: Tool) -> io::Result<T> {
    let reply: Reply<T> = serde_json::from_slice(&line(input, tool)?).map_err(io::Error::other)?;
    let login_changed = reply.code.as_deref() == Some(LOGIN_CHANGED);
    reply.state.ok_or_else(|| {
        let words = reply
            .error
            .unwrap_or_else(|| format!("{} lane supplied no state", tool.name()));
        if login_changed {
            io::Error::other(LoginChanged(words))
        } else {
            io::Error::other(words)
        }
    })
}

fn line(input: &mut impl BufRead, tool: Tool) -> io::Result<Vec<u8>> {
    let mut line = Vec::new();
    input.take(MAX_STATE).read_until(b'\n', &mut line)?;
    if line.last() != Some(&b'\n') {
        return Err(io::Error::new(
            io::ErrorKind::UnexpectedEof,
            format!("{} lane connection closed", tool.name()),
        ));
    }
    Ok(line)
}

/// Whether a lane asked to leave on `stream` left for that ask, decided by `until` at the latest:
/// it said it goes, in one whole line of at most [`MAX_STATE`] bytes that came before `until`, or
/// it was seen to have `left` (its socket gone) since it was asked. Each read waits at most
/// [`LEAVING_LOOK`], and never past `until`, which is not moved by what arrives: a lane that keeps
/// sending part of a line is cut off at `until` as one that says nothing is, and one that sends
/// more than an answer can be is cut off as soon as it has, with no more than that kept. Part of
/// a line is no answer, whether the connection ends right after it or later; a refusal is none
/// either.
pub(super) fn said_it_goes(
    stream: &mut UnixStream,
    tool: Tool,
    until: Instant,
    left: impl Fn() -> bool,
) -> bool {
    let most = usize::try_from(MAX_STATE).unwrap_or(usize::MAX);
    // Bytes, kept across the reads: an answer may arrive in parts.
    let mut said = Vec::new();
    let mut part = [0; 8 * 1024];
    loop {
        let rest = until.saturating_duration_since(Instant::now());
        let room = most.saturating_sub(said.len()).min(part.len());
        if rest.is_zero()
            || room == 0
            || stream
                .set_read_timeout(Some(rest.min(LEAVING_LOOK)))
                .is_err()
        {
            return left();
        }
        match stream.read(&mut part[..room]) {
            Ok(0) => return left(),
            Ok(read) => {
                let from = said.len();
                said.extend_from_slice(&part[..read]);
                if Instant::now() >= until {
                    return left();
                }
                if let Some(end) = said[from..].iter().position(|byte| *byte == b'\n') {
                    return replied::<Status>(&mut &said[..=from + end], tool).is_ok();
                }
            }
            Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
            // On its way out: its socket is gone, and its answer may wait for its exit.
            Err(error) if unanswered(&error) => {
                if left() {
                    return true;
                }
            }
            Err(_) => return left(),
        }
    }
}

/// A socket nobody listens on any more, or a connection closed without an answer: what a lane
/// on its way out gives, which is no refusal. A lane stops answering before it ends its tool.
pub(super) fn gone(error: &io::Error) -> bool {
    matches!(
        error.kind(),
        io::ErrorKind::UnexpectedEof
            | io::ErrorKind::NotFound
            | io::ErrorKind::ConnectionRefused
            | io::ErrorKind::ConnectionReset
            | io::ErrorKind::BrokenPipe
    )
}

/// An answer that did not come in time: from a lane that said it was idle, one on its way out
/// (its answer to a retirement comes only once it has gone); from any other, perhaps a busy one.
pub(super) fn unanswered(error: &io::Error) -> bool {
    matches!(
        error.kind(),
        io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut
    )
}

/// Whether an id may be signalled: never one that would reach more than one process or group by
/// itself (0, 1), nor this Host's own process or group.
pub(super) fn may_signal(id: u32) -> bool {
    id > 1
        && id != std::process::id()
        && i32::try_from(id).is_ok_and(|raw| raw != nix::unistd::getpgrp().as_raw())
}

/// A handle on the process `pid` (`pidfd`), through which it is signalled whatever its id comes
/// to name. `Err`: the process is gone. `Ok(None)`: this kernel has no handles on processes.
pub(super) fn handle_on(pid: u32) -> io::Result<Option<std::os::fd::OwnedFd>> {
    let Ok(raw) = i32::try_from(pid) else {
        return Ok(None);
    };
    let Some(id) = rustix::process::Pid::from_raw(raw) else {
        return Ok(None);
    };
    #[cfg(target_os = "linux")]
    {
        match rustix::process::pidfd_open(id, rustix::process::PidfdFlags::empty()) {
            Ok(handle) => Ok(Some(handle)),
            Err(error) if error == rustix::io::Errno::SRCH => Err(io::Error::from(error)),
            Err(_) => Ok(None),
        }
    }
    #[cfg(not(target_os = "linux"))]
    {
        match rustix::process::test_kill_process(id) {
            Err(error) if error == rustix::io::Errno::SRCH => Err(io::Error::from(error)),
            _ => Ok(None),
        }
    }
}

/// Whether the process a handle (`pidfd`) is on has ended: its handle is readable then.
pub(super) fn ended(process: &std::os::fd::OwnedFd) -> bool {
    use nix::poll::{PollFd, PollFlags, PollTimeout, poll};
    use std::os::fd::AsFd;
    let mut looked = [PollFd::new(process.as_fd(), PollFlags::POLLIN)];
    let ready = poll(&mut looked, PollTimeout::ZERO);
    ready.is_ok_and(|ready| ready > 0)
}

/// Ends with SIGKILL a lane's tool's process `group` (whose leader was checked to be the lane's
/// child, and keeps its id until the lane reaps it), or, on a kernel without handles on
/// processes, the lane's process `id`, which the kernel named as its lock's holder right before.
/// The lane's process is otherwise signalled through its handle (`pidfd`).
pub(super) fn signal(id: u32, group: bool) {
    let Ok(raw) = i32::try_from(id) else {
        return;
    };
    let target = nix::unistd::Pid::from_raw(raw);
    let kill = nix::sys::signal::Signal::SIGKILL;
    let _ = if group {
        nix::sys::signal::killpg(target, kill)
    } else {
        nix::sys::signal::kill(target, kill)
    };
}

