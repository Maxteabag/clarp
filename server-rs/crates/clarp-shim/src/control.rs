//! Process-group control, hold/release/takeover fencing, stop sequencing, and Unix control socket
//! serving for `clarp-shim`.

use std::io::{ErrorKind, Read, Write};
use std::os::fd::{AsFd, OwnedFd};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::mpsc::{self, Sender};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use clarp_shim::process_stat::Process;
use clarp_shim::{HOLD_MOST_MS, Held, Reply, Request};
use clarp_spool::{Entry, ShimEvent};
use nix::sys::signal::{Signal, kill, killpg};
use nix::unistd::Pid;

use crate::io::{Input, Printed, ToSpool, log, waits};
use crate::stop_tree;

/// How long a hold waits between two looks at whether the tool stands still and all it printed
/// is taken.
const HOLD_LOOKS_EVERY: Duration = Duration::from_millis(1);
/// A blocked task gets time to finish on its own before another acquisition attempt.
const HOLD_RETRY_AFTER: Duration = Duration::from_millis(25);
/// A stopped child can need a short window to finish exec and unblock its parent.
const HOLD_RETRY_WINDOW: Duration = Duration::from_millis(10);
pub(crate) const ENDED_WHILE_HELD: &str = "the tool was ended while it was held";
/// How often a Stop's grace looks whether anything of the tool's group is left.
const GROUP_LOOKED_AT: Duration = Duration::from_millis(50);
/// How long a shim whose tool has ended waits for the requests that reached it to be answered.
pub(crate) const LAST_ANSWERS: Duration = Duration::from_secs(2);

#[derive(Default)]
pub(crate) enum StopStage {
    #[default]
    Ready,
    Asked,
    Signalled,
    Finished,
}

impl StopStage {
    /// Whether nobody has asked the tool to stop and it has not ended.
    pub(crate) fn ready(&self) -> bool {
        matches!(self, Self::Ready)
    }
}

pub(crate) struct BeforeStop {
    pub(crate) signal: Signal,
    pub(crate) wait: Duration,
}

/// Where a turn is with its one hold.
#[derive(Default)]
pub(crate) enum Hold {
    /// Never held.
    #[default]
    Free,
    /// Every process of the tool's group is sent SIGSTOP, and is let go at `until` at the latest.
    Held {
        until: Instant,
        timing: Timing,
        /// A confirmed hold with an intact fence and no incomplete output or reports.
        fence: Option<u64>,
    },
    /// Let go: by a release, or by the bound.
    Released,
    /// Killed while it was held, without running again.
    Ended,
}

/// How long the steps of a hold took, for the line the shim writes in its own log.
#[derive(Clone, Copy)]
pub(crate) struct Timing {
    pub(crate) began: Instant,
    /// From the first SIGSTOP until every thread of the group stood still.
    pub(crate) still: Option<Duration>,
    /// From then until all the group printed was taken.
    pub(crate) drained: Option<Duration>,
}

impl Hold {
    pub(crate) fn held(until: Instant) -> Self {
        Self::Held {
            until,
            fence: None,
            timing: Timing {
                began: Instant::now(),
                still: None,
                drained: None,
            },
        }
    }
}

/// The line a hold leaves in the shim's own log (its standard error, never the spool): how long
/// until the group stood still, how long taking what it printed took, how long it was held, and
/// how the hold ended. What is not known is `-`.
pub(crate) fn hold_line(timing: Option<&Timing>, end: &str) -> String {
    let ms = |took: Option<Duration>| {
        took.map_or_else(|| "-".to_string(), |d| d.as_millis().to_string())
    };
    format!(
        "clarp-shim: hold still_ms={} drain_ms={} held_ms={} end={end}",
        ms(timing.and_then(|t| t.still)),
        ms(timing.and_then(|t| t.drained)),
        ms(timing.map(|t| t.began.elapsed())),
    )
}

