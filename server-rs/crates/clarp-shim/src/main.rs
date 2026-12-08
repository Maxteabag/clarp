//! `clarp-shim`: owns one tool process for as long as it lives.
//!
//!     clarp-shim --spool FILE --socket PATH [--cwd DIR] [--stdin-file FILE] [--stdin-until TYPE] [--prompt-as-file] -- PROGRAM [ARGS...]
//!
//! It makes the turn's spool, starts PROGRAM in its own process group, appends every line it
//! prints to the spool, listens on the socket for the server's few requests, and when the program
//! is gone writes how it went and exits with the same code. It knows nothing about any tool: the
//! lines are opaque except for an optional record type that closes stdin. It never exits before
//! the program does, and it does not care whether a server is there.
//!
//! The order of the first steps is what makes a turn start at most once:
//!
//! 1. The spool is created, and creating it fails when it is already there. Of two shims started
//!    for the same turn, one gets the turn and the other leaves without starting anything.
//! 2. The program is started, and "spawned" is written to the spool and made durable.
//! 3. Only then is the program given the message on its standard input, and the shim prints
//!    `ready` on its own standard output for whoever started it.
//!
//! A spool that says "spawned" belongs to a turn that must never be started again. A spool that
//! does not belongs to a turn whose program was never given anything to do.

mod agy_acp;
mod claude_lane_runtime;
mod codex_lane_runtime;
mod codex_lane_turns;
mod lane_login;
mod lane_memory;
mod lane_own;
mod lane_socket;
mod muse_lane_runtime;
mod opencode;
mod opencode_follow;
mod opencode_http;
mod opencode_lane_runtime;
mod stop_tree;
mod tool_child;

use std::io::{ErrorKind, Read, Write};
use std::os::fd::{AsFd, BorrowedFd, OwnedFd};
use std::os::unix::net::{UnixListener, UnixStream};
use std::os::unix::process::{CommandExt, ExitStatusExt};
use std::path::{Path, PathBuf};
use std::process::{ChildStdin, Command, ExitCode, Stdio};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::mpsc::{self, Sender};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError, TryLockError};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use clarp_shim::process_stat::Process;
use clarp_shim::{
    EXIT_NOT_STARTED, EXIT_TURN_TAKEN, HOLD_MOST_MS, Held, Reply, Request, SOCKET_ENV, take_lines,
};
use clarp_spool::{Entry, MAX_OUTPUT_CHUNK, Record, ShimEvent, SpoolWriter};
use nix::errno::Errno;
use nix::poll::{PollFd, PollFlags, PollTimeout, poll};
use nix::sys::signal::{SigSet, Signal, kill, killpg};
#[cfg(target_os = "linux")]
use nix::sys::wait::{Id, WaitPidFlag, WaitStatus, waitid};
#[cfg(not(target_os = "linux"))]
use nix::sys::wait::{WaitPidFlag, WaitStatus, waitpid};
use nix::unistd::{Pid, setsid};

/// How long a tool gets to end by itself when the shim is told to go.
const GRACE_ON_SIGNAL_MS: u64 = 5_000;
/// How long a hook's report waits for what the tool printed before it. A tool that never
/// stops printing is not waited for.
const HOOK_WAITS: Duration = Duration::from_millis(250);
/// How much of a tool's output is taken at a time.
const READ_AT_ONCE: usize = 64 * 1024;
/// How long a hold waits between two looks at whether the tool stands still and all it printed
/// is taken.
const HOLD_LOOKS_EVERY: Duration = Duration::from_millis(1);
/// A blocked task gets time to finish on its own before another acquisition attempt.
const HOLD_RETRY_AFTER: Duration = Duration::from_millis(25);
/// A stopped child can need a short window to finish exec and unblock its parent.
const HOLD_RETRY_WINDOW: Duration = Duration::from_millis(10);
/// The drivers a served tool is run through: the shim's own program, with one of these words
/// first.
const SERVED: [&str; 2] = ["opencode-turn", clarp_acp::agy::DRIVER];

/// Whether the tool is run through one of the shim's own drivers ([`SERVED`]): its first word,
/// or the program's first word under the `flock --shared --nonblock --no-fork LOCK` an OpenCode
/// turn's session lock puts before it (issue 763).
fn served(program: &str, args: &[String]) -> bool {
    let first = if Path::new(program)
        .file_name()
        .is_some_and(|name| name == "flock")
        && args
            .get(..3)
            .is_some_and(|flags| flags == ["--shared", "--nonblock", "--no-fork"])
    {
        args.get(5)
    } else {
        args.first()
    };
    first.is_some_and(|word| SERVED.contains(&word.as_str()))
}
const ENDED_WHILE_HELD: &str = "the tool was ended while it was held";

struct Args {
    before_stop: Option<(Signal, Duration)>,
    spool: PathBuf,
    socket: PathBuf,
    cwd: Option<PathBuf>,
    stdin_file: Option<PathBuf>,
    stdin_until: Option<String>,
    prompt_as_file: bool,
    named_session: Option<String>,
    program: String,
    program_args: Vec<String>,
}

fn parse(mut argv: impl Iterator<Item = String>) -> Result<Args, String> {
    let mut before_stop = None;
    let (mut spool, mut socket, mut cwd, mut stdin_file) = (None, None, None, None);
    let mut named_session = None;
    let mut stdin_until = None;
    let mut prompt_as_file = false;
    loop {
        match argv.next().as_deref() {
            Some("--before-stop") => {
                let signal = argv
                    .next()
                    .ok_or("missing direct child signal")?
                    .parse()
                    .map_err(|_| "invalid direct child signal")?;
                let ms: u64 = argv
                    .next()
                    .ok_or("missing stop wait")?
                    .parse()
                    .map_err(|_| "invalid stop wait")?;
                before_stop = Some((signal, Duration::from_millis(ms)));
            }
            Some("--spool") => spool = argv.next().map(PathBuf::from),
            Some("--socket") => socket = argv.next().map(PathBuf::from),
            Some("--named-session") => {
                named_session = Some(argv.next().ok_or("missing session id")?)
            }
            Some("--cwd") => cwd = argv.next().map(PathBuf::from),
            Some("--prompt-as-file") => prompt_as_file = true,
            Some("--stdin-file") => stdin_file = argv.next().map(PathBuf::from),
            Some("--stdin-until") => {
                stdin_until = Some(argv.next().ok_or("missing stdin closing record type")?)
            }
            Some("--") => break,
            Some(other) => return Err(format!("unknown argument {other}")),
            None => return Err("missing -- PROGRAM".to_string()),
        }
    }
    let program = argv.next().ok_or("missing PROGRAM after --")?;
    Ok(Args {
        before_stop,
        spool: spool.ok_or("missing --spool FILE")?,
        socket: socket.ok_or("missing --socket PATH")?,
        cwd,
        stdin_file,
        stdin_until,
        prompt_as_file,
        named_session,
        program,
        program_args: argv.collect(),
    })
}

fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| i64::try_from(d.as_millis()).unwrap_or(i64::MAX))
        .unwrap_or(0)
}

/// Name the owner of streaming input on this boot before releasing the first prompt.
fn streaming_owner(tool_pid: u32, cwd: Option<&Path>) -> Option<ShimEvent> {
    let shim_pid = std::process::id();
    let boot = std::fs::read_to_string("/proc/sys/kernel/random/boot_id").ok()?;
    let fields = |pid| {
        let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
        let mut parts = stat.rsplit_once(')')?.1.split_whitespace();
        let group = parts.nth(2)?.parse::<u32>().ok()?;
        let session = parts.next()?.parse::<u32>().ok()?;
        Some((group, session, parts.nth(15)?.parse::<u64>().ok()?))
    };
    let (group, session, tool) = fields(tool_pid)?;
    let (_, shim_session, shim) = fields(shim_pid)?;
    if group != tool_pid || session != shim_pid || shim_session != shim_pid {
        return None;
    }
    let config = std::env::var_os("CLAUDE_CONFIG_DIR")
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|home| PathBuf::from(home).join(".claude")))?;
    let projects = if config.is_absolute() {
        config
    } else {
        let base = cwd
            .map(Path::to_path_buf)
            .or_else(|| std::env::current_dir().ok())?;
        base.join(config)
    }
    .join("projects");
    Some(ShimEvent::InputOpen {
        shim_pid,
        shim_start: format!("{}:{shim}", boot.trim()),
        tool_pid,
        tool_start: format!("{}:{tool}", boot.trim()),
        group,
        projects,
    })
}