/// One connection to the socket. A request read from it is read and carried out by whoever holds
/// `turn`, so that a hold can see that no hook's report is half taken.
pub(crate) struct Connection {
    /// A second name for the socket, to ask whether something waits in it.
    pub(crate) socket: OwnedFd,
    pub(crate) turn: Mutex<()>,
    /// Whether a whole request has been read from it and waits to be carried out.
    pub(crate) pending: AtomicBool,
    /// The bytes read from it of a request that is not whole: a report begun. Changed only by
    /// whoever holds `turn`.
    pub(crate) partial: AtomicUsize,
}

impl Connection {
    /// Whether nothing of a request is in its way: nothing waits in the socket or was read.
    fn idle(&self) -> bool {
        !self.pending.load(Ordering::SeqCst) && !waits(self.socket.as_fd(), false)
    }
}

pub(crate) fn lock<T>(held: &Mutex<T>) -> MutexGuard<'_, T> {
    held.lock().unwrap_or_else(PoisonError::into_inner)
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum GroupMotion {
    Still,
    Running,
    Blocked,
}

/// Whether every thread of every process of the group `group` stands still: stopped, or dead.
/// What `/proc` cannot say of a process is a process that is gone.
pub(crate) fn group_motion(proc: &Path, group: i32) -> GroupMotion {
    let Ok(all) = std::fs::read_dir(proc) else {
        return GroupMotion::Running;
    };
    for entry in all.flatten() {
        let Some(pid) = entry
            .file_name()
            .to_str()
            .and_then(|n| n.parse::<i32>().ok())
        else {
            continue;
        };
        match state_and_group(&proc.join(format!("{pid}/stat"))) {
            Some((_, member)) if member == group => {}
            _ => continue,
        }
        let Ok(tasks) = std::fs::read_dir(proc.join(format!("{pid}/task"))) else {
            continue;
        };
        for task in tasks.flatten() {
            if let Some((state, _)) = state_and_group(&task.path().join("stat"))
                && !matches!(state, 'T' | 'Z')
            {
                return if state == 'D' {
                    GroupMotion::Blocked
                } else {
                    GroupMotion::Running
                };
            }
        }
    }
    GroupMotion::Still
}

/// Whether a process of the group `group` still lives: one that has not ended (a zombie has,
/// and the tool's own stays one until the shim reaps it). Where `/proc` cannot be read, it may.
fn group_lives(proc: &Path, group: i32) -> bool {
    let Ok(all) = std::fs::read_dir(proc) else {
        return true;
    };
    all.flatten().any(|entry| {
        entry
            .file_name()
            .to_str()
            .and_then(|n| n.parse::<i32>().ok())
            .and_then(|pid| state_and_group(&proc.join(format!("{pid}/stat"))))
            .is_some_and(|(state, member)| member == group && !matches!(state, 'Z' | 'X'))
    })
}

/// The state and the process group in a `stat` of `/proc`. The name before them is in brackets
/// and may hold anything, brackets and spaces too: what follows the last bracket is read.
pub(crate) fn state_and_group(stat: &Path) -> Option<(char, i32)> {
    let stat = std::fs::read_to_string(stat).ok()?;
    let mut after = stat[stat.rfind(')')? + 1..].split_whitespace();
    let state = after.next()?.chars().next()?;
    let group = after.nth(1)?.parse().ok()?;
    Some((state, group))
}

pub(crate) struct Control {
    pub(crate) before_stop: Option<BeforeStop>,
    pub(crate) pid: u32,
    pub(crate) stop_root: Option<Process>,
    pub(crate) leader_exited: AtomicBool,
    pub(crate) stage: Mutex<StopStage>,
    pub(crate) changed: Condvar,
    pub(crate) to_spool: Sender<ToSpool>,
    pub(crate) input: Arc<Input>,
    /// The tool's standard output, when its order with the hooks can be kept.
    pub(crate) printed: Option<Arc<Printed>>,
    /// The tool's standard error, taken the same way.
    pub(crate) errors: Option<Arc<Printed>>,
    /// Whether the tool is a server run through the shim's own driver: it is never held.
    pub(crate) served: bool,
    /// Where the system shows its processes (`/proc`). Without it a hold cannot see the tool
    /// stand still, and is refused.
    pub(crate) proc: PathBuf,
    pub(crate) hold: Mutex<Hold>,
    pub(crate) hold_changed: Condvar,
    /// A second name for the socket's listener, to ask whether a connection waits to be taken.
    /// A connection is taken only by whoever holds `connections`.
    pub(crate) listener: Option<OwnedFd>,
    pub(crate) connections: Mutex<Vec<Arc<Connection>>>,
    /// Requests taken from a connection whose answer has not been written yet.
    pub(crate) answering: AtomicUsize,
}

/// A request taken from a connection and not yet answered: counted from its whole line until
/// its answer was written, or could not be, so the shim does not end in between.
struct Answering<'a>(&'a AtomicUsize);

impl<'a> Answering<'a> {
    fn of(count: &'a AtomicUsize) -> Self {
        count.fetch_add(1, Ordering::SeqCst);
        Self(count)
    }
}

impl Drop for Answering<'_> {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::SeqCst);
    }
}

impl Control {
    /// Waits, at most `bound`, until every request that reached the shim has its answer: no
    /// connection waits in the listener, none has a request begun or waiting, and none is being
    /// answered. Asked once the socket is gone, so no new connection comes; a request that
    /// reached the shim while its tool ended (the input that let the tool exit, a hook of its
    /// last moment) would otherwise be closed without its line, and whoever asked could not tell
    /// what became of it (issue #778). Looked at again and again because it has no one event to
    /// wait for, and bounded so a client that never finishes its line never holds the shim.
    pub(crate) fn answer_the_last(&self, bound: Duration) {
        let until = Instant::now() + bound;
        loop {
            let connections = lock(&self.connections);
            let waiting = self
                .listener
                .as_ref()
                .is_some_and(|listener| waits(listener.as_fd(), false));
            let answered = !waiting
                && self.answering.load(Ordering::SeqCst) == 0
                && connections.iter().all(|connection| connection.idle());
            drop(connections);
            if answered || Instant::now() >= until {
                return;
            }
            std::thread::sleep(Duration::from_millis(1));
        }
    }

    fn handle(
        self: &Arc<Self>,
        request: Request,
        own: &Arc<Connection>,
        after_write: &mut Option<mpsc::Receiver<bool>>,
    ) -> Reply {
        match request {
            Request::Hold { ms } => self.hold(ms, own),
            Request::ConsumeHold { fence, replaced_by } => {
                self.consume_hold(fence, ShimEvent::Takeover { fence, replaced_by })
            }
            Request::CheckpointForTransit { fence } => {
                self.consume_hold(fence, ShimEvent::TransitCheckpoint { fence })
            }
            Request::Release => Reply {
                let_go: Some(self.let_go("let go by request")),
                ..Reply::ok(Some(self.pid))
            },
            Request::Ping | Request::Follow => Reply::ok(Some(self.pid)),
            Request::Stdin { data } => {
                let (written, receipt) = mpsc::channel();
                if self.input.send(data.into_bytes(), Some(written)) {
                    *after_write = Some(receipt);
                    Reply::ok(Some(self.pid))
                } else {
                    Reply::failed("the tool's input is closed")
                }
            }
            Request::CloseStdin => {
                self.input.close();
                Reply::ok(Some(self.pid))
            }
            // A turn of its own process takes more words on its input, if at all.
            Request::Steer { .. } => Reply::failed("this turn takes no steering"),
            Request::Hook { name, data } => {
                let record = || {
                    self.to_spool
                        .send(ToSpool::Entry(Entry::Hook { name, data }))
                };
                let recorded = match &self.printed {
                    Some(printed) => printed.after_what_was_printed(record),
                    None => record(),
                };
                match recorded {
                    Ok(()) => Reply::ok(Some(self.pid)),
                    Err(_) => Reply::failed("the spool is closed"),
                }
            }
            // Carried out by whoever answers, after the answer is written (`serve`).
            Request::Stop { .. } => Reply::ok(Some(self.pid)),
        }
    }