/// What the threads send to the one thread that owns the spool.
enum ToSpool {
    Entry(Entry),
    /// Write, make durable, and tell the sender it is done.
    Now(Entry, Sender<()>),
    /// Durably end this spool, then drop its receiver so later signals and hooks cannot append.
    Last(Entry, Sender<()>),
    /// A connection that wants a newline whenever the spool has grown.
    Follow(UnixStream),
    /// Say how far the spool goes, once everything sent before this is written.
    End(Sender<std::io::Result<u64>>),
    /// Append the durable marker only while the spool still ends at the held fence.
    MarkHeld {
        fence: u64,
        event: ShimEvent,
        done: Sender<std::io::Result<bool>>,
    },
}

/// What is sent to the one thread that owns the tool's standard input.
struct ToStdin {
    data: Vec<u8>,
    written: Option<Sender<bool>>,
}

/// The sole sender. Taking it closes stdin once the writer drains the accepted requests.
struct Input(Mutex<Option<Sender<ToStdin>>>);

impl Input {
    fn send(&self, data: Vec<u8>, written: Option<Sender<bool>>) -> bool {
        self.0
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .as_ref()
            .is_some_and(|send| send.send(ToStdin { data, written }).is_ok())
    }

    fn close(&self) {
        let _ = self.0.lock().unwrap_or_else(PoisonError::into_inner).take();
    }
}

/// Appends one entry. A spool that cannot be written is a turn nobody will ever read; there is
/// no one to tell but stderr, and the tool goes on regardless.
fn write(writer: &mut SpoolWriter, entry: Entry, durable: bool) -> bool {
    let record = Record { t: now_ms(), entry };
    let written = writer
        .append(&record)
        .and_then(|()| if durable { writer.sync() } else { Ok(()) });
    if let Err(error) = written {
        eprintln!("clarp-shim: cannot write the spool: {error}");
        return false;
    }
    true
}

fn spool_thread(mut writer: SpoolWriter, entries: mpsc::Receiver<ToSpool>) {
    let mut followers: Vec<UnixStream> = Vec::new();
    let mut complete = true;
    for message in entries {
        let last = matches!(&message, ToSpool::Last(..));
        match message {
            ToSpool::Entry(entry) => {
                let durable = matches!(entry, Entry::Shim(_));
                complete &= write(&mut writer, entry, durable);
            }
            ToSpool::Now(entry, done) | ToSpool::Last(entry, done) => {
                complete &= write(&mut writer, entry, true);
                let _ = done.send(());
            }
            ToSpool::Follow(follower) => followers.push(follower),
            ToSpool::End(answer) => {
                let end = if complete {
                    writer.end()
                } else {
                    Err(std::io::Error::other("the spool has an unwritten record"))
                };
                let _ = answer.send(end);
            }
            ToSpool::MarkHeld { fence, event, done } => {
                let mark = if complete {
                    writer.append_at_and_sync(
                        fence,
                        &Record {
                            t: now_ms(),
                            entry: Entry::Shim(event),
                        },
                    )
                } else {
                    Ok(false)
                };
                complete &= mark.is_ok();
                let _ = done.send(mark);
            }
        }
        // Whoever follows is told there is more to read. A follower that is not reading already
        // has a hint waiting and is not waited for; one that is gone is forgotten.
        followers.retain_mut(|follower| match follower.write(b"\n") {
            Ok(_) => true,
            Err(error) => error.kind() == ErrorKind::WouldBlock,
        });
        if last {
            return;
        }
    }
}

/// The order of what the tool prints with what its hooks report.
///
/// The two reach the shim on different ways: output through a pipe, a hook's report through
/// the socket. A hook is the tool's own child and the tool waits for it, so what the tool
/// printed before it called the hook is in the pipe when the hook reports. The spool is the
/// record of the turn, and a record in the wrong order stays wrong: so output is taken from
/// the pipe by whoever holds `turn`, and a hook's report is recorded by whoever holds it
/// while nothing waits in the pipe.
struct Printed {
    turn: Mutex<()>,
    /// The reading end of the tool's stream, to ask whether something waits in it.
    pipe: OwnedFd,
    /// How many bytes the pump holds that are not a whole line yet. Changed only by whoever
    /// holds `turn`.
    partial: AtomicUsize,
}

/// Whether something waits to be read. `wait` waits until something does, or until the other
/// end is closed.
fn waits(fd: BorrowedFd<'_>, wait: bool) -> bool {
    let timeout = if wait {
        PollTimeout::NONE
    } else {
        PollTimeout::ZERO
    };
    loop {
        let mut asked = [PollFd::new(fd, PollFlags::POLLIN)];
        match poll(&mut asked, timeout) {
            Err(Errno::EINTR) => {}
            Err(_) => return false,
            Ok(_) => {
                return asked[0]
                    .revents()
                    .is_some_and(|seen| seen.contains(PollFlags::POLLIN));
            }
        }
    }
}

impl Printed {
    fn new(pipe: OwnedFd) -> Self {
        Self {
            turn: Mutex::new(()),
            pipe,
            partial: AtomicUsize::new(0),
        }
    }

    /// Whether something waits in the pipe. `wait` waits until something does, or until the
    /// tool has closed its end.
    fn waits(&self, wait: bool) -> bool {
        waits(self.pipe.as_fd(), wait)
    }

    /// Records something after every whole line the tool has printed so far.
    fn after_what_was_printed<T>(&self, record: impl FnOnce() -> T) -> T {
        let until = Instant::now() + HOOK_WAITS;
        loop {
            let turn = match self.turn.try_lock() {
                Ok(turn) => Some(turn),
                Err(TryLockError::Poisoned(poisoned)) => Some(poisoned.into_inner()),
                Err(TryLockError::WouldBlock) => None,
            };
            let late = Instant::now() >= until;
            if late || (turn.is_some() && !self.waits(false)) {
                return record();
            }
            drop(turn);
            std::thread::sleep(Duration::from_micros(200));
        }
    }
}

/// Copies a stream of the tool into the spool, a record per line ([`take_lines`]). With
/// `printed`, the stream is taken a turn at a time, so that a hook's report finds its place in
/// it and a hold can count what was printed.
fn pump(
    mut stream: impl Read,
    to_spool: &Sender<ToSpool>,
    wrap: fn(String) -> Entry,
    printed: Option<&Printed>,
    close_stdin: Option<(&Input, &str)>,
) {
    let mut held = Vec::new();
    let mut chunk = vec![0; READ_AT_ONCE];
    let record = |line: String| {
        if let Some((input, kind)) = close_stdin
            && serde_json::from_str::<serde_json::Value>(&line).is_ok_and(|event| {
                event.get("type").and_then(serde_json::Value::as_str) == Some(kind)
            })
        {
            input.close();
        }
        to_spool.send(ToSpool::Entry(wrap(line))).is_ok()
    };
    loop {
        // Waiting for the tool is done without the turn: a hook is not kept waiting by a
        // tool that prints nothing.
        let turn = printed.map(|printed| {
            printed.waits(true);
            printed.turn.lock().unwrap_or_else(PoisonError::into_inner)
        });
        let read = match stream.read(&mut chunk) {
            Ok(read) => read,
            Err(error) if error.kind() == ErrorKind::Interrupted => continue,
            Err(_) => 0,
        };
        if read == 0 {
            // What the tool printed last, without the end of a line, recorded in the same turn.
            if !held.is_empty() {
                record(String::from_utf8_lossy(&held).into_owned());
            }
            if let Some(printed) = printed {
                printed.partial.store(0, Ordering::SeqCst);
            }
            return;
        }
        held.extend_from_slice(&chunk[..read]);
        if !take_lines(&mut held, MAX_OUTPUT_CHUNK, record) {
            return;
        }
        if let Some(printed) = printed {
            printed.partial.store(held.len(), Ordering::SeqCst);
        }
        drop(turn);
    }
}