    fn note_stopping(&self, signal: Signal) {
        let stopping = ShimEvent::Stopping {
            signal: signal.as_str().to_string(),
        };
        let _ = self.to_spool.send(ToSpool::Entry(Entry::Shim(stopping)));
    }

    /// Signals the tool's whole process group.
    fn signal_group(&self, signal: Signal) {
        self.note_stopping(signal);
        let _ = killpg(self.group(), signal);
    }

    /// A signal from outside the Host reached the shim: said in the spool before anything is
    /// done for it, and kept there before the stop it starts.
    pub(crate) fn outside(&self, signal: Signal) {
        let (done, wait) = mpsc::channel();
        let told = Entry::Shim(ShimEvent::Signalled {
            signal: signal.as_str().to_string(),
        });
        if self.to_spool.send(ToSpool::Now(told, done)).is_ok() {
            let _ = wait.recv();
        }
    }

    pub(crate) fn stop(&self, grace_ms: u64, track_descendants: bool) {
        let mut stage = self.stage.lock().unwrap_or_else(PoisonError::into_inner);
        if !matches!(*stage, StopStage::Ready) {
            return;
        }
        *stage = StopStage::Asked;
        // A held tool is killed where it stands. A polite signal would have to let it run to take
        // it, and a tool that runs prints.
        {
            let mut hold = self.hold.lock().unwrap_or_else(PoisonError::into_inner);
            if let Hold::Held { timing, .. } = *hold {
                *hold = Hold::Ended;
                log(&hold_line(Some(&timing), "ended while held"));
                self.hold_changed.notify_all();
                drop(hold);
                self.signal_group(Signal::SIGKILL);
                *stage = StopStage::Signalled;
                self.changed.notify_all();
                return;
            }
        }
        let group = self.group().as_raw();
        let verify_identity = track_descendants && cfg!(target_os = "linux");
        let mut tree = self
            .stop_root
            .filter(|_| verify_identity)
            .map(stop_tree::StopTree::new);
        if let Some(early) = &self.before_stop
            && !self.leader_exited.load(Ordering::SeqCst)
        {
            // The cooperative abort may make the leader exit before TERM.
            if let Some(tree) = &mut tree {
                let _ = tree.remaining(&self.proc);
            }
            // Recorded like the signals after it: when the tool was asked to stop is read from
            // the spool, and an interrupt the tool is slow to act on shows as such.
            if self.abort_tool(early.signal, verify_identity) {
                (stage, _) = self
                    .changed
                    .wait_timeout_while(stage, early.wait, |_| {
                        !self.leader_exited.load(Ordering::SeqCst)
                    })
                    .unwrap_or_else(PoisonError::into_inner);
            }
        }
        // Capture any new descendants while the leader still owns them, before TERM.
        let mut group_pending = !verify_identity
            || tree
                .as_mut()
                .and_then(|tree| tree.remaining(&self.proc))
                .is_some_and(|(group_alive, _)| group_alive);
        let term_at = Instant::now();
        if group_pending {
            self.signal_group(Signal::SIGTERM);
        }
        drop(stage);
        let grace = Duration::from_millis(grace_ms);
        loop {
            let remaining = tree.as_mut().and_then(|tree| tree.remaining(&self.proc));
            // Once the group is gone, waiting on detached processes must not extend
            // the window for sending a signal to its numeric group ID.
            group_pending = group_pending
                && match &remaining {
                    Some((group_alive, _)) => *group_alive,
                    None => !verify_identity && group_lives(&self.proc, group),
                };
            let descendants = remaining
                .map(|(_, descendants)| descendants)
                .unwrap_or_default();
            if !group_pending && descendants.is_empty() {
                break;
            }
            let left = grace.saturating_sub(term_at.elapsed());
            if left.is_zero() {
                if group_pending {
                    self.signal_group(Signal::SIGKILL);
                } else {
                    self.note_stopping(Signal::SIGKILL);
                }
                // A proven descendant can change groups after the last scan.
                for process in descendants {
                    if let Err(error) =
                        stop_tree::signal_exact(&self.proc, process, Signal::SIGKILL)
                    {
                        log(&format!(
                            "clarp-shim: cannot end descendant {}: {error}",
                            process.pid
                        ));
                    }
                }
                break;
            }
            std::thread::sleep(left.min(GROUP_LOOKED_AT));
        }
        let mut stage = self.stage.lock().unwrap_or_else(PoisonError::into_inner);
        *stage = StopStage::Signalled;
        self.changed.notify_all();
    }

    fn abort_tool(&self, signal: Signal, verify_identity: bool) -> bool {
        if !verify_identity {
            self.note_stopping(signal);
            let _ = kill(Pid::from_raw(self.pid as i32), signal);
            return true;
        }
        let Some(root) = self.stop_root.filter(|root| root.is_still(&self.proc)) else {
            return false;
        };
        self.note_stopping(signal);
        stop_tree::signal_exact(&self.proc, root, signal).unwrap_or_else(|error| {
            log(&format!(
                "clarp-shim: cannot send abort to tool {}: {error}",
                root.pid
            ));
            false
        })
    }

    fn group(&self) -> Pid {
        Pid::from_raw(i32::try_from(self.pid).unwrap_or(i32::MAX))
    }

    /// Holds the tool: every process of its group stands still until it is let go, and the
    /// answer says how far the spool goes with all it printed before.
    pub(crate) fn hold(self: &Arc<Self>, ms: u64, own: &Arc<Connection>) -> Reply {
        let refused = |why: &str| {
            log(&hold_line(None, &format!("refused: {why}")));
            Reply::failed(why)
        };
        if self.served {
            return refused("a served tool cannot be held");
        }
        if !self.proc.is_dir() {
            return refused(
                "this system shows no processes in /proc: the tool cannot be seen to stand still",
            );
        }
        let until = {
            let stage = self.stage.lock().unwrap_or_else(PoisonError::into_inner);
            if self.leader_exited.load(Ordering::SeqCst) {
                return refused("the tool is gone");
            }
            if !stage.ready() {
                return refused("the tool is being stopped");
            }
            let mut hold = self.hold.lock().unwrap_or_else(PoisonError::into_inner);
            if !matches!(*hold, Hold::Free) {
                return refused("the turn has been held once already");
            }
            let until = Instant::now() + Duration::from_millis(ms.min(HOLD_MOST_MS));
            *hold = Hold::held(until);
            until
        };
        // The bound holds whatever the Host does: a thread of its own lets the tool go.
        let control = self.clone();
        std::thread::spawn(move || control.let_go_at_the_bound());
        let proc = self.proc.clone();
        if let Err(error) = self.stand_still(until, || group_motion(&proc, self.pid as i32)) {
            return Reply::failed(error);
        }
        let stood = Instant::now();
        if let Hold::Held { timing, .. } = &mut *lock(&self.hold) {
            timing.still = Some(stood.duration_since(timing.began));
        }
        let counted = self.count(own, until);
        let mut hold = lock(&self.hold);
        if let Hold::Held { timing, .. } = &mut *hold {
            timing.drained = Some(stood.elapsed());
        }
        let left = until.saturating_duration_since(Instant::now());
        match (counted, &mut *hold) {
            (_, Hold::Ended) => Reply::failed(ENDED_WHILE_HELD),
            (Some(mut held), Hold::Held { fence, .. }) if !left.is_zero() => {
                if held.partial_out == 0 && held.partial_err == 0 && held.partial_reports == 0 {
                    *fence = Some(held.spool);
                }
                held.left_ms = u64::try_from(left.as_millis()).unwrap_or(u64::MAX);
                Reply {
                    held: Some(held),
                    ..Reply::ok(Some(self.pid))
                }
            }
            _ => {
                drop(hold);
                let why = "what the tool printed could not be counted within the bound";
                self.let_go(&format!("refused: {why}"));
                Reply::failed(why)
            }
        }
    }