fn stdin_thread(mut stdin: ChildStdin, requests: mpsc::Receiver<ToStdin>) {
    for ToStdin { data, written } in requests {
        let ok = stdin.write_all(&data).and_then(|()| stdin.flush()).is_ok();
        if let Some(written) = written {
            let _ = written.send(ok);
        }
        if !ok {
            break;
        }
    }
    // Dropping the handle closes the pipe.
}

#[derive(Default)]
enum StopStage {
    #[default]
    Ready,
    Asked,
    Signalled,
    Finished,
}

impl StopStage {
    /// Whether nobody has asked the tool to stop and it has not ended.
    fn ready(&self) -> bool {
        matches!(self, Self::Ready)
    }
}

struct BeforeStop {
    signal: Signal,
    wait: Duration,
}

/// Where a turn is with its one hold.
#[derive(Default)]
enum Hold {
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
struct Timing {
    began: Instant,
    /// From the first SIGSTOP until every thread of the group stood still.
    still: Option<Duration>,
    /// From then until all the group printed was taken.
    drained: Option<Duration>,
}

impl Hold {
    fn held(until: Instant) -> Self {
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
fn hold_line(timing: Option<&Timing>, end: &str) -> String {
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

/// Writes one line in the shim's own log. A log nobody reads any more is no reason to stop.
fn log(line: &str) {
    let _ = writeln!(std::io::stderr(), "{line}");
}

/// One connection to the socket. A request read from it is read and carried out by whoever holds
/// `turn`, so that a hold can see that no hook's report is half taken.
struct Connection {
    /// A second name for the socket, to ask whether something waits in it.
    socket: OwnedFd,
    turn: Mutex<()>,
    /// Whether a whole request has been read from it and waits to be carried out.
    pending: AtomicBool,
    /// The bytes read from it of a request that is not whole: a report begun. Changed only by
    /// whoever holds `turn`.
    partial: AtomicUsize,
}

impl Connection {
    /// Whether nothing of a request is in its way: nothing waits in the socket or was read.
    fn idle(&self) -> bool {
        !self.pending.load(Ordering::SeqCst) && !waits(self.socket.as_fd(), false)
    }
}

fn lock<T>(held: &Mutex<T>) -> MutexGuard<'_, T> {
    held.lock().unwrap_or_else(PoisonError::into_inner)
}

#[derive(Debug, PartialEq, Eq)]
enum GroupMotion {
    Still,
    Running,
    Blocked,
}

/// Whether every thread of every process of the group `group` stands still: stopped, or dead.
/// What `/proc` cannot say of a process is a process that is gone.
fn group_motion(proc: &Path, group: i32) -> GroupMotion {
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

/// How often a Stop's grace looks whether anything of the tool's group is left.
const GROUP_LOOKED_AT: Duration = Duration::from_millis(50);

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
fn state_and_group(stat: &Path) -> Option<(char, i32)> {
    let stat = std::fs::read_to_string(stat).ok()?;
    let mut after = stat[stat.rfind(')')? + 1..].split_whitespace();
    let state = after.next()?.chars().next()?;
    let group = after.nth(1)?.parse().ok()?;
    Some((state, group))
}

struct Control {
    before_stop: Option<BeforeStop>,
    pid: u32,
    stop_root: Option<Process>,
    leader_exited: AtomicBool,
    stage: Mutex<StopStage>,
    changed: Condvar,
    to_spool: Sender<ToSpool>,
    input: Arc<Input>,
    /// The tool's standard output, when its order with the hooks can be kept.
    printed: Option<Arc<Printed>>,
    /// The tool's standard error, taken the same way.
    errors: Option<Arc<Printed>>,
    /// Whether the tool is a server run through the shim's own driver: it is never held.
    served: bool,
    /// Where the system shows its processes (`/proc`). Without it a hold cannot see the tool
    /// stand still, and is refused.
    proc: PathBuf,
    hold: Mutex<Hold>,
    hold_changed: Condvar,
    /// A second name for the socket's listener, to ask whether a connection waits to be taken.
    /// A connection is taken only by whoever holds `connections`.
    listener: Option<OwnedFd>,
    connections: Mutex<Vec<Arc<Connection>>>,
    /// Requests taken from a connection whose answer has not been written yet.
    answering: AtomicUsize,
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

/// How long a shim whose tool has ended waits for the requests that reached it to be answered.
const LAST_ANSWERS: Duration = Duration::from_secs(2);

impl Control {
    /// Waits, at most `bound`, until every request that reached the shim has its answer: no
    /// connection waits in the listener, none has a request begun or waiting, and none is being
    /// answered. Asked once the socket is gone, so no new connection comes; a request that
    /// reached the shim while its tool ended (the input that let the tool exit, a hook of its
    /// last moment) would otherwise be closed without its line, and whoever asked could not tell
    /// what became of it (issue #778). Looked at again and again because it has no one event to
    /// wait for, and bounded so a client that never finishes its line never holds the shim.
    fn answer_the_last(&self, bound: Duration) {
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
    fn outside(&self, signal: Signal) {
        let (done, wait) = mpsc::channel();
        let told = Entry::Shim(ShimEvent::Signalled {
            signal: signal.as_str().to_string(),
        });
        if self.to_spool.send(ToSpool::Now(told, done)).is_ok() {
            let _ = wait.recv();
        }
    }

    fn stop(&self, grace_ms: u64, track_descendants: bool) {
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
    fn hold(self: &Arc<Self>, ms: u64, own: &Arc<Connection>) -> Reply {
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
    fn stand_still(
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
    fn count(&self, own: &Arc<Connection>, until: Instant) -> Option<Held> {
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
    fn let_go(&self, how: &str) -> bool {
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
fn accept(listener: &UnixListener, control: &Arc<Control>) {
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

fn listen(socket: &Path) -> std::io::Result<UnixListener> {
    let _ = std::fs::remove_file(socket);
    if let Some(dir) = socket.parent() {
        std::fs::create_dir_all(dir)?;
    }
    UnixListener::bind(socket)
}

/// Observe an exited child, keeping its pid reserved until its owner reaps it.
fn observe_exit(pid: u32) -> Result<std::process::ExitStatus, String> {
    loop {
        #[cfg(target_os = "linux")]
        let res = waitid(
            Id::Pid(Pid::from_raw(pid as i32)),
            WaitPidFlag::WEXITED | WaitPidFlag::WNOWAIT,
        );
        #[cfg(not(target_os = "linux"))]
        let res = waitpid(Pid::from_raw(pid as i32), Some(WaitPidFlag::empty()));
        match res {
            Ok(WaitStatus::Exited(_, code)) => {
                return Ok(std::process::ExitStatus::from_raw(code << 8));
            }
            Ok(WaitStatus::Signaled(_, signal, core)) => {
                return Ok(std::process::ExitStatus::from_raw(
                    signal as i32 | if core { 128 } else { 0 },
                ));
            }
            Ok(_) | Err(Errno::EINTR) => continue,
            Err(e) => return Err(format!("observing child {pid}: {e}")),
        }
    }
}

fn run(args: Args) -> Result<u8, String> {
    // A session of its own: what happens to the server's terminal or process group does not
    // reach a running turn.
    let _ = setsid();
    let mut writer = match SpoolWriter::create(&args.spool) {
        Ok(writer) => writer,
        Err(error) if error.kind() == ErrorKind::AlreadyExists => {
            eprintln!(
                "clarp-shim: {} is already there: another shim has this turn",
                args.spool.display()
            );
            return Ok(EXIT_TURN_TAKEN);
        }
        Err(error) => return Err(format!("{}: {error}", args.spool.display())),
    };
    // From here on the turn is this shim's, and whatever goes wrong is said in the spool.
    if let Some(id) = args.named_session {
        let entry = Entry::Shim(ShimEvent::Session { id });
        writer
            .append(&Record { t: now_ms(), entry })
            .and_then(|()| writer.sync())
            .map_err(|error| format!("cannot record the assigned session: {error}"))?;
    }
    let mut not_started = |error: String| -> Result<u8, String> {
        write(
            &mut writer,
            Entry::Shim(ShimEvent::SpawnFailed { error }),
            true,
        );
        let _ = std::fs::remove_file(&args.socket);
        Ok(EXIT_NOT_STARTED)
    };
    // The actor already wrote the turn's input into its private file. A tool
    // which needs a seekable prompt file opens it by path until the turn ends.
    let prompt_path = if args.prompt_as_file {
        let Some(path) = args.stdin_file.as_ref() else {
            return not_started("--prompt-as-file requires --stdin-file".into());
        };
        Some(path)
    } else {
        None
    };
    let message = match args
        .stdin_file
        .as_ref()
        .filter(|_| !args.prompt_as_file)
        .map(std::fs::read)
        .transpose()
    {
        Ok(message) => message,
        Err(error) => return not_started(format!("the message could not be read: {error}")),
    };
    let listener = match listen(&args.socket) {
        Ok(listener) => listener,
        Err(error) => return not_started(format!("{}: {error}", args.socket.display())),
    };
    let mut command = Command::new(&args.program);
    command
        .args(&args.program_args)
        .args(prompt_path)
        .stdin(if args.prompt_as_file {
            Stdio::null()
        } else {
            Stdio::piped()
        })
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .process_group(0)
        .env(SOCKET_ENV, &args.socket);
    if let Some(cwd) = &args.cwd {
        // `PWD` goes with the folder: a tool that takes its folder from `PWD` before the
        // process's own (`opencode run` does) would otherwise work in the Host's folder, and
        // an OpenCode session made there is one the agent's lane never hears from (#915).
        command.current_dir(cwd).env("PWD", cwd);
    }
    let mut child = match command.spawn() {
        Ok(child) => child,
        Err(error) => {
            // The folder the tool was to run in went after the Host looked: said as the Host
            // says it, not as the program's error, so that the turn ends at once.
            if let Some(gone) = args.cwd.as_deref().and_then(clarp_spool::folder_gone) {
                return not_started(gone);
            }
            return not_started(format!("{}: {error}", args.program));
        }
    };
    let pid = child.id();
    let proc = PathBuf::from("/proc");
    // Capture the original child before any wait can reap it.
    let stop_root = if cfg!(target_os = "linux") {
        Process::read(&proc, pid as i32).filter(|root| root.parent == Pid::this().as_raw())
    } else {
        None
    };

    // The tool was started with the signals as they were. From here this thread, and every
    // thread it starts, leaves them to the one thread that waits for them: a shim that is told
    // to go ends its tool first and says so in the spool.
    let mut signals = SigSet::empty();
    signals.add(Signal::SIGTERM);
    signals.add(Signal::SIGINT);
    signals.add(Signal::SIGHUP);
    let signals_blocked = signals.thread_block().is_ok();

    let (to_spool, spool_entries) = mpsc::channel();
    std::thread::spawn(move || spool_thread(writer, spool_entries));
    let record_now = |entry: Entry| {
        let (done, wait) = mpsc::channel();
        if to_spool.send(ToSpool::Now(entry, done)).is_ok() {
            let _ = wait.recv();
        }
    };
    record_now(Entry::Shim(ShimEvent::Spawned { pid }));
    if args.stdin_until.is_some()
        && let Some(owner) = streaming_owner(pid, args.cwd.as_deref())
    {
        record_now(Entry::Shim(owner));
    }
    // Whoever started this shim may wait for this line: the turn is taken, the tool is up and
    // the socket answers. A shim that ends without saying it never had the turn, or said why
    // in the spool.
    {
        let mut out = std::io::stdout();
        let _ = out.write_all(b"ready\n").and_then(|()| out.flush());
    }

    let (to_stdin, stdin_requests) = mpsc::channel();
    let input = Arc::new(Input(Mutex::new(Some(to_stdin))));
    if let Some(stdin) = child.stdin.take() {
        std::thread::spawn(move || stdin_thread(stdin, stdin_requests));
    }
    if let Some(message) = message {
        input.send(message, None);
        if args.stdin_until.is_none() {
            input.close();
        }
    }
    let mut pumps = Vec::new();
    let mut printed = None;
    if let Some(stdout) = child.stdout.take() {
        // A second name for the pipe's reading end, to ask whether something waits in it.
        // Without one the output is recorded as before, and a hook where it arrives.
        printed = stdout
            .as_fd()
            .try_clone_to_owned()
            .ok()
            .map(|pipe| Arc::new(Printed::new(pipe)));
        let (to_spool, printed) = (to_spool.clone(), printed.clone());
        let input = input.clone();
        let stdin_until = args.stdin_until;
        pumps.push(std::thread::spawn(move || {
            let close = stdin_until.as_deref().map(|kind| (input.as_ref(), kind));
            pump(stdout, &to_spool, Entry::Out, printed.as_deref(), close);
        }));
    }
    let mut errors = None;
    if let Some(stderr) = child.stderr.take() {
        errors = stderr
            .as_fd()
            .try_clone_to_owned()
            .ok()
            .map(|pipe| Arc::new(Printed::new(pipe)));
        let (to_spool, errors) = (to_spool.clone(), errors.clone());
        pumps.push(std::thread::spawn(move || {
            pump(stderr, &to_spool, Entry::Err, errors.as_deref(), None);
        }));
    }
    let control = Arc::new(Control {
        before_stop: args
            .before_stop
            .map(|(signal, wait)| BeforeStop { signal, wait }),
        pid,
        stop_root,
        leader_exited: AtomicBool::new(false),
        stage: Mutex::default(),
        changed: Condvar::new(),
        to_spool: to_spool.clone(),
        input,
        printed,
        errors,
        served: served(&args.program, &args.program_args),
        proc,
        hold: Mutex::default(),
        hold_changed: Condvar::new(),
        listener: listener
            .set_nonblocking(true)
            .and_then(|()| listener.as_fd().try_clone_to_owned())
            .ok(),
        connections: Mutex::default(),
        answering: AtomicUsize::new(0),
    });
    if signals_blocked {
        let control = control.clone();
        std::thread::spawn(move || {
            // The Host stops a turn through the socket, never by a signal: one that comes is
            // from outside, and the spool says which before the stop's own records (issue 829).
            let mut told = false;
            while let Ok(signal) = signals.wait() {
                if !told {
                    told = true;
                    control.outside(signal);
                }
                control.stop(GRACE_ON_SIGNAL_MS, false);
            }
        });
    }
    let listener_control = control.clone();
    std::thread::spawn(move || accept(&listener, &listener_control));

    let observed = observe_exit(pid)?;
    {
        let _stage = control.stage.lock().unwrap_or_else(PoisonError::into_inner);
        control.leader_exited.store(true, Ordering::SeqCst);
        control.changed.notify_all();
    }
    // A descendant can keep a pipe open after the leader has gone. Stop still
    // owns the group until we have drained both pipes and committed Exited.
    for pump in pumps {
        let _ = pump.join();
    }
    let mut stage = control.stage.lock().unwrap_or_else(PoisonError::into_inner);
    let (done, wait) = mpsc::channel();
    let entry = Entry::Shim(ShimEvent::Exited {
        code: observed.code(),
        signal: observed.signal(),
    });
    if to_spool.send(ToSpool::Last(entry, done)).is_ok() {
        let _ = wait.recv();
    }
    let _ = std::fs::remove_file(&args.socket);
    if matches!(*stage, StopStage::Ready) {
        *stage = StopStage::Finished;
    }
    drop(
        control
            .changed
            .wait_while(stage, |s| matches!(s, StopStage::Asked))
            .unwrap_or_else(PoisonError::into_inner),
    );
    // A tool killed from outside while it was held may leave a process of its group that holds
    // neither pipe. It is let go now, while the group's number is still the tool's: once the
    // shim is gone nothing would ever let it go.
    control.let_go("let go when the tool ended");
    // The socket is gone, so no request comes after these; the tool is not reaped yet, so its
    // number names nothing else while they are answered.
    control.answer_the_last(LAST_ANSWERS);
    child
        .wait()
        .map_err(|e| format!("reaping {}: {e}", args.program))?;
    Ok(observed
        .code()
        .and_then(|c| u8::try_from(c).ok())
        .unwrap_or(1))
}

/// A hook is advisory. Invalid or oversized input produces no response.
fn background_hook(agent: Option<String>) {
    const MAX_INPUT: u64 = 64 * 1024;
    let Some(agent) = agent else {
        return;
    };
    let mut bytes = Vec::new();
    if std::io::stdin()
        .lock()
        .take(MAX_INPUT + 1)
        .read_to_end(&mut bytes)
        .is_err()
        || bytes.len() as u64 > MAX_INPUT
    {
        return;
    }
    let Ok(payload) = serde_json::from_slice(&bytes) else {
        return;
    };
    let set = |name: &str| std::env::var_os(name).is_some_and(|value| !value.is_empty());
    // A turn of its own process names its turn in its environment; a kept process (a lane)
    // keeps the running turn's in a file, and the process outlives the turn.
    let told = if set("CLARP_PROVIDER_TURN") {
        Some(clarp_provider_hook::TURN_CONTEXT)
    } else if std::env::var_os("CLARP_PROVIDER_TURN_FILE")
        .and_then(|file| std::fs::read_to_string(file).ok())
        .is_some_and(|token| !token.trim().is_empty())
    {
        Some(clarp_provider_hook::LANE_TURN_CONTEXT)
    } else {
        None
    };
    if let Some(reply) = clarp_provider_hook::background_hook_told(&agent, told, &payload) {
        let _ = serde_json::to_writer(std::io::stdout().lock(), &reply);
    }
}

fn main() -> ExitCode {
    let mut argv = std::env::args().skip(1).peekable();
    if argv
        .peek()
        .is_some_and(|word| word == "claude-background-hook")
    {
        argv.next();
        background_hook(argv.next());
        return ExitCode::SUCCESS;
    }
    if argv.peek().is_some_and(|word| word == tool_child::MODE) {
        argv.next();
        return tool_child::run(argv);
    }
    if argv.peek().is_some_and(|word| word == "codex-goal-lane") {
        argv.next();
        return match codex_lane_runtime::from_args(argv) {
            Ok(()) => ExitCode::SUCCESS,
            Err(error) => {
                eprintln!("clarp-shim: Codex goal lane: {error}");
                ExitCode::FAILURE
            }
        };
    }
    if argv.peek().is_some_and(|word| word == "claude-lane") {
        argv.next();
        return match claude_lane_runtime::from_args(argv) {
            Ok(()) => ExitCode::SUCCESS,
            Err(error) => {
                eprintln!("clarp-shim: Claude lane: {error}");
                ExitCode::FAILURE
            }
        };
    }
    if argv.peek().is_some_and(|word| word == "muse-lane") {
        argv.next();
        return match muse_lane_runtime::from_args(argv) {
            Ok(()) => ExitCode::SUCCESS,
            Err(error) => {
                eprintln!("clarp-shim: Muse lane: {error}");
                ExitCode::FAILURE
            }
        };
    }
    if argv.peek().is_some_and(|word| word == "opencode-lane") {
        argv.next();
        return match opencode_lane_runtime::from_args(argv) {
            Ok(()) => ExitCode::SUCCESS,
            Err(error) => {
                eprintln!("clarp-shim: OpenCode lane: {error}");
                ExitCode::FAILURE
            }
        };
    }
    if argv.peek().is_some_and(|word| word == "opencode-turn") {
        argv.next();
        return match opencode::run(&argv.next().unwrap_or_else(|| "opencode".into())) {
            Ok(code) => ExitCode::from(code),
            Err(error) => {
                eprintln!("{error}");
                ExitCode::FAILURE
            }
        };
    }
    if argv
        .peek()
        .is_some_and(|word| word == clarp_acp::agy::DRIVER)
    {
        argv.next();
        let program = argv.next().unwrap_or_else(|| "agy".into());
        let read_only = match argv.next().as_deref() {
            None => false,
            Some(clarp_acp::agy::READ_ONLY) => true,
            Some(flag) => {
                eprintln!("clarp-shim: unknown Antigravity ACP option {flag}");
                return ExitCode::from(2);
            }
        };
        return match agy_acp::run(&program, read_only) {
            Ok(code) => ExitCode::from(code),
            Err(error) => {
                eprintln!("clarp-shim: Antigravity over ACP: {error}");
                ExitCode::FAILURE
            }
        };
    }
    match parse(argv).and_then(run) {
        Ok(code) => ExitCode::from(code),
        Err(error) => {
            eprintln!("clarp-shim: {error}");
            eprintln!(
                "usage: clarp-shim --spool FILE --socket PATH [--cwd DIR] [--stdin-file FILE] [--stdin-until TYPE] [--prompt-as-file] -- PROGRAM [ARGS...]"
            );
            ExitCode::from(2)
        }
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;

    #[test]
    fn a_served_driver_is_known_under_the_session_lock_too() {
        let words = |list: &[&str]| list.iter().map(|w| (*w).to_string()).collect::<Vec<_>>();
        assert!(served(
            "/s/clarp-shim",
            &words(&["opencode-turn", "opencode"])
        ));
        let locked = words(&[
            "--shared",
            "--nonblock",
            "--no-fork",
            "/run/opencode-sessions/x.lock",
            "/s/clarp-shim",
            "opencode-turn",
            "opencode",
        ]);
        assert!(served("flock", &locked));
        assert!(served("/usr/bin/flock", &locked));
        // A lock around another tool, or another program, is no served driver.
        assert!(!served(
            "flock",
            &words(&["--shared", "--nonblock", "--no-fork", "/l", "codex", "exec"])
        ));
        assert!(!served("codex", &locked));
        assert!(!served("opencode", &words(&["run", "opencode-turn"])));
    }

    /// A `Control` as `run` makes it, for a stand-in tool: a `sleep` in a process group of its
    /// own, so that what is signalled reaches nothing else. The pipes are the test's: nothing
    /// pumps them.
    struct Rig {
        control: Arc<Control>,
        out: std::io::PipeWriter,
        out_read: std::io::PipeReader,
        err: std::io::PipeWriter,
        err_read: std::io::PipeReader,
        listener: UnixListener,
        socket: PathBuf,
        spool: PathBuf,
        sleeper: std::process::Child,
        dir: PathBuf,
    }

    fn rig(name: &str) -> Rig {
        rig_in(name, Path::new("/proc"))
    }

    fn rig_in(name: &str, proc: &Path) -> Rig {
        let dir = std::env::temp_dir().join(format!("clarp-rig-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let spool = dir.join("spool.jsonl");
        let writer = SpoolWriter::create(&spool).unwrap();
        let (to_spool, entries) = mpsc::channel();
        std::thread::spawn(move || spool_thread(writer, entries));
        let (out_read, out) = std::io::pipe().unwrap();
        let (err_read, err) = std::io::pipe().unwrap();
        let socket = dir.join("s");
        let listener = UnixListener::bind(&socket).unwrap();
        let sleeper = Command::new("sleep")
            .arg("30")
            .process_group(0)
            .spawn()
            .unwrap();
        let control = Arc::new(Control {
            before_stop: None,
            pid: sleeper.id(),
            stop_root: None,
            leader_exited: AtomicBool::new(false),
            stage: Mutex::default(),
            changed: Condvar::new(),
            to_spool,
            input: Arc::new(Input(Mutex::new(None))),
            printed: Some(Arc::new(Printed::new(
                out_read.as_fd().try_clone_to_owned().unwrap(),
            ))),
            errors: Some(Arc::new(Printed::new(
                err_read.as_fd().try_clone_to_owned().unwrap(),
            ))),
            served: false,
            proc: proc.to_path_buf(),
            hold: Mutex::default(),
            hold_changed: Condvar::new(),
            listener: Some(listener.as_fd().try_clone_to_owned().unwrap()),
            connections: Mutex::default(),
            answering: AtomicUsize::new(0),
        });
        Rig {
            control,
            out,
            out_read,
            err,
            err_read,
            listener,
            socket,
            spool,
            sleeper,
            dir,
        }
    }

    impl Rig {
        fn sleeper(&self) -> i32 {
            i32::try_from(self.sleeper.id()).unwrap()
        }

        fn state(&self) -> Option<char> {
            state_and_group(Path::new(&format!("/proc/{}/stat", self.sleeper()))).map(|s| s.0)
        }

        fn mark(&self, hold: Hold) {
            *lock(&self.control.hold) = hold;
        }
    }

    impl Drop for Rig {
        fn drop(&mut self) {
            let _ = self.sleeper.kill();
            let _ = self.sleeper.wait();
            let _ = std::fs::remove_dir_all(&self.dir);
        }
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn ordinary_stop_sends_no_signals_to_a_reused_tool_pid_or_group() {
        let mut rig = rig("stop-reused-tool");
        let pid = rig.sleeper();
        let control = Arc::get_mut(&mut rig.control).unwrap();
        let current = Process::read(&control.proc, pid).unwrap();
        assert_eq!(current.group, pid);
        // The live sleeper stands in for the replacement that got both numbers.
        control.stop_root = Some(Process {
            start: current.start ^ 1,
            ..current
        });
        control.before_stop = Some(BeforeStop {
            signal: Signal::SIGUSR1,
            wait: Duration::ZERO,
        });

        control.stop(0, true);
        let (done, wait) = mpsc::channel();
        control
            .to_spool
            .send(ToSpool::Now(Entry::Out("checked".into()), done))
            .unwrap();
        wait.recv_timeout(Duration::from_secs(2)).unwrap();
        assert!(
            clarp_spool::SpoolReader::new(&rig.spool)
                .read_from(0)
                .unwrap()
                .records
                .iter()
                .all(|record| !matches!(record.entry, Entry::Shim(ShimEvent::Stopping { .. })))
        );
        assert!(rig.sleeper.try_wait().unwrap().is_none());
    }

    fn connection(stream: &UnixStream) -> Arc<Connection> {
        Arc::new(Connection {
            socket: stream.as_fd().try_clone_to_owned().unwrap(),
            turn: Mutex::new(()),
            pending: AtomicBool::new(false),
            partial: AtomicUsize::new(0),
        })
    }

    /// What `count` says when it is given fifty milliseconds. It must say it within two seconds.
    fn count(rig: &Rig, own: &Arc<Connection>) -> Option<Held> {
        let (control, own) = (rig.control.clone(), own.clone());
        let (said, answer) = mpsc::channel();
        std::thread::spawn(move || {
            let until = Instant::now() + Duration::from_millis(50);
            let _ = said.send(control.count(&own, until));
        });
        answer
            .recv_timeout(Duration::from_secs(2))
            .expect("count ends at its bound")
    }

    #[test]
    fn a_count_waits_for_everything_in_its_way_and_then_says_how_far_the_spool_goes() {
        let mut rig = rig("count");
        let (own, _own_peer) = UnixStream::pair().unwrap();
        let own = connection(&own);
        let record = Entry::Out("printed".into());
        rig.control.to_spool.send(ToSpool::Entry(record)).unwrap();
        let length = |rig: &Rig| std::fs::metadata(&rig.spool).unwrap().len();
        let held = count(&rig, &own).expect("nothing is in the way");
        assert_eq!(
            held.spool,
            length(&rig),
            "the record sent before is counted"
        );
        assert!(held.spool > 0);
        assert_eq!(
            (held.partial_out, held.partial_err, held.left_ms),
            (0, 0, 0)
        );

        // What waits in either pipe is in the way, until it is taken.
        rig.out.write_all(b"x").unwrap();
        assert_eq!(
            count(&rig, &own),
            None,
            "a byte in the pipe of standard output"
        );
        rig.out_read.read_exact(&mut [0]).unwrap();
        rig.err.write_all(b"x").unwrap();
        assert_eq!(
            count(&rig, &own),
            None,
            "a byte in the pipe of standard error"
        );
        rig.err_read.read_exact(&mut [0]).unwrap();
        assert!(count(&rig, &own).is_some());

        // A connection that waits to be taken is in the way; taken, it is a connection.
        let client = UnixStream::connect(&rig.socket).unwrap();
        assert_eq!(
            count(&rig, &own),
            None,
            "a connection waits in the listener"
        );
        let (taken, _) = rig.listener.accept().unwrap();
        let other = connection(&taken);
        lock(&rig.control.connections).push(other.clone());
        assert!(
            count(&rig, &own).is_some(),
            "a connection with nothing in it"
        );
        // What waits in a connection is in the way; so is a request read and not carried out.
        (&client).write_all(b"{\"op\":\"ping\"}\n").unwrap();
        assert_eq!(count(&rig, &own), None, "a request in a connection");
        let mut request = [0; 14];
        (&taken).read_exact(&mut request).unwrap();
        assert!(count(&rig, &own).is_some());
        other.pending.store(true, Ordering::SeqCst);
        assert_eq!(
            count(&rig, &own),
            None,
            "a request read and not carried out"
        );
        other.pending.store(false, Ordering::SeqCst);
        // A request begun and not whole is not waited for: its sender stands still. It is said.
        other.partial.store(4, Ordering::SeqCst);
        own.partial.store(9, Ordering::SeqCst);
        let held = count(&rig, &own).expect("a report begun is not in the way");
        assert_eq!(held.partial_reports, 1, "its own is not counted");
        other.partial.store(0, Ordering::SeqCst);
        own.partial.store(0, Ordering::SeqCst);
        assert_eq!(count(&rig, &own).unwrap().partial_reports, 0);
        // But not the connection that asks for the count.
        let own_other = other.clone();
        (&client).write_all(b"{\"op\":\"ping\"}\n").unwrap();
        assert!(
            count(&rig, &own_other).is_some(),
            "its own request is not in its way"
        );
        assert_eq!(count(&rig, &own), None);
        (&taken).read_exact(&mut request).unwrap();

        // A connection's turn is waited for: a request is being carried out under it.
        let turn = lock(&other.turn);
        let (control, own_too) = (rig.control.clone(), own.clone());
        let counting = std::thread::spawn(move || {
            control.count(&own_too, Instant::now() + Duration::from_secs(5))
        });
        std::thread::sleep(Duration::from_millis(50));
        assert!(!counting.is_finished(), "the count waits for the turn");
        rig.control
            .to_spool
            .send(ToSpool::Entry(Entry::Out("carried out".into())))
            .unwrap();
        drop(turn);
        let held = counting.join().unwrap().unwrap();
        assert_eq!(
            held.spool,
            length(&rig),
            "and counts what was carried out under it"
        );

        // A pump may have taken its chunk out of the pipe without recording it yet.
        for stream in [&rig.control.printed, &rig.control.errors] {
            let turn = lock(&stream.as_ref().unwrap().turn);
            let (control, own_too) = (rig.control.clone(), own.clone());
            let counting = std::thread::spawn(move || {
                control.count(&own_too, Instant::now() + Duration::from_secs(5))
            });
            std::thread::sleep(Duration::from_millis(50));
            assert!(!counting.is_finished(), "the count waits for a pump");
            rig.control
                .to_spool
                .send(ToSpool::Entry(Entry::Out("taken by the pump".into())))
                .unwrap();
            drop(turn);
            let held = counting.join().unwrap().unwrap();
            assert_eq!(held.spool, length(&rig));
        }

        // What the pumps hold of a line that is not whole is said.
        rig.control
            .printed
            .as_ref()
            .unwrap()
            .partial
            .store(3, Ordering::SeqCst);
        rig.control
            .errors
            .as_ref()
            .unwrap()
            .partial
            .store(2, Ordering::SeqCst);
        let held = count(&rig, &own).unwrap();
        assert_eq!((held.partial_out, held.partial_err), (3, 2));
        drop(client);
        drop(rig);
    }

    #[test]
    fn a_count_is_nothing_once_its_bound_is_past() {
        let rig = rig("count-late");
        let (own, _peer) = UnixStream::pair().unwrap();
        let own = connection(&own);
        assert_eq!(rig.control.count(&own, Instant::now()), None);
        assert!(
            rig.control
                .count(&own, Instant::now() + Duration::from_secs(1))
                .is_some()
        );
        drop(rig);
    }

    #[test]
    fn a_count_expires_if_the_spool_writer_has_not_answered() {
        let mut rig = rig("count-no-answer");
        let (own, _peer) = UnixStream::pair().unwrap();
        let (to_spool, requests) = mpsc::channel();
        Arc::get_mut(&mut rig.control).unwrap().to_spool = to_spool;
        assert_eq!(count(&rig, &connection(&own)), None);
        assert!(matches!(requests.try_recv(), Ok(ToSpool::End(_))));
        drop(rig);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_count_cannot_attest_to_a_spool_with_a_failed_write() {
        let writer = SpoolWriter::open(Path::new("/dev/full")).unwrap();
        let (to_spool, requests) = mpsc::channel();
        let writing = std::thread::spawn(move || spool_thread(writer, requests));
        to_spool
            .send(ToSpool::Entry(Entry::Out("printed".into())))
            .unwrap();
        let (answer, end) = mpsc::channel();
        to_spool.send(ToSpool::End(answer)).unwrap();
        assert!(end.recv_timeout(Duration::from_secs(2)).unwrap().is_err());
        drop(to_spool);
        writing.join().unwrap();
    }

    #[test]
    fn a_group_that_does_not_stand_still_is_let_go_at_the_bound() {
        let rig = rig("bound");
        let until = Instant::now() + Duration::from_millis(80);
        rig.mark(Hold::held(until));
        let began = Instant::now();
        let (control, said) = (rig.control.clone(), mpsc::channel());
        let answer = said.0;
        std::thread::spawn(move || {
            let _ = answer.send(control.stand_still(until, || GroupMotion::Running));
        });
        let result = said.1.recv_timeout(Duration::from_secs(2)).unwrap();
        assert_eq!(result, Err("the tool did not stand still within the bound"));
        assert!(began.elapsed() >= Duration::from_millis(75));
        assert!(matches!(*lock(&rig.control.hold), Hold::Released));
        std::thread::sleep(Duration::from_millis(50));
        assert_ne!(rig.state(), Some('T'), "it was let go");

        // One that stands still is held at once and stays so.
        let rig2 = self::rig("still");
        rig2.mark(Hold::held(Instant::now() + Duration::from_secs(2)));
        let looked = AtomicUsize::new(0);
        let until = Instant::now() + Duration::from_secs(2);
        let still = || {
            if looked.fetch_add(1, Ordering::SeqCst) >= 2 {
                GroupMotion::Still
            } else {
                GroupMotion::Running
            }
        };
        assert_eq!(rig2.control.stand_still(until, still), Ok(()));
        assert_eq!(
            looked.load(Ordering::SeqCst),
            3,
            "looked at until it stood still"
        );
        std::thread::sleep(Duration::from_millis(50));
        assert_eq!(rig2.state(), Some('T'));
        assert!(rig2.control.let_go("by the test"));
        // Ended while it was looked at: not let go, and said.
        rig2.mark(Hold::Ended);
        let (control, said) = (rig2.control.clone(), mpsc::channel());
        let answer = said.0;
        std::thread::spawn(move || {
            let _ = answer.send(control.stand_still(until, || GroupMotion::Running));
        });
        assert_eq!(
            said.1.recv_timeout(Duration::from_secs(2)).unwrap(),
            Err(ENDED_WHILE_HELD)
        );
        assert!(matches!(*lock(&rig2.control.hold), Hold::Ended));
        drop(rig);
        drop(rig2);
    }

    #[test]
    fn a_held_tool_is_ended_at_once_and_a_hold_under_way_says_so() {
        let mut rig = rig("ended");
        let (own, _peer) = UnixStream::pair().unwrap();
        let own = connection(&own);
        // Something waits in the pipe: the hold cannot answer before it is taken.
        rig.out.write_all(b"in the way").unwrap();
        let (control, own_too) = (rig.control.clone(), own.clone());
        let holding = std::thread::spawn(move || control.hold(2_000, &own_too));
        let sleeper = rig.sleeper();
        let stopped = || {
            state_and_group(Path::new(&format!("/proc/{sleeper}/stat"))).map(|s| s.0) == Some('T')
        };
        let deadline = Instant::now() + Duration::from_secs(2);
        while !stopped() {
            assert!(Instant::now() < deadline, "the hold stops the tool");
            std::thread::sleep(Duration::from_millis(5));
        }
        let began = Instant::now();
        rig.control.stop(5_000, true);
        assert!(began.elapsed() < Duration::from_secs(1), "no grace");
        assert!(matches!(*lock(&rig.control.hold), Hold::Ended));
        assert!(matches!(*lock(&rig.control.stage), StopStage::Signalled));
        let status = rig.sleeper.wait().unwrap();
        assert_eq!(status.signal(), Some(9), "killed where it stood");
        rig.out_read.read_exact(&mut [0; 10]).unwrap();
        let reply = holding.join().unwrap();
        assert_eq!(
            reply.error.as_deref(),
            Some("the tool was ended while it was held")
        );
        assert_eq!(reply.held, None);
        assert!(
            !rig.control.let_go("by the test"),
            "an ended tool is not let go"
        );
        let said: Vec<Entry> = clarp_spool::SpoolReader::new(&rig.spool)
            .read_from(0)
            .unwrap()
            .records
            .into_iter()
            .map(|r| r.entry)
            .collect();
        assert_eq!(
            said,
            [Entry::Shim(ShimEvent::Stopping {
                signal: "SIGKILL".into()
            })]
        );
        drop(rig);
    }

    #[test]
    fn a_hold_that_cannot_count_within_its_bound_lets_go_and_says_so() {
        let rig = rig("late");
        let (own, _peer) = UnixStream::pair().unwrap();
        let own = connection(&own);
        // What waits in the pipe is never taken: nothing pumps it.
        (&rig.out).write_all(b"never taken").unwrap();
        let began = Instant::now();
        let reply = rig.control.hold(60, &own);
        assert!(began.elapsed() >= Duration::from_millis(55));
        assert_eq!(
            reply.error.as_deref(),
            Some("what the tool printed could not be counted within the bound")
        );
        assert_eq!(reply.held, None);
        assert!(matches!(*lock(&rig.control.hold), Hold::Released));
        std::thread::sleep(Duration::from_millis(50));
        assert_ne!(rig.state(), Some('T'), "it was let go");
        drop(rig);
    }

    #[test]
    fn a_hold_that_cannot_count_releases_before_its_deadline() {
        let mut rig = rig("count-writer-refused");
        let (own, _peer) = UnixStream::pair().unwrap();
        let (to_spool, requests) = mpsc::channel();
        Arc::get_mut(&mut rig.control).unwrap().to_spool = to_spool;
        let writing = std::thread::spawn(move || {
            let request = requests.recv_timeout(Duration::from_secs(2)).unwrap();
            let ToSpool::End(answer) = request else {
                panic!("expected the hold's spool fence");
            };
            answer
                .send(Err(std::io::Error::other("the spool could not be written")))
                .unwrap();
        });

        let began = Instant::now();
        let reply = rig.control.hold(2_000, &connection(&own));
        writing.join().unwrap();
        assert!(!reply.ok);
        assert!(reply.held.is_none());
        assert!(began.elapsed() < Duration::from_secs(1));
        assert!(matches!(*lock(&rig.control.hold), Hold::Released));
    }

    #[test]
    fn without_proc_a_hold_is_refused_and_nothing_is_signalled() {
        let rig = rig_in("noproc", Path::new("/no/such/proc"));
        let (own, _peer) = UnixStream::pair().unwrap();
        let reply = rig.control.hold(2_000, &connection(&own));
        assert_eq!(
            reply.error.as_deref(),
            Some("this system shows no processes in /proc: the tool cannot be seen to stand still")
        );
        assert_eq!(reply.held, None);
        assert!(
            matches!(*lock(&rig.control.hold), Hold::Free),
            "not the one hold"
        );
        std::thread::sleep(Duration::from_millis(50));
        assert_ne!(rig.state(), Some('T'));
        drop(rig);
    }

    #[test]
    fn a_holds_line_says_how_long_each_step_took_and_how_it_ended() {
        assert_eq!(
            hold_line(None, "refused: the tool is gone"),
            "clarp-shim: hold still_ms=- drain_ms=- held_ms=- end=refused: the tool is gone"
        );
        let timing = Timing {
            began: Instant::now() - Duration::from_millis(250),
            still: Some(Duration::from_millis(3)),
            drained: Some(Duration::from_micros(1_900)),
        };
        let line = hold_line(Some(&timing), "let go by request");
        let held: u64 = line
            .split("held_ms=")
            .nth(1)
            .and_then(|rest| rest.split(' ').next())
            .unwrap()
            .parse()
            .unwrap();
        assert!((250..1_000).contains(&held), "{line}");
        assert_eq!(
            line.replace(&format!("held_ms={held}"), "held_ms=N"),
            "clarp-shim: hold still_ms=3 drain_ms=1 held_ms=N end=let go by request"
        );
        let begun = Timing {
            still: None,
            ..timing
        };
        assert!(
            hold_line(Some(&begun), "x").starts_with("clarp-shim: hold still_ms=- drain_ms=1 ")
        );
    }

    #[test]
    fn a_stat_is_read_after_the_last_bracket_of_the_name() {
        let dir = std::env::temp_dir().join(format!("clarp-stat-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let stat = dir.join("stat");
        for (line, want) in [
            ("12 (sh) S 1 777 777 0", Some(('S', 777))),
            ("12 (a) T 1 2 b) T 9 4242 4242 0", Some(('T', 4242))),
            ("12 (x y) Z 1 -1", Some(('Z', -1))),
            ("12 (sh) S 1", None),
            ("12 sh S 1 777", None),
            ("", None),
        ] {
            std::fs::write(&stat, line).unwrap();
            assert_eq!(state_and_group(&stat), want, "{line}");
        }
        assert_eq!(state_and_group(&dir.join("absent")), None);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn a_group_with_one_process_awake_does_not_stand_still() {
        // This test's own process group: this thread runs.
        let group = nix::unistd::getpgrp().as_raw();
        assert_eq!(
            group_motion(Path::new("/proc"), group),
            GroupMotion::Running
        );
        // A group with no process left stands still.
        assert_eq!(
            group_motion(Path::new("/proc"), i32::MAX),
            GroupMotion::Still
        );
    }

    #[test]
    fn a_group_with_zombies_and_stopped_tasks_stands_still() {
        let proc = std::env::temp_dir().join(format!("clarp-zombie-{}", std::process::id()));
        for (pid, state) in [(12, 'Z'), (13, 'T')] {
            let process = proc.join(pid.to_string());
            let task = process.join("task").join(pid.to_string());
            std::fs::create_dir_all(&task).unwrap();
            let stat = format!("{pid} (tool) {state} 1 12 12 0");
            std::fs::write(process.join("stat"), &stat).unwrap();
            std::fs::write(task.join("stat"), &stat).unwrap();
        }
        let motion = group_motion(&proc, 12);
        std::fs::remove_dir_all(proc).unwrap();
        assert_eq!(motion, GroupMotion::Still);
    }

    #[test]
    fn the_last_spool_record_discards_a_kill_already_queued_behind_it() {
        let file = std::env::temp_dir().join(format!("clarp-closed-spool-{}", std::process::id()));
        let writer = SpoolWriter::create(&file).unwrap();
        let (send, receive) = mpsc::channel();
        let (done, ack) = mpsc::channel();
        let term = Entry::Shim(ShimEvent::Stopping {
            signal: "SIGTERM".into(),
        });
        let end = Entry::Shim(ShimEvent::Exited {
            code: None,
            signal: Some(15),
        });
        send.send(ToSpool::Entry(term.clone())).unwrap();
        send.send(ToSpool::Last(end.clone(), done)).unwrap();
        send.send(ToSpool::Entry(Entry::Shim(ShimEvent::Stopping {
            signal: "SIGKILL".into(),
        })))
        .unwrap();
        drop(send);
        spool_thread(writer, receive);
        ack.recv().unwrap();
        let entries = clarp_spool::SpoolReader::new(&file)
            .read_from(0)
            .unwrap()
            .records
            .into_iter()
            .map(|r| r.entry)
            .collect::<Vec<_>>();
        assert_eq!(entries, [term, end]);
        std::fs::remove_file(file).unwrap();
    }

    fn printed() -> (Arc<Printed>, std::io::PipeReader, std::io::PipeWriter) {
        let (reader, writer) = std::io::pipe().unwrap();
        let pipe = reader.as_fd().try_clone_to_owned().unwrap();
        let printed = Arc::new(Printed::new(pipe));
        (printed, reader, writer)
    }

    #[test]
    fn a_hooks_report_waits_for_what_was_printed_before_it() {
        let (printed, mut reader, mut writer) = printed();
        assert!(!printed.waits(false));
        // Nothing in the pipe: recorded at once.
        assert_eq!(printed.after_what_was_printed(|| 1), 1);

        writer.write_all(b"printed before the hook\n").unwrap();
        assert!(printed.waits(false));
        let recorded = Arc::new(AtomicBool::new(false));
        let hook = {
            let (printed, recorded) = (printed.clone(), recorded.clone());
            std::thread::spawn(move || {
                printed.after_what_was_printed(|| recorded.store(true, Ordering::SeqCst));
            })
        };
        std::thread::sleep(Duration::from_millis(40));
        assert!(
            !recorded.load(Ordering::SeqCst),
            "the line is still in the pipe"
        );
        // The pump takes the line, holding the turn while it does.
        {
            let _turn = printed.turn.lock().unwrap();
            let mut line = [0; 64];
            assert_eq!(reader.read(&mut line).unwrap(), 24);
            std::thread::sleep(Duration::from_millis(20));
            assert!(
                !recorded.load(Ordering::SeqCst),
                "the pump has the line in hand"
            );
        }
        hook.join().unwrap();
        assert!(recorded.load(Ordering::SeqCst));
    }

    #[test]
    fn a_tool_that_never_stops_printing_is_not_waited_for() {
        let (printed, _reader, mut writer) = printed();
        writer.write_all(b"never taken\n").unwrap();
        let began = Instant::now();
        assert_eq!(printed.after_what_was_printed(|| 7), 7);
        assert!(began.elapsed() >= HOOK_WAITS);
        assert!(began.elapsed() < HOOK_WAITS * 8);
    }

    #[test]
    fn output_is_recorded_a_line_at_a_time_and_what_is_left_at_the_end() {
        let (to_spool, entries) = mpsc::channel();
        let printed = b"one\ntwo\r\nthree".to_vec();
        pump(printed.as_slice(), &to_spool, Entry::Out, None, None);
        drop(to_spool);
        let lines: Vec<Entry> = entries
            .into_iter()
            .filter_map(|message| match message {
                ToSpool::Entry(entry) => Some(entry),
                _ => None,
            })
            .collect();
        assert_eq!(
            lines,
            [
                Entry::Out("one".to_string()),
                Entry::Out("two".to_string()),
                Entry::Out("three".to_string())
            ]
        );
    }
}