    /// With the locks that own expiry and release held, commit the marker before killing.
    fn consume_hold(&self, fence: u64, event: ShimEvent) -> Reply {
        let failed_replacement = matches!(&event, ShimEvent::Takeover { replaced_by: 0, .. });
        let held_end = if matches!(&event, ShimEvent::TransitCheckpoint { .. }) {
            "checkpointed for Transit"
        } else {
            "taken over while held"
        };
        let not_held = || Reply {
            killed: Some(false),
            ..Reply::ok(Some(self.pid))
        };
        let mut stage = lock(&self.stage);
        if !stage.ready() || self.leader_exited.load(Ordering::SeqCst) || failed_replacement {
            return not_held();
        }
        let mut hold = lock(&self.hold);
        let Hold::Held {
            until,
            timing,
            fence: Some(held_at),
        } = *hold
        else {
            return not_held();
        };
        if held_at != fence || Instant::now() >= until {
            return not_held();
        }

        let (done, wait) = mpsc::channel();
        if self
            .to_spool
            .send(ToSpool::MarkHeld { fence, event, done })
            .is_err()
        {
            return Reply::failed("the held attempt marker could not be written");
        }
        match wait.recv() {
            Ok(Ok(true)) => {}
            Ok(Ok(false)) => return not_held(),
            _ => return Reply::failed("the held attempt marker could not be written"),
        }

        // The expired timer cannot resume the group after this request has committed.
        let signal = killpg(self.group(), Signal::SIGKILL);
        if let Err(error) = signal {
            log(&format!("clarp-shim: cannot end a held tool: {error}"));
            return Reply::failed("the held tool could not be ended");
        }
        *hold = Hold::Ended;
        // The usual observer may write Exited immediately. Keep it from leaving the shim
        // until this connection has made its bounded attempt to return the commit result.
        *stage = StopStage::Asked;
        self.hold_changed.notify_all();
        self.changed.notify_all();
        log(&hold_line(Some(&timing), held_end));
        Reply {
            killed: Some(true),
            ..Reply::ok(Some(self.pid))
        }
    }

    /// Tells the group to stop until `still` says every thread of it stands still. A signal is
    /// not instant, and a process that runs may have forked while it went out: so the group is
    /// told again, under the hold's lock and only while it is held, never after the bound has let
    /// it go.
    pub(crate) fn stand_still(
        &self,
        until: Instant,
        motion: impl Fn() -> GroupMotion,
    ) -> Result<(), &'static str> {
        let mut retry_at = Instant::now() + HOLD_RETRY_AFTER;
        loop {
            let hold = lock(&self.hold);
            match *hold {
                Hold::Ended => return Err(ENDED_WHILE_HELD),
                Hold::Held { .. } if Instant::now() < until => {
                    let _ = killpg(self.group(), Signal::SIGSTOP);
                }
                _ => {
                    drop(hold);
                    let why = "the tool did not stand still within the bound";
                    self.let_go(&format!("refused: {why}"));
                    return Err(why);
                }
            }
            drop(hold);
            let motion = motion();
            if motion == GroupMotion::Still {
                return Ok(());
            }
            if motion == GroupMotion::Blocked && Instant::now() >= retry_at {
                // A vfork parent can wait in D until its stopped child execs. Retry only before
                // acknowledging the hold. Count all output after the group finally stops.
                let hold = lock(&self.hold);
                if matches!(*hold, Hold::Held { .. }) && Instant::now() + HOLD_RETRY_WINDOW < until
                {
                    let _ = killpg(self.group(), Signal::SIGCONT);
                    drop(hold);
                    std::thread::sleep(HOLD_RETRY_WINDOW);
                    retry_at = Instant::now() + HOLD_RETRY_AFTER;
                    continue;
                }
            }
            std::thread::sleep(HOLD_LOOKS_EVERY);
        }
    }

    /// Takes everything the stopped group printed into the spool, and says how far the spool
    /// goes. Both pipes are empty, neither pump has a chunk in hand, every complete request
    /// has been handled, and no connection waits to be accepted. Then the spool writer reports
    /// its length if it wrote everything sent before the fence.
    pub(crate) fn count(&self, own: &Arc<Connection>, until: Instant) -> Option<Held> {
        let (Some(out), Some(err)) = (self.printed.as_deref(), self.errors.as_deref()) else {
            return None;
        };
        loop {
            if Instant::now() >= until {
                return None;
            }
            let connections = lock(&self.connections);
            let waiting = self
                .listener
                .as_ref()
                .is_none_or(|listener| waits(listener.as_fd(), false));
            let mut turns = Vec::new();
            let mut idle = !waiting;
            let mut reports_begun = 0;
            for connection in connections.iter().filter(|c| !Arc::ptr_eq(c, own)) {
                if !idle {
                    break;
                }
                turns.push(lock(&connection.turn));
                idle = connection.idle();
                // Its sender stands still and cannot finish: what it began is said, not waited for.
                if connection.partial.load(Ordering::SeqCst) > 0 {
                    reports_begun += 1;
                }
            }
            if idle {
                let _out = lock(&out.turn);
                let _err = lock(&err.turn);
                if !out.waits(false) && !err.waits(false) {
                    let (answer, end) = mpsc::channel();
                    self.to_spool.send(ToSpool::End(answer)).ok()?;
                    let remaining = until.saturating_duration_since(Instant::now());
                    let spool = end.recv_timeout(remaining).ok()?.ok()?;
                    return Some(Held {
                        spool,
                        partial_out: out.partial.load(Ordering::SeqCst) as u64,
                        partial_err: err.partial.load(Ordering::SeqCst) as u64,
                        partial_reports: reports_begun,
                        left_ms: 0,
                    });
                }
            }
            drop(turns);
            drop(connections);
            std::thread::sleep(Duration::from_micros(200));
        }
    }

    /// Lets a held tool go on, and says how in the shim's log. Says whether it was held.
    pub(crate) fn let_go(&self, how: &str) -> bool {
        let mut hold = self.hold.lock().unwrap_or_else(PoisonError::into_inner);
        let Hold::Held { timing, .. } = *hold else {
            return false;
        };
        *hold = Hold::Released;
        let _ = killpg(self.group(), Signal::SIGCONT);
        log(&hold_line(Some(&timing), how));
        self.hold_changed.notify_all();
        true
    }

    fn let_go_at_the_bound(&self) {
        let mut hold = self.hold.lock().unwrap_or_else(PoisonError::into_inner);
        while let Hold::Held { until, .. } = *hold {
            let left = until.saturating_duration_since(Instant::now());
            if left.is_zero() {
                drop(hold);
                self.let_go("let go at the bound");
                return;
            }
            (hold, _) = self
                .hold_changed
                .wait_timeout(hold, left)
                .unwrap_or_else(PoisonError::into_inner);
        }
    }
}

/// Answers one connection, a request a line. A request is read from the socket and carried out
/// under the connection's turn ([`Connection`]); the answer is written after it.
fn serve(connection: UnixStream, me: &Arc<Connection>, control: &Arc<Control>) {
    let Ok(mut read_half) = connection.try_clone() else {
        return;
    };
    let mut write_half = connection;
    let mut taken: Vec<u8> = Vec::new();
    let mut chunk = [0u8; 8 * 1024];
    let mut ended = false;
    while !ended {
        // Waiting for the next request is done without the turn.
        if !me.pending.load(Ordering::SeqCst) {
            waits(me.socket.as_fd(), true);
        }
        // Whether a whole request waits, and how much of one is begun.
        let note = |taken: &[u8]| {
            let whole = taken
                .iter()
                .rposition(|byte| *byte == b'\n')
                .map_or(0, |at| at + 1);
            me.pending.store(whole > 0, Ordering::SeqCst);
            me.partial.store(taken.len() - whole, Ordering::SeqCst);
        };
        let turn = lock(&me.turn);
        if !me.pending.load(Ordering::SeqCst) {
            match read_half.read(&mut chunk) {
                Err(error) if error.kind() == ErrorKind::Interrupted => continue,
                Ok(0) if taken.is_empty() => break,
                Ok(0) => ended = true,
                Ok(read) => taken.extend_from_slice(&chunk[..read]),
                Err(_) => break,
            }
            note(&taken);
        }
        // A whole line, or what is left when the other end has finished.
        let end = match taken.iter().position(|byte| *byte == b'\n') {
            Some(at) => at,
            None if ended => taken.len(),
            None => continue,
        };
        // Counted before the line leaves `pending`, so the shim never sees it neither waiting
        // nor being answered.
        let _answering = Answering::of(&control.answering);
        let mut line: Vec<u8> = taken.drain(..end).collect();
        if !taken.is_empty() {
            taken.remove(0);
        }
        note(&taken);
        if line.last() == Some(&b'\r') {
            line.pop();
        }
        let Ok(line) = String::from_utf8(line) else {
            break;
        };
        if line.trim().is_empty() {
            continue;
        }
        let request = serde_json::from_str::<Request>(&line);
        let follow = matches!(request, Ok(Request::Follow));
        // A stop is answered before it is carried out. A tool that is told to end may be gone
        // at once, and the shim with it: an answer written afterwards may never leave, and
        // whoever asked would read that nobody answered (seen once in a hundred runs of the
        // shim's own test, 17 Nov 2026).
        let stop = match &request {
            Ok(Request::Stop { grace_ms }) => Some(*grace_ms),
            _ => None,
        };
        let mut after_write = None;
        let mut reply = match request {
            Ok(request) => control.handle(request, me, &mut after_write),
            Err(error) => Reply::failed(format!("not a request: {error}")),
        };
        drop(turn);
        if let Some(receipt) = after_write
            && receipt.recv() != Ok(true)
        {
            reply = Reply::failed("the tool's input is closed");
        }
        let text = serde_json::to_string(&reply).map(|text| text + "\n");
        let consumed = reply.killed == Some(true);
        let can_write = !consumed
            || write_half
                .set_write_timeout(Some(Duration::from_millis(100)))
                .is_ok();
        let written = can_write
            && text
                .as_ref()
                .is_ok_and(|text| write_half.write_all(text.as_bytes()).is_ok());
        if consumed {
            *lock(&control.stage) = StopStage::Signalled;
            control.changed.notify_all();
            break;
        }
        // Whether or not the answer could be given, what was asked is done.
        if let Some(grace_ms) = stop {
            control.stop(grace_ms, true);
        }
        if !written {
            break;
        }
        if follow {
            // From here this connection only carries hints, written by the thread that owns the
            // spool. They must never make that thread wait.
            if write_half.set_nonblocking(true).is_ok() {
                let _ = control.to_spool.send(ToSpool::Follow(write_half));
            }
            break;
        }
    }
    lock(&control.connections).retain(|other| !Arc::ptr_eq(other, me));
}

/// Takes the socket's connections, each under the list of connections: a connection is waiting
/// in the listener or is in the list, never between.
pub(crate) fn accept(listener: &UnixListener, control: &Arc<Control>) {
    loop {
        if !waits(listener.as_fd(), true) {
            std::thread::sleep(Duration::from_millis(1));
        }
        let mut connections = lock(&control.connections);
        let Ok((connection, _)) = listener.accept() else {
            continue;
        };
        let me = match connection.as_fd().try_clone_to_owned() {
            Ok(socket) if connection.set_nonblocking(false).is_ok() => Arc::new(Connection {
                socket,
                turn: Mutex::new(()),
                pending: AtomicBool::new(false),
                partial: AtomicUsize::new(0),
            }),
            _ => continue,
        };
        connections.push(me.clone());
        drop(connections);
        let control = control.clone();
        std::thread::spawn(move || serve(connection, &me, &control));
    }
}

pub(crate) fn listen(socket: &Path) -> std::io::Result<UnixListener> {
    let _ = std::fs::remove_file(socket);
    if let Some(dir) = socket.parent() {
        std::fs::create_dir_all(dir)?;
    }
    UnixListener::bind(socket)
}
